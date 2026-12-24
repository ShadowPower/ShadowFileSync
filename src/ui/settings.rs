use super::*;
use dialogs::help;
const MODES: [(Mode, &str, &str); 6] = [
    (
        Mode::TwoWay,
        "双向同步",
        "双向传播新增、修改与删除；两侧同时改动时标记为冲突，交由你决定。",
    ),
    (
        Mode::Mirror,
        "向右镜像",
        "让右侧与左侧完全一致：覆盖差异文件，并删除右侧多余项。",
    ),
    (
        Mode::Reverse,
        "向左镜像",
        "让左侧与右侧完全一致：覆盖差异文件，并删除左侧多余项。",
    ),
    (
        Mode::Update,
        "向右更新",
        "将左侧的新增与修改同步到右侧，保留右侧已有文件，不执行删除。",
    ),
    (
        Mode::Custom,
        "按文件差异自定义",
        "按文件差异类型自由指定同步方向；来源侧为空时会删除目标项。",
    ),
    (
        Mode::Changes,
        "按历史变更自定义",
        "按上次同步后各侧的新增、修改和删除动作，自定义同步规则。",
    ),
];

pub(super) fn window() -> cpui::Window {
    cpui::Window::named("settings")
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Page {
    Comparison,
    Direction,
    Filters,
    Group,
    Performance,
    Execution,
    Protection,
    Logs,
    Appearance,
    PeerTransfer,
    Sounds,
    Mail,
    ExternalApps,
    Data,
    Shortcuts,
}
impl Page {
    fn is_prefs(self) -> bool {
        matches!(
            self,
            Self::Appearance
                | Self::PeerTransfer
                | Self::Sounds
                | Self::Mail
                | Self::ExternalApps
                | Self::Data
                | Self::Shortcuts
        )
    }
}
pub(super) const SHORTCUTS: [(Cmd, Page); 4] = [
    (Cmd::Comparison, Page::Comparison),
    (Cmd::Filters, Page::Filters),
    (Cmd::Direction, Page::Direction),
    (Cmd::Execution, Page::Execution),
];
const TASK: &[(Page, I, &str)] = &[
    (Page::Comparison, I::Compare, "比较方式"),
    (Page::Filters, I::Filter, "过滤规则"),
    (Page::Direction, I::Sync, "同步方向"),
    (Page::Protection, I::ShieldCheck, "文件保护"),
    (Page::Execution, I::Settings, "执行选项"),
    (Page::Logs, I::FileText, "日志与通知"),
    (Page::Performance, I::Zap, "性能调优"),
    (Page::Group, I::Folders, "本组规则"),
];
const PREFS: &[(Page, I, &str)] = &[
    (Page::Appearance, I::Palette, "界面外观"),
    (Page::Sounds, I::Volume, "提示音"),
    (Page::Mail, I::Inbox, "邮件与确认"),
    (Page::ExternalApps, I::ExternalLink, "外部应用"),
    (Page::Data, I::Database, "数据管理"),
    (Page::Shortcuts, I::Keyboard, "快捷键"),
    (Page::PeerTransfer, I::Zap, "联机传输"),
];
fn open(ui: &mut Ui<'_>, title: &str, icon: &cpui::Bitmap) {
    let height = ui
        .window_monitor()
        .map_or(710., |m| (m.work_area.h - 64.).clamp(520., 710.));
    ui.open_window(
        window(),
        window_options(&format!("{title} - ShadowFileSync"), icon)
            .size(900, height)
            .min_size(750, 520)
            .centered()
            .parent(cpui::Window::MAIN),
    );
}
fn section(ui: &mut Ui<'_>, content: impl FnOnce(&mut Ui<'_>)) {
    line(ui);
    ui.column().w_fill().py(11).gap(8).children(content);
}
impl Desktop {
    pub(super) fn preferences(&mut self, ui: &mut Ui<'_>) {
        self.tab = Page::Appearance;
        open(ui, tr("偏好设置"), &self.window_icon);
    }
    pub(super) fn options(&mut self, ui: &mut Ui<'_>, tab: Page) {
        self.draft = self.job().clone();
        self.task_draft.post = self.post();
        self.pending_group_archive_pair = None;
        self.tab = tab;
        open(ui, tr("任务设置"), &self.window_icon);
    }

    pub(super) fn settings_window(&mut self, ui: &mut Ui<'_>) {
        let prefs = PREFS.iter().any(|p| p.0 == self.tab);
        if !prefs && !self.draft.pairs.is_empty() && self.pair >= self.draft.pairs.len() {
            self.pair = self.draft.pairs.len() - 1;
        }
        let show_group_tab = !prefs
            && (self.draft.pairs.len() > 1
                || self
                    .draft
                    .pairs
                    .first()
                    .is_some_and(|p| p.local.has_rules()));
        if !prefs && self.tab == Page::Group && !show_group_tab {
            self.tab = Page::Comparison;
        }
        let pages = if prefs { PREFS } else { TASK };
        let t = ui.theme();
        if !prefs {
            if let Some(path) = ui
                .file_dialog_result("archive-folder")
                .and_then(|files| files.first())
                && self.draft.protection.deletion == Deletion::Versions
            {
                self.draft.protection.folder = path.display().to_string();
            }
            if let Some(path) = ui
                .file_dialog_result("group-archive-folder")
                .and_then(|files| files.first())
            {
                if let Some(pair_idx) = self.pending_group_archive_pair.take()
                    && let Some(rule) = self
                        .draft
                        .pairs
                        .get_mut(pair_idx)
                        .and_then(|pair| pair.local.protection.as_mut())
                    && rule.deletion == Deletion::Versions
                {
                    rule.folder = path.display().to_string();
                }
            } else if matches!(
                ui.file_dialog_outcome("group-archive-folder"),
                Some(cpui::FileDialogOutcome::Cancelled | cpui::FileDialogOutcome::Unavailable)
            ) {
                self.pending_group_archive_pair = None;
            }
        }
        if !prefs && !ui.is_dialog_open("remote") {
            for (key, id) in SHORTCUTS {
                if ui.action(key) {
                    self.tab = id;
                }
            }
        }
        ui.row().fill().bg(t.background).children(|ui| {
            ui.column()
                .w(178)
                .h_fill()
                .bg(bg(t))
                .px(6)
                .py(12)
                .gap(2)
                .children(|ui| {
                    ui.column().w_fill().px(9).gap(3).pb(10).children(|ui| {
                        ui.text(tr(if prefs {
                            "偏好设置"
                        } else {
                            "任务设置"
                        }))
                        .text_size(15)
                        .font_semibold();
                        if prefs {
                            ui.text(tr("全局生效")).muted().text_size(12);
                        } else {
                            ui.text(&self.draft.name)
                                .text_color(t.accent)
                                .text_size(12)
                                .font_medium()
                                .w_fill()
                                .truncate()
                                .tooltip(&self.draft.name);
                        }
                    });
                    for &(id, icon, label) in pages {
                        if id == Page::Group && !show_group_tab {
                            continue;
                        }
                        let key = SHORTCUTS
                            .iter()
                            .find(|(_, p)| *p == id)
                            .map(|(cmd, _)| cmd.key(ui))
                            .unwrap_or_default();
                        if matches!(id, Page::Execution | Page::Appearance | Page::Comparison) {
                            ui.row().px(9).h(26).children(|ui| {
                                ui.text(match id {
                                    Page::Execution => tr("运行与管理"),
                                    Page::Appearance => tr("应用程序"),
                                    _ => tr("同步方案"),
                                })
                                .muted()
                                .text_size(12);
                            });
                        }
                        let active = self.tab == id;
                        let c = if active { t.accent } else { t.foreground };
                        let (_, r) = ui
                            .row()
                            .w_fill()
                            .h(31)
                            .px(9)
                            .gap(8)
                            .rounded(4)
                            .bg(if active { t.accent.alpha(0.12) } else { bg(t) })
                            .hover(|s| {
                                s.bg(if active {
                                    t.accent.alpha(0.16)
                                } else {
                                    t.muted
                                })
                            })
                            .children_with_response(|ui| {
                                ui.icon(icon).size(16).text_color(if active {
                                    c
                                } else {
                                    t.muted_foreground
                                });
                                ui.text(tr(label)).text_color(c).text_size(13).font_medium();
                                ui.spacer();
                                if key.chars().count() <= 5 {
                                    ui.text(key).muted().text_size(12);
                                }
                            });
                        if r.hovered() {
                            ui.set_cursor(cpui::CursorIcon::Pointer);
                        }
                        if r.clicked() {
                            self.tab = id;
                        }
                    }
                });
            ui.column().w(1).h_fill().bg(t.border);
            ui.column().fill().children(|ui| {
                let page = pages.iter().find(|p| p.0 == self.tab).unwrap();
                ui.column().w_fill().px(18).py(13).gap(4).children(|ui| {
                    ui.text(tr(page.2)).font_semibold().text_size(17);
                    if self.tab == Page::Shortcuts {
                        self.shortcut_search(ui);
                    }
                });
                ui.key(self.tab, |ui| {
                    ui.scroll().fill().px(18).pb(12).gap(0).children(|ui| {
                        if matches!(
                            self.tab,
                            Page::Comparison | Page::Direction | Page::Filters | Page::Protection
                        ) && self
                            .draft
                            .pairs
                            .get(self.pair)
                            .is_some_and(|p| p.local.has_rules())
                        {
                            ui.text(tr("当前组已设置独立规则，部分选项请在「本组规则」中修改。"))
                                .text_color(orange(t))
                                .w_fill();
                        }
                        match self.tab {
                            Page::Comparison => comparison(ui, &mut self.draft),
                            Page::Appearance => appearance(ui, self),
                            Page::Shortcuts => self.shortcut_page(ui),
                            _ => section(ui, |ui| self.settings_page(ui)),
                        }
                    });
                });
                line(ui);
                ui.row()
                    .w_fill()
                    .h(48)
                    .px(16)
                    .gap(8)
                    .bg(t.muted)
                    .children(|ui| {
                        if prefs {
                            ui.icon(I::Check).size(16).text_color(green(t));
                            ui.text(tr("自动保存")).muted().text_size(13);
                            ui.spacer();
                            if ui.button(tr("完成")).primary().clicked() {
                                self.clear_settings_transient();
                                ui.close_window();
                            }
                        } else {
                            self.settings_actions(ui);
                        }
                    });
            });
        });
        if !prefs {
            self.remote_dialog(ui);
            if std::mem::take(&mut self.pending_discard_settings) {
                ui.open_dialog("discard-settings");
            }
            ui.dialog("discard-settings")
                .title(tr("放弃未保存的修改"))
                .children(|ui| {
                    ui.text(tr("当前任务设置已修改但尚未应用，确定放弃更改并关闭吗？"))
                        .w_fill();
                    ui.row().w_fill().gap(8).justify_end().children(|ui| {
                        if ui.button(tr("继续编辑")).outline().clicked() {
                            ui.close_dialog("discard-settings");
                        }
                        if ui.button(tr("放弃修改")).danger().clicked() {
                            ui.close_dialog("discard-settings");
                            if self.has_job() {
                                self.draft = self.job().clone();
                                self.task_draft.post = self.post();
                            }
                            self.clear_settings_transient();
                            ui.close_window();
                        }
                    });
                });
        }
        if self.tab == Page::Shortcuts {
            self.shortcut_dialogs(ui);
        }
        if ui.key_pressed(Key::Escape)
            && !["record-key", "reset-keys", "remote", "discard-settings"]
                .iter()
                .any(|id| ui.is_dialog_open(*id) || ui.dialog_dismissed(*id))
        {
            if !prefs && self.has_unsaved_task_settings() {
                ui.open_dialog("discard-settings");
            } else {
                self.clear_settings_transient();
                ui.close_window();
            }
        }
    }

    pub(super) fn has_unsaved_task_settings(&self) -> bool {
        !self.tab.is_prefs()
            && self.has_job()
            && (self.draft != *self.job() || self.task_draft.post != self.post())
    }
    pub(super) fn peer_transfer_settings(&self, ui: &mut Ui<'_>, details: bool) {
        use crate::peer::flow::{DEFAULT_MIB, MAX_MIB, MIN_MIB};
        let t = ui.theme();
        let before = self.peer.buffer_mib();
        let mut limit = before;
        ui.column().w_fill().gap(10).p(14).rounded(10).border(1, t.border).children(|ui| {
            ui.row().w_fill().gap(8).items_center().children(|ui| {
                ui.icon(I::Zap).size(17).text_color(t.accent);
                ui.text(tr("数据缓冲区大小")).text_size(14).font_semibold();
                ui.spacer();
                ui.number_input(&mut limit, MIN_MIB..=MAX_MIB).w(136);
                ui.text("MiB").muted().text_size(13);
                if ui.button(tr("恢复默认")).small().ghost().disabled(before == DEFAULT_MIB).clicked() {
                    limit = DEFAULT_MIB;
                }
            });
            help(ui, tr("两台设备各自使用本机设置。发送端预读文件，接收端缓存待写入的数据。缓冲区按需占用内存。"));
            if details {
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    for (n, label) in [(32, tr("节省内存")), (DEFAULT_MIB, tr("均衡")), (MAX_MIB, tr("高带宽"))] {
                        let text = format!("{label}  {n} MiB");
                        let button = ui.button(text).small().w_fill();
                        let button = if n == before { button.primary() } else { button.outline() };
                        if button.clicked() {
                            limit = n;
                        }
                    }
                });
            }
            ui.text(tr("可设为 4–1024 MiB，默认 256 MiB。"))
                .text_size(12).muted().w_fill();
        });
        if details {
            ui.column().w_fill().gap(8).py(12).children(|ui| {
                caption(ui, tr("如何选择缓冲区大小"));
                help(
                    ui,
                    tr("内存紧张时可调小缓冲区。网络带宽大、延迟高时，增大缓冲区能减少等待。"),
                );
                help(
                    ui,
                    tr("例如，1 Gbit/s 的网络在 80 毫秒内可传输约 10 MiB。建议从默认值开始。"),
                );
                help(ui, tr("目录索引、读写缓存和系统网络缓冲另占内存。"));
            });
        }
        if limit != before
            && let Err(e) = self.peer.set_buffer_mib(limit)
        {
            ui.toast(error_text("无法保存联机设置：{0}", &e)).danger();
        }
    }

    fn settings_page(&mut self, ui: &mut Ui<'_>) {
        match self.tab {
            Page::PeerTransfer => self.peer_transfer_settings(ui, true),
            Page::Sounds => self.sounds(ui),
            Page::Mail => self.mail_and_confirm_prefs(ui),
            Page::ExternalApps => self.external_apps_prefs(ui),
            Page::Data => {
                caption(ui, tr("比较结果"));
                if ui
                    .switch(
                        &mut self.settings.recompare_after_sync,
                        tr("同步后自动重新比较"),
                    )
                    .changed()
                {
                    self.changed();
                }
                help(
                    ui,
                    tr(
                        "关闭后，手动同步完成时会清空列表。下次同步前请先比较。同步期间出现的新冲突也要等到下次比较才能发现。",
                    ),
                );
                line(ui);
                caption(ui, tr("路径历史"));
                ui.row().w_fill().children(|ui| {
                    let mut enabled = !self.settings.disable_history;
                    if ui
                        .switch(&mut enabled, tr("记录最近使用的文件夹"))
                        .changed()
                    {
                        self.settings.disable_history = !enabled;
                        if !enabled {
                            self.settings.folders = FolderHistory::default();
                            self.settings.copy_to.clear_paths();
                        }
                        self.changed();
                    }
                    ui.spacer();
                    if ui
                        .button(tr("清空历史"))
                        .small()
                        .outline()
                        .disabled(
                            self.settings.folders.count() == 0
                                && self.settings.copy_to.destination.is_empty()
                                && self.settings.copy_to.last_selected.is_empty(),
                        )
                        .clicked()
                    {
                        self.settings.folders = FolderHistory::default();
                        self.settings.copy_to.clear_paths();
                        self.changed();
                    }
                });
                ui.text(tr("关闭后将清空历史记录，不影响已保存的任务"))
                    .muted()
                    .w_fill()
                    .text_size(12);
                line(ui);
                if self.settings.default_filter.is_some() {
                    if ui
                        .button(tr("恢复新建任务的默认过滤规则"))
                        .outline()
                        .clicked()
                    {
                        self.settings.default_filter = None;
                        self.changed();
                    }
                    line(ui);
                }

                caption(ui, tr("任务数据"));
                help(ui, tr("任务配置、同步记录与日志的本地存储目录"));
                ui.text(path_text(&self.data)).muted().w_fill().selectable();
                if ui
                    .button(tr("打开数据目录"))
                    .ghost()
                    .icon(I::FolderOpen)
                    .clicked()
                {
                    let _ = fs::create_dir_all(&self.data);
                    if let Err(e) = crate::safety::open_detached_clean(&self.data) {
                        ui.toast(error_text("无法打开数据目录：{0}", &e)).danger();
                    }
                }
            }

            Page::Protection => {
                caption(ui, tr("删除与覆盖"));
                protection(
                    ui,
                    &mut self.draft.protection,
                    &mut self.connection,
                    remote::Archive::Task,
                    None,
                );
            }
            Page::Logs => {
                caption(ui, tr("运行记录"));
                log_options(ui, &mut self.draft.log);
                if post_options(ui, &mut self.task_draft.post, &self.settings.smtp) {
                    if self.has_unsaved_task_settings() {
                        ui.toast(tr(
                            "请先点击「应用设置」保存当前任务，再前往偏好设置配置发信服务器",
                        ))
                        .warning();
                    } else {
                        self.tab = Page::Mail;
                        ui.set_title(format_args!("{} - ShadowFileSync", tr("偏好设置")));
                    }
                }
            }
            Page::Execution => execution(ui, &mut self.draft),
            Page::Direction => synchronization(ui, &mut self.draft),
            Page::Performance => {
                pair_selector(ui, &self.draft, &mut self.pair);
                performance(
                    ui,
                    &mut self.draft,
                    self.pair,
                    self.plan.as_ref().map(|p| p.policy(self.pair)),
                );
            }
            Page::Filters => {
                if let Some(m) = &mut self.draft.migration
                    && let Some(masks) = &mut m.masks
                {
                    imported_masks(ui, masks)
                } else if let Some(filter) = &mut self.draft.inherited_filter {
                    imported_masks(ui, filter);
                    if ui
                        .button(tr("移除全局 FreeFileSync 过滤规则"))
                        .ghost()
                        .clicked()
                    {
                        self.draft.inherited_filter = None;
                    }
                }
                filters(ui, &mut self.draft.filters);
                if self.draft.global_filter().is_none() {
                    line(ui);
                    ui.collapsible(tr("兼容选项")).children(|ui| {
                        help(
                            ui,
                            tr("仅需兼容旧版 FreeFileSync 过滤语法（按 | 分隔与字节大小限制）时再启用。"),
                        );
                        if ui
                            .button(tr("添加全局 FreeFileSync 过滤规则"))
                            .icon(I::Plus)
                            .outline()
                            .clicked()
                        {
                            self.draft.inherited_filter = Some(Masks {
                                include: "*".into(),
                                ..Default::default()
                            });
                        }
                    });
                }
            }
            Page::Comparison | Page::Appearance | Page::Shortcuts => unreachable!(),
            Page::Group => {
                pair_selector(ui, &self.draft, &mut self.pair);
                local_options(
                    ui,
                    &mut self.draft.pairs[self.pair].local,
                    self.pair,
                    self.draft.compare,
                    self.draft.shift_minutes,
                    &mut self.connection,
                    &mut self.pending_group_archive_pair,
                );
            }
        }
    }
    fn settings_actions(&mut self, ui: &mut Ui<'_>) {
        if ui.button(tr("恢复本页默认")).ghost().clicked() {
            match self.tab {
                Page::Comparison => {
                    self.draft.compare = Compare::Time;
                    self.draft.exact_content = self.draft.migration.is_some();
                    self.draft.links = LinkMode::Exclude;
                    self.draft.allow_external_links = false;
                    self.draft.tolerance = 0;
                    self.draft.additional_shifts.clear();
                    self.draft.shift_minutes = 0
                }
                Page::Direction => {
                    self.draft.mode = Mode::TwoWay;
                    self.draft.custom = Job::default().custom;
                    self.draft.changes = Default::default();
                    self.draft.detect_moves = true;

                    self.draft.read_ffs_history = self.draft.migration.is_some();
                    self.draft.portable_history = false;
                }
                Page::Protection => self.draft.protection = Protection::default(),
                Page::Logs => {
                    self.draft.log = LogOptions::default();
                    self.task_draft.post = PostSync::default();
                }
                Page::Execution => {
                    let defaults = Job::default();
                    copy_execution(&mut self.draft, &defaults);
                    self.draft.metadata = defaults.metadata;
                }
                Page::Filters => {
                    self.draft.inherited_filter = None;
                    self.draft.filters = Filters::default();
                }
                Page::Performance => {
                    self.draft.pairs[self.pair].local.io = Default::default();
                }
                Page::Group => {
                    let local = &mut self.draft.pairs[self.pair].local;
                    *local = Overrides {
                        io: local.io.clone(),
                        ..Default::default()
                    };
                }
                _ => unreachable!(),
            }
        }
        ui.spacer();
        if ui.button(tr("取消")).outline().clicked() {
            if self.has_job() {
                self.draft = self.job().clone();
                self.task_draft.post = self.post();
            }
            self.clear_settings_transient();
            ui.close_window();
        }
        if ui.button(tr("应用设置")).primary().clicked() {
            if let Err(e) = self
                .task_draft
                .post
                .validate()
                .and_then(|_| engine::validate_filters(&self.draft.filters))
                .and_then(|_| self.draft.validate_mask_layers())
                .and_then(|_| {
                    (0..self.draft.pairs.len())
                        .try_for_each(|i| self.draft.protection_for(i).validate())
                })
            {
                ui.toast(message_text(&format!("{e:#}"))).danger();
            } else {
                if self.task_draft.post != self.post() {
                    self.settings.jobs[self.settings.selected].info.post =
                        self.task_draft.post.clone();
                    self.changed();
                }
                if self.draft != *self.job() {
                    let mut current = self.job().clone();
                    copy_non_plan_fields(&mut current, &self.draft);
                    if current != self.draft {
                        self.reset();
                    } else if let Some(plan) = &mut self.plan {
                        copy_non_plan_fields(&mut plan.job, &self.draft);
                    }
                    *self.edit() = self.draft.clone();
                    self.changed();
                }
                self.clear_settings_transient();
                ui.close_window();
            }
        }
    }
}
fn appearance(ui: &mut Ui<'_>, desktop: &mut Desktop) {
    let t = ui.theme();
    section(ui, |ui| {
        caption(ui, tr("界面语言"));
        ui.row().w_fill().gap(10).children(|ui| {
            let before = desktop.settings.language;
            ui.select(
                &mut desktop.settings.language,
                &crate::i18n::Language::options(),
            )
            .w(240);
            if desktop.settings.language != before {
                crate::i18n::set(desktop.settings.language);
                ui.set_locale(crate::i18n::locale());
                desktop.changed();
            }
            ui.spacer();
        });
        help(ui, tr("字形更改在重启后生效"));
    });
    section(ui, |ui| {
        caption(ui, tr("颜色主题"));
        ui.row().w_fill().gap(12).children(|ui| {
            for mode in [ColorMode::System, ColorMode::Light, ColorMode::Dark] {
                let selected = desktop.settings.color_mode() == mode;
                let (_, r) = ui
                    .column()
                    .w_fill()
                    .p(8)
                    .rounded(4)
                    .gap(10)
                    .border(
                        if selected { 2 } else { 1 },
                        if selected { t.accent } else { t.border },
                    )
                    .bg(if selected {
                        t.accent.alpha(0.06)
                    } else {
                        t.background
                    })
                    .hover(|s| s.bg(t.muted))
                    .children_with_response(|ui| {
                        ui.row()
                            .w_fill()
                            .h(94)
                            .rounded(5)
                            .overflow_hidden()
                            .children(|ui| {
                                ui.column()
                                    .w(29)
                                    .h_fill()
                                    .bg(bg(theme(mode == ColorMode::Dark)))
                                    .p(5)
                                    .gap(6)
                                    .children(|ui| {
                                        for i in 0..5 {
                                            ui.row().w_fill().h(7).rounded(2).bg(if i == 1 {
                                                t.accent
                                            } else {
                                                theme(mode == ColorMode::Dark).border_strong
                                            });
                                        }
                                    });
                                for dark in [false, true] {
                                    if (mode == ColorMode::Light && dark)
                                        || (mode == ColorMode::Dark && !dark)
                                    {
                                        continue;
                                    }
                                    let preview = theme(dark);
                                    ui.column()
                                        .fill()
                                        .p(7)
                                        .gap(5)
                                        .bg(bg(preview))
                                        .children(|ui| {
                                            ui.row().w_fill().h(12).children(|ui| {
                                                ui.spacer();
                                                ui.row().w(24).h(10).rounded(3).bg(preview.accent);
                                            });
                                            ui.row()
                                                .w_fill()
                                                .h(22)
                                                .rounded(3)
                                                .bg(preview.background);
                                            ui.column()
                                                .fill()
                                                .p(6)
                                                .gap(4)
                                                .rounded(3)
                                                .bg(preview.background)
                                                .children(|ui| {
                                                    for _ in 0..3 {
                                                        ui.row()
                                                            .w_fill()
                                                            .h(4)
                                                            .rounded(2)
                                                            .bg(preview.border);
                                                    }
                                                });
                                        });
                                }
                            });
                        ui.row().w_fill().h(24).px(3).children(|ui| {
                            ui.text(mode.title()).font_medium();
                            if selected {
                                ui.spacer();
                                ui.icon(I::Check).size(16).text_color(t.accent);
                            }
                        });
                    });
                if r.hovered() {
                    ui.set_cursor(cpui::CursorIcon::Pointer);
                }
                if r.clicked() {
                    desktop.set_color(ui, mode);
                }
            }
        });
    });
}
fn caption(ui: &mut Ui<'_>, label: &str) {
    ui.text(tr_str(label)).font_semibold().text_size(14);
}
fn comparison(ui: &mut Ui<'_>, job: &mut Job) {
    section(ui, |ui| {
        caption(ui, tr("比较依据"));
        ui.segmented(&mut job.compare)
            .w_fill()
            .aria_label(tr("比较依据"))
            .children(|group| {
                group.item(Compare::Time, tr("时间与大小")).icon(I::Clock);
                group
                    .item(Compare::Content, tr("文件内容"))
                    .icon(I::FileText);
                group.item(Compare::Size, tr("仅大小")).icon(I::FileData);
            });
        if job.compare == Compare::Content
            || job
                .pairs
                .iter()
                .any(|p| p.local.compare == Some(Compare::Content))
        {
            let muted = ui.theme().muted;
            ui.column()
                .w_fill()
                .gap(6)
                .rounded(4)
                .p(12)
                .bg(muted)
                .children(|ui| {
                    ui.switch(&mut job.exact_content, tr("逐字节核对"));
                    help(
                        ui,
                        if job.exact_content {
                            tr("逐字节比对源文件内容，耗时较长但最严谨。")
                        } else {
                            tr("默认通过 XXH3-128 哈希比对，兼顾速度与准确度。")
                        },
                    );
                });
        }
    });
    section(ui, |ui| {
        caption(ui, tr("符号链接"));
        ui.segmented(&mut job.links)
            .w_fill()
            .aria_label(tr("符号链接"))
            .children(|group| {
                group.item(LinkMode::Exclude, tr("排除")).icon(I::Minus);
                group.item(LinkMode::Direct, tr("保留链接")).icon(I::Copy);
                group
                    .item(LinkMode::Follow, tr("跟随链接"))
                    .icon(I::ExternalLink);
            });
        help(
            ui,
            match job.links {
                LinkMode::Exclude => tr("跳过符号链接及对侧同名项。"),
                LinkMode::Direct if job.migration.is_some() => {
                    tr("按时间比较时检查链接修改时间，其余模式比对链接目标。")
                }
                LinkMode::Direct => tr("直接比较并复制链接本身，不跟随其指向的内容。"),
                LinkMode::Follow => tr("按实际指向的文件或目录同步；删除链接时保留原目标。"),
            },
        );
        if job.links == LinkMode::Follow
            || job
                .pairs
                .iter()
                .any(|p| p.local.links == Some(LinkMode::Follow))
        {
            ui.switch(
                &mut job.allow_external_links,
                tr("允许访问同步目录外的链接目标"),
            );
            help(
                ui,
                tr("开启后，跟随链接可能会覆盖或删除同步目录之外的文件。"),
            );
        } else {
            job.allow_external_links = false;
        }
    });
    section(ui, |ui| {
        caption(ui, tr("时间差处理"));
        ui.row().w_fill().children(|ui| {
            ui.text(tr("允许误差（秒）"));
            ui.spacer();
            ui.number_input(&mut job.tolerance, 0..=86400).w(148);
        });
        ui.row().w_fill().children(|ui| {
            ui.text(tr("忽略固定时差（分钟）"));
            ui.spacer();
            ui.number_input(&mut job.shift_minutes, 0..=1440).w(148);
        });
        shifts(ui, &mut job.additional_shifts);
        help(
            ui,
            tr("适合 FAT32 或夏令时磁盘（如设 60 分钟），设为 0 表示关闭。"),
        );
    });
}
fn synchronization(ui: &mut Ui<'_>, job: &mut Job) {
    caption(ui, tr("同步模式"));
    let values = MODES.map(|(v, label, _)| (v, tr(label)));
    ui.select(&mut job.mode, &values).w_fill();
    let description = MODES.iter().find(|m| m.0 == job.mode).unwrap().2;
    if matches!(job.mode, Mode::Mirror | Mode::Reverse) {
        let color = orange(ui.theme());
        ui.row()
            .w_fill()
            .gap(8)
            .rounded(4)
            .bg(color.alpha(0.09))
            .p(12)
            .children(|ui| {
                ui.icon(I::Warning).size(17).text_color(color);
                ui.text(tr(description))
                    .text_size(13)
                    .w_fill()
                    .text_color(color);
            });
    } else {
        help(ui, description);
    }
    if job.mode == Mode::Changes {
        change_rules(ui, &mut job.changes);
    }
    if job.mode == Mode::Custom {
        for (i, title) in [
            tr("仅左侧有"),
            tr("仅右侧有"),
            tr("左侧较新"),
            tr("右侧较新"),
            tr("无法判断新旧"),
        ]
        .iter()
        .enumerate()
        {
            ui.row().w_fill().children(|ui| {
                ui.text(title);
                ui.spacer();
                ui.select(
                    &mut job.custom[i],
                    &[
                        (
                            Direction::Right,
                            if i == 1 {
                                tr("删除右侧")
                            } else {
                                tr("复制到右侧")
                            },
                        ),
                        (
                            Direction::Left,
                            if i == 0 {
                                tr("删除左侧")
                            } else {
                                tr("复制到左侧")
                            },
                        ),
                        (Direction::Skip, tr("跳过")),
                        (Direction::Review, tr("手动确认")),
                    ],
                )
                .w(155);
            });
        }
    }
    line(ui);
    if job.tracks_history() {
        caption(ui, tr("双向历史"));
        let mut history_mode = if job.portable_history {
            2
        } else {
            u8::from(job.read_ffs_history)
        };
        if ui
            .segmented(&mut history_mode)
            .w_fill()
            .aria_label(tr("双向历史"))
            .children(|group| {
                group.item(0, tr("仅本机"));
                group.item(1, tr("首次只读导入"));
                group.item(2, tr("两侧读写"));
            })
        {
            job.portable_history = history_mode == 2;
            job.read_ffs_history = history_mode == 1;
        }
        help(
            ui,
            match history_mode {
                2 => tr(
                    "与 FreeFileSync 共享两侧的 .ffs_db 历史，适合多设备交替同步（需两侧可写）。",
                ),
                1 => tr("首次比较时读取已有 .ffs_db 历史，不改写原文件。"),
                _ => tr("同步记录仅保存在本机，不在目标文件夹生成额外文件。"),
            },
        );
    }
    ui.switch(&mut job.detect_moves, tr("识别移动与改名"));
    help(
        ui,
        tr("检测到文件移动或重命名时直接原地调整，避免重复传输。"),
    );
}

// These settings only affect execution. Keep the reviewed comparison,
// including manual directions, filters, checkboxes and the scroll position.
// Metadata options are validated against platform/remote endpoints during scan(),
// so changing metadata intentionally forces a re-compare instead of mutating Plan.
fn copy_execution(to: &mut Job, from: &Job) {
    to.verify = from.verify;
    to.lock_directories = from.lock_directories;
    to.copy_locked = from.copy_locked;
    to.background_priority = from.background_priority;
    to.continue_on_error = from.continue_on_error;
    to.skip_conflicts = from.skip_conflicts;
    to.stop_on_difference = from.stop_on_difference;
    to.retry_count = from.retry_count;
    to.retry_delay = from.retry_delay;
    to.batch = from.batch.clone();
}

fn copy_non_plan_fields(to: &mut Job, from: &Job) {
    copy_execution(to, from);
    to.log = from.log.clone();
}

fn execution(ui: &mut Ui<'_>, job: &mut Job) {
    let t = ui.theme();
    let title = |ui: &mut Ui<'_>, icon, text| {
        ui.row().w_fill().gap(7).children(|ui| {
            ui.icon(icon).size(16).text_color(t.accent);
            caption(ui, text);
        });
    };
    title(ui, I::ShieldCheck, tr("文件写入"));
    ui.column()
        .w_fill()
        .p(13)
        .gap(10)
        .bg(t.muted)
        .rounded(4)
        .children(|ui| {
            let option = |ui: &mut Ui<'_>, on: &mut bool, label: &str, hint: &str| {
                ui.column().w_fill().gap(4).children(|ui| {
                    ui.switch(on, label);
                    ui.row().pl(44).w_fill().children(|ui| help(ui, hint));
                });
            };
            option(
                ui,
                &mut job.verify,
                tr("写入后校验文件内容"),
                tr("写入完成后逐字节复核，确认文件内容一致。"),
            );
            line(ui);
            option(
                ui,
                &mut job.lock_directories,
                tr("同步时锁定目标目录"),
                tr("防止多程序同时写入（使用 sync.ffs_lock）；仅在不支持加锁的特殊共享盘上关闭。"),
            );
            line(ui);
            option(
                ui,
                &mut job.metadata.permissions,
                tr("复制所有者和访问权限"),
                tr("保留文件所有者、用户组与 ACL 权限（部分操作需管理员权限）。"),
            );
            if !job.metadata.permissions {
                job.metadata.audit = false;
            } else if cfg!(windows) || job.metadata.audit {
                line(ui);
                option(
                    ui,
                    &mut job.metadata.audit,
                    tr("复制 Windows 审计规则"),
                    tr("保留 SACL 与继承标志，需要系统安全访问权限。"),
                );
            }
            if cfg!(any(windows, target_os = "linux", target_os = "macos")) || job.metadata.xattrs {
                line(ui);
                let hint = if cfg!(target_os = "linux") {
                    tr("保留 user.* 扩展属性，如文件标签与备注。")
                } else if cfg!(target_os = "macos") {
                    tr("保留扩展属性，包括访达标签。")
                } else if cfg!(windows) {
                    tr("保留 NTFS 扩展属性（不影响命名数据流）。")
                } else {
                    tr("当前系统暂不支持此项。")
                };
                option(ui, &mut job.metadata.xattrs, tr("复制扩展属性"), hint);
            }
        });
    #[cfg(windows)]
    ui.switch(
        &mut job.copy_locked,
        tr("使用卷影复制（VSS）读取被占用的文件"),
    );
    ui.switch(&mut job.background_priority, tr("降低后台读写优先级"));
    title(ui, I::History, tr("异常处理"));
    ui.row().w_fill().children(|ui| {
        ui.text(tr("出错后自动重试次数"));
        ui.spacer();
        ui.number_input(&mut job.retry_count, 0..=999).w(148);
    });
    if job.retry_count > 0 {
        ui.row().w_fill().children(|ui| {
            ui.text(tr("重试间隔（秒）"));
            ui.spacer();
            ui.number_input(&mut job.retry_delay, 0..=86400).w(148);
        });
    }
    help(ui, tr("设为 0 不重试"));
    ui.switch(&mut job.continue_on_error, tr("遇错时跳过并继续其余文件"));
    if job.continue_on_error {
        help(
            ui,
            tr("跳过可独立处理的读取或复制错误，暂停删除与目录更名；严重错误仍会中止。"),
        );
    }
    ui.switch(&mut job.skip_conflicts, tr("自动同步时跳过冲突项"));
    if job.skip_conflicts {
        help(
            ui,
            tr("批处理与实时同步将保留冲突文件，正常处理其余项目，完成后提示警告。"),
        );
    }
    ui.switch(&mut job.stop_on_difference, tr("差异过大时暂停自动同步"));
    if job.stop_on_difference {
        help(
            ui,
            tr("单组增删合计达到 10 项且超过半数时暂停自动同步（纯新增除外），避免误删。"),
        );
    }
}

fn pair_selector(ui: &mut Ui<'_>, job: &Job, pair: &mut usize) {
    if job.pairs.len() <= 1 {
        return;
    }
    let labels: Vec<(usize, String)> = job
        .pairs
        .iter()
        .enumerate()
        .map(|(idx, p)| {
            let short = |raw: &str| {
                let s = short_folder_label(raw);
                if s.is_empty() {
                    tr("未选择").to_owned()
                } else {
                    s
                }
            };
            (
                idx,
                tf(
                    "第 {0} 组：{1}  ↔  {2}",
                    &[&(idx + 1), &short(&p.left), &short(&p.right)],
                ),
            )
        })
        .collect();
    let options: Vec<(usize, &str)> = labels.iter().map(|(i, s)| (*i, s.as_str())).collect();
    ui.row().w_fill().gap(10).items_center().children(|ui| {
        ui.text(tr("当前编辑组")).font_medium().text_size(13);
        ui.select(pair, &options).w_fill();
    });
    line(ui);
}

fn post_options(ui: &mut Ui<'_>, post: &mut PostSync, smtp: &SmtpConfig) -> bool {
    let mut open_smtp = false;
    let t = ui.theme();
    if let Some(path) = ui.file_dialog_result("read-post").and_then(|p| p.first()) {
        match crate::migration::post_sync(path) {
            Ok(value) => *post = value,
            Err(e) => {
                ui.toast(message_text(&format!("{e:#}"))).danger();
            }
        }
    }
    line(ui);
    ui.row().w_fill().gap(8).children(|ui| {
        ui.switch(&mut post.enabled, tr("同步后运行程序"));
        ui.spacer();
        ui.switch(&mut post.mail_enabled, tr("邮件通知"));
        if ui.button(tr("读取任务动作")).small().outline().clicked() {
            ui.show_file_dialog(
                "read-post",
                FileDialog::open_file()
                    .title(tr("选择 FreeFileSync 任务"))
                    .filter("FreeFileSync", &["ffs_gui", "ffs_batch"]),
            );
        }
    });
    if post.mail_enabled || !post.recipient.is_empty() {
        ui.text_input(&mut post.recipient)
            .placeholder(tr("收件人邮箱"))
            .w_fill();
        ui.select(
            &mut post.mail_when,
            &[
                (MailCondition::Always, tr("每次完成后")),
                (MailCondition::ErrorWarning, tr("失败或曾重试")),
                (MailCondition::ErrorOnly, tr("仅失败时")),
            ],
        )
        .w_fill();
        ui.row().w_fill().gap(8).items_center().children(|ui| {
            // Match the delivery configuration precedence in post_actions.
            if std::env::var("SFS_SMTP_HOST").is_ok_and(|host| !host.trim().is_empty()) {
                ui.icon(I::Info).size(14).text_color(t.accent);
                ui.text(tr("环境变量 SFS_SMTP_HOST 优先于偏好设置"))
                    .text_size(12)
                    .muted()
                    .w_fill()
                    .truncate();
            } else if smtp.host.trim().is_empty() {
                ui.icon(I::Warning).size(14).text_color(orange(t));
                ui.text(tr("尚未配置发信服务器（也可使用 SFS_SMTP_* 环境变量）"))
                    .text_size(12)
                    .text_color(orange(t))
                    .w_fill()
                    .truncate();
            } else {
                ui.icon(I::Check).size(14).text_color(green(t));
                ui.text(tf("已配置发信服务器：{0}:{1}", &[&smtp.host, &smtp.port]))
                    .text_size(12)
                    .muted()
                    .w_fill()
                    .truncate();
            }
            if ui.button(tr("配置发信服务器…")).small().outline().clicked() {
                open_smtp = true;
            }
        });
    }
    if post.enabled || !post.command.is_empty() {
        ui.select(
            &mut post.when,
            &[
                (When::Completion, tr("完成时（不论成功或失败）")),
                (When::Success, tr("仅成功时")),
                (When::Errors, tr("仅出错时")),
            ],
        )
        .w_fill();
        ui.text_input(&mut post.command)
            .w_fill()
            .placeholder(tr("程序路径和参数（含空格路径请加双引号）"));
        if post.enabled {
            help(ui, tr("手动取消同步时不执行命令"));
        }
    }
    open_smtp
}

fn log_options(ui: &mut Ui<'_>, log: &mut LogOptions) {
    ui.switch(&mut log.enabled, tr("每次同步保存详细日志"));
    if !log.enabled {
        help(
            ui,
            tr("关闭后不写入磁盘日志文件，仅保留应用内的近期运行摘要。"),
        );
        return;
    }
    if let Some(path) = ui.file_dialog_result("log-folder").and_then(|v| v.first()) {
        log.folder = path.display().to_string();
    }
    ui.row().w_fill().gap(7).children(|ui| {
        path_input(ui, &mut log.folder, tr("留空保存到默认 Logs 目录"));
        if icon_btn(ui, I::FolderOpen, "选择日志目录").clicked() {
            ui.show_file_dialog(
                "log-folder",
                FileDialog::open_folder().title(tr("选择日志目录")),
            );
        }
    });
    ui.row().w_fill().children(|ui| {
        ui.text(tr("文件格式"));
        ui.spacer();
        ui.select(
            &mut log.format,
            &[
                (LogFormat::Html, tr("HTML 网页")),
                (LogFormat::Text, tr("纯文本")),
                (LogFormat::Json, "JSON"),
            ],
        )
        .w(148);
    });
    ui.row().w_fill().children(|ui| {
        ui.text(tr("保留天数"));
        ui.spacer();
        ui.number_input(&mut log.keep_days, 0..=36500).w(148);
    });
    help(
        ui,
        tr("建议选择同步目录之外的文件夹；保留天数设为 0 表示永久保留。"),
    );
}

fn shifts(ui: &mut Ui<'_>, extra: &mut Vec<u32>) {
    let mut remove = None;
    for (i, m) in extra.iter_mut().enumerate() {
        ui.row().w_fill().gap(5).children(|ui| {
            ui.text(tr("额外时差（分钟）"));
            ui.spacer();
            ui.number_input(m, 0..=10080).w(148);
            if icon_btn(ui, I::Minus, "移除此项").clicked() {
                remove = Some(i);
            }
        });
    }
    if let Some(i) = remove {
        extra.remove(i);
    }
    if ui
        .button(tr("添加时差"))
        .small()
        .ghost()
        .icon(I::Plus)
        .clicked()
    {
        extra.push(60)
    }
}
fn change_rules(ui: &mut Ui<'_>, rules: &mut ChangeRules) {
    for (i, label) in [tr("新增"), tr("修改"), tr("删除")].iter().enumerate() {
        ui.row().w_fill().gap(10).children(|ui| {
            for (side, dirs) in rules.0.iter_mut().enumerate() {
                ui.column().w_fill().gap(4).children(|ui| {
                    ui.text(tf(
                        "{0}侧{1}",
                        &[&if side == 0 { tr("左") } else { tr("右") }, &label],
                    ))
                    .muted()
                    .text_size(12);
                    ui.select(
                        &mut dirs[i],
                        &[
                            (Direction::Right, tr("同步至右侧")),
                            (Direction::Left, tr("同步至左侧")),
                            (Direction::Skip, tr("跳过")),
                            (Direction::Review, tr("手动确认")),
                        ],
                    )
                    .w_fill();
                });
            }
        });
    }
    help(
        ui,
        tr("按选定方向同步变化；若来源侧已删除，目标侧也会同步移除。"),
    );
}
fn protection(
    ui: &mut Ui<'_>,
    rule: &mut Protection,
    editor: &mut remote::Editor,
    source: remote::Archive,
    pending_group_pair: Option<(&mut Option<usize>, usize)>,
) {
    let t = ui.theme();
    ui.select(
        &mut rule.deletion,
        &[Deletion::Recycle, Deletion::Versions, Deletion::Permanent].map(|d| (d, tr(d.label()))),
    )
    .w_fill();
    match rule.deletion {
        Deletion::Permanent => {
            ui.text(tr("被删除或覆盖的文件无法恢复。"))
                .text_color(t.danger)
                .text_size(13);
        }
        Deletion::Recycle => help(
            ui,
            tr("目标不支持回收站时会在同步前提示，并永久删除被覆盖或删除的文件。"),
        ),
        Deletion::Versions => {
            ui.row().w_fill().gap(6).children(|ui| {
                path_input(
                    ui,
                    &mut rule.folder,
                    tr("存档目录或远程地址，留空使用内置目录"),
                );
                if let std::borrow::Cow::Owned(clean) = engine::remote::redact(&rule.folder) {
                    rule.folder = clean;
                    ui.toast(tr("出于安全考虑已移除路径中的密码，请在「远程」面板中输入"));
                }
                if ui.button(tr("远程")).outline().clicked() {
                    editor.archive(ui, source, &rule.folder);
                }
                if ui
                    .button(tr("浏览"))
                    .icon(I::FolderOpen)
                    .outline()
                    .clicked()
                {
                    let key = match source {
                        remote::Archive::Task | remote::Archive::Legacy => "archive-folder",
                        remote::Archive::Group => "group-archive-folder",
                    };
                    if let Some((slot, pair_idx)) = pending_group_pair {
                        *slot = Some(pair_idx);
                    }
                    ui.show_file_dialog(key, FileDialog::open_folder().title(tr("选择存档目录")));
                }
            });
            ui.select(
                &mut rule.style,
                &[
                    (Style::Folder, tr("按时间建立文件夹")),
                    (Style::File, tr("在文件名中添加时间")),
                    (Style::Replace, tr("替换旧版本，仅保留上一份")),
                ],
            )
            .w_fill();
            if rule.style != Style::Replace {
                ui.row().w_fill().gap(10).children(|ui| {
                    for (label, n) in [
                        (tr("保留天数"), &mut rule.days),
                        (tr("最少份数"), &mut rule.min_count),
                        (tr("最多份数"), &mut rule.max_count),
                    ] {
                        ui.column().w_fill().gap(4).children(|ui| {
                            ui.text(label).muted().text_size(12);
                            ui.number_input(n, 0..=99999).w_fill();
                        });
                    }
                });
                help(
                    ui,
                    tr("设为 0 表示不限制；超限时自动清理最旧版本，优先满足最多份数。"),
                );
            }
            if !rule.folder.is_empty() {
                ui.row().w_fill().children(|ui| {
                    ui.text(tr("存档设备并发数"));
                    ui.spacer();
                    ui.number_input(&mut rule.workers, 0..=32).w(160);
                });
                help(
                    ui,
                    tr("建议设在同步目录之外，版本文件将存入其中的 .shadowfilesync 目录。"),
                );
            }
        }
    }
}

fn filters(ui: &mut Ui<'_>, f: &mut Filters) {
    fn preset(ui: &mut Ui<'_>, checked: &mut bool, title: &str, detail: &str) {
        ui.row().w_fill().gap(6).children(|ui| {
            ui.checkbox(checked, tr_str(title));
            ui.spacer();
            ui.text(tr_str(detail)).muted().text_size(12);
        });
    }
    // Keep the indexes of the saved preset array stable across UI groups.
    const APP_CACHE: usize = 1;
    caption(ui, tr("缓存目录"));
    let (name, examples, _) = GROUPS[APP_CACHE];
    preset(ui, &mut f.groups[APP_CACHE], name, examples);
    preset(
        ui,
        &mut f.cache_tag,
        tr("CACHEDIR.TAG 标记"),
        tr("自动跳过含标准缓存标记的目录"),
    );
    line(ui);
    caption(ui, tr("其他排除项"));
    for (i, (title, examples, _)) in GROUPS.iter().enumerate() {
        if i != APP_CACHE {
            preset(ui, &mut f.groups[i], title, examples);
        }
    }
    line(ui);
    caption(ui, tr("读取忽略文件"));
    help(ui, tr("两侧均跳过匹配的文件。"));
    ui.grid_cols(3).w_fill().gap(10).children(|ui| {
        for (i, (name, format)) in IGNORE_FILES.into_iter().enumerate() {
            let hint = match format {
                IgnoreFormat::Git => tr("Git 忽略规则（整目录忽略后无法单独反选其子文件）"),
                IgnoreFormat::Ripgrep => tr("ripgrep 规则，优先于 .ignore 与 .gitignore"),
                IgnoreFormat::Ignore => tr("ripgrep 通用规则，优先于 .gitignore"),
                IgnoreFormat::Docker => tr("Docker 规则（可用 **/build 匹配各层目录）"),
                IgnoreFormat::Npm => tr("npm 规则，不区分大小写，支持 *.{js,ts}"),
                IgnoreFormat::Prettier => tr("Prettier 规则，不区分大小写"),
                IgnoreFormat::Eslint => tr("ESLint 旧版规则，不区分大小写"),
            };
            ui.checkbox(&mut f.ignores[i], name).tooltip(hint);
        }
    });
    if !f.legacy_ignores.is_empty() {
        help(
            ui,
            tr("旧任务含不支持的忽略文件，请在过滤设置中核对并移除。"),
        );
        help(ui, &f.legacy_ignores);
        if ui
            .button(tr("移除旧版自定义忽略文件设置"))
            .outline()
            .clicked()
        {
            f.legacy_ignores.clear();
        }
    }
    line(ui);
    caption(ui, tr("自定义匹配"));
    help(
        ui,
        tr("每行一条，支持 *、**、? 及 ! 反选；包含项留空表示全部文件。"),
    );
    ui.textarea(&mut f.include)
        .w_fill()
        .h(70)
        .placeholder(tr("仅包含，例如 *.jpg"));
    ui.textarea(&mut f.exclude)
        .w_fill()
        .h(83)
        .placeholder(tr("排除，例如 *.tmp 或 backup/"));
    line(ui);
    caption(ui, tr("大小与日期"));
    help(ui, tr("设为 0 表示不限制。"));
    for (label, n) in [
        (tr("最小大小（KB）"), &mut f.min_kb),
        (tr("最大大小（KB）"), &mut f.max_kb),
    ] {
        ui.row().w_fill().children(|ui| {
            ui.text(label);
            ui.spacer();
            ui.number_input(n, 0..=1_000_000_000_000).w(170);
        });
    }
    ui.row().w_fill().children(|ui| {
        ui.text(tr("最近修改（天）"));
        ui.spacer();
        ui.number_input(&mut f.days, 0..=36500).w(170);
    });
}

fn local_options(
    ui: &mut Ui<'_>,
    opts: &mut Overrides,
    index: usize,
    task_compare: Compare,
    task_shift: u32,
    editor: &mut remote::Editor,
    pending_group_pair: &mut Option<usize>,
) {
    caption(ui, &tf("第 {0} 组文件夹", &[&(index + 1)]));
    help(ui, tr("未设置的选项沿用任务默认值"));
    ui.text(tr("比较方式"));
    if ui
        .select(
            &mut opts.compare,
            &[
                (None, tr("跟随任务")),
                (Some(Compare::Time), tr("时间与大小")),
                (Some(Compare::Content), tr("文件内容")),
                (Some(Compare::Size), tr("文件大小")),
            ],
        )
        .w_fill()
        .changed()
        && opts.compare.unwrap_or(task_compare) != Compare::Time
    {
        opts.shift_minutes = None;
        opts.additional_shifts.clear();
    }
    if opts.compare.unwrap_or(task_compare) == Compare::Time {
        shifts(ui, &mut opts.additional_shifts);
        ui.row().w_fill().children(|ui| {
            ui.text(tr("忽略固定时差（分钟）"));
            ui.spacer();
            let mut shift = opts.shift_minutes.unwrap_or(task_shift);
            if ui.number_input(&mut shift, 0..=1440).w(150).changed() {
                opts.shift_minutes = Some(shift);
            }
        });
    }
    ui.text(tr("符号链接"));
    ui.select(
        &mut opts.links,
        &[
            (None, tr("跟随任务")),
            (Some(LinkMode::Exclude), tr("排除")),
            (Some(LinkMode::Direct), tr("保留链接本身")),
            (Some(LinkMode::Follow), tr("跟随链接")),
        ],
    )
    .w_fill();
    if opts.links == Some(LinkMode::Follow) {
        help(
            ui,
            tr("更新会直接写入目标文件；如需跨目录访问，请在「比较方式」中开启外部链接。"),
        );
    }
    ui.text(tr("同步方式"));
    if ui
        .select(
            &mut opts.mode,
            &[
                (None, tr("跟随任务")),
                (Some(Mode::TwoWay), tr("双向同步")),
                (Some(Mode::Mirror), tr("向右镜像")),
                (Some(Mode::Reverse), tr("向左镜像")),
                (Some(Mode::Update), tr("向右更新")),
                (Some(Mode::Custom), tr("按文件差异自定义")),
                (Some(Mode::Changes), tr("按历史变更自定义")),
            ],
        )
        .w_fill()
        .changed()
    {
        opts.custom = None;
        opts.changes = None;
    }
    if opts.mode == Some(Mode::Changes) {
        change_rules(ui, opts.changes.get_or_insert_with(Default::default));
    }
    if opts.mode == Some(Mode::Custom) {
        let custom = opts.custom.get_or_insert(Job::default().custom);
        for (i, name) in [
            tr("仅左侧有"),
            tr("仅右侧有"),
            tr("左侧较新"),
            tr("右侧较新"),
            tr("无法判断新旧"),
        ]
        .iter()
        .enumerate()
        {
            ui.row().w_fill().children(|ui| {
                ui.text(name);
                ui.spacer();
                ui.select(
                    &mut custom[i],
                    &[
                        (
                            Direction::Right,
                            if i == 1 {
                                tr("删除右侧")
                            } else {
                                tr("复制到右侧")
                            },
                        ),
                        (
                            Direction::Left,
                            if i == 0 {
                                tr("删除左侧")
                            } else {
                                tr("复制到左侧")
                            },
                        ),
                        (Direction::Skip, tr("跳过")),
                        (Direction::Review, tr("手动确认")),
                    ],
                )
                .w(155);
            });
        }
    }
    line(ui);
    let mut protect = opts.protection.is_some();
    if ui
        .switch(&mut protect, tr("本组独立设置文件保护"))
        .changed()
    {
        opts.protection = protect.then(Protection::default)
    }
    if let Some(rule) = &mut opts.protection {
        protection(
            ui,
            rule,
            editor,
            remote::Archive::Group,
            Some((pending_group_pair, index)),
        );
    }
    line(ui);
    for masks in &mut opts.extra_masks {
        caption(ui, tr("合并前的任务过滤规则"));
        help(ui, tr("文件需同时满足以下条件（多个包含列表取交集）。"));
        imported_masks(ui, masks);
        line(ui);
    }
    if let Some(masks) = &mut opts.masks {
        imported_masks(ui, masks);
        if ui.button(tr("移除本组过滤规则")).ghost().clicked() {
            opts.masks = None;
        }
    } else if ui
        .button(tr("添加本组过滤规则"))
        .icon(I::Plus)
        .outline()
        .clicked()
    {
        opts.masks = Some(Masks {
            include: "*".into(),
            ..Default::default()
        });
    }
}

fn imported_masks(ui: &mut Ui<'_>, masks: &mut Masks) {
    caption(ui, tr("FreeFileSync 过滤规则"));
    help(
        ui,
        tr("每行一条，或用 | 分隔；同时满足大小与日期条件的文件将参与同步。"),
    );
    ui.text(tr("包含"));
    ui.textarea(&mut masks.include).w_fill().h(64);
    ui.text(tr("排除"));
    ui.textarea(&mut masks.exclude).w_fill().h(85);
    for (label, v) in [
        (tr("最小字节数"), &mut masks.min),
        (tr("最大字节数"), &mut masks.max),
    ] {
        let mut enabled = v.is_some();
        ui.row().w_fill().children(|ui| {
            if ui.checkbox(&mut enabled, label).changed() {
                *v = enabled.then_some(0);
            }
            ui.spacer();
            if let Some(n) = v {
                ui.number_input(n, 0..=u64::MAX).w(180);
            }
        });
    }
    ui.row().w_fill().children(|ui| {
        ui.text(tr("修改日期"));
        ui.spacer();
        let days = if let Some(Period::Days(n)) = masks.time {
            n
        } else {
            7
        };
        ui.select(
            &mut masks.time,
            &[
                (None, tr("不限")),
                (Some(Period::Today), tr("今天")),
                (Some(Period::Month), tr("本月")),
                (Some(Period::Year), tr("今年")),
                (Some(Period::Days(days)), tr("最近几天")),
            ],
        )
        .w(160);
        if let Some(Period::Days(n)) = &mut masks.time {
            ui.number_input(n, 0..=36500).w(112);
        }
    });
    line(ui);
}

fn performance(
    ui: &mut Ui<'_>,
    job: &mut Job,
    index: usize,
    policy: Option<crate::storage::Policy>,
) {
    use crate::storage::{Medium, Relation};
    let t = ui.theme();
    let io = &mut job.pairs[index].local.io;
    caption(ui, &tf("第 {0} 组的存储与并发", &[&(index + 1)]));
    ui.column()
        .w_fill()
        .bg(t.muted)
        .p(13)
        .gap(7)
        .rounded(4)
        .children(|ui| {
            ui.row().gap(7).children(|ui| {
                ui.icon(I::Zap).size(16).text_color(t.accent);
                ui.text(if policy.is_some() {
                    tr("上次比较的实际策略")
                } else {
                    tr("自动调优")
                })
                .font_semibold()
                .text_size(13);
            });
            if let Some(policy) = policy {
                ui.text(policy_summary(&policy)).text_size(13).w_fill();
                #[cfg(target_os = "linux")]
                if policy.reflink {
                    help(ui, tr("支持同卷写时复制（Reflink）"));
                }
                help(
                    ui,
                    if policy.native {
                        tr("已启用系统内核直传，不支持时自动回退为缓冲复制。")
                    } else {
                        tr("当前使用分块缓冲复制。")
                    },
                );
            } else {
                help(
                    ui,
                    tr("比较时自动探测磁盘类型：机械盘优先顺序读写，独立固态盘自动提高并发。"),
                )
            }
        });
    let kinds = [
        (Medium::Auto, tr("自动识别")),
        (Medium::Hdd, tr("机械硬盘 HDD")),
        (Medium::Ssd, tr("固态硬盘 SSD")),
        (Medium::Nvme, "NVMe SSD"),
        (Medium::Network, tr("网络存储")),
        (Medium::Ram, tr("内存盘")),
    ];
    for (label, value) in [
        (tr("左侧设备"), &mut io.left),
        (tr("右侧设备"), &mut io.right),
    ] {
        ui.row().w_fill().children(|ui| {
            ui.text(label);
            ui.spacer();
            ui.select(value, &kinds).w(268);
        });
    }
    ui.row().w_fill().children(|ui| {
        ui.text(tr("物理磁盘关系"));
        ui.spacer();
        ui.select(
            &mut io.relation,
            &[
                (Relation::Auto, tr("自动判断")),
                (Relation::Shared, tr("同一块磁盘")),
                (Relation::Separate, tr("不同磁盘")),
            ],
        )
        .w(268);
    });
    ui.row().w_fill().children(|ui| {
        ui.text(tr("并发文件数"));
        ui.spacer();
        ui.number_input(&mut io.workers, 0..=32).w(192);
    });
    for (side, label) in [tr("左侧设备并发数"), tr("右侧设备并发数")]
        .into_iter()
        .enumerate()
    {
        ui.row().w_fill().children(|ui| {
            ui.text(label);
            ui.spacer();
            ui.number_input(&mut io.device_workers[side], 0..=32).w(192);
        });
    }
    help(
        ui,
        tr("设为 0 自动调度；上方并发数非零时优先用于当前组，调整后需重新比较。"),
    );
    ui.row().w_fill().children(|ui| {
        ui.text(tr("每路缓冲区（KiB）"));
        ui.spacer();
        ui.number_input(&mut io.buffer_kib, 0..=16384)
            .step(64)
            .w(192);
    });
    ui.switch(&mut io.buffered_only, tr("强制使用缓冲复制"));
    #[cfg(target_os = "linux")]
    {
        ui.switch(&mut io.per_file_flush, tr("逐文件强制落盘"));
        help(
            ui,
            tr("关闭时将合并小文件落盘以提升固态盘速度（网络盘或开启校验时除外）。"),
        );
    }
    if let Some(policy) = policy {
        line(ui);
        caption(ui, tr("内容比较策略"));
        help(
            ui,
            if policy.parallel_reads(1024 * 1024) {
                tr("并行读取两侧大文件")
            } else {
                tr("交替读取两侧文件")
            },
        );
    }
}

impl Desktop {
    fn mail_and_confirm_prefs(&mut self, ui: &mut Ui<'_>) {
        let t = ui.theme();
        caption(ui, tr("SMTP 邮件服务器"));
        help(ui, tr("密码仅保存在系统凭据库。"));
        let mut smtp_changed = false;
        ui.row().w_fill().gap(8).children(|ui| {
            ui.column().w_fill().gap(4).children(|ui| {
                ui.text(tr("SMTP 主机")).text_size(13);
                smtp_changed |= ui
                    .text_input(&mut self.settings.smtp.host)
                    .w_fill()
                    .placeholder("smtp.example.com")
                    .changed();
            });
            ui.column().w(120).gap(4).children(|ui| {
                ui.text(tr("端口")).text_size(13);
                smtp_changed |= ui
                    .number_input(&mut self.settings.smtp.port, 1..=65535)
                    .w_fill()
                    .changed();
            });
        });
        smtp_changed |= ui
            .switch(
                &mut self.settings.smtp.starttls,
                tr("启用 STARTTLS（587 端口常用，关闭则使用隐式 TLS）"),
            )
            .changed();
        ui.row().w_fill().gap(8).children(|ui| {
            ui.column().w_fill().gap(4).children(|ui| {
                ui.text(tr("用户名")).text_size(13);
                smtp_changed |= ui
                    .text_input(&mut self.settings.smtp.user)
                    .w_fill()
                    .placeholder("user@example.com")
                    .changed();
            });
            ui.column().w_fill().gap(4).children(|ui| {
                ui.text(tr("发件地址（留空同用户名）")).text_size(13);
                smtp_changed |= ui
                    .text_input(&mut self.settings.smtp.from)
                    .w_fill()
                    .placeholder("noreply@example.com")
                    .changed();
            });
        });
        if smtp_changed {
            crate::post_actions::set_smtp_config(self.settings.smtp.clone());
            self.changed();
        }
        ui.row().w_fill().gap(8).children(|ui| {
            ui.text_input(&mut self.smtp_password)
                .password()
                .w_fill()
                .placeholder(tr("SMTP 密码或授权码"));
            if ui
                .button(tr("保存密码"))
                .small()
                .outline()
                .disabled(
                    self.settings.smtp.user.trim().is_empty() || self.smtp_password.is_empty(),
                )
                .clicked()
            {
                let user = self.settings.smtp.user.clone();
                let pw = std::mem::take(&mut self.smtp_password);
                self.spawn_bg(move || {
                    crate::post_actions::save_smtp_password(&user, &pw)?;
                    Ok(tr("已将 SMTP 密码保存到系统凭据库").into())
                });
            }
            if ui
                .button(tr("清除密码"))
                .small()
                .ghost()
                .disabled(self.settings.smtp.user.trim().is_empty())
                .clicked()
            {
                let user = self.settings.smtp.user.clone();
                self.spawn_bg(move || {
                    crate::post_actions::clear_smtp_password(&user);
                    Ok(tr("已清除系统凭据库中的 SMTP 密码").into())
                });
            }
        });
        ui.row().w_fill().gap(8).children(|ui| {
            ui.text_input(&mut self.smtp_test_to)
                .w_fill()
                .placeholder(tr("测试收件人邮箱"));
            if ui
                .button(tr("发送测试邮件"))
                .small()
                .outline()
                .disabled(
                    self.settings.smtp.host.trim().is_empty()
                        || self.smtp_test_to.trim().is_empty(),
                )
                .clicked()
            {
                let cfg = self.settings.smtp.clone();
                let pw = self.smtp_password.clone();
                let to = self.smtp_test_to.trim().to_owned();
                self.spawn_bg(move || {
                    crate::post_actions::send_test_email(&cfg, &pw, &to)?;
                    Ok(tf("测试邮件已发送至 {0}", &[&to]))
                });
            }
        });
        line(ui);
        ui.row().w_fill().children(|ui| {
            caption(ui, tr("操作确认弹窗"));
            ui.spacer();
            if ui
                .button(tr("恢复全部确认提示"))
                .small()
                .outline()
                .clicked()
            {
                self.settings.confirm = Default::default();
                self.changed();
                ui.toast(tr("已恢复全部确认弹窗")).success();
            }
        });
        let mut c = false;
        c |= ui
            .switch(
                &mut self.settings.confirm.sync,
                tr("同步前确认计划（含永久删除或差异过大时仍会提示）"),
            )
            .changed();
        c |= ui
            .switch(
                &mut self.settings.confirm.delete,
                tr("移入回收站前确认（永久删除与跨链接操作仍会提示）"),
            )
            .changed();
        c |= ui
            .switch(
                &mut self.settings.confirm.external,
                tr("启动已保存的外部应用前确认"),
            )
            .changed();
        if c {
            self.changed();
        }
        let _ = t;
    }

    fn external_apps_prefs(&mut self, ui: &mut Ui<'_>) {
        let t = ui.theme();
        ui.row().w_fill().gap(8).children(|ui| {
            caption(ui, tr("已保存的外部应用"));
            ui.spacer();
            for (name, cmd) in [
                (tr("VS Code 对比"), "code --diff %local_path% %local_path2%"),
                (tr("Meld 对比"), "meld %local_path% %local_path2%"),
                (tr("VS Code 打开"), "code --wait %local_paths%"),
            ] {
                if ui.button(format!("+ {name}")).small().outline().clicked() {
                    if self
                        .settings
                        .external_apps
                        .iter()
                        .any(|(_, existing)| existing == cmd)
                    {
                        ui.toast(tr("该外部应用已存在"));
                    } else {
                        self.settings.external_apps.push((name.into(), cmd.into()));
                        if self.settings.default_diff_app.is_none() && cmd.contains("%local_path2%")
                        {
                            self.settings.default_diff_app =
                                Some(self.settings.external_apps.len() - 1);
                        }
                        self.changed();
                    }
                }
            }
        });
        help(
            ui,
            tr(
                "两侧均有文件时，双击默认启动对比工具；支持 %local_path%、%local_path2% 等路径变量。",
            ),
        );
        let mut remove = None;
        let mut toggle_default = None;
        if self.settings.external_apps.is_empty() {
            ui.text(tr("暂无外部应用")).muted().text_size(13);
        } else {
            for (i, (name, cmd)) in self.settings.external_apps.iter().enumerate() {
                let is_diff = self.settings.default_diff_app == Some(i);
                ui.row()
                    .w_fill()
                    .p(10)
                    .gap(8)
                    .rounded(4)
                    .bg(t.muted)
                    .children(|ui| {
                        ui.column().w_fill().gap(2).children(|ui| {
                            ui.row().gap(6).children(|ui| {
                                ui.text(name).font_semibold();
                                if is_diff {
                                    ui.badge(tr("双击对比默认"));
                                }
                            });
                            ui.text(cmd).muted().text_size(12).truncate().w_fill();
                        });
                        if ui
                            .button(if is_diff {
                                tr("取消默认")
                            } else {
                                tr("设为双击对比")
                            })
                            .small()
                            .outline()
                            .clicked()
                        {
                            toggle_default = Some(i);
                        }
                        if icon_btn(ui, I::Trash, "移除应用").clicked() {
                            remove = Some(i);
                        }
                    });
            }
        }
        if let Some(i) = toggle_default {
            self.settings.default_diff_app = if self.settings.default_diff_app == Some(i) {
                None
            } else {
                Some(i)
            };
            self.changed();
        }
        if let Some(i) = remove {
            self.settings.external_apps.remove(i);
            self.settings.default_diff_app = match self.settings.default_diff_app {
                Some(d) if d == i => None,
                Some(d) if d > i => Some(d - 1),
                other => other,
            };
            self.changed();
        }
        line(ui);
        caption(ui, tr("添加新应用"));
        ui.row().w_fill().gap(8).children(|ui| {
            ui.text_input(&mut self.app_draft_name)
                .w(180)
                .placeholder(tr("名称（如 Beyond Compare）"));
            ui.text_input(&mut self.app_draft_cmd)
                .w_fill()
                .placeholder(tr("命令（如 bcompare %local_path% %local_path2%）"));
            if ui
                .button(tr("添加"))
                .primary()
                .disabled(
                    self.app_draft_name.trim().is_empty() || self.app_draft_cmd.trim().is_empty(),
                )
                .clicked()
            {
                let name = self.app_draft_name.trim().to_owned();
                let cmd = self.app_draft_cmd.trim().to_owned();
                self.settings.external_apps.push((name, cmd));
                self.app_draft_name.clear();
                self.app_draft_cmd.clear();
                self.changed();
            }
        });
    }
}
