use super::*;
use engine::{EditMode, EditRequest, Edits};

#[derive(Default)]
pub(super) struct Editor {
    ids: Vec<usize>,
    request: EditRequest,
    preview: Option<Edits>,
    pub(super) auto_submit: Option<Edits>,
    error: String,
    acknowledged: bool,
    through_link: bool,
    focus: bool,
}

fn build_edit_request(
    plan: &Plan,
    ids: &[usize],
    mode: EditMode,
    preferred: usize,
    choices: &std::collections::HashMap<usize, usize>,
) -> Option<EditRequest> {
    let template = ids.len() > 1;
    let mut request = EditRequest {
        mode,
        first: 1,
        template,
        ..Default::default()
    };
    let mut used = [false; 2];
    let mut first_eligible = None;
    for &id in ids {
        let row = &plan.rows[id];
        if row.omitted || row.diff == Diff::Ambiguous {
            continue;
        }
        let clicked = choices.get(&id).copied().unwrap_or(preferred);
        let actual = if row.sides[clicked].is_some() {
            clicked
        } else {
            1 - clicked
        };
        first_eligible.get_or_insert((id, actual));
        used[actual] = true;
        request.mixed.insert(id, actual);
    }
    let (first_id, first_side) = first_eligible?;
    if used == [true, true] {
        request.sides = EditRequest::MIXED;
    } else {
        request.sides = used;
        request.mixed.clear();
    }
    if template && mode == EditMode::Rename {
        request.pattern = plan.rename_pattern(ids, &request);
    } else {
        request.pattern = plan.rows[first_id]
            .path(first_side)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
    }
    Some(request)
}

impl Editor {
    fn is_safe_quick_recycle(&self, confirm_delete: bool) -> bool {
        !confirm_delete
            && self.request.mode == EditMode::Recycle
            && !self.through_link
            && self.request.sides != [true, true]
            && self.request.sides != EditRequest::MIXED
            && self.preview.as_ref().is_some_and(|e| !e.items.is_empty())
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn open(
        &mut self,
        ui: &mut Ui<'_>,
        plan: &Plan,
        ids: Vec<usize>,
        mode: EditMode,
        preferred: usize,
        choices: &std::collections::HashMap<usize, usize>,
        confirm_delete: bool,
    ) {
        let Some(request) = build_edit_request(plan, &ids, mode, preferred, choices) else {
            ui.toast(tr("所选行已临时排除或存在名称冲突"));
            return;
        };
        *self = Self {
            request,
            ids,
            focus: mode == EditMode::Rename,
            ..Default::default()
        };
        self.refresh(plan);
        if self.is_safe_quick_recycle(confirm_delete) {
            self.auto_submit = self.preview.take();
        } else {
            ui.open_dialog("manual");
        }
    }

    fn refresh(&mut self, plan: &Plan) {
        self.preview = None;
        self.through_link = false;
        self.error.clear();
        match plan.preview_edits(&self.ids, &self.request) {
            Ok(edits) => {
                self.through_link = edits.items.iter().any(|item| {
                    let row = &plan.rows[item.id];
                    row.follows_links() && row.link_ancestor(item.side).is_some()
                });
                self.preview = Some(edits);
            }
            Err(e) => self.error = e.to_string(),
        }
    }
}

impl Desktop {
    pub(super) fn manual_dialog(&mut self, ui: &mut Ui<'_>) {
        let mut submit = self.results.editor.auto_submit.take();
        let editor = &mut self.results.editor;
        if submit.is_none() && !ui.is_dialog_open("manual") {
            if !editor.ids.is_empty() {
                *editor = Default::default();
            }
            return;
        }
        let rename = editor.request.mode == EditMode::Rename;
        sheet(
            ui,
            "manual",
            if rename {
                "重命名所选项目"
            } else {
                "删除所选项目"
            },
            532,
            |ui| {
                let Some(plan) = &self.plan else { return };
                let t = ui.theme();
                let mut changed = false;
                let previous = editor.request.sides;
                ui.row().w_fill().gap(16).children(|ui| {
                    ui.text(tr("操作范围")).muted().text_size(13);
                    if !editor.request.mixed.is_empty() {
                        changed |= ui
                            .radio(
                                &mut editor.request.sides,
                                EditRequest::MIXED,
                                tr("按所选侧"),
                            )
                            .changed();
                    }
                    for (choice, title) in [
                        ([true, false], tr("左侧")),
                        ([false, true], tr("右侧")),
                        ([true, true], tr("两侧")),
                    ] {
                        changed |= ui.radio(&mut editor.request.sides, choice, title).changed();
                    }
                });
                if rename {
                    if changed && editor.request.template && editor.ids.len() > 1 {
                        let current = editor.request.sides;
                        editor.request.sides = previous;
                        let original = plan.rename_pattern(&editor.ids, &editor.request);
                        editor.request.sides = current;
                        if editor.request.pattern == original {
                            editor.request.pattern =
                                plan.rename_pattern(&editor.ids, &editor.request);
                        }
                    }
                    let field = ui
                        .text_input(&mut editor.request.pattern)
                        .w_fill()
                        .clearable()
                        .placeholder(tr("输入新名称"))
                        .response();
                    changed |= field.changed();
                    if std::mem::take(&mut editor.focus) {
                        ui.focus(&field);
                    }
                    ui.row().w_fill().gap(6).children(|ui| {
                        changed |= ui
                            .checkbox(&mut editor.request.template, tr("使用模板"))
                            .changed();
                        if editor.request.template {
                            ui.spacer();
                            ui.text(tr("起始序号")).muted().text_size(13);
                            changed |= ui
                                .number_input(&mut editor.request.first, 0..=999999999)
                                .w(135)
                                .changed();
                        }
                    });
                    if editor.request.template {
                        ui.text(tr(
                            "❶…❿ 差异段　{name} 原名　{stem} 主名　{ext} 扩展名　{nnn} 序号",
                        ))
                        .text_size(13)
                        .muted()
                        .w_fill();
                    }
                } else {
                    ui.row().w_fill().gap(16).children(|ui| {
                        changed |= ui
                            .radio(
                                &mut editor.request.mode,
                                EditMode::Recycle,
                                tr("移至回收站"),
                            )
                            .changed();
                        changed |= ui
                            .radio(&mut editor.request.mode, EditMode::Remove, tr("永久删除"))
                            .changed();
                    });
                }
                if changed {
                    editor.refresh(plan);
                    editor.acknowledged = false;
                }
                let count = editor.preview.as_ref().map_or(0, |e| e.items.len());
                line(ui);
                ui.row().w_fill().children(|ui| {
                    ui.text(tf("操作预览   {0} 项", &[&count])).font_semibold();
                    ui.spacer();
                    if !rename && let Some(edits) = &editor.preview {
                        ui.text(bytes(edits.bytes)).muted();
                    }
                });
                if let Some(edits) = &editor.preview {
                    ui.list(count)
                        .row_height(if rename { 55 } else { 36 })
                        .fill()
                        .show(|ui, i| {
                            let item = &edits.items[i];
                            let row = &plan.rows[item.id];
                            let path = plan.edit_path(item);
                            ui.row().fill().gap(8).children(|ui| {
                                let side = if item.side == 0 { tr("左") } else { tr("右") };
                                ui.text(tf("第 {0} 组  {1}", &[&(row.pair + 1), &side]))
                                    .text_color(t.accent)
                                    .text_size(12);
                                ui.column().w_fill().gap(2).children(|ui| {
                                    let actual = row.link_ancestor(item.side).is_some();
                                    ui.text(path_text(if actual {
                                        path.as_path()
                                    } else {
                                        row.path(item.side)
                                    }))
                                    .text_size(13)
                                    .truncate()
                                    .w_fill()
                                    .tooltip(path_text(&path));
                                    if let Some(name) = &item.name {
                                        ui.text(format!("→  {name}"))
                                            .font_medium()
                                            .text_size(13)
                                            .text_color(green(t))
                                            .truncate()
                                            .w_fill()
                                            .tooltip(name);
                                    }
                                });
                            });
                        });
                } else {
                    ui.scroll().fill().pr(8).children(|ui| {
                        ui.text(message_text(&editor.error))
                            .text_color(t.danger)
                            .w_fill()
                            .selectable();
                    });
                }
                line(ui);
                let permanent = editor.request.mode == EditMode::Remove;
                ui.text(if rename {
                    tr("改名将立即生效，完成后自动重新比较。")
                } else if permanent {
                    tr("所选项目将被永久删除，无法恢复。")
                } else {
                    tr("移至系统回收站；若目录包含未列出子项将自动中止。")
                })
                .text_color(if permanent {
                    t.danger
                } else {
                    t.muted_foreground
                })
                .w_fill()
                .text_size(13);
                if editor.through_link {
                    ui.text(tr(
                        "部分项目位于符号链接目录内，操作将直接作用于目标原文件。",
                    ))
                    .text_color(orange(t))
                    .w_fill()
                    .text_size(13);
                }
                let acknowledge = editor.through_link
                    || permanent
                    || editor.request.sides == [true, true]
                    || editor.request.sides == EditRequest::MIXED;
                if acknowledge {
                    ui.checkbox(&mut editor.acknowledged, tr("已确认以上操作清单"));
                }
                ui.row().w_fill().justify_end().gap(8).children(|ui| {
                    if ui.button(tr("取消")).outline().clicked() {
                        ui.close_dialog("manual");
                    }
                    if ui
                        .button(tf(
                            "{0} {1} 项",
                            &[&tr(editor.request.mode.label()), &count],
                        ))
                        .disabled(count == 0 || acknowledge && !editor.acknowledged)
                        .when(rename, |b| b.primary())
                        .when(!rename, |b| b.danger())
                        .clicked()
                    {
                        submit = editor.preview.take();
                        ui.close_dialog("manual");
                    }
                });
            },
        );
        if let Some(edits) = submit {
            self.launch_edits(edits);
        }
    }

    fn launch_edits(&mut self, edits: Edits) {
        if self.work.is_some() {
            return;
        }
        let Some(plan) = self.plan.take() else {
            return;
        };
        let progress = Arc::new(Progress::default());
        progress.enable_questions();
        let p = progress.clone();
        let (tx, receiver) = mpsc::channel();
        let count = edits.items.len();
        let label = tr(edits.mode.label());
        self.status = tf("正在{0}", &[&label]);
        self.results.release_plan_memory();
        self.results.totals = Totals {
            count,
            ..Default::default()
        };
        self.work = Some(Work {
            meter: Default::default(),
            live: false,
            progress,
            receiver,
            start: Instant::now(),
            syncing: false,
        });
        std::thread::spawn(move || {
            let outcome = plan.apply_edits(&edits, &p);
            let done = p.done.load(Relaxed);
            if p.cancel.load(Relaxed) {
                let _ = tx.send(Err(anyhow::anyhow!(tr("操作已取消"))));
                return;
            }
            drop(edits);
            let result = match plan.recompare(&p) {
                Ok(mut current) => {
                    for row in &mut current.rows {
                        row.selected = false;
                    }
                    Ok(Outcome::Edited(current, label, done, outcome))
                }
                Err(error) => {
                    let detail = outcome
                        .err()
                        .map(|e| format!("\n{e:#}"))
                        .unwrap_or_default();
                    Err(anyhow::anyhow!(tf(
                        "{0}已完成 {1} 项{2}\n重新比较失败：{3}",
                        &[&label, &done, &detail, &format_args!("{:#}", error)]
                    )))
                }
            };
            let _ = tx.send(result);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn sample_plan() -> (tempfile::TempDir, Plan) {
        let tmp = tempfile::tempdir().unwrap();
        let left = tmp.path().join("left");
        let right = tmp.path().join("right");
        fs::create_dir_all(&left).unwrap();
        fs::create_dir_all(&right).unwrap();
        fs::write(left.join("alpha.txt"), "left-alpha").unwrap();
        fs::write(right.join("alpha.txt"), "right-alpha-longer").unwrap();
        fs::write(left.join("beta.txt"), "left-beta").unwrap();
        fs::write(right.join("beta.txt"), "right-beta-longer").unwrap();
        let mut job = Job {
            mode: Mode::Mirror,
            detect_moves: false,
            ..Default::default()
        };
        job.pairs[0].left = left.display().to_string();
        job.pairs[0].right = right.display().to_string();
        let plan = engine::compare(job, &tmp.path().join("state"), &Progress::default()).unwrap();
        assert_eq!(plan.rows.len(), 2);
        (tmp, plan)
    }

    #[test]
    fn mixed_side_recycle_and_remove_set_mixed_and_block_quick_recycle() {
        let (_tmp, plan) = sample_plan();
        let ids = vec![0, 1];
        let choices = HashMap::from([(0, 0), (1, 1)]);

        for mode in [EditMode::Recycle, EditMode::Remove] {
            let req = build_edit_request(&plan, &ids, mode, 0, &choices).unwrap();
            assert_eq!(req.sides, EditRequest::MIXED);
            assert_eq!(req.mixed, choices);

            let mut editor = Editor {
                request: req,
                ids: ids.clone(),
                ..Default::default()
            };
            editor.refresh(&plan);
            let preview = editor.preview.as_ref().unwrap();
            assert_eq!(preview.items.len(), 2);
            assert_eq!(preview.items[0].id, 0);
            assert_eq!(preview.items[0].side, 0);
            assert_eq!(preview.items[1].id, 1);
            assert_eq!(preview.items[1].side, 1);
            assert!(!editor.is_safe_quick_recycle(false));
        }
    }

    #[test]
    fn single_row_recycle_respects_chosen_side_over_stale_preferred() {
        let (_tmp, plan) = sample_plan();
        let ids = vec![0];
        let choices = HashMap::from([(0, 1)]);

        let req = build_edit_request(&plan, &ids, EditMode::Recycle, 0, &choices).unwrap();
        assert_eq!(req.sides, [false, true]);
        assert!(req.mixed.is_empty());

        let mut editor = Editor {
            request: req,
            ids,
            ..Default::default()
        };
        editor.refresh(&plan);
        let preview = editor.preview.as_ref().unwrap();
        assert_eq!(preview.items.len(), 1);
        assert_eq!(preview.items[0].id, 0);
        assert_eq!(preview.items[0].side, 1);
        assert!(editor.is_safe_quick_recycle(false));
        assert!(!editor.is_safe_quick_recycle(true));
    }

    #[test]
    fn rename_preserves_single_and_multi_row_patterns_with_chosen_sides() {
        let (_tmp, plan) = sample_plan();
        let single_choices = HashMap::from([(0, 1)]);
        let single = build_edit_request(&plan, &[0], EditMode::Rename, 0, &single_choices).unwrap();
        assert_eq!(single.sides, [false, true]);
        assert!(single.mixed.is_empty());
        assert_eq!(single.pattern, "alpha.txt");

        let multi_choices = HashMap::from([(0, 0), (1, 1)]);
        let multi =
            build_edit_request(&plan, &[0, 1], EditMode::Rename, 0, &multi_choices).unwrap();
        assert_eq!(multi.sides, EditRequest::MIXED);
        assert_eq!(multi.mixed, multi_choices);
        assert_eq!(multi.pattern, plan.rename_pattern(&[0, 1], &multi));
    }
}
