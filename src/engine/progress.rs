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
    progress: &'a Progress,
    id: u64,
    verification: bool,
}

impl Drop for FileGuard<'_> {
    fn drop(&mut self) {
        let mut active = self.progress.active.lock_ok();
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
    pub(crate) fn track(&self, task: FileTask) -> FileGuard<'_> {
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
            progress: self,
            id,
            verification: false,
        }
    }

    // Read-back is synchronous within the calling worker's operation. Keep
    // its original position in the list, including across errors and retries.
    pub(super) fn verifying(&self) -> Option<FileGuard<'_>> {
        let worker = current().id();
        let mut active = self.active.lock_ok();
        let entry = active
            .entries
            .iter_mut()
            .rfind(|entry| entry.worker == worker)?;
        entry.verifying += 1;
        Some(FileGuard {
            progress: self,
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
