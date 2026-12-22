use super::*;
use std::collections::HashSet;

#[derive(Default)]
pub(super) struct Dialog {
    request: engine::CopyTo,
    ids: Vec<usize>,
    initialize: bool,
    last_selected: String,
    counts: [Totals; 4],
    mixed_counts: [usize; 2],
}
impl Dialog {
    pub fn preferences(&self, disabled: bool) -> CopyPreferences {
        let mut prefs = CopyPreferences {
            relative: self.request.relative,
            overwrite: self.request.overwrite,
            destination: self.request.destination.clone(),
            last_selected: self.last_selected.clone(),
        };
        if disabled {
            prefs.clear_paths();
        }
        prefs
    }
    pub fn destination(&self) -> &str {
        &self.request.destination
    }
    pub(super) fn set_destination(&mut self, text: String) {
        self.request.destination = text;
    }
    fn count(&mut self, plan: &Plan) {
        self.mixed_counts = [0; 2];
        for &side in self.request.mixed.values() {
            self.mixed_counts[side] += 1;
        }
        self.counts = std::array::from_fn(|side| {
            plan.copy_totals(
                &self.ids,
                &engine::CopyTo {
                    side,
                    ..self.request.clone()
                },
            )
        });
    }
    pub fn open(
        &mut self,
        ui: &mut Ui<'_>,
        plan: &Plan,
        marked: &HashSet<usize>,
        choices: &std::collections::HashMap<usize, usize>,
        preferred: usize,
    ) {
        self.request.side = preferred;
        self.ids = plan.copy_selection(marked);
        self.request.allowed = plan.selected_sides(&self.ids, marked).into();
        self.request.mixed = plan
            .selected_sources(&self.ids, marked, choices, preferred)
            .into();
        self.initialize = true;
        self.count(plan);
        self.request.side = match self.mixed_counts {
            [0, 0] => preferred,
            [_, 0] => 0,
            [0, _] => 1,
            _ => engine::CopyTo::MIXED,
        };
        ui.open_dialog("copy-to");
    }
}

impl Desktop {
    pub(super) fn copy_to_dialog(&mut self, ui: &mut Ui<'_>) {
        if !ui.is_dialog_open("copy-to") {
            let dialog = &mut self.results.copy_to;
            if !dialog.ids.is_empty()
                || !dialog.request.allowed.is_empty()
                || !dialog.request.mixed.is_empty()
            {
                dialog.ids = Vec::new();
                dialog.request.allowed = Default::default();
                dialog.request.mixed = Default::default();
            }
            return;
        }
        let mut copy = None;
        ui.dialog("copy-to")
            .title(tr("复制到其他文件夹"))
            .children(|ui| {
                if self.plan.is_none() {
                    return;
                }
                let dialog = &mut self.results.copy_to;
                if std::mem::take(&mut dialog.initialize) {
                    let prefs = &self.settings.copy_to;
                    dialog.request.relative = prefs.relative;
                    dialog.request.overwrite = prefs.overwrite;
                    if self.settings.disable_history {
                        dialog.request.destination.clear();
                        dialog.last_selected.clear();
                    } else {
                        dialog.request.destination.clone_from(&prefs.destination);
                        dialog.last_selected.clone_from(&prefs.last_selected);
                    }
                }
                let t = ui.theme();
                ui.segmented(&mut dialog.request.side)
                    .w_fill()
                    .aria_label(tr("复制来源"))
                    .children(|group| {
                        group
                            .item(engine::CopyTo::MIXED, tr("按所选侧"))
                            .icon(I::Layers);
                        group.item(0, tr("仅左侧")).icon(I::ArrowLeft);
                        group.item(1, tr("仅右侧")).icon(I::ArrowRight);
                        group.item(engine::CopyTo::BOTH, tr("两侧分存"));
                    });
                let totals = dialog.counts[dialog.request.side];
                let [l, r] = match dialog.request.side {
                    0 => [totals.count, 0],
                    1 => [0, totals.count],
                    engine::CopyTo::BOTH => [dialog.counts[0].count, dialog.counts[1].count],
                    _ => dialog.mixed_counts,
                };
                ui.row()
                    .w_fill()
                    .p(12)
                    .rounded(4)
                    .bg(t.muted)
                    .gap(7)
                    .children(|ui| {
                        for (label, n, color) in
                            [(tr("左侧"), l, t.accent), (tr("右侧"), r, green(t))]
                        {
                            ui.icon(I::Folder).size(16).text_color(color);
                            ui.text(tf("{0}  {1} 项", &[&label, &n])).text_size(13);
                            ui.spacer();
                        }
                        ui.text(bytes(totals.bytes)).font_semibold();
                    });
                ui.text(match dialog.request.side {
                    engine::CopyTo::BOTH => tr("分别存入目标文件夹的 Left 与 Right 子目录"),
                    0 => tr("仅复制所选项中左侧存在的文件和目录"),
                    1 => tr("仅复制所选项中右侧存在的文件和目录"),
                    _ => tr("按你点选的左右侧复制；仅单侧存在时自动选取"),
                })
                .muted()
                .w_fill()
                .text_size(13);
                if let Some(path) = ui
                    .file_dialog_result("copy-destination")
                    .and_then(|v| v.first())
                {
                    dialog.request.destination = path.display().to_string();
                    dialog.last_selected.clone_from(&dialog.request.destination);
                }
                ui.row().gap(6).w_fill().children(|ui| {
                    path_input(
                        ui,
                        &mut dialog.request.destination,
                        tr("输入或选择目标文件夹路径"),
                    );
                    if let std::borrow::Cow::Owned(clean) =
                        engine::remote::redact(&dialog.request.destination)
                    {
                        dialog.request.destination = clean;
                        ui.toast(tr("出于安全考虑已移除路径中的密码，请在「远程」面板中输入"));
                    }
                    workspace::recent_folders(
                        ui,
                        &mut dialog.request.destination,
                        &self.settings.folders.0[2],
                    );
                    if ui.button(tr("远程")).outline().clicked() {
                        self.connection
                            .copy_destination(ui, &dialog.request.destination);
                    }
                    if ui
                        .button(tr("浏览"))
                        .icon(I::FolderOpen)
                        .outline()
                        .clicked()
                    {
                        let mut picker = FileDialog::open_folder().title(tr("选择复制目标"));
                        if Path::new(&dialog.last_selected).is_absolute() {
                            picker = picker.directory(&dialog.last_selected);
                        }
                        ui.show_file_dialog("copy-destination", picker);
                    }
                });
                ui.checkbox(&mut dialog.request.relative, tr("保留相对目录结构"));
                ui.checkbox(
                    &mut dialog.request.overwrite,
                    tr("允许替换目标中的同名文件"),
                );
                if dialog.request.overwrite {
                    ui.text(tr("将直接覆盖目标中的同名文件，操作无法撤销。"))
                        .text_color(t.danger)
                        .text_size(13)
                        .w_fill();
                } else {
                    ui.text(tr("目标存在同名文件时自动中止，防止误覆盖。"))
                        .muted()
                        .text_size(13)
                        .w_fill();
                }
                line(ui);
                ui.row().w_fill().justify_end().gap(8).children(|ui| {
                    if ui.button(tr("取消")).outline().clicked() {
                        ui.close_dialog("copy-to");
                    }
                    if ui
                        .button(tf("复制 {0} 项", &[&totals.count]))
                        .primary()
                        .disabled(totals.count == 0 || dialog.request.destination.trim().is_empty())
                        .clicked()
                    {
                        if engine::remote::is_remote(&dialog.request.destination)
                            && let Ok(addr) =
                                engine::remote::Address::parse(&dialog.request.destination)
                            && addr.needs_password()
                        {
                            self.connection
                                .copy_destination(ui, &dialog.request.destination);
                            return;
                        }
                        copy = Some((
                            dialog.request.clone(),
                            std::mem::take(&mut dialog.ids),
                            totals,
                        ));
                        ui.close_dialog("copy-to");
                    }
                });
            });
        if let Some((request, ids, totals)) = copy {
            self.launch_copy(request, ids, totals);
        }
    }

    fn launch_copy(&mut self, request: engine::CopyTo, ids: Vec<usize>, totals: Totals) {
        if self.work.is_some() {
            return;
        }
        let Some(plan) = self.plan.take() else {
            return;
        };
        let progress = Arc::new(Progress::default());
        let p = progress.clone();
        let (tx, receiver) = mpsc::channel();
        self.status = tr("正在复制所选文件").into();
        self.results.totals = totals;
        self.work = Some(Work {
            meter: Default::default(),
            live: false,
            progress,
            receiver,
            start: Instant::now(),
            syncing: false,
        });
        std::thread::spawn(move || {
            let (result, refresh) = plan.copy_selected(&ids, &request, &p);
            if refresh && p.cancel.load(Relaxed) {
                let _ = tx.send(Err(anyhow::anyhow!(tr(
                    "复制已取消，请重新比较以查看当前文件状态"
                ))));
            } else if refresh {
                drop((ids, request));
                let scanned = match plan.recompare(&p) {
                    Ok(mut fresh) => {
                        for row in &mut fresh.rows {
                            row.selected = false;
                        }
                        Ok(Outcome::Copied(fresh, result, true))
                    }
                    Err(error) => {
                        let done = p.done.load(Relaxed);
                        let detail = result.err().map(|e| format!("\n{e:#}")).unwrap_or_default();
                        Err(anyhow::anyhow!(tf(
                            "复制已完成 {0} 项{1}\n重新比较失败：{2}",
                            &[&done, &detail, &format_args!("{:#}", error)]
                        )))
                    }
                };
                let _ = tx.send(scanned);
            } else {
                let _ = tx.send(Ok(Outcome::Copied(plan, result, false)));
            }
        });
    }
}
