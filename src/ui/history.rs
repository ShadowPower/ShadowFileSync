use super::*;
use engine::versions::{self, Version};

#[derive(Default)]
pub(super) struct Browser {
    pending: Option<mpsc::Receiver<Result<Vec<Version>>>>,
    items: Vec<Version>,
    folder_choice: Option<(PathBuf, Vec<Version>)>,
    visible: Vec<usize>,
    selected: std::collections::HashSet<usize>,
    batch_filter: usize,
    batches: Vec<String>,
    query: String,
    error: String,
    legacy: bool,
    folder: String,
    replace: bool,
    side: usize,
    progress: Arc<Progress>,
    scanned: bool,
}
impl Browser {
    pub(super) fn set_archive(&mut self, phrase: String) {
        self.reset();
        self.folder = phrase;
    }
    fn reset(&mut self) {
        self.progress.cancel.store(true, Relaxed);
        self.pending = None;
        self.items.clear();
        self.folder_choice = None;
        self.visible.clear();
        self.selected.clear();
        self.batch_filter = 0;
        self.batches.clear();
        self.query.clear();
        self.error.clear();
        self.scanned = false;
    }
    fn load(&mut self, job: Job, pair: usize, data: PathBuf) {
        self.reset();
        let (tx, pending) = mpsc::channel();
        self.pending = Some(pending);
        self.progress = Arc::new(Progress::default());
        self.scanned = true;
        let p = self.progress.clone();
        let (legacy, side, folder, replace) =
            (self.legacy, self.side, self.folder.clone(), self.replace);
        std::thread::spawn(move || {
            let result = if legacy {
                versions::legacy_versions(&job, pair, &data, side, &folder, replace, &p)
            } else {
                versions::list_with_progress(&job, pair, &data, &p)
            };
            let _ = tx.send(result);
        });
    }
}
impl Desktop {
    pub(super) fn browse_versions(&mut self, ui: &mut Ui<'_>) {
        let job = self.job().clone();
        let pair = self.pair;
        self.history = Browser {
            folder: job.protection_for(pair).folder.clone(),
            replace: job.protection_for(pair).style == Style::Replace,
            side: usize::from(!job.pairs[pair].right.is_empty()),
            ..Default::default()
        };
        self.history.load(job, pair, self.data.clone());
        ui.open_dialog("versions")
    }

    fn version_source(&mut self, ui: &mut Ui<'_>) {
        let b = &mut self.history;
        let was = b.legacy;
        ui.segmented(&mut b.legacy)
            .w_fill()
            .aria_label(tr("存档来源"))
            .children(|group| {
                group.item(false, tr("任务版本")).icon(I::History);
                group.item(true, tr("FreeFileSync 存档")).icon(I::Archive);
            });
        if was != b.legacy {
            b.reset();
            if !b.legacy {
                self.history
                    .load(self.job().clone(), self.pair, self.data.clone());
                return;
            }
        }
        if !b.legacy {
            return;
        }
        if let Some(path) = ui
            .file_dialog_result("legacy-folder")
            .and_then(|p| p.first())
        {
            b.folder = path.display().to_string();
            b.reset();
        }
        ui.row().w_fill().gap(6).children(|ui| {
            if path_input(
                ui,
                &mut b.folder,
                tr("FreeFileSync 存档的本地路径或远程地址"),
            )
            .changed()
            {
                b.folder = engine::remote::redact(&b.folder).into_owned();
                b.reset();
            }
            if ui.button(tr("远程")).outline().clicked() {
                self.connection
                    .archive(ui, remote::Archive::Legacy, &b.folder);
            }
            if icon_btn(ui, I::FolderOpen, "选择存档目录").clicked() {
                ui.show_file_dialog(
                    "legacy-folder",
                    FileDialog::open_folder().title(tr("选择 FreeFileSync 存档目录")),
                );
            }
        });
        let old = (b.side, b.replace);
        let pair = &self.settings.jobs[self.settings.selected].job.pairs[self.pair];
        let target_empty = [&pair.left, &pair.right][b.side].trim().is_empty();
        let mut read = false;
        ui.row().w_fill().gap(8).children(|ui| {
            ui.select(
                &mut b.replace,
                &[(false, tr("时间戳文件或目录")), (true, tr("替换式存档"))],
            )
            .w_fill();
            ui.select(&mut b.side, &[(0, tr("恢复到左侧")), (1, tr("恢复到右侧"))])
                .w(143);
            read = ui
                .button(tr("读取"))
                .outline()
                .icon(I::Search)
                .disabled(b.folder.trim().is_empty() || target_empty)
                .clicked();
        });
        if old != (b.side, b.replace) {
            b.reset();
        }
        let side = b.side;
        let pair = &self.job().pairs[self.pair];
        let target = [&pair.left, &pair.right][side];
        let message = tf("恢复到  {0}", &[&path_label(target)]);
        ui.text(&message)
            .truncate()
            .w_fill()
            .text_size(13)
            .tooltip(&message);
        if read {
            self.history
                .load(self.job().clone(), self.pair, self.data.clone());
        }
    }
    pub(super) fn version_sheet(&mut self, ui: &mut Ui<'_>) {
        if !ui.is_dialog_open("versions") {
            if self.history.scanned {
                self.history.reset();
            }
            return;
        }
        let mut restore = None;
        sheet(ui, "versions", "历史版本", 570, |ui| {
            let t = ui.theme();
            let pair_count = self.job().pairs.len();
            ui.row().w_fill().gap(8).children(|ui| {
                ui.text(&self.job().name)
                    .font_semibold()
                    .w_fill()
                    .truncate();
                if pair_count > 1 {
                    let labels: Vec<(usize, String)> = (0..pair_count)
                        .map(|idx| (idx, tf("第 {0} 组", &[&(idx + 1)])))
                        .collect();
                    let options: Vec<(usize, &str)> =
                        labels.iter().map(|(i, s)| (*i, s.as_str())).collect();
                    let prev = self.pair;
                    ui.select(&mut self.pair, &options).w(120);
                    if self.pair != prev {
                        let job = self.job().clone();
                        let pair = self.pair;
                        self.history.reset();
                        self.history.folder = job.protection_for(pair).folder.clone();
                        self.history.replace = job.protection_for(pair).style == Style::Replace;
                        self.history.side = usize::from(!job.pairs[pair].right.is_empty());
                        if !self.history.legacy {
                            self.history.load(job, pair, self.data.clone());
                        }
                    }
                } else {
                    ui.text(tf("第 {0} 组", &[&(self.pair + 1)]))
                        .muted()
                        .text_size(13);
                }
            });
            self.version_source(ui);
            let b = &mut self.history;
            if let Some(rx) = &b.pending {
                match rx.try_recv() {
                    Ok(Ok(items)) => {
                        b.batches = items.iter().map(Version::time).collect();
                        b.batches.sort_unstable();
                        b.batches.dedup();
                        b.batches.reverse();
                        b.items = items;
                        b.visible = (0..b.items.len()).collect();
                    }
                    Ok(Err(e)) => b.error = format!("{e:#}"),
                    Err(mpsc::TryRecvError::Empty) => {
                        ui.text(tr("正在读取版本记录")).muted();
                        ui.request_repaint_after(Duration::from_millis(60));
                        return;
                    }
                    Err(_) => b.error = tr("读取版本失败").into(),
                }
                b.pending = None;
            }
            if let Some((parent, items)) = &b.folder_choice {
                let sample = &items[0];
                ui.text(tf(
                    "恢复{0}目录及子目录中的 {1} 项",
                    &[
                        &if sample.side == 0 {
                            tr("左侧")
                        } else {
                            tr("右侧")
                        },
                        &items.len(),
                    ],
                ))
                .font_semibold();
                ui.text(if parent.as_os_str().is_empty() {
                    tr("同步根目录").into()
                } else {
                    path_text(parent).into_owned()
                })
                .w_fill()
                .truncate();
                ui.text(tr(
                    "以下为该次存档中此目录的全部记录；同名文件将自动另存，不会覆盖现有文件。",
                ))
                .muted()
                .w_fill();
                ui.list(items.len()).row_height(34).fill().show(|ui, i| {
                    ui.text(items[i].name().display())
                        .w_fill()
                        .truncate()
                        .tooltip(items[i].name().display());
                });
                if ui.button(tr("确认恢复目录")).w_fill().clicked() {
                    restore = Some(items.clone());
                }
                if ui.button(tr("返回版本列表")).outline().w_fill().clicked() {
                    b.folder_choice = None;
                }
                return;
            }
            let mut refilter_versions = false;
            if ui
                .text_input(&mut b.query)
                .icon(I::Search)
                .placeholder(tr("搜索文件名或路径"))
                .clearable()
                .w_fill()
                .changed()
            {
                refilter_versions = true;
            }
            if b.batches.len() > 1 {
                let label = tf("全部时间点（{0}）", &[&b.batches.len()]);
                let options: Vec<_> = std::iter::once(label.as_str())
                    .chain(b.batches.iter().map(String::as_str))
                    .enumerate()
                    .collect();
                ui.row().w_fill().gap(8).children(|ui| {
                    ui.text(tr("按时间批次筛选")).muted().text_size(12);
                    if ui.select(&mut b.batch_filter, &options).w_fill().changed() {
                        refilter_versions = true;
                    }
                });
            }
            if refilter_versions {
                let q = b.query.trim().to_lowercase();
                let batch = b.batch_filter.checked_sub(1).map(|i| b.batches[i].as_str());
                b.visible = b
                    .items
                    .iter()
                    .enumerate()
                    .filter_map(|(i, v)| {
                        let name_ok =
                            q.is_empty() || v.name().to_string_lossy().to_lowercase().contains(&q);
                        let batch_ok = batch.is_none_or(|t| v.time() == t);
                        (name_ok && batch_ok).then_some(i)
                    })
                    .collect();
                b.selected.retain(|id| b.visible.binary_search(id).is_ok());
            }
            if !b.selected.is_empty() {
                ui.row()
                    .w_fill()
                    .p(8)
                    .gap(8)
                    .rounded(4)
                    .bg(t.accent.alpha(0.09))
                    .children(|ui| {
                        ui.text(tf("已勾选 {0} 项历史版本", &[&b.selected.len()]))
                            .text_size(13)
                            .font_medium();
                        ui.spacer();
                        if ui.button(tr("取消全选")).small().ghost().clicked() {
                            b.selected.clear();
                        }
                        if ui
                            .button(tf("批量恢复 ({0})", &[&b.selected.len()]))
                            .small()
                            .primary()
                            .clicked()
                        {
                            let mut ids: Vec<usize> = b.selected.iter().copied().collect();
                            ids.sort_unstable();
                            restore = Some(ids.into_iter().map(|i| b.items[i].clone()).collect());
                        }
                    });
            }
            if !b.error.is_empty() {
                ui.scroll().w_fill().h(72).pr(6).children(|ui| {
                    ui.text(message_text(&b.error))
                        .w_fill()
                        .text_color(t.danger)
                        .selectable();
                });
            }
            if !b.error.is_empty() {
                ui.spacer();
            } else if b.visible.is_empty() {
                ui.column().fill().center().gap(9).children(|ui| {
                    ui.icon(I::Archive).size(36).text_color(t.muted_foreground);
                    ui.text(if !b.scanned {
                        tr("尚未读取存档")
                    } else if b.query.is_empty() {
                        tr("暂无历史版本")
                    } else {
                        tr("没有匹配的版本")
                    })
                    .muted();
                });
            } else {
                ui.list(b.visible.len())
                    .row_height(65)
                    .fill()
                    .show(|ui, i| {
                        let idx = b.visible[i];
                        let item = &b.items[idx];
                        ui.column().fill().children(|ui| {
                            ui.row().w_fill().pr(8).gap(9).h(64).children(|ui| {
                                let mut checked = b.selected.contains(&idx);
                                if ui
                                    .checkbox(&mut checked, "")
                                    .aria_label(tr("勾选恢复此版本"))
                                    .changed()
                                {
                                    if checked {
                                        b.selected.insert(idx);
                                    } else {
                                        b.selected.remove(&idx);
                                    }
                                }
                                let left = item.side == 0;
                                ui.icon(if left { I::ArrowLeft } else { I::ArrowRight })
                                    .size(17)
                                    .text_color(if left { t.accent } else { green(t) });
                                ui.column().w_fill().gap(4).children(|ui| {
                                    ui.text(item.name().display())
                                        .w_fill()
                                        .truncate()
                                        .font_medium()
                                        .tooltip(item.name().display());
                                    ui.text(format!(
                                        "{}   {}   {}",
                                        if left { tr("左侧") } else { tr("右侧") },
                                        item.time(),
                                        item.kind()
                                            .map(str::to_owned)
                                            .unwrap_or_else(|| bytes(item.size()))
                                    ))
                                    .text_size(12)
                                    .muted();
                                });
                                if let Some(dir) = item.directory()
                                    && icon_btn(ui, I::FolderOpen, "打开存档文件夹").clicked()
                                    && let Err(e) = crate::safety::open_detached_clean(dir)
                                {
                                    ui.toast(error_text("无法打开目录：{0}", &e)).danger();
                                }
                                if ui.button(tr("所在目录")).small().outline().clicked() {
                                    b.folder_choice = Some((
                                        item.name()
                                            .parent()
                                            .unwrap_or_else(|| Path::new(""))
                                            .to_owned(),
                                        item.folder_group(&b.items),
                                    ));
                                }
                                if ui.button(tr("恢复")).small().outline().clicked() {
                                    restore = Some(vec![item.clone()]);
                                }
                            });
                            line(ui);
                        });
                    });
            }
            line(ui);
            let legacy = b.legacy;
            let will_recompare = !legacy
                && self
                    .job()
                    .pairs
                    .iter()
                    .all(|p| !p.left.trim().is_empty() && !p.right.trim().is_empty());
            ui.text(if will_recompare {
                tr("同名文件将自动另存副本，恢复完成后自动重新比较。")
            } else {
                tr("同名文件将自动另存副本，原存档保持不变。")
            })
            .muted()
            .text_size(13)
            .w_fill();
            if ui.button(tr("完成")).primary().w_fill().clicked() {
                ui.close_dialog("versions")
            }
        });
        if let Some(v) = restore {
            let recompare = !self.history.legacy
                && self
                    .job()
                    .pairs
                    .iter()
                    .all(|p| !p.left.trim().is_empty() && !p.right.trim().is_empty());
            ui.close_dialog("versions");
            self.launch(false, Some((v, recompare)));
        }
    }
}
