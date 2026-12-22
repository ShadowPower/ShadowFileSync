mod command;
use super::*;
use engine::watch::Monitor;

#[derive(Default)]
pub(super) struct CommandWatch {
    pub(super) options: MonitorOptions,
    pub(super) line: String,
    pub(super) reviewed: bool,
    pub(super) minimize: bool,
    pub(super) dir_pick: Option<(u64, usize)>,
    pub(super) pick_gen: u64,
}

impl Desktop {
    pub(super) fn monitor_dialog(&mut self, ui: &mut Ui<'_>) {
        if !ui.is_dialog_open("monitor") {
            self.monitor_dir_pick = None;
            return;
        }
        sheet(ui, "monitor", "实时监视", 480, |ui| {
            let t = ui.theme();
            let opts = &mut self.draft.monitor;
            let roots = self
                .draft
                .pairs
                .iter()
                .flat_map(|pair| [&pair.left, &pair.right])
                .collect::<Vec<_>>();
            let mut custom = !opts.directories.is_empty();
            ui.row().w_fill().children(|ui| {
                ui.text(&self.draft.name)
                    .font_semibold()
                    .truncate()
                    .w_fill();
                if ui.button(tr("监视并运行命令…")).small().ghost().clicked() {
                    let mut options = opts.clone();
                    if options.directories.is_empty() {
                        for root in &roots {
                            if !root.is_empty()
                                && !engine::remote::is_remote(root)
                                && !options.directories.contains(root)
                            {
                                options.directories.push((*root).clone());
                            }
                        }
                    }
                    if options.directories.is_empty() {
                        options.directories.push(String::new());
                    }
                    self.command_watch = CommandWatch {
                        options,
                        ..Default::default()
                    };
                    ui.close_dialog("monitor");
                    ui.open_dialog("watch-command");
                }
            });
            ui.row().w_fill().gap(8).children(|ui| {
                if ui.switch(&mut custom, tr("自定义监视目录")).changed() {
                    if custom {
                        for path in &roots {
                            if !path.is_empty()
                                && !engine::remote::is_remote(path)
                                && !opts.directories.contains(path)
                            {
                                opts.directories.push((*path).clone());
                            }
                        }
                        if opts.directories.is_empty() {
                            opts.directories.push(String::new());
                        }
                    } else {
                        opts.directories.clear();
                        self.monitor_dir_pick = None;
                    }
                }
                ui.spacer();
                if custom
                    && ui
                        .button(tr("添加目录"))
                        .small()
                        .icon(I::Plus)
                        .outline()
                        .clicked()
                {
                    opts.directories.push(String::new());
                }
            });
            ui.text(if custom {
                tr("仅监听以下目录变动，触发后仍会比较任务内全部文件夹对。")
            } else if self.draft.allow_external_links {
                tr("监听所有同步目录及跟随的外部链接目标。")
            } else {
                tr("自动监听任务内的所有同步目录。")
            })
            .text_size(13)
            .muted()
            .w_fill();

            if let Some((token, idx)) = self.monitor_dir_pick {
                let key = ("monitor-folder", token);
                if let Some(dir) = ui.file_dialog_result(key).and_then(|v| v.first()) {
                    self.monitor_dir_pick = None;
                    if let Some(slot) = opts.directories.get_mut(idx) {
                        *slot = dir.display().to_string();
                    }
                } else if matches!(
                    ui.file_dialog_outcome(key),
                    Some(cpui::FileDialogOutcome::Cancelled | cpui::FileDialogOutcome::Unavailable)
                ) {
                    self.monitor_dir_pick = None;
                }
            }
            let mut remove = None;
            let mut pick = None;
            ui.scroll().fill().pr(6).gap(8).children(|ui| {
                if custom {
                    for (i, path) in opts.directories.iter_mut().enumerate() {
                        ui.row().w_fill().gap(5).children(|ui| {
                            path_input(ui, path, tr("输入或选择目录"));
                            if icon_btn(ui, I::FolderOpen, "选择监视目录").clicked() {
                                pick = Some(i);
                            }
                            if icon_btn(ui, I::Minus, "从列表移除").clicked() {
                                remove = Some(i);
                            }
                        });
                    }
                } else {
                    for (i, path) in roots.iter().enumerate() {
                        ui.row()
                            .w_fill()
                            .gap(9)
                            .p(10)
                            .rounded(4)
                            .bg(t.muted)
                            .children(|ui| {
                                ui.icon(I::Folder).size(16).text_color(if i % 2 == 0 {
                                    t.accent
                                } else {
                                    green(t)
                                });
                                ui.text(tf(
                                    "第 {0} 组{1}侧",
                                    &[&(i / 2 + 1), &if i % 2 == 0 { tr("左") } else { tr("右") }],
                                ))
                                .muted()
                                .text_size(12);
                                let shown = path_label(path);
                                ui.text(if shown.is_empty() {
                                    tr("尚未选择目录")
                                } else {
                                    &shown
                                })
                                .text_size(13)
                                .truncate()
                                .w_fill()
                                .tooltip(shown);
                            });
                    }
                }
            });
            if let Some(i) = pick {
                self.monitor_pick_gen += 1;
                let token = self.monitor_pick_gen;
                self.monitor_dir_pick = Some((token, i));
                ui.show_file_dialog(
                    ("monitor-folder", token),
                    FileDialog::open_folder().title(tr("选择监视目录")),
                );
            }
            if let Some(i) = remove {
                opts.directories.remove(i);
                if let Some((_, idx)) = &mut self.monitor_dir_pick {
                    if *idx == i {
                        self.monitor_dir_pick = None;
                    } else if *idx > i {
                        *idx -= 1;
                    }
                }
                if opts.directories.is_empty() {
                    opts.directories.push(String::new());
                }
            }
            line(ui);
            ui.row().w_fill().children(|ui| {
                ui.text(tr("变动后等待（秒）")).font_medium();
                ui.spacer();
                ui.number_input(&mut opts.delay, 0..=86400).w(142);
            });
            ui.text(tr(
                "目录离线时自动等待恢复；若更换存储设备，请重新启动监视。",
            ))
            .muted()
            .text_size(13)
            .w_fill();
            line(ui);
            ui.row().w_fill().gap(22).children(|ui| {
                ui.radio(&mut self.monitor_apply, false, tr("仅更新比较预览"));
                ui.radio(&mut self.monitor_apply, true, tr("自动执行同步"));
            });
            ui.checkbox(&mut self.monitor_minimize, tr("启动后自动最小化到系统托盘"));
            let has_remote_watch = opts
                .directories
                .iter()
                .any(|s| engine::remote::is_remote(s));
            let disabled = roots.iter().any(|s| s.trim().is_empty())
                || opts.directories.iter().any(|s| s.trim().is_empty())
                || has_remote_watch;
            if has_remote_watch {
                ui.text(tr("请选择本地监视目录"))
                    .text_color(orange(t))
                    .w_fill()
                    .text_size(13);
            } else if disabled {
                ui.text(tr("请先补全同步目录和监视目录。"))
                    .text_color(orange(t))
                    .w_fill()
                    .text_size(13);
            } else if self.monitor_apply {
                ui.text(if self.draft.skip_conflicts {
                    tr("目录变动后自动同步并跳过冲突，遇到错误时暂停。")
                } else {
                    tr("目录变动后按任务规则自动同步，遇到冲突或错误时暂停。")
                })
                .text_color(orange(t))
                .w_fill()
                .text_size(13);
                let post = self.post();
                if post.mail_enabled {
                    ui.text(tf("按条件发送同步摘要至 {0}", &[&post.recipient]))
                        .truncate()
                        .tooltip(&post.recipient)
                        .text_color(orange(t))
                        .w_fill();
                }
                if post.enabled {
                    ui.text(tf("同步后按条件运行 {0}", &[&post.command]))
                        .text_color(orange(t))
                        .truncate()
                        .w_fill()
                        .tooltip(&post.command);
                }
                if (0..self.draft.pairs.len()).any(|i| {
                    self.draft.protection_for(i).deletion == crate::model::Deletion::Recycle
                }) {
                    ui.text(tr("自动同步时，不支持回收站的目标将永久删除旧文件。"))
                        .text_color(t.danger)
                        .w_fill();
                }
                if self.draft.any_permanent() {
                    ui.text(tr("已启用永久删除，操作无法撤销。"))
                        .text_color(t.danger)
                        .font_semibold();
                }
            } else {
                ui.text(tr("仅在后台刷新差异预览，不自动写入文件。"))
                    .muted()
                    .w_fill()
                    .text_size(13);
            }
            ui.row().w_fill().justify_end().gap(8).children(|ui| {
                if ui.button(tr("取消")).outline().clicked() {
                    ui.close_dialog("monitor")
                }
                if ui
                    .button(tr("保存设置"))
                    .outline()
                    .disabled(disabled)
                    .clicked()
                {
                    self.save_monitor();
                    ui.close_dialog("monitor");
                    ui.toast(tr("已保存监视设置")).success();
                }
                if ui
                    .button(tr(if self.monitor_apply {
                        "开始自动同步"
                    } else {
                        "开始监视"
                    }))
                    .primary()
                    .disabled(disabled)
                    .clicked()
                {
                    ui.close_dialog("monitor");
                    self.save_monitor();
                    self.start_monitor(ui);
                }
            });
        });
    }

    pub(super) fn start_monitor(&mut self, ui: &mut Ui<'_>) {
        if let Some((index, editor)) = remote::Editor::prompt_monitor(self.job()) {
            self.pair = index;
            self.connection = editor;
            ui.request_repaint();
            return;
        }
        self.monitor();
        if self.monitor_minimize {
            self.tray.request = true;
            ui.waker().wake();
        }
    }

    fn save_monitor(&mut self) {
        let mut opts = self.draft.monitor.clone();
        let mut unique = std::collections::HashSet::new();
        opts.directories.retain(|path| unique.insert(path.clone()));
        if let Some(plan) = &mut self.plan {
            plan.job.monitor.clone_from(&opts);
        }
        self.edit().monitor = opts;
        self.changed();
    }

    pub(super) fn monitor(&mut self) {
        if self.work.is_some() {
            return;
        }
        self.reset();
        let post = self.post();
        let job = self.job().clone();
        let data = self.data.clone();
        let apply = self.monitor_apply;
        let delay = Duration::from_secs(job.monitor.delay.into());
        let p = Arc::new(Progress::default());
        // Backpressure limits queued full plans when the UI is busy.
        let (tx, receiver) = mpsc::sync_channel(1);
        self.work = Some(Work {
            meter: Default::default(),
            live: true,
            progress: p.clone(),
            receiver,
            start: Instant::now(),
            syncing: false,
        });
        self.status = tr("正在启动监视").into();
        std::thread::spawn(move || {
            let result = (|| -> Result<()> {
                let mut monitor = Monitor::start(&job, &data, delay, &p)?;
                loop {
                    p.start_pass();
                    let at = monitor.pass_time();
                    let mut plan = engine::compare_at(job.clone(), &data, &p, at)?;
                    monitor.verify(&plan, &p)?;
                    let mut wrote = false;
                    let mut pending_after = Totals::calculate(&plan.rows);
                    let mut difference = apply && plan.stop_for_difference();
                    let has_work = pending_after.count > 0 || plan.new_roots().next().is_some();
                    if apply
                        && !difference
                        && (job.skip_conflicts || pending_after.conflicts == 0)
                        && has_work
                    {
                        tasks::apply(&plan, &p, true, &tx, &post)?;
                        if p.done.load(Relaxed) > 0 {
                            wrote = true;
                            monitor.settle(&p)?;
                            drop(plan);
                            plan = engine::compare_at(job.clone(), &data, &p, at)?;
                            monitor.verify(&plan, &p)?;
                            pending_after = Totals::calculate(&plan.rows);
                            difference = plan.stop_for_difference();
                        }
                    }
                    let stop =
                        apply && (difference || !job.skip_conflicts && pending_after.conflicts > 0);
                    if apply
                        && !stop
                        && (wrote || !has_work)
                        && pending_after.count == 0
                        && pending_after.conflicts == 0
                        && plan.scan_errors() == 0
                    {
                        plan.record_settled_history(&p)?;
                    }
                    let more_work = wrote && apply && !stop && pending_after.count > 0;
                    if tx
                        .send(Ok(Outcome::Results(Some((plan, pending_after)), None)))
                        .is_err()
                        || stop
                    {
                        return Ok(());
                    }
                    if !more_work {
                        monitor.wait(&p)?;
                    }
                }
            })();
            if let Err(e) = result {
                let _ = tx.send(Err(e));
            }
        });
    }
}
