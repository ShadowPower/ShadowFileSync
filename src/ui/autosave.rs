use super::*;

#[derive(Default)]
pub(super) struct Autosave {
    due: Option<Instant>,
    manual: bool,
    pending: Option<std::thread::JoinHandle<Result<()>>>,
}

impl Autosave {
    pub fn changed(&mut self) {
        if !self.manual || self.due.is_none() {
            self.due = Some(Instant::now() + Duration::from_millis(500));
        }
    }

    // Use the single writer for explicit saves too. An outstanding snapshot
    // may predate the shortcut, so queue the current state behind it.
    pub fn save_now(&mut self) {
        self.manual = true;
        self.due = Some(Instant::now());
    }

    pub fn save_soon(&mut self) {
        self.due = Some(Instant::now());
    }

    fn start(&mut self, settings: &Settings, path: PathBuf) -> Result<()> {
        let snapshot = settings.clone();
        self.pending = Some(
            std::thread::Builder::new()
                .name("save-settings".into())
                .spawn(move || snapshot.save(&path))?,
        );
        self.due = None;
        Ok(())
    }

    // A completed snapshot only covers changes made before it was started.
    pub fn finish(&mut self) -> Result<()> {
        let Some(worker) = self.pending.take() else {
            return Ok(());
        };
        let result = worker
            .join()
            .unwrap_or_else(|_| Err(anyhow::anyhow!(tr("保存配置线程异常退出"))));
        if result.is_err() {
            self.changed();
        }
        result
    }

    pub fn flush(&mut self, settings: &Settings, path: &Path, force: bool) -> Result<()> {
        // Retry a failed background write with the current settings.
        let _ = self.finish();
        if force || self.due.is_some() {
            settings.save(path)?;
            self.due = None;
        }
        Ok(())
    }

    pub(super) fn poll(&mut self, settings: &Settings, data: &Path) -> Result<Option<Duration>> {
        if let Some(worker) = &self.pending {
            if !worker.is_finished() {
                return Ok(Some(Duration::from_millis(120)));
            }
            self.finish()?;
        }
        let Some(due) = self.due else { return Ok(None) };
        if let Some(delay) = due.checked_duration_since(Instant::now()) {
            return Ok(Some(delay));
        }
        self.start(settings, data.join("tasks.json"))?;
        Ok(Some(Duration::from_millis(120)))
    }
}

impl Desktop {
    pub(super) fn poll_save(&mut self, ui: &mut Ui<'_>) {
        match self.autosave.poll(&self.settings, &self.data) {
            Ok(Some(delay)) => ui.request_repaint_after(delay),
            Ok(None) => {
                if std::mem::take(&mut self.autosave.manual) {
                    ui.toast(tr("任务已保存")).success();
                }
            }
            Err(e) => {
                self.autosave.manual = false;
                // Don't append save failures to the settings being retried.
                self.autosave.due = Some(Instant::now() + Duration::from_secs(5));
                ui.request_repaint_after(Duration::from_secs(5));
                ui.toast(error_text("保存失败：{0}", &e)).danger();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flush_waits_for_snapshot_and_preserves_later_edits() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tasks.json");
        let mut settings = Settings::default();
        let mut saves = Autosave::default();
        saves.start(&settings, path.clone()).unwrap();
        settings.jobs[0].job.name = "latest".into();
        saves.changed();
        saves.flush(&settings, &path, false).unwrap();
        assert!(saves.pending.is_none());
        assert_eq!(Settings::load(&path).unwrap().jobs[0].job.name, "latest");
    }

    #[test]
    fn explicit_save_waits_for_the_newest_snapshot_without_joining_the_old_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tasks.json");
        let mut settings = Settings::default();
        let mut saves = Autosave::default();
        saves.start(&settings, path.clone()).unwrap();
        settings.jobs[0].job.name = "manual".into();
        saves.save_now();
        saves.changed();
        saves.finish().unwrap();
        assert!(saves.poll(&settings, dir.path()).unwrap().is_some());
        assert!(saves.pending.is_some());
        saves.finish().unwrap();
        assert_eq!(Settings::load(&path).unwrap().jobs[0].job.name, "manual");
    }

    #[test]
    fn failed_snapshot_stays_dirty_until_saved() {
        let dir = tempfile::tempdir().unwrap();
        let settings = Settings::default();
        let mut saves = Autosave::default();
        let path = dir.path().join("tasks.json");
        fs::create_dir(&path).unwrap();
        saves.start(&settings, path.clone()).unwrap();
        assert!(saves.finish().is_err());
        fs::remove_dir(&path).unwrap();
        saves.flush(&settings, &path, false).unwrap();
        assert!(path.is_file());
    }
}
