use super::*;
use crate::external::{Item, Prepared, Sources, prepare_with_cache};
struct Pending {
    progress: Arc<Progress>,
    receiver: mpsc::Receiver<Result<Prepared>>,
}
impl Drop for Pending {
    fn drop(&mut self) {
        self.progress.cancel.store(true, Relaxed);
    }
}

#[derive(Default)]
pub(super) struct Dialog {
    items: Vec<Item>,
    sources: Sources,
    pending: Option<Pending>,
    selected: usize,
    draft: (String, String),
    imported: Vec<(String, String)>,
    confirmed: bool,
    write_back: bool,
}
impl Dialog {
    pub fn open(&mut self, ui: &mut Ui<'_>, items: Vec<Item>, sources: Sources) {
        *self = Self {
            items,
            sources,
            ..Default::default()
        };
        ui.open_dialog("external");
    }
    pub fn open_with_app(
        &mut self,
        ui: &mut Ui<'_>,
        items: Vec<Item>,
        sources: Sources,
        app_idx: usize,
        apps: &[(String, String)],
    ) {
        *self = Self {
            items,
            sources,
            ..Default::default()
        };
        self.choose(app_idx + 2, apps);
        ui.open_dialog("external");
    }
    fn choose(&mut self, index: usize, apps: &[(String, String)]) {
        self.write_back = false;
        self.selected = index;
        self.confirmed = false;
        self.draft = apps
            .iter()
            .chain(&self.imported)
            .nth(index.saturating_sub(2))
            .filter(|_| index >= 2)
            .cloned()
            .unwrap_or_else(|| (String::new(), "%local_paths%".into()));
    }
}

impl Desktop {
    pub(super) fn poll_editors(&mut self, ui: &mut Ui<'_>) {
        if std::mem::take(&mut self.editor_close_notice) {
            ui.toast(tr("仍有远程文件正在编辑，请先关闭编辑器待上传完成后再退出"));
        }
        let mut failures = Vec::new();
        let mut uploaded = false;
        self.editors.retain(|rx| {
            match rx.try_recv() {
                Ok(Ok(0)) => {
                    ui.toast(tr("文件内容未变化"));
                }
                Ok(Ok(count)) => {
                    uploaded = true;
                    ui.toast(tf("已上传 {0} 个修改后的文件（旧版本已保留）", &[&count]))
                        .success();
                }
                Ok(Err(e)) => failures.push(format!("{e:#}")),
                Err(mpsc::TryRecvError::Disconnected) => {
                    failures.push(tr("编辑器监视已中断").to_owned())
                }
                Err(mpsc::TryRecvError::Empty) => {
                    ui.request_repaint_after(Duration::from_millis(300));
                    return true;
                }
            }
            false
        });
        if uploaded || !failures.is_empty() {
            self.pending_plan_reset = true;
        }
        if self.pending_plan_reset && self.work.is_none() {
            // A failed edit may already have uploaded some files. Invalidate
            // pending confirmations before handling keyboard or mouse input.
            for key in [
                "confirm",
                "manual",
                "copy-to",
                "append-rules",
                "overview",
                "file-properties",
                "excluded",
                "external",
            ] {
                if ui.is_dialog_open(key) {
                    ui.close_dialog(key);
                }
            }
            self.reset();
        }
        if !failures.is_empty() {
            self.fail(ui, failures.join("\n"));
        }
    }
    pub(super) fn external_dialog(&mut self, ui: &mut Ui<'_>) {
        if !ui.is_dialog_open("external") {
            if !self.results.external.items.is_empty() || self.results.external.pending.is_some() {
                self.results.external = Default::default();
            }
            return;
        }
        let mut changed = false;
        ui.dialog("external").title(tr("打开方式")).children(|ui| {
            changed = self.draw_apps(ui);
        });
        if changed {
            self.changed();
        }
    }
    fn draw_apps(&mut self, ui: &mut Ui<'_>) -> bool {
        let mut changed = false;
        let dialog = &mut self.results.external;
        if let Some(pending) = &dialog.pending {
            match pending.receiver.try_recv() {
                Ok(result) => {
                    dialog.pending = None;
                    match result.and_then(|p| {
                        if dialog.write_back {
                            let (tx, rx) = mpsc::channel();
                            std::thread::Builder::new()
                                .name("remote-editor".into())
                                .spawn(move || {
                                    let _ = tx.send(p.edit());
                                })?;
                            self.editors.push(rx);
                            Ok(())
                        } else {
                            p.launch()
                        }
                    }) {
                        Ok(()) => ui.close_dialog("external"),
                        Err(e) => {
                            ui.toast(message_text(&format!("{e:#}"))).danger();
                        }
                    }
                }
                Err(mpsc::TryRecvError::Empty) => {
                    ui.text(tf(
                        "正在下载临时副本（{0}）",
                        &[&bytes(pending.progress.read.load(Relaxed))],
                    ));
                    if ui.button(tr("取消")).outline().clicked() {
                        dialog.pending = None;
                        ui.close_dialog("external");
                    }
                    ui.request_repaint_after(Duration::from_millis(60));
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    dialog.pending = None;
                    ui.toast(tr("下载已中断")).danger();
                }
            }
            return false;
        }
        let apps = &mut self.settings.external_apps;
        let Some(first) = dialog.items.first() else {
            return false;
        };
        let count = dialog.items.len();
        let path = path_text(&first[0]);
        ui.row().w_fill().gap(8).children(|ui| {
            let accent = ui.theme().accent;
            ui.icon(I::Layers).text_color(accent).size(16);
            ui.text(tf("已选 {0} 项", &[&count])).font_medium();
            ui.text(&path)
                .muted()
                .text_size(12)
                .truncate()
                .w_fill()
                .tooltip(&path);
        });
        if let Some(path) = ui.file_dialog_result("read-apps").and_then(|p| p.first()) {
            match crate::migration::external_apps(path) {
                Ok(entries) => {
                    if entries.is_empty() {
                        ui.toast(tr("暂无外部应用"));
                    } else {
                        dialog.imported = entries;
                        dialog.choose(apps.len() + 2, apps);
                    }
                }
                Err(e) => {
                    ui.toast(message_text(&format!("{e:#}"))).danger();
                }
            }
        }
        let mut index = dialog.selected;
        let mut options = vec![
            (0, tr("系统默认应用").to_owned()),
            (1, tr("新建自定义应用").to_owned()),
        ];
        options.extend(
            apps.iter()
                .enumerate()
                .map(|(i, (label, _))| (i + 2, label.clone())),
        );
        options.extend(
            dialog
                .imported
                .iter()
                .enumerate()
                .map(|(i, (label, _))| (apps.len() + 2 + i, tf("待核对  {0}", &[&label]))),
        );
        ui.row().w_fill().gap(8).children(|ui| {
            ui.select(&mut index, &options).w_fill();
            if ui
                .button(tr("导入"))
                .outline()
                .icon(I::Download)
                .tooltip(tr("读取 GlobalSettings.xml 中的外部应用"))
                .clicked()
            {
                ui.show_file_dialog(
                    "read-apps",
                    FileDialog::open_file()
                        .title(tr("选择 GlobalSettings.xml"))
                        .filter(tr("FreeFileSync 设置"), &["xml"]),
                );
            }
        });
        if index != dialog.selected {
            dialog.choose(index, apps);
        }
        let saved = (2..apps.len() + 2).contains(&index);
        if index != 0 {
            if let Some(path) = ui.file_dialog_result("application").and_then(|p| p.first()) {
                dialog.draft.1 = format!("\"{}\" %local_paths%", path.display());
                dialog.confirmed = false;
            }
            if dialog.draft.1.chars().count() > 48 {
                ui.text(&dialog.draft.1).text_size(12).muted().w_fill();
            }
            ui.text_input(&mut dialog.draft.0)
                .w_fill()
                .placeholder(tr("应用名称"));
            ui.row().w_fill().gap(6).children(|ui| {
                if ui
                    .text_input(&mut dialog.draft.1)
                    .w_fill()
                    .placeholder(tr("程序路径和参数"))
                    .changed()
                {
                    dialog.confirmed = false;
                }
                if icon_btn(ui, I::FolderOpen, "选择应用程序").clicked() {
                    ui.show_file_dialog(
                        "application",
                        FileDialog::open_file().title(tr("选择应用程序")),
                    );
                }
            });
            ui.text(tr(
                "变量：%local_path% / %local_path2% / %local_paths%（推荐，远程自动下载副本），%item_path% / %item_path2%（原始路径）",
            ))
            .w_fill()
            .muted()
            .text_size(13);
            ui.row().w_fill().gap(8).children(|ui| {
                if saved && ui.button(tr("移除应用")).ghost().clicked() {
                    let removed = index - 2;
                    apps.remove(removed);
                    if let Some(def) = self.settings.default_diff_app {
                        self.settings.default_diff_app = match def.cmp(&removed) {
                            std::cmp::Ordering::Equal => None,
                            std::cmp::Ordering::Greater => Some(def - 1),
                            std::cmp::Ordering::Less => Some(def),
                        };
                    }
                    dialog.choose(0, apps);
                    changed = true;
                } else if ui
                    .button(if saved {
                        tr("保存修改")
                    } else {
                        tr("保存应用")
                    })
                    .outline()
                    .disabled(dialog.draft.0.trim().is_empty() || dialog.draft.1.trim().is_empty())
                    .clicked()
                {
                    if saved {
                        apps[index - 2] = dialog.draft.clone();
                    } else {
                        if index >= apps.len() + 2 {
                            let imported_idx = index - (apps.len() + 2);
                            if imported_idx < dialog.imported.len() {
                                dialog.imported.remove(imported_idx);
                            }
                        }
                        apps.push(dialog.draft.clone());
                        dialog.selected = apps.len() + 1;
                    }
                    changed = true;
                    ui.toast(tr("已保存应用")).success();
                }
            });
        }
        line(ui);
        let custom = dialog.selected != 0;
        let remote = !dialog.sources.is_empty();
        let all_editable = remote
            && dialog
                .sources
                .values()
                .all(crate::engine::remote::Snapshot::editable);
        if !all_editable {
            dialog.write_back = false;
        }
        if remote {
            if custom {
                let mut changed_wb = false;
                ui.row().w_fill().disabled(!all_editable).children(|ui| {
                    if ui
                        .checkbox(
                            &mut dialog.write_back,
                            tr("编辑完成后自动上传修改（保留旧版本）"),
                        )
                        .changed()
                    {
                        changed_wb = true;
                    }
                });
                if !all_editable {
                    dialog.write_back = false;
                } else if changed_wb {
                    dialog.confirmed = false;
                }
            }
            let uses_local = dialog.draft.1.contains("%local_path");
            ui.text(if dialog.write_back {
                tr("请使用支持等待退出的编辑器（如 code --wait %local_paths%），关闭编辑器后自动回写。")
            } else if custom && !all_editable {
                tr("所选远程项目不可回写（如只读连接、目录、链接或在线文档），仅支持下载临时副本查看。")
            } else if custom && !uses_local {
                tr("当前命令未使用 %local_path% / %local_paths%，将直接传入原始远程地址而非临时文件。")
            } else {
                tr("远程文件将下载至临时副本打开，默认仅查看，退出时自动清理。")
            })
            .w_fill()
            .text_size(13);
        }
        let saved_app = (2..apps.len() + 2).contains(&dialog.selected);
        let confirm =
            count > 8 || remote || (custom && (!saved_app || self.settings.confirm.external));
        if confirm {
            ui.checkbox(
                &mut dialog.confirmed,
                if custom {
                    tr("确认启动该外部应用")
                } else {
                    tr("确认同时打开所选文件")
                },
            );
        }
        ui.row().w_fill().justify_end().gap(8).children(|ui| {
            if ui.button(tr("取消")).outline().clicked() {
                ui.close_dialog("external");
            }
            if ui
                .button(tf("打开 {0} 项", &[&count]))
                .icon(I::ExternalLink)
                .primary()
                .disabled(
                    (confirm && !dialog.confirmed) || (custom && dialog.draft.1.trim().is_empty()),
                )
                .clicked()
            {
                let command = custom.then(|| dialog.draft.1.clone());
                let items = dialog.items.clone();
                let sources = dialog.sources.clone();
                let progress = Arc::new(Progress::default());
                let (sender, receiver) = mpsc::channel();
                dialog.pending = Some(Pending {
                    progress: progress.clone(),
                    receiver,
                });
                let views = (!dialog.write_back).then(|| self.external_cache.clone());
                std::thread::spawn(move || {
                    let _ = sender.send(prepare_with_cache(
                        command.as_deref(),
                        &items,
                        sources,
                        progress,
                        views,
                    ));
                });
            }
        });
        changed
    }
}
