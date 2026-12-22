use super::*;

fn reason(text: &str) -> std::borrow::Cow<'_, str> {
    for prefix in ["左侧 ", "右侧 ", "排除规则   "] {
        if let Some(detail) = text.strip_prefix(prefix) {
            let detail = if detail == "CACHEDIR.TAG 缓存目录" {
                tr("CACHEDIR.TAG 缓存目录")
            } else {
                detail
            };
            return format!("{}{detail}", tr(prefix)).into();
        }
    }
    tr_str(text)
}

#[derive(Default)]
pub(in crate::ui) struct Exclusions {
    query: String,
    matches: Vec<usize>,
    chosen: std::collections::HashSet<usize>,
    eligible: usize,
}
impl Exclusions {
    pub(in crate::ui) fn rebuild(&mut self, plan: &Plan) {
        let q = self.query.trim().to_lowercase();
        let q_ascii = q.is_ascii();
        self.matches = plan
            .excluded
            .iter()
            .enumerate()
            .filter_map(|(i, item)| {
                (q.is_empty()
                    || super::contains_ignore_case(&item.path.to_string_lossy(), &q, q_ascii)
                    || super::contains_ignore_case(&reason(&item.reason), &q, q_ascii))
                .then_some(i)
            })
            .collect();
        self.eligible = self
            .matches
            .iter()
            .filter(|&&i| plan.excluded[i].can_include)
            .count();
    }
}
impl Desktop {
    pub(in crate::ui) fn excluded_sheet(&mut self, ui: &mut Ui<'_>) {
        if !ui.is_dialog_open("excluded") {
            self.exclusions = Default::default();
            return;
        }
        let mut configure = false;
        let mut include = None;
        sheet(ui, "excluded", "已排除的项目", 519, |ui| {
            let Some(plan) = &self.plan else { return };
            let state = &mut self.exclusions;
            if ui
                .text_input(&mut state.query)
                .placeholder(tr("搜索路径、忽略文件或规则"))
                .icon(I::Search)
                .clearable()
                .w_fill()
                .changed()
            {
                state.rebuild(plan);
            }
            let t = ui.theme();
            ui.text(tf(
                "共 {0} / {1} 项（整目录排除时仅显示目录）",
                &[&state.matches.len(), &plan.excluded.len()],
            ))
            .muted()
            .text_size(13)
            .w_fill();
            if state.eligible > 0 || !state.chosen.is_empty() {
                ui.text(tr("因大小或日期被排除的文件可勾选后临时纳入本次比较。"))
                    .w_fill()
                    .muted()
                    .text_size(13);
                ui.row().w_fill().gap(8).children(|ui| {
                    if ui
                        .button(tf("选择可纳入的 {0} 项", &[&state.eligible]))
                        .small()
                        .outline()
                        .disabled(state.eligible == 0)
                        .clicked()
                    {
                        state.chosen.extend(
                            state
                                .matches
                                .iter()
                                .copied()
                                .filter(|&i| plan.excluded[i].can_include),
                        );
                    }
                    if ui
                        .button(tr("清空"))
                        .ghost()
                        .small()
                        .disabled(state.chosen.is_empty())
                        .clicked()
                    {
                        state.chosen.clear();
                    }
                    ui.spacer();
                    if ui
                        .button(tf("纳入本次比较（{0}）", &[&state.chosen.len()]))
                        .small()
                        .primary()
                        .disabled(state.chosen.is_empty())
                        .clicked()
                    {
                        include = Some(std::mem::take(&mut state.chosen));
                        ui.close_dialog("excluded");
                    }
                });
            }
            ui.list(state.matches.len())
                .row_height(61)
                .fill()
                .show(|ui, i| {
                    let Some(item) = plan.excluded.get(state.matches[i]) else {
                        return;
                    };
                    ui.row()
                        .fill()
                        .px(7)
                        .gap(10)
                        .rounded(4)
                        .hover(|s| s.bg(t.muted))
                        .children(|ui| {
                            if item.can_include {
                                let id = state.matches[i];
                                let mut chosen = state.chosen.contains(&id);
                                if ui
                                    .checkbox(&mut chosen, "")
                                    .aria_label(tr("纳入本次比较"))
                                    .tooltip(tr("纳入本次比较"))
                                    .changed()
                                {
                                    if chosen {
                                        state.chosen.insert(id);
                                    } else {
                                        state.chosen.remove(&id);
                                    }
                                }
                            } else {
                                ui.icon(I::Filter).size(16).text_color(t.muted_foreground);
                            }
                            ui.column().w_fill().gap(4).children(|ui| {
                                let path = if item.path.as_os_str().is_empty() {
                                    tr("同步根目录").into()
                                } else {
                                    item.path.to_string_lossy()
                                };
                                ui.text(path.as_ref())
                                    .font_medium()
                                    .w_fill()
                                    .truncate()
                                    .tooltip(path.as_ref());
                                ui.text(tf(
                                    "第 {0} 组   {1}",
                                    &[&(item.pair + 1), &reason(&item.reason)],
                                ))
                                .text_size(12)
                                .muted()
                                .w_fill()
                                .truncate()
                                .tooltip(reason(&item.reason));
                            });
                            if icon_btn(ui, I::Copy, "复制路径").clicked() {
                                ui.copy_text(item.path.display());
                            }
                        });
                });
            line(ui);
            ui.row().w_fill().justify_end().gap(8).children(|ui| {
                if ui.button(tr("关闭")).outline().clicked() {
                    ui.close_dialog("excluded")
                }
                if ui.button(tr("编辑过滤规则")).primary().clicked() {
                    ui.close_dialog("excluded");
                    configure = true
                }
            });
        });
        if configure {
            self.options(ui, Page::Filters)
        } else if let Some(ids) = include
            && self.work.is_none()
            && let Some(mut plan) = self.plan.take()
        {
            let progress = Arc::new(Progress::default());
            let p = progress.clone();
            let (tx, receiver) = mpsc::channel();
            self.status = tf("正在比较额外选择的 {0} 项", &[&ids.len()]);
            self.work = Some(Work {
                meter: meter::Meter::default(),
                live: false,
                progress,
                receiver,
                start: Instant::now(),
                syncing: false,
            });
            std::thread::spawn(move || {
                let result = plan.include_filtered(&ids, &p);
                let _ = tx.send(Ok(Outcome::Included(plan, result)));
            });
        }
    }

    pub(in crate::ui) fn show_included(&mut self, plan: &Plan, ids: Vec<usize>) {
        let v = &mut self.results;
        v.scope = None;
        v.category = 0;
        v.category_mask = 0;
        v.query.clear();
        v.prefs.hidden.fill(false);
        v.refresh(plan);
        v.marked.extend(ids);
        v.jump = v.indices.iter().position(|i| v.marked.contains(i));
    }
}
