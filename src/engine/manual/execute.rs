use super::*;
use crate::model::Deletion;
use crate::peer::protocol::BatchDeleteReq;
use remote::peer::{delete_item, rel_to_wire, validate_item};

impl EditMode {
    fn delete_rule(self) -> crate::model::Protection {
        crate::model::Protection {
            deletion: if self == Self::Recycle {
                Deletion::Recycle
            } else {
                Deletion::Permanent
            },
            ..Default::default()
        }
    }
}

type Siblings = HashMap<PathBuf, HashMap<String, Option<std::ffi::OsString>>>;

fn is_peer_lock_err(msg: &str) -> bool {
    msg.contains("ERR_LOCK:") || msg.contains("(ERR_LOCK)")
}

fn is_fatal_peer_outcome(msg: &str) -> bool {
    sfs_peer::platform::fatal_error_prefix(msg).is_some()
}

enum PeerDeleteBatchOutcome {
    Done(usize),
    Retryable {
        completed: usize,
        error: anyhow::Error,
    },
    Fatal {
        completed: usize,
        lock_lost: bool,
        error: anyhow::Error,
    },
}

fn classify_peer_delete_outcomes(
    results: &[crate::peer::protocol::BatchOpOutcome],
) -> Result<PeerDeleteBatchOutcome> {
    let mut completed = 0;
    let mut retryable: Option<anyhow::Error> = None;
    let mut fatal: Option<(bool, anyhow::Error)> = None;
    for result in results {
        ensure!(!result.skipped, "远程文件删除未完成");
        if result.ok {
            ensure!(
                retryable.is_none() && fatal.is_none(),
                "远程删除结果顺序异常，已停止操作"
            );
            completed += 1;
        } else if retryable.is_none() && fatal.is_none() {
            if is_peer_lock_err(&result.error) {
                fatal = Some((true, anyhow::anyhow!("{}", result.error)));
            } else if is_fatal_peer_outcome(&result.error) {
                fatal = Some((false, anyhow::anyhow!("{}", result.error)));
            } else {
                retryable = Some(anyhow::anyhow!("{}", result.error));
            }
        }
    }
    if let Some((lock_lost, error)) = fatal {
        return Ok(PeerDeleteBatchOutcome::Fatal {
            completed,
            lock_lost,
            error,
        });
    }
    if let Some(error) = retryable {
        return Ok(PeerDeleteBatchOutcome::Retryable { completed, error });
    }
    Ok(PeerDeleteBatchOutcome::Done(completed))
}

impl Plan {
    pub(super) fn check_rename_name(
        &self,
        item: &EditItem,
        name: &str,
        parents: &mut Siblings,
        p: &Progress,
    ) -> Result<()> {
        let path = self.edit_path(item);
        let parent = path.parent().unwrap();
        let occupied = match parents.entry(parent.to_owned()) {
            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::hash_map::Entry::Vacant(e) => {
                let mut siblings = HashMap::new();
                for leaf in self.edit_children(item, parent, p)? {
                    siblings
                        .entry(names::key(Path::new(&leaf)))
                        .and_modify(|entry| *entry = None)
                        .or_insert(Some(leaf));
                }
                e.insert(siblings)
            }
        };
        let to = names::key(Path::new(name));
        let source = path.file_name().unwrap();
        let from = names::key(Path::new(source));
        // Verify the exact spelling and reject ambiguous names,
        // including aliases added after the preview and broken links.
        ensure!(
            occupied.get(&from).and_then(|s| s.as_deref()) == Some(source),
            "原名称已改变或出现同名项目：{}",
            path.display()
        );
        if to != from {
            ensure!(
                occupied.insert(to, None).is_none(),
                "目标已存在，无法更名：{}",
                path.with_file_name(name).display()
            );
        }
        occupied.insert(from, None);
        Ok(())
    }

    // Keep manual edits in selection order. A directory needs its own
    // non-empty check and skipped-child protection, even on a peer.
    pub(super) fn peer_delete_count(&self, mode: EditMode, items: &[EditItem]) -> usize {
        let first = &items[0];
        let pair = self.rows[first.id].pair;
        let side = first.side;
        if mode == EditMode::Rename
            || self.pairs[pair]
                .server(side)
                .is_none_or(|s| s.peer.is_none())
        {
            return 0;
        }
        let mut bytes = 0;
        let mut hash_bytes = 0u64;
        let limit = remote::peer::delete_limit(mode.delete_rule().deletion);
        items
            .iter()
            .take(limit)
            .take_while(|item| {
                let row = &self.rows[item.id];
                if item.side != side || row.pair != pair || row.follows_links() {
                    return false;
                }
                let stamp = row.entry_stamp(side);
                bytes += row.path(side).as_os_str().len();
                if stamp.hash.is_some() {
                    hash_bytes = hash_bytes.saturating_add(stamp.size);
                }
                !stamp.dir
                    && stamp.extra().link.is_none()
                    && !stamp.seconds_only
                    && bytes <= 2 * 1024 * 1024
                    && hash_bytes <= 128 * 1024 * 1024
            })
            .count()
    }

    pub(super) fn check_peer_deletes(&self, items: &[EditItem]) -> Result<()> {
        let side = items[0].side;
        let state = &self.pairs[self.rows[items[0].id].pair];
        let peer = state.server(side).unwrap().peer.as_ref().unwrap();
        let checks = items
            .iter()
            .enumerate()
            .map(|(i, item)| {
                let row = &self.rows[item.id];
                validate_item(i as u32, row.path(side), Some(row.entry_stamp(side)))
            })
            .collect::<Result<Vec<_>>>()?;
        peer.validate_delete_batch(checks)
    }

    fn edit_peer_files(
        &self,
        mode: EditMode,
        items: &[EditItem],
        p: &Progress,
    ) -> Result<(usize, Option<anyhow::Error>)> {
        let side = items[0].side;
        let state = &self.pairs[self.rows[items[0].id].pair];
        let server = state.server(side).unwrap();
        let peer = server.peer.as_ref().unwrap();
        let rule = mode.delete_rule();
        server.check_rule(&rule)?;
        let request = BatchDeleteReq {
            root_path: peer.root_wire.clone(),
            deletion: rule.deletion,
            version_folder: String::new(),
            version_style: rule.style,
            timestamp_tag: String::new(),
            retain: false,
            continue_on_error: false,
            items: items
                .iter()
                .enumerate()
                .map(|(i, item)| {
                    let row = &self.rows[item.id];
                    Ok(delete_item(
                        i as u32,
                        rel_to_wire(row.path(side))?,
                        row.entry_stamp(side),
                    ))
                })
                .collect::<Result<_>>()?,
        };
        p.check()?;
        server.check_writer()?;
        // The peer revalidates each file immediately before removing it.
        // A lost reply must never fall back to resending individual deletes.
        let path = self.edit_path(&items[0]);
        let _file = p.track(if mode == EditMode::Recycle {
            FileTask::Recycle(path)
        } else {
            FileTask::Delete(path)
        });
        let results = match peer.session()?.batch_delete(&request) {
            Ok(results) => results,
            Err(e) => {
                if is_peer_lock_err(&format!("{e:#}")) {
                    peer.invalidate_lock();
                    p.lock_lost.store(true, Relaxed);
                }
                return Err(e);
            }
        };
        match classify_peer_delete_outcomes(&results)? {
            PeerDeleteBatchOutcome::Done(completed) => {
                p.done.fetch_add(completed as u64, Relaxed);
                Ok((completed, None))
            }
            PeerDeleteBatchOutcome::Retryable { completed, error } => {
                p.done.fetch_add(completed as u64, Relaxed);
                Ok((completed, Some(error)))
            }
            PeerDeleteBatchOutcome::Fatal {
                completed,
                lock_lost,
                error,
            } => {
                p.done.fetch_add(completed as u64, Relaxed);
                if lock_lost {
                    peer.invalidate_lock();
                    p.lock_lost.store(true, Relaxed);
                }
                Err(error)
            }
        }
    }

    fn edit_one(
        &self,
        mode: EditMode,
        item: &EditItem,
        mut batch_error: Option<anyhow::Error>,
        writers: &dir_lock::Writers,
        p: &Progress,
    ) -> Result<bool> {
        let row = &self.rows[item.id];
        let side = item.side;
        let state = &self.pairs[row.pair];
        let path = self.edit_path(item);
        let name = item.name.as_deref();
        let _file = p.track(match mode {
            EditMode::Rename => FileTask::Rename(path.clone(), path.with_file_name(name.unwrap())),
            EditMode::Remove => FileTask::Delete(path.clone()),
            EditMode::Recycle => FileTask::Recycle(path.clone()),
        });
        let rel = row.path(side);
        let server = state.server(side);
        let stamp = row.entry_stamp(side);
        let mut saved = stamp.clone();
        self.validate_edit(item, p)?;
        let replayable = mode != EditMode::Recycle
            && !row.follows_links()
            && !stamp.dir
            && stamp.document.is_none();
        // Avoid downloading files for an ordinary server-side rename.
        // Automatic retries require evidence from before the first attempt.
        if replayable
            && self.job.retry_count > 0
            && saved.hash.is_none()
            && saved.extra().link.is_none()
        {
            saved.hash = Some(retry::run(&self.job, p, || {
                row.content_hash(state, side, p)
            })?);
            self.validate_edit(item, p)?;
        }
        // A local file may be replaced by another copy with identical bytes
        // while the dialog is open. Track its object identity without holding
        // an open handle across rename/delete (which breaks Windows SMB/FAT)
        // and without following symlinks or blocking on Unix FIFOs.
        #[cfg(unix)]
        let pin = || -> Result<Option<(u64, u64)>> {
            use std::os::unix::fs::MetadataExt;
            if server.is_none() && replayable && stamp.extra().link.is_none() {
                let meta = fs::symlink_metadata(&path)?;
                ensure!(!meta.is_symlink(), "原文件已被替换为符号链接，请重新比较");
                return Ok(Some((meta.dev(), meta.ino())));
            }
            Ok(None)
        };
        #[cfg(windows)]
        let pin = || -> Result<Option<std::num::NonZeroU64>> {
            if server.is_none() && replayable && stamp.extra().link.is_none() {
                return Ok(file_id::exact_at(&path));
            }
            Ok(None)
        };
        #[cfg(not(any(unix, windows)))]
        let pin = || -> Result<Option<same_file::Handle>> {
            if server.is_none() && replayable && stamp.extra().link.is_none() {
                return Ok(Some(same_file::Handle::from_path(&path)?));
            }
            Ok(None)
        };
        let mut identity = if self.job.retry_count > 0 {
            pin()?
        } else {
            None
        };
        #[cfg(unix)]
        type PinnedId = (u64, u64);
        #[cfg(windows)]
        type PinnedId = std::num::NonZeroU64;
        #[cfg(not(any(unix, windows)))]
        type PinnedId = same_file::Handle;
        let recheck = |saved: &Stamp, identity: &Option<PinnedId>| -> Result<()> {
            p.check()?;
            if let Some(remote) = server {
                remote.check_writer()?;
                remote.check_root(p)?;
                state.anchors[side].verify_drive(p)?;
            } else {
                writers.verify_root(&state.roots[side])?;
                state.anchors[side].verify_local()?;
            }
            if let Some(fresh) = self.recheck_ignores(p)? {
                fresh.check_visible(row)?;
            }
            self.validate_edit(item, p)?;
            if stamp.hash.is_none()
                && let Some(hash) = saved.hash
            {
                ensure!(
                    row.content_hash(state, side, p)? == hash,
                    "原文件内容已改变，请重新比较"
                );
                self.validate_edit(item, p)?;
            }
            if let Some(original) = identity {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    let meta = fs::symlink_metadata(&path)?;
                    ensure!(
                        !meta.is_symlink() && (meta.dev(), meta.ino()) == *original,
                        "原文件已被替换，请重新比较"
                    );
                }
                #[cfg(windows)]
                {
                    ensure!(
                        file_id::exact_at(&path) == Some(*original),
                        "原文件已被替换，请重新比较"
                    );
                }
                #[cfg(not(any(unix, windows)))]
                {
                    ensure!(
                        &same_file::Handle::from_path(&path)? == original,
                        "原文件已被替换，请重新比较"
                    );
                }
            }
            // Also verify the exact source spelling before repeating a deletion.
            let leaf = path
                .file_name()
                .and_then(|s| s.to_str())
                .context("无法核实原文件名")?;
            self.check_rename_name(item, name.unwrap_or(leaf), &mut Siblings::new(), p)?;
            if let Some(remote) = server {
                remote.check_writer()
            } else {
                writers.verify_root(&state.roots[side])
            }
        };
        let perform = |saved: &Stamp| -> Result<()> {
            p.check()?;
            if let Some(name) = name {
                let target = path.with_file_name(name);
                return self.rename_entry(item, &path, &target, saved);
            }
            if let Some(server) = server {
                let rule = mode.delete_rule();
                ensure!(
                    server.delete(rel, saved, &rule, self.at, false, p)?,
                    "目录已不为空"
                );
            } else if mode == EditMode::Recycle {
                if stamp.dir {
                    ensure!(fs::read_dir(&path)?.next().is_none(), "目录已不为空");
                }
                crate::engine::recycle::file(&path)?;
            } else if stamp.dir {
                match fs::remove_dir(&path) {
                    #[cfg(windows)]
                    Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                        transfer::clear_readonly(&path);
                        fs::remove_dir(&path)?;
                    }
                    result => result?,
                }
            } else {
                stamp.unlink(&path)?;
            }
            Ok(())
        };
        let mut attempted = false;
        loop {
            let mut guarded = || {
                if attempted {
                    // Stop immediately on a failed guard, even if the guard
                    // itself returned a transient IO error.
                    recheck(&saved, &identity)
                        .map_err(|e| anyhow::anyhow!("无法安全重试：{e:#}"))?;
                }
                attempted = true;
                perform(&saved)
            };
            let result = if let Some(error) = batch_error.take() {
                Err(error)
            } else if replayable {
                retry::run(&self.job, p, guarded)
            } else {
                guarded()
            };
            let Err(error) = result else { return Ok(true) };
            let error = error.context(format!("{}失败：{}", mode.label(), path.display()));
            p.check()?;
            if row.follows_links() || (!p.can_prompt() && !self.job.continue_on_error) {
                return Err(error);
            }
            if let Err(reason) = recheck(&saved, &identity) {
                return Err(error).context(format!("无法确认操作后的文件状态：{reason:#}"));
            }
            let can_retry = replayable && !self.job.continue_on_error;
            if can_retry && identity.is_none() {
                identity = pin()?;
            }
            // With automatic retries off, pin the content across the dialog.
            let can_retry = can_retry
                && (saved.hash.is_some() || saved.extra().link.is_some() || {
                    saved.hash = row.content_hash(state, side, p).ok();
                    saved.hash.is_some()
                });
            if !self.retry_or_skip(p, row.pair, rel, mode.label(), error, can_retry)? {
                return Ok(false);
            }
            recheck(&saved, &identity)?;
            attempted = false;
        }
    }

    fn rename_entry(
        &self,
        item: &EditItem,
        path: &Path,
        target: &Path,
        saved: &Stamp,
    ) -> Result<()> {
        let row = &self.rows[item.id];
        if let Some(remote) = self.pairs[row.pair].server(item.side) {
            let rel = row.path(item.side);
            let to = rel.with_file_name(target.file_name().unwrap());
            if saved.hash.is_some() || saved.extra().link.is_some() {
                return remote.publish_verified(rel, &to, saved, || remote.check_writer());
            }
            remote.check_writer()?;
            remote.rename(rel, &to)
        } else if names::key(path) == names::key(target) {
            names::rename_case(path, target)
        } else {
            Ok(moves::rename(path, target)?)
        }
    }

    pub(super) fn execute_edits(
        &self,
        edits: &Edits,
        writers: &dir_lock::Writers,
        p: &Progress,
    ) -> Result<()> {
        let mut protected = HashSet::new();
        let mut skipped = 0;
        let mut rest = edits.items.as_slice();
        while !rest.is_empty() {
            p.check()?;
            // Permanent deletes with automatic retries need a per-file digest
            // pinned before the first attempt.
            let mut batch_error = None;
            if edits.mode != EditMode::Remove || self.job.retry_count == 0 {
                let count = self.peer_delete_count(edits.mode, rest);
                if count > 1 {
                    let (completed, error) = self.edit_peer_files(edits.mode, &rest[..count], p)?;
                    batch_error = error;
                    rest = &rest[completed..];
                    if batch_error.is_none() {
                        continue;
                    }
                }
            }
            let item = &rest[0];
            rest = &rest[1..];
            let row = &self.rows[item.id];
            let side = item.side;
            let rel = row.path(side);
            if protected.contains(&(row.pair, side, rel)) {
                skipped += 1;
                continue;
            }
            if self.edit_one(edits.mode, item, batch_error, writers, p)? {
                p.done.fetch_add(1, Relaxed);
            } else {
                skipped += 1;
                protected.extend(rel.ancestors().skip(1).map(|dir| (row.pair, side, dir)));
                writers.verify()?;
                let state = &self.pairs[row.pair];
                if let Some(remote) = state.server(side) {
                    remote.check_root(p)?;
                    remote.check_writer()?;
                    state.anchors[side].verify_drive(p)?;
                } else {
                    writers.verify_root(&state.roots[side])?;
                    state.anchors[side].verify_local()?;
                }
            }
        }
        if skipped > 0 {
            let errors = p.file_errors.lock_ok();
            let detail = errors
                .values()
                .next()
                .map(String::as_str)
                .unwrap_or_default();
            bail!(
                "{}完成 {} 项，跳过 {skipped} 项（含上级目录）。{detail}",
                edits.mode.label(),
                p.done.load(Relaxed)
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::peer::protocol::BatchOpOutcome;

    fn outcome(op_id: u32, ok: bool, error: &str) -> BatchOpOutcome {
        BatchOpOutcome {
            op_id,
            ok,
            skipped: false,
            error: error.to_owned(),
            archive: None,
            published_mtime_sec: 0,
            published_mtime_nsec: 0,
            published_file_id: 0,
        }
    }

    #[test]
    fn peer_delete_batch_classifies_lock_and_fatal_mid_batch_outcomes() {
        for err in ["ERR_LOCK: writer lost", "远程锁已失效 (ERR_LOCK)"] {
            let res = classify_peer_delete_outcomes(&[
                outcome(0, true, ""),
                outcome(1, false, err),
                outcome(2, false, "stopped"),
            ])
            .unwrap();
            match res {
                PeerDeleteBatchOutcome::Fatal {
                    completed,
                    lock_lost,
                    ..
                } => {
                    assert_eq!(completed, 1);
                    assert!(lock_lost, "{err}");
                }
                _ => panic!("expected fatal lock error for {err}"),
            }
        }
        for err in [
            "ERR_READ_ONLY: peer is read only",
            "ERR_AUTH: revoked",
            "ERR_DISK_FULL: no space",
            "ERR_CANCELLED: aborted",
        ] {
            let res =
                classify_peer_delete_outcomes(&[outcome(0, true, ""), outcome(1, false, err)])
                    .unwrap();
            match res {
                PeerDeleteBatchOutcome::Fatal {
                    completed,
                    lock_lost,
                    ..
                } => {
                    assert_eq!(completed, 1);
                    assert!(!lock_lost, "{err}");
                }
                _ => panic!("expected fatal error for {err}"),
            }
        }
        let retryable =
            classify_peer_delete_outcomes(&[outcome(0, true, ""), outcome(1, false, "file busy")])
                .unwrap();
        assert!(matches!(
            retryable,
            PeerDeleteBatchOutcome::Retryable { completed: 1, .. }
        ));
        assert!(
            classify_peer_delete_outcomes(&[
                outcome(0, false, "ERR_LOCK: lost"),
                outcome(1, true, ""),
            ])
            .is_err()
        );
    }
}
