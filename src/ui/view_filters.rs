//! Categorize after manual changes. A hidden action is still scheduled.
use super::*;
use crate::engine::Row;

const NAMES: [&str; 15] = [
    "相同",
    "冲突",
    "临时排除",
    "仅左侧",
    "仅右侧",
    "左侧较新",
    "右侧较新",
    "内容或名称不同",
    "在左侧新建",
    "在右侧新建",
    "更新左侧",
    "更新右侧",
    "删除左侧",
    "删除右侧",
    "跳过",
];

impl ViewPrefs {
    pub(super) fn category(&self, actions: bool, row: &Row) -> usize {
        if row.omitted {
            return 2;
        }
        if row.action == Action::Conflict {
            return 1;
        }
        if row.diff == Diff::Equal {
            return 0;
        }
        if actions {
            if !row.active() {
                return 14;
            }
            match row.action {
                Action::ToLeft if row.sides[0].is_none() => 8,
                Action::ToRight if row.sides[1].is_none() => 9,
                Action::ToLeft => 10,
                Action::ToRight => 11,
                Action::DeleteLeft => 12,
                Action::DeleteRight => 13,
                Action::Skip => 14,
                Action::Conflict => 1,
            }
        } else {
            match row.diff {
                Diff::OnlyLeft => 3,
                Diff::OnlyRight => 4,
                Diff::NewLeft => 5,
                Diff::NewRight => 6,
                _ => 7,
            }
        }
    }
    pub(super) fn filtered(&self, actions: bool) -> bool {
        self.hidden[..3].contains(&true)
            || if actions {
                self.hidden[8..].contains(&true)
            } else {
                self.hidden[3..8].contains(&true)
            }
    }
}

impl Desktop {
    pub(super) fn view_options(&mut self, ui: &mut Ui<'_>) {
        let browse = self
            .plan
            .as_ref()
            .is_some_and(|plan| plan.job.browse_only());
        let mut save = false;
        let mut refresh = false;
        let v = &mut self.results;
        sheet(ui, "view-options", "结果显示", 476, |ui| {
            ui.text(if browse {
                tr("单侧浏览按项目类型筛选，不影响双栏比较布局。")
            } else {
                tr("仅控制列表显示；隐藏行中已勾选的项目仍会参与同步。")
            })
            .text_size(13)
            .muted()
            .w_fill();
            refresh |= ui
                .switch(&mut v.prefs.case_sensitive, tr("搜索区分大小写"))
                .changed();
            line(ui);
            ui.scroll().fill().pr(8).gap(9).children(|ui| {
                let mut icons = !v.prefs.hide_icons;
                ui.row().w_fill().children(|ui| {
                    ui.text(tr("比较表格")).font_semibold();
                    ui.spacer();
                    if ui.button(tr("重置布局")).small().ghost().clicked() {
                        v.prefs.columns = Default::default();
                        v.prefs.hide_icons = false;
                        v.prefs.sort = 0;
                        v.prefs.desc = false;
                        icons = true;
                        refresh = true;
                    }
                });
                if ui.checkbox(&mut icons, tr("显示文件图标")).changed() {
                    v.prefs.hide_icons = !icons;
                }
                for (side, label) in [tr("左侧"), tr("右侧")].into_iter().enumerate() {
                    ui.key(side, |ui| {
                        let col = &mut v.prefs.columns[side];
                        ui.row().w_fill().gap(11).children(|ui| {
                            ui.text(label).font_medium().text_size(13);
                            ui.spacer();
                            for (format, name) in [
                                (PathFormat::Item, tr("名称")),
                                (PathFormat::Relative, tr("相对路径")),
                                (PathFormat::Full, tr("完整路径")),
                            ] {
                                refresh |= ui.radio(&mut col.path, format, name).changed();
                            }
                        });
                        ui.row().w_fill().gap(8).children(|ui| {
                            for (title, on, width, min, max) in [
                                (
                                    tr("扩展名"),
                                    &mut col.extension,
                                    &mut col.extension_width,
                                    54,
                                    140,
                                ),
                                (tr("大小"), &mut col.size, &mut col.size_width, 62, 140),
                                (tr("修改时间"), &mut col.date, &mut col.date_width, 101, 200),
                            ] {
                                ui.column().w_fill().gap(4).children(|ui| {
                                    ui.checkbox(on, title);
                                    ui.number_input(width, min..=max).disabled(!*on).w_fill();
                                });
                            }
                        });
                    });
                }
                ui.text(tr("拖动表头可调整列顺序，拖拽分隔线可调宽（双击还原）。"))
                    .w_fill()
                    .muted()
                    .text_size(12);
                if browse {
                    return;
                }
                line(ui);
                ui.row().w_fill().children(|ui| {
                    ui.text(tr("显示项目")).font_semibold();
                    ui.spacer();
                    if ui.button(tr("全部显示")).small().ghost().clicked() {
                        v.prefs.hidden.fill(false);
                        refresh = true;
                    }
                });
                for (title, range) in [
                    (tr("两种视图"), 0..3),
                    (tr("差异视图"), 3..8),
                    (tr("操作视图"), 8..15),
                ] {
                    ui.text(title).text_size(12).muted();
                    for i in range {
                        let mut show = !v.prefs.hidden[i];
                        if ui.checkbox(&mut show, tr(NAMES[i])).changed() {
                            v.prefs.hidden[i] = !show;
                            refresh = true;
                        }
                    }
                    line(ui);
                }
            });
            ui.row().w_fill().gap(6).children(|ui| {
                if ui.button(tr("保存为任务默认")).outline().clicked() {
                    save = true;
                }
                ui.spacer();
                if ui.button(tr("仅本次生效")).primary().clicked() || save {
                    ui.close_dialog("view-options");
                }
            });
        });
        if refresh && let Some(plan) = &self.plan {
            v.refilter(plan);
        }
        if save {
            let prefs = ViewPrefs {
                actions: Some(v.actions),
                ..v.prefs
            };
            let scale = self.scale;
            let save_view = |job: &mut Job| {
                job.view = ViewPrefs {
                    columns: job.view.columns,
                    tree: job.view.tree,
                    ..prefs
                };
                job.save_columns(scale, prefs.columns);
                job.save_tree(scale, prefs.tree);
            };
            if let Some(plan) = &mut self.plan {
                save_view(&mut plan.job);
            }
            save_view(self.edit());
            self.changed();
            ui.toast(tr("已保存此任务的视图和搜索设置")).success();
        }
    }
}
