//! Only a foreground desktop comparison or sync opts into questions. Workers serialize
//! prompts and wait at normal cancellation points while the UI remains live.
use super::*;
use std::collections::HashSet;
use std::sync::{
    Arc, Mutex, RwLock,
    atomic::Ordering::{Acquire, Release},
    mpsc,
};

#[derive(Clone, Copy)]
pub enum Decision {
    Retry,
    Skip,
    SkipAll,
    Cancel,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum IssueKind {
    Other,
    CreateVersionFolder,
}

pub struct FileIssue {
    pub pair: usize,
    pub path: PathBuf,
    pub action: &'static str,
    pub kind: IssueKind,
    pub scanning: bool,
    pub retryable: bool,
    pub reason: String,
    response: mpsc::Sender<Decision>,
}

impl FileIssue {
    pub fn answer(&self, decision: Decision) {
        let _ = self.response.send(decision);
    }
}

#[derive(Default)]
pub(super) struct Decisions {
    enabled: AtomicBool,
    pub asking: AtomicBool,
    pub failed: AtomicBool,
    pub failure_count: AtomicU64,
    skip_all: AtomicBool,
    has_skipped_dirs: AtomicBool,
    has_external_file_errors: AtomicBool,
    skipped_files: RwLock<HashMap<usize, HashSet<PathBuf>>>,
    // A failed mkdir must never be recreated by implicit parent creation.
    skipped_dirs: RwLock<HashMap<usize, HashSet<String>>>,
    serial: Mutex<()>,
    current: Mutex<Option<Arc<FileIssue>>>,
}

impl Decisions {
    pub(super) fn record_failure(&self) {
        self.failed.store(true, Release);
        self.failure_count.fetch_add(1, Release);
    }
}

impl Progress {
    pub(super) fn can_prompt(&self) -> bool {
        self.decisions.enabled.load(Relaxed)
    }

    pub fn enable_questions(&self) {
        self.decisions.enabled.store(true, Relaxed);
    }

    pub fn file_issue(&self) -> Option<Arc<FileIssue>> {
        if !self.decisions.asking.load(Acquire) {
            return None;
        }
        self.decisions.current.lock_ok().clone()
    }

    pub(super) fn reset_decisions(&self) {
        self.decisions.failed.store(false, Release);
        self.decisions.skip_all.store(false, Relaxed);
        self.decisions.has_skipped_dirs.store(false, Release);
        self.decisions
            .has_external_file_errors
            .store(false, Release);
        self.decisions
            .skipped_files
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.decisions
            .skipped_dirs
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    fn ask(
        &self,
        pair: usize,
        path: &Path,
        action: &'static str,
        kind: IssueKind,
        error: &anyhow::Error,
        retryable: bool,
    ) -> Result<Decision> {
        struct AskingGuard<'a>(&'a Progress);
        impl Drop for AskingGuard<'_> {
            fn drop(&mut self) {
                self.0.decisions.current.lock_ok().take();
                self.0.decisions.asking.store(false, Release);
                self.0.bump_wait_epoch();
            }
        }
        let d = &self.decisions;
        let _guard = d.serial.lock_ok();
        self.check()?;
        if d.skip_all.load(Relaxed) {
            return Ok(Decision::Skip);
        }
        let (response, receiver) = mpsc::channel();
        let issue = FileIssue {
            pair,
            path: path.to_owned(),
            action,
            kind,
            retryable,
            scanning: matches!(self.phase(), Phase::Scanning | Phase::Rechecking),
            reason: format!("{error:#}"),
            response,
        };
        *d.current.lock_ok() = Some(Arc::new(issue));
        d.asking.store(true, Release);
        self.bump_wait_epoch();
        let _asking = AskingGuard(self);
        let choice = loop {
            if self.cancel.load(Relaxed) || self.lock_lost.load(Relaxed) {
                break Decision::Cancel;
            }
            match receiver.recv_timeout(Duration::from_millis(80)) {
                Ok(choice) => break choice,
                Err(mpsc::RecvTimeoutError::Timeout) => (),
                Err(_) => break Decision::Cancel,
            }
        };
        match choice {
            Decision::SkipAll => d.skip_all.store(true, Relaxed),
            Decision::Cancel if !self.lock_lost.load(Relaxed) => self.cancel.store(true, Relaxed),
            _ => (),
        }
        drop(_asking);
        self.check()?;
        Ok(choice)
    }
}

impl Row {
    // Only the unpublished stage of a direct link is replayable. Directory
    // creates are independent of siblings, but gate the entire subtree.
    pub(super) fn independent_copy(&self) -> bool {
        !self.follows_links()
            && !self.action.deletes()
            && !self.moves_only()
            && !self.changes_name()
    }
}

impl Progress {
    pub(super) fn skipped_copy(&self, row: &Row, dir_pair: usize, dir_path: &Path) -> bool {
        if !self.decisions.failed.load(Acquire) {
            return false;
        }
        {
            let files = self
                .decisions
                .skipped_files
                .read()
                .unwrap_or_else(|e| e.into_inner());
            if files
                .get(&row.pair)
                .is_some_and(|set| set.contains(&row.rel))
            {
                return true;
            }
        }
        if self.decisions.has_external_file_errors.load(Acquire)
            && self
                .file_errors
                .lock_ok()
                .contains_key(&(row.pair, row.rel.clone()))
        {
            return true;
        }
        if self.decisions.has_skipped_dirs.load(Acquire) {
            let norm = names::key(dir_path);
            let dirs = self
                .decisions
                .skipped_dirs
                .read()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(set) = dirs.get(&dir_pair) {
                return set.contains("")
                    || norm
                        .match_indices(std::path::MAIN_SEPARATOR)
                        .any(|(i, _)| set.contains(&norm[..i]));
            }
        }
        false
    }
}

impl Plan {
    fn skipped_dir_key<'a>(&self, row: &'a Row) -> (usize, &'a Path) {
        if self.copy_destination.is_some() {
            (
                0,
                row.action
                    .target()
                    .map_or(row.rel.as_path(), |t| row.path(t)),
            )
        } else {
            (row.pair, row.rel.as_path())
        }
    }

    pub(super) fn skipped_copy(&self, p: &Progress, row: &Row) -> bool {
        let (dir_pair, dir_path) = self.skipped_dir_key(row);
        p.skipped_copy(row, dir_pair, dir_path)
    }
    pub(super) fn retry_or_skip(
        &self,
        p: &Progress,
        pair: usize,
        path: &Path,
        action: &'static str,
        error: anyhow::Error,
        retryable: bool,
    ) -> Result<bool> {
        self.retry_or_skip_kind(p, pair, path, action, IssueKind::Other, error, retryable)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn retry_or_skip_kind(
        &self,
        p: &Progress,
        pair: usize,
        path: &Path,
        action: &'static str,
        kind: IssueKind,
        error: anyhow::Error,
        retryable: bool,
    ) -> Result<bool> {
        if p.cancel.load(Relaxed) || p.lock_lost.load(Relaxed) {
            return Err(error);
        }
        if !self.job.continue_on_error {
            if !p.can_prompt() {
                return Err(error);
            }
            match p.ask(pair, path, action, kind, &error, retryable)? {
                Decision::Cancel => return Err(error),
                Decision::Retry if !retryable => return Err(error),
                Decision::Retry => {
                    p.retries.fetch_add(1, Release);
                    return Ok(true);
                }
                Decision::Skip | Decision::SkipAll => (),
            }
        }
        p.file_errors
            .lock_ok()
            .insert((pair, path.to_owned()), format!("{error:#}"));
        p.decisions
            .skipped_files
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .entry(pair)
            .or_default()
            .insert(path.to_owned());
        if kind == IssueKind::CreateVersionFolder {
            p.decisions.has_external_file_errors.store(true, Release);
        }
        p.decisions.record_failure();
        Ok(false)
    }

    // Never replay a publication. Each mkdir attempt checks both endpoints
    // again, so a directory that appeared in the meantime is not adopted.
    pub(super) fn file_step<T>(
        &self,
        row: &Row,
        p: &Progress,
        mut attempt: impl FnMut(bool) -> Result<T>,
    ) -> Result<Option<T>> {
        if self.skipped_copy(p, row)
            || (p.phase() == Phase::Transferring
                && p.decisions.failed.load(Acquire)
                && !row.independent_copy())
        {
            return Ok(None);
        }
        let mut retry = false;
        loop {
            p.check()?;
            let error = match attempt(retry) {
                Ok(t) => return Ok(Some(t)),
                Err(e) => e,
            };
            if !row.independent_copy() {
                return Err(error);
            }
            if self.retry_or_skip(p, row.pair, &row.rel, row.label(row.action), error, true)? {
                // A replaced root invalidates the entire plan. Check it outside
                // the retryable per-file attempt before accessing the new tree.
                for anchor in &self.pairs[row.pair].anchors {
                    anchor.verify_local()?;
                }
                if let Some(destination) = &self.copy_destination {
                    destination.verify_local()?;
                }
                retry = true;
                continue;
            }
            if row.is_dir() {
                let (dir_pair, dir_path) = self.skipped_dir_key(row);
                p.decisions
                    .skipped_dirs
                    .write()
                    .unwrap_or_else(|e| e.into_inner())
                    .entry(dir_pair)
                    .or_default()
                    .insert(names::key(dir_path));
                p.decisions.has_skipped_dirs.store(true, Release);
            }
            return Ok(None);
        }
    }
}

pub(super) fn io_failure(error: &anyhow::Error) -> bool {
    error.downcast_ref::<std::io::Error>().is_some()
        || error.downcast_ref::<ssh2::Error>().is_some()
        || error.downcast_ref::<suppaftp::FtpError>().is_some()
        || error
            .downcast_ref::<retry::DrivePermissionDenied>()
            .is_some()
        || error.downcast_ref::<retry::RateLimited>().is_some()
        || retry::drive_io_failure(error)
}

// Failed enumeration is never an empty directory. Discard the partially
// built list on both sides, even if only one endpoint failed.
impl Scanner<'_> {
    pub(super) fn read_step<T>(
        &self,
        path: &Path,
        action: &'static str,
        mut read: impl FnMut() -> Result<T>,
    ) -> Result<Option<T>> {
        let p = self.progress;
        let interactive = p.can_prompt();
        if path.as_os_str().is_empty()
            || self.subset.is_some()
            || !(self.job.continue_on_error || interactive)
        {
            return read().map(Some);
        }
        loop {
            let error = match retry::run(self.job, p, &mut read) {
                Ok(result) => return Ok(Some(result)),
                Err(e) => e,
            };
            p.check()?;
            // Configuration, link traversal and integrity failures must
            // still abort. Only read I/O errors can be independently skipped.
            if !io_failure(&error) {
                return Err(error);
            }
            if !self.job.continue_on_error {
                match p.ask(self.pair, path, action, IssueKind::Other, &error, true)? {
                    Decision::Retry => {
                        p.retries.fetch_add(1, Release);
                        continue;
                    }
                    Decision::Cancel => return Err(error),
                    _ => (),
                }
            }
            self.excluded.lock_ok().push(Excluded {
                pair: self.pair,
                path: path.to_owned(),
                can_include: false,
                scan_error: true,
                descended: false,
                reason: crate::i18n::tf(
                    "{0}失败：{1}",
                    &[&crate::i18n::tr(action), &format_args!("{error:#}")],
                )
                .into(),
            });
            return Ok(None);
        }
    }
}
impl Plan {
    pub fn scan_errors(&self) -> usize {
        self.excluded.iter().filter(|item| item.scan_error).count()
    }
    pub(super) fn register_errors(&self, p: &Progress) {
        let mut any = false;
        let mut errors = p.file_errors.lock_ok();
        let mut skipped = p
            .decisions
            .skipped_files
            .write()
            .unwrap_or_else(|e| e.into_inner());
        for item in self.excluded.iter().filter(|item| item.scan_error) {
            errors.insert((item.pair, item.path.clone()), item.reason.to_string());
            skipped
                .entry(item.pair)
                .or_default()
                .insert(item.path.clone());
            any = true;
        }
        drop(skipped);
        drop(errors);
        if any {
            p.decisions.record_failure();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_to_mixed_propagates_skipped_dirs_across_synthetic_pairs() {
        let tmp = tempfile::tempdir().unwrap();
        let left = tmp.path().join("left");
        let right = tmp.path().join("right");
        let dst = tmp.path().join("dst");
        let data = tmp.path().join("data");
        fs::create_dir_all(left.join("sub")).unwrap();
        fs::create_dir_all(right.join("sub")).unwrap();
        fs::create_dir(&dst).unwrap();
        fs::write(left.join("sub/l.txt"), "L").unwrap();
        fs::write(right.join("sub/r.txt"), "R").unwrap();

        let mut job = Job::default();
        job.pairs[0] = crate::model::Pair {
            local: crate::model::Overrides::default(),
            left: left.display().to_string(),
            right: right.display().to_string(),
        };

        let p = Progress::default();
        let plan = compare(job, &data, &p).unwrap();
        let dir_id = plan
            .rows
            .iter()
            .position(|r| r.rel == Path::new("sub"))
            .unwrap();
        let right_file_id = plan
            .rows
            .iter()
            .position(|r| r.rel == Path::new("sub/r.txt"))
            .unwrap();

        let mixed = CopyTo {
            destination: dst.display().to_string(),
            side: CopyTo::MIXED,
            mixed: std::sync::Arc::new(HashMap::from([(dir_id, 0), (right_file_id, 1)])),
            relative: true,
            overwrite: true,
            ..Default::default()
        };
        let (mut export, _) = plan
            .prepare_copy(&[dir_id, right_file_id], &mixed, &p)
            .unwrap();
        export.job.continue_on_error = true;
        let dir_row = export.rows.iter().find(|r| r.is_dir()).unwrap();
        let file_row = export.rows.iter().find(|r| !r.is_dir()).unwrap();
        assert_ne!(dir_row.pair, file_row.pair);

        let p_mixed = Progress::default();
        assert!(
            export
                .file_step::<()>(dir_row, &p_mixed, |_| bail!("mkdir failed"))
                .unwrap()
                .is_none()
        );
        assert!(export.skipped_copy(&p_mixed, file_row));

        let both = CopyTo {
            destination: dst.display().to_string(),
            side: CopyTo::BOTH,
            relative: true,
            overwrite: true,
            ..Default::default()
        };
        let left_file_id = plan
            .rows
            .iter()
            .position(|r| r.rel == Path::new("sub/l.txt"))
            .unwrap();
        let (mut both_export, _) = plan
            .prepare_copy(&[dir_id, left_file_id, right_file_id], &both, &p)
            .unwrap();
        both_export.job.continue_on_error = true;
        let left_dir = both_export
            .rows
            .iter()
            .find(|r| r.is_dir() && r.path(1) == Path::new("Left/sub"))
            .unwrap();
        let left_file = both_export
            .rows
            .iter()
            .find(|r| !r.is_dir() && r.path(1) == Path::new("Left/sub/l.txt"))
            .unwrap();
        let right_file = both_export
            .rows
            .iter()
            .find(|r| !r.is_dir() && r.path(1) == Path::new("Right/sub/r.txt"))
            .unwrap();

        let p_both = Progress::default();
        assert!(
            both_export
                .file_step::<()>(left_dir, &p_both, |_| bail!("mkdir failed"))
                .unwrap()
                .is_none()
        );
        assert!(both_export.skipped_copy(&p_both, left_file));
        assert!(!both_export.skipped_copy(&p_both, right_file));
    }

    #[test]
    fn wait_epoch_increments_on_pause_resume_check_and_ask() {
        let p = Arc::new(Progress::default());
        let e0 = p.wait_epoch();

        // Pause and resume both bump wait_epoch.
        p.toggle_pause();
        let e1 = p.wait_epoch();
        assert!(e1 > e0);
        p.toggle_pause();
        let e2 = p.wait_epoch();
        assert!(e2 > e1);

        // Progress::check() waiting inside the pause loop bumps wait_epoch too.
        p.toggle_pause();
        let e_paused = p.wait_epoch();
        let p_worker = Arc::clone(&p);
        let worker = std::thread::spawn(move || p_worker.check());
        std::thread::sleep(Duration::from_millis(70));
        p.toggle_pause();
        let e_resumed = p.wait_epoch();
        assert!(e_resumed > e_paused);
        worker.join().unwrap().unwrap();
        let e_after_check = p.wait_epoch();
        assert!(
            e_after_check > e_resumed,
            "Progress::check() should bump wait_epoch after waiting in pause loop"
        );

        // Progress::ask() bumps wait_epoch on entry and again on exit.
        let p_ask = Arc::clone(&p);
        let ask_thread = std::thread::spawn(move || {
            p_ask.ask(
                0,
                Path::new("item.txt"),
                "写入",
                IssueKind::Other,
                &anyhow::anyhow!("transient"),
                true,
            )
        });
        let issue = loop {
            if let Some(issue) = p.file_issue() {
                break issue;
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        let e_during_ask = p.wait_epoch();
        assert!(
            e_during_ask > e_after_check,
            "Progress::ask() should bump wait_epoch on entry"
        );
        issue.answer(Decision::Skip);
        let decision = ask_thread.join().unwrap().unwrap();
        assert!(matches!(decision, Decision::Skip));
        assert!(
            p.wait_epoch() > e_during_ask,
            "Progress::ask() should bump wait_epoch on exit"
        );
    }

    #[test]
    fn failure_count_increments_monotonically_across_multiple_failures() {
        let tmp = tempfile::tempdir().unwrap();
        let left = tmp.path().join("left");
        let right = tmp.path().join("right");
        let data = tmp.path().join("data");
        fs::create_dir(&left).unwrap();
        fs::create_dir(&right).unwrap();

        let mut job = Job {
            continue_on_error: true,
            ..Default::default()
        };
        job.pairs[0] = crate::model::Pair {
            local: crate::model::Overrides::default(),
            left: left.display().to_string(),
            right: right.display().to_string(),
        };

        let p = Progress::default();
        let plan = compare(job, &data, &p).unwrap();
        assert!(!p.decisions.failed.load(Acquire));
        assert_eq!(p.decisions.failure_count.load(Acquire), 0);

        let retry1 = plan
            .retry_or_skip(
                &p,
                0,
                Path::new("a.txt"),
                "写入",
                anyhow::anyhow!("e1"),
                true,
            )
            .unwrap();
        assert!(!retry1);
        assert!(p.decisions.failed.load(Acquire));
        assert_eq!(p.decisions.failure_count.load(Acquire), 1);

        let retry2 = plan
            .retry_or_skip(
                &p,
                0,
                Path::new("b.txt"),
                "写入",
                anyhow::anyhow!("e2"),
                true,
            )
            .unwrap();
        assert!(!retry2);
        assert!(p.decisions.failed.load(Acquire));
        assert_eq!(p.decisions.failure_count.load(Acquire), 2);
    }
}
