//! Cross-process last-run summaries. Batch workers never rewrite tasks.json.
//! Match the full synchronization configuration, excluding display and log
//! preferences. Names alone are not unique and folder overrides change scope.
use super::*;
use crate::{
    engine::Progress,
    model::{RunInfo, RunResult, Settings},
    safety::MutexExt,
};
use sha2::{Digest, Sha256};
use std::{
    sync::atomic::Ordering::Relaxed,
    time::{Duration, Instant, SystemTime},
};

#[derive(Serialize, Deserialize)]
struct Latest {
    run: RunInfo,
    report: Option<PathBuf>,
}

fn key(job: &Job) -> Result<String> {
    let mut comparison = job.clone();
    comparison.view = Default::default();
    comparison.column_layouts.clear();
    comparison.tree_layouts.clear();
    comparison.log = Default::default();
    comparison.batch = Default::default();
    comparison.background_priority = false;
    for pair in &mut comparison.pairs {
        pair.local.io = Default::default();
    }
    if let Some(m) = &mut comparison.migration {
        m.warnings.clear();
        m.notes.clear();
        m.action_view = false;
    }
    Ok(format!(
        "{:x}.json",
        Sha256::digest(serde_json::to_vec(&comparison)?)
    ))
}

pub fn info(p: &Progress, start: Instant, ok: bool) -> RunInfo {
    let warnings = p.warning_count();
    let result = if ok && warnings > 0 {
        RunResult::Warning
    } else if ok {
        RunResult::Success
    } else if p.cancel.load(Relaxed) {
        RunResult::Stopped
    } else {
        RunResult::Error
    };
    let errors = p.file_errors.lock_ok().len() as u64;
    let now = Local::now();
    RunInfo {
        finished_ns: now.timestamp_nanos_opt().unwrap_or_default(),
        time: now.timestamp() - start.elapsed().as_secs() as i64,
        result,
        items: Some(p.done.load(Relaxed)),
        bytes: Some(p.bytes.load(Relaxed)),
        millis: Some(start.elapsed().as_millis() as u64),
        errors: Some(errors.max(u64::from(result == RunResult::Error))),
        warnings: (warnings > 0).then_some(warnings),
    }
}

fn save(data: &Path, job: &Job, run: RunInfo, report: Option<PathBuf>) -> Result<()> {
    let settings_path = data.join("tasks.json");
    if !settings_path.is_file() {
        return Ok(());
    }
    let jobs = Settings::load(&settings_path)?.jobs;
    let id = key(job)?;
    let matches = jobs
        .iter()
        .filter(|entry| entry.job.name == job.name && key(&entry.job).is_ok_and(|k| k == id))
        .take(2)
        .count();
    if matches != 1 {
        return Ok(());
    }
    let dir = data.join("LastRuns");
    fs::create_dir_all(&dir)?;
    let _guard =
        crate::lock::Exclusive::open_wait(&dir.join("publish.lock"), Duration::from_secs(3))
            .context("无法锁定运行摘要")?;
    let path = dir.join(id);
    if read(&path).is_some_and(|last| last.run.finished_ns >= run.finished_ns) {
        return Ok(());
    }
    crate::model::write_json_limited(&path, &Latest { run, report }, 65536)
}

pub fn publish(data: &Path, job: &Job, run: RunInfo, report: Option<PathBuf>) {
    if let Err(e) = save(data, job, run, report) {
        eprintln!("无法共享上次运行摘要：{e:#}");
    }
}

fn read(path: &Path) -> Option<Latest> {
    serde_json::from_slice(&crate::safety::read_limited(path, 65536).ok()?).ok()
}

struct Snapshot {
    jobs: Vec<Job>,
    updates: Vec<(usize, Latest)>,
}

impl Snapshot {
    fn load(dir: &Path, jobs: Vec<Job>) -> Self {
        let mut ids = std::collections::HashMap::new();
        for (index, job) in jobs.iter().enumerate() {
            if let Ok(id) = key(job) {
                ids.entry(id)
                    .and_modify(|v| *v = None)
                    .or_insert(Some(index));
            }
        }
        let updates = ids
            .into_iter()
            .filter_map(|(id, index)| Some((index?, read(&dir.join(id))?)))
            .collect();
        Self { jobs, updates }
    }
}

#[derive(Default)]
pub struct Reader {
    checked: Option<Instant>,
    modified: Option<SystemTime>,
    pending: Option<std::thread::JoinHandle<Snapshot>>,
}
impl Reader {
    pub fn pending(&self) -> bool {
        self.pending.is_some()
    }

    pub fn refresh(&mut self, data: &Path, settings: &mut Settings) -> bool {
        if let Some(worker) = &self.pending {
            if !worker.is_finished() {
                return false;
            }
            return self.finish(settings);
        }
        if self
            .checked
            .is_some_and(|t| t.elapsed() < Duration::from_secs(5))
        {
            return false;
        }
        self.checked = Some(Instant::now());
        let dir = data.join("LastRuns");
        let modified = fs::metadata(&dir).and_then(|m| m.modified()).ok();
        let within_tick = modified.is_some_and(|m| {
            SystemTime::now()
                .duration_since(m)
                .is_ok_and(|age| age < Duration::from_secs(2))
        });
        if modified == self.modified && !within_tick {
            return false;
        }
        if modified.is_none() {
            self.modified = None;
            return false;
        }
        let jobs = settings
            .jobs
            .iter()
            .map(|entry| entry.job.clone())
            .collect();
        if let Ok(worker) = std::thread::Builder::new()
            .name("last-runs".into())
            .spawn(move || Snapshot::load(&dir, jobs))
        {
            self.pending = Some(worker);
            self.modified = modified;
        }
        false
    }

    fn finish(&mut self, settings: &mut Settings) -> bool {
        let Some(worker) = self.pending.take() else {
            return false;
        };
        let Ok(snapshot) = worker.join() else {
            self.modified = None;
            return false;
        };
        // A rename, reordering or new duplicate can invalidate even an unchanged
        // job's index. Retry the entire snapshot instead of applying stale IDs.
        if !snapshot
            .jobs
            .iter()
            .eq(settings.jobs.iter().map(|entry| &entry.job))
        {
            self.modified = None;
            return false;
        }
        let mut changed = false;
        for (index, latest) in snapshot.updates {
            let info = &mut settings.jobs[index].info;
            if info.last.is_some_and(|old| {
                old.finished_ns.max(old.time.saturating_mul(1_000_000_000))
                    >= latest.run.finished_ns
            }) {
                continue;
            }
            info.last = Some(latest.run);
            info.report = latest.report.filter(|p| {
                p.is_absolute() && !crate::safety::is_windows_unc_or_device(p) && is_report_path(p)
            });
            changed = true;
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_a_unique_matching_job_receives_statistics() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path();
        let mut settings = Settings::default();
        let mut job = settings.jobs[0].job.clone();
        job.view.hide_icons = true;
        job.log.enabled = true;
        let run = info(&Progress::default(), Instant::now(), true);
        let path = data.join("tasks.json");
        write_json(&path, &settings).unwrap();
        let before = fs::read(&path).unwrap();
        let mut other = job.clone();
        other.pairs[0].left = "some other folder".into();
        save(data, &other, run, None).unwrap();
        assert!(!data.join("LastRuns").exists());
        save(data, &job, run, Some(data.join("test.html"))).unwrap();
        assert_eq!(fs::read(&path).unwrap(), before);
        settings.jobs.push(crate::model::StoredJob::default());
        let mut reader = Reader::default();
        assert!(!reader.refresh(data, &mut settings));
        assert!(!reader.finish(&mut settings));
        settings.jobs.pop();
        let mut reader = Reader::default();
        assert!(!reader.refresh(data, &mut settings));
        settings.jobs[0].job.name.push('!');
        assert!(!reader.finish(&mut settings));
        assert!(settings.jobs[0].info.last.is_none());
        settings.jobs[0].job.name.pop();
        let mut reader = Reader::default();
        assert!(!reader.refresh(data, &mut settings));
        assert!(reader.finish(&mut settings));
        assert_eq!(
            settings.jobs[0].info.report.as_deref(),
            Some(data.join("test.html").as_path())
        );
        let mut reader = Reader::default();
        assert!(!reader.refresh(data, &mut settings));
        assert!(!reader.finish(&mut settings));
    }
}

#[test]
fn skipped_conflicts_are_warnings_in_history_and_reset_each_pass() {
    let progress = Progress::default();
    progress.skipped_conflicts.store(2, Relaxed);
    let run = info(&progress, Instant::now(), true);
    assert_eq!(run.result, RunResult::Warning);
    assert_eq!(run.warnings, Some(2));
    assert_eq!(run.errors, Some(0));
    assert_eq!(
        info(&progress, Instant::now(), false).result,
        RunResult::Error
    );
    progress.start_pass();
    assert_eq!(
        info(&progress, Instant::now(), true).result,
        RunResult::Success
    );
}
