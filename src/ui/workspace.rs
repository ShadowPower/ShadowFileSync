use super::*;
use cpui::FileDialogOutcome;
use tasks::TaskCommand;

fn header_icon(ui: &mut Ui<'_>, icon: I, tip: &'static str) -> Response {
    ui.button(tr(tip))
        .icon(icon)
        .icon_only()
        .ghost()
        .tooltip(tr(tip))
        .response()
}

fn nav(ui: &mut Ui<'_>, icon: I, label: &str, active: bool) -> bool {
    let t = ui.theme();
    let text = if active { t.accent } else { t.foreground };
    let (_, r) = ui
        .row()
        .h(31)
        .w_fill()
        .px(9)
        .rounded(4)
        .gap(8)
        .bg(t.accent.alpha(if active { 0.13 } else { 0. }))
        .hover(|s| s.bg(t.accent.alpha(if active { 0.18 } else { 0.075 })))
        .children_with_response(|ui| {
            ui.icon(icon)
                .size(16)
                .text_color(if active { text } else { t.muted_foreground });
            ui.text(tr_str(label))
                .text_size(13)
                .text_color(text)
                .w_fill()
                .truncate();
        });
    if r.hovered() {
        ui.set_cursor(cpui::CursorIcon::Pointer)
    }
    r.clicked()
}
impl Desktop {
    pub(super) fn sidebar_width(&self) -> f32 {
        if self.sidebar { 184. } else { 0. }
    }

    pub(super) fn sidebar(&mut self, ui: &mut Ui<'_>) -> bool {
        let disabled = self.work.is_some();
        let mut searching = false;
        let t = ui.theme();
        let dim = t.muted_foreground;
        ui.column()
            .w(self.sidebar_width() - 1.)
            .h_fill()
            .bg(bg(t))
            .children(|ui| {
                ui.row().w_fill().h(46).px(13).gap(8).children(|ui| {
                    ui.row()
                        .size(23, 23)
                        .rounded(6)
                        .bg(t.accent)
                        .center()
                        .children(|ui| {
                            ui.icon(I::ArrowLeftRight)
                                .size(16)
                                .text_color(t.accent_foreground);
                        });
                    ui.text("ShadowFileSync").font_semibold().text_size(14);
                });
                line(ui);
                ui.column().fill().px(6).children(|ui| {
                    ui.row().w_fill().pl(9).pr(2).h(36).gap(2).children(|ui| {
                        ui.text(tr("同步任务"))
                            .text_size(12)
                            .font_semibold()
                            .text_color(dim);
                        ui.spacer();
                        if tasks::sort_menu(ui, &mut self.settings.task_sort) {
                            self.changed();
                        }
                        let tip = Cmd::New.hint(ui, "新建任务");
                        if ui
                            .button(tr("新建"))
                            .icon(I::Plus)
                            .ghost()
                            .small()
                            .tooltip(tip)
                            .disabled(disabled)
                            .clicked()
                        {
                            self.name_dialog(ui, None)
                        }
                    });
                    ui.column().fill().disabled(disabled).gap(6).children(|ui| {
                        if self.settings.jobs.len() > 3 || !self.task_list.query.is_empty() {
                            ui.row().w_fill().px(2).children(|ui| {
                                let input = ui
                                    .text_input(&mut self.task_list.query)
                                    .icon(I::Search)
                                    .placeholder(tr("筛选任务或路径"))
                                    .clearable()
                                    .w_fill()
                                    .response();
                                searching = input.focused();
                            });
                        }
                        if let Some(command) = self.task_list.show(ui, &self.settings) {
                            self.task_command(ui, command);
                        }
                    });
                    ui.row().h(1).w_fill().my(5).bg(t.border);
                    ui.column().w_fill().disabled(disabled).children(|ui| {
                        let active_peers = crate::peer::list_active_sessions();
                        let serving_peer = self.peer.serving_status();
                        let peer_live = !active_peers.is_empty() || serving_peer.is_some();
                        let (peer_label, peer_tip) = if let Some(sess) = active_peers.first() {
                            if active_peers.len() > 1 {
                                let lbl = tf(
                                    "联机 · {0} (+{1})",
                                    &[&sess.device_name, &(active_peers.len() - 1)],
                                );
                                (lbl.clone(), lbl)
                            } else {
                                let lbl = tf("联机 · {0}", &[&sess.device_name]);
                                let tip = tf("已联机：{0}", &[&sess.device_name]);
                                (lbl, tip)
                            }
                        } else if let Some(st) = serving_peer {
                            (
                                tr("联机 · 被控中").into(),
                                tf("被控中：{0}", &[&st.controller_name]),
                            )
                        } else {
                            (tr("设备联机").into(), tr("设备联机").into())
                        };
                        let peer_active = ui.is_dialog_open("peer") || peer_live;
                        let peer_clicked = if peer_live {
                            let reconnecting =
                                active_peers.iter().any(|s| s.reconnecting.load(Relaxed));
                            let tint = if reconnecting { orange(t) } else { green(t) };
                            let (_, r) = ui
                                .row()
                                .h(31)
                                .w_fill()
                                .px(9)
                                .rounded(4)
                                .gap(8)
                                .items_center()
                                .bg(tint.alpha(0.13))
                                .hover(|s| s.bg(tint.alpha(0.19)))
                                .children_with_response(|ui| {
                                    ui.icon(I::Network).size(16).text_color(tint);
                                    ui.text(if reconnecting {
                                        tr("正在重新连接…")
                                    } else {
                                        &peer_label
                                    })
                                    .text_size(13)
                                    .font_medium()
                                    .text_color(tint)
                                    .w_fill()
                                    .truncate();
                                    ui.row().size(7, 7).rounded(4).bg(tint);
                                });
                            ui.tooltip(&r, &peer_tip);
                            if r.hovered() {
                                ui.set_cursor(cpui::CursorIcon::Pointer);
                            }
                            r.clicked()
                        } else {
                            nav(ui, I::Network, &peer_label, peer_active)
                        };
                        if peer_clicked {
                            self.open_peer_sheet(ui);
                        }
                        if nav(ui, I::FileOpen, tr("导入任务"), false) {
                            Self::choose_tasks(ui)
                        }
                        if self.has_job()
                            && nav(
                                ui,
                                I::Clock,
                                tr("实时监视"),
                                self.work.as_ref().is_some_and(|w| w.live),
                            )
                        {
                            self.monitor_apply = false;
                            self.draft = self.job().clone();
                            ui.open_dialog("monitor");
                        }
                        if nav(ui, I::Zap, tr("命令监视"), false) {
                            let mut options = if self.has_job() {
                                self.job().monitor.clone()
                            } else {
                                Default::default()
                            };
                            if options.directories.is_empty() && self.has_job() {
                                for pair in &self.job().pairs {
                                    for p in [&pair.left, &pair.right] {
                                        if !p.is_empty()
                                            && !engine::remote::is_remote(p)
                                            && !options.directories.contains(p)
                                        {
                                            options.directories.push(p.clone());
                                        }
                                    }
                                }
                            }
                            if options.directories.is_empty() {
                                options.directories.push(String::new());
                            }
                            self.command_watch = monitor::CommandWatch {
                                options,
                                ..Default::default()
                            };
                            ui.open_dialog("watch-command");
                        }
                        if self.has_job() && nav(ui, I::Archive, tr("历史版本"), false) {
                            self.browse_versions(ui);
                        }
                        if nav(ui, I::History, tr("运行日志"), false) {
                            ui.open_dialog("logs")
                        }
                        if nav(ui, I::Gear, tr("偏好设置"), false) {
                            self.preferences(ui)
                        }
                    });
                    ui.row().w_fill().h(1).mt(5).bg(t.border);
                    ui.row().w_fill().px(9).h(29).gap(8).children(|ui| {
                        ui.icon(I::HardDrive).size(15).text_color(dim);
                        ui.text(tr(
                            if self.has_job()
                                && self.job().pairs.iter().any(|pair| {
                                    engine::remote::is_remote(&pair.left)
                                        || engine::remote::is_remote(&pair.right)
                                })
                            {
                                "远程同步"
                            } else {
                                "本地同步"
                            },
                        ))
                        .text_size(12)
                        .text_color(dim);
                        ui.spacer();
                        let tip = Cmd::Help.hint(ui, "离线帮助");
                        if ui
                            .button(tr("帮助"))
                            .ghost()
                            .small()
                            .disabled(self.work.is_some())
                            .tooltip(tip)
                            .clicked()
                        {
                            ui.open_dialog("guide");
                        }
                    });
                });
            });
        searching
    }

    pub(super) fn empty_workspace(&mut self, ui: &mut Ui<'_>) {
        let t = ui.theme();
        ui.column()
            .fill()
            .bg(t.background)
            .center()
            .gap(8)
            .pb(32)
            .children(|ui| {
                ui.icon(I::Folders).size(32).text_color(t.muted_foreground);
                ui.text(tr("暂无同步任务")).text_size(16).font_semibold();
                ui.row().gap(8).pt(6).children(|ui| {
                    let tip = Cmd::New.key(ui);
                    if ui
                        .button(tr("新建任务"))
                        .primary()
                        .icon(I::Plus)
                        .tooltip(tip)
                        .clicked()
                    {
                        self.name_dialog(ui, None);
                    }
                    let tip = Cmd::Import.key(ui);
                    if ui
                        .button(tr("导入任务"))
                        .outline()
                        .icon(I::FileOpen)
                        .tooltip(tip)
                        .clicked()
                    {
                        Self::choose_tasks(ui);
                    }
                });
            });
    }

    pub(super) fn header(&mut self, ui: &mut Ui<'_>) {
        let t = ui.theme();
        let busy = self.work.is_some();
        ui.row()
            .h(46)
            .px(9)
            .w_fill()
            .gap(6)
            .bg(t.background)
            .children(|ui| {
                if header_icon(ui, I::Sidebar, tr("展开或收起任务栏")).clicked() {
                    self.sidebar = !self.sidebar
                }
                if !self.has_job() && !busy {
                    ui.text(tr("同步任务")).font_semibold().text_size(15);
                    ui.spacer();
                    if header_icon(ui, I::Gear, tr("偏好设置")).clicked() {
                        self.preferences(ui);
                    }
                    return;
                }
                let title = if self.has_job() {
                    self.job().name.as_str()
                } else {
                    tr("命令监视")
                };
                ui.text(title)
                    .font_semibold()
                    .text_size(15)
                    .tooltip(title)
                    .truncate()
                    .when(title.chars().count() > 10, |t| t.w(170));
                if self.has_job() {
                    let more = ui
                        .button(tr("管理任务"))
                        .ghost()
                        .small()
                        .icon_end(I::ChevronDown)
                        .disabled(busy)
                        .tooltip(tr("编辑、复制、导出或删除"))
                        .response();
                    ui.dropdown_menu(&more).children(|ui| {
                        if ui
                            .menu_item(tr("重命名、颜色与提醒"))
                            .icon(I::Edit)
                            .clicked()
                        {
                            self.name_dialog(ui, Some(self.settings.selected))
                        }
                        if ui.menu_item(tr("复制任务")).icon(I::Copy).clicked() {
                            self.task_command(ui, TaskCommand::Duplicate(self.settings.selected));
                        }
                        if self.settings.jobs[self.settings.selected]
                            .info
                            .report
                            .is_some()
                            && ui.menu_item(tr("上次同步报告")).icon(I::FileText).clicked()
                        {
                            self.task_command(ui, TaskCommand::Report(self.settings.selected));
                        }
                        if self.settings.jobs.len() > 1
                            && ui.menu_item(tr("合并任务…")).icon(I::Folders).clicked()
                        {
                            self.choose_merge(ui);
                        }
                        if ui
                            .menu_item(tr("导出任务（JSON）"))
                            .icon(I::Download)
                            .clicked()
                        {
                            self.pending_export_job = Some(self.job().clone());
                            ui.show_file_dialog(
                                "export",
                                FileDialog::save_file()
                                    .title(tr("导出任务"))
                                    .file_name("task.json")
                                    .filter("JSON", &["json"]),
                            );
                        }
                        if ui
                            .menu_item(tr("导出到 FreeFileSync"))
                            .icon(I::FileOpen)
                            .clicked()
                        {
                            match crate::migration::export::document(self.job(), false) {
                                Ok(_) => ui.open_dialog("export-ffs"),
                                Err(e) => self.fail(ui, format!("{e:#}")),
                            }
                        }
                        ui.menu_separator();
                        if ui
                            .menu_item(tr("删除任务"))
                            .icon(I::Trash)
                            .danger()
                            .clicked()
                        {
                            self.task_command(ui, TaskCommand::Delete(self.settings.selected))
                        }
                    });
                }
                if self.has_job()
                    && self.job().migration.is_some()
                    && ui
                        .button(tr("已迁移"))
                        .icon(I::Check)
                        .small()
                        .tooltip(tr("查看 FreeFileSync 迁移详情"))
                        .clicked()
                {
                    ui.open_dialog("migration")
                }
                ui.spacer();
                if let Some(w) = &self.work {
                    if ui
                        .button(tr("托盘"))
                        .outline()
                        .tooltip(tr("隐藏到系统托盘"))
                        .clicked()
                    {
                        self.tray.request = true;
                        ui.waker().wake();
                    }
                    {
                        let paused = w.progress.paused();
                        if ui
                            .button(tr(if paused { "继续" } else { "暂停" }))
                            .icon(if paused { I::Play } else { I::Pause })
                            .outline()
                            .disabled(
                                w.progress.cancel.load(Relaxed)
                                    || (!paused && w.progress.phase() == engine::Phase::Saving)
                                    || w.progress.file_issue().is_some(),
                            )
                            .tooltip(tr("暂停或继续任务"))
                            .clicked()
                        {
                            w.progress.toggle_pause();
                        }
                    }
                    if ui
                        .button(tr(if w.live { "停止" } else { "取消" }))
                        .icon(I::Stop)
                        .outline()
                        .disabled(w.progress.cancel.load(Relaxed))
                        .clicked()
                    {
                        w.progress.cancel.store(true, Relaxed)
                    }
                } else {
                    let narrow = ui.window_size().0 - self.sidebar_width() < 905.;
                    let tip = Cmd::Comparison.hint(ui, "任务设置");
                    if ui
                        .button(tr("任务设置"))
                        .icon(I::Settings)
                        .ghost()
                        .when(narrow, |b| b.icon_only())
                        .tooltip(tip)
                        .clicked()
                    {
                        self.options(ui, Page::Comparison)
                    }
                    let preview = self.plan.is_some();
                    let browse = self.job().browse_only();
                    let missing = self.missing_path();
                    let compare_tip = if missing.is_some() {
                        tr("请先补全左右文件夹").to_owned()
                    } else {
                        Cmd::Compare.hint(
                            ui,
                            if browse {
                                "浏览单侧文件"
                            } else {
                                "比较所有文件夹对"
                            },
                        )
                    };
                    if ui
                        .button(Cmd::Compare.button(ui, if browse { "浏览" } else { "比较" }))
                        .icon(I::Compare)
                        .large()
                        .when(!preview && missing.is_none(), |b| b.primary())
                        .when(preview || missing.is_some(), |b| b.outline())
                        .disabled(missing.is_some())
                        .tooltip(compare_tip)
                        .clicked()
                    {
                        self.start(false)
                    }
                    let sync_tip = if browse {
                        tr("补全另一侧路径后才能同步").to_owned()
                    } else if !preview {
                        Cmd::Compare.hint(ui, "请先比较差异")
                    } else {
                        Cmd::Sync.hint(ui, "查看并确认同步计划")
                    };
                    if ui
                        .button(Cmd::Sync.button(ui, "同步"))
                        .icon(I::Sync)
                        .large()
                        .when(preview, |b| b.primary())
                        .when(!preview, |b| b.outline())
                        .disabled(!preview || browse)
                        .tooltip(sync_tip)
                        .clicked()
                    {
                        self.request_sync(ui)
                    }
                }
            });
        line(ui);
    }

    // Monitoring can replace the plan while the native picker is open.
    // Always write the snapshot captured when Export was clicked.
    pub(super) fn csv_event(&mut self, ui: &mut Ui<'_>) {
        if self.pending_csv.is_none() {
            return;
        }
        if let Some(path) = ui
            .file_dialog_result("csv")
            .and_then(|p| p.first())
            .cloned()
            && let Some(write) = self.pending_csv.take()
        {
            self.spawn_bg(move || {
                write(path.clone())?;
                Ok(tf("已导出至 {0}", &[&path_text(&path)]))
            });
        } else if let Some(outcome) = ui.file_dialog_outcome("csv") {
            self.pending_csv = None;
            if matches!(outcome, FileDialogOutcome::Unavailable) {
                self.fail(
                    ui,
                    tr("无法打开系统文件选择器，可直接输入或拖入文件夹路径。").into(),
                );
            }
        }
    }

    pub(super) fn file_dialog_events(&mut self, ui: &mut Ui<'_>) {
        if let Some(paths) = ui.file_dialog_result("import") {
            self.queue_import(paths)
        }
        if let Some(paths) = ui.file_dialog_result("export")
            && let Some(path) = paths.first().cloned()
        {
            let job = self
                .pending_export_job
                .take()
                .unwrap_or_else(|| self.job().clone());
            self.spawn_bg(move || {
                write_json_limited(&path, &job, crate::safety::MAX_CONFIG_BYTES)?;
                Ok(tf("已导出至 {0}", &[&path_text(&path)]))
            });
        } else if matches!(
            ui.file_dialog_outcome("export"),
            Some(FileDialogOutcome::Cancelled | FileDialogOutcome::Unavailable)
        ) {
            self.pending_export_job = None;
        }
        if let Some(path) = ui
            .file_dialog_result("save-ffs")
            .and_then(|p| p.first())
            .cloned()
        {
            let job = self
                .pending_ffs_job
                .take()
                .unwrap_or_else(|| self.job().clone());
            self.spawn_bg(move || {
                crate::migration::export::save(&job, &path)?;
                Ok(tf("已导出至 {0}", &[&path_text(&path)]))
            });
        } else if matches!(
            ui.file_dialog_outcome("save-ffs"),
            Some(FileDialogOutcome::Cancelled | FileDialogOutcome::Unavailable)
        ) {
            self.pending_ffs_job = None;
        }
        for key in ["left", "right", "import", "export", "save-ffs"] {
            if matches!(
                ui.file_dialog_outcome(key),
                Some(FileDialogOutcome::Unavailable)
            ) {
                self.fail(
                    ui,
                    tr("无法打开系统文件选择器，可直接输入或拖入文件夹路径。").into(),
                )
            }
        }
        for (key, left) in [("left", true), ("right", false)] {
            if let Some(path) = ui.file_dialog_result(key).and_then(|v| v.first()) {
                if let Some((task_idx, pair_idx)) = self.pending_dir_pick.remove(key)
                    && let Some(pair) = self
                        .settings
                        .jobs
                        .get_mut(task_idx)
                        .and_then(|stored| stored.job.pairs.get_mut(pair_idx))
                {
                    let dst = if left {
                        &mut pair.left
                    } else {
                        &mut pair.right
                    };
                    let value = path.display().to_string();
                    if *dst != value {
                        *dst = value;
                        if task_idx == self.settings.selected {
                            self.paths_changed();
                        } else {
                            self.changed();
                        }
                    }
                }
            } else if matches!(
                ui.file_dialog_outcome(key),
                Some(FileDialogOutcome::Cancelled | FileDialogOutcome::Unavailable)
            ) {
                self.pending_dir_pick.remove(key);
            }
        }
    }

    pub(super) fn drop_events(&mut self, ui: &mut Ui<'_>) {
        let files = ui.dropped_files();
        if !files.is_empty() {
            if files.iter().all(|p| {
                crate::migration::is_ffs(p)
                    || p.extension()
                        .is_some_and(|v| v == "json" || v.eq_ignore_ascii_case("xml"))
            }) {
                self.queue_import(files)
            } else if files.len() <= 2 && files.iter().all(|f| f.is_dir()) {
                if !self.has_job() {
                    self.insert_job(self.settings.new_job());
                }
                let right = self.drop_right(ui);
                let idx = self.pair;
                let pair = &mut self.edit().pairs[idx];
                if files.len() == 2 {
                    pair.left = files[0].display().to_string();
                    pair.right = files[1].display().to_string();
                } else if right {
                    pair.right = files[0].display().to_string()
                } else {
                    pair.left = files[0].display().to_string()
                }
                self.paths_changed();
            } else {
                self.fail(
                    ui,
                    tr("支持拖入文件夹，或 JSON / FreeFileSync 配置文件。").into(),
                )
            }
        }
    }

    pub(super) fn drop_right(&self, ui: &Ui<'_>) -> bool {
        let width = ui.window_size().0;
        let sidebar = self.sidebar_width();
        ui.pointer().is_some_and(|pt| pt.0 > (width + sidebar) / 2.)
    }

    fn paths_changed(&mut self) {
        self.reset();
        self.changed();
    }

    fn pair_list_height(&self) -> f32 {
        let count = self.job().pairs.len();
        if count > 1 && self.show_all_pairs {
            (count.min(4) * 34 + 12) as f32
        } else {
            0.
        }
    }

    // While editing a path, Enter and Delete belong to that field, even if
    // rows remain highlighted in an existing comparison.
    pub(super) fn paths(&mut self, ui: &mut Ui<'_>, keys: bool) -> bool {
        let t = ui.theme();
        let mut changed = false;
        let mut editing = false;
        let mut compare = false;
        let drop_right = self.drop_right(ui);
        let mut i = self.pair;
        let count = self.job().pairs.len();
        if keys && i > 0 && ui.action(Cmd::PairUp) {
            self.edit().pairs.swap(i, i - 1);
            self.pending_dir_pick.clear();
            changed = true;
            i -= 1;
        }
        if keys && i + 1 < count && ui.action(Cmd::PairDown) {
            self.edit().pairs.swap(i, i + 1);
            self.pending_dir_pick.clear();
            changed = true;
            i += 1;
        }
        let compact =
            ui.window_size().0 - self.sidebar_width() < if count > 1 { 990. } else { 900. };
        ui.column()
            .w_fill()
            .bg(t.background)
            .h(109)
            .overflow_hidden()
            .children(|ui| {
                ui.row().w_fill().px(12).py(7).gap(8).children(|ui| {
                    ui.key(i, |ui| {
                        let resolved =
                            self.plan
                                .as_ref()
                                .and_then(|plan| plan.pairs.get(i))
                                .map(|p| {
                                    [0, 1].map(|i| {
                                        (p.empty_side != Some(i)).then_some(p.roots[i].as_path())
                                    })
                                });
                        let task_idx = self.settings.selected;
                        let directional = matches!(
                            self.settings.jobs[task_idx].job.mode_for(i),
                            Mode::Mirror | Mode::Reverse | Mode::Update
                        );
                        let pair = &mut self.settings.jobs[task_idx].job.pairs[i];
                        let folders = &self.settings.folders.0;
                        let mut open_peer_for: Option<(bool, Option<(String, String)>)> = None;
                        let (left, picked_left) = path_box(
                            ui,
                            true,
                            !drop_right,
                            &mut pair.left,
                            &folders[0],
                            resolved.and_then(|r| r[0]),
                            &mut self.connection,
                            &self.peer,
                            &mut open_peer_for,
                            &mut self.pending_dir_pick,
                            (task_idx, i),
                        );
                        ui.column().pt(27).children(|ui| {
                            if ui
                                .button(tr("交换"))
                                .icon(I::ArrowLeftRight)
                                .icon_only()
                                .outline()
                                .tooltip(tr("交换左右路径"))
                                .clicked()
                            {
                                pair.swap_paths();
                                changed = true;
                                if directional {
                                    ui.toast(tr("已交换左右路径，请注意同步方向变化"));
                                }
                            }
                        });
                        let (right, picked_right) = path_box(
                            ui,
                            false,
                            drop_right,
                            &mut pair.right,
                            &folders[1],
                            resolved.and_then(|r| r[1]),
                            &mut self.connection,
                            &self.peer,
                            &mut open_peer_for,
                            &mut self.pending_dir_pick,
                            (task_idx, i),
                        );
                        changed |= picked_left || picked_right || left.changed() || right.changed();
                        editing = left.focused()
                            || right.focused()
                            || left.submitted()
                            || right.submitted();
                        if keys && left.submitted() {
                            ui.focus(&right);
                        } else if keys && right.submitted() {
                            if pair.left.trim().is_empty() {
                                ui.focus(&left);
                            } else if !pair.right.trim().is_empty() {
                                compare = true;
                                ui.clear_focus();
                            }
                        }
                        if let Some((side_left, parsed_peer)) = open_peer_for {
                            if let Some((dev_id, init_path)) = parsed_peer {
                                if let Some(sess) = crate::peer::get_active_session(&dev_id) {
                                    self.open_peer_browser(ui, sess, side_left, Some(init_path));
                                } else {
                                    ui.toast(tr("该设备尚未联机，请先在「设备联机」中连接"))
                                        .warning();
                                    self.choose_peer_for_side(ui, side_left);
                                }
                            } else if let Some(sess) = self.peer.single_controller_session() {
                                self.open_peer_browser(ui, sess, side_left, None);
                            } else {
                                self.choose_peer_for_side(ui, side_left);
                            }
                        }
                    });
                });
                line(ui);
                ui.row()
                    .w_fill()
                    .h(37)
                    .px(5)
                    .gap(2)
                    .bg(t.muted)
                    .children(|ui| {
                        let compare = match self.job().compare_for(i) {
                            Compare::Time => tr("时间与大小"),
                            Compare::Size => tr("文件大小"),
                            Compare::Content => tr("文件内容"),
                        };
                        let tip = Cmd::Comparison.hint(ui, "比较设置");
                        if ui
                            .button(compare)
                            .icon(match self.job().compare_for(i) {
                                Compare::Time => I::Clock,
                                Compare::Content => I::FileText,
                                Compare::Size => I::FileData,
                            })
                            .ghost()
                            .tooltip(tip)
                            .clicked()
                        {
                            self.options(ui, Page::Comparison)
                        }
                        separator(ui);
                        let mode = match self.job().mode_for(i) {
                            Mode::TwoWay => tr("双向同步"),
                            Mode::Mirror => tr("向右镜像"),
                            Mode::Reverse => tr("向左镜像"),
                            Mode::Update => tr("向右更新"),
                            Mode::Custom => tr("自定义差异"),
                            Mode::Changes => tr("自定义变更"),
                        };
                        let tip = Cmd::Direction.hint(ui, "同步设置");
                        if ui
                            .button(mode)
                            .icon(match self.job().mode_for(i) {
                                Mode::Reverse => I::ArrowLeft,
                                Mode::Update | Mode::Mirror => I::ArrowRight,
                                _ => I::ArrowLeftRight,
                            })
                            .ghost()
                            .tooltip(tip)
                            .clicked()
                        {
                            self.options(ui, Page::Direction)
                        }
                        separator(ui);
                        let tip = Cmd::Filters.hint(ui, "缓存、忽略文件和自定义规则");
                        if ui
                            .button(tf(
                                "过滤规则  {0}",
                                &[&(self.job().filters.count()
                                    + self.job().global_filter().is_some() as usize
                                    + self.job().pairs[i].local.masks.is_some() as usize
                                    + self.job().pairs[i].local.extra_masks.len())],
                            ))
                            .icon(I::Filter)
                            .ghost()
                            .tooltip(tip)
                            .clicked()
                        {
                            self.options(ui, Page::Filters)
                        }
                        let policy = self.plan.as_ref().map(|p| p.policy(i));
                        let label = policy
                            .map(|p| {
                                tf(
                                    "{0} {1} 路",
                                    &[&if p.manual { tr("手动") } else { tr("自动") }, &p.workers],
                                )
                            })
                            .unwrap_or_else(|| tr("性能").to_owned());
                        if ui
                            .button(&label)
                            .ghost()
                            .icon(I::Zap)
                            .when(compact, |b| b.icon_only())
                            .tooltip(
                                policy
                                    .map(|p| policy_summary(&p))
                                    .unwrap_or_else(|| tr("存储介质、并发数与缓冲区").to_owned()),
                            )
                            .clicked()
                        {
                            self.options(ui, Page::Performance)
                        }
                        ui.spacer();
                        if (count > 1 || self.job().pairs[i].local.has_rules())
                            && icon_btn(ui, I::Settings, "本组设置").clicked()
                        {
                            self.options(ui, Page::Group)
                        }
                        if count > 1 {
                            let toggle = tr(if self.show_all_pairs {
                                "收起全部组"
                            } else {
                                "展开全部组"
                            });
                            if ui
                                .button(toggle)
                                .small()
                                .ghost()
                                .icon(if self.show_all_pairs {
                                    I::ChevronUp
                                } else {
                                    I::ChevronDown
                                })
                                .when(compact, |b| b.icon_only().tooltip(toggle))
                                .clicked()
                            {
                                self.show_all_pairs = !self.show_all_pairs;
                            }
                            let choose = ui
                                .button(tf("第 {0} / {1} 组", &[&(i + 1), &count]))
                                .small()
                                .icon_end(I::ChevronDown)
                                .response();
                            ui.dropdown_menu(&choose).children(|ui| {
                                if ui
                                    .menu_item(Cmd::PairUp.hint(ui, "上移当前组"))
                                    .disabled(i == 0)
                                    .clicked()
                                {
                                    self.edit().pairs.swap(i, i - 1);
                                    self.pending_dir_pick.clear();
                                    changed = true;
                                    i -= 1;
                                }
                                if ui
                                    .menu_item(Cmd::PairDown.hint(ui, "下移当前组"))
                                    .disabled(i + 1 == count)
                                    .clicked()
                                {
                                    self.edit().pairs.swap(i, i + 1);
                                    self.pending_dir_pick.clear();
                                    changed = true;
                                    i += 1;
                                }
                                if ui
                                    .menu_item(tr("交换全部组的左右路径"))
                                    .icon(I::ArrowLeftRight)
                                    .clicked()
                                {
                                    for pair in &mut self.edit().pairs {
                                        pair.swap_paths();
                                        changed = true;
                                    }
                                    ui.toast(tr("已交换全部左右路径，请重新比较"));
                                }
                                ui.menu_separator();
                                for (idx, pair) in self.job().pairs.iter().enumerate() {
                                    let name = |p: &str| {
                                        let text = Path::new(p)
                                            .file_name()
                                            .map(|n| n.to_string_lossy().into_owned())
                                            .filter(|n| !n.is_empty())
                                            .unwrap_or_else(|| path_label(p).into_owned());
                                        text.chars().take(22).collect::<String>()
                                    };
                                    if ui
                                        .menu_item(format!(
                                            "{}. {}  ↔  {}",
                                            idx + 1,
                                            name(&pair.left),
                                            name(&pair.right)
                                        ))
                                        .checked(i == idx)
                                        .clicked()
                                    {
                                        i = idx
                                    }
                                }
                            });
                            if icon_btn(ui, I::Minus, "移除当前文件夹对").clicked() {
                                self.edit().pairs.remove(i);
                                self.pending_dir_pick.clear();
                                changed = true;
                                i = i.saturating_sub(1)
                            }
                        }
                        if ui
                            .button(tr(if compact {
                                "添加"
                            } else {
                                "添加文件夹对"
                            }))
                            .ghost()
                            .icon(I::Plus)
                            .when(compact && count > 1, |b| {
                                b.icon_only().tooltip(tr("添加文件夹对"))
                            })
                            .clicked()
                        {
                            self.edit().pairs.push(Pair::default());
                            changed = true;
                            i = self.job().pairs.len() - 1;
                        }
                    });
            });
        line(ui);
        let list_height = self.pair_list_height();
        if list_height > 0. {
            let mut open_group_rules = None;
            let mut remove_idx = None;
            let mut swap_idx = None;
            ui.scroll()
                .w_fill()
                .h(list_height)
                .px(12)
                .py(6)
                .gap(4)
                .bg(t.background)
                .children(|ui| {
                    for (idx, pair) in self.job().pairs.iter().enumerate() {
                        let active = idx == i;
                        let has_cmp = pair.local.compare.is_some()
                            || pair.local.links.is_some()
                            || pair.local.shift_minutes.is_some()
                            || !pair.local.additional_shifts.is_empty();
                        let has_flt =
                            pair.local.masks.is_some() || !pair.local.extra_masks.is_empty();
                        let has_syn = pair.local.mode.is_some()
                            || pair.local.changes.is_some()
                            || pair.local.custom.is_some()
                            || pair.local.protection.is_some();
                        let (_, row_resp) = ui
                            .row()
                            .w_fill()
                            .h(30)
                            .px(8)
                            .gap(6)
                            .rounded(6)
                            .bg(if active {
                                t.accent.alpha(0.11)
                            } else {
                                t.muted.alpha(0.45)
                            })
                            .children_with_response(|ui| {
                                ui.text(format!("#{}", idx + 1))
                                    .text_size(12)
                                    .font_semibold()
                                    .text_color(if active { t.accent } else { t.muted_foreground });
                                let left = path_label(&pair.left);
                                ui.text(if left.is_empty() {
                                    tr("（未选左侧）")
                                } else {
                                    &left
                                })
                                .text_size(12)
                                .truncate()
                                .w_fill()
                                .tooltip(&left);
                                ui.icon(I::ArrowLeftRight)
                                    .size(12)
                                    .text_color(t.muted_foreground);
                                let right = path_label(&pair.right);
                                ui.text(if right.is_empty() {
                                    tr("（未选右侧）")
                                } else {
                                    &right
                                })
                                .text_size(12)
                                .truncate()
                                .w_fill()
                                .tooltip(&right);
                                if has_cmp {
                                    ui.badge(tr("比较"));
                                }
                                if has_flt {
                                    ui.badge(tr("过滤"));
                                }
                                if has_syn {
                                    ui.badge(tr("同步"));
                                }
                                if icon_btn(ui, I::Settings, "编辑此组规则").clicked() {
                                    open_group_rules = Some(idx);
                                }
                                if icon_btn(ui, I::ArrowLeftRight, "交换此组路径").clicked() {
                                    swap_idx = Some(idx);
                                }
                                if icon_btn(ui, I::Minus, "移除此组").clicked() {
                                    remove_idx = Some(idx);
                                }
                            });
                        if row_resp.clicked() {
                            i = idx;
                        }
                    }
                });
            line(ui);
            if let Some(idx) = swap_idx {
                let directional = matches!(
                    self.job().mode_for(idx),
                    Mode::Mirror | Mode::Reverse | Mode::Update
                );
                self.edit().pairs[idx].swap_paths();
                changed = true;
                if directional {
                    ui.toast(tr("已交换左右路径，请注意同步方向变化"));
                }
            }
            if let Some(idx) = remove_idx {
                self.edit().pairs.remove(idx);
                self.pending_dir_pick.clear();
                changed = true;
                i = (i - usize::from(idx < i)).min(self.job().pairs.len().saturating_sub(1));
                if self.job().pairs.len() <= 1 {
                    self.show_all_pairs = false;
                }
            }
            if let Some(idx) = open_group_rules {
                i = idx;
                self.pair = idx;
                self.options(ui, Page::Group);
            }
        }
        self.pair = i;
        if changed {
            self.paths_changed();
        }
        if compare {
            if let Some((index, _)) = self.missing_path() {
                self.pair = index;
                ui.toast(tf("请补全第 {0} 组文件夹", &[&(index + 1)]));
            } else if self.work.is_none() {
                self.start(false);
            }
        }
        editing
    }
    pub(super) fn footer(&mut self, ui: &mut Ui<'_>) {
        let t = ui.theme();
        let total = self.results.totals;
        let paused = self.work.as_ref().is_some_and(|w| w.progress.paused());
        let offline = self
            .work
            .as_ref()
            .filter(|w| w.live)
            .and_then(|w| w.progress.offline.lock_ok().clone())
            .map(|path| tf("等待原目录恢复   {0}", &[&path]));
        line(ui);
        ui.row()
            .w_fill()
            .px(10)
            .h(29)
            .gap(7)
            .text_size(12)
            .children(|ui| {
                let status = message_text(offline.as_ref().unwrap_or(&self.status));
                let (icon, color) = if offline.is_some() {
                    (I::Warning, orange(t))
                } else if paused {
                    (I::Pause, orange(t))
                } else if self.work.is_some() {
                    (I::Sync, t.accent)
                } else if self.status_error {
                    (I::Alert, t.danger)
                } else {
                    (I::Check, green(t))
                };
                ui.icon(icon).size(16).text_color(color);
                if self
                    .work
                    .as_ref()
                    .is_some_and(|w| w.live && w.progress.polling.load(Relaxed))
                {
                    ui.text(tr("目录轮询"))
                        .text_color(orange(t))
                        .font_medium()
                        .tooltip(tr("系统监听不可用，已切换为定时检查文件变化"));
                }
                let status_label = tr_str(if paused { "暂停中" } else { &status });
                ui.text(status_label.as_ref())
                    .muted()
                    .w_fill()
                    .truncate()
                    .tooltip(status_label.as_ref());
                let footer_peers = crate::peer::list_active_sessions();
                if let Some(sess) = footer_peers.first() {
                    let label = if footer_peers.len() > 1 {
                        tf(
                            "已联机：{0} (+{1})",
                            &[&sess.device_name, &(footer_peers.len() - 1)],
                        )
                    } else {
                        tf("已联机：{0}", &[&sess.device_name])
                    };
                    let (_, r) = ui
                        .row()
                        .h(22)
                        .px(7)
                        .rounded(4)
                        .gap(5)
                        .items_center()
                        .bg(green(t).alpha(0.11))
                        .hover(|s| s.bg(green(t).alpha(0.18)))
                        .disabled(self.work.is_some())
                        .children_with_response(|ui| {
                            ui.icon(I::Success).size(14).text_color(green(t));
                            ui.text(&label)
                                .text_size(12)
                                .font_medium()
                                .text_color(green(t));
                        });
                    if r.hovered() && self.work.is_none() {
                        ui.set_cursor(cpui::CursorIcon::Pointer);
                    }
                    if r.clicked() && self.work.is_none() {
                        self.open_peer_sheet(ui);
                    }
                    separator(ui);
                } else if let Some(st) = self.peer.serving_status() {
                    let label = tf("被控中：{0}", &[&st.controller_name]);
                    let (_, r) = ui
                        .row()
                        .h(22)
                        .px(7)
                        .rounded(4)
                        .gap(5)
                        .items_center()
                        .bg(green(t).alpha(0.11))
                        .hover(|s| s.bg(green(t).alpha(0.18)))
                        .disabled(self.work.is_some())
                        .children_with_response(|ui| {
                            ui.icon(I::ShieldCheck).size(14).text_color(green(t));
                            ui.text(&label)
                                .text_size(12)
                                .font_medium()
                                .text_color(green(t));
                        });
                    if r.hovered() && self.work.is_none() {
                        ui.set_cursor(cpui::CursorIcon::Pointer);
                    }
                    if r.clicked() && self.work.is_none() {
                        self.open_peer_sheet(ui);
                    }
                    separator(ui);
                }
                if let Some(plan) = &self.plan {
                    if !plan.excluded.is_empty() && self.work.is_none() {
                        if ui
                            .button(tr("查看排除项"))
                            .icon(I::Filter)
                            .ghost()
                            .small()
                            .tooltip(tr("查看被过滤的文件及原因"))
                            .clicked()
                        {
                            self.exclusions = Default::default();
                            self.exclusions.rebuild(plan);
                            ui.open_dialog("excluded");
                        }
                        separator(ui);
                    }
                    if plan.job.browse_only() {
                        ui.icon(I::FolderOpen).size(15).text_color(t.accent);
                        ui.text(tr("单侧浏览")).text_color(t.accent).font_medium();
                        separator(ui);
                        ui.text(Cmd::CopyTo.hint(ui, "复制到其他目录")).muted();
                        return;
                    }
                    ui.icon(I::ArrowRight).size(15).text_color(t.accent);
                    ui.text(total.right);
                    ui.icon(I::ArrowLeft).size(15).text_color(green(t));
                    ui.text(total.left);
                    ui.icon(I::Trash).size(14).text_color(t.danger);
                    ui.text(total.remove);
                    separator(ui);
                    ui.text(tf(
                        "已选 {0} 项    {1}",
                        &[&total.count, &bytes(total.bytes)],
                    ))
                    .font_medium();
                } else if self.has_job() {
                    if self.work.is_none()
                        && let Some((index, _)) = self.missing_path()
                        && index != self.pair
                    {
                        if ui
                            .button(tf("补全第 {0} 组路径", &[&(index + 1)]))
                            .small()
                            .outline()
                            .clicked()
                        {
                            self.pair = index;
                        }
                        separator(ui);
                    }
                    let rule = self.job().protection_for(self.pair);
                    let safe = rule.deletion != Deletion::Permanent;
                    ui.icon(if safe { I::ShieldCheck } else { I::Warning })
                        .size(15)
                        .text_color(if safe { green(t) } else { t.danger });
                    ui.text(tr(rule.deletion.label())).muted();
                }
            });
    }
}
fn separator(ui: &mut Ui<'_>) {
    let c = ui.theme().border;
    ui.row().w(1).h(16).mx(4).bg(c);
}
pub(super) fn open_dir_picker(
    ui: &mut Ui<'_>,
    pending_dir_pick: &mut std::collections::HashMap<&'static str, (usize, usize)>,
    left: bool,
    target: (usize, usize),
    dialog: FileDialog,
) {
    let key = if left { "left" } else { "right" };
    pending_dir_pick.insert(key, target);
    ui.show_file_dialog(key, dialog);
}

#[allow(clippy::too_many_arguments)]
fn path_box(
    ui: &mut Ui<'_>,
    left: bool,
    drop_target: bool,
    value: &mut String,
    history: &[String],
    resolved: Option<&Path>,
    connection: &mut remote::Editor,
    peer_mgr: &crate::peer::PeerManager,
    open_peer_for: &mut Option<(bool, Option<(String, String)>)>,
    pending_dir_pick: &mut std::collections::HashMap<&'static str, (usize, usize)>,
    target: (usize, usize),
) -> (Response, bool) {
    let mut changed = false;
    let t = ui.theme();
    let hover = drop_target && ui.files_hovering();
    let color = if left { t.accent } else { green(t) };
    let label = if left {
        tr("左侧文件夹")
    } else {
        tr("右侧文件夹")
    };
    let parsed_peer = crate::peer::parse_peer_uri(value);
    let input = ui.column().w_fill().gap(3).children(|ui| {
        ui.row()
            .w_fill()
            .items_center()
            .gap(6)
            .h(24)
            .children(|ui| {
                ui.icon(I::Folder).size(16).text_color(color);
                if hover {
                    ui.text(tr("松开以填入路径"))
                        .font_semibold()
                        .text_color(color)
                        .text_size(14);
                } else {
                    ui.text(label).font_medium().text_size(13);
                }
                if let Some((dev_id, init_path)) = &parsed_peer {
                    let online = crate::peer::get_active_session(dev_id).is_some();
                    let name = crate::peer::get_active_session(dev_id)
                        .map(|s| s.device_name.clone())
                        .unwrap_or_else(|| peer_mgr.store_snapshot().display_name(dev_id));
                    if online {
                        let (_, pill_r) = ui
                            .row()
                            .h(20)
                            .px(7)
                            .rounded(4)
                            .gap(5)
                            .items_center()
                            .bg(green(t).alpha(0.14))
                            .hover(|s| s.bg(green(t).alpha(0.22)))
                            .children_with_response(|ui| {
                                ui.row().size(6, 6).rounded(3).bg(green(t));
                                ui.text(&name)
                                    .text_size(11)
                                    .font_medium()
                                    .text_color(green(t))
                                    .truncate();
                            });
                        ui.tooltip(&pill_r, tr("点击直接浏览该设备当前目录"));
                        if pill_r.hovered() {
                            ui.set_cursor(cpui::CursorIcon::Pointer);
                        }
                        if pill_r.clicked() {
                            *open_peer_for =
                                Some((left, Some((dev_id.clone(), init_path.clone()))));
                        }
                    } else {
                        let badge = tf("{0} · 未联机", &[&name]);
                        ui.row()
                            .h(20)
                            .px(7)
                            .rounded(4)
                            .items_center()
                            .bg(orange(t).alpha(0.14))
                            .children(|ui| {
                                ui.text(&badge)
                                    .text_size(11)
                                    .font_medium()
                                    .text_color(orange(t))
                                    .truncate();
                            });
                    }
                    ui.spacer();
                } else if crate::paths::dynamic(value)
                    && let Some(path) = resolved
                {
                    ui.text(path_text(path))
                        .text_size(12)
                        .w_fill()
                        .muted()
                        .truncate()
                        .tooltip(path_text(path));
                } else {
                    ui.spacer();
                }
                let has_peer = parsed_peer.as_ref().map_or_else(
                    || peer_mgr.has_controller(),
                    |(id, _)| crate::peer::get_active_session(id).is_some(),
                );
                if ui
                    .button(if has_peer {
                        tr("联机目录")
                    } else {
                        tr("联机")
                    })
                    .icon(I::Network)
                    .small()
                    .ghost()
                    .tooltip(if has_peer {
                        tr("直接浏览已联机设备的远程目录")
                    } else {
                        tr("与局域网内另一台设备配对联机")
                    })
                    .clicked()
                {
                    *open_peer_for = Some((left, parsed_peer.clone()));
                }
                if ui
                    .button(tr("远程"))
                    .small()
                    .ghost()
                    .tooltip(tr("连接 FTP、SFTP、Google Drive 或 MTP 设备"))
                    .clicked()
                {
                    connection.open(ui, left, value);
                }
                changed |= recent_folders(ui, value, history);
                if !value.is_empty()
                    && !engine::remote::is_remote(value)
                    && icon_btn(ui, I::ExternalLink, "在文件管理器中打开").clicked()
                {
                    let raw = value.clone();
                    let resolved_owned = resolved.map(Path::to_owned);
                    std::thread::Builder::new()
                        .name("open-folder".into())
                        .spawn(move || {
                            let path = resolved_owned.map(Ok).unwrap_or_else(|| {
                                crate::paths::resolve(&raw, chrono::Local::now())
                            });
                            if let Ok(path) = path
                                && path.is_dir()
                            {
                                let _ = crate::safety::open_detached_clean(path);
                            }
                        })
                        .ok();
                }
            });
        ui.row().w_fill().gap(8).children(|ui| {
            let prompt = if hover {
                tr("松开以填入路径")
            } else {
                tr("输入路径，或拖入文件夹")
            };
            let input = path_input(ui, value, prompt);
            if let std::borrow::Cow::Owned(safe) = engine::remote::redact(value) {
                *value = safe;
                ui.toast(tr("出于安全考虑已移除路径中的密码，请在「远程」面板中输入"))
                    .danger();
            }
            if !value.is_empty() && !input.focused() {
                ui.tooltip(&input, path_label(value));
            }
            if ui
                .button(tr("浏览"))
                .icon(I::FolderOpen)
                .outline()
                .clicked()
            {
                if let Some((dev_id, remote_path)) = crate::peer::parse_peer_uri(value) {
                    *open_peer_for = Some((left, Some((dev_id, remote_path))));
                    return input;
                }
                if engine::remote::is_remote(value) {
                    connection.open(ui, left, value);
                    return input;
                }
                let mut dialog = FileDialog::open_folder().title(tf("选择{0}", &[&label]));
                if let Some(path) = resolved {
                    dialog = dialog.directory(path)
                } else if !value.is_empty() && !crate::paths::dynamic(value) {
                    dialog = dialog.directory(&*value)
                }
                open_dir_picker(ui, pending_dir_pick, left, target, dialog);
            }
            input
        })
    });
    (input, changed)
}

pub(super) fn recent_folders(ui: &mut Ui<'_>, value: &mut String, history: &[String]) -> bool {
    if history.is_empty() {
        return false;
    }
    let mut changed = false;
    let trigger = icon_btn(ui, I::History, "最近使用的文件夹");
    ui.popover(&trigger)
        .align(cpui::Align::End)
        .w(392)
        .children(|ui| {
            let t = ui.theme();
            ui.text(tr("最近使用的文件夹")).text_size(13).font_medium();
            ui.scroll()
                .w_fill()
                .h((history.len().min(6) * 49) as f32)
                .children(|ui| {
                    for path in history {
                        let (_, hit) = ui
                            .row()
                            .w_fill()
                            .h(49)
                            .px(8)
                            .gap(8)
                            .rounded(6)
                            .hover(|s| s.bg(t.muted))
                            .children_with_response(|ui| {
                                ui.icon(if path == value { I::Check } else { I::Folder })
                                    .size(15)
                                    .text_color(t.accent);
                                ui.column().w_fill().gap(2).children(|ui| {
                                    let shown = path_label(path);
                                    let label = Path::new(path)
                                        .file_name()
                                        .and_then(|v| v.to_str())
                                        .unwrap_or(&shown);
                                    ui.text(label)
                                        .w_fill()
                                        .text_size(13)
                                        .font_medium()
                                        .truncate();
                                    ui.text(&shown)
                                        .w_fill()
                                        .text_size(12)
                                        .muted()
                                        .truncate()
                                        .tooltip(&shown);
                                });
                            });
                        if hit.clicked() {
                            changed = value != path;
                            value.clone_from(path);
                            ui.close_popover();
                        }
                    }
                });
        });
    changed
}
