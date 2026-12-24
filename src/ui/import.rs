use super::*;

#[derive(Default)]
pub(super) struct Incoming {
    pub jobs: Vec<Job>,
    pending: Option<std::thread::JoinHandle<Incoming>>,
    errors: Vec<String>,
    history: Vec<(PathBuf, bool, crate::migration::GlobalDefaults, TaskInfo)>,
    info: std::collections::HashMap<usize, TaskInfo>,
    skip_settings: bool,
    globals: bool,
    merge: Option<Result<Job, String>>,
    existing: Vec<bool>,
    folders: FolderHistory,
    import_folders: bool,
    copy_to: Option<CopyPreferences>,
    import_copy: bool,
    default_filter: Option<Masks>,
    import_filter: bool,
    sounds: [String; 3],
    window: WindowLayout,
    import_window: bool,
    import_sounds: bool,
    color_mode: Option<ColorMode>,
    import_color: bool,
    pub show: bool,
    pub command: bool,
}
impl Incoming {
    // Keep the handle with the preview. Replacing it cannot deliver a late
    // result to a different import. Only one worker reads a batch, in order.
    fn start(&mut self, load: impl FnOnce(&mut Self) + Send + 'static) {
        let mut draft = std::mem::take(self);
        match std::thread::Builder::new()
            .name("import-tasks".into())
            .spawn(move || {
                load(&mut draft);
                draft
            }) {
            Ok(worker) => self.pending = Some(worker),
            Err(e) => self.errors.push(e.to_string()),
        }
    }

    fn finish(&mut self) {
        let Some(worker) = self.pending.take() else {
            return;
        };
        match worker.join() {
            Ok(mut draft) => {
                // Startup and Finder may append extra tasks during the read.
                draft.jobs.append(&mut self.jobs);
                *self = draft;
            }
            Err(_) => self.errors.push(tr("后台线程意外结束").into()),
        }
    }

    fn load_history(&mut self, inherit: bool) {
        for (path, on, defaults, info) in std::mem::take(&mut self.history) {
            if !on {
                continue;
            }
            match Job::load(&path) {
                Ok(mut job) => {
                    if inherit {
                        defaults.apply(&mut job);
                        self.info.insert(self.jobs.len(), info);
                    }
                    self.jobs.push(job);
                }
                Err(e) => self.errors.push(format!("{}，{e:#}", path.display())),
            }
        }
    }

    fn load_tasks(&mut self, paths: &[PathBuf]) {
        for path in paths {
            if path
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("xml"))
            {
                match crate::migration::recent(path) {
                    Ok(recent) => {
                        self.globals = true;
                        if recent.default_filter.is_some() {
                            self.default_filter = recent.default_filter;
                        }
                        if recent.copy_to.is_some() {
                            self.copy_to = recent.copy_to;
                        }
                        self.sounds = recent.sounds;
                        self.window = recent.window;
                        self.folders.merge(&recent.folders);
                        self.color_mode = recent.color_mode.or(self.color_mode);
                        self.history.extend(recent.paths.into_iter().map(|p| {
                            let info = recent.items.get(&p).cloned().unwrap_or_default();
                            (p, true, recent.defaults.clone(), info)
                        }));
                    }
                    Err(e) => self.errors.push(format!("{e:#}")),
                }
                continue;
            }
            match Job::load(path) {
                Ok(job) => self.jobs.push(job),
                Err(e) => self.errors.push(format!(
                    "{}，{e:#}",
                    path.file_name().unwrap_or_default().to_string_lossy()
                )),
            }
        }
    }
}
impl Desktop {
    pub(super) fn choose_tasks(ui: &mut Ui<'_>) {
        ui.show_file_dialog(
            "import",
            FileDialog::open_files()
                .title(tr("导入任务或选择 FreeFileSync 的 GlobalSettings.xml"))
                .filter(
                    tr("同步任务和历史记录"),
                    &["ffs_gui", "ffs_batch", "ffs_real", "json", "xml"],
                ),
        );
    }

    pub(super) fn queue_import(&mut self, paths: &[PathBuf]) {
        self.incoming = Incoming::default();
        // A standalone command document selects a different dialog immediately.
        if matches!(paths, [path] if path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("ffs_real")))
        {
            self.incoming.load_tasks(paths);
        } else if !paths.is_empty() {
            let paths = paths.to_vec();
            self.incoming.start(move |draft| draft.load_tasks(&paths));
        }
        if let [path] = paths
            && self.incoming.jobs.is_empty()
            && path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("ffs_real"))
            && let Ok((options, line)) = crate::migration::realtime_command(path)
        {
            self.command_watch = monitor::CommandWatch {
                options,
                line,
                reviewed: false,
                minimize: false,
                ..Default::default()
            };
            self.incoming.command = true;
        }
        self.incoming.show = true;
    }
    pub(super) fn choose_merge(&mut self, ui: &mut Ui<'_>) {
        self.incoming = Incoming {
            existing: (0..self.settings.jobs.len())
                .map(|i| i == self.settings.selected)
                .collect(),
            ..Default::default()
        };
        ui.open_dialog("import-preview");
    }

    fn merge_selection(&mut self, ui: &mut Ui<'_>) {
        let count = self.incoming.existing.iter().filter(|&&v| v).count();
        ui.text(tr("将所选任务合并为一个新任务，原任务及各组规则保持不变。"))
            .text_size(13)
            .muted()
            .w_fill();
        ui.scroll().fill().gap(12).pr(6).children(|ui| {
            for (on, stored) in self.incoming.existing.iter_mut().zip(&self.settings.jobs) {
                let task = &stored.job;
                ui.column().w_fill().gap(4).children(|ui| {
                    if ui
                        .checkbox(on, tf("{0}（{1} 组）", &[&task.name, &task.pairs.len()]))
                        .changed()
                    {
                        self.incoming.merge = None;
                    }
                    if let Some(p) = task.pairs.first() {
                        let paths =
                            format!("{}   ↔   {}", path_label(&p.left), path_label(&p.right));
                        ui.text(&paths)
                            .text_size(12)
                            .muted()
                            .truncate()
                            .w_fill()
                            .tooltip(&paths);
                    }
                });
            }
        });
        if let Some(Err(error)) = &self.incoming.merge {
            let danger = ui.theme().danger;
            ui.text(message_text(error))
                .text_color(danger)
                .w_fill()
                .text_size(13);
        }
        line(ui);
        ui.row().w_fill().gap(8).children(|ui| {
            ui.text(tf("已选 {0} 个任务", &[&count])).muted();
            ui.spacer();
            if ui.button(tr("取消")).outline().clicked() {
                ui.close_dialog("import-preview");
            }
            if ui
                .button(tr("预览合并"))
                .primary()
                .disabled(count < 2)
                .clicked()
            {
                let jobs: Vec<_> = self
                    .incoming
                    .existing
                    .iter()
                    .zip(&self.settings.jobs)
                    .filter(|(on, _)| **on)
                    .map(|(_, s)| s.job.clone())
                    .collect();
                self.incoming.merge = Some(Job::merge(&jobs).map_err(|e| format!("{e:#}")));
            }
        });
    }

    fn apply_import_settings(&mut self, ui: &mut Ui<'_>) {
        if self.incoming.import_color
            && let Some(mode) = self.incoming.color_mode
        {
            self.set_color(ui, mode);
        }
        if self.incoming.import_sounds {
            self.settings.sounds = self.incoming.sounds.clone();
        }
        if self.incoming.import_window {
            let window = &self.incoming.window;
            let [w, h] = window.size(self.scale);
            ui.set_window_maximized(window.maximized);
            if !screens::restore(ui, window, self.scale) {
                ui.set_window_size(w as f32, h as f32);
            }
            self.settings.window = window.clone();
        }
        if self.incoming.import_filter {
            self.settings.default_filter = self.incoming.default_filter.take();
        }
        if self.incoming.import_copy
            && let Some(mut copy) = self.incoming.copy_to.take()
        {
            if self.settings.disable_history {
                copy.clear_paths();
            }
            self.settings.copy_to = copy;
        }
        if self.incoming.import_folders && !self.settings.disable_history {
            self.settings.folders.merge(&self.incoming.folders);
        }
        self.changed();
    }
    pub(super) fn import_dialogs(&mut self, ui: &mut Ui<'_>) {
        let existing = !self.incoming.existing.is_empty();
        sheet(
            ui,
            "import-preview",
            if existing {
                "合并任务"
            } else {
                "导入同步任务"
            },
            508,
            |ui| {
                let t = ui.theme();
                if let Some(worker) = &self.incoming.pending {
                    if !worker.is_finished() {
                        ui.request_repaint_after(Duration::from_millis(60));
                        ui.text(tr("正在等待后台任务完成")).muted();
                        if ui.button(tr("取消")).outline().clicked() {
                            self.incoming = Incoming::default();
                            ui.close_dialog("import-preview");
                        }
                        return;
                    }
                    self.incoming.finish();
                }
                if existing && !matches!(self.incoming.merge, Some(Ok(_))) {
                    self.merge_selection(ui);
                    return;
                }
                let n = self.incoming.jobs.len();
                let history = !self.incoming.history.is_empty();
                if self.incoming.globals {
                    let mut inherit = !self.incoming.skip_settings;
                    let mut selected = 0;
                    if history {
                        ui.text(tr("从 FreeFileSync 历史记录中选择要迁移的任务。"))
                            .muted()
                            .w_fill();
                        selected = self
                            .incoming
                            .history
                            .iter()
                            .filter(|(_, on, _, _)| *on)
                            .count();
                        let mut all = selected == self.incoming.history.len();
                        if ui
                            .checkbox(
                                &mut all,
                                tf(
                                    "已选 {0} / {1} 项",
                                    &[&selected, &self.incoming.history.len()],
                                ),
                            )
                            .indeterminate(selected < self.incoming.history.len() && selected > 0)
                            .changed()
                        {
                            for (_, on, _, _) in &mut self.incoming.history {
                                *on = all
                            }
                        }

                        if ui
                            .checkbox(&mut inherit, tr("沿用比较、校验、日志、视图和上次运行信息"))
                            .changed()
                        {
                            self.incoming.skip_settings = !inherit;
                        }
                    } else {
                        ui.text(tr("未找到本地任务记录，可仅导入以下全局设置。"))
                            .w_fill()
                            .muted();
                    }
                    if let Some(mode) = self.incoming.color_mode
                        && mode != self.settings.color_mode()
                    {
                        ui.checkbox(
                            &mut self.incoming.import_color,
                            tf("导入后切换界面外观为「{0}」", &[&mode.title()]),
                        );
                    }
                    if !self.incoming.window.sizes.is_empty() {
                        ui.checkbox(
                            &mut self.incoming.import_window,
                            tr("采用原窗口大小、位置和最大化设置"),
                        );
                    }
                    if self.incoming.sounds.iter().any(|s| !s.is_empty()) {
                        ui.checkbox(
                            &mut self.incoming.import_sounds,
                            tr("采用原本地 WAV 提示音"),
                        );
                    }
                    if let Some(copy) = &self.incoming.copy_to {
                        let mode = if copy.relative {
                            "保留目录"
                        } else {
                            "平铺"
                        };
                        let overwrite = if copy.overwrite {
                            "允许替换同名文件"
                        } else {
                            "禁止替换"
                        };
                        ui.checkbox(
                            &mut self.incoming.import_copy,
                            tf(
                                "采用「复制到」设置（{0}，{1}）",
                                &[&tr(mode), &tr(overwrite)],
                            ),
                        );
                    }
                    if let Some(filter) = &self.incoming.default_filter {
                        ui.checkbox(
                            &mut self.incoming.import_filter,
                            tr("采用原默认过滤规则（仅对新建任务生效）"),
                        )
                        .tooltip(filter_preview(filter));
                    }
                    let count = self.incoming.folders.count();
                    if count > 0 && !self.settings.disable_history {
                        ui.checkbox(
                            &mut self.incoming.import_folders,
                            tf("合并所选全局配置中的 {0} 条目录历史", &[&count]),
                        );
                    }
                    ui.list(self.incoming.history.len())
                        .row_height(58)
                        .fill()
                        .show(|ui, i| {
                            let (path, on, _, _) = &mut self.incoming.history[i];
                            ui.column().w_fill().gap(4).children(|ui| {
                                ui.checkbox(
                                    on,
                                    path.file_name().unwrap_or_default().to_string_lossy(),
                                );
                                ui.text(path_text(path))
                                    .text_size(12)
                                    .muted()
                                    .truncate()
                                    .w_fill()
                                    .tooltip(path_text(path));
                            });
                        });
                    let settings_only = selected == 0 && n == 0;
                    let enabled = self.incoming.import_filter
                        || self.incoming.import_copy
                        || self.incoming.import_folders
                        || self.incoming.import_sounds
                        || self.incoming.import_window
                        || self.incoming.import_color;
                    line(ui);
                    ui.row().w_fill().justify_end().gap(8).children(|ui| {
                        if ui.button(tr("取消")).outline().clicked() {
                            ui.close_dialog("import-preview")
                        }
                        if ui
                            .button(if settings_only {
                                tr("导入所选设置")
                            } else {
                                tr("预览迁移")
                            })
                            .primary()
                            .disabled(settings_only && !enabled)
                            .clicked()
                        {
                            self.incoming.globals = false;
                            if settings_only {
                                self.apply_import_settings(ui);
                                ui.close_dialog("import-preview");
                                ui.toast(tr("已导入所选设置")).success();
                                return;
                            }
                            self.incoming
                                .start(move |draft| draft.load_history(inherit));
                            ui.request_repaint();
                        }
                    });
                    return;
                }
                if n > 1 && self.incoming.errors.is_empty() {
                    let mut combine = self.incoming.merge.is_some();
                    if ui
                        .checkbox(
                            &mut combine,
                            tf("合并这 {0} 个任务，保留各组独立设置", &[&n]),
                        )
                        .changed()
                    {
                        self.incoming.merge = combine
                            .then(|| Job::merge(&self.incoming.jobs).map_err(|e| format!("{e:#}")));
                    }
                }
                let merged = matches!(self.incoming.merge, Some(Ok(_)));
                let failed = matches!(self.incoming.merge, Some(Err(_)));
                if let Some(Err(error)) = &self.incoming.merge {
                    ui.text(message_text(error))
                        .text_color(t.danger)
                        .w_fill()
                        .text_size(13);
                } else {
                    ui.text(if merged {
                        tr("将创建一个合并后的新任务，原有任务不受影响。")
                    } else {
                        tr("将导入为独立任务，不会改动原配置文件。")
                    })
                    .w_fill()
                    .muted()
                    .text_size(13);
                }
                ui.scroll().fill().gap(14).pr(6).children(|ui| {
                    if let Some(Ok(job)) = &self.incoming.merge {
                        details(ui, job);
                    } else {
                        for item in &self.incoming.jobs {
                            details(ui, item)
                        }
                    }
                    for error in &self.incoming.errors {
                        ui.text(message_text(error))
                            .text_color(t.danger)
                            .w_fill()
                            .selectable();
                    }
                });
                line(ui);
                ui.row().w_fill().gap(8).children(|ui| {
                    if existing {
                        if ui.button(tr("重新选择")).ghost().clicked() {
                            self.incoming.merge = None;
                        }
                    } else if ui
                        .button(tr("重新选择"))
                        .icon(I::FolderOpen)
                        .ghost()
                        .clicked()
                    {
                        ui.close_dialog("import-preview");
                        Self::choose_tasks(ui);
                    }
                    ui.spacer();
                    if ui.button(tr("取消")).outline().clicked() {
                        ui.close_dialog("import-preview")
                    }
                    if ui
                        .button(if merged {
                            tr("创建合并任务").to_owned()
                        } else {
                            tf("导入 {0} 个任务", &[&n])
                        })
                        .disabled(failed || (!merged && n == 0))
                        .primary()
                        .clicked()
                    {
                        self.apply_import_settings(ui);
                        if let Some(Ok(job)) = &self.incoming.merge {
                            self.insert_job(job.clone());
                            ui.close_dialog("import-preview");
                            ui.toast(tr("已创建合并任务")).success();
                            return;
                        }
                        for (i, job) in std::mem::take(&mut self.incoming.jobs)
                            .into_iter()
                            .enumerate()
                        {
                            self.insert_job(job);
                            if let Some(info) = self.incoming.info.remove(&i) {
                                self.settings.jobs[self.settings.selected].info = info;
                            }
                        }
                        ui.close_dialog("import-preview");
                        ui.toast(tf("已导入 {0} 个任务", &[&n])).success();
                    }
                });
            },
        );
        sheet(ui, "migration", "FreeFileSync 迁移详情", 486, |ui| {
            ui.scroll()
                .fill()
                .pr(8)
                .children(|ui| details(ui, self.job()));
            if ui.button(tr("完成")).w_fill().clicked() {
                ui.close_dialog("migration")
            }
        });
    }
}
fn details(ui: &mut Ui<'_>, job: &Job) {
    let t = ui.theme();
    ui.column()
        .w_fill()
        .p(13)
        .gap(9)
        .rounded(4)
        .bg(t.muted)
        .children(|ui| {
            ui.row().w_fill().gap(8).children(|ui| {
                ui.icon(I::Folders).size(18).text_color(t.accent);
                ui.text(&job.name)
                    .font_semibold()
                    .text_size(16)
                    .w_fill()
                    .truncate();
                ui.text(tf("{0} 组", &[&job.pairs.len()])).muted();
            });
            if let Some(m) = &job.migration
                && !m.notes.is_empty()
            {
                ui.text(&m.notes).w_fill().muted().text_size(13);
            }
            for (i, pair) in job.pairs.iter().enumerate() {
                let mode = match job.mode_for(i) {
                    Mode::TwoWay => tr("双向同步"),
                    Mode::Mirror => tr("向右镜像"),
                    Mode::Reverse => tr("向左镜像"),
                    Mode::Update => tr("向右更新"),
                    Mode::Custom => tr("按文件差异自定义"),
                    Mode::Changes => tr("按历史变更自定义"),
                };
                let compare = match job.compare_for(i) {
                    Compare::Time => tr("时间与大小"),
                    Compare::Size => tr("文件大小"),
                    Compare::Content if job.exact_content => tr("文件内容（逐字节）"),
                    Compare::Content => tr("文件内容（XXH3-128）"),
                };
                line(ui);
                let links = match job.links_for(i) {
                    LinkMode::Exclude => tr("排除链接"),
                    LinkMode::Direct => tr("保留链接"),
                    LinkMode::Follow => tr("跟随链接"),
                };
                ui.text(tf(
                    "第 {0} 组   {1}   {2}   {3}",
                    &[&(i + 1), &mode, &compare, &links],
                ))
                .font_semibold()
                .text_size(13);
                let protection = job.protection_for(i);
                ui.text(tr(protection.deletion.label()))
                    .text_size(13)
                    .text_color(if protection.deletion == Deletion::Permanent {
                        t.danger
                    } else {
                        green(t)
                    });
                for (side, root) in [(tr("左"), &pair.left), (tr("右"), &pair.right)] {
                    ui.text(format!("{side}    {}", path_label(root)))
                        .w_fill()
                        .text_size(13)
                        .selectable();
                }
            }
            if !job.log.folder.is_empty() || job.log.enabled {
                line(ui);
                let status = if job.log.enabled {
                    tr("已开启")
                } else {
                    tr("未开启")
                };
                let folder = if job.log.folder.is_empty() {
                    tr("应用数据目录下的 Logs")
                } else {
                    &job.log.folder
                };
                ui.text(tf("保存日志{0}   {1}", &[&status, &path_label(folder)]))
                    .muted()
                    .w_fill()
                    .text_size(13);
            }
            if let Some(m) = &job.migration {
                line(ui);
                ui.text(tr("迁移说明")).font_semibold().text_size(13);
                for note in &m.warnings {
                    ui.text(note).muted().w_fill().text_size(13);
                }
            }
        });
}

fn filter_preview(filter: &Masks) -> String {
    let mut lines = vec![tf("包含  {0}", &[&filter.include])];
    if !filter.exclude.is_empty() {
        lines.push(tf("排除  {0}", &[&filter.exclude]));
    }
    if let Some(min) = filter.min {
        lines.push(tf("至少 {0} 字节", &[&min]));
    }
    if let Some(max) = filter.max {
        lines.push(tf("最多 {0} 字节", &[&max]));
    }
    if let Some(period) = &filter.time {
        lines.push(match period {
            Period::Today => tr("今天").into(),
            Period::Month => tr("本月").into(),
            Period::Year => tr("今年").into(),
            Period::Days(n) => tf("最近 {0} 天", &[&n]),
        });
    }
    lines.join("\n")
}

#[cfg(test)]
#[test]
fn background_import_preserves_order_and_appends_startup_tasks() {
    let tmp = tempfile::tempdir().unwrap();
    let mut paths = Vec::new();
    for name in ["first", "second"] {
        let path = tmp.path().join(format!("{name}.json"));
        let job = Job {
            name: name.into(),
            ..Job::default()
        };
        crate::model::write_json(&path, &job).unwrap();
        paths.push(path);
    }
    let mut incoming = Incoming::default();
    incoming.start(move |draft| draft.load_tasks(&paths));
    incoming.jobs.push(Job {
        name: "extra".into(),
        ..Job::default()
    });
    incoming.finish();
    assert!(incoming.errors.is_empty(), "{:?}", incoming.errors);
    assert_eq!(
        incoming
            .jobs
            .iter()
            .map(|job| job.name.as_str())
            .collect::<Vec<_>>(),
        ["first", "second", "extra"]
    );
}
