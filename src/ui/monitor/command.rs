use super::*;

impl Desktop {
    pub(in crate::ui) fn command_dialog(&mut self, ui: &mut Ui<'_>) {
        if !ui.is_dialog_open("watch-command") {
            self.command_watch.dir_pick = None;
            return;
        }
        sheet(
            ui,
            "watch-command",
            "目录变动触发命令（RealTimeSync）",
            550,
            |ui| {
                let t = ui.theme();
                let mut start = None;
                let editor = &mut self.command_watch;
                ui.row().gap(8).w_fill().children(|ui| {
                    ui.text(tr("监视目录")).font_semibold();
                    ui.spacer();
                    if ui
                        .button(tr("从 .ffs_batch 填充"))
                        .small()
                        .outline()
                        .clicked()
                    {
                        ui.show_file_dialog(
                            "read-batch-for-rts",
                            FileDialog::open_file()
                                .title(tr("选择要监视并运行的批处理任务"))
                                .filter("FreeFileSync Batch", &["ffs_batch", "ffs_gui", "json"]),
                        );
                    }
                    if ui.button(tr("读取 .ffs_real")).small().outline().clicked() {
                        ui.show_file_dialog(
                            "read-real",
                            FileDialog::open_file()
                                .title(tr("读取 RealTimeSync 配置"))
                                .filter("RealTimeSync", &["ffs_real"]),
                        );
                    }
                    if ui
                        .button(tr("添加目录"))
                        .small()
                        .icon(I::Plus)
                        .outline()
                        .clicked()
                    {
                        editor.options.directories.push(String::new());
                        editor.reviewed = false;
                    }
                });
                if let Some(path) = ui
                    .file_dialog_result("read-batch-for-rts")
                    .and_then(|v| v.first())
                {
                    editor.reviewed = false;
                    match Job::load(path) {
                        Ok(job) => {
                            let dirs: Vec<String> = job
                                .pairs
                                .iter()
                                .flat_map(|p| [&p.left, &p.right])
                                .filter(|s| !s.trim().is_empty() && !engine::remote::is_remote(s))
                                .cloned()
                                .collect();
                            if !dirs.is_empty() {
                                editor.options.directories = dirs;
                                editor.dir_pick = None;
                            }
                            let exe = std::env::current_exe()
                                .map(|p| p.display().to_string())
                                .unwrap_or_else(|_| "shadowfilesync".into());
                            let path_str = path.display().to_string();
                            editor.line =
                                format!("{} {} --apply", shell_quote(&exe), shell_quote(&path_str));
                        }
                        Err(e) => {
                            ui.toast(message_text(&format!("{e:#}"))).danger();
                        }
                    }
                }
                if let Some(path) = ui.file_dialog_result("read-real").and_then(|v| v.first()) {
                    editor.reviewed = false;
                    match crate::migration::realtime_command(path) {
                        Ok((options, line)) => {
                            editor.options = options;
                            editor.line = line;
                            editor.dir_pick = None;
                        }
                        Err(e) => {
                            ui.toast(message_text(&format!("{e:#}"))).danger();
                        }
                    }
                }
                if let Some((token, idx)) = editor.dir_pick {
                    let key = ("rts-folder", token);
                    if let Some(dir) = ui.file_dialog_result(key).and_then(|v| v.first()) {
                        editor.dir_pick = None;
                        if let Some(slot) = editor.options.directories.get_mut(idx) {
                            *slot = dir.display().to_string();
                            editor.reviewed = false;
                        }
                    } else if matches!(
                        ui.file_dialog_outcome(key),
                        Some(
                            cpui::FileDialogOutcome::Cancelled
                                | cpui::FileDialogOutcome::Unavailable
                        )
                    ) {
                        editor.dir_pick = None;
                    }
                }
                let mut remove = None;
                let mut pick = None;
                ui.scroll().fill().pr(6).gap(8).children(|ui| {
                    let single = editor.options.directories.len() == 1;
                    for (i, path) in editor.options.directories.iter_mut().enumerate() {
                        ui.row().w_fill().gap(5).children(|ui| {
                            if path_input(ui, path, tr("输入或选择本地目录")).changed() {
                                editor.reviewed = false;
                            }
                            if icon_btn(ui, I::FolderOpen, "选择目录").clicked() {
                                pick = Some(i);
                            }
                            if !single && icon_btn(ui, I::Minus, "移除目录").clicked() {
                                remove = Some(i);
                            }
                        });
                    }
                });
                if let Some(i) = pick {
                    editor.pick_gen += 1;
                    let token = editor.pick_gen;
                    editor.dir_pick = Some((token, i));
                    ui.show_file_dialog(
                        ("rts-folder", token),
                        FileDialog::open_folder().title(tr("选择监视目录")),
                    );
                }
                if let Some(i) = remove {
                    editor.options.directories.remove(i);
                    if let Some((_, idx)) = &mut editor.dir_pick {
                        if *idx == i {
                            editor.dir_pick = None;
                        } else if *idx > i {
                            *idx -= 1;
                        }
                    }
                    editor.reviewed = false;
                }
                ui.row().w_fill().children(|ui| {
                    ui.text(tr("变动后等待（秒）"));
                    ui.spacer();
                    if ui
                        .number_input(&mut editor.options.delay, 0..=2_000_000_000)
                        .w(148)
                        .changed()
                    {
                        editor.reviewed = false;
                    }
                });
                line(ui);
                ui.text(tr("系统命令")).font_semibold();
                let command_height = if ui.window_size().1 < 700. { 88 } else { 122 };
                if ui
                    .textarea(&mut editor.line)
                    .w_fill()
                    .h(command_height)
                    .changed()
                {
                    editor.reviewed = false;
                }
                ui.text(tr(
                    "支持环境变量 change_path（变动路径）与 change_action（操作类型）。",
                ))
                .muted()
                .text_size(13)
                .w_fill();
                ui.text(tr(
                    "启动及目录变动时将以当前用户权限运行以上命令，不会自动执行任务同步。",
                ))
                .text_color(orange(t))
                .w_fill();
                ui.checkbox(&mut editor.minimize, tr("启动后自动最小化到系统托盘"));
                ui.checkbox(&mut editor.reviewed, tr("已确认命令与监视目录无误"));
                let valid = !editor.line.trim().is_empty()
                    && !editor.options.directories.is_empty()
                    && editor
                        .options
                        .directories
                        .iter()
                        .all(|d| !d.trim().is_empty() && !engine::remote::is_remote(d));
                if let Some(path) = ui.file_dialog_result("save-real").and_then(|v| v.first()) {
                    match crate::migration::export::save_realtime(
                        &editor.options,
                        &editor.line,
                        path,
                    ) {
                        Ok(()) => {
                            ui.toast(tr("已保存 RealTimeSync 配置")).success();
                        }
                        Err(e) => {
                            ui.toast(message_text(&format!("{e:#}"))).danger();
                        }
                    }
                }
                ui.row().w_fill().gap(8).justify_end().children(|ui| {
                    if ui.button(tr("取消")).outline().clicked() {
                        ui.close_dialog("watch-command");
                    }
                    if ui
                        .button(tr("另存为 .ffs_real"))
                        .outline()
                        .disabled(!valid)
                        .clicked()
                    {
                        ui.show_file_dialog(
                            "save-real",
                            FileDialog::save_file()
                                .title(tr("另存为 RealTimeSync 配置"))
                                .file_name("monitor.ffs_real")
                                .filter("RealTimeSync", &["ffs_real"]),
                        );
                    }
                    if ui
                        .button(tr("启动命令监视"))
                        .primary()
                        .disabled(!valid || !editor.reviewed)
                        .clicked()
                    {
                        ui.close_dialog("watch-command");
                        start = Some(std::mem::take(editor));
                    }
                });
                if let Some(command) = start {
                    let minimize = command.minimize;
                    self.start_command_watch(command);
                    if minimize {
                        self.tray.request = true;
                        ui.waker().wake();
                    }
                }
            },
        );
    }

    fn start_command_watch(&mut self, command: CommandWatch) {
        if self.work.is_some() {
            return;
        }
        self.reset();
        self.monitor_apply = false;
        let data = self.data.clone();
        let p = Arc::new(Progress::default());
        let (tx, receiver) = mpsc::sync_channel(16);
        self.work = Some(Work {
            meter: Default::default(),
            live: true,
            progress: p.clone(),
            receiver,
            start: Instant::now(),
            syncing: false,
        });
        self.status = tr("正在监视目录并按变化运行命令").into();
        std::thread::spawn(move || {
            let result =
                Monitor::command_watch(command.options, &command.line, &data, &p, |error| {
                    let _ = tx.send(Ok(Outcome::CommandNotice(error)));
                });
            let _ = tx.send(Ok(Outcome::CommandStopped(result)));
        });
    }
}

fn shell_quote(text: &str) -> String {
    #[cfg(unix)]
    {
        let mut out = String::with_capacity(text.len() + 2);
        out.push('\'');
        for ch in text.chars() {
            if ch == '\'' {
                out.push_str("'\"'\"'");
            } else {
                out.push(ch);
            }
        }
        out.push('\'');
        out
    }
    #[cfg(not(unix))]
    {
        let escaped = text.replace('"', r#"\""#);
        format!("\"{escaped}\"")
    }
}
