mod tree;

use super::*;
pub(super) use tree::Scope;
use tree::{Node, Tree};

#[derive(Default)]
pub(super) struct Overview {
    tree: Tree,
    cursor: Option<usize>,
    drag: Option<(usize, f32, [u16; 3])>,
}

struct ByteSize(u64);
impl std::fmt::Display for ByteSize {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let n = self.0;
        let mut size = n as f64;
        for unit in ["B", "KB", "MB", "GB", "TB"] {
            if size < 1024. || unit == "TB" {
                return if unit == "B" {
                    write!(f, "{n} B")
                } else {
                    write!(f, "{size:.1} {unit}")
                };
            }
            size /= 1024.;
        }
        unreachable!()
    }
}

const WIDTHS: [u16; 3] = [62, 95, 86];
impl TreePrefs {
    fn sizes(self) -> [u16; 3] {
        let [a, b, c] = self.widths.unwrap_or(WIDTHS);
        [a.clamp(52, 86), b.clamp(80, 116), c.clamp(78, 112)]
    }
}

impl Desktop {
    pub(super) fn docked_tree(&mut self, ui: &mut Ui<'_>) {
        let Some(plan) = &mut self.plan else { return };
        let v = &mut self.results;
        let old = v.prefs.tree;
        let mut tree = v.dock.take().unwrap_or_else(|| v.build_tree(plan));
        let mut apply = false;
        let t = ui.theme();
        ui.column()
            .w(380)
            .h_fill()
            .gap(6)
            .p(8)
            .bg(t.background)
            .children(|ui| {
                ui.row().w_fill().gap(5).children(|ui| {
                    ui.icon(I::ListTree).size(16).text_color(t.accent);
                    ui.text(tr("目录概览")).font_semibold();
                    ui.spacer();
                    if ui.button(tr("清空")).small().ghost().clicked() {
                        for node in &mut tree.tree.nodes {
                            node.checked = false;
                        }
                        tree.tree.count = 0;
                        apply = true;
                    }
                    if ui.button(tr("取消固定")).small().outline().clicked() {
                        v.prefs.tree.docked = false;
                    }
                });
                tree.controls(ui, &mut v.prefs.tree, true);
                let (picked, _) = tree.list(ui, plan, v.prefs.tree, true);
                apply |= picked;
            });
        if apply {
            v.scope = tree.tree.scope();
            if let Some(pair) = v.scope.as_ref().and_then(Scope::pair) {
                self.pair = pair;
            }
            v.refilter(plan);
        }
        if v.prefs.tree.docked {
            v.dock = Some(tree);
        }
        let prefs = v.prefs.tree;
        if old != prefs {
            let scale = self.scale;
            plan.job.save_tree(scale, prefs);
            self.edit().save_tree(scale, prefs);
            self.changed();
        }
    }

    pub(super) fn overview_sheet(&mut self, ui: &mut Ui<'_>) {
        let accent = ui.theme().accent;
        let mut applied = false;
        let mut rendered = false;
        let v = &mut self.results;
        let previous = v.prefs.tree;
        sheet(ui, "overview", "目录概览", 610, |ui| {
            let Some(plan) = &self.plan else { return };
            rendered = true;
            let tree = &mut v.overview;
            if tree.tree.nodes.is_empty() {
                return;
            }
            tree.summary(ui, plan);
            tree.controls(ui, &mut v.prefs.tree, false);
            let (_, solo) = tree.list(ui, plan, v.prefs.tree, false);
            if solo {
                v.scope = tree.tree.scope();
                if let Some(pair) = v.scope.as_ref().and_then(Scope::pair) {
                    self.pair = pair;
                }
                applied = true;
                ui.close_dialog("overview");
            }
            line(ui);
            ui.row().w_fill().gap(8).children(|ui| {
                if tree.tree.count == 0 {
                    ui.text(tr("勾选目录以筛选列表显示")).text_size(12).muted();
                } else {
                    ui.text(tf("已选 {0} 个范围", &[&tree.tree.count]))
                        .text_color(accent)
                        .font_medium();
                    if ui.button(tr("清空")).small().ghost().clicked() {
                        for n in &mut tree.tree.nodes {
                            n.checked = false;
                        }
                        tree.tree.count = 0;
                    }
                }
                ui.spacer();
                if ui
                    .button(if v.prefs.tree.docked {
                        tr("取消固定")
                    } else {
                        tr("固定在左侧")
                    })
                    .outline()
                    .clicked()
                {
                    v.scope = tree.tree.scope();
                    v.prefs.tree.docked = !v.prefs.tree.docked;
                    if v.prefs.tree.docked && ui.window_size().0 < 1330. {
                        self.sidebar = false;
                    }
                    if v.prefs.tree.docked && ui.window_size().0 < 1120. {
                        ui.toast(tr("调宽窗口后将自动显示固定目录概览"));
                    }
                    applied = true;
                    ui.close_dialog("overview");
                }
                if ui.button(tr("取消")).outline().clicked() {
                    ui.close_dialog("overview");
                }
                let clear = tree.tree.count == 0;
                let disabled = clear && v.scope.is_none();
                if ui
                    .button(if clear && !disabled {
                        tr("清除范围")
                    } else {
                        tr("查看所选")
                    })
                    .icon(I::Filter)
                    .primary()
                    .disabled(disabled)
                    .clicked()
                    || !disabled && ui.key_pressed(Key::Enter)
                {
                    v.scope = tree.tree.scope();
                    if let Some(pair) = v.scope.as_ref().and_then(Scope::pair) {
                        self.pair = pair;
                    }
                    applied = true;
                    ui.close_dialog("overview");
                }
            });
        });
        if !rendered && !v.overview.tree.nodes.is_empty() && !ui.is_dialog_open("overview") {
            v.overview = Overview::default();
        }
        if applied && let Some(plan) = &self.plan {
            v.refilter(plan);
        }
        if previous != v.prefs.tree
            && let Some(plan) = &mut self.plan
        {
            v.dock = None;
            let prefs = v.prefs.tree;
            let scale = self.scale;
            plan.job.save_tree(scale, prefs);
            self.edit().save_tree(scale, prefs);
            self.changed();
        }
    }
}

impl Overview {
    pub fn new<'a>(
        rows: impl Iterator<Item = &'a engine::Row>,
        prefs: TreePrefs,
        scope: Option<&Scope>,
    ) -> Self {
        Self {
            tree: Tree::new(rows, prefs, scope),
            cursor: None,
            drag: None,
        }
    }

    pub fn row_write_changes(row: &engine::Row) -> (u64, usize) {
        let s = tree::Stats::row(row);
        (s.write, s.changes)
    }

    pub fn update_row_write(
        &mut self,
        row: &engine::Row,
        old_write: u64,
        old_changes: usize,
        new_write: u64,
        new_changes: usize,
    ) -> bool {
        self.tree
            .update_row_write(row, old_write, old_changes, new_write, new_changes)
    }

    fn summary(&self, ui: &mut Ui<'_>, plan: &Plan) {
        let t = ui.theme();
        let s = self.tree.nodes[0].stats;
        ui.row()
            .w_fill()
            .rounded(4)
            .bg(t.muted)
            .p(14)
            .justify_between()
            .children(|ui| {
                for (icon, color, title, value, hint) in [
                    (
                        I::Layers,
                        t.accent,
                        tr("项目"),
                        s.items.to_string(),
                        tf(
                            "当前筛选共 {0} 项，全部比较结果 {1} 项",
                            &[&s.items, &plan.rows.len()],
                        ),
                    ),
                    (
                        I::Compare,
                        orange(t),
                        tr("差异"),
                        s.differences.to_string(),
                        tr("两侧存在差异的项目").to_owned(),
                    ),
                    (
                        I::HardDrive,
                        t.accent,
                        tr("文件大小"),
                        bytes(s.size),
                        tr("按两侧较大值统计，移动项不重复计算").to_owned(),
                    ),
                    (
                        I::ArrowDown,
                        green(t),
                        tr("预计写入"),
                        bytes(s.write),
                        tf("已勾选 {0} 项（不含删除与移动）", &[&s.changes]),
                    ),
                ] {
                    ui.column().gap(7).children(|ui| {
                        ui.row().gap(5).children(|ui| {
                            ui.icon(icon).size(15).text_color(color);
                            ui.text(title).muted().text_size(12);
                        });
                        ui.text(value).font_semibold().text_size(18).tooltip(hint);
                    });
                }
            });
    }

    fn controls(&mut self, ui: &mut Ui<'_>, prefs: &mut TreePrefs, dock: bool) {
        if let Some((idx, start, widths)) = self.drag {
            ui.set_cursor(cpui::CursorIcon::ResizeHorizontal);
            if ui.input().cancel || ui.key_pressed(Key::Escape) {
                prefs.widths = Some(widths);
                self.drag = None;
            } else if let Some((x, _)) = ui.pointer() {
                let mut changed = widths;
                changed[idx] = (f32::from(widths[idx]) + start - x).round() as u16;
                prefs.widths = Some(changed);
                prefs.widths = Some(prefs.sizes());
            }
            if !ui.input().down {
                self.drag = None;
            }
        }
        let widths = prefs.sizes();
        let t = ui.theme();
        ui.row().w_fill().gap(5).children(|ui| {
            let mut percent = !prefs.hide_percent;
            if ui
                .checkbox(&mut percent, tr("显示大小占比"))
                .tooltip(tr("同层项目按文件大小计算占比"))
                .changed()
            {
                prefs.hide_percent = !percent;
            }
            ui.spacer();
            for (expand, icon, title) in [
                (true, I::ExpandAll, tr("全部展开")),
                (false, I::CollapseAll, tr("收起子目录")),
            ] {
                if ui
                    .button(title)
                    .small()
                    .ghost()
                    .icon(icon)
                    .when(dock, |b| b.icon_only())
                    .tooltip(title)
                    .clicked()
                {
                    for n in &mut self.tree.nodes {
                        n.expanded = n.depth <= 1 || expand;
                    }
                    self.tree.flatten();
                    self.cursor = None;
                }
            }
        });
        ui.row()
            .w_fill()
            .h(34)
            .gap(0)
            .rounded(4)
            .px(10)
            .bg(t.muted)
            .children(|ui| {
                for (i, (sort, title, width)) in [
                    (TreeSort::Name, tr("目录"), 0),
                    (TreeSort::Items, tr("项目"), widths[0]),
                    (TreeSort::Size, tr("文件大小"), widths[1]),
                    (TreeSort::Write, tr("预计写入"), widths[2]),
                ]
                .into_iter()
                .enumerate()
                .take(if dock { 3 } else { 4 })
                {
                    if i > 0 {
                        let (_, bar) =
                            ui.row()
                                .w(10)
                                .h_fill()
                                .center()
                                .children_with_response(|ui| {
                                    ui.row().w(1).h(16).bg(t.border_strong);
                                });
                        if bar.hovered() {
                            ui.set_cursor(cpui::CursorIcon::ResizeHorizontal);
                            ui.tooltip(&bar, tf("拖动调整「{0}」列宽，双击恢复默认", &[&title]));
                        }
                        if bar.double_clicked() {
                            let mut next = widths;
                            next[i - 1] = WIDTHS[i - 1];
                            prefs.widths = (next != WIDTHS).then_some(next);
                            self.drag = None;
                        } else if bar.pressed()
                            && ui.input().pressed
                            && let Some((x, _)) = ui.pointer()
                        {
                            self.drag = Some((i - 1, x, widths));
                        }
                    }
                    let sorted = sort == prefs.sort;
                    let color = if sorted { t.accent } else { t.muted_foreground };
                    let row = ui.row().h_fill().gap(2);
                    let row = if width == 0 {
                        row.w_fill()
                    } else {
                        row.w(f32::from(width)).justify_end()
                    };
                    let (_, hit) = row.children_with_response(|ui| {
                        ui.text(title)
                            .font_semibold()
                            .text_size(12)
                            .text_color(color);
                        if sorted {
                            ui.icon(if prefs.ascending {
                                I::ChevronUp
                            } else {
                                I::ChevronDown
                            })
                            .size(14)
                            .text_color(color);
                        }
                    });
                    if hit.hovered() {
                        ui.set_cursor(cpui::CursorIcon::Pointer);
                        ui.tooltip(&hit, tf("按{0}排序", &[&title]));
                    }
                    if hit.clicked() {
                        prefs.ascending = if sorted {
                            !prefs.ascending
                        } else {
                            sort == TreeSort::Name
                        };
                        prefs.sort = sort;
                        self.tree.sort(*prefs);
                        self.cursor = None;
                    }
                }
            });
    }

    fn navigate(&mut self, ui: &mut Ui<'_>) -> Option<usize> {
        let tree = &mut self.tree;
        let end = tree.visible.len().checked_sub(1)?;
        let i = self.cursor.unwrap_or(0).min(end);
        let id = tree.visible[i];
        let node = &mut tree.nodes[id];
        let next = if ui.key_pressed(Key::Down) {
            if self.cursor.is_none() {
                0
            } else {
                (i + 1).min(end)
            }
        } else if ui.key_pressed(Key::Up) {
            i.saturating_sub(1)
        } else if ui.key_pressed(Key::Home) {
            0
        } else if ui.key_pressed(Key::End) {
            end
        } else if ui.key_pressed(Key::Left) {
            if node.expanded && node.has_children() {
                node.expanded = false;
                tree.flatten();
                i
            } else {
                tree.visible[..i]
                    .iter()
                    .rposition(|&v| v == node.parent)
                    .unwrap_or(i)
            }
        } else if ui.key_pressed(Key::Right) && node.has_children() {
            if !node.expanded {
                node.expanded = true;
                tree.flatten();
                i
            } else {
                i + 1
            }
        } else if ui.key_pressed(Key::Space) {
            tree.toggle(id);
            i
        } else {
            return None;
        };
        ui.clear_focus();
        self.cursor = Some(next);
        Some(next)
    }

    fn list(&mut self, ui: &mut Ui<'_>, plan: &Plan, prefs: TreePrefs, dock: bool) -> (bool, bool) {
        let mut picked = false;
        if self.tree.visible.is_empty() {
            let muted = ui.theme().muted_foreground;
            ui.column().fill().center().gap(9).children(|ui| {
                ui.icon(I::Inbox).size(30).text_color(muted);
                ui.text(tr("当前筛选下没有项目")).muted();
            });
            return (false, false);
        }
        let jump = if dock { None } else { self.navigate(ui) };
        let tree = &mut self.tree;
        let mut expand = None;
        let mut focus_only = None;
        let list = ui
            .list(tree.visible.len())
            .row_height(48)
            .fill()
            .row_key(|i| tree.visible[i])
            .show(|ui, i| {
                let id = tree.visible[i];
                let (open, pick, solo) = tree_row(
                    ui,
                    &tree.nodes[id],
                    plan,
                    prefs,
                    self.cursor == Some(i),
                    dock,
                );
                if open || pick || solo {
                    // A checkbox must not consume the next Space or Enter
                    // once the user starts navigating the tree by arrow key.
                    ui.clear_focus();
                    self.cursor = Some(i);
                }
                if solo {
                    focus_only = Some(id);
                } else if open {
                    expand = Some(id);
                } else if pick {
                    picked = true;
                    tree.toggle(id);
                }
            });
        let solo = focus_only.is_some();
        if let Some(id) = focus_only {
            for node in &mut tree.nodes {
                node.checked = false;
            }
            tree.count = 0;
            tree.toggle(id);
            picked = true;
        }
        if let Some(i) = jump {
            ui.scroll_to_row(&list, i);
        }
        if let Some(id) = expand {
            tree.nodes[id].expanded = !tree.nodes[id].expanded;
            tree.flatten();
        }
        (picked, solo)
    }
}

fn tree_row(
    ui: &mut Ui<'_>,
    n: &Node,
    plan: &Plan,
    prefs: TreePrefs,
    focused: bool,
    dock: bool,
) -> (bool, bool, bool) {
    let t = ui.theme();
    let [count, size, write] = prefs.sizes().map(f32::from);
    let is_root = n.depth == 1;
    let mut open = false;
    let mut pick = false;
    let mut solo = false;
    let mut checked = n.checked;
    let s = n.stats;
    let color = if checked || focused {
        t.accent.alpha(0.1)
    } else if is_root {
        t.muted
    } else {
        t.background
    };
    let (_, hit) = ui
        .row()
        .fill()
        .gap(10)
        .px(10)
        .rounded(4)
        .bg(color)
        .hover(|style| style.bg(t.accent.alpha(0.085)))
        .children_with_response(|ui| {
            pick = ui
                .checkbox(&mut checked, "")
                .tooltip(tr("加入或移出显示范围"))
                .changed();
            ui.row()
                .w_fill()
                .gap(5)
                .pl(((n.depth - 1).min(if dock { 2 } else { 5 }) * 13) as f32)
                .children(|ui| {
                    if n.has_children() {
                        open = icon_btn(
                            ui,
                            if n.expanded {
                                I::ChevronDown
                            } else {
                                I::ChevronRight
                            },
                            if n.expanded { "收起" } else { "展开" },
                        )
                        .clicked();
                    } else {
                        ui.row().w(28);
                    }
                    let (icon, ink) = if is_root {
                        (I::Folders, t.accent)
                    } else if n.is_files() {
                        (I::Files, t.muted_foreground)
                    } else {
                        (
                            if n.expanded { I::FolderOpen } else { I::Folder },
                            orange(t),
                        )
                    };
                    ui.icon(icon).size(17).text_color(ink);
                    let name_resp = ui
                        .text(n.name(plan))
                        .w_fill()
                        .truncate()
                        .font_medium()
                        .text_size(13)
                        .response();
                    if name_resp.hovered() {
                        ui.tooltip(&name_resp, n.label());
                    }
                });
            ui.column().w(count).gap(3).items_end().children(|ui| {
                ui.text(s.items).font_medium().text_size(13);
                if s.differences > 0 {
                    ui.text(tf("{0} 差异", &[&s.differences]))
                        .w_fill()
                        .truncate()
                        .text_align(cpui::Align::End)
                        .text_color(orange(t))
                        .text_size(11);
                }
            });
            ui.column().w(size).items_end().gap(4).children(|ui| {
                ui.text(ByteSize(s.size)).text_size(13);
                if !prefs.hide_percent {
                    ui.row().gap(4).children(|ui| {
                        ui.progress(n.percent as f64 / 100.).w(size - 41.);
                        ui.text(format_args!("{}%", n.percent))
                            .w(32)
                            .text_align(cpui::Align::End)
                            .text_size(11)
                            .muted();
                    });
                }
            });
            if dock {
                return;
            }
            ui.row().w(write).justify_end().children(|ui| {
                let write_resp = ui
                    .text(ByteSize(s.write))
                    .text_size(13)
                    .font_medium()
                    .text_color(if s.write > 0 {
                        green(t)
                    } else {
                        t.muted_foreground
                    })
                    .response();
                if write_resp.hovered() {
                    ui.tooltip(&write_resp, tf("{0} 个已勾选操作", &[&s.changes]));
                }
            });
        });
    ui.context_menu(&hit).children(|ui| {
        if ui
            .menu_item(tr("仅显示此目录范围"))
            .icon(I::Filter)
            .clicked()
        {
            solo = true;
        }
        if n.has_children()
            && ui
                .menu_item(tr(if n.expanded {
                    "收起子目录"
                } else {
                    "展开子目录"
                }))
                .icon(if n.expanded {
                    I::ChevronUp
                } else {
                    I::ChevronDown
                })
                .clicked()
        {
            open = true;
        }
        let (pair, rel) = n.pair_and_path();
        if let Some(state) = plan.pairs.get(pair) {
            for (side, label) in [(0, tr("打开左侧目录")), (1, tr("打开右侧目录"))] {
                let root = &state.roots[side];
                if !root.as_os_str().is_empty() && !engine::remote::is_path(root) {
                    let target = if rel.as_os_str().is_empty() {
                        root.clone()
                    } else {
                        root.join(rel)
                    };
                    if ui.menu_item(label).icon(I::FolderOpen).clicked() {
                        if !target.is_dir() {
                            ui.toast(tr("该侧目录不存在")).warning();
                        } else if let Err(e) = crate::safety::open_detached_clean(&target) {
                            ui.toast(error_text("打开失败：{0}", &e)).danger();
                        }
                    }
                }
            }
        }
    });
    if hit.hovered() {
        ui.set_cursor(cpui::CursorIcon::Pointer);
    }
    (open, pick || hit.clicked(), solo)
}
