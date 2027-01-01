//! Fast, parallel, TOCTOU-safe local permanent file deletion and empty-directory removal.
//! Every window re-verifies both local anchors and writer locks, checks source absence live
//! with zero negative caching, verifies full target identity before unlinking, and preserves
//! `delete_one`'s exact error, `continue_on_error`, durability, and history semantics.
use super::*;
use std::path::Component;
use std::sync::atomic::{AtomicUsize, Ordering::Release};

const LOCAL_DELETE_WINDOW: usize = BATCH_SIZE;
const LOCAL_DELETE_CHUNK: usize = 256;
pub(super) const LOCAL_DELETE_MIN: usize = 2;

#[cfg(target_os = "linux")]
static OPENAT2_UNAVAILABLE: AtomicBool = AtomicBool::new(false);

enum ItemOutcome {
    Deleted,
    NotEmpty,
}

enum DeleteFailure {
    Cancelled(anyhow::Error),
    Validation(anyhow::Error),
    Unlink(anyhow::Error),
}

impl DeleteFailure {
    fn priority(&self) -> u8 {
        match self {
            Self::Cancelled(_) => 3,
            Self::Validation(_) => 2,
            Self::Unlink(_) => 1,
        }
    }
}

fn merge_delete_error(
    slot: &mut Option<(usize, DeleteFailure)>,
    idx: usize,
    failure: DeleteFailure,
) {
    let replace = match slot.as_ref() {
        None => true,
        Some((prev_idx, prev_fail)) => {
            let new_prio = failure.priority();
            let old_prio = prev_fail.priority();
            new_prio > old_prio || (new_prio == old_prio && idx < *prev_idx)
        }
    };
    if replace {
        *slot = Some((idx, failure));
    }
}

#[derive(Default)]
struct WindowSignals {
    stop: AtomicBool,
    time_expired: AtomicBool,
    wait_expired: AtomicBool,
}

pub(super) fn eligible(plan: &Plan, row: &Row, archives: &Archives) -> bool {
    let Some(t) = row.action.target() else {
        return false;
    };
    let state = &plan.pairs[row.pair];
    if state.server(0).is_some() || state.server(1).is_some() {
        return false;
    }
    if !state.exists(0) || !state.exists(1) {
        return false;
    }
    if row.follows_links() || archives.external(row) {
        return false;
    }
    if row.sides[1 - t].is_some() || row.diff == Diff::Moved {
        return false;
    }
    let Some(stamp) = row.sides[t].as_ref() else {
        return false;
    };
    if stamp.document.is_some()
        || stamp.extra().link.is_some()
        || stamp.foreign_link
        || stamp.hash.is_some()
    {
        return false;
    }
    let valid_rel = |path: &Path| {
        !path.as_os_str().is_empty()
            && path.file_name().is_some()
            && path.components().all(|c| matches!(c, Component::Normal(_)))
    };
    if !valid_rel(row.path(t)) || !valid_rel(row.path(1 - t)) {
        return false;
    }
    if plan.job.retry_count > 0 {
        return false;
    }
    stamp.dir || plan.target_protection(row.pair, t).deletion == Deletion::Permanent
}

pub(super) fn run_len(
    plan: &Plan,
    deletes: &[Operation<'_>],
    archives: &Archives,
    preserved: impl Fn(&Row) -> bool,
) -> usize {
    let Some(first) = deletes.first() else {
        return 0;
    };
    if preserved(first) || !eligible(plan, first, archives) {
        return 0;
    }
    let pair = first.pair;
    let target = first.action.target();
    let t = target.unwrap();
    let is_dir = first.is_dir();
    let depth = first.path(t).components().count();
    deletes
        .iter()
        .take_while(|op| {
            op.pair == pair
                && op.action.target() == target
                && op.is_dir() == is_dir
                && op.path(t).components().count() == depth
                && !preserved(op)
                && eligible(plan, op, archives)
        })
        .count()
}

pub(super) fn delete_local_run(
    plan: &Plan,
    run: &[Operation<'_>],
    commit: &Commit<'_>,
    totals: &mut Totals,
    p: &Progress,
    workers: &mut Workers,
) -> Result<()> {
    #[cfg(target_os = "linux")]
    let use_openat2 = !OPENAT2_UNAVAILABLE.load(Relaxed);
    #[cfg(not(target_os = "linux"))]
    let use_openat2 = false;
    delete_local_run_inner(
        plan,
        run,
        commit,
        totals,
        p,
        workers,
        use_openat2,
        DELETE_RECHECK,
    )
}

#[allow(clippy::too_many_arguments)]
fn delete_local_run_inner(
    plan: &Plan,
    run: &[Operation<'_>],
    commit: &Commit<'_>,
    totals: &mut Totals,
    p: &Progress,
    workers: &mut Workers,
    use_openat2: bool,
    recheck_after: Duration,
) -> Result<()> {
    if run.is_empty() {
        return Ok(());
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let _ = use_openat2;

    let pair = run[0].pair;
    let t = run[0].action.target().unwrap();
    let src = 1 - t;
    let is_dir = run[0].is_dir();
    let state = &plan.pairs[pair];
    let policy = plan.policy(pair);
    let can_parallel = !p.can_prompt() && plan.job.retry_count == 0 && policy.workers > 1;

    let mut rem = run;
    let mut window: Vec<&Operation<'_>> = Vec::with_capacity(run.len().min(LOCAL_DELETE_WINDOW));
    while !window.is_empty() || !rem.is_empty() {
        if window.is_empty() {
            let take = rem.len().min(LOCAL_DELETE_WINDOW);
            window.extend(rem[..take].iter());
            rem = &rem[take..];
        }

        // Re-verify cancellation, both anchors, and writer locks before every window.
        p.check()?;
        let wait_before = p.wait_epoch();
        state.anchors[0].verify_local()?;
        state.anchors[1].verify_local()?;
        if plan.job.lock_directories {
            commit.writers.verify_root(&state.roots[0])?;
            commit.writers.verify_root(&state.roots[1])?;
        }

        // Build contiguous parent-directory chunks, sub-splitting large flat directories
        // to `<= LOCAL_DELETE_CHUNK` in both parallel and sequential modes.
        let mut chunks: Vec<(usize, &[&Operation<'_>])> = Vec::new();
        let mut base = 0usize;
        for group in window.chunk_by(|a, b| a.path(t).parent() == b.path(t).parent()) {
            let mut offset = 0usize;
            for sub in group.chunks(LOCAL_DELETE_CHUNK) {
                chunks.push((base + offset, sub));
                offset += sub.len();
            }
            base += group.len();
        }

        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let ctx = {
            let src_root_fd =
                unix::open_verified_root(&state.roots[src], &state.anchors[src], use_openat2)?;
            let dst_root_fd =
                unix::open_verified_root(&state.roots[t], &state.anchors[t], use_openat2)?;
            let src_root_id = state.anchors[src].unix_dev_ino().with_context(|| {
                format!("比较后目录或挂载卷已改变：{}", state.roots[src].display())
            })?;
            let dst_root_id = state.anchors[t].unix_dev_ino().with_context(|| {
                format!("比较后目录或挂载卷已改变：{}", state.roots[t].display())
            })?;
            unix::WindowContext {
                src_root_fd,
                dst_root_fd,
                src_root_id,
                dst_root_id,
                #[cfg(target_os = "linux")]
                use_openat2,
            }
        };

        // Start the window timer AFTER anchor/lock checks and root FD opens so slow
        // setup cannot expire `recheck_after` before chunk 0 runs.
        let started = std::time::Instant::now();

        if can_parallel && chunks.len() > 1 {
            let signals = WindowSignals::default();
            let not_empty = AtomicUsize::new(0);
            let handled: Vec<AtomicBool> =
                (0..window.len()).map(|_| AtomicBool::new(false)).collect();
            let first_error: std::sync::Mutex<Option<(usize, DeleteFailure)>> =
                std::sync::Mutex::new(None);

            let record_error = |idx: usize, failure: DeleteFailure| {
                signals.stop.store(true, Release);
                let mut guard = first_error.lock_ok();
                merge_delete_error(&mut guard, idx, failure);
            };

            workers.for_policy(policy)?.install(|| {
                chunks.par_iter().for_each(|&(base_idx, chunk)| {
                    if signals.stop.load(Acquire) {
                        return;
                    }
                    if p.stopping() {
                        if let Err(err) = p.check() {
                            record_error(base_idx, DeleteFailure::Cancelled(err));
                        }
                        return;
                    }
                    if signals.wait_expired.load(Acquire) || p.wait_epoch() != wait_before {
                        signals.wait_expired.store(true, Release);
                        return;
                    }
                    if base_idx > 0 && signals.time_expired.load(Acquire) {
                        return;
                    }
                    let _file = p.track_with(|| plan.file_task(chunk[0]));
                    #[cfg(any(target_os = "linux", target_os = "macos"))]
                    let parent_rel = chunk[0]
                        .path(t)
                        .parent()
                        .filter(|dir| !dir.as_os_str().is_empty());

                    #[cfg(any(target_os = "linux", target_os = "macos"))]
                    let run_res = unix::run_chunk(
                        &ctx,
                        state,
                        src,
                        t,
                        parent_rel,
                        chunk,
                        commit,
                        p,
                        base_idx,
                        started,
                        recheck_after,
                        wait_before,
                        &signals,
                        |offset, outcome| match outcome {
                            ItemOutcome::Deleted => handled[base_idx + offset].store(true, Relaxed),
                            ItemOutcome::NotEmpty => {
                                not_empty.fetch_add(1, Relaxed);
                                handled[base_idx + offset].store(true, Relaxed);
                            }
                        },
                    );

                    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
                    let run_res = fallback::run_chunk(
                        state,
                        src,
                        t,
                        chunk,
                        p,
                        base_idx,
                        started,
                        recheck_after,
                        wait_before,
                        &signals,
                        |offset, outcome| match outcome {
                            ItemOutcome::Deleted => handled[base_idx + offset].store(true, Relaxed),
                            ItemOutcome::NotEmpty => {
                                not_empty.fetch_add(1, Relaxed);
                                handled[base_idx + offset].store(true, Relaxed);
                            }
                        },
                    );

                    if let Err((offset, failure)) = run_res {
                        record_error(base_idx + offset, failure);
                    }
                });
            });

            let skipped_non_empty = not_empty.load(Relaxed);
            totals.count -= skipped_non_empty;
            totals.remove -= skipped_non_empty;

            if let Some((failed_idx, failure)) = first_error.into_inner().unwrap() {
                match failure {
                    DeleteFailure::Cancelled(err) | DeleteFailure::Validation(err) => {
                        return Err(err);
                    }
                    DeleteFailure::Unlink(err) => {
                        if !plan.job.continue_on_error {
                            return Err(err);
                        }
                        let _ = plan.handle_delete_unlink_error(
                            window[failed_idx],
                            commit,
                            p,
                            err,
                            is_dir,
                        )?;
                        unreachable!("continue_on_error unlink handler always returns Err");
                    }
                }
            }

            if signals.time_expired.load(Acquire) || signals.wait_expired.load(Acquire) {
                let mut idx = 0usize;
                window.retain(|_| {
                    let keep = !handled[idx].load(Relaxed);
                    idx += 1;
                    keep
                });
            } else {
                debug_assert!(handled.iter().all(|h| h.load(Relaxed)));
                window.clear();
            }
        } else {
            let signals = WindowSignals::default();
            let mut processed = 0usize;

            'chunks: for &(base_idx, chunk) in &chunks {
                if signals.stop.load(Acquire)
                    || signals.wait_expired.load(Acquire)
                    || p.wait_epoch() != wait_before
                {
                    break;
                }
                if base_idx > 0 && signals.time_expired.load(Acquire) {
                    break;
                }
                let _file = p.track_with(|| plan.file_task(chunk[0]));
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                let parent_rel = chunk[0]
                    .path(t)
                    .parent()
                    .filter(|dir| !dir.as_os_str().is_empty());

                #[cfg(any(target_os = "linux", target_os = "macos"))]
                let run_res = unix::run_chunk(
                    &ctx,
                    state,
                    src,
                    t,
                    parent_rel,
                    chunk,
                    commit,
                    p,
                    base_idx,
                    started,
                    recheck_after,
                    wait_before,
                    &signals,
                    |_, outcome| {
                        if matches!(outcome, ItemOutcome::NotEmpty) {
                            totals.count -= 1;
                            totals.remove -= 1;
                        }
                        processed += 1;
                    },
                );

                #[cfg(not(any(target_os = "linux", target_os = "macos")))]
                let run_res = fallback::run_chunk(
                    state,
                    src,
                    t,
                    chunk,
                    p,
                    base_idx,
                    started,
                    recheck_after,
                    wait_before,
                    &signals,
                    |_, outcome| {
                        if matches!(outcome, ItemOutcome::NotEmpty) {
                            totals.count -= 1;
                            totals.remove -= 1;
                        }
                        processed += 1;
                    },
                );

                if let Err((offset, failure)) = run_res {
                    match failure {
                        DeleteFailure::Cancelled(err) | DeleteFailure::Validation(err) => {
                            return Err(err);
                        }
                        DeleteFailure::Unlink(err) => {
                            let op = chunk[offset];
                            if plan.handle_delete_unlink_error(op, commit, p, err, is_dir)? {
                                op.finish(p, None);
                            } else {
                                totals.count -= 1;
                                totals.remove -= 1;
                            }
                            processed += 1;
                            // A retry or prompt may have waited: force fresh anchor/lock checks.
                            break 'chunks;
                        }
                    }
                }
                if signals.wait_expired.load(Acquire) || signals.time_expired.load(Acquire) {
                    break;
                }
            }
            window.drain(..processed);
        }
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod unix {
    use super::*;
    use rustix::fd::{AsFd, BorrowedFd, OwnedFd};
    use rustix::fs::{AtFlags, FileType, Mode, OFlags};
    use rustix::io::Errno;
    use std::ffi::OsString;

    pub(super) struct WindowContext {
        pub(super) src_root_fd: OwnedFd,
        pub(super) dst_root_fd: OwnedFd,
        pub(super) src_root_id: (u64, u64),
        pub(super) dst_root_id: (u64, u64),
        #[cfg(target_os = "linux")]
        pub(super) use_openat2: bool,
    }

    pub(super) fn open_verified_root(
        path: &Path,
        anchor: &roots::Anchor,
        use_openat2: bool,
    ) -> Result<OwnedFd> {
        #[cfg(not(target_os = "linux"))]
        let _ = use_openat2;
        let expected = anchor
            .unix_dev_ino()
            .with_context(|| format!("比较后目录或挂载卷已改变：{}", path.display()))?;

        let open_fd = || -> Result<OwnedFd> {
            #[cfg(target_os = "linux")]
            if use_openat2 && !OPENAT2_UNAVAILABLE.load(Relaxed) {
                use rustix::fs::{CWD, ResolveFlags};
                loop {
                    match rustix::fs::openat2(
                        CWD,
                        path,
                        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                        Mode::empty(),
                        ResolveFlags::NO_SYMLINKS,
                    ) {
                        Ok(fd) => return Ok(fd),
                        Err(Errno::INTR) => continue,
                        Err(Errno::NOSYS | Errno::PERM) => {
                            OPENAT2_UNAVAILABLE.store(true, Relaxed);
                            break;
                        }
                        Err(Errno::LOOP) => {
                            return Err(std::io::Error::from(Errno::LOOP)).with_context(|| {
                                format!("路径含链接或特殊文件：{}", path.display())
                            });
                        }
                        Err(err) => {
                            return Err(std::io::Error::from(err))
                                .with_context(|| format!("无法打开根目录：{}", path.display()));
                        }
                    }
                }
            }
            ensure!(
                path.canonicalize().ok().as_deref() == Some(path),
                "比较后目录或挂载卷已改变：{}",
                path.display()
            );
            let fd = loop {
                match rustix::fs::open(
                    path,
                    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                    Mode::empty(),
                ) {
                    Ok(fd) => break fd,
                    Err(Errno::INTR) => continue,
                    Err(err) => {
                        return Err(std::io::Error::from(err))
                            .with_context(|| format!("无法打开根目录：{}", path.display()));
                    }
                }
            };
            ensure!(
                path.canonicalize().ok().as_deref() == Some(path),
                "比较后目录或挂载卷已改变：{}",
                path.display()
            );
            Ok(fd)
        };

        let fd = open_fd()?;
        let st = rustix::fs::fstat(&fd)?;
        let ft = FileType::from_raw_mode(st.st_mode);
        #[allow(clippy::unnecessary_cast)]
        let actual = (st.st_dev as u64, st.st_ino as u64);
        ensure!(
            ft == FileType::Directory && actual == expected,
            "比较后目录或挂载卷已改变：{}",
            path.display()
        );
        Ok(fd)
    }

    fn open_dir_nofollow(
        root_fd: BorrowedFd<'_>,
        rel: &Path,
    ) -> std::result::Result<OwnedFd, Errno> {
        let mut cur: Option<OwnedFd> = None;
        for comp in rel.components() {
            let Component::Normal(part) = comp else {
                return Err(Errno::INVAL);
            };
            let base = cur.as_ref().map_or(root_fd, AsFd::as_fd);
            let next = loop {
                match rustix::fs::openat(
                    base,
                    part,
                    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                    Mode::empty(),
                ) {
                    Ok(fd) => break fd,
                    Err(Errno::INTR) => continue,
                    Err(err) => return Err(err),
                }
            };
            cur = Some(next);
        }
        cur.ok_or(Errno::INVAL)
    }

    fn open_dst_parent(
        ctx: &WindowContext,
        dst_root: &Path,
        parent_rel: &Path,
    ) -> std::result::Result<OwnedFd, DeleteFailure> {
        #[cfg(target_os = "linux")]
        if ctx.use_openat2 && !OPENAT2_UNAVAILABLE.load(Relaxed) {
            use rustix::fs::ResolveFlags;
            loop {
                match rustix::fs::openat2(
                    &ctx.dst_root_fd,
                    parent_rel,
                    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                    Mode::empty(),
                    ResolveFlags::NO_SYMLINKS | ResolveFlags::BENEATH,
                ) {
                    Ok(fd) => return Ok(fd),
                    Err(Errno::INTR) => continue,
                    Err(Errno::NOSYS | Errno::PERM) => {
                        OPENAT2_UNAVAILABLE.store(true, Relaxed);
                        break;
                    }
                    Err(Errno::LOOP | Errno::XDEV) => {
                        return Err(DeleteFailure::Validation(anyhow::anyhow!(
                            "路径含链接或特殊文件：{}",
                            dst_root.join(parent_rel).display()
                        )));
                    }
                    Err(Errno::NOTDIR) => {
                        return Err(DeleteFailure::Validation(anyhow::anyhow!(
                            "父目录已改变：{}",
                            dst_root.join(parent_rel).display()
                        )));
                    }
                    Err(err) => {
                        return Err(DeleteFailure::Validation(anyhow::anyhow!(
                            "比较后路径已改变，请重新比较：{}（{}）",
                            dst_root.join(parent_rel).display(),
                            std::io::Error::from(err)
                        )));
                    }
                }
            }
        }
        match open_dir_nofollow(ctx.dst_root_fd.as_fd(), parent_rel) {
            Ok(fd) => Ok(fd),
            Err(Errno::LOOP) => Err(DeleteFailure::Validation(anyhow::anyhow!(
                "路径含链接或特殊文件：{}",
                dst_root.join(parent_rel).display()
            ))),
            Err(Errno::NOTDIR) => Err(DeleteFailure::Validation(anyhow::anyhow!(
                "父目录已改变：{}",
                dst_root.join(parent_rel).display()
            ))),
            Err(err) => Err(DeleteFailure::Validation(anyhow::anyhow!(
                "比较后路径已改变，请重新比较：{}（{}）",
                dst_root.join(parent_rel).display(),
                std::io::Error::from(err)
            ))),
        }
    }

    fn single_normal_component(rel: &Path) -> Option<&std::ffi::OsStr> {
        let mut comps = rel.components();
        let Component::Normal(first) = comps.next()? else {
            return None;
        };
        comps.next().is_none().then_some(first)
    }

    fn verify_dir_beneath_root(
        root_fd: BorrowedFd<'_>,
        rel: &Path,
        expected: (u64, u64),
        use_openat2: bool,
        full_display: &Path,
    ) -> std::result::Result<(), DeleteFailure> {
        #[cfg(not(target_os = "linux"))]
        let _ = use_openat2;

        // Fast path for depth-1 relative paths: 1 `statat(SYMLINK_NOFOLLOW)`, zero open/close.
        if let Some(name) = single_normal_component(rel) {
            let st = loop {
                match rustix::fs::statat(root_fd, name, AtFlags::SYMLINK_NOFOLLOW) {
                    Ok(st) => break st,
                    Err(Errno::INTR) => continue,
                    Err(err) => {
                        return Err(DeleteFailure::Validation(anyhow::anyhow!(
                            "比较后路径已改变，请重新比较：{}（{}）",
                            full_display.display(),
                            std::io::Error::from(err)
                        )));
                    }
                }
            };
            let ft = FileType::from_raw_mode(st.st_mode);
            #[allow(clippy::unnecessary_cast)]
            let actual = (st.st_dev as u64, st.st_ino as u64);
            if !ft.is_dir() || actual != expected {
                return Err(DeleteFailure::Validation(anyhow::anyhow!(
                    "比较后路径已改变，请重新比较：{}",
                    full_display.display()
                )));
            }
            return Ok(());
        }

        // Depth >= 2 on Linux with `openat2`: single atomic symlink-free resolution beneath root.
        #[cfg(target_os = "linux")]
        if use_openat2 && !OPENAT2_UNAVAILABLE.load(Relaxed) {
            use rustix::fs::ResolveFlags;
            loop {
                match rustix::fs::openat2(
                    root_fd,
                    rel,
                    OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                    Mode::empty(),
                    ResolveFlags::NO_SYMLINKS | ResolveFlags::BENEATH,
                ) {
                    Ok(fd) => {
                        let st = rustix::fs::fstat(&fd).map_err(|err| {
                            DeleteFailure::Validation(anyhow::anyhow!(
                                "比较后路径已改变，请重新比较：{}（{}）",
                                full_display.display(),
                                std::io::Error::from(err)
                            ))
                        })?;
                        let ft = FileType::from_raw_mode(st.st_mode);
                        #[allow(clippy::unnecessary_cast)]
                        let actual = (st.st_dev as u64, st.st_ino as u64);
                        if !ft.is_dir() || actual != expected {
                            return Err(DeleteFailure::Validation(anyhow::anyhow!(
                                "比较后路径已改变，请重新比较：{}",
                                full_display.display()
                            )));
                        }
                        return Ok(());
                    }
                    Err(Errno::INTR) => continue,
                    Err(Errno::NOSYS | Errno::PERM) => {
                        OPENAT2_UNAVAILABLE.store(true, Relaxed);
                        break;
                    }
                    Err(err) => {
                        return Err(DeleteFailure::Validation(anyhow::anyhow!(
                            "比较后路径已改变，请重新比较：{}（{}）",
                            full_display.display(),
                            std::io::Error::from(err)
                        )));
                    }
                }
            }
        }

        // Depth >= 2 on macOS / non-`openat2` Unix: walk intermediate components with
        // `openat(O_DIRECTORY | O_NOFOLLOW)` and verify the final component with `statat`.
        let mut cur: Option<OwnedFd> = None;
        let mut comps = rel.components().peekable();
        while let Some(comp) = comps.next() {
            let Component::Normal(part) = comp else {
                return Err(DeleteFailure::Validation(anyhow::anyhow!(
                    "比较后路径已改变，请重新比较：{}",
                    full_display.display()
                )));
            };
            let base = cur.as_ref().map_or(root_fd, AsFd::as_fd);
            if comps.peek().is_none() {
                let st = loop {
                    match rustix::fs::statat(base, part, AtFlags::SYMLINK_NOFOLLOW) {
                        Ok(st) => break st,
                        Err(Errno::INTR) => continue,
                        Err(err) => {
                            return Err(DeleteFailure::Validation(anyhow::anyhow!(
                                "比较后路径已改变，请重新比较：{}（{}）",
                                full_display.display(),
                                std::io::Error::from(err)
                            )));
                        }
                    }
                };
                let ft = FileType::from_raw_mode(st.st_mode);
                #[allow(clippy::unnecessary_cast)]
                let actual = (st.st_dev as u64, st.st_ino as u64);
                if !ft.is_dir() || actual != expected {
                    return Err(DeleteFailure::Validation(anyhow::anyhow!(
                        "比较后路径已改变，请重新比较：{}",
                        full_display.display()
                    )));
                }
                return Ok(());
            }
            let next = loop {
                match rustix::fs::openat(
                    base,
                    part,
                    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                    Mode::empty(),
                ) {
                    Ok(fd) => break fd,
                    Err(Errno::INTR) => continue,
                    Err(err) => {
                        return Err(DeleteFailure::Validation(anyhow::anyhow!(
                            "比较后路径已改变，请重新比较：{}（{}）",
                            full_display.display(),
                            std::io::Error::from(err)
                        )));
                    }
                }
            };
            cur = Some(next);
        }
        Err(DeleteFailure::Validation(anyhow::anyhow!(
            "比较后路径已改变，请重新比较：{}",
            full_display.display()
        )))
    }

    fn verify_root_path_identity(
        root: &Path,
        expected: (u64, u64),
        use_openat2: bool,
    ) -> std::result::Result<(), DeleteFailure> {
        #[cfg(not(target_os = "linux"))]
        let _ = use_openat2;

        #[cfg(target_os = "linux")]
        if use_openat2 && !OPENAT2_UNAVAILABLE.load(Relaxed) {
            use rustix::fs::{CWD, ResolveFlags};
            loop {
                match rustix::fs::openat2(
                    CWD,
                    root,
                    OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                    Mode::empty(),
                    ResolveFlags::NO_SYMLINKS,
                ) {
                    Ok(fd) => {
                        let st = rustix::fs::fstat(&fd).map_err(|err| {
                            DeleteFailure::Validation(anyhow::anyhow!(
                                "比较后路径已改变，请重新比较：{}（{}）",
                                root.display(),
                                std::io::Error::from(err)
                            ))
                        })?;
                        let ft = FileType::from_raw_mode(st.st_mode);
                        #[allow(clippy::unnecessary_cast)]
                        let actual = (st.st_dev as u64, st.st_ino as u64);
                        if ft != FileType::Directory || actual != expected {
                            return Err(DeleteFailure::Validation(anyhow::anyhow!(
                                "比较后路径已改变，请重新比较：{}",
                                root.display()
                            )));
                        }
                        return Ok(());
                    }
                    Err(Errno::INTR) => continue,
                    Err(Errno::NOSYS | Errno::PERM) => {
                        OPENAT2_UNAVAILABLE.store(true, Relaxed);
                        break;
                    }
                    Err(err) => {
                        return Err(DeleteFailure::Validation(anyhow::anyhow!(
                            "比较后路径已改变，请重新比较：{}（{}）",
                            root.display(),
                            std::io::Error::from(err)
                        )));
                    }
                }
            }
        }

        use std::os::unix::fs::MetadataExt;
        let meta = fs::symlink_metadata(root).map_err(|err| {
            DeleteFailure::Validation(anyhow::anyhow!(
                "比较后路径已改变，请重新比较：{}（{err}）",
                root.display()
            ))
        })?;
        if special(&meta)
            || !meta.is_dir()
            || (meta.dev(), meta.ino()) != expected
            || root.canonicalize().ok().as_deref() != Some(root)
        {
            return Err(DeleteFailure::Validation(anyhow::anyhow!(
                "比较后路径已改变，请重新比较：{}",
                root.display()
            )));
        }
        Ok(())
    }

    pub(super) enum SrcProbe {
        Root,
        MissingRootChild(OsString),
        MissingBelow {
            ancestor_fd: OwnedFd,
            ancestor_dev: u64,
            ancestor_ino: u64,
            ancestor_rel: PathBuf,
            ancestor_full: PathBuf,
            missing_comp: OsString,
        },
        ParentExists {
            parent_fd: OwnedFd,
            parent_dev: u64,
            parent_ino: u64,
            parent_rel: PathBuf,
            parent_full: PathBuf,
        },
    }

    pub(super) fn prepare_src_probe(
        src_root_fd: BorrowedFd<'_>,
        src_root: &Path,
        parent_rel: Option<&Path>,
    ) -> std::result::Result<SrcProbe, DeleteFailure> {
        let Some(parent) = parent_rel else {
            return Ok(SrcProbe::Root);
        };
        let mut cur: Option<OwnedFd> = None;
        let mut existing_rel = PathBuf::new();
        for comp in parent.components() {
            let Component::Normal(part) = comp else {
                return Err(DeleteFailure::Validation(anyhow::anyhow!(
                    "比较后路径已改变，请重新比较：{}",
                    src_root.join(parent).display()
                )));
            };
            let base = cur.as_ref().map_or(src_root_fd, AsFd::as_fd);
            let next = loop {
                match rustix::fs::openat(
                    base,
                    part,
                    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                    Mode::empty(),
                ) {
                    Ok(fd) => break Ok(fd),
                    Err(Errno::INTR) => continue,
                    Err(err) => break Err(err),
                }
            };
            match next {
                Ok(fd) => {
                    existing_rel.push(part);
                    cur = Some(fd);
                }
                Err(Errno::NOENT) => {
                    return match cur {
                        None => Ok(SrcProbe::MissingRootChild(part.to_owned())),
                        Some(ancestor_fd) => {
                            let st = rustix::fs::fstat(&ancestor_fd).map_err(|e| {
                                DeleteFailure::Validation(std::io::Error::from(e).into())
                            })?;
                            #[allow(clippy::unnecessary_cast)]
                            let (ancestor_dev, ancestor_ino) = (st.st_dev as u64, st.st_ino as u64);
                            Ok(SrcProbe::MissingBelow {
                                ancestor_fd,
                                ancestor_dev,
                                ancestor_ino,
                                ancestor_full: src_root.join(&existing_rel),
                                ancestor_rel: existing_rel,
                                missing_comp: part.to_owned(),
                            })
                        }
                    };
                }
                Err(Errno::LOOP) => {
                    existing_rel.push(part);
                    return Err(DeleteFailure::Validation(anyhow::anyhow!(
                        "路径含链接或特殊文件：{}",
                        src_root.join(&existing_rel).display()
                    )));
                }
                Err(Errno::NOTDIR) => {
                    existing_rel.push(part);
                    return Err(DeleteFailure::Validation(anyhow::anyhow!(
                        "父目录已改变：{}",
                        src_root.join(&existing_rel).display()
                    )));
                }
                Err(err) => {
                    existing_rel.push(part);
                    return Err(DeleteFailure::Validation(anyhow::anyhow!(
                        "无法核对来源路径：{}（{}）",
                        src_root.join(&existing_rel).display(),
                        std::io::Error::from(err)
                    )));
                }
            }
        }
        let parent_fd = cur.expect("non-empty parent always opens at least one component");
        let st = rustix::fs::fstat(&parent_fd)
            .map_err(|e| DeleteFailure::Validation(std::io::Error::from(e).into()))?;
        #[allow(clippy::unnecessary_cast)]
        let (parent_dev, parent_ino) = (st.st_dev as u64, st.st_ino as u64);
        Ok(SrcProbe::ParentExists {
            parent_fd,
            parent_dev,
            parent_ino,
            parent_rel: parent.to_owned(),
            parent_full: src_root.join(parent),
        })
    }

    fn check_statat_absent(
        dir_fd: BorrowedFd<'_>,
        name: &std::ffi::OsStr,
        src_root: &Path,
        src_rel: &Path,
    ) -> std::result::Result<(), DeleteFailure> {
        loop {
            match rustix::fs::statat(dir_fd, name, AtFlags::SYMLINK_NOFOLLOW) {
                Err(Errno::INTR) => continue,
                Err(Errno::NOENT) => return Ok(()),
                Ok(_) => {
                    return Err(DeleteFailure::Validation(anyhow::anyhow!(
                        "比较后路径已改变，请重新比较：{}",
                        src_root.join(src_rel).display()
                    )));
                }
                Err(err) => {
                    return Err(DeleteFailure::Validation(anyhow::anyhow!(
                        "无法核对来源路径：{}（{}）",
                        src_root.join(src_rel).display(),
                        std::io::Error::from(err)
                    )));
                }
            }
        }
    }

    pub(super) fn check_source_absent_with_probe(
        src_root_fd: BorrowedFd<'_>,
        src_root: &Path,
        probe: &SrcProbe,
        expected_parent: Option<&Path>,
        src_rel: &Path,
    ) -> std::result::Result<(), DeleteFailure> {
        let actual_parent = src_rel.parent().filter(|p| !p.as_os_str().is_empty());
        if actual_parent != expected_parent {
            let fresh = prepare_src_probe(src_root_fd, src_root, actual_parent)?;
            return check_source_absent_with_probe(
                src_root_fd,
                src_root,
                &fresh,
                actual_parent,
                src_rel,
            );
        }
        match probe {
            SrcProbe::Root => {
                let leaf = src_rel.file_name().expect("validated leaf");
                check_statat_absent(src_root_fd, leaf, src_root, src_rel)
            }
            SrcProbe::MissingRootChild(comp) => {
                check_statat_absent(src_root_fd, comp, src_root, src_rel)
            }
            SrcProbe::MissingBelow {
                ancestor_fd,
                ancestor_dev,
                ancestor_ino,
                ancestor_rel,
                ancestor_full,
                missing_comp,
            } => {
                verify_dir_beneath_root(
                    src_root_fd,
                    ancestor_rel,
                    (*ancestor_dev, *ancestor_ino),
                    false,
                    ancestor_full,
                )?;
                check_statat_absent(ancestor_fd.as_fd(), missing_comp, src_root, src_rel)
            }
            SrcProbe::ParentExists {
                parent_fd,
                parent_dev,
                parent_ino,
                parent_rel,
                parent_full,
            } => {
                let leaf = src_rel.file_name().expect("validated leaf");
                verify_dir_beneath_root(
                    src_root_fd,
                    parent_rel,
                    (*parent_dev, *parent_ino),
                    false,
                    parent_full,
                )?;
                check_statat_absent(parent_fd.as_fd(), leaf, src_root, src_rel)
            }
        }
    }

    #[cfg(target_os = "linux")]
    fn check_source_absent_openat2(
        src_root_fd: BorrowedFd<'_>,
        src_root: &Path,
        src_rel: &Path,
    ) -> std::result::Result<bool, DeleteFailure> {
        use rustix::fs::ResolveFlags;
        loop {
            match rustix::fs::openat2(
                src_root_fd,
                src_rel,
                OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
                ResolveFlags::NO_SYMLINKS | ResolveFlags::BENEATH,
            ) {
                Err(Errno::INTR) => continue,
                Err(Errno::NOENT) => return Ok(true),
                Ok(_fd) => {
                    return Err(DeleteFailure::Validation(anyhow::anyhow!(
                        "比较后路径已改变，请重新比较：{}",
                        src_root.join(src_rel).display()
                    )));
                }
                Err(Errno::NOSYS | Errno::PERM) => {
                    OPENAT2_UNAVAILABLE.store(true, Relaxed);
                    return Ok(false);
                }
                Err(Errno::NOTDIR) => {
                    return Err(DeleteFailure::Validation(anyhow::anyhow!(
                        "父目录已改变：{}",
                        src_root.join(src_rel).display()
                    )));
                }
                Err(Errno::LOOP | Errno::XDEV) => {
                    return Err(DeleteFailure::Validation(anyhow::anyhow!(
                        "路径含链接或特殊文件：{}",
                        src_root.join(src_rel).display()
                    )));
                }
                Err(err) => {
                    return Err(DeleteFailure::Validation(anyhow::anyhow!(
                        "无法核对来源路径：{}（{}）",
                        src_root.join(src_rel).display(),
                        std::io::Error::from(err)
                    )));
                }
            }
        }
    }

    fn verify_target_stat(
        st: &rustix::fs::Stat,
        stamp: &Stamp,
        parent_dev: u64,
        commit: &Commit<'_>,
        dst_root: &Path,
        dst_rel: &Path,
    ) -> std::result::Result<(), DeleteFailure> {
        #[cfg(target_os = "linux")]
        {
            #[allow(clippy::unnecessary_cast)]
            let entry_dev = st.st_dev as u64;
            if entry_dev != parent_dev {
                commit.note_if_untrusted_dev(entry_dev);
            }
        }
        #[cfg(not(target_os = "linux"))]
        let _ = (parent_dev, commit);
        let ft = FileType::from_raw_mode(st.st_mode);
        let type_ok = if stamp.dir { ft.is_dir() } else { ft.is_file() };
        if !type_ok {
            if ft.is_symlink() || (!ft.is_file() && !ft.is_dir()) {
                return Err(DeleteFailure::Validation(anyhow::anyhow!(
                    "路径含链接或特殊文件：{}",
                    dst_root.join(dst_rel).display()
                )));
            }
            return Err(DeleteFailure::Validation(anyhow::anyhow!(
                "比较后路径已改变，请重新比较：{}",
                dst_root.join(dst_rel).display()
            )));
        }
        if let Some(expected_id) = stamp.file_id.or(stamp.extra().preview_id) {
            #[allow(clippy::unnecessary_cast)]
            let current = std::num::NonZeroU64::new(st.st_ino as u64);
            if current != Some(expected_id) {
                return Err(DeleteFailure::Validation(anyhow::anyhow!(
                    "比较后文件已被替换，请重新比较：{}",
                    dst_root.join(dst_rel).display()
                )));
            }
        }
        if !stamp.dir {
            let Ok(actual_size) = u64::try_from(st.st_size) else {
                return Err(DeleteFailure::Validation(anyhow::anyhow!(
                    "比较后路径已改变，请重新比较：{}",
                    dst_root.join(dst_rel).display()
                )));
            };
            #[allow(clippy::unnecessary_cast)]
            let Some(modified) =
                timestamp::from_unix_timespec(st.st_mtime as i64, st.st_mtime_nsec as i64)
            else {
                return Err(DeleteFailure::Validation(anyhow::anyhow!(
                    "比较后路径已改变，请重新比较：{}",
                    dst_root.join(dst_rel).display()
                )));
            };
            let now = Stamp::local(false, actual_size, modified, None);
            if actual_size != stamp.size || !now.same_time(stamp) {
                return Err(DeleteFailure::Validation(anyhow::anyhow!(
                    "比较后路径已改变，请重新比较：{}",
                    dst_root.join(dst_rel).display()
                )));
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn run_chunk(
        ctx: &WindowContext,
        state: &PairState,
        src: usize,
        t: usize,
        parent_rel: Option<&Path>,
        chunk: &[&Operation<'_>],
        commit: &Commit<'_>,
        p: &Progress,
        base_idx: usize,
        started: std::time::Instant,
        recheck_after: Duration,
        wait_before: u64,
        signals: &WindowSignals,
        mut on_item: impl FnMut(usize, ItemOutcome),
    ) -> std::result::Result<(), (usize, DeleteFailure)> {
        if chunk.is_empty() {
            return Ok(());
        }
        // Check cancellation, pause/wait_epoch, and expiry BEFORE opening any parent FD
        // so a pending cancel/lock-loss or post-pause stale root is never misreported as
        // a Validation error.
        if signals.stop.load(Acquire) {
            return Ok(());
        }
        if p.stopping()
            && let Err(err) = p.check()
        {
            return Err((0, DeleteFailure::Cancelled(err)));
        }
        if signals.wait_expired.load(Acquire) || p.wait_epoch() != wait_before {
            signals.wait_expired.store(true, Release);
            return Ok(());
        }
        if base_idx > 0 && signals.time_expired.load(Acquire) {
            return Ok(());
        }
        if let Err(err) = p.check() {
            return Err((0, DeleteFailure::Cancelled(err)));
        }
        if signals.wait_expired.load(Acquire) || p.wait_epoch() != wait_before {
            signals.wait_expired.store(true, Release);
            return Ok(());
        }

        let (owned_dst_parent, (parent_dev, parent_ino)) = match parent_rel {
            Some(rel) => {
                let fd = open_dst_parent(ctx, &state.roots[t], rel).map_err(|e| (0, e))?;
                let st = rustix::fs::fstat(&fd)
                    .map_err(|e| (0, DeleteFailure::Validation(std::io::Error::from(e).into())))?;
                #[allow(clippy::unnecessary_cast)]
                let id = (st.st_dev as u64, st.st_ino as u64);
                (Some(fd), id)
            }
            None => (None, ctx.dst_root_id),
        };
        let dst_parent_fd = owned_dst_parent
            .as_ref()
            .map_or(ctx.dst_root_fd.as_fd(), AsFd::as_fd);
        let parent_full = parent_rel.map(|rel| state.roots[t].join(rel));
        #[cfg(target_os = "linux")]
        commit.note_if_untrusted_dev(parent_dev);

        let src_parent_rel = chunk[0]
            .path(src)
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty());
        let mut src_probe: Option<SrcProbe> = None;

        for (offset, &op) in chunk.iter().enumerate() {
            if signals.stop.load(Acquire) {
                return Ok(());
            }
            if p.stopping()
                && let Err(err) = p.check()
            {
                return Err((offset, DeleteFailure::Cancelled(err)));
            }
            if signals.wait_expired.load(Acquire) || p.wait_epoch() != wait_before {
                signals.wait_expired.store(true, Release);
                return Ok(());
            }
            if base_idx + offset > 0
                && (signals.time_expired.load(Acquire) || started.elapsed() >= recheck_after)
            {
                signals.time_expired.store(true, Release);
                return Ok(());
            }
            if let Err(err) = p.check() {
                return Err((offset, DeleteFailure::Cancelled(err)));
            }
            if signals.wait_expired.load(Acquire) || p.wait_epoch() != wait_before {
                signals.wait_expired.store(true, Release);
                return Ok(());
            }

            let src_rel = op.path(src);
            #[cfg(target_os = "linux")]
            let src_checked = if ctx.use_openat2 && !OPENAT2_UNAVAILABLE.load(Relaxed) {
                check_source_absent_openat2(ctx.src_root_fd.as_fd(), &state.roots[src], src_rel)
                    .map_err(|e| (offset, e))?
            } else {
                false
            };
            #[cfg(not(target_os = "linux"))]
            let src_checked = false;
            if !src_checked {
                if src_probe.is_none() {
                    src_probe = Some(
                        prepare_src_probe(
                            ctx.src_root_fd.as_fd(),
                            &state.roots[src],
                            src_parent_rel,
                        )
                        .map_err(|e| (offset, e))?,
                    );
                }
                check_source_absent_with_probe(
                    ctx.src_root_fd.as_fd(),
                    &state.roots[src],
                    src_probe.as_ref().unwrap(),
                    src_parent_rel,
                    src_rel,
                )
                .map_err(|e| (offset, e))?;
            }

            let dst_rel = op.path(t);
            let leaf = dst_rel.file_name().expect("validated leaf");
            let st = loop {
                match rustix::fs::statat(dst_parent_fd, leaf, AtFlags::SYMLINK_NOFOLLOW) {
                    Ok(st) => break st,
                    Err(Errno::INTR) => continue,
                    Err(err) => {
                        return Err((
                            offset,
                            DeleteFailure::Validation(anyhow::anyhow!(
                                "比较后路径已改变，请重新比较：{}（{}）",
                                state.roots[t].join(dst_rel).display(),
                                std::io::Error::from(err)
                            )),
                        ));
                    }
                }
            };
            let stamp = op.entry_stamp(t);
            verify_target_stat(&st, stamp, parent_dev, commit, &state.roots[t], dst_rel)
                .map_err(|e| (offset, e))?;

            #[cfg(target_os = "linux")]
            let use_openat2 = ctx.use_openat2;
            #[cfg(not(target_os = "linux"))]
            let use_openat2 = false;

            // Guard against `src_root`, `dst_root`, or `dst_parent_fd` being renamed,
            // replaced, mounted over, or traversed through an ancestor symlink after the
            // window/chunk opened its directory FDs.
            verify_root_path_identity(&state.roots[src], ctx.src_root_id, use_openat2)
                .map_err(|e| (offset, e))?;
            verify_root_path_identity(&state.roots[t], ctx.dst_root_id, use_openat2)
                .map_err(|e| (offset, e))?;
            if let (Some(rel), Some(full_dir)) = (parent_rel, parent_full.as_deref()) {
                verify_dir_beneath_root(
                    ctx.dst_root_fd.as_fd(),
                    rel,
                    (parent_dev, parent_ino),
                    use_openat2,
                    full_dir,
                )
                .map_err(|e| (offset, e))?;
            }

            let outcome = if stamp.dir {
                loop {
                    match rustix::fs::unlinkat(dst_parent_fd, leaf, AtFlags::REMOVEDIR) {
                        Ok(()) => {
                            op.finish(p, None);
                            break ItemOutcome::Deleted;
                        }
                        Err(Errno::INTR) => continue,
                        Err(Errno::NOTEMPTY | Errno::EXIST) => break ItemOutcome::NotEmpty,
                        Err(err) => {
                            return Err((
                                offset,
                                DeleteFailure::Unlink(
                                    anyhow::Error::from(std::io::Error::from(err)).context(
                                        format!(
                                            "无法删除目录 {}",
                                            state.roots[t].join(dst_rel).display()
                                        ),
                                    ),
                                ),
                            ));
                        }
                    }
                }
            } else {
                loop {
                    match rustix::fs::unlinkat(dst_parent_fd, leaf, AtFlags::empty()) {
                        Ok(()) => {
                            op.finish(p, None);
                            break ItemOutcome::Deleted;
                        }
                        Err(Errno::INTR) => continue,
                        Err(err) => {
                            return Err((
                                offset,
                                DeleteFailure::Unlink(
                                    anyhow::Error::from(std::io::Error::from(err)).context(
                                        format!(
                                            "无法删除：{}",
                                            state.roots[t].join(dst_rel).display()
                                        ),
                                    ),
                                ),
                            ));
                        }
                    }
                }
            };
            on_item(offset, outcome);
        }
        Ok(())
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod fallback {
    use super::*;

    fn verify_source_absent_live(
        root: &Path,
        rel: &Path,
    ) -> std::result::Result<(), DeleteFailure> {
        if !check_parents(root, rel, false).map_err(DeleteFailure::Validation)? {
            return Ok(());
        }
        let full = root.join(rel);
        match leaf_metadata(&full, false).map_err(DeleteFailure::Validation)? {
            None => Ok(()),
            Some(_) => Err(DeleteFailure::Validation(anyhow::anyhow!(
                "比较后路径已改变，请重新比较：{}",
                full.display()
            ))),
        }
    }

    fn verify_target_entry(
        root: &Path,
        rel: &Path,
        stamp: &Stamp,
    ) -> std::result::Result<(), DeleteFailure> {
        if !check_parents(root, rel, false).map_err(DeleteFailure::Validation)? {
            return Err(DeleteFailure::Validation(anyhow::anyhow!(
                "比较后路径已改变，请重新比较：{}",
                root.join(rel).display()
            )));
        }
        let full = root.join(rel);
        let expected_id = stamp.file_id.or(stamp.extra().preview_id);
        #[cfg(windows)]
        let (meta, id) = match file_id::entry_meta_and_id(&full, stamp.dir) {
            Ok((m, id)) => {
                if special(&m) {
                    return Err(DeleteFailure::Validation(anyhow::anyhow!(
                        "路径含链接或特殊文件：{}",
                        full.display()
                    )));
                }
                (m, id)
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                return Err(DeleteFailure::Validation(anyhow::anyhow!(
                    "比较后路径已改变，请重新比较：{}",
                    full.display()
                )));
            }
            Err(_) => {
                let m = leaf_metadata(&full, false)
                    .map_err(DeleteFailure::Validation)?
                    .ok_or_else(|| {
                        DeleteFailure::Validation(anyhow::anyhow!(
                            "比较后路径已改变，请重新比较：{}",
                            full.display()
                        ))
                    })?;
                let id = if expected_id.is_some() {
                    if stamp.dir {
                        file_id::dir_at(&full)
                    } else {
                        file_id::exact_at(&full)
                    }
                } else {
                    None
                };
                (m, id)
            }
        };
        #[cfg(not(windows))]
        let (meta, id) = {
            let m = leaf_metadata(&full, false)
                .map_err(DeleteFailure::Validation)?
                .ok_or_else(|| {
                    DeleteFailure::Validation(anyhow::anyhow!(
                        "比较后路径已改变，请重新比较：{}",
                        full.display()
                    ))
                })?;
            #[cfg(unix)]
            let id = {
                use std::os::unix::fs::MetadataExt;
                std::num::NonZeroU64::new(m.ino())
            };
            #[cfg(not(unix))]
            let id: FileId = None;
            (m, id)
        };

        let now = Stamp::read_entry(&full, &meta).map_err(DeleteFailure::Validation)?;
        if let Some(expected_id) = expected_id
            && id != Some(expected_id)
        {
            return Err(DeleteFailure::Validation(anyhow::anyhow!(
                "比较后文件已被替换，请重新比较：{}",
                full.display()
            )));
        }
        if !now.same(stamp) {
            return Err(DeleteFailure::Validation(anyhow::anyhow!(
                "比较后路径已改变，请重新比较：{}",
                full.display()
            )));
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn run_chunk(
        state: &PairState,
        src: usize,
        t: usize,
        chunk: &[&Operation<'_>],
        p: &Progress,
        base_idx: usize,
        started: std::time::Instant,
        recheck_after: Duration,
        wait_before: u64,
        signals: &WindowSignals,
        mut on_item: impl FnMut(usize, ItemOutcome),
    ) -> std::result::Result<(), (usize, DeleteFailure)> {
        for (offset, &op) in chunk.iter().enumerate() {
            if signals.stop.load(Acquire) {
                return Ok(());
            }
            if p.stopping()
                && let Err(err) = p.check()
            {
                return Err((offset, DeleteFailure::Cancelled(err)));
            }
            if signals.wait_expired.load(Acquire) || p.wait_epoch() != wait_before {
                signals.wait_expired.store(true, Release);
                return Ok(());
            }
            if base_idx + offset > 0
                && (signals.time_expired.load(Acquire) || started.elapsed() >= recheck_after)
            {
                signals.time_expired.store(true, Release);
                return Ok(());
            }
            if let Err(err) = p.check() {
                return Err((offset, DeleteFailure::Cancelled(err)));
            }
            if signals.wait_expired.load(Acquire) || p.wait_epoch() != wait_before {
                signals.wait_expired.store(true, Release);
                return Ok(());
            }
            verify_source_absent_live(&state.roots[src], op.path(src)).map_err(|e| (offset, e))?;

            let dst_rel = op.path(t);
            let stamp = op.entry_stamp(t);
            verify_target_entry(&state.roots[t], dst_rel, stamp).map_err(|e| (offset, e))?;
            let full_target = state.roots[t].join(dst_rel);

            let outcome = if stamp.dir {
                let removed = match fs::remove_dir(&full_target) {
                    #[cfg(windows)]
                    Err(e) if e.kind() == ErrorKind::PermissionDenied => {
                        transfer::clear_readonly(&full_target);
                        fs::remove_dir(&full_target)
                    }
                    other => other,
                };
                match removed {
                    Ok(()) => {
                        op.finish(p, None);
                        ItemOutcome::Deleted
                    }
                    Err(e) if e.kind() == ErrorKind::DirectoryNotEmpty => ItemOutcome::NotEmpty,
                    Err(e) => {
                        return Err((
                            offset,
                            DeleteFailure::Unlink(
                                anyhow::Error::from(e)
                                    .context(format!("无法删除目录 {}", full_target.display())),
                            ),
                        ));
                    }
                }
            } else {
                let removed = match fs::remove_file(&full_target) {
                    #[cfg(windows)]
                    Err(e) if e.kind() == ErrorKind::PermissionDenied => {
                        transfer::clear_readonly(&full_target);
                        fs::remove_file(&full_target)
                    }
                    other => other,
                };
                match removed {
                    Ok(()) => {
                        op.finish(p, None);
                        ItemOutcome::Deleted
                    }
                    Err(e) => {
                        return Err((
                            offset,
                            DeleteFailure::Unlink(
                                anyhow::Error::from(e)
                                    .context(format!("无法删除：{}", full_target.display())),
                            ),
                        ));
                    }
                }
            };
            on_item(offset, outcome);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::Medium;

    fn local_job(left: &Path, right: &Path, mode: Mode) -> Job {
        let mut job = Job {
            mode,
            ..Default::default()
        };
        job.protection.deletion = Deletion::Permanent;
        job.pairs[0] = crate::model::Pair {
            local: crate::model::Overrides::default(),
            left: left.display().to_string(),
            right: right.display().to_string(),
        };
        job.pairs[0].local.io.left = Medium::Ssd;
        job.pairs[0].local.io.right = Medium::Ssd;
        job.pairs[0].local.io.workers = 4;
        job
    }

    #[test]
    fn bulk_local_permanent_delete_across_depths_preserves_non_empty_and_updates_history() {
        let tmp = tempfile::tempdir().unwrap();
        let left = tmp.path().join("left");
        let right = tmp.path().join("right");
        let data = tmp.path().join("data");
        fs::create_dir(&left).unwrap();
        fs::create_dir(&right).unwrap();

        // Build multi-depth tree + wide flat directory (> LOCAL_DELETE_CHUNK = 256).
        for d in 0..6 {
            let sub = left.join(format!("tree_{d}/nested/deep"));
            fs::create_dir_all(&sub).unwrap();
            for f in 0..12 {
                fs::write(sub.join(format!("f_{f:02}.txt")), format!("d{d}-f{f}")).unwrap();
            }
            fs::write(left.join(format!("tree_{d}/mid.txt")), format!("mid-{d}")).unwrap();
        }
        fs::create_dir(left.join("flat")).unwrap();
        for i in 0..310 {
            fs::write(left.join(format!("flat/item_{i:03}.dat")), format!("v{i}")).unwrap();
        }
        fs::create_dir(left.join("keep_nonempty")).unwrap();
        fs::write(left.join("keep_nonempty/synced.txt"), "gone-later").unwrap();

        let mut job = local_job(&left, &right, Mode::TwoWay);
        job.filters.exclude = "*.keep".into();
        let p = Progress::default();
        compare(job.clone(), &data, &p).unwrap().apply(&p).unwrap();

        // Remove the synced files/trees on left first so `compare()` plans deleting all
        // directories too; then add excluded `*.keep` files on right AFTER compare so
        // `unlinkat(REMOVEDIR)` hits `ENOTEMPTY` at apply time!
        for d in 0..6 {
            fs::remove_dir_all(left.join(format!("tree_{d}"))).unwrap();
        }
        fs::remove_dir_all(left.join("flat")).unwrap();
        fs::remove_dir_all(left.join("keep_nonempty")).unwrap();

        let plan = compare(job.clone(), &data, &p).unwrap();
        let expected_planned = Totals::calculate(&plan.rows);
        assert!(expected_planned.remove > 350);

        fs::write(right.join("keep_nonempty/local.keep"), "stay").unwrap();
        fs::write(right.join("tree_0/nested/pin.keep"), "stay").unwrap();

        p.start_pass();
        let done = plan.apply(&p).unwrap();
        // `keep_nonempty`, `tree_0`, and `tree_0/nested` are non-empty (excluded *.keep files
        // live inside them), so `rmdir` returns ENOTEMPTY and leaves them intact.
        assert!(right.join("keep_nonempty/local.keep").exists());
        assert!(!right.join("keep_nonempty/synced.txt").exists());
        assert!(right.join("tree_0/nested/pin.keep").exists());
        assert!(!right.join("tree_0/nested/deep").exists());
        assert!(!right.join("tree_0/mid.txt").exists());
        for d in 1..6 {
            assert!(!right.join(format!("tree_{d}")).exists());
        }
        assert!(!right.join("flat").exists());

        assert_eq!(done.count as u64, p.done.load(Relaxed));
        assert_eq!(done.remove, done.count);
        assert_eq!(done.remove, expected_planned.remove - 3);

        // Next TwoWay compare must show 0 active actions (deleted items retired from history,
        // non-empty dirs not re-created on left!).
        let next = compare(job, &data, &p).unwrap();
        assert_eq!(Totals::calculate(&next.rows).count, 0);
        assert!(!left.join("keep_nonempty").exists());
        assert!(!left.join("tree_0").exists());
    }

    #[test]
    fn bulk_local_delete_works_with_single_worker_hdd_and_can_prompt() {
        for (workers, prompt) in [(1u8, false), (4u8, true)] {
            let tmp = tempfile::tempdir().unwrap();
            let left = tmp.path().join("left");
            let right = tmp.path().join("right");
            let data = tmp.path().join("data");
            fs::create_dir(&left).unwrap();
            fs::create_dir_all(right.join("a")).unwrap();
            fs::create_dir_all(right.join("b")).unwrap();
            for i in 0..8 {
                fs::write(right.join(format!("a/f{i}.txt")), "x").unwrap();
                fs::write(right.join(format!("b/g{i}.txt")), "y").unwrap();
            }

            let mut job = local_job(&left, &right, Mode::Mirror);
            job.pairs[0].local.io.workers = workers;
            if workers == 1 {
                job.pairs[0].local.io.left = Medium::Hdd;
                job.pairs[0].local.io.right = Medium::Hdd;
            }
            let p = Progress::default();
            if prompt {
                p.enable_questions();
            }
            let plan = compare(job, &data, &p).unwrap();
            let totals = plan.apply(&p).unwrap();
            assert_eq!(totals.remove, 18); // 16 files + 2 dirs
            assert_eq!(p.done.load(Relaxed), 18);
            assert!(!right.join("a").exists());
            assert!(!right.join("b").exists());
        }
    }

    #[cfg(unix)]
    #[test]
    fn fast_delete_rejects_target_parent_and_leaf_symlink_swap() {
        // Case 1: target parent dir swapped to symlink pointing outside.
        {
            let tmp = tempfile::tempdir().unwrap();
            let left = tmp.path().join("left");
            let right = tmp.path().join("right");
            let outside = tmp.path().join("outside");
            let data = tmp.path().join("data");
            fs::create_dir(&left).unwrap();
            fs::create_dir_all(right.join("sub")).unwrap();
            fs::create_dir(&outside).unwrap();
            for i in 0..4 {
                fs::write(right.join(format!("sub/f{i}.txt")), format!("r{i}")).unwrap();
                fs::write(outside.join(format!("f{i}.txt")), format!("out{i}")).unwrap();
            }
            let job = local_job(&left, &right, Mode::Mirror);
            let p = Progress::default();
            let plan = compare(job, &data, &p).unwrap();

            fs::remove_dir_all(right.join("sub")).unwrap();
            std::os::unix::fs::symlink(&outside, right.join("sub")).unwrap();

            let err = plan.apply(&p).err().expect("parent symlink swap must fail");
            let msg = format!("{err:#}");
            assert!(
                msg.contains("链接") || msg.contains("父目录") || msg.contains("路径已改变"),
                "unexpected error: {msg}"
            );
            for i in 0..4 {
                assert_eq!(
                    fs::read_to_string(outside.join(format!("f{i}.txt"))).unwrap(),
                    format!("out{i}")
                );
            }
        }

        // Case 2: target leaf regular file replaced by symlink.
        {
            let tmp = tempfile::tempdir().unwrap();
            let left = tmp.path().join("left");
            let right = tmp.path().join("right");
            let outside = tmp.path().join("victim.txt");
            let data = tmp.path().join("data");
            fs::create_dir(&left).unwrap();
            fs::create_dir_all(right.join("sub")).unwrap();
            fs::write(&outside, "precious").unwrap();
            for i in 0..4 {
                fs::write(right.join(format!("sub/f{i}.txt")), "bye").unwrap();
            }
            let job = local_job(&left, &right, Mode::Mirror);
            let p = Progress::default();
            let plan = compare(job, &data, &p).unwrap();

            fs::remove_file(right.join("sub/f2.txt")).unwrap();
            std::os::unix::fs::symlink(&outside, right.join("sub/f2.txt")).unwrap();

            let err = plan.apply(&p).err().expect("leaf symlink swap must fail");
            assert!(
                format!("{err:#}").contains("链接") || format!("{err:#}").contains("路径已改变"),
                "unexpected error: {err:#}"
            );
            assert!(right.join("sub/f2.txt").is_symlink());
            assert_eq!(fs::read_to_string(&outside).unwrap(), "precious");
        }

        // Case 3: target leaf empty directory replaced by symlink to outside directory.
        {
            let tmp = tempfile::tempdir().unwrap();
            let left = tmp.path().join("left");
            let right = tmp.path().join("right");
            let outside_dir = tmp.path().join("outside_dir");
            let data = tmp.path().join("data");
            fs::create_dir(&left).unwrap();
            fs::create_dir_all(right.join("d1")).unwrap();
            fs::create_dir_all(right.join("d2")).unwrap();
            fs::create_dir(&outside_dir).unwrap();
            let job = local_job(&left, &right, Mode::Mirror);
            let p = Progress::default();
            let plan = compare(job, &data, &p).unwrap();

            fs::remove_dir(right.join("d2")).unwrap();
            std::os::unix::fs::symlink(&outside_dir, right.join("d2")).unwrap();

            let err = plan
                .apply(&p)
                .err()
                .expect("dir leaf symlink swap must fail");
            assert!(
                format!("{err:#}").contains("链接") || format!("{err:#}").contains("路径已改变"),
                "unexpected error: {err:#}"
            );
            assert!(right.join("d2").is_symlink());
            assert!(outside_dir.is_dir());
        }
    }

    #[test]
    fn fast_delete_rejects_source_reappearing_concurrently() {
        for kind in ["file", "dir", "parent_as_file", "dangling_link"] {
            #[cfg(not(unix))]
            if kind == "dangling_link" {
                continue;
            }
            let tmp = tempfile::tempdir().unwrap();
            let left = tmp.path().join("left");
            let right = tmp.path().join("right");
            let data = tmp.path().join("data");
            fs::create_dir(&left).unwrap();
            fs::create_dir_all(right.join("sub")).unwrap();
            for i in 0..4 {
                fs::write(right.join(format!("sub/f{i}.txt")), "payload").unwrap();
            }
            let job = local_job(&left, &right, Mode::Mirror);
            let p = Progress::default();
            let plan = compare(job, &data, &p).unwrap();

            match kind {
                "file" => {
                    fs::create_dir_all(left.join("sub")).unwrap();
                    fs::write(left.join("sub/f1.txt"), "reappeared").unwrap();
                }
                "dir" => {
                    fs::create_dir_all(left.join("sub/f1.txt")).unwrap();
                }
                "parent_as_file" => {
                    fs::write(left.join("sub"), "now-a-file").unwrap();
                }
                #[cfg(unix)]
                "dangling_link" => {
                    fs::create_dir_all(left.join("sub")).unwrap();
                    std::os::unix::fs::symlink("nonexistent-target", left.join("sub/f1.txt"))
                        .unwrap();
                }
                _ => unreachable!(),
            }

            let err = plan
                .apply(&p)
                .err()
                .unwrap_or_else(|| panic!("kind={kind}: source reappearing must fail"));
            let msg = format!("{err:#}");
            assert!(
                msg.contains("路径已改变") || msg.contains("父目录已改变") || msg.contains("链接"),
                "kind={kind}: unexpected error: {msg}"
            );
            assert!(
                right.join("sub/f1.txt").exists(),
                "kind={kind}: target must NOT be deleted when source exists"
            );
        }
    }

    #[test]
    fn fast_delete_rejects_target_size_mtime_and_inode_mismatch() {
        for mutation in ["size", "mtime", "inode", "dir_inode"] {
            let tmp = tempfile::tempdir().unwrap();
            let left = tmp.path().join("left");
            let right = tmp.path().join("right");
            let data = tmp.path().join("data");
            fs::create_dir(&left).unwrap();
            fs::create_dir_all(right.join("sub")).unwrap();
            if mutation == "dir_inode" {
                fs::create_dir(right.join("sub/a")).unwrap();
                fs::create_dir(right.join("sub/b")).unwrap();
            } else {
                for i in 0..4 {
                    fs::write(right.join(format!("sub/f{i}.txt")), "abcd").unwrap();
                }
            }
            let job = local_job(&left, &right, Mode::Mirror);
            let p = Progress::default();
            let plan = compare(job, &data, &p).unwrap();

            match mutation {
                "size" => {
                    let target = right.join("sub/f1.txt");
                    let mtime = fs::metadata(&target).unwrap().modified().unwrap();
                    fs::write(&target, "abcdef").unwrap();
                    File::options()
                        .write(true)
                        .open(&target)
                        .unwrap()
                        .set_modified(mtime)
                        .unwrap();
                }
                "mtime" => {
                    let target = right.join("sub/f1.txt");
                    let old_mtime = fs::metadata(&target).unwrap().modified().unwrap();
                    File::options()
                        .write(true)
                        .open(&target)
                        .unwrap()
                        .set_modified(old_mtime + Duration::from_secs(120))
                        .unwrap();
                }
                "inode" => {
                    let target = right.join("sub/f1.txt");
                    let mtime = fs::metadata(&target).unwrap().modified().unwrap();
                    let keeper = tmp.path().join("keep-old-inode");
                    fs::rename(&target, &keeper).unwrap();
                    fs::write(&target, "abcd").unwrap();
                    File::options()
                        .write(true)
                        .open(&target)
                        .unwrap()
                        .set_modified(mtime)
                        .unwrap();
                }
                "dir_inode" => {
                    let target = right.join("sub/b");
                    let keeper = tmp.path().join("keep-old-dir-inode");
                    fs::rename(&target, &keeper).unwrap();
                    fs::create_dir(&target).unwrap();
                }
                _ => unreachable!(),
            }

            let err = plan
                .apply(&p)
                .err()
                .unwrap_or_else(|| panic!("mutation={mutation} must fail"));
            let msg = format!("{err:#}");
            assert!(
                msg.contains("已被替换") || msg.contains("路径已改变"),
                "mutation={mutation}: unexpected error: {msg}"
            );
            if mutation == "dir_inode" {
                assert!(right.join("sub/b").is_dir());
            } else {
                assert!(right.join("sub/f1.txt").is_file());
            }
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn fast_delete_continue_on_error_matches_delete_one_for_unlink_vs_validation() {
        use std::os::unix::fs::PermissionsExt;

        // Running as root bypasses 0o555 directory permissions; skip permission check if uid == 0.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }

        // Case A: OS unlink error (`EACCES` on 0o555 parent dir) with `continue_on_error = true`
        // must record in `p.file_errors`, stop subsequent deletes, and match `delete_one`'s bail text.
        {
            let tmp = tempfile::tempdir().unwrap();
            let left = tmp.path().join("left");
            let right = tmp.path().join("right");
            let data = tmp.path().join("data");
            fs::create_dir(&left).unwrap();
            fs::create_dir_all(right.join("d0_locked")).unwrap();
            fs::create_dir_all(right.join("d1_other")).unwrap();
            for i in 0..4 {
                fs::write(right.join(format!("d0_locked/f{i}.txt")), "x").unwrap();
                fs::write(right.join(format!("d1_other/g{i}.txt")), "y").unwrap();
            }

            let mut job = local_job(&left, &right, Mode::Mirror);
            job.continue_on_error = true;
            let p = Progress::default();
            let plan = compare(job, &data, &p).unwrap();

            let locked = right.join("d0_locked");
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).unwrap();
            let result = plan.apply(&p);
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();

            let err = result.err().expect("EACCES unlink must fail");
            let msg = format!("{err:#}");
            assert!(
                msg.contains("已跳过") && msg.contains("后续删除和目录更名已停止"),
                "unexpected continue_on_error message: {msg}"
            );
            assert!(p.decisions.failed.load(Acquire));
            let errors = p.file_errors.lock_ok();
            assert_eq!(errors.len(), 1);
            let ((pair, rel), _) = errors.iter().next().unwrap();
            assert_eq!(*pair, 0);
            assert!(rel.starts_with("d0_locked"));
            // All files in the locked directory must still exist.
            for i in 0..4 {
                assert!(locked.join(format!("f{i}.txt")).exists());
            }
        }

        // Case B: Validation error (source reappeared) with `continue_on_error = true`
        // must fail immediately WITHOUT inserting into `p.file_errors` (matching `delete_one`).
        {
            let tmp = tempfile::tempdir().unwrap();
            let left = tmp.path().join("left");
            let right = tmp.path().join("right");
            let data = tmp.path().join("data");
            fs::create_dir(&left).unwrap();
            fs::create_dir_all(right.join("sub")).unwrap();
            for i in 0..4 {
                fs::write(right.join(format!("sub/f{i}.txt")), "x").unwrap();
            }
            let mut job = local_job(&left, &right, Mode::Mirror);
            job.continue_on_error = true;
            let p = Progress::default();
            let plan = compare(job, &data, &p).unwrap();

            fs::create_dir_all(left.join("sub")).unwrap();
            fs::write(left.join("sub/f1.txt"), "back").unwrap();

            let err = plan.apply(&p).err().expect("validation mismatch must fail");
            let msg = format!("{err:#}");
            assert!(
                !msg.contains("已跳过") && msg.contains("路径已改变"),
                "validation error should not be wrapped as skipped: {msg}"
            );
            assert!(p.file_errors.lock_ok().is_empty());
        }
    }

    #[test]
    fn fast_delete_stops_when_cancelled() {
        let tmp = tempfile::tempdir().unwrap();
        let left = tmp.path().join("left");
        let right = tmp.path().join("right");
        let data = tmp.path().join("data");
        fs::create_dir(&left).unwrap();
        fs::create_dir_all(right.join("sub")).unwrap();
        for i in 0..6 {
            fs::write(right.join(format!("sub/f{i}.txt")), "keep").unwrap();
        }
        let job = local_job(&left, &right, Mode::Mirror);
        let p = Progress::default();
        let plan = compare(job, &data, &p).unwrap();
        p.cancel.store(true, Relaxed);
        let err = plan.apply(&p).err().expect("cancelled apply must fail");
        assert!(format!("{err:#}").contains("取消"), "{err:#}");
        for i in 0..6 {
            assert!(right.join(format!("sub/f{i}.txt")).exists());
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn unix_non_openat2_fallback_handles_all_src_probes_and_rejects_races() {
        // Exercise `delete_local_run_inner(..., use_openat2 = false)` directly on Linux
        // so the macOS / older-kernel Unix fallback path is thoroughly tested by `cargo test`.

        // 1. Happy path covering all 4 SrcProbe cases:
        //    - Root (`root_0.txt`, `root_1.txt` at depth 1)
        //    - MissingRootChild (`gone_top/a.txt`, `gone_top/b.txt`)
        //    - MissingBelow (`present_top/gone_mid/a.txt`, `present_top/gone_mid/b.txt`)
        //    - ParentExists (`present_top/present_mid/a.txt`, `present_top/present_mid/b.txt`)
        {
            let tmp = tempfile::tempdir().unwrap();
            let left = tmp.path().join("left");
            let right = tmp.path().join("right");
            let data = tmp.path().join("data");
            fs::create_dir_all(left.join("present_top/present_mid")).unwrap();
            fs::create_dir_all(right.join("gone_top")).unwrap();
            fs::create_dir_all(right.join("present_top/gone_mid")).unwrap();
            fs::create_dir_all(right.join("present_top/present_mid")).unwrap();

            for path in [
                "root_0.txt",
                "root_1.txt",
                "gone_top/a.txt",
                "gone_top/b.txt",
                "present_top/gone_mid/a.txt",
                "present_top/gone_mid/b.txt",
                "present_top/present_mid/a.txt",
                "present_top/present_mid/b.txt",
            ] {
                fs::write(right.join(path), "bye").unwrap();
            }

            let job = local_job(&left, &right, Mode::Mirror);
            let p = Progress::default();
            let plan = compare(job, &data, &p).unwrap();

            let mut file_rows: Vec<&Row> = plan
                .rows
                .iter()
                .filter(|r| r.active() && r.action.deletes() && !r.is_dir())
                .collect();
            file_rows.sort_by_cached_key(|r| {
                let t = r.action.target().unwrap();
                (
                    usize::MAX - r.rel.components().count(),
                    r.path(t).parent().map(Path::as_os_str),
                )
            });
            let ops: Vec<Operation<'_>> = file_rows
                .iter()
                .map(|&row| Operation {
                    row,
                    completed: Default::default(),
                    partial: AtomicBool::new(false),
                })
                .collect();
            let archives = Archives::prepare(
                &plan,
                &[],
                &std::collections::HashSet::new(),
                &mut remote::CreatedParents::default(),
                &p,
            )
            .unwrap();
            let pending = permissions::Directories::default();
            let writers = dir_lock::Writers::default();
            let commit = Commit::prepare(&plan, &file_rows, &archives, &pending, &writers).unwrap();
            let mut totals = Totals::calculate(&plan.rows);
            let mut workers = Workers::new(false);

            for depth_run in
                ops.chunk_by(|a, b| a.rel.components().count() == b.rel.components().count())
            {
                delete_local_run_inner(
                    &plan,
                    depth_run,
                    &commit,
                    &mut totals,
                    &p,
                    &mut workers,
                    false,
                    DELETE_RECHECK,
                )
                .unwrap();
            }
            assert_eq!(p.done.load(Relaxed), 8);
            for path in [
                "root_0.txt",
                "root_1.txt",
                "gone_top/a.txt",
                "gone_top/b.txt",
                "present_top/gone_mid/a.txt",
                "present_top/gone_mid/b.txt",
                "present_top/present_mid/a.txt",
                "present_top/present_mid/b.txt",
            ] {
                assert!(!right.join(path).exists(), "should be deleted: {path}");
            }
        }

        // 2. Adversarial fallback checks:
        //    - source ancestor replaced by regular file in `MissingBelow`
        //    - source file reappearing inside recreated `MissingBelow`
        //    - source ancestor renamed & recreated with file in `ParentExists`
        //    - target parent replaced by symlink
        for scenario in [
            "missing_below_file_blocker",
            "missing_below_reappear_file",
            "parent_exists_reappear",
            "dst_parent_symlink",
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let left = tmp.path().join("left");
            let right = tmp.path().join("right");
            let outside = tmp.path().join("outside");
            let data = tmp.path().join("data");
            fs::create_dir_all(left.join("p")).unwrap();
            if scenario == "parent_exists_reappear" {
                fs::create_dir_all(left.join("p/sub")).unwrap();
            }
            fs::create_dir_all(right.join("p/sub")).unwrap();
            fs::create_dir(&outside).unwrap();
            for i in 0..3 {
                fs::write(right.join(format!("p/sub/f{i}.txt")), "target").unwrap();
                fs::write(outside.join(format!("f{i}.txt")), "outside").unwrap();
            }

            let job = local_job(&left, &right, Mode::Mirror);
            let p = Progress::default();
            let plan = compare(job, &data, &p).unwrap();
            let file_rows: Vec<&Row> = plan
                .rows
                .iter()
                .filter(|r| r.active() && r.action.deletes() && !r.is_dir())
                .collect();
            let ops: Vec<Operation<'_>> = file_rows
                .iter()
                .map(|&row| Operation {
                    row,
                    completed: Default::default(),
                    partial: AtomicBool::new(false),
                })
                .collect();
            let archives = Archives::prepare(
                &plan,
                &[],
                &std::collections::HashSet::new(),
                &mut remote::CreatedParents::default(),
                &p,
            )
            .unwrap();
            let pending = permissions::Directories::default();
            let writers = dir_lock::Writers::default();
            let commit = Commit::prepare(&plan, &file_rows, &archives, &pending, &writers).unwrap();
            let mut totals = Totals::calculate(&plan.rows);
            let mut workers = Workers::new(false);

            match scenario {
                "missing_below_file_blocker" => {
                    fs::write(left.join("p/sub"), "not-a-dir").unwrap();
                }
                "missing_below_reappear_file" => {
                    fs::create_dir_all(left.join("p/sub")).unwrap();
                    fs::write(left.join("p/sub/f0.txt"), "reappeared").unwrap();
                }
                "parent_exists_reappear" => {
                    fs::rename(left.join("p/sub"), left.join("p/sub_old")).unwrap();
                    fs::create_dir(left.join("p/sub")).unwrap();
                    fs::write(left.join("p/sub/f0.txt"), "reappeared").unwrap();
                }
                "dst_parent_symlink" => {
                    fs::remove_dir_all(right.join("p/sub")).unwrap();
                    std::os::unix::fs::symlink(&outside, right.join("p/sub")).unwrap();
                }
                _ => unreachable!(),
            }

            let err = delete_local_run_inner(
                &plan,
                &ops,
                &commit,
                &mut totals,
                &p,
                &mut workers,
                false,
                DELETE_RECHECK,
            )
            .err()
            .unwrap_or_else(|| panic!("scenario={scenario} must fail"));
            assert!(
                format!("{err:#}").contains("路径已改变")
                    || format!("{err:#}").contains("父目录已改变")
                    || format!("{err:#}").contains("链接"),
                "scenario={scenario}: unexpected error: {err:#}"
            );
            if scenario == "dst_parent_symlink" {
                for i in 0..3 {
                    assert_eq!(
                        fs::read_to_string(outside.join(format!("f{i}.txt"))).unwrap(),
                        "outside"
                    );
                }
            } else {
                assert!(right.join("p/sub/f0.txt").exists());
            }
        }

        // 3. Direct live `SrcProbe::MissingBelow` mid-chunk race test:
        //    proves zero negative caching if `p/sub` appears OR `p` is renamed+recreated
        //    AFTER `prepare_src_probe` already pinned `p`.
        {
            use rustix::fd::AsFd;
            let tmp = tempfile::tempdir().unwrap();
            let src_root = tmp.path().join("src");
            fs::create_dir_all(src_root.join("p")).unwrap();
            let src_root = src_root.canonicalize().unwrap();
            let anchor = roots::Anchor::local(src_root.clone()).unwrap();
            let src_fd = unix::open_verified_root(&src_root, &anchor, false).unwrap();
            let probe =
                unix::prepare_src_probe(src_fd.as_fd(), &src_root, Some(Path::new("p/sub")))
                    .ok()
                    .expect("MissingBelow probe");

            unix::check_source_absent_with_probe(
                src_fd.as_fd(),
                &src_root,
                &probe,
                Some(Path::new("p/sub")),
                Path::new("p/sub/f0.txt"),
            )
            .ok()
            .expect("still absent");

            fs::create_dir(src_root.join("p/sub")).unwrap();
            assert!(
                unix::check_source_absent_with_probe(
                    src_fd.as_fd(),
                    &src_root,
                    &probe,
                    Some(Path::new("p/sub")),
                    Path::new("p/sub/f0.txt"),
                )
                .is_err()
            );

            fs::remove_dir(src_root.join("p/sub")).unwrap();
            fs::rename(src_root.join("p"), src_root.join("p_old")).unwrap();
            fs::create_dir(src_root.join("p")).unwrap();
            assert!(
                unix::check_source_absent_with_probe(
                    src_fd.as_fd(),
                    &src_root,
                    &probe,
                    Some(Path::new("p/sub")),
                    Path::new("p/sub/f0.txt"),
                )
                .is_err()
            );
        }

        // 4. Depth-2 intermediate symlink swap in `SrcProbe::ParentExists` and
        //    `SrcProbe::MissingBelow`: renaming `a` -> `a_moved` and symlinking `a` -> `a_moved`
        //    preserves `a/b`'s (dev, ino), so `fs::symlink_metadata(".../a/b")` would miss it,
        //    whereas `verify_dir_beneath_root` (openat O_NOFOLLOW per component) MUST reject it!
        for kind in ["parent_exists", "missing_below"] {
            use rustix::fd::AsFd;
            let tmp = tempfile::tempdir().unwrap();
            let src_root = tmp.path().join("src");
            fs::create_dir_all(src_root.join("a/b")).unwrap();
            let src_root = src_root.canonicalize().unwrap();
            let anchor = roots::Anchor::local(src_root.clone()).unwrap();
            let src_fd = unix::open_verified_root(&src_root, &anchor, false).unwrap();
            let (probe_parent, src_rel) = if kind == "parent_exists" {
                (Some(Path::new("a/b")), Path::new("a/b/f0.txt"))
            } else {
                (
                    Some(Path::new("a/b/missing")),
                    Path::new("a/b/missing/f0.txt"),
                )
            };
            let probe = unix::prepare_src_probe(src_fd.as_fd(), &src_root, probe_parent)
                .ok()
                .expect("prepare probe");

            unix::check_source_absent_with_probe(
                src_fd.as_fd(),
                &src_root,
                &probe,
                probe_parent,
                src_rel,
            )
            .ok()
            .expect("initial probe valid");

            fs::rename(src_root.join("a"), src_root.join("a_moved")).unwrap();
            std::os::unix::fs::symlink(src_root.join("a_moved"), src_root.join("a")).unwrap();

            let err = unix::check_source_absent_with_probe(
                src_fd.as_fd(),
                &src_root,
                &probe,
                probe_parent,
                src_rel,
            )
            .err()
            .unwrap_or_else(|| {
                panic!("kind={kind}: depth-2 intermediate symlink swap must be rejected")
            });
            assert!(
                matches!(err, DeleteFailure::Validation(_)),
                "kind={kind}: expected Validation failure"
            );
        }

        // 5. Case-differing `src_parent_rel` (`dir` on source vs `Dir` on target):
        //    `run_chunk` must derive `src_parent_rel` from `chunk[0].path(src)`, NOT target.
        for reappear in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let left = tmp.path().join("left");
            let right = tmp.path().join("right");
            let data = tmp.path().join("data");
            fs::create_dir_all(left.join("dir")).unwrap();
            fs::create_dir_all(right.join("Dir")).unwrap();
            for i in 0..3 {
                fs::write(right.join(format!("Dir/f{i}.txt")), "bye").unwrap();
            }

            let job = local_job(&left, &right, Mode::Mirror);
            let p = Progress::default();
            let plan = compare(job, &data, &p).unwrap();
            let file_rows: Vec<&Row> = plan
                .rows
                .iter()
                .filter(|r| r.active() && r.action.deletes() && !r.is_dir())
                .collect();
            assert_eq!(file_rows.len(), 3);
            assert_eq!(file_rows[0].path(0), Path::new("dir/f0.txt"));
            assert_eq!(file_rows[0].path(1), Path::new("Dir/f0.txt"));

            if reappear {
                fs::write(left.join("dir/f1.txt"), "reappeared-in-lowercase-dir").unwrap();
            }

            let ops: Vec<Operation<'_>> = file_rows
                .iter()
                .map(|&row| Operation {
                    row,
                    completed: Default::default(),
                    partial: AtomicBool::new(false),
                })
                .collect();
            let archives = Archives::prepare(
                &plan,
                &[],
                &std::collections::HashSet::new(),
                &mut remote::CreatedParents::default(),
                &p,
            )
            .unwrap();
            let pending = permissions::Directories::default();
            let writers = dir_lock::Writers::default();
            let commit = Commit::prepare(&plan, &file_rows, &archives, &pending, &writers).unwrap();
            let mut totals = Totals::calculate(&plan.rows);
            let mut workers = Workers::new(false);

            let res = delete_local_run_inner(
                &plan,
                &ops,
                &commit,
                &mut totals,
                &p,
                &mut workers,
                false,
                DELETE_RECHECK,
            );
            if reappear {
                let err = res.expect_err("reappeared file in case-differing source dir must fail");
                assert!(format!("{err:#}").contains("路径已改变"), "{err:#}");
                assert!(right.join("Dir/f1.txt").exists());
            } else {
                res.unwrap();
                for i in 0..3 {
                    assert!(!right.join(format!("Dir/f{i}.txt")).exists());
                }
            }
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn unix_dst_parent_fd_rename_out_of_root_is_caught_mid_chunk() {
        #[cfg(target_os = "linux")]
        let cases: &[(&str, &str, bool)] = &[
            ("depth1_rename", "sub", true),
            ("depth1_symlink", "sub", true),
            ("depth2_openat2_symlink", "a/b", true),
            ("depth2_walk_symlink", "a/b", false),
            ("root_rename", "", true),
        ];
        #[cfg(not(target_os = "linux"))]
        let cases: &[(&str, &str, bool)] = &[
            ("depth1_rename", "sub", false),
            ("depth1_symlink", "sub", false),
            ("depth2_walk_symlink", "a/b", false),
            ("root_rename", "", false),
        ];

        for &(case, rel_dir, use_openat2) in cases {
            let tmp = tempfile::tempdir().unwrap();
            let left = tmp.path().join("left");
            let right = tmp.path().join("right");
            let outside = tmp.path().join("outside");
            let data = tmp.path().join("data");
            fs::create_dir(&left).unwrap();
            if rel_dir.is_empty() {
                fs::create_dir(&right).unwrap();
            } else {
                fs::create_dir_all(right.join(rel_dir)).unwrap();
            }
            fs::create_dir(&outside).unwrap();
            let target_dir = if rel_dir.is_empty() {
                right.clone()
            } else {
                right.join(rel_dir)
            };
            fs::write(target_dir.join("f0.txt"), "first").unwrap();
            fs::write(target_dir.join("f1.txt"), "victim-must-survive").unwrap();

            let job = local_job(&left, &right, Mode::Mirror);
            let p = Progress::default();
            let plan = compare(job, &data, &p).unwrap();
            let file_rows: Vec<&Row> = plan
                .rows
                .iter()
                .filter(|r| r.active() && r.action.deletes() && !r.is_dir())
                .collect();
            assert_eq!(file_rows.len(), 2);
            let ops: Vec<Operation<'_>> = file_rows
                .iter()
                .map(|&row| Operation {
                    row,
                    completed: Default::default(),
                    partial: AtomicBool::new(false),
                })
                .collect();
            let chunk: Vec<&Operation<'_>> = ops.iter().collect();

            let archives = Archives::prepare(
                &plan,
                &[],
                &std::collections::HashSet::new(),
                &mut remote::CreatedParents::default(),
                &p,
            )
            .unwrap();
            let pending = permissions::Directories::default();
            let writers = dir_lock::Writers::default();
            let commit = Commit::prepare(&plan, &file_rows, &archives, &pending, &writers).unwrap();
            let state = &plan.pairs[0];
            let src_root_fd =
                unix::open_verified_root(&state.roots[0], &state.anchors[0], use_openat2).unwrap();
            let dst_root_fd =
                unix::open_verified_root(&state.roots[1], &state.anchors[1], use_openat2).unwrap();
            let src_root_id = state.anchors[0].unix_dev_ino().unwrap();
            let dst_root_id = state.anchors[1].unix_dev_ino().unwrap();
            let ctx = unix::WindowContext {
                src_root_fd,
                dst_root_fd,
                src_root_id,
                dst_root_id,
                #[cfg(target_os = "linux")]
                use_openat2,
            };
            #[cfg(not(target_os = "linux"))]
            let _ = use_openat2;

            let signals = WindowSignals::default();
            let parent_rel = (!rel_dir.is_empty()).then_some(Path::new(rel_dir));
            let moved_dir = outside.join("moved");
            let mut deleted = 0usize;

            let res = unix::run_chunk(
                &ctx,
                state,
                0,
                1,
                parent_rel,
                &chunk,
                &commit,
                &p,
                0,
                std::time::Instant::now(),
                DELETE_RECHECK,
                p.wait_epoch(),
                &signals,
                |offset, _| {
                    deleted += 1;
                    if offset == 0 {
                        match case {
                            "depth1_rename" => {
                                fs::rename(state.roots[1].join("sub"), &moved_dir).unwrap();
                            }
                            "depth1_symlink" => {
                                fs::rename(state.roots[1].join("sub"), &moved_dir).unwrap();
                                std::os::unix::fs::symlink(&moved_dir, state.roots[1].join("sub"))
                                    .unwrap();
                            }
                            "depth2_openat2_symlink" | "depth2_walk_symlink" => {
                                fs::rename(state.roots[1].join("a"), &moved_dir).unwrap();
                                std::os::unix::fs::symlink(&moved_dir, state.roots[1].join("a"))
                                    .unwrap();
                            }
                            "root_rename" => {
                                fs::rename(&state.roots[1], &moved_dir).unwrap();
                            }
                            _ => unreachable!(),
                        }
                    }
                },
            );

            assert_eq!(deleted, 1, "case={case}: only f0.txt should be deleted");
            let (err_idx, failure) = res
                .err()
                .unwrap_or_else(|| panic!("case={case}: mid-chunk rename must be rejected"));
            assert_eq!(err_idx, 1, "case={case}");
            match failure {
                DeleteFailure::Validation(err) => {
                    assert!(
                        format!("{err:#}").contains("路径已改变"),
                        "case={case}: unexpected validation error: {err:#}"
                    );
                }
                other => panic!(
                    "case={case}: expected Validation, got priority={}",
                    other.priority()
                ),
            }
            let survivor = match case {
                "depth2_openat2_symlink" | "depth2_walk_symlink" => moved_dir.join("b/f1.txt"),
                _ => moved_dir.join("f1.txt"),
            };
            assert_eq!(
                fs::read_to_string(&survivor).unwrap(),
                "victim-must-survive",
                "case={case}: f1.txt inside renamed directory MUST NOT be deleted"
            );
        }
    }

    #[test]
    fn parallel_error_priority_prefers_cancelled_over_validation_over_unlink() {
        // 1. Direct priority matrix: severity strictly dominates index; ties prefer lower index.
        let mut slot: Option<(usize, DeleteFailure)> = None;
        merge_delete_error(
            &mut slot,
            0,
            DeleteFailure::Unlink(anyhow::anyhow!("unlink-0")),
        );
        merge_delete_error(
            &mut slot,
            10,
            DeleteFailure::Validation(anyhow::anyhow!("val-10")),
        );
        assert!(matches!(slot, Some((10, DeleteFailure::Validation(_)))));

        // Lower-index Unlink must NOT override higher-index Validation.
        merge_delete_error(
            &mut slot,
            0,
            DeleteFailure::Unlink(anyhow::anyhow!("unlink-0b")),
        );
        assert!(matches!(slot, Some((10, DeleteFailure::Validation(_)))));

        // Same severity breaks ties by smaller index.
        merge_delete_error(
            &mut slot,
            3,
            DeleteFailure::Validation(anyhow::anyhow!("val-3")),
        );
        assert!(matches!(slot, Some((3, DeleteFailure::Validation(_)))));

        // Higher-index Cancelled overrides lower-index Validation.
        merge_delete_error(
            &mut slot,
            99,
            DeleteFailure::Cancelled(anyhow::anyhow!("cancel-99")),
        );
        assert!(matches!(slot, Some((99, DeleteFailure::Cancelled(_)))));

        // Lower-index Validation or Unlink must NOT override Cancelled.
        merge_delete_error(
            &mut slot,
            0,
            DeleteFailure::Validation(anyhow::anyhow!("val-0")),
        );
        merge_delete_error(
            &mut slot,
            0,
            DeleteFailure::Unlink(anyhow::anyhow!("unlink-0c")),
        );
        assert!(matches!(slot, Some((99, DeleteFailure::Cancelled(_)))));

        // Earlier-index Cancelled wins tie against later-index Cancelled.
        merge_delete_error(
            &mut slot,
            5,
            DeleteFailure::Cancelled(anyhow::anyhow!("cancel-5")),
        );
        assert!(matches!(slot, Some((5, DeleteFailure::Cancelled(_)))));

        // 2. Pending cancel checked BEFORE `open_dst_parent`: even when the target parent
        //    has been swapped to a symlink, a pending cancel reports Cancelled, not Validation.
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            let tmp = tempfile::tempdir().unwrap();
            let left = tmp.path().join("left");
            let right = tmp.path().join("right");
            let outside = tmp.path().join("outside");
            let data = tmp.path().join("data");
            fs::create_dir(&left).unwrap();
            fs::create_dir_all(right.join("sub")).unwrap();
            fs::create_dir(&outside).unwrap();
            fs::write(right.join("sub/f0.txt"), "keep").unwrap();
            fs::write(right.join("sub/f1.txt"), "keep").unwrap();

            let job = local_job(&left, &right, Mode::Mirror);
            let p = Progress::default();
            let plan = compare(job, &data, &p).unwrap();
            let file_rows: Vec<&Row> = plan
                .rows
                .iter()
                .filter(|r| r.active() && r.action.deletes() && !r.is_dir())
                .collect();
            let ops: Vec<Operation<'_>> = file_rows
                .iter()
                .map(|&row| Operation {
                    row,
                    completed: Default::default(),
                    partial: AtomicBool::new(false),
                })
                .collect();
            let chunk: Vec<&Operation<'_>> = ops.iter().collect();
            let archives = Archives::prepare(
                &plan,
                &[],
                &std::collections::HashSet::new(),
                &mut remote::CreatedParents::default(),
                &p,
            )
            .unwrap();
            let pending = permissions::Directories::default();
            let writers = dir_lock::Writers::default();
            let commit = Commit::prepare(&plan, &file_rows, &archives, &pending, &writers).unwrap();
            let state = &plan.pairs[0];
            let ctx = unix::WindowContext {
                src_root_fd: unix::open_verified_root(&state.roots[0], &state.anchors[0], true)
                    .unwrap(),
                dst_root_fd: unix::open_verified_root(&state.roots[1], &state.anchors[1], true)
                    .unwrap(),
                src_root_id: state.anchors[0].unix_dev_ino().unwrap(),
                dst_root_id: state.anchors[1].unix_dev_ino().unwrap(),
                #[cfg(target_os = "linux")]
                use_openat2: true,
            };

            // Swap target parent to symlink AND set cancel before `run_chunk`.
            fs::remove_dir_all(state.roots[1].join("sub")).unwrap();
            std::os::unix::fs::symlink(&outside, state.roots[1].join("sub")).unwrap();
            p.cancel.store(true, Relaxed);

            let signals = WindowSignals::default();
            let err = unix::run_chunk(
                &ctx,
                state,
                0,
                1,
                Some(Path::new("sub")),
                &chunk,
                &commit,
                &p,
                0,
                std::time::Instant::now(),
                DELETE_RECHECK,
                p.wait_epoch(),
                &signals,
                |_, _| panic!("cancelled chunk must not handle items"),
            )
            .expect_err("cancelled chunk must return error");
            assert!(
                matches!(err.1, DeleteFailure::Cancelled(_)),
                "pending cancel must beat open_dst_parent Validation error"
            );
        }
    }

    #[test]
    fn window_expiry_always_makes_forward_progress_and_wait_epoch_forces_refresh() {
        // 1. Immediate window expiry (`recheck_after = Duration::ZERO`) MUST NOT livelock
        //    in either parallel (`workers = 4`, multiple parent chunks) or sequential mode.
        for workers_count in [1u8, 4u8] {
            let tmp = tempfile::tempdir().unwrap();
            let left = tmp.path().join("left");
            let right = tmp.path().join("right");
            let data = tmp.path().join("data");
            fs::create_dir(&left).unwrap();
            for d in 0..4 {
                fs::create_dir_all(right.join(format!("d{d}"))).unwrap();
                for f in 0..3 {
                    fs::write(right.join(format!("d{d}/f{f}.txt")), "bye").unwrap();
                }
            }
            let mut job = local_job(&left, &right, Mode::Mirror);
            job.pairs[0].local.io.workers = workers_count;
            let p = Progress::default();
            let plan = compare(job, &data, &p).unwrap();
            let file_rows: Vec<&Row> = plan
                .rows
                .iter()
                .filter(|r| r.active() && r.action.deletes() && !r.is_dir())
                .collect();
            assert_eq!(file_rows.len(), 12);
            let ops: Vec<Operation<'_>> = file_rows
                .iter()
                .map(|&row| Operation {
                    row,
                    completed: Default::default(),
                    partial: AtomicBool::new(false),
                })
                .collect();
            let archives = Archives::prepare(
                &plan,
                &[],
                &std::collections::HashSet::new(),
                &mut remote::CreatedParents::default(),
                &p,
            )
            .unwrap();
            let pending = permissions::Directories::default();
            let writers = dir_lock::Writers::default();
            let commit = Commit::prepare(&plan, &file_rows, &archives, &pending, &writers).unwrap();
            let mut totals = Totals::calculate(&plan.rows);
            let mut workers = Workers::new(false);

            delete_local_run_inner(
                &plan,
                &ops,
                &commit,
                &mut totals,
                &p,
                &mut workers,
                cfg!(target_os = "linux"),
                Duration::ZERO,
            )
            .unwrap();
            assert_eq!(p.done.load(Relaxed), 12);
            for d in 0..4 {
                for f in 0..3 {
                    assert!(!right.join(format!("d{d}/f{f}.txt")).exists());
                }
            }
        }

        // 2. Unconditional `wait_epoch` check on `base_idx == 0, offset == 0` and mid-chunk:
        //    pause/resume MUST abort the chunk with `wait_expired` (never using stale FDs or
        //    skipping re-verification), so the outer loop catches any anchor/root replacement.
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            let tmp = tempfile::tempdir().unwrap();
            let left = tmp.path().join("left");
            let right = tmp.path().join("right");
            let data = tmp.path().join("data");
            fs::create_dir(&left).unwrap();
            fs::create_dir_all(right.join("sub")).unwrap();
            fs::write(right.join("sub/f0.txt"), "first").unwrap();
            fs::write(right.join("sub/f1.txt"), "second").unwrap();

            let job = local_job(&left, &right, Mode::Mirror);
            let p = std::sync::Arc::new(Progress::default());
            let plan = compare(job, &data, &p).unwrap();
            let file_rows: Vec<&Row> = plan
                .rows
                .iter()
                .filter(|r| r.active() && r.action.deletes() && !r.is_dir())
                .collect();
            let ops: Vec<Operation<'_>> = file_rows
                .iter()
                .map(|&row| Operation {
                    row,
                    completed: Default::default(),
                    partial: AtomicBool::new(false),
                })
                .collect();
            let chunk: Vec<&Operation<'_>> = ops.iter().collect();
            let archives = Archives::prepare(
                &plan,
                &[],
                &std::collections::HashSet::new(),
                &mut remote::CreatedParents::default(),
                &p,
            )
            .unwrap();
            let pending = permissions::Directories::default();
            let writers = dir_lock::Writers::default();
            let commit = Commit::prepare(&plan, &file_rows, &archives, &pending, &writers).unwrap();
            let state = &plan.pairs[0];
            let ctx = unix::WindowContext {
                src_root_fd: unix::open_verified_root(&state.roots[0], &state.anchors[0], true)
                    .unwrap(),
                dst_root_fd: unix::open_verified_root(&state.roots[1], &state.anchors[1], true)
                    .unwrap(),
                src_root_id: state.anchors[0].unix_dev_ino().unwrap(),
                dst_root_id: state.anchors[1].unix_dev_ino().unwrap(),
                #[cfg(target_os = "linux")]
                use_openat2: true,
            };

            // Case A: wait_epoch bumped before `base_idx == 0, offset == 0` -> exits immediately
            // with `wait_expired = true` and touches zero items.
            let wait_before = p.wait_epoch();
            p.toggle_pause();
            p.toggle_pause();
            let signals = WindowSignals::default();
            let mut handled_a = 0usize;
            unix::run_chunk(
                &ctx,
                state,
                0,
                1,
                Some(Path::new("sub")),
                &chunk,
                &commit,
                &p,
                0,
                std::time::Instant::now(),
                DELETE_RECHECK,
                wait_before,
                &signals,
                |_, _| handled_a += 1,
            )
            .ok()
            .expect("wait_epoch bump must exit cleanly for outer refresh");
            assert_eq!(handled_a, 0);
            assert!(signals.wait_expired.load(Acquire));
            assert!(right.join("sub/f0.txt").exists());
            assert!(right.join("sub/f1.txt").exists());

            // Case B: `p.check()` actually blocks on a pause and later resumes (bumping
            // `wait_epoch` while inside `p.check()`). The post-`p.check()` `wait_epoch` check
            // MUST abort immediately with `wait_expired = true` without opening `dst_parent`.
            p.toggle_pause();
            let wait_while_paused = p.wait_epoch();
            let p_resumer = std::sync::Arc::clone(&p);
            let resumer = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(20));
                p_resumer.toggle_pause();
            });
            let signals_pause = WindowSignals::default();
            let mut handled_pause = 0usize;
            unix::run_chunk(
                &ctx,
                state,
                0,
                1,
                Some(Path::new("sub")),
                &chunk,
                &commit,
                &p,
                0,
                std::time::Instant::now(),
                DELETE_RECHECK,
                wait_while_paused,
                &signals_pause,
                |_, _| handled_pause += 1,
            )
            .ok()
            .expect("post-p.check() wait_epoch bump must exit cleanly for outer refresh");
            resumer.join().unwrap();
            assert_eq!(handled_pause, 0);
            assert!(signals_pause.wait_expired.load(Acquire));
            assert!(right.join("sub/f0.txt").exists());
            assert!(right.join("sub/f1.txt").exists());

            // Case C: mid-chunk pause/resume during `on_item(0)` -> item 1 MUST NOT execute
            // with stale FDs; then the outer `delete_local_run_inner` refreshes and rejects a
            // swapped root anchor before touching `f1.txt`.
            let wait_before_b = p.wait_epoch();
            let signals_b = WindowSignals::default();
            let mut handled_b = 0usize;
            unix::run_chunk(
                &ctx,
                state,
                0,
                1,
                Some(Path::new("sub")),
                &chunk,
                &commit,
                &p,
                0,
                std::time::Instant::now(),
                DELETE_RECHECK,
                wait_before_b,
                &signals_b,
                |offset, _| {
                    handled_b += 1;
                    if offset == 0 {
                        p.toggle_pause();
                        p.toggle_pause();
                    }
                },
            )
            .ok()
            .expect("mid-chunk pause/resume must exit cleanly for outer refresh");
            assert_eq!(handled_b, 1);
            assert!(signals_b.wait_expired.load(Acquire));
            assert!(!right.join("sub/f0.txt").exists());
            assert!(right.join("sub/f1.txt").exists());

            // Replace the root directory with a fresh inode before outer refresh runs on `f1.txt`.
            let parked_root = tmp.path().join("right_old");
            fs::rename(&state.roots[1], &parked_root).unwrap();
            fs::create_dir_all(state.roots[1].join("sub")).unwrap();
            fs::write(state.roots[1].join("sub/f1.txt"), "fresh-root-f1").unwrap();

            let mut totals = Totals::calculate(&plan.rows);
            let mut workers = Workers::new(false);
            let err = delete_local_run_inner(
                &plan,
                &ops[1..],
                &commit,
                &mut totals,
                &p,
                &mut workers,
                cfg!(target_os = "linux"),
                DELETE_RECHECK,
            )
            .expect_err("outer refresh after pause must reject replaced root anchor");
            assert!(format!("{err:#}").contains("目录或挂载卷已改变"), "{err:#}");
            assert!(state.roots[1].join("sub/f1.txt").exists());
        }
    }

    #[test]
    fn dir_retry_count_ineligible_and_unlink_retry_rechecks_after_prompt() {
        // 1. Both directories and files with `retry_count > 0` are ineligible for fast delete
        //    so they preserve `delete_one`'s exact retry/delay/recheck semantics.
        {
            let tmp = tempfile::tempdir().unwrap();
            let left = tmp.path().join("left");
            let right = tmp.path().join("right");
            let data = tmp.path().join("data");
            fs::create_dir(&left).unwrap();
            fs::create_dir_all(right.join("d0")).unwrap();
            fs::create_dir_all(right.join("d1")).unwrap();
            fs::write(right.join("f0.txt"), "a").unwrap();
            fs::write(right.join("f1.txt"), "b").unwrap();

            let mut job = local_job(&left, &right, Mode::Mirror);
            job.retry_count = 1;
            let p = Progress::default();
            let plan = compare(job, &data, &p).unwrap();
            let archives = Archives::prepare(
                &plan,
                &[],
                &std::collections::HashSet::new(),
                &mut remote::CreatedParents::default(),
                &p,
            )
            .unwrap();
            for row in plan
                .rows
                .iter()
                .filter(|r| r.active() && r.action.deletes())
            {
                assert!(
                    !eligible(&plan, row, &archives),
                    "retry_count > 0 must fall back to delete_one for {}",
                    row.rel.display()
                );
            }
            let totals = plan.apply(&p).unwrap();
            assert_eq!(totals.remove, 4);
            assert!(!right.join("d0").exists());
            assert!(!right.join("d1").exists());
        }

        // 2. `handle_delete_unlink_error` MUST re-verify locks, anchors, and target identity
        //    AFTER the interactive prompt returns Retry, before handing off to `delete_one`.
        {
            let tmp = tempfile::tempdir().unwrap();
            let left = tmp.path().join("left");
            let right = tmp.path().join("right");
            let data = tmp.path().join("data");
            fs::create_dir(&left).unwrap();
            fs::create_dir_all(right.join("empty_a")).unwrap();
            fs::create_dir_all(right.join("empty_b")).unwrap();

            let job = local_job(&left, &right, Mode::Mirror);
            let p = std::sync::Arc::new(Progress::default());
            p.enable_questions();
            let plan = compare(job, &data, &p).unwrap();
            let dir_row = plan
                .rows
                .iter()
                .find(|r| r.rel == Path::new("empty_a"))
                .unwrap();
            let archives = Archives::prepare(
                &plan,
                &[],
                &std::collections::HashSet::new(),
                &mut remote::CreatedParents::default(),
                &p,
            )
            .unwrap();
            let pending = permissions::Directories::default();
            let writers =
                dir_lock::Writers::hold([&plan.pairs[0].roots[0], &plan.pairs[0].roots[1]], &p)
                    .unwrap();
            let commit = Commit::prepare(&plan, &[dir_row], &archives, &pending, &writers).unwrap();

            // Clean Retry (locks & target intact during prompt) passes post-prompt recheck and deletes `empty_b`.
            let dir_row_b = plan
                .rows
                .iter()
                .find(|r| r.rel == Path::new("empty_b"))
                .unwrap();
            let p_bg_clean = std::sync::Arc::clone(&p);
            let responder_clean = std::thread::spawn(move || {
                loop {
                    if let Some(issue) = p_bg_clean.file_issue() {
                        assert!(issue.retryable);
                        issue.answer(Decision::Retry);
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
            });
            let deleted = plan
                .handle_delete_unlink_error(
                    dir_row_b,
                    &commit,
                    &p,
                    anyhow::anyhow!("transient unlink failure"),
                    true,
                )
                .unwrap();
            responder_clean.join().unwrap();
            assert!(deleted);
            assert!(!plan.pairs[0].roots[1].join("empty_b").exists());

            // Introduce a conflicting FreeFileSync lock (`.sync.ffs_lock`) while the
            // interactive prompt is waiting, then answer Retry. `delete_one(first = true)`
            // does NOT verify writer locks on its own, so rejecting this proves
            // `handle_delete_unlink_error` runs `recheck_delete_row` AFTER the prompt
            // returns Retry (works across Unix and Windows without unlinking open locks).
            let target_dir = plan.pairs[0].roots[1].join("empty_a");
            let foreign_lock = plan.pairs[0].roots[1].join(".sync.ffs_lock");
            let p_bg = std::sync::Arc::clone(&p);
            let lock_bg = foreign_lock.clone();
            let responder = std::thread::spawn(move || {
                loop {
                    if let Some(issue) = p_bg.file_issue() {
                        assert!(issue.retryable);
                        fs::write(&lock_bg, b"foreign-ffs-lock").unwrap();
                        issue.answer(Decision::Retry);
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
            });

            let err = plan
                .handle_delete_unlink_error(
                    dir_row,
                    &commit,
                    &p,
                    anyhow::anyhow!("transient unlink failure"),
                    true,
                )
                .expect_err("post-prompt recheck must reject conflicting lock before delete_one");
            responder.join().unwrap();
            assert!(
                format!("{err:#}").contains("目录锁"),
                "unexpected error: {err:#}"
            );
            assert!(
                target_dir.is_dir(),
                "directory must NOT be deleted after lock check fails post-prompt"
            );
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn unix_dst_root_rename_mid_chunk_at_depth_ge_2_is_rejected() {
        #[cfg(target_os = "linux")]
        let openat2_modes = [true, false];
        #[cfg(not(target_os = "linux"))]
        let openat2_modes = [false];

        for use_openat2 in openat2_modes {
            for rel_dir in ["sub", "a/b"] {
                for replace_root in [false, true] {
                    let tmp = tempfile::tempdir().unwrap();
                    let left = tmp.path().join("left");
                    let right = tmp.path().join("right");
                    let outside = tmp.path().join("outside");
                    let data = tmp.path().join("data");
                    fs::create_dir(&left).unwrap();
                    fs::create_dir_all(right.join(rel_dir)).unwrap();
                    fs::create_dir(&outside).unwrap();
                    fs::write(right.join(rel_dir).join("f0.txt"), "first").unwrap();
                    fs::write(right.join(rel_dir).join("f1.txt"), "victim-must-survive").unwrap();

                    let job = local_job(&left, &right, Mode::Mirror);
                    let p = Progress::default();
                    let plan = compare(job, &data, &p).unwrap();
                    let file_rows: Vec<&Row> = plan
                        .rows
                        .iter()
                        .filter(|r| r.active() && r.action.deletes() && !r.is_dir())
                        .collect();
                    assert_eq!(file_rows.len(), 2);
                    let ops: Vec<Operation<'_>> = file_rows
                        .iter()
                        .map(|&row| Operation {
                            row,
                            completed: Default::default(),
                            partial: AtomicBool::new(false),
                        })
                        .collect();
                    let chunk: Vec<&Operation<'_>> = ops.iter().collect();

                    let archives = Archives::prepare(
                        &plan,
                        &[],
                        &std::collections::HashSet::new(),
                        &mut remote::CreatedParents::default(),
                        &p,
                    )
                    .unwrap();
                    let pending = permissions::Directories::default();
                    let writers = dir_lock::Writers::default();
                    let commit =
                        Commit::prepare(&plan, &file_rows, &archives, &pending, &writers).unwrap();
                    let state = &plan.pairs[0];
                    let ctx = unix::WindowContext {
                        src_root_fd: unix::open_verified_root(
                            &state.roots[0],
                            &state.anchors[0],
                            use_openat2,
                        )
                        .unwrap(),
                        dst_root_fd: unix::open_verified_root(
                            &state.roots[1],
                            &state.anchors[1],
                            use_openat2,
                        )
                        .unwrap(),
                        src_root_id: state.anchors[0].unix_dev_ino().unwrap(),
                        dst_root_id: state.anchors[1].unix_dev_ino().unwrap(),
                        #[cfg(target_os = "linux")]
                        use_openat2,
                    };

                    let signals = WindowSignals::default();
                    let moved_root = outside.join("moved_dst_root");
                    let mut deleted = 0usize;

                    let res = unix::run_chunk(
                        &ctx,
                        state,
                        0,
                        1,
                        Some(Path::new(rel_dir)),
                        &chunk,
                        &commit,
                        &p,
                        0,
                        std::time::Instant::now(),
                        DELETE_RECHECK,
                        p.wait_epoch(),
                        &signals,
                        |offset, _| {
                            deleted += 1;
                            if offset == 0 {
                                fs::rename(&state.roots[1], &moved_root).unwrap();
                                if replace_root {
                                    fs::create_dir_all(state.roots[1].join(rel_dir)).unwrap();
                                }
                            }
                        },
                    );

                    assert_eq!(
                        deleted, 1,
                        "openat2={use_openat2} rel_dir={rel_dir} replace={replace_root}"
                    );
                    let (err_idx, failure) = res.err().unwrap_or_else(|| {
                        panic!(
                            "mid-chunk dst_root rename must fail: openat2={use_openat2} rel_dir={rel_dir} replace={replace_root}"
                        )
                    });
                    assert_eq!(err_idx, 1);
                    match failure {
                        DeleteFailure::Validation(err) => {
                            assert!(
                                format!("{err:#}").contains("路径已改变"),
                                "unexpected validation error: {err:#}"
                            );
                        }
                        other => panic!("expected Validation, got priority={}", other.priority()),
                    }
                    assert_eq!(
                        fs::read_to_string(moved_root.join(rel_dir).join("f1.txt")).unwrap(),
                        "victim-must-survive",
                        "remaining file inside renamed dst_root must NOT be deleted"
                    );
                }
            }
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn unix_src_root_rename_and_replace_mid_chunk_is_rejected() {
        #[cfg(target_os = "linux")]
        let openat2_modes = [true, false];
        #[cfg(not(target_os = "linux"))]
        let openat2_modes = [false];

        for use_openat2 in openat2_modes {
            for rel_dir in ["", "sub", "a/b"] {
                let tmp = tempfile::tempdir().unwrap();
                let left = tmp.path().join("left");
                let right = tmp.path().join("right");
                let outside = tmp.path().join("outside");
                let data = tmp.path().join("data");
                fs::create_dir(&left).unwrap();
                let target_dir = if rel_dir.is_empty() {
                    fs::create_dir(&right).unwrap();
                    right.clone()
                } else {
                    fs::create_dir_all(right.join(rel_dir)).unwrap();
                    right.join(rel_dir)
                };
                fs::create_dir(&outside).unwrap();
                fs::write(target_dir.join("f0.txt"), "first").unwrap();
                fs::write(target_dir.join("f1.txt"), "victim-must-survive").unwrap();

                let job = local_job(&left, &right, Mode::Mirror);
                let p = Progress::default();
                let plan = compare(job, &data, &p).unwrap();
                let file_rows: Vec<&Row> = plan
                    .rows
                    .iter()
                    .filter(|r| r.active() && r.action.deletes() && !r.is_dir())
                    .collect();
                assert_eq!(file_rows.len(), 2);
                let ops: Vec<Operation<'_>> = file_rows
                    .iter()
                    .map(|&row| Operation {
                        row,
                        completed: Default::default(),
                        partial: AtomicBool::new(false),
                    })
                    .collect();
                let chunk: Vec<&Operation<'_>> = ops.iter().collect();

                let archives = Archives::prepare(
                    &plan,
                    &[],
                    &std::collections::HashSet::new(),
                    &mut remote::CreatedParents::default(),
                    &p,
                )
                .unwrap();
                let pending = permissions::Directories::default();
                let writers = dir_lock::Writers::default();
                let commit =
                    Commit::prepare(&plan, &file_rows, &archives, &pending, &writers).unwrap();
                let state = &plan.pairs[0];
                let ctx = unix::WindowContext {
                    src_root_fd: unix::open_verified_root(
                        &state.roots[0],
                        &state.anchors[0],
                        use_openat2,
                    )
                    .unwrap(),
                    dst_root_fd: unix::open_verified_root(
                        &state.roots[1],
                        &state.anchors[1],
                        use_openat2,
                    )
                    .unwrap(),
                    src_root_id: state.anchors[0].unix_dev_ino().unwrap(),
                    dst_root_id: state.anchors[1].unix_dev_ino().unwrap(),
                    #[cfg(target_os = "linux")]
                    use_openat2,
                };

                let signals = WindowSignals::default();
                let parent_rel = (!rel_dir.is_empty()).then_some(Path::new(rel_dir));
                let moved_src = outside.join("moved_src_root");
                let mut deleted = 0usize;

                let res = unix::run_chunk(
                    &ctx,
                    state,
                    0,
                    1,
                    parent_rel,
                    &chunk,
                    &commit,
                    &p,
                    0,
                    std::time::Instant::now(),
                    DELETE_RECHECK,
                    p.wait_epoch(),
                    &signals,
                    |offset, _| {
                        deleted += 1;
                        if offset == 0 {
                            fs::rename(&state.roots[0], &moved_src).unwrap();
                            let replacement_dir = if rel_dir.is_empty() {
                                fs::create_dir(&state.roots[0]).unwrap();
                                state.roots[0].clone()
                            } else {
                                let d = state.roots[0].join(rel_dir);
                                fs::create_dir_all(&d).unwrap();
                                d
                            };
                            fs::write(replacement_dir.join("f1.txt"), "reappeared-in-new-src")
                                .unwrap();
                        }
                    },
                );

                assert_eq!(deleted, 1, "openat2={use_openat2} rel_dir={rel_dir}");
                let (err_idx, failure) = res.err().unwrap_or_else(|| {
                    panic!(
                        "mid-chunk src_root replacement must fail: openat2={use_openat2} rel_dir={rel_dir}"
                    )
                });
                assert_eq!(err_idx, 1);
                match failure {
                    DeleteFailure::Validation(err) => {
                        assert!(
                            format!("{err:#}").contains("路径已改变"),
                            "unexpected validation error: {err:#}"
                        );
                    }
                    other => panic!("expected Validation, got priority={}", other.priority()),
                }
                assert_eq!(
                    fs::read_to_string(target_dir.join("f1.txt")).unwrap(),
                    "victim-must-survive",
                    "target file must NOT be deleted when src_root was replaced"
                );
            }
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn unix_ancestor_symlink_above_root_is_rejected_mid_chunk_and_on_open() {
        #[cfg(target_os = "linux")]
        let openat2_modes = [true, false];
        #[cfg(not(target_os = "linux"))]
        let openat2_modes = [false];

        for use_openat2 in openat2_modes {
            for swap_side in ["dst", "src"] {
                for rel_dir in ["", "sub"] {
                    let tmp = tempfile::tempdir().unwrap();
                    let base = tmp.path().canonicalize().unwrap();
                    let src_parent = base.join("src_parent");
                    let dst_parent = base.join("dst_parent");
                    let left = src_parent.join("left");
                    let right = dst_parent.join("right");
                    let data = base.join("data");
                    fs::create_dir_all(&left).unwrap();
                    let target_dir = if rel_dir.is_empty() {
                        fs::create_dir_all(&right).unwrap();
                        right.clone()
                    } else {
                        fs::create_dir_all(right.join(rel_dir)).unwrap();
                        right.join(rel_dir)
                    };
                    fs::write(target_dir.join("f0.txt"), "first").unwrap();
                    fs::write(target_dir.join("f1.txt"), "victim-must-survive").unwrap();

                    let job = local_job(&left, &right, Mode::Mirror);
                    let p = Progress::default();
                    let plan = compare(job, &data, &p).unwrap();
                    let file_rows: Vec<&Row> = plan
                        .rows
                        .iter()
                        .filter(|r| r.active() && r.action.deletes() && !r.is_dir())
                        .collect();
                    assert_eq!(file_rows.len(), 2);
                    let ops: Vec<Operation<'_>> = file_rows
                        .iter()
                        .map(|&row| Operation {
                            row,
                            completed: Default::default(),
                            partial: AtomicBool::new(false),
                        })
                        .collect();
                    let chunk: Vec<&Operation<'_>> = ops.iter().collect();

                    let archives = Archives::prepare(
                        &plan,
                        &[],
                        &std::collections::HashSet::new(),
                        &mut remote::CreatedParents::default(),
                        &p,
                    )
                    .unwrap();
                    let pending = permissions::Directories::default();
                    let writers = dir_lock::Writers::default();
                    let commit =
                        Commit::prepare(&plan, &file_rows, &archives, &pending, &writers).unwrap();
                    let state = &plan.pairs[0];
                    let ctx = unix::WindowContext {
                        src_root_fd: unix::open_verified_root(
                            &state.roots[0],
                            &state.anchors[0],
                            use_openat2,
                        )
                        .unwrap(),
                        dst_root_fd: unix::open_verified_root(
                            &state.roots[1],
                            &state.anchors[1],
                            use_openat2,
                        )
                        .unwrap(),
                        src_root_id: state.anchors[0].unix_dev_ino().unwrap(),
                        dst_root_id: state.anchors[1].unix_dev_ino().unwrap(),
                        #[cfg(target_os = "linux")]
                        use_openat2,
                    };

                    let signals = WindowSignals::default();
                    let parent_rel = (!rel_dir.is_empty()).then_some(Path::new(rel_dir));
                    let moved_parent = base.join(format!("{swap_side}_parent_moved"));
                    let mut deleted = 0usize;

                    let res = unix::run_chunk(
                        &ctx,
                        state,
                        0,
                        1,
                        parent_rel,
                        &chunk,
                        &commit,
                        &p,
                        0,
                        std::time::Instant::now(),
                        DELETE_RECHECK,
                        p.wait_epoch(),
                        &signals,
                        |offset, _| {
                            deleted += 1;
                            if offset == 0 {
                                let parent_to_swap = if swap_side == "dst" {
                                    &dst_parent
                                } else {
                                    &src_parent
                                };
                                fs::rename(parent_to_swap, &moved_parent).unwrap();
                                std::os::unix::fs::symlink(&moved_parent, parent_to_swap).unwrap();
                            }
                        },
                    );

                    assert_eq!(
                        deleted, 1,
                        "openat2={use_openat2} side={swap_side} rel_dir={rel_dir}"
                    );
                    let (err_idx, failure) = res.err().unwrap_or_else(|| {
                        panic!(
                            "ancestor symlink swap above {swap_side} root must fail: openat2={use_openat2} rel_dir={rel_dir}"
                        )
                    });
                    assert_eq!(err_idx, 1);
                    match failure {
                        DeleteFailure::Validation(err) => {
                            assert!(
                                format!("{err:#}").contains("路径已改变")
                                    || format!("{err:#}").contains("链接"),
                                "unexpected validation error: {err:#}"
                            );
                        }
                        other => panic!("expected Validation, got priority={}", other.priority()),
                    }

                    // Verify `f1.txt` survived intact via its real (un-symlinked) path.
                    let survivor = if swap_side == "dst" {
                        if rel_dir.is_empty() {
                            moved_parent.join("right/f1.txt")
                        } else {
                            moved_parent.join("right").join(rel_dir).join("f1.txt")
                        }
                    } else {
                        target_dir.join("f1.txt")
                    };
                    assert_eq!(
                        fs::read_to_string(&survivor).unwrap(),
                        "victim-must-survive",
                        "openat2={use_openat2} side={swap_side} rel_dir={rel_dir}: f1.txt MUST survive"
                    );

                    // `open_verified_root` must ALSO reject the ancestor-symlinked root path
                    // in both `openat2` and non-`openat2` modes.
                    let side_idx = usize::from(swap_side == "dst");
                    assert!(
                        unix::open_verified_root(
                            &state.roots[side_idx],
                            &state.anchors[side_idx],
                            use_openat2,
                        )
                        .is_err(),
                        "open_verified_root must reject ancestor symlink above {swap_side} root (openat2={use_openat2})"
                    );
                }
            }
        }
    }
}
