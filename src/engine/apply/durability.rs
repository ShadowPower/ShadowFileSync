//! Local write barriers before destructive work and durable history updates.
use super::*;

pub(super) struct Commit<'a> {
    pub archives: &'a Archives,
    pub pending: &'a permissions::Directories,
    pub writers: &'a dir_lock::Writers,
    #[cfg(target_os = "linux")]
    volumes: Vec<(u64, PathBuf, bool, std::sync::Mutex<File>)>,
    #[cfg(target_os = "linux")]
    failed: std::sync::atomic::AtomicBool,
    #[cfg(target_os = "linux")]
    untrusted_seen: std::sync::atomic::AtomicBool,
}

// A later successful flush cannot absolve an earlier writeback error.
#[derive(Debug)]
pub(super) struct FlushFailure(Option<anyhow::Error>);
impl FlushFailure {
    pub fn new() -> Self {
        Self(None)
    }
    pub fn wrap(err: anyhow::Error) -> anyhow::Error {
        anyhow::Error::new(Self(Some(err)))
    }
    pub fn matches(err: &anyhow::Error) -> bool {
        err.is::<Self>() || err.chain().any(|c| c.is::<Self>())
    }
}
impl std::fmt::Display for FlushFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("无法确认数据已落盘，未更新同步历史。请检查存储设备并重新比较")
    }
}
impl std::error::Error for FlushFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.0
            .as_ref()
            .map(|e| e.as_ref() as &(dyn std::error::Error + 'static))
    }
}

impl<'a> Commit<'a> {
    pub fn prepare(
        plan: &Plan,
        rows: &[&Row],
        archives: &'a Archives,
        pending: &'a permissions::Directories,
        writers: &'a dir_lock::Writers,
    ) -> Result<Self> {
        #[cfg(target_os = "linux")]
        let volumes = {
            use std::os::unix::fs::MetadataExt;
            use std::os::unix::fs::OpenOptionsExt;
            // Linux reports writeback errors since this descriptor was opened.
            // Keep one per filesystem from before the first file transfer.
            let mut paths = std::collections::HashSet::new();
            for row in rows {
                let Some(t) = row.action.target() else {
                    continue;
                };
                let state = &plan.pairs[row.pair];
                if state.server(t).is_none() {
                    paths.insert(
                        row.volume_root(t, row.action.deletes() || row.moves_only())
                            .unwrap_or(&state.roots[t]),
                    );
                }
                if row.sides[t].is_some()
                    && !row.moves_only()
                    && let Some(base) = archives.local_base(row.pair, t)
                {
                    paths.insert(base);
                }
            }
            let mut devs = std::collections::HashSet::new();
            let mut volumes = Vec::new();
            for path in paths {
                let dir = File::options()
                    .read(true)
                    .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
                    .open(path)
                    .with_context(|| format!("无法打开待写入目录：{}", path.display()))?;
                let dev = dir.metadata()?.dev();
                if devs.insert(dev) {
                    let syncfs_trusted = versions::is_syncfs_trusted_fd(&dir);
                    volumes.push((
                        dev,
                        path.to_owned(),
                        syncfs_trusted,
                        std::sync::Mutex::new(dir),
                    ));
                }
            }
            volumes
        };
        #[cfg(not(target_os = "linux"))]
        let _ = (plan, rows);
        Ok(Self {
            archives,
            pending,
            writers,
            #[cfg(target_os = "linux")]
            volumes,
            #[cfg(target_os = "linux")]
            failed: std::sync::atomic::AtomicBool::new(false),
            #[cfg(target_os = "linux")]
            untrusted_seen: std::sync::atomic::AtomicBool::new(false),
        })
    }

    pub fn failed(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            self.failed.load(std::sync::atomic::Ordering::Acquire)
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }

    #[cfg(target_os = "linux")]
    pub fn has_volume(&self, dev: u64) -> bool {
        self.volumes
            .iter()
            .any(|(d, _, trusted, _)| *d == dev && *trusted)
    }

    #[cfg(target_os = "linux")]
    pub fn note_untrusted_mount(&self) {
        self.untrusted_seen
            .store(true, std::sync::atomic::Ordering::Release);
    }

    #[cfg(target_os = "linux")]
    pub fn note_if_untrusted_dev(&self, dev: u64) {
        if !self
            .untrusted_seen
            .load(std::sync::atomic::Ordering::Acquire)
            && !self.has_volume(dev)
        {
            self.note_untrusted_mount();
        }
    }

    pub fn note_if_untrusted_path(&self, path: &Path) {
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::MetadataExt;
            if self
                .untrusted_seen
                .load(std::sync::atomic::Ordering::Acquire)
            {
                return;
            }
            let probe = path.parent().unwrap_or(path);
            if !fs::symlink_metadata(probe).is_ok_and(|m| self.has_volume(m.dev())) {
                self.note_untrusted_mount();
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = path;
        }
    }

    #[cfg(target_os = "linux")]
    pub fn sync_dev(&self, dev: u64) -> Result<()> {
        use std::sync::atomic::Ordering;
        if self.failed.load(Ordering::Acquire) {
            return Err(FlushFailure::wrap(anyhow::anyhow!(
                "批量落盘失败，尚未提交这批文件"
            )));
        }
        let Some((_, _, _, dir)) = self
            .volumes
            .iter()
            .find(|(d, _, trusted, _)| *d == dev && *trusted)
        else {
            return Ok(());
        };
        let guard = dir.lock_ok();
        if self.failed.load(Ordering::Acquire) {
            return Err(FlushFailure::wrap(anyhow::anyhow!(
                "批量落盘失败，尚未提交这批文件"
            )));
        }
        if let Err(err) = rustix::fs::syncfs(&*guard) {
            self.failed.store(true, Ordering::Release);
            return Err(FlushFailure::wrap(
                anyhow::Error::from(err).context("批量落盘失败，尚未提交这批文件"),
            ));
        }
        Ok(())
    }

    pub fn flush(&self, plan: &Plan, operations: &[Operation<'_>]) -> Result<()> {
        #[cfg(target_os = "linux")]
        if self.failed.load(std::sync::atomic::Ordering::Acquire) {
            return Err(anyhow::Error::new(FlushFailure::new()));
        }
        if !operations
            .iter()
            .any(|op| op.completed.get().is_some() || op.partial.load(Relaxed))
        {
            return Ok(());
        }
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
            use std::sync::atomic::Ordering;
            let mut errors = Vec::new();
            let mut has_untrusted = self.untrusted_seen.load(Ordering::Acquire);
            for (_, path, trusted, dir) in &self.volumes {
                if !*trusted {
                    has_untrusted = true;
                    continue;
                }
                let guard = dir.lock_ok();
                if let Err(err) = rustix::fs::syncfs(&*guard) {
                    self.failed.store(true, Ordering::Release);
                    errors.push(
                        anyhow::Error::from(err).context(format!("卷落盘失败：{}", path.display())),
                    );
                }
            }
            if has_untrusted {
                for path in touched_local_parents(plan, operations, self.archives) {
                    // A later directory deletion or rename can retire a parent.
                    let result = match File::options()
                        .read(true)
                        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
                        .open(&path)
                    {
                        Err(e) if e.kind() == ErrorKind::NotFound => continue,
                        Err(e) => Err(e),
                        Ok(dir) => {
                            if dir.metadata().is_ok_and(|m| self.has_volume(m.dev())) {
                                Ok(())
                            } else {
                                crate::safety::flush_directory(&dir)
                            }
                        }
                    };
                    if let Err(err) = result {
                        self.failed.store(true, Ordering::Release);
                        errors.push(
                            anyhow::Error::from(err)
                                .context(format!("目录落盘失败：{}", path.display())),
                        );
                    }
                }
            }
            finish_errors(errors).map_err(FlushFailure::wrap)
        }
        #[cfg(all(unix, not(target_os = "linux")))]
        {
            use std::os::unix::fs::OpenOptionsExt;
            let parents = touched_local_parents(plan, operations, self.archives);
            finish_errors(parents.into_iter().filter_map(|path| {
                // A later directory deletion or rename can retire a parent.
                let result = match File::options()
                    .read(true)
                    .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
                    .open(&path)
                {
                    Err(e) if e.kind() == ErrorKind::NotFound => return None,
                    Err(e) => Err(e),
                    Ok(dir) => crate::safety::flush_directory(&dir),
                };
                result
                    .with_context(|| format!("目录落盘失败：{}", path.display()))
                    .err()
            }))
            .map_err(FlushFailure::wrap)
        }
        #[cfg(not(unix))]
        {
            let _ = plan;
            Ok(())
        }
    }
}

#[cfg(unix)]
fn touched_local_parents(
    plan: &Plan,
    operations: &[Operation<'_>],
    archives: &Archives,
) -> std::collections::HashSet<PathBuf> {
    let mut renamed_dirs: HashMap<(usize, usize), HashMap<String, std::ffi::OsString>> =
        HashMap::new();
    for op in operations {
        if op.completed.get().is_none()
            || op.diff != Diff::Rename
            || !op.is_dir()
            || op.action.deletes()
            || op.follows_links()
        {
            continue;
        }
        let Some(t) = op.action.target() else {
            continue;
        };
        if plan.pairs[op.pair].server(t).is_some() {
            continue;
        }
        if let Some(leaf) = op.path(1 - t).file_name() {
            renamed_dirs
                .entry((op.pair, t))
                .or_default()
                .insert(names::key(&op.rel), leaf.to_owned());
        }
    }

    let insert_parents = |parents: &mut std::collections::HashSet<PathBuf>,
                          path: &Path,
                          root: &Path,
                          renamed: Option<&HashMap<String, std::ffi::OsString>>,
                          fallback_outside_root: bool| {
        if let Ok(rel) = path.strip_prefix(root)
            && let Some(parent) = rel.parent()
        {
            let rewritten;
            let parent = match renamed {
                Some(map) => {
                    rewritten = rewrite_renamed_path(parent, map);
                    rewritten.as_path()
                }
                None => parent,
            };
            for ancestor in parent.ancestors() {
                if ancestor.as_os_str().is_empty() {
                    parents.insert(root.to_owned());
                    break;
                }
                parents.insert(root.join(ancestor));
            }
        } else if fallback_outside_root && let Some(parent) = path.parent() {
            parents.insert(parent.to_owned());
        }
    };

    let mut parents = std::collections::HashSet::new();
    for op in operations {
        if op.completed.get().is_none() && !op.partial.load(Relaxed) {
            continue;
        }
        let Some(t) = op.action.target() else {
            continue;
        };
        if op.sides[t].is_some()
            && !op.moves_only()
            && let Some(base) = archives.local_base(op.pair, t)
        {
            parents.insert(base.to_owned());
        }
        let state = &plan.pairs[op.pair];
        if state.server(t).is_some() {
            continue;
        }
        let target = op.physical(state, t, op.action.deletes() || op.moves_only());
        let root = &state.roots[t];
        let renamed = renamed_dirs.get(&(op.pair, t));
        insert_parents(&mut parents, &target, root, renamed, true);
        if op.diff == Diff::Moved {
            let moved = state.roots[t].join(op.path(1 - t));
            insert_parents(&mut parents, &moved, root, renamed, false);
        }
    }
    parents.extend(archives.touched_local_dirs());
    parents
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::os::unix::fs::OpenOptionsExt;

    #[test]
    fn linux_commit_latches_syncfs_failure_and_filters_untrusted_volumes() {
        let tmp = tempfile::tempdir().unwrap();
        let left = tmp.path().join("left");
        let right = tmp.path().join("right");
        let data = tmp.path().join("data");
        fs::create_dir(&left).unwrap();
        fs::create_dir(&right).unwrap();

        let mut job = Job {
            mode: Mode::Mirror,
            ..Default::default()
        };
        job.pairs[0] = crate::model::Pair {
            local: crate::model::Overrides::default(),
            left: left.display().to_string(),
            right: right.display().to_string(),
        };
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
        let pending = permissions::Directories::default();
        let writers = dir_lock::Writers::default();

        // An O_PATH directory handle is a real kernel-owned fd whose syncfs() fails with EBADF.
        let bad_dir = File::options()
            .read(true)
            .custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(&left)
            .unwrap();
        let good_dir = File::options()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(&right)
            .unwrap();
        // Putting an O_PATH fd in an untrusted FUSE volume proves sync_dev skips syncfs on it.
        let fuse_dir = File::options()
            .read(true)
            .custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(&right)
            .unwrap();

        let commit = Commit {
            archives: &archives,
            pending: &pending,
            writers: &writers,
            volumes: vec![
                (1, left.clone(), true, std::sync::Mutex::new(bad_dir)),
                (2, right.clone(), true, std::sync::Mutex::new(good_dir)),
                (3, right.clone(), false, std::sync::Mutex::new(fuse_dir)),
            ],
            failed: std::sync::atomic::AtomicBool::new(false),
            untrusted_seen: std::sync::atomic::AtomicBool::new(false),
        };

        assert!(!commit.failed());
        assert!(commit.has_volume(1));
        assert!(commit.has_volume(2));
        assert!(!commit.has_volume(3));
        assert!(!commit.has_volume(999));

        commit.sync_dev(2).unwrap();
        commit.sync_dev(3).unwrap();
        commit.sync_dev(999).unwrap();
        assert!(!commit.failed());

        let err = commit.sync_dev(1).unwrap_err();
        assert!(err.is::<FlushFailure>(), "unexpected error: {err:#}");
        assert!(commit.failed());

        // Subsequent sync_dev (even on untrusted/unknown devs) and flush() must stay latched.
        let err2 = commit.sync_dev(2).unwrap_err();
        assert!(err2.is::<FlushFailure>(), "unexpected error: {err2:#}");
        let err_untrusted = commit.sync_dev(3).unwrap_err();
        assert!(
            err_untrusted.is::<FlushFailure>(),
            "unexpected error: {err_untrusted:#}"
        );
        let err_unknown = commit.sync_dev(999).unwrap_err();
        assert!(
            err_unknown.is::<FlushFailure>(),
            "unexpected error: {err_unknown:#}"
        );
        let err3 = commit.flush(&plan, &[]).unwrap_err();
        assert!(err3.is::<FlushFailure>(), "unexpected error: {err3:#}");
    }

    #[test]
    fn linux_commit_flush_syncs_untrusted_and_nested_mount_parents() {
        let tmp = tempfile::tempdir().unwrap();
        let left = tmp.path().join("left");
        let right = tmp.path().join("right");
        let data = tmp.path().join("data");
        fs::create_dir_all(left.join("sub")).unwrap();
        fs::create_dir_all(right.join("sub")).unwrap();
        fs::write(left.join("sub/file.txt"), "payload").unwrap();

        let mut job = Job {
            mode: Mode::Mirror,
            ..Default::default()
        };
        job.pairs[0] = crate::model::Pair {
            local: crate::model::Overrides::default(),
            left: left.display().to_string(),
            right: right.display().to_string(),
        };
        let p = Progress::default();
        let plan = compare(job, &data, &p).unwrap();
        let row = plan
            .rows
            .iter()
            .find(|r| r.rel == Path::new("sub/file.txt"))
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
        let writers = dir_lock::Writers::default();

        // Untrusted (FUSE) root with an O_PATH fd proves flush() does NOT call syncfs()
        // on untrusted volumes, and instead flushes touched parent directories via fsync.
        let fuse_opath = File::options()
            .read(true)
            .custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(&right)
            .unwrap();
        let fuse_commit = Commit {
            archives: &archives,
            pending: &pending,
            writers: &writers,
            volumes: vec![(0, right.clone(), false, std::sync::Mutex::new(fuse_opath))],
            failed: std::sync::atomic::AtomicBool::new(false),
            untrusted_seen: std::sync::atomic::AtomicBool::new(false),
        };
        let op = Operation {
            row,
            completed: Default::default(),
            partial: AtomicBool::new(false),
        };
        op.completed.set(None).unwrap();
        fuse_commit.flush(&plan, std::slice::from_ref(&op)).unwrap();
        assert!(!fuse_commit.failed());

        // Nested mount simulation: `volumes` has a different dev (trusted) and
        // `note_untrusted_mount()` marks that a write landed outside pre-opened roots.
        let good_dir = File::options()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(&right)
            .unwrap();
        let nested_commit = Commit {
            archives: &archives,
            pending: &pending,
            writers: &writers,
            volumes: vec![(
                u64::MAX,
                right.clone(),
                true,
                std::sync::Mutex::new(good_dir),
            )],
            failed: std::sync::atomic::AtomicBool::new(false),
            untrusted_seen: std::sync::atomic::AtomicBool::new(false),
        };
        nested_commit.note_untrusted_mount();
        nested_commit
            .flush(&plan, std::slice::from_ref(&op))
            .unwrap();
        assert!(!nested_commit.failed());

        // Replace `right/sub` with a regular file so opening the parent with O_DIRECTORY fails
        // with ENOTDIR, proving flush() actually opens/flushes untrusted parents and latches errors.
        fs::remove_dir(right.join("sub")).unwrap();
        fs::write(right.join("sub"), "not-a-directory").unwrap();
        let err = nested_commit
            .flush(&plan, std::slice::from_ref(&op))
            .unwrap_err();
        assert!(err.is::<FlushFailure>(), "unexpected error: {err:#}");
        assert!(nested_commit.failed());
    }

    #[test]
    fn linux_batch_verified_and_hdd_batch_handle_untrusted_volume_without_syncfs() {
        use std::os::unix::fs::MetadataExt;
        use std::sync::atomic::Ordering;

        for mode in ["batch", "verified_batch", "hdd_batch"] {
            let tmp = tempfile::tempdir().unwrap();
            let left = tmp.path().join("left");
            let right = tmp.path().join("right");
            let data = tmp.path().join("data");
            fs::create_dir(&left).unwrap();
            fs::create_dir(&right).unwrap();

            for i in 0..4usize {
                fs::write(left.join(format!("f{i}.bin")), vec![(i as u8) + 1; 4096]).unwrap();
            }

            let mut job = Job {
                mode: Mode::Mirror,
                verify: mode == "verified_batch",
                ..Default::default()
            };
            job.pairs[0] = crate::model::Pair {
                local: crate::model::Overrides::default(),
                left: left.display().to_string(),
                right: right.display().to_string(),
            };
            let p = Progress::default();
            let plan = compare(job, &data, &p).unwrap();
            let ops: Vec<Operation<'_>> = plan
                .rows
                .iter()
                .filter(|r| r.active())
                .map(|row| Operation {
                    row,
                    completed: Default::default(),
                    partial: AtomicBool::new(false),
                })
                .collect();
            assert_eq!(ops.len(), 4);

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
            let right_dev = fs::metadata(&right).unwrap().dev();
            // Untrusted FUSE root with an O_PATH fd: any accidental syncfs() call fails with EBADF.
            let opath = File::options()
                .read(true)
                .custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW)
                .open(&right)
                .unwrap();
            let commit = Commit {
                archives: &archives,
                pending: &pending,
                writers: &writers,
                volumes: vec![(
                    right_dev,
                    right.clone(),
                    false,
                    std::sync::Mutex::new(opath),
                )],
                failed: std::sync::atomic::AtomicBool::new(false),
                untrusted_seen: std::sync::atomic::AtomicBool::new(false),
            };
            assert!(!commit.has_volume(right_dev));

            match mode {
                "batch" | "verified_batch" => plan.batch(&ops, &commit, &p).unwrap(),
                "hdd_batch" => plan.hdd_batch_wave(&ops, &commit, &p).unwrap(),
                _ => unreachable!(),
            }
            assert!(
                commit.untrusted_seen.load(Ordering::Acquire),
                "mode={mode} should note untrusted mount"
            );
            commit.flush(&plan, &ops).unwrap();
            assert!(!commit.failed());

            for i in 0..4usize {
                assert_eq!(
                    fs::read(right.join(format!("f{i}.bin"))).unwrap(),
                    vec![(i as u8) + 1; 4096]
                );
            }
        }
    }

    #[test]
    fn linux_syncfs_magic_rejects_fuse_smb_cifs_9p_including_sign_extended() {
        use versions::is_syncfs_trusted_magic;
        assert!(!is_syncfs_trusted_magic(0x6573_5546)); // FUSE_SUPER_MAGIC
        assert!(!is_syncfs_trusted_magic(0xff53_4d42)); // CIFS_SUPER_MAGIC
        assert!(!is_syncfs_trusted_magic(0xfe53_4d42)); // SMB2_SUPER_MAGIC
        assert!(!is_syncfs_trusted_magic(0x517b)); // SMB_SUPER_MAGIC
        assert!(!is_syncfs_trusted_magic(0x0102_1997)); // V9FS_MAGIC

        // 32-bit sign-extended forms of CIFS / SMB2 magic values
        assert!(!is_syncfs_trusted_magic(0xffff_ffff_ff53_4d42));
        assert!(!is_syncfs_trusted_magic(0xffff_ffff_fe53_4d42));

        // Native local filesystems remain trusted
        assert!(is_syncfs_trusted_magic(0xef53)); // EXT4_SUPER_MAGIC
        assert!(is_syncfs_trusted_magic(0x9123_683e)); // BTRFS_SUPER_MAGIC
        assert!(is_syncfs_trusted_magic(0x5846_5342)); // XFS_SUPER_MAGIC
        assert!(is_syncfs_trusted_magic(0x0102_1994)); // TMPFS_MAGIC
    }

    #[test]
    fn linux_commit_note_if_untrusted_path_marks_nested_mount_for_metadata_ops() {
        use std::os::unix::fs::MetadataExt;
        use std::sync::atomic::Ordering;

        let tmp = tempfile::tempdir().unwrap();
        let left = tmp.path().join("left");
        let right = tmp.path().join("right");
        let data = tmp.path().join("data");
        fs::create_dir_all(left.join("sub")).unwrap();
        fs::create_dir_all(right.join("sub")).unwrap();

        let mut job = Job {
            mode: Mode::Mirror,
            ..Default::default()
        };
        job.pairs[0] = crate::model::Pair {
            local: crate::model::Overrides::default(),
            left: left.display().to_string(),
            right: right.display().to_string(),
        };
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
        let pending = permissions::Directories::default();
        let writers = dir_lock::Writers::default();
        let real_dev = fs::metadata(&right).unwrap().dev();

        // Trusted matching volume: probing child path must NOT mark untrusted_seen.
        let good_dir = File::options()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(&right)
            .unwrap();
        let trusted_commit = Commit {
            archives: &archives,
            pending: &pending,
            writers: &writers,
            volumes: vec![(
                real_dev,
                right.clone(),
                true,
                std::sync::Mutex::new(good_dir),
            )],
            failed: std::sync::atomic::AtomicBool::new(false),
            untrusted_seen: std::sync::atomic::AtomicBool::new(false),
        };
        trusted_commit.note_if_untrusted_path(&right.join("sub/newdir"));
        assert!(!trusted_commit.untrusted_seen.load(Ordering::Acquire));

        // Nested mount (different dev than pre-opened root): probing child path MUST mark untrusted_seen.
        let other_dir = File::options()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(&right)
            .unwrap();
        let nested_commit = Commit {
            archives: &archives,
            pending: &pending,
            writers: &writers,
            volumes: vec![(
                real_dev.wrapping_add(1),
                right.clone(),
                true,
                std::sync::Mutex::new(other_dir),
            )],
            failed: std::sync::atomic::AtomicBool::new(false),
            untrusted_seen: std::sync::atomic::AtomicBool::new(false),
        };
        nested_commit.note_if_untrusted_path(&right.join("sub/newdir"));
        assert!(nested_commit.untrusted_seen.load(Ordering::Acquire));

        // note_if_untrusted_dev must have identical semantics for trusted vs untrusted/nested devs.
        let good_dir2 = File::options()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(&right)
            .unwrap();
        let dev_commit = Commit {
            archives: &archives,
            pending: &pending,
            writers: &writers,
            volumes: vec![
                (
                    real_dev,
                    right.clone(),
                    true,
                    std::sync::Mutex::new(good_dir2),
                ),
                (
                    real_dev.wrapping_add(2),
                    right.clone(),
                    false,
                    std::sync::Mutex::new(
                        File::options()
                            .read(true)
                            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
                            .open(&right)
                            .unwrap(),
                    ),
                ),
            ],
            failed: std::sync::atomic::AtomicBool::new(false),
            untrusted_seen: std::sync::atomic::AtomicBool::new(false),
        };
        dev_commit.note_if_untrusted_dev(real_dev);
        assert!(!dev_commit.untrusted_seen.load(Ordering::Acquire));
        // Untrusted volume dev must mark untrusted_seen.
        dev_commit.note_if_untrusted_dev(real_dev.wrapping_add(2));
        assert!(dev_commit.untrusted_seen.load(Ordering::Acquire));
        // Unknown (nested mount) dev must also mark untrusted_seen.
        dev_commit.untrusted_seen.store(false, Ordering::Release);
        dev_commit.note_if_untrusted_dev(real_dev.wrapping_add(99));
        assert!(dev_commit.untrusted_seen.load(Ordering::Acquire));
    }
}

#[cfg(all(test, unix))]
mod unix_tests {
    use super::*;

    #[test]
    fn touched_local_parents_includes_version_archive_subdirs_and_remote_local_vault() {
        let tmp = tempfile::tempdir().unwrap();
        let left = tmp.path().join("left");
        let right = tmp.path().join("right");
        let vault = tmp.path().join("vault");
        let data = tmp.path().join("data");
        fs::create_dir_all(left.join("sub/deep")).unwrap();
        fs::create_dir_all(right.join("sub/deep")).unwrap();
        fs::create_dir_all(&vault).unwrap();
        fs::write(left.join("sub/deep/file.txt"), "updated-payload").unwrap();
        fs::write(right.join("sub/deep/file.txt"), "old").unwrap();

        let mut job = Job {
            mode: Mode::Mirror,
            ..Default::default()
        };
        job.pairs[0] = crate::model::Pair {
            local: crate::model::Overrides::default(),
            left: left.display().to_string(),
            right: right.display().to_string(),
        };
        job.protection.deletion = Deletion::Versions;
        job.protection.style = crate::model::Style::Folder;
        job.protection.folder = vault.display().to_string();

        let p = Progress::default();
        let mut plan = compare(job, &data, &p).unwrap();
        let row_idx = plan
            .rows
            .iter()
            .position(|r| r.rel == Path::new("sub/deep/file.txt"))
            .unwrap();
        let archives = Archives::prepare(
            &plan,
            &[&plan.rows[row_idx]],
            &std::collections::HashSet::new(),
            &mut remote::CreatedParents::default(),
            &p,
        )
        .unwrap();
        let archived = match archives.remove(&plan, &plan.rows[row_idx], &p).unwrap() {
            versions::Removal::Moved(path) | versions::Removal::Copied(path) => path,
            versions::Removal::Discarded => panic!("expected archived path"),
        };
        let vault_base = vault.canonicalize().unwrap();
        assert!(archived.starts_with(&vault_base));

        let op = Operation {
            row: &plan.rows[row_idx],
            completed: Default::default(),
            partial: AtomicBool::new(false),
        };
        op.completed.set(None).unwrap();
        let parents = touched_local_parents(&plan, std::slice::from_ref(&op), &archives);

        let mut expected_depth = 0usize;
        for ancestor in archived.ancestors().skip(1) {
            if !ancestor.starts_with(&vault_base) {
                break;
            }
            assert!(
                parents.contains(ancestor),
                "missing archive ancestor: {}",
                ancestor.display()
            );
            expected_depth += 1;
            if ancestor == vault_base {
                break;
            }
        }
        assert!(
            expected_depth >= 6,
            "expected base/.shadowfilesync/<id>/versions/<ts>/sub/deep chain, got depth {expected_depth}"
        );

        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::OpenOptionsExt;
            let pending = permissions::Directories::default();
            let writers = dir_lock::Writers::default();
            let vault_opath = File::options()
                .read(true)
                .custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW)
                .open(&vault_base)
                .unwrap();
            let commit = Commit {
                archives: &archives,
                pending: &pending,
                writers: &writers,
                volumes: vec![(
                    0,
                    vault_base.clone(),
                    false,
                    std::sync::Mutex::new(vault_opath),
                )],
                failed: std::sync::atomic::AtomicBool::new(false),
                untrusted_seen: std::sync::atomic::AtomicBool::new(false),
            };
            commit.flush(&plan, std::slice::from_ref(&op)).unwrap();
            assert!(!commit.failed());

            // Replace intermediate archive leaf directory with a regular file to prove
            // Commit::flush actually opens and flushes intermediate archive subdirs.
            let leaf_dir = archived.parent().unwrap().to_owned();
            fs::remove_file(&archived).unwrap();
            fs::remove_dir(&leaf_dir).unwrap();
            fs::write(&leaf_dir, "not-a-dir").unwrap();
            let err = commit.flush(&plan, std::slice::from_ref(&op)).unwrap_err();
            assert!(err.is::<FlushFailure>(), "unexpected error: {err:#}");
            assert!(commit.failed());
        }

        // Remote target archiving into a local custom vault must still include
        // all intermediate local archive directories despite `state.server(t).is_some()`.
        let (server, worker) = remote::workspace_server(vec![]);
        plan.pairs[0].anchors[1].server = Some(std::sync::Arc::new(server));
        assert!(plan.pairs[0].server(1).is_some());

        let remote_vault = tmp.path().join("remote-vault");
        fs::create_dir(&remote_vault).unwrap();
        let remote_vault = remote_vault.canonicalize().unwrap();
        let bridge_archived = remote_vault
            .join(".shadowfilesync/0123456789abcdef01234567/versions/20260101-000000-000000-1/sub/file.txt");
        let mut remote_archives = Archives::prepare(
            &plan,
            &[],
            &std::collections::HashSet::new(),
            &mut remote::CreatedParents::default(),
            &p,
        )
        .unwrap();
        remote_archives.record_test_bridge_archive(
            0,
            1,
            remote_vault.clone(),
            bridge_archived.clone(),
        );

        let remote_op = Operation {
            row: &plan.rows[row_idx],
            completed: Default::default(),
            partial: AtomicBool::new(false),
        };
        remote_op.completed.set(None).unwrap();
        let remote_parents =
            touched_local_parents(&plan, std::slice::from_ref(&remote_op), &remote_archives);
        for ancestor in bridge_archived.ancestors().skip(1) {
            if !ancestor.starts_with(&remote_vault) {
                break;
            }
            assert!(
                remote_parents.contains(ancestor),
                "missing remote-vault archive ancestor: {}",
                ancestor.display()
            );
            if ancestor == remote_vault {
                break;
            }
        }
        assert!(
            !remote_parents.contains(&plan.pairs[0].roots[1]),
            "remote target root should not be flushed locally"
        );
        worker.join().unwrap();
    }

    #[test]
    fn touched_local_parents_rewrites_completed_dir_rename_parents() {
        let tmp = tempfile::tempdir().unwrap();
        let left = tmp.path().join("left");
        let right = tmp.path().join("right");
        let data = tmp.path().join("data");
        fs::create_dir_all(left.join("Outer/Inner")).unwrap();
        fs::create_dir_all(right.join("outer/inner")).unwrap();
        fs::write(left.join("Outer/Inner/updated.txt"), "new-payload").unwrap();
        fs::write(right.join("outer/inner/updated.txt"), "old").unwrap();
        fs::write(right.join("outer/inner/removed.txt"), "gone").unwrap();

        let mut job = Job {
            mode: Mode::Mirror,
            ..Default::default()
        };
        job.pairs[0] = crate::model::Pair {
            local: crate::model::Overrides::default(),
            left: left.display().to_string(),
            right: right.display().to_string(),
        };
        let p = Progress::default();
        let plan = compare(job, &data, &p).unwrap();
        let right_root = plan.pairs[0].roots[1].clone();
        let archives = Archives::prepare(
            &plan,
            &[],
            &std::collections::HashSet::new(),
            &mut remote::CreatedParents::default(),
            &p,
        )
        .unwrap();

        assert!(
            plan.rows
                .iter()
                .any(|r| r.diff == Diff::Rename && r.is_dir() && names::key(&r.rel) == "OUTER")
        );
        assert!(plan.rows.iter().any(|r| {
            r.diff == Diff::Rename && r.is_dir() && names::key(&r.rel) == "OUTER/INNER"
        }));

        // Case 1: Child write/delete + both directory Diff::Rename ops completed ->
        // parents must use post-rename spelling `Outer/Inner` and `Outer`.
        let ops_all: Vec<Operation<'_>> = plan
            .rows
            .iter()
            .filter(|r| r.active())
            .map(|row| {
                let op = Operation {
                    row,
                    completed: Default::default(),
                    partial: AtomicBool::new(false),
                };
                op.completed.set(None).unwrap();
                op
            })
            .collect();
        let parents_all = touched_local_parents(&plan, &ops_all, &archives);
        assert!(parents_all.contains(&right_root.join("Outer/Inner")));
        assert!(parents_all.contains(&right_root.join("Outer")));
        assert!(parents_all.contains(&right_root));
        assert!(!parents_all.contains(&right_root.join("outer/inner")));
        assert!(!parents_all.contains(&right_root.join("outer")));

        // Case 2: Only outer directory rename completed; inner rename did not ->
        // parents must reflect `Outer/inner` and `Outer`.
        let ops_partial: Vec<Operation<'_>> = plan
            .rows
            .iter()
            .filter(|r| r.active())
            .map(|row| {
                let op = Operation {
                    row,
                    completed: Default::default(),
                    partial: AtomicBool::new(false),
                };
                let is_inner_rename = row.diff == Diff::Rename
                    && row.is_dir()
                    && names::key(&row.rel) == "OUTER/INNER";
                if !is_inner_rename {
                    op.completed.set(None).unwrap();
                }
                op
            })
            .collect();
        let parents_partial = touched_local_parents(&plan, &ops_partial, &archives);
        assert!(parents_partial.contains(&right_root.join("Outer/inner")));
        assert!(parents_partial.contains(&right_root.join("Outer")));
        assert!(!parents_partial.contains(&right_root.join("Outer/Inner")));

        // Case 3: Neither directory rename completed; only child ops completed ->
        // parents keep pre-rename spelling `outer/inner` and `outer`.
        let ops_children_only: Vec<Operation<'_>> = plan
            .rows
            .iter()
            .filter(|r| r.active())
            .map(|row| {
                let op = Operation {
                    row,
                    completed: Default::default(),
                    partial: AtomicBool::new(false),
                };
                if !(row.diff == Diff::Rename && row.is_dir()) {
                    op.completed.set(None).unwrap();
                }
                op
            })
            .collect();
        let parents_children_only = touched_local_parents(&plan, &ops_children_only, &archives);
        assert!(parents_children_only.contains(&right_root.join("outer/inner")));
        assert!(parents_children_only.contains(&right_root.join("outer")));
        assert!(!parents_children_only.contains(&right_root.join("Outer/Inner")));

        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::OpenOptionsExt;
            // Perform the directory renames on disk so `outer` no longer exists on
            // case-sensitive Linux, then verify Commit::flush opens `Outer/Inner`.
            fs::remove_file(right_root.join("outer/inner/removed.txt")).unwrap();
            fs::write(right_root.join("outer/inner/updated.txt"), "new-payload").unwrap();
            fs::rename(
                right_root.join("outer/inner"),
                right_root.join("outer/Inner"),
            )
            .unwrap();
            fs::rename(right_root.join("outer"), right_root.join("Outer")).unwrap();

            let pending = permissions::Directories::default();
            let writers = dir_lock::Writers::default();
            let opath = File::options()
                .read(true)
                .custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW)
                .open(&right_root)
                .unwrap();
            let commit = Commit {
                archives: &archives,
                pending: &pending,
                writers: &writers,
                volumes: vec![(0, right_root.clone(), false, std::sync::Mutex::new(opath))],
                failed: std::sync::atomic::AtomicBool::new(false),
                untrusted_seen: std::sync::atomic::AtomicBool::new(false),
            };
            commit.flush(&plan, &ops_all).unwrap();
            assert!(!commit.failed());

            // Replace post-rename `Outer/Inner` with a regular file to prove Commit::flush
            // actually opens `Outer/Inner` instead of hitting ENOENT on `outer/inner`.
            fs::remove_file(right_root.join("Outer/Inner/updated.txt")).unwrap();
            fs::remove_dir(right_root.join("Outer/Inner")).unwrap();
            fs::write(right_root.join("Outer/Inner"), "not-a-dir").unwrap();
            let err = commit.flush(&plan, &ops_all).unwrap_err();
            assert!(err.is::<FlushFailure>(), "unexpected error: {err:#}");
            assert!(commit.failed());
        }
    }
}
