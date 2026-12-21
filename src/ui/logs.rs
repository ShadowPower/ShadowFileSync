use super::*;

const DISK_REPORTS_TTL: Duration = Duration::from_secs(2);

type DiskReportEntry = (PathBuf, String, u64);

struct DiskReportsCache {
    dir: PathBuf,
    at: Instant,
    files: Vec<DiskReportEntry>,
}

#[derive(Default)]
pub(super) struct LogFilter {
    query: String,
    current: bool,
    errors: bool,
    outcome: Option<crate::model::RunResult>,
    show_files: bool,
    disk_reports_cache: Option<DiskReportsCache>,
    pending: Option<mpsc::Receiver<DiskReportsCache>>,
    discard_pending: bool,
}
impl LogFilter {
    pub(super) fn invalidate_disk_reports(&mut self) {
        self.disk_reports_cache = None;
        self.discard_pending = true;
    }

    fn collect_reports(&mut self, dir: &Path) {
        let Some(rx) = &self.pending else { return };
        match rx.try_recv() {
            Ok(cache) if !self.discard_pending && cache.dir == dir => {
                self.disk_reports_cache = Some(cache);
            }
            Err(mpsc::TryRecvError::Empty) => return,
            _ => {}
        }
        self.pending = None;
    }

    fn disk_reports(&mut self, dir: &Path, ui: &mut Ui<'_>) -> &[DiskReportEntry] {
        self.collect_reports(dir);
        let fresh = self
            .disk_reports_cache
            .as_ref()
            .is_some_and(|cache| cache.dir == dir && cache.at.elapsed() < DISK_REPORTS_TTL);
        // One outstanding scan, even across repeated close/reopen or directory changes.
        if !fresh && self.pending.is_none() {
            let dir = dir.to_owned();
            let (tx, rx) = mpsc::channel();
            match std::thread::Builder::new()
                .name("list-reports".into())
                .spawn(move || {
                    let files = list_disk_reports(&dir);
                    let _ = tx.send(DiskReportsCache {
                        dir,
                        files,
                        at: Instant::now(),
                    });
                }) {
                Ok(_) => {
                    self.pending = Some(rx);
                    self.discard_pending = false;
                }
                Err(e) => {
                    ui.toast(e.to_string()).danger();
                }
            }
        }
        if self.pending.is_some() {
            ui.request_repaint_after(Duration::from_millis(80));
        }
        self.disk_reports_cache
            .as_ref()
            .filter(|cache| cache.dir == dir)
            .map_or(&[], |cache| cache.files.as_slice())
    }

    fn matching<'a>(&self, records: &'a [Record], job: &str) -> Vec<&'a Record> {
        let key = self.query.trim().to_lowercase();
        records
            .iter()
            .filter(|r| {
                (!self.current || r.job == job)
                    && (!self.errors || r.error)
                    && self.outcome.is_none_or(|o| r.outcome() == o)
                    && (key.is_empty()
                        || [r.job.as_str(), &message_text(&r.message), &r.time]
                            .iter()
                            .any(|v| v.to_lowercase().contains(&key)))
            })
            .collect()
    }
}

fn list_disk_reports(dir: &Path) -> Vec<(PathBuf, String, u64)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    use chrono::Timelike;
    use std::{cmp::Reverse, collections::BinaryHeap};
    // Equal timestamps retain read_dir order, as with a stable descending sort.
    let mut files = BinaryHeap::with_capacity(101);
    for (i, entry) in entries.flatten().enumerate() {
        let path = entry.path();
        let Ok(meta) = check_report_meta(&path) else {
            continue;
        };
        let modified = meta.modified().ok().and_then(|t| {
            chrono::DateTime::<chrono::Local>::from(t)
                .naive_local()
                .with_nanosecond(0)
        });
        files.push(Reverse((modified, Reverse(i), path, meta.len())));
        if files.len() > 100 {
            files.pop();
        }
    }
    files
        .into_sorted_vec()
        .into_iter()
        .map(|Reverse((modified, _, path, len))| {
            let time = modified
                .map(|t| t.format("%Y-%m-%d %H:%M:%S").to_string())
                .unwrap_or_default();
            (path, time, len)
        })
        .collect()
}
impl Desktop {
    pub(super) fn logs(&mut self, ui: &mut Ui<'_>) {
        if !ui.is_dialog_open("logs") {
            self.log_filter.invalidate_disk_reports();
            return;
        }
        sheet(ui, "logs", "运行日志", 510, |ui| {
            let t = ui.theme();
            let has_job = self.has_job();
            let filter = &mut self.log_filter;
            filter.current &= has_job;
            ui.text_input(&mut filter.query)
                .icon(I::Search)
                .placeholder(tr("搜索任务、日期或日志内容"))
                .clearable()
                .w_fill();
            let was_files = self.log_filter.show_files;
            ui.row().w_fill().gap(10).children(|ui| {
                ui.segmented(&mut self.log_filter.show_files)
                    .aria_label(tr("日志来源"))
                    .children(|g| {
                        g.item(false, tr("运行摘要")).icon(I::History);
                        g.item(true, tr("磁盘报告文件")).icon(I::FileText);
                    });
                ui.spacer();
                if ui
                    .button(tr("日志目录"))
                    .icon(I::FolderOpen)
                    .ghost()
                    .small()
                    .clicked()
                {
                    let dir = if has_job {
                        self.job().log.folder.as_str()
                    } else {
                        ""
                    };
                    let folder = if dir.is_empty() {
                        Ok(self.data.join("Logs"))
                    } else {
                        crate::paths::resolve(dir, chrono::Local::now())
                    };
                    match folder {
                        Ok(path) if path.is_dir() => {
                            if let Err(e) = crate::safety::open_detached_clean(path) {
                                ui.toast(error_text("打开失败：{0}", &e)).danger();
                            }
                        }
                        _ => {
                            ui.toast(tr("日志目录不存在")).danger();
                        }
                    }
                }
            });
            if self.log_filter.show_files && !was_files {
                self.log_filter.invalidate_disk_reports();
            }
            if self.log_filter.show_files {
                let folder = {
                    let dir = if has_job {
                        self.job().log.folder.as_str()
                    } else {
                        ""
                    };
                    if dir.is_empty() {
                        Ok(self.data.join("Logs"))
                    } else {
                        crate::paths::resolve(dir, chrono::Local::now())
                    }
                };
                let folder_label = folder
                    .as_ref()
                    .ok()
                    .map(|p| path_text(p))
                    .unwrap_or_default();
                if !folder_label.is_empty() {
                    ui.text(tf("目录：{0}", &[&folder_label]))
                        .text_size(12)
                        .muted()
                        .truncate()
                        .w_fill()
                        .tooltip(&folder_label);
                }
                let key = self.log_filter.query.trim().to_lowercase();
                let filtered_files: Vec<_> = match folder {
                    Ok(path) => self
                        .log_filter
                        .disk_reports(&path, ui)
                        .iter()
                        .filter(|(p, time, _)| {
                            key.is_empty()
                                || p.file_name()
                                    .unwrap_or_default()
                                    .to_string_lossy()
                                    .to_lowercase()
                                    .contains(&key)
                                || time.to_lowercase().contains(&key)
                        })
                        .cloned()
                        .collect(),
                    Err(_) => Vec::new(),
                };
                line(ui);
                if filtered_files.is_empty() {
                    ui.column().fill().center().gap(10).children(|ui| {
                        ui.icon(I::FileText).size(32).text_color(t.muted_foreground);
                        if self.log_filter.pending.is_some() {
                            ui.text("…").muted();
                        } else {
                            ui.text(tr("暂无磁盘报告文件")).muted();
                        }
                    });
                } else {
                    ui.scroll().fill().gap(2).pr(4).children(|ui| {
                        for (path, time, size) in &filtered_files {
                            let name = path
                                .file_name()
                                .unwrap_or_default()
                                .to_string_lossy()
                                .into_owned();
                            ui.row()
                                .w_fill()
                                .px(9)
                                .py(6)
                                .gap(8)
                                .bg(t.muted)
                                .children(|ui| {
                                    ui.icon(I::FileText).size(16).text_color(t.accent);
                                    ui.column().w_fill().gap(2).children(|ui| {
                                        ui.text(&name).font_medium().truncate().w_fill();
                                        ui.text(format!("{time}   {}", bytes(*size)))
                                            .muted()
                                            .text_size(12);
                                    });
                                    if ui.button(tr("打开")).small().outline().clicked()
                                        && let Err(e) = check_report(path)
                                            .and_then(|_| crate::safety::open_detached_clean(path))
                                    {
                                        ui.toast(error_text("打开失败：{0}", &e)).danger();
                                    }
                                });
                        }
                    });
                }
                line(ui);
                ui.row().w_fill().justify_end().children(|ui| {
                    if ui.button(tr("关闭")).primary().clicked() {
                        ui.close_dialog("logs");
                    }
                });
                return;
            }
            ui.row().w_fill().gap(12).children(|ui| {
                ui.checkbox(&mut self.log_filter.current, tr("仅当前任务"))
                    .disabled(!has_job);
                ui.spacer();
                for (val, label) in [
                    (None, tr("全部")),
                    (Some(crate::model::RunResult::Success), tr("成功")),
                    (Some(crate::model::RunResult::Warning), tr("警告")),
                    (Some(crate::model::RunResult::Error), tr("错误")),
                    (Some(crate::model::RunResult::Stopped), tr("取消")),
                ] {
                    let active = self.log_filter.outcome == val && !self.log_filter.errors;
                    if ui
                        .button(label)
                        .small()
                        .when(active, |b| b.primary())
                        .when(!active, |b| b.ghost())
                        .clicked()
                    {
                        self.log_filter.errors = false;
                        self.log_filter.outcome = val;
                    }
                }
            });
            let job_name = if has_job {
                self.job().name.as_str()
            } else {
                ""
            };
            let records = self.log_filter.matching(&self.settings.records, job_name);
            line(ui);
            if records.is_empty() {
                ui.column().fill().center().gap(10).children(|ui| {
                    ui.icon(I::History).size(32).text_color(t.muted_foreground);
                    ui.text(if self.settings.records.is_empty() {
                        tr("暂无运行记录")
                    } else {
                        tr("没有符合条件的记录")
                    })
                    .muted();
                });
            } else {
                ui.scroll().fill().gap(2).pr(4).children(|ui| {
                    for rec in &records {
                        let out = rec.outcome();
                        let (icon, color, bg) = match out {
                            crate::model::RunResult::Error => {
                                (I::Alert, t.danger, t.danger.alpha(0.06))
                            }
                            crate::model::RunResult::Warning => {
                                (I::Warning, orange(t), orange(t).alpha(0.06))
                            }
                            crate::model::RunResult::Stopped => {
                                (I::Stop, t.muted_foreground, t.muted)
                            }
                            crate::model::RunResult::Success | crate::model::RunResult::Unknown => {
                                (I::Check, green(t), t.muted)
                            }
                        };
                        ui.column()
                            .w_fill()
                            .px(9)
                            .py(6)
                            .gap(3)
                            .bg(bg)
                            .children(|ui| {
                                ui.row().w_fill().gap(7).children(|ui| {
                                    ui.icon(icon).size(15).text_color(color);
                                    ui.text(&rec.job)
                                        .font_semibold()
                                        .truncate()
                                        .w_fill()
                                        .tooltip(&rec.job);
                                    ui.text(&rec.time).muted().text_size(12);
                                    if icon_btn(ui, I::Copy, "复制记录").clicked() {
                                        ui.copy_text(format!(
                                            "{}   {}\n{}",
                                            rec.time,
                                            rec.job,
                                            message_text(&rec.message)
                                        ));
                                        ui.toast(tr("已复制记录"));
                                    }
                                });
                                // Older builds used a spaced separator in status messages.
                                ui.text(message_text(&rec.message).replace(" \u{b7} ", "   "))
                                    .w_fill()
                                    .selectable()
                                    .muted()
                                    .text_size(13);
                            });
                    }
                });
            }
            line(ui);
            let mut clear_all = false;
            ui.row().w_fill().gap(8).children(|ui| {
                ui.text(tf(
                    "{0} / {1} 条",
                    &[&records.len(), &self.settings.records.len()],
                ))
                .text_size(13)
                .muted();
                ui.spacer();
                if ui
                    .button(tr("清空记录"))
                    .ghost()
                    .disabled(self.settings.records.is_empty())
                    .clicked()
                {
                    clear_all = true;
                }
                if ui
                    .button(tr("导出筛选结果"))
                    .icon(I::Download)
                    .outline()
                    .disabled(records.is_empty())
                    .clicked()
                {
                    ui.show_file_dialog(
                        "save-logs",
                        FileDialog::save_file()
                            .title(tr("导出运行日志"))
                            .file_name("ShadowFileSync-log.json")
                            .filter(tr("运行日志"), &["json", "html", "txt"]),
                    );
                }
                if ui.button(tr("关闭")).primary().clicked() {
                    ui.close_dialog("logs");
                }
            });
            let export_file = ui
                .file_dialog_result("save-logs")
                .and_then(|v| v.first())
                .cloned();
            let to_export: Option<Vec<_>> = export_file
                .as_ref()
                .map(|_| records.iter().map(|&r| r.clone()).collect());
            drop(records);
            if let (Some(file), Some(to_export)) = (export_file, to_export) {
                self.spawn_bg(move || {
                    let refs: Vec<&_> = to_export.iter().collect();
                    crate::run_log::export_records(&file, &refs)?;
                    Ok(tr("已导出筛选结果").into())
                });
            }
            if clear_all {
                self.settings.records.clear();
                self.changed();
                ui.toast(tr("已清空本机运行摘要记录")).success();
            } else if matches!(
                ui.file_dialog_outcome("save-logs"),
                Some(cpui::FileDialogOutcome::Unavailable)
            ) {
                ui.toast(tr("系统文件选择器不可用")).danger();
            }
        });
    }
}

fn check_report_meta(path: &Path) -> Result<fs::Metadata> {
    anyhow::ensure!(
        path.is_absolute()
            && !crate::safety::is_windows_unc_or_device(path)
            && crate::run_log::is_report_path(path),
        tr("仅支持本地 HTML、TXT 或 JSON 日志文件")
    );
    let meta = fs::symlink_metadata(path)
        .map_err(|e| anyhow::anyhow!(tf("无法访问报告，文件可能已过期或移走。\n{0}", &[&e])))?;
    anyhow::ensure!(meta.is_file(), tr("报告路径必须指向普通文件"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        anyhow::ensure!(
            meta.permissions().mode() & 0o111 == 0,
            tr("无法作为报告打开可执行文件")
        );
    }
    Ok(meta)
}

fn check_report(path: &Path) -> Result<()> {
    check_report_meta(path)?;
    Ok(())
}

impl Desktop {
    pub(super) fn task_report(&mut self, ui: &mut Ui<'_>) {
        let Some(task) = self.report_for.and_then(|i| self.settings.jobs.get(i)) else {
            return;
        };
        let Some(path) = &task.info.report else {
            return;
        };
        ui.dialog("task-report")
            .title(tr("上次同步报告"))
            .children(|ui| {
                let t = ui.theme();
                ui.text(&task.job.name)
                    .font_semibold()
                    .w_fill()
                    .truncate()
                    .tooltip(&task.job.name);
                if task.info.last.is_some() {
                    ui.text(task.info.summary()).muted().text_size(13).w_fill();
                }
                ui.row()
                    .w_fill()
                    .p(12)
                    .rounded(4)
                    .gap(10)
                    .bg(t.muted)
                    .children(|ui| {
                        ui.icon(I::FileText).size(20).text_color(t.accent);
                        ui.text(path_text(path)).w_fill().text_size(13).selectable();
                        if icon_btn(ui, I::Copy, "复制报告路径").clicked() {
                            ui.copy_text(path_text(path));
                            ui.toast(tr("已复制报告路径")).success();
                        }
                    });
                ui.text(tr("将使用系统默认应用打开该报告。"))
                    .muted()
                    .text_size(13)
                    .w_fill();
                ui.row().w_fill().gap(8).justify_end().children(|ui| {
                    if ui.button(tr("关闭")).outline().clicked() {
                        ui.close_dialog("task-report");
                    }
                    if ui
                        .button(tr("打开报告"))
                        .icon(I::ExternalLink)
                        .primary()
                        .clicked()
                    {
                        match check_report(path)
                            .and_then(|_| crate::safety::open_detached_clean(path))
                        {
                            Ok(()) => ui.close_dialog("task-report"),
                            Err(e) => {
                                ui.toast(error_text("打开失败，{0}", &e)).danger();
                            }
                        }
                    }
                });
            });
        if !ui.is_dialog_open("task-report") {
            self.report_for = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_existing_plain_reports_can_be_opened() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("run.txt");
        assert!(check_report(&file).is_err());
        fs::write(&file, "ok").unwrap();
        check_report(&file).unwrap();
        let other = file.with_extension("sh");
        fs::write(&other, "other").unwrap();
        assert!(check_report(&other).is_err());
        let folder = file.with_extension("html");
        fs::create_dir(&folder).unwrap();
        assert!(check_report(&folder).is_err());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let link = file.with_extension("json");
            std::os::unix::fs::symlink(&file, &link).unwrap();
            assert!(check_report(&link).is_err());
            fs::set_permissions(&file, fs::Permissions::from_mode(0o700)).unwrap();
            assert!(check_report(&file).is_err());
        }
    }

    #[test]
    fn list_disk_reports_excludes_symlinks_dirs_and_executables() {
        let temp = tempfile::tempdir().unwrap();
        let valid = temp.path().join("report.html");
        fs::write(&valid, "<html/>").unwrap();
        let other = temp.path().join("notes.sh");
        fs::write(&other, "echo hi").unwrap();
        let dir_like = temp.path().join("folder.json");
        fs::create_dir(&dir_like).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let link = temp.path().join("link.txt");
            std::os::unix::fs::symlink(&valid, &link).unwrap();
            let exec = temp.path().join("exec.txt");
            fs::write(&exec, "run").unwrap();
            fs::set_permissions(&exec, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let listed = list_disk_reports(temp.path());
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].0, valid);
    }

    #[test]
    fn report_scan_is_bounded_sorted_and_rejects_stale_snapshots() {
        let tmp = tempfile::tempdir().unwrap();
        for i in 0..105 {
            let file = fs::File::create(tmp.path().join(format!("{i}.txt"))).unwrap();
            file.set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000 + 10 * i))
                .unwrap();
        }
        let files = list_disk_reports(tmp.path());
        assert_eq!(files.len(), 100);
        assert!(files[0].0.ends_with("104.txt"));
        assert!(files[99].0.ends_with("5.txt"));

        let mut filter = LogFilter::default();
        let (tx, rx) = mpsc::channel();
        filter.pending = Some(rx);
        filter.invalidate_disk_reports();
        tx.send(DiskReportsCache {
            dir: tmp.path().to_owned(),
            at: Instant::now(),
            files,
        })
        .unwrap();
        filter.collect_reports(tmp.path());
        assert!(filter.pending.is_none());
        assert!(filter.disk_reports_cache.is_none());
    }

    #[test]
    fn job_error_and_text_filters_are_combined() {
        let records = vec![
            Record {
                job: "Pictures".into(),
                message: "I/O Error".into(),
                error: true,
                ..Default::default()
            },
            Record {
                job: "Pictures".into(),
                message: "ok".into(),
                ..Default::default()
            },
            Record {
                job: "Work".into(),
                message: "I/O Error".into(),
                error: true,
                ..Default::default()
            },
        ];
        let mut filter = LogFilter {
            query: "error".into(),
            errors: true,
            current: false,
            ..Default::default()
        };
        assert_eq!(filter.matching(&records, "Pictures").len(), 2);
        filter.current = true;
        assert_eq!(filter.matching(&records, "Pictures").len(), 1);
        filter.query = "work".into();
        assert!(filter.matching(&records, "Pictures").is_empty());
    }
}
