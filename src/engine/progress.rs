//! Keep one entry per in-flight operation, in start order. Short operations
//! finishing on other workers must not displace a long-running transfer.
use super::*;
use std::thread::{ThreadId, current};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum FileTask {
    Check(PathBuf),
    Verify(PathBuf),
    Create(PathBuf),
    Copy(PathBuf, PathBuf),
    Move(PathBuf, PathBuf),
    Rename(PathBuf, PathBuf),
    Delete(PathBuf),
    Recycle(PathBuf),
    Commit(PathBuf),
}

impl Plan {
    pub(super) fn file_task(&self, row: &Row) -> FileTask {
        let t = row.action.target().unwrap();
        let state = &self.pairs[row.pair];
        let target = row.physical(state, t, row.action.deletes() || row.moves_only());
        if row.action.deletes() {
            return if !row.entry_stamp(t).dir
                && self.target_protection(row.pair, t).deletion == crate::model::Deletion::Recycle
            {
                FileTask::Recycle(target)
            } else {
                FileTask::Delete(target)
            };
        }
        let source = row.path(1 - t);
        if row.diff == Diff::Moved {
            return FileTask::Move(target, state.roots[t].join(source));
        }
        if row.diff == Diff::Rename {
            let to = target.with_file_name(source.file_name().unwrap());
            return FileTask::Rename(target, to);
        }
        if row.is_dir() {
            return FileTask::Create(target);
        }
        FileTask::Copy(row.physical(state, 1 - t, false), target)
    }
}

#[derive(Default)]
pub(super) struct ActiveFiles {
    next: u64,
    entries: Vec<ActiveFile>,
}

struct ActiveFile {
    id: u64,
    worker: ThreadId,
    task: FileTask,
    verifying: usize,
}

#[must_use]
pub(crate) struct FileGuard<'a> {
    progress: Option<&'a Progress>,
    id: u64,
    verification: bool,
}

impl Drop for FileGuard<'_> {
    fn drop(&mut self) {
        let Some(progress) = self.progress else {
            return;
        };
        let mut active = progress.active.lock_ok();
        let Some(index) = active.entries.iter().position(|entry| entry.id == self.id) else {
            return;
        };
        if self.verification {
            active.entries[index].verifying -= 1;
        } else {
            active.entries.remove(index);
        }
    }
}

impl Progress {
    pub(crate) fn set_track_active(&self, enabled: bool) {
        self.track_active.0.store(enabled, Relaxed);
    }

    pub(crate) fn tracks_active(&self) -> bool {
        self.track_active.0.load(Relaxed)
    }

    pub(crate) fn track(&self, task: FileTask) -> FileGuard<'_> {
        self.track_with(|| task)
    }

    #[inline]
    pub(crate) fn track_with(&self, task: impl FnOnce() -> FileTask) -> FileGuard<'_> {
        if !self.tracks_active() {
            return FileGuard {
                progress: None,
                id: 0,
                verification: false,
            };
        }
        let task = task();
        let mut active = self.active.lock_ok();
        let id = active.next;
        active.next += 1;
        active.entries.push(ActiveFile {
            id,
            worker: current().id(),
            task,
            verifying: 0,
        });
        FileGuard {
            progress: Some(self),
            id,
            verification: false,
        }
    }

    // Read-back is synchronous within the calling worker's operation. Keep
    // its original position in the list, including across errors and retries.
    pub(super) fn verifying(&self) -> Option<FileGuard<'_>> {
        if !self.tracks_active() {
            return None;
        }
        let worker = current().id();
        let mut active = self.active.lock_ok();
        let entry = active
            .entries
            .iter_mut()
            .rfind(|entry| entry.worker == worker)?;
        entry.verifying += 1;
        Some(FileGuard {
            progress: Some(self),
            id: entry.id,
            verification: true,
        })
    }

    pub(crate) fn current_file(&self) -> Option<(FileTask, usize)> {
        let active = self.active.lock_ok();
        let entry = active.entries.first()?;
        let task = match &entry.task {
            FileTask::Copy(_, path) | FileTask::Move(path, _) | FileTask::Rename(path, _)
                if entry.verifying > 0 =>
            {
                FileTask::Verify(path.clone())
            }
            task => task.clone(),
        };
        Some((task, active.entries.len()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn track_with_skips_closure_and_mutex_when_disabled_and_tracks_when_enabled() {
        let p = Progress::default();
        assert!(p.tracks_active());

        // Disabled mode: closure must never run, active list stays empty, verifying is None.
        p.set_track_active(false);
        assert!(!p.tracks_active());
        let calls = AtomicUsize::new(0);
        {
            let _guard = p.track_with(|| {
                calls.fetch_add(1, Relaxed);
                FileTask::Delete(PathBuf::from("never-allocated"))
            });
            assert_eq!(calls.load(Relaxed), 0);
            assert_eq!(p.current_file(), None);
            assert!(p.verifying().is_none());
        }
        assert_eq!(calls.load(Relaxed), 0);
        assert_eq!(p.current_file(), None);

        // Enabled mode: closure runs once, current_file and verifying work identically.
        p.set_track_active(true);
        assert!(p.tracks_active());
        let expected = FileTask::Copy(PathBuf::from("src/a"), PathBuf::from("dst/a"));
        {
            let _guard = p.track_with(|| {
                calls.fetch_add(1, Relaxed);
                expected.clone()
            });
            assert_eq!(calls.load(Relaxed), 1);
            assert_eq!(p.current_file(), Some((expected.clone(), 1)));
            {
                let _v = p.verifying().expect("active worker should mark verifying");
                assert_eq!(
                    p.current_file(),
                    Some((FileTask::Verify(PathBuf::from("dst/a")), 1))
                );
            }
            assert_eq!(p.current_file(), Some((expected, 1)));
        }
        assert_eq!(p.current_file(), None);
    }
}
