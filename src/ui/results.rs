mod columns;
mod exclusions;
use super::*;
use crate::engine::{EditMode, Row, Selection};
use cpui::{Align, Shortcut};
pub(super) use exclusions::Exclusions;

// Unlike the five mutually exclusive categories, this tab matches
// scheduled operations in both the difference and action views.
const PENDING: usize = 6;

const SEARCH_DEBOUNCE_ROWS: usize = 4_096;
const SEARCH_DEBOUNCE_DELAY: Duration = Duration::from_millis(150);

fn contains_ignore_case(haystack: &str, needle_lower: &str, needle_ascii: bool) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    if needle_ascii {
        let h = haystack.as_bytes();
        let n = needle_lower.as_bytes();
        let n_len = n.len();
        if n_len > h.len() {
            return false;
        }
        let first = n[0].to_ascii_lowercase();
        let tail = &n[1..];
        if first.is_ascii_lowercase() {
            for i in 0..=h.len() - n_len {
                if (h[i] | 0x20) == first && h[i + 1..i + n_len].eq_ignore_ascii_case(tail) {
                    return true;
                }
            }
        } else {
            for i in 0..=h.len() - n_len {
                if h[i] == first && h[i + 1..i + n_len].eq_ignore_ascii_case(tail) {
                    return true;
                }
            }
        }
        false
    } else {
        // For uncased scripts a literal hit needs no Unicode allocation.
        !haystack.is_ascii()
            && (haystack.contains(needle_lower) || haystack.to_lowercase().contains(needle_lower))
    }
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

pub(super) struct ScopeConfirmation {
    previous: engine::SelectionBackup,
    hidden: usize,
    pub visible_only: bool,
}

// Both search hits and temporary sort visibility use original row indices.
struct RowMask(Vec<u64>);
impl RowMask {
    fn new(len: usize) -> Self {
        Self(vec![0; len.div_ceil(64)])
    }
    fn insert(&mut self, i: usize) {
        self.0[i / 64] |= 1u64 << (i % 64);
    }
    fn contains(&self, i: usize) -> bool {
        self.0[i / 64] & (1u64 << (i % 64)) != 0
    }
}

#[derive(Default)]
pub(super) struct View {
    pub totals: Totals,
    pending_refilter: bool,
    resizing: Option<columns::Resizing>,
    column_edit: Option<columns::Edit>,
    pub(super) all_equal: std::cell::OnceCell<bool>,
    pub(super) plan_warnings: std::cell::OnceCell<engine::PlanWarnings>,
    pub(super) external_dirs: std::cell::OnceCell<Vec<String>>,
    pub(super) marked: std::collections::HashSet<usize>,
    marked_sides: std::collections::HashMap<usize, usize>,
    highlighted_sides: std::cell::OnceCell<[bool; 2]>,
    pub(super) builder: rules::Builder,
    pub(super) editor: manual::Editor,
    pub(super) external: external::Dialog,
    pub(super) copy_to: copy_to::Dialog,
    anchor: Option<usize>,
    cursor: Option<usize>,
    side: usize,
    menu_side: usize,
    jump: Option<usize>,
    pub overview: overview::Overview,
    pub dock: Option<overview::Overview>,
    pub scope: Option<overview::Scope>,
    query: String,
    search_dirty_at: Option<Instant>,
    category: usize,
    category_mask: u8,
    properties_row: Option<usize>,
    pub actions: bool,
    indices: Vec<usize>,
    counts: [usize; 7],
    selected: usize,
    selectable: usize,
    has_alt_left: Option<bool>,
    sorted_as: Option<(usize, bool, PathFormat)>,
    // Only populated while filtering an already sorted full result.
    full_order: Vec<usize>,
    path_matches: Option<(String, bool, RowMask)>,
    pub(super) prefs: ViewPrefs,
    pub(super) scoped: Option<ScopeConfirmation>,
}
impl View {
    pub(super) fn for_scan(job: &Job) -> Self {
        Self {
            category: if job.browse_only() { 0 } else { PENDING },
            ..Self::default()
        }
    }

    fn mark_all_visible(&mut self) {
        self.highlighted_sides.take();
        self.marked_sides.clear();
        self.marked
            .reserve(self.indices.len().saturating_sub(self.marked.len()));
        self.marked.extend(&self.indices);
    }

    pub fn clear_marked(&mut self) {
        self.highlighted_sides.take();
        self.marked.clear();
        self.marked_sides.clear();
        self.anchor = None;
        self.cursor = None;
    }

    fn mark(&mut self, i: usize, shift: bool, command: bool) {
        self.highlighted_sides.take();
        let id = self.indices[i];
        if !command {
            self.marked.clear();
            self.marked_sides.clear();
        }
        self.cursor = Some(i);
        if shift && let Some(start) = self.anchor {
            let slice = &self.indices[i.min(start)..=i.max(start)];
            self.marked.reserve(slice.len());
            self.marked_sides.reserve(slice.len());
            for &index in slice {
                self.marked.insert(index);
                self.marked_sides.insert(index, self.side);
            }
        } else {
            if self.marked.insert(id) {
                self.marked_sides.insert(id, self.side);
            } else {
                self.marked.remove(&id);
                self.marked_sides.remove(&id);
            }
            self.anchor = Some(i);
        }
    }

    fn move_cursor(&mut self, key: Key, shift: bool) -> Option<usize> {
        let len = self.indices.len();
        if len == 0 {
            return None;
        }
        let current = self.cursor.or(self.anchor).map(|pos| pos.min(len - 1));
        let pos = match key {
            Key::Down => current.map_or(0, |i| (i + 1).min(len - 1)),
            Key::Up => current.map_or(len - 1, |i| i.saturating_sub(1)),
            Key::Home => 0,
            Key::End => len - 1,
            Key::PageDown => current.map_or(0, |i| (i + 15).min(len - 1)),
            Key::PageUp => current.map_or(0, |i| i.saturating_sub(15)),
            _ => return None,
        };
        self.mark(pos, shift, false);
        Some(pos)
    }

    fn next_match(&mut self, previous: bool) -> Option<usize> {
        let n = self.indices.len();
        if n == 0 {
            return None;
        }
        let current = self.cursor.or(self.anchor).map(|pos| pos.min(n - 1));
        let i = match (current, previous) {
            (Some(i), true) => (i + n - 1) % n,
            (Some(i), false) => (i + 1) % n,
            (None, true) => n - 1,
            (None, false) => 0,
        };
        self.mark(i, false, false);
        Some(i)
    }

    fn collect_external_with_side(
        &self,
        plan: &Plan,
        preferred_side: usize,
    ) -> (Vec<crate::external::Item>, crate::external::Sources) {
        let mut sources = crate::external::Sources::new();
        let items = self
            .indices
            .iter()
            .filter(|id| self.marked.contains(id))
            .map(|&id| {
                let row = &plan.rows[id];
                let pair = &plan.pairs[row.pair];
                let preferred = self
                    .marked_sides
                    .get(&id)
                    .copied()
                    .unwrap_or(preferred_side);
                let first = if row.sides[preferred].is_some() {
                    preferred
                } else {
                    1 - preferred
                };
                [first, 1 - first].map(|side| {
                    if pair.empty_side == Some(side) {
                        PathBuf::new()
                    } else {
                        let path = pair.roots[side].join(row.path(side));
                        if let Some(source) = engine::remote::Snapshot::capture(pair, row, side) {
                            sources.insert(path.clone(), source);
                        }
                        path
                    }
                })
            })
            .collect();
        (items, sources)
    }

    fn external_apps(&mut self, ui: &mut Ui<'_>, plan: &Plan) {
        self.external_apps_with_side(ui, plan, self.side);
    }

    fn external_apps_with_side(&mut self, ui: &mut Ui<'_>, plan: &Plan, preferred_side: usize) {
        let (items, sources) = self.collect_external_with_side(plan, preferred_side);
        self.external.open(ui, items, sources);
    }

    fn edit_files(&mut self, ui: &mut Ui<'_>, plan: &Plan, mode: EditMode, confirm_delete: bool) {
        self.edit_files_with_side(ui, plan, mode, self.side, confirm_delete);
    }

    fn edit_files_with_side(
        &mut self,
        ui: &mut Ui<'_>,
        plan: &Plan,
        mode: EditMode,
        preferred_side: usize,
        confirm_delete: bool,
    ) {
        let ids = self
            .indices
            .iter()
            .filter(|id| self.marked.contains(id))
            .copied()
            .collect();
        self.editor.open(
            ui,
            plan,
            ids,
            mode,
            preferred_side,
            &self.marked_sides,
            confirm_delete,
        );
    }

    // Ctrl+A can highlight millions of rows. Only inspect them when the selection changes.
    fn highlighted_sides(&self, plan: &Plan) -> [bool; 2] {
        *self.highlighted_sides.get_or_init(|| {
            let mut saw_side = [false; 2];
            for &id in &self.marked {
                let Some(row) = plan.rows.get(id) else {
                    continue;
                };
                let preferred = self.marked_sides.get(&id).copied().unwrap_or(self.side);
                let actual = if row.sides[preferred].is_some() {
                    preferred
                } else {
                    1 - preferred
                };
                saw_side[actual] = true;
                if saw_side == [true, true] {
                    break;
                }
            }
            saw_side
        })
    }

    fn toolbar(
        &mut self,
        ui: &mut Ui<'_>,
        plan: &mut Plan,
        keys: bool,
        confirm_delete: bool,
    ) -> bool {
        if keys && !self.marked.is_empty() && ui.action(Cmd::OpenWith) {
            self.external_apps(ui, plan);
        }
        if keys && ui.action(Cmd::All) {
            self.mark_all_visible();
        }
        if self.marked.is_empty() {
            return false;
        }
        let t = ui.theme();
        let mut change = None;
        let mut filter = None;
        let browse = plan.job.browse_only();
        let mut scoped = !browse && keys && ui.action(Cmd::Selected);
        if keys {
            if ui.action(Cmd::Rename) {
                self.edit_files(ui, plan, EditMode::Rename, confirm_delete);
            } else if ui.action(Cmd::Recycle) || ui.action(Cmd::Remove) {
                self.edit_files(
                    ui,
                    plan,
                    if ui.action(Cmd::Remove) {
                        EditMode::Remove
                    } else {
                        EditMode::Recycle
                    },
                    confirm_delete,
                );
            }
            for (key, dir) in [
                (Cmd::Left, Direction::Left),
                (Cmd::Right, Direction::Right),
                (Cmd::Skip, Direction::Skip),
                (Cmd::SkipAlt, Direction::Skip),
            ] {
                if !browse && ui.action(key) {
                    change = Some(Some(dir));
                }
            }
            if ui.action(Cmd::Exclude) {
                filter = Some(if self.marked.iter().all(|&i| plan.rows[i].omitted) {
                    Selection::Include
                } else {
                    Selection::Exclude
                });
            }
            if ui.action(Cmd::Copy) {
                let text = self
                    .indices
                    .iter()
                    .filter(|i| self.marked.contains(i))
                    .map(|&i| plan.rows[i].path_label())
                    .collect::<Vec<_>>()
                    .join("\n");
                ui.copy_text(text);
            }
        }
        line(ui);
        let marked_label = if browse {
            tf("已高亮 {0} 行", &[&self.marked.len()])
        } else {
            match self.highlighted_sides(plan) {
                [true, false] => tf("已高亮 {0} 行（左侧）", &[&self.marked.len()]),
                [false, true] => tf("已高亮 {0} 行（右侧）", &[&self.marked.len()]),
                _ => tf("已高亮 {0} 行（左右混选）", &[&self.marked.len()]),
            }
        };
        ui.row()
            .w_fill()
            .px(11)
            .h(42)
            .bg(t.accent.alpha(0.055))
            .gap(6)
            .children(|ui| {
                ui.text(marked_label)
                    .text_color(t.accent)
                    .text_size(13)
                    .font_medium();
                if ui.button(tr("全选可见行")).small().ghost().clicked() {
                    self.mark_all_visible();
                }
                ui.spacer();
                let tip = Cmd::Selected.hint(ui, "仅同步当前高亮行中的勾选操作");
                if !browse
                    && ui
                        .button(tr("仅同步所选"))
                        .small()
                        .outline()
                        .icon(I::Sync)
                        .tooltip(tip)
                        .clicked()
                {
                    scoped = true;
                }
                let compact = ui.window_size().0 < 1100.;
                let tip = Cmd::CopyTo.hint(ui, "复制到其他文件夹");
                if ui
                    .button(tr("复制到"))
                    .icon(I::Copy)
                    .small()
                    .outline()
                    .when(compact, |button| button.icon_only())
                    .tooltip(tip)
                    .clicked()
                    || (keys && ui.action(Cmd::CopyTo))
                {
                    self.copy_to
                        .open(ui, plan, &self.marked, &self.marked_sides, self.side);
                }
                let more = ui
                    .button(tr("文件操作"))
                    .small()
                    .outline()
                    .icon(I::Edit)
                    .icon_only()
                    .tooltip(tr("打开方式、重命名或删除"))
                    .response();
                ui.dropdown_menu(&more).children(|ui| {
                    if ui
                        .menu_item(Cmd::OpenWith.hint(ui, "打开方式"))
                        .icon(I::ExternalLink)
                        .clicked()
                    {
                        self.external_apps(ui, plan);
                    }
                    if let Some(mode) = edit_menu(ui, self.marked.len()) {
                        self.edit_files(ui, plan, mode, confirm_delete);
                    }
                });
                let menu = ui
                    .button(tr("过滤"))
                    .small()
                    .icon(I::Filter)
                    .icon_end(I::ChevronDown)
                    .outline()
                    .response();
                ui.dropdown_menu(&menu).children(|ui| {
                    for (mode, name) in [
                        (Selection::Exclude, tr("本次忽略所选项")),
                        (Selection::Include, tr("恢复已忽略项")),
                        (Selection::Only, tr("仅保留所选范围")),
                        (Selection::Extension, tr("忽略同组相同扩展名")),
                    ] {
                        if ui.menu_item(name).clicked() {
                            filter = Some(mode);
                        }
                    }
                    ui.menu_separator();
                    if ui
                        .menu_item(tr("添加到任务过滤规则"))
                        .icon(I::Plus)
                        .clicked()
                    {
                        self.builder.open(ui, plan, &self.marked);
                    }
                });
                for (icon, label, tip, dir) in [
                    (
                        I::ArrowLeft,
                        tr("向左"),
                        tr("同步到左侧（若右侧无此文件将删除左侧）"),
                        Some(Direction::Left),
                    ),
                    (
                        I::Minus,
                        tr("跳过"),
                        tr("跳过所选项目"),
                        Some(Direction::Skip),
                    ),
                    (
                        I::ArrowRight,
                        tr("向右"),
                        tr("同步到右侧（若左侧无此文件将删除右侧）"),
                        Some(Direction::Right),
                    ),
                    (I::Undo, tr("恢复建议"), tr("恢复默认同步建议"), None),
                ] {
                    if browse {
                        break;
                    }
                    if ui
                        .button(label)
                        .icon(icon)
                        .small()
                        .outline()
                        .when(compact, |button| button.icon_only())
                        .tooltip(tip)
                        .clicked()
                    {
                        change = Some(dir);
                    }
                }
                if icon_btn(ui, I::Close, "取消选中  Esc").clicked()
                    || (keys && ui.key_pressed(Key::Escape))
                {
                    self.clear_marked()
                }
            });
        if scoped && !self.marked.is_empty() {
            self.confirm_scope(ui, plan, false);
            return false;
        }
        if let Some(mode) = filter {
            self.apply_filter(plan, mode);
            return false;
        }
        if let Some(dir) = change {
            let mut deletes = 0;
            let mut blocked_deletes = 0;
            for &id in &self.marked {
                let r = &mut plan.rows[id];
                if r.omitted
                    || r.diff == Diff::Equal
                    || (r.locked() && matches!(dir, Some(Direction::Left | Direction::Right)))
                {
                    continue;
                }
                let action = dir.map_or(r.suggested, |dir| r.directional(dir));
                r.choose(action);
                if action.deletes() {
                    if r.can_delete {
                        deletes += 1;
                    } else {
                        blocked_deletes += 1;
                    }
                }
            }
            if blocked_deletes > 0 {
                ui.toast(tf(
                    "已跳过 {0} 项删除（本轮存在读取错误，已暂停删除）",
                    &[&blocked_deletes],
                ))
                .warning();
            } else if deletes > 0 {
                ui.toast(tf("已设为删除 {0} 项，同步前请留意", &[&deletes]));
            }
            self.clear_marked();
            return true;
        }
        false
    }

    fn apply_filter(&mut self, plan: &mut Plan, mode: Selection) {
        plan.filter_selection(&self.marked, mode);
        let marked = std::mem::take(&mut self.marked);
        let mut sides = std::mem::take(&mut self.marked_sides);
        self.recalculate(plan, false);
        self.marked
            .extend(self.indices.iter().filter(|i| marked.contains(i)));
        sides.retain(|id, _| self.marked.contains(id));
        self.marked_sides = sides;
    }

    fn confirm_scope(&mut self, ui: &mut Ui<'_>, plan: &mut Plan, visible_only: bool) {
        if self.scoped.is_some() {
            return;
        }
        let previous = if visible_only {
            plan.restrict_visible(&self.indices)
        } else {
            plan.restrict_to(&self.marked)
        };
        let total = Totals::calculate(&plan.rows);
        if total.count == 0 {
            plan.restore_selection(previous);
            ui.toast(tr("所选范围内没有可执行的同步操作"));
        } else {
            let visible = self
                .indices
                .iter()
                .filter(|&&i| plan.rows[i].active())
                .count();
            self.external_dirs.take();
            self.plan_warnings.take();
            self.scoped = Some(ScopeConfirmation {
                previous,
                visible_only,
                hidden: total.count - visible,
            });
            self.totals = total;
            ui.open_dialog("confirm");
        }
    }

    pub fn cancel_scoped(&mut self, plan: &mut Plan) {
        if let Some(scope) = self.scoped.take() {
            plan.restore_selection(scope.previous);
            self.external_dirs.take();
            self.plan_warnings.take();
            self.totals = Totals::calculate(&plan.rows);
        }
    }

    fn matches_category(&self, c: usize, active: bool) -> bool {
        if self.category_mask != 0 {
            self.category_mask & (1 << c) != 0 || active && self.category_mask & (1 << PENDING) != 0
        } else {
            self.category == 0 || self.category == c || self.category == PENDING && active
        }
    }

    pub fn toggle(&mut self) {
        self.actions = !self.actions;
        if self.category != PENDING {
            self.category = 0;
        }
        self.category_mask = 0;
    }
    pub fn open_overview(&mut self, ui: &mut Ui<'_>, plan: &Plan) {
        self.overview = self.build_tree(plan);
        ui.open_dialog("overview");
    }
    pub fn build_tree(&self, plan: &Plan) -> overview::Overview {
        let (query, query_ascii) = self.search_query();
        let cached = self.cached_matches(&query);
        let rows = plan.rows.iter().enumerate().filter_map(|(i, r)| {
            let category = if let Some(matches) = cached {
                if !matches.contains(i) {
                    return None;
                }
                self.category_for(r, "", true)
            } else {
                self.category_for(r, &query, query_ascii)
            }?;
            self.matches_category(category, r.active()).then_some(r)
        });
        overview::Overview::new(rows, self.prefs.tree, self.scope.as_ref())
    }

    fn search_query(&self) -> (String, bool) {
        let q = if self.prefs.case_sensitive {
            self.query.trim().to_owned()
        } else {
            self.query.trim().to_lowercase()
        };
        let ascii = q.is_ascii();
        (q, ascii)
    }

    fn cached_matches(&self, query: &str) -> Option<&RowMask> {
        self.path_matches.as_ref().and_then(|(key, case, matches)| {
            (key == query && *case == self.prefs.case_sensitive).then_some(matches)
        })
    }

    fn matches_path(&self, r: &Row, query: &str, query_ascii: bool) -> bool {
        let matches_path = |path: &Path| {
            let name = path.to_string_lossy();
            if self.prefs.case_sensitive {
                name.contains(query)
            } else {
                contains_ignore_case(&name, query, query_ascii)
            }
        };
        let p0 = r.path(0);
        let p1 = r.path(1);
        matches_path(p0)
            || (!std::ptr::eq(p0.as_os_str(), p1.as_os_str()) && p0 != p1 && matches_path(p1))
    }

    fn category_for(&self, r: &Row, query: &str, query_ascii: bool) -> Option<usize> {
        if r.omitted && self.prefs.hidden[2] {
            return None;
        }
        if !r.browse_only && self.prefs.hidden[self.prefs.category(self.actions, r)] {
            return None;
        }
        if !query.is_empty() && !self.matches_path(r, query, query_ascii) {
            return None;
        }
        let category = if r.browse_only {
            if r.omitted {
                5
            } else if r.locked() {
                4
            } else if (0..2).any(|i| {
                r.follows_leaf(i)
                    || r.sides[i]
                        .as_ref()
                        .is_some_and(|s| s.link_target().is_some())
            }) {
                3
            } else if r.is_dir() {
                2
            } else {
                1
            }
        } else if r.omitted && self.actions {
            5
        } else if self.actions {
            match r.action {
                Action::Conflict => 4,
                _ if !r.active() => 5,
                Action::ToRight => 1,
                Action::ToLeft => 2,
                _ => 3,
            }
        } else if r.action == Action::Conflict && !r.omitted {
            4
        } else {
            match r.diff {
                Diff::OnlyLeft => 1,
                Diff::OnlyRight => 2,
                Diff::Equal => 5,
                _ => 3,
            }
        };
        Some(category)
    }

    pub fn hidden_actions(&self) -> usize {
        self.scoped.as_ref().map_or_else(
            || self.totals.count.saturating_sub(self.selected),
            |s| s.hidden,
        )
    }

    fn sort_key(&self) -> (usize, bool, PathFormat) {
        let side = usize::from(matches!(self.prefs.sort, 4..=6 | 8));
        let path = if matches!(self.prefs.sort, 0 | 4) {
            self.prefs.columns[side].path
        } else {
            PathFormat::Relative
        };
        (self.prefs.sort, self.prefs.desc, path)
    }

    pub fn refresh(&mut self, plan: &Plan) {
        self.prepare_plan(Totals::calculate(&plan.rows), plan.rows.len());
        self.refilter(plan);
    }

    /// Recompute totals and visible rows for the same `Plan` without discarding
    /// cached path-search results or sorted full-order indices (unless `actions_changed`
    /// invalidates an Action-column sort).
    pub fn recalculate(&mut self, plan: &Plan, actions_changed: bool) {
        self.external_dirs.take();
        self.plan_warnings.take();
        self.totals = Totals::calculate(&plan.rows);
        self.all_equal.take();
        if actions_changed && self.prefs.sort == 3 {
            self.sorted_as = None;
            self.full_order.clear();
        }
        self.refilter(plan);
    }

    /// Release all per-plan indexes, caches, and docked trees while preserving
    /// `self.prefs` and `self.totals` (needed for transfer progress/taskbar).
    pub fn release_plan_memory(&mut self) {
        self.external_dirs.take();
        self.plan_warnings.take();
        self.all_equal.take();
        self.has_alt_left = None;
        self.path_matches = None;
        self.sorted_as = None;
        self.full_order = Vec::new();
        self.indices = Vec::new();
        self.clear_marked();
        self.marked = Default::default();
        self.marked_sides = Default::default();
        self.dock = None;
        self.overview = Default::default();
        self.scoped = None;
        self.builder = Default::default();
        self.editor = Default::default();
        self.external = Default::default();
        self.properties_row = None;
        self.pending_refilter = false;
    }

    // A hidden monitor only needs totals for tray progress and conflict checks.
    // Build the newest plan's display indexes when the main window paints.
    pub fn prepare_plan(&mut self, totals: Totals, row_count: usize) {
        self.external_dirs.take();
        self.plan_warnings.take();
        self.totals = totals;
        self.all_equal.take();
        self.has_alt_left = None;
        self.path_matches = None;
        self.sorted_as = None;
        // A hidden monitor can replace a large plan with a much smaller one
        // without ever refiltering. Retain modest capacity for similar passes.
        let limit = row_count.saturating_mul(4).max(4096);
        for index in [&mut self.full_order, &mut self.indices] {
            index.clear();
            if index.capacity() > limit {
                *index = Vec::new();
            }
        }
        self.clear_marked();
        if self.marked.capacity() > 4096 {
            self.marked = Default::default();
        }
        if self.marked_sides.capacity() > 4096 {
            self.marked_sides = Default::default();
        }
        self.dock = None;
        self.pending_refilter = true;
    }

    pub fn ensure_filtered(&mut self, plan: &Plan) {
        if self.pending_refilter {
            self.refilter(plan);
        }
    }

    pub fn refilter(&mut self, plan: &Plan) {
        self.pending_refilter = false;
        self.dock = None;
        self.search_dirty_at = None;
        self.clear_marked();
        let key = self.sort_key();
        let reuse_order = self.sorted_as == Some(key)
            && (key.0 != 0 || key.2 != PathFormat::Relative || self.has_alt_left == Some(true));
        if !reuse_order {
            self.full_order.clear();
        } else if self.indices.len() == plan.rows.len() && self.full_order.is_empty() {
            std::mem::swap(&mut self.indices, &mut self.full_order);
        }
        self.indices.clear();
        self.counts = [0; 7];
        self.selected = 0;
        self.selectable = 0;
        let (query, query_ascii) = self.search_query();
        let compute_alt = self.has_alt_left.is_none();
        let mut has_alt_left = false;
        // A docked overview ignores the list scope. Cache path matches before
        // applying that scope so its next rebuild can share this search.
        if self.cached_matches(&query).is_none() {
            self.path_matches =
                if !query.is_empty() && (self.prefs.tree.docked || self.scope.is_none()) {
                    let mut hits = RowMask::new(plan.rows.len());
                    for (i, row) in plan.rows.iter().enumerate() {
                        if self.matches_path(row, &query, query_ascii) {
                            hits.insert(i);
                        }
                    }
                    Some((query.clone(), self.prefs.case_sensitive, hits))
                } else {
                    None
                };
        }
        let mut visible_rows = (!self.full_order.is_empty()).then(|| RowMask::new(plan.rows.len()));
        for (i, r) in plan.rows.iter().enumerate() {
            if compute_alt {
                has_alt_left |= r.path(0) != r.rel;
            }
            if self.scope.as_ref().is_some_and(|scope| !scope.contains(r)) {
                continue;
            }
            let category = if let Some((_, _, hits)) = &self.path_matches {
                if !hits.contains(i) {
                    continue;
                }
                self.category_for(r, "", true)
            } else {
                self.category_for(r, &query, query_ascii)
            };
            let Some(category) = category else {
                continue;
            };
            self.counts[0] += 1;
            self.counts[category] += 1;
            let active = r.active();
            self.counts[PENDING] += usize::from(active);
            if self.matches_category(category, active) {
                if let Some(mask) = &mut visible_rows {
                    mask.insert(i);
                } else {
                    self.indices.push(i);
                }
                self.selected += usize::from(active);
                self.selectable += (!r.omitted && r.action.target().is_some()) as usize;
            }
        }
        if compute_alt {
            self.has_alt_left = Some(has_alt_left);
        }
        if let Some(mask) = visible_rows {
            self.indices.extend(
                self.full_order
                    .iter()
                    .copied()
                    .filter(|&i| mask.contains(i)),
            );
        } else {
            self.sort_indices(plan, true);
        }
    }

    pub fn resort(&mut self, plan: &Plan) {
        self.anchor = None;
        self.cursor = None;
        let key = self.sort_key();
        if self.sorted_as == Some(key) {
            return;
        }
        if self.sorted_as == Some((key.0, !key.1, key.2)) {
            self.full_order.reverse();
            self.indices.reverse();
            self.sorted_as = Some(key);
            return;
        }
        self.full_order.clear();
        self.sort_indices(plan, false);
    }

    fn sort_indices(&mut self, plan: &Plan, index_ordered: bool) {
        let key = self.sort_key();
        let has_alt_left = self
            .has_alt_left
            .unwrap_or_else(|| plan.rows.iter().any(|r| r.path(0) != r.rel));
        if self.prefs.sort == 0
            && self.prefs.columns[0].path == PathFormat::Relative
            && !has_alt_left
        {
            if !index_ordered {
                self.indices.sort_unstable();
            }
            if self.prefs.desc {
                self.indices.reverse();
            }
            self.sorted_as = Some(key);
            return;
        }
        self.indices.sort_unstable_by(|a, b| {
            let (l, r) = (&plan.rows[*a], &plan.rows[*b]);
            let side = usize::from(matches!(self.prefs.sort, 4..=6 | 8));
            let m = |row: &Row| row.sides[side].as_ref().map(|s| s.modified);
            let size = |row: &Row| row.sides[side].as_ref().map(|s| s.size);
            let order = match self.prefs.sort {
                1 | 5 => size(l).cmp(&size(r)),
                2 | 6 => m(l).cmp(&m(r)),
                3 => l.action.cmp(&r.action),
                7 | 8 => l.path(side).extension().cmp(&r.path(side).extension()),
                _ => match self.prefs.columns[side].path {
                    PathFormat::Item => l.path(side).file_name().cmp(&r.path(side).file_name()),
                    PathFormat::Full => {
                        plan.pairs[l.pair].roots[side].cmp(&plan.pairs[r.pair].roots[side])
                    }
                    PathFormat::Relative => l.pair.cmp(&r.pair),
                },
            }
            .then_with(|| l.path(side).cmp(r.path(side)))
            .then_with(|| a.cmp(b));
            if self.prefs.desc {
                order.reverse()
            } else {
                order
            }
        });
        self.sorted_as = Some(key);
    }

    fn update_row(
        &mut self,
        plan: &mut Plan,
        pos: usize,
        index: usize,
        old_selected: bool,
        old_action: Action,
    ) {
        if self.search_dirty_at.is_some() {
            self.refresh(plan);
            return;
        }
        let r = &mut plan.rows[index];
        let new_selected = r.selected;
        let new_action = r.action;
        if old_selected == new_selected && old_action == new_action {
            return;
        }
        self.external_dirs.take();
        self.plan_warnings.take();
        self.clear_marked();

        let (query, query_ascii) = self.search_query();

        let new_totals = Totals::calculate(std::slice::from_ref(&*r));
        let new_active = r.active();
        let new_selectable = !r.omitted && r.action.target().is_some();
        let new_cat = self.category_for(&*r, &query, query_ascii);
        let (new_write, new_changes) = overview::Overview::row_write_changes(&*r);

        r.selected = old_selected;
        r.action = old_action;
        let old_totals = Totals::calculate(std::slice::from_ref(&*r));
        let old_active = r.active();
        let old_selectable = !r.omitted && r.action.target().is_some();
        let old_cat = self.category_for(&*r, &query, query_ascii);
        let (old_write, old_changes) = overview::Overview::row_write_changes(&*r);

        r.selected = new_selected;
        r.action = new_action;

        self.totals.count = self.totals.count.saturating_sub(old_totals.count) + new_totals.count;
        self.totals.bytes = self.totals.bytes.saturating_sub(old_totals.bytes) + new_totals.bytes;
        self.totals.remove =
            self.totals.remove.saturating_sub(old_totals.remove) + new_totals.remove;
        self.totals.moved = self.totals.moved.saturating_sub(old_totals.moved) + new_totals.moved;
        self.totals.replace =
            self.totals.replace.saturating_sub(old_totals.replace) + new_totals.replace;
        self.totals.right = self.totals.right.saturating_sub(old_totals.right) + new_totals.right;
        self.totals.left = self.totals.left.saturating_sub(old_totals.left) + new_totals.left;
        self.totals.conflicts =
            self.totals.conflicts.saturating_sub(old_totals.conflicts) + new_totals.conflicts;
        self.totals.omitted =
            self.totals.omitted.saturating_sub(old_totals.omitted) + new_totals.omitted;

        let Some(oc) = old_cat else {
            self.refresh(plan);
            return;
        };
        let stays_visible = new_cat.is_some_and(|nc| self.matches_category(nc, new_active));
        self.counts[PENDING] = self.counts[PENDING].saturating_sub(usize::from(old_active))
            + usize::from(new_cat.is_some() && new_active);
        match new_cat {
            Some(nc) if nc != oc => {
                self.counts[oc] = self.counts[oc].saturating_sub(1);
                self.counts[nc] += 1;
            }
            None => {
                self.counts[0] = self.counts[0].saturating_sub(1);
                self.counts[oc] = self.counts[oc].saturating_sub(1);
            }
            _ => {}
        }

        if self.prefs.sort == 3 && old_action != new_action {
            self.full_order.clear();
        }
        if stays_visible {
            self.selected =
                self.selected.saturating_sub(usize::from(old_active)) + usize::from(new_active);
            self.selectable = self.selectable.saturating_sub(usize::from(old_selectable))
                + usize::from(new_selectable);
            if self.dock.as_mut().is_some_and(|dock| {
                !dock.update_row_write(
                    &plan.rows[index],
                    old_write,
                    old_changes,
                    new_write,
                    new_changes,
                )
            }) {
                self.dock = None;
            }
            if self.prefs.sort == 3 && old_action != new_action {
                self.sorted_as = None;
                self.resort(plan);
            }
        } else {
            self.selected = self.selected.saturating_sub(usize::from(old_active));
            self.selectable = self.selectable.saturating_sub(usize::from(old_selectable));
            let removed = if self.indices.get(pos) == Some(&index) {
                self.indices.remove(pos);
                true
            } else if let Some(p) = self.indices.iter().position(|&id| id == index) {
                self.indices.remove(p);
                true
            } else {
                false
            };
            if removed {
                let max = self.indices.len().checked_sub(1);
                self.anchor = self.anchor.and_then(|a| max.map(|m| a.min(m)));
                self.cursor = self.cursor.and_then(|c| max.map(|m| c.min(m)));
            }
            self.dock = None;
        }
    }
}

impl Desktop {
    pub(super) fn result_panel(&mut self, ui: &mut Ui<'_>, keys: bool, dock: f32) {
        let t = ui.theme();
        let available = ui.window_size().0 - dock - self.sidebar_width();
        let compact = available < 1010. || (available < 1160. && self.results.counts[0] >= 1000);
        ui.column()
            .fill()
            .bg(t.background)
            .overflow_hidden()
            .children(|ui| {
                if let Some(w) = &mut self.work
                    && (!w.live || self.plan.is_none())
                {
                    w.meter.show(
                        ui,
                        &w.progress,
                        self.results.totals,
                        w.start,
                        &self.status,
                        w.syncing,
                        &mut self.sync_post_action,
                    );
                    return;
                }
                if self.plan.is_none() {
                    self.folder_panes(ui);
                    return;
                }
                let mut refresh = false;
                let mut refilter = false;
                let mut resort = false;
                let browse = self.job().browse_only();
                let mut searching = false;
                let mut step = false;
                ui.row()
                    .w_fill()
                    .px(7)
                    .gap(if compact { 2 } else { 5 })
                    .h(35)
                    .children(|ui| {
                        let v = &mut self.results;
                        if browse {
                            ui.row().px(6).gap(5).items_center().children(|ui| {
                                ui.icon(I::FolderOpen).size(15).text_color(t.accent);
                                ui.text(tr("单侧浏览"))
                                    .text_size(12)
                                    .font_medium()
                                    .text_color(t.accent);
                            });
                        } else {
                            let toggle_tip = Cmd::Toggle.hint(ui, "切换差异与操作视图");
                            let toggle = ui
                                .button(if v.actions {
                                    tr("操作")
                                } else {
                                    tr("差异")
                                })
                                .icon(if v.actions { I::List } else { I::SplitView })
                                .icon_end(I::ChevronDown)
                                .small()
                                .ghost()
                                .tooltip(toggle_tip)
                                .response();
                            ui.dropdown_menu(&toggle).children(|ui| {
                                for (i, name) in [tr("差异视图"), tr("操作视图")].iter().enumerate()
                                {
                                    if ui.menu_item(name).checked(v.actions == (i == 1)).clicked()
                                        && v.actions != (i == 1)
                                    {
                                        v.toggle();
                                        refilter = true;
                                    }
                                }
                            });
                        }
                        ui.row().w(1).h(17).bg(t.border);
                        let labels = if browse {
                            [
                                tr("全部"),
                                tr("文件"),
                                tr("文件夹"),
                                tr("链接"),
                                tr("冲突"),
                                tr("已排除"),
                            ]
                        } else if v.actions {
                            [
                                tr("全部"),
                                tr("向右"),
                                tr("向左"),
                                tr("删除"),
                                tr("冲突"),
                                tr("跳过"),
                            ]
                        } else {
                            [
                                tr("全部"),
                                tr("仅左侧"),
                                tr("仅右侧"),
                                tr("不同"),
                                tr("冲突"),
                                tr("相同"),
                            ]
                        };
                        let pending = (!browse).then(|| (PENDING, tr("待同步")));
                        for (i, label) in std::iter::once((0, labels[0]))
                            .chain(pending)
                            .chain(labels.into_iter().enumerate().skip(1))
                        {
                            let selected = if i == 0 {
                                v.category_mask == 0 && v.category == 0
                            } else if v.category_mask != 0 {
                                (v.category_mask & (1u8 << i)) != 0
                            } else {
                                i == v.category
                            };
                            let c = if selected {
                                t.accent
                            } else if v.counts[i] == 0 {
                                t.muted_foreground
                            } else {
                                t.foreground
                            };
                            let col = [
                                t.accent,
                                t.accent,
                                green(t),
                                orange(t),
                                t.danger,
                                t.muted_foreground,
                                t.accent,
                            ][i];
                            let (_, r) = ui
                                .row()
                                .px(if compact { 6 } else { 8 })
                                .h(26)
                                .gap(5)
                                .rounded(4)
                                .bg(if selected {
                                    t.accent.alpha(0.11)
                                } else {
                                    t.background
                                })
                                .hover(|s| {
                                    s.bg(t.accent.alpha(if selected { 0.15 } else { 0.065 }))
                                })
                                .active(|s| s.bg(t.accent.alpha(0.18)))
                                .children_with_response(|ui| {
                                    ui.text(label).text_size(13).font_medium().text_color(c);
                                    if selected || !compact {
                                        let ink = if selected {
                                            t.accent
                                        } else if v.counts[i] > 0 {
                                            col
                                        } else {
                                            t.muted_foreground
                                        };
                                        ui.text(v.counts[i])
                                            .text_size(12)
                                            .font_medium()
                                            .text_color(ink);
                                    }
                                });
                            if r.hovered() {
                                ui.set_cursor(cpui::CursorIcon::Pointer);
                                ui.tooltip(
                                    &r,
                                    if i == 0 {
                                        tf("显示全部 {0} 项", &[&v.counts[0]])
                                    } else {
                                        tf(
                                            "{0} {1} 项，按住 Ctrl 或右键可多选",
                                            &[&label, &v.counts[i]],
                                        )
                                    },
                                );
                            }
                            let multi = r.secondary_clicked()
                                || (r.clicked() && (ui.input().command || ui.input().shift));
                            if i == 0 && r.clicked() && !selected {
                                v.category = 0;
                                v.category_mask = 0;
                                refilter = true;
                            } else if i > 0 && multi {
                                if v.category_mask == 0 && v.category > 0 {
                                    v.category_mask = 1u8 << v.category;
                                }
                                v.category_mask ^= 1u8 << i;
                                v.category = 0;
                                refilter = true;
                            } else if i > 0 && r.clicked() {
                                v.category_mask = 0;
                                v.category = if selected { 0 } else { i };
                                refilter = true;
                            }
                        }
                        ui.spacer();
                        let tip = Cmd::Tree.hint(ui, "目录概览");
                        if let Some(plan) = &self.plan
                            && self.work.is_none()
                            && ui
                                .button(tr("目录"))
                                .small()
                                .ghost()
                                .icon(I::ListTree)
                                .when(compact, |b| b.icon_only())
                                .tooltip(tip)
                                .clicked()
                        {
                            v.open_overview(ui, plan);
                        }
                        let tools = ui
                            .button(tr("视图与导出"))
                            .icon(I::Settings)
                            .icon_only()
                            .small()
                            .ghost()
                            .tooltip(tr("列与显示设置、排除项和导出 CSV"))
                            .response();
                        ui.dropdown_menu(&tools).children(|ui| {
                            if ui
                                .menu_item(tr("结果显示与搜索设置"))
                                .icon(I::Settings)
                                .disabled(self.plan.is_none() || self.work.is_some())
                                .clicked()
                            {
                                ui.open_dialog("view-options");
                            }
                            if let Some(plan) = &self.plan
                                && ui
                                    .menu_item(tf("已排除的项目（{0}）", &[&plan.excluded.len()]))
                                    .icon(I::Filter)
                                    .disabled(self.work.is_some())
                                    .clicked()
                            {
                                self.exclusions = Default::default();
                                self.exclusions.rebuild(plan);
                                ui.open_dialog("excluded");
                            }
                            ui.menu_separator();
                            if ui
                                .menu_item(tr("导出比较结果 CSV"))
                                .icon(I::Download)
                                .disabled(self.plan.is_none() || self.pending_csv.is_some())
                                .clicked()
                                && let Some(plan) = &self.plan
                            {
                                match plan.prepare_csv() {
                                    Ok(write) => self.pending_csv = Some(Box::new(write)),
                                    Err(e) => {
                                        ui.toast(error_text("导出失败：{0}", &e)).danger();
                                        return;
                                    }
                                }
                                ui.show_file_dialog(
                                    "csv",
                                    FileDialog::save_file()
                                        .file_name("comparison.csv")
                                        .filter("CSV", &["csv"]),
                                );
                            }
                        });
                        let find_next = keys && (ui.action(Cmd::Next) || ui.action(Cmd::Previous));
                        let focus = keys
                            && (ui.action(Cmd::Find) || (find_next && v.query.trim().is_empty()));
                        let placeholder = if compact {
                            tr("搜索文件").into()
                        } else {
                            Cmd::Find.button(ui, "搜索文件")
                        };
                        let search = ui
                            .text_input(&mut v.query)
                            .placeholder(placeholder)
                            .icon(I::Search)
                            .clearable()
                            .w(if compact { 141 } else { 176 })
                            .h(30)
                            .response();
                        if search.changed() {
                            let large = self
                                .plan
                                .as_ref()
                                .is_some_and(|p| p.rows.len() > SEARCH_DEBOUNCE_ROWS);
                            if large && !v.query.trim().is_empty() {
                                v.search_dirty_at = Some(Instant::now());
                            } else {
                                v.search_dirty_at = None;
                                refilter = true;
                            }
                        }
                        searching = search.focused() || focus;
                        if focus {
                            ui.focus(&search);
                        }
                        if !v.query.trim().is_empty()
                            && (find_next || (keys && ui.key_pressed_on(&search, Key::Enter)))
                        {
                            if v.search_dirty_at.take().is_some() {
                                refilter = true;
                            }
                            step = true;
                            ui.clear_focus();
                        }
                        if searching && keys && ui.key_pressed(Key::Escape) {
                            v.query.clear();
                            v.search_dirty_at = None;
                            ui.clear_focus();
                            refilter = true;
                        }
                    });
                line(ui);
                let v = &mut self.results;
                let filtered = !browse && v.prefs.filtered(v.actions);
                let hidden = v.hidden_actions();
                if v.scope.is_some() || filtered || hidden > 0 {
                    ui.row()
                        .w_fill()
                        .px(12)
                        .gap(6)
                        .h(36)
                        .bg(t.accent.alpha(0.055))
                        .children(|ui| {
                            let label = if let Some(scope) = &v.scope {
                                ui.icon(I::FolderOpen).size(15).text_color(t.accent);
                                scope.label()
                            } else {
                                ui.icon(I::Filter).size(15).text_color(t.accent);
                                tf(
                                    "显示 {0} / {1} 项",
                                    &[&v.indices.len(), &self.plan.as_ref().unwrap().rows.len()],
                                )
                            };
                            ui.text(&label)
                                .w_fill()
                                .truncate()
                                .tooltip(&label)
                                .text_size(13);
                            if hidden > 0 {
                                ui.text(tf("另有 {0} 项已勾选但被筛选隐藏", &[&hidden]))
                                    .text_size(12)
                                    .text_color(orange(t));
                                if let Some(plan) = &mut self.plan
                                    && ui
                                        .button(tf("仅同步可见的 {0} 项", &[&v.selected]))
                                        .small()
                                        .outline()
                                        .disabled(self.work.is_some() || v.selected == 0)
                                        .tooltip(tr("仅同步当前列表里显示的勾选项目"))
                                        .clicked()
                                {
                                    v.confirm_scope(ui, plan, true);
                                }
                            }
                            if filtered
                                && ui
                                    .button(tr("调整"))
                                    .small()
                                    .ghost()
                                    .disabled(self.work.is_some())
                                    .clicked()
                            {
                                ui.open_dialog("view-options");
                            }
                            if v.scope.is_some() {
                                if let Some(plan) = &self.plan
                                    && ui
                                        .button(tr("修改范围"))
                                        .small()
                                        .ghost()
                                        .disabled(self.work.is_some())
                                        .clicked()
                                {
                                    v.open_overview(ui, plan);
                                }
                                if ui
                                    .button(tr("清除范围"))
                                    .icon(I::Close)
                                    .small()
                                    .ghost()
                                    .clicked()
                                {
                                    v.scope = None;
                                    refilter = true;
                                }
                            } else if ui
                                .button(tr("清除筛选"))
                                .icon(I::Close)
                                .small()
                                .ghost()
                                .clicked()
                            {
                                v.category = 0;
                                v.category_mask = 0;
                                v.query.clear();
                                v.search_dirty_at = None;
                                v.prefs.hidden.fill(false);
                                refilter = true;
                            }
                        });
                    line(ui);
                }
                if v.totals.omitted > 0
                    && let Some(plan) = &mut self.plan
                {
                    ui.row()
                        .w_fill()
                        .px(14)
                        .h(35)
                        .gap(7)
                        .bg(t.accent.alpha(0.055))
                        .children(|ui| {
                            ui.icon(I::Filter).size(14).text_color(t.accent);
                            ui.text(tf("临时排除 {0} 项", &[&v.totals.omitted]))
                                .text_size(13)
                                .font_medium()
                                .text_color(t.accent);
                            ui.text(tr("重新比较后恢复")).muted().text_size(12);
                            ui.spacer();
                            if ui
                                .button(if v.prefs.hidden[2] {
                                    tr("显示排除项")
                                } else {
                                    tr("隐藏排除项")
                                })
                                .small()
                                .ghost()
                                .clicked()
                            {
                                v.prefs.hidden[2] = !v.prefs.hidden[2];
                                refilter = true;
                            }
                            if ui
                                .button(tr("全部恢复"))
                                .icon(I::Undo)
                                .small()
                                .ghost()
                                .clicked()
                            {
                                plan.filter_selection(&v.marked, Selection::Reset);
                                refresh = true;
                            }
                        });
                    line(ui);
                }
                let mut change_all = None;
                let single = self.plan.as_ref().and_then(|plan| {
                    let empty = plan.pairs.first()?.empty_side?;
                    plan.pairs
                        .iter()
                        .all(|pair| pair.empty_side == Some(empty))
                        .then_some(1 - empty)
                });
                let width = if single.is_some() {
                    available - 84.
                } else {
                    (available - 122. - action_width() as f32) / 2.
                };
                v.resize_columns(ui, width);
                let layout = TableLayout {
                    single,
                    icons: !v.prefs.hide_icons,
                    columns: v.prefs.columns.map(|c| c.fit(width)),
                    multiple: self.plan.as_ref().is_some_and(|p| p.pairs.len() > 1),
                };
                ui.row()
                    .w_fill()
                    .h(29)
                    .bg(t.muted)
                    .px(12)
                    .gap(9)
                    .children(|ui| {
                        if single.is_some() {
                            ui.icon(I::FolderOpen).size(16).text_color(t.accent);
                            resort |= v.headers(ui, &layout);
                            return;
                        }
                        let mut all = v.selectable != 0 && v.selected == v.selectable;
                        let partial = !all && v.selected != 0;
                        if ui
                            .checkbox(&mut all, "")
                            .aria_label(tr("选择当前视图中的所有操作"))
                            .indeterminate(partial)
                            .disabled(v.selectable == 0 || self.work.is_some())
                            .tooltip(tr("选择当前视图中的所有操作"))
                            .changed()
                        {
                            change_all = Some(all)
                        }
                        resort |= v.headers(ui, &layout);
                    });
                line(ui);
                if let Some(at) = v.search_dirty_at {
                    let elapsed = at.elapsed();
                    if elapsed >= SEARCH_DEBOUNCE_DELAY {
                        v.search_dirty_at = None;
                        refilter = true;
                    } else {
                        ui.request_repaint_after(SEARCH_DEBOUNCE_DELAY - elapsed);
                    }
                }
                if let Some(plan) = &mut self.plan {
                    if let Some(on) = change_all {
                        for &i in &v.indices {
                            let r = &mut plan.rows[i];
                            if !r.omitted {
                                r.selected = on && r.action.target().is_some();
                            }
                        }
                        refresh = true
                    }
                    if refresh {
                        v.recalculate(plan, false);
                    } else if refilter {
                        v.refilter(plan);
                    } else if resort {
                        v.resort(plan);
                    }
                    if v.indices.is_empty() {
                        ui.column().fill().center().gap(9).children(|ui| {
                            ui.icon(I::Inbox).size(34).text_color(t.muted_foreground);
                            ui.text(if plan.rows.is_empty() {
                                tr("没有可比较的项目")
                            } else if v.category == PENDING && v.totals.count == 0 {
                                if v.totals.conflicts > 0 {
                                    tr("暂无待同步项，请查看冲突")
                                } else {
                                    tr("没有待同步的项目")
                                }
                            } else {
                                tr("没有符合条件的文件")
                            })
                            .muted();
                            if plan.rows.is_empty() && !plan.excluded.is_empty() {
                                if ui
                                    .button(tf("查看排除项（{0}）", &[&plan.excluded.len()]))
                                    .disabled(self.work.is_some())
                                    .icon(I::Filter)
                                    .clicked()
                                {
                                    self.exclusions = Default::default();
                                    self.exclusions.rebuild(plan);
                                    ui.open_dialog("excluded");
                                }
                            } else if !plan.rows.is_empty()
                                && ui.button(tr("清除筛选")).icon(I::Close).clicked()
                            {
                                v.category = 0;
                                v.category_mask = 0;
                                v.query.clear();
                                v.search_dirty_at = None;
                                v.prefs.hidden.fill(false);
                                v.scope = None;
                                v.refilter(plan);
                            }
                        });
                    } else {
                        let mut jump = if step {
                            v.next_match(
                                ui.action(Cmd::Previous)
                                    || (!ui.action(Cmd::Next) && ui.input().shift),
                            )
                        } else {
                            v.jump.take()
                        };
                        if keys
                            && !searching
                            && self.work.is_none()
                            && !ui.input().command
                            && !v.indices.is_empty()
                        {
                            let nav_key = [
                                Key::Down,
                                Key::Up,
                                Key::Home,
                                Key::End,
                                Key::PageDown,
                                Key::PageUp,
                            ]
                            .into_iter()
                            .find(|&key| {
                                ui.shortcut_pressed(Shortcut::new(key))
                                    || ui.shortcut_pressed(Shortcut::new(key).shift())
                            });
                            if let Some(key) = nav_key {
                                jump = v.move_cursor(key, ui.input().shift);
                            }
                        }
                        let mut changed = false;
                        let mut single_change: Option<(usize, usize, bool, Action)> = None;
                        let mut multi_change = false;
                        let mut folder_selection = None;
                        let mut filter = None;
                        let mut double_clicked_row: Option<(usize, usize)> = None;
                        let apps_snapshot = &self.settings.external_apps;
                        let default_diff = self.settings.default_diff_app;
                        if keys
                            && !searching
                            && ui.action(Cmd::Properties)
                            && let Some(&id) = v.marked.iter().next()
                        {
                            v.properties_row = Some(id);
                            ui.open_dialog("file-properties");
                        }
                        ui.column()
                            .fill()
                            .disabled(self.work.is_some())
                            .children(|ui| {
                                let list =
                                    ui.list(v.indices.len())
                                        .row_height(28)
                                        .fill()
                                        .show(|ui, i| {
                                            let index = v.indices[i];
                                            let r = &mut plan.rows[index];
                                            let old_selected = r.selected;
                                            let old_action = r.action;
                                            let marked_count = if v.marked.contains(&index) {
                                                v.marked.len()
                                            } else {
                                                1
                                            };
                                            let hit = show_row(
                                                ui,
                                                r,
                                                &plan.pairs[r.pair].roots,
                                                &layout,
                                                i,
                                                v.marked.contains(&index).then(|| {
                                                    v.marked_sides
                                                        .get(&index)
                                                        .copied()
                                                        .unwrap_or(v.side)
                                                }),
                                                marked_count,
                                                apps_snapshot,
                                            );
                                            if hit.changed {
                                                changed = true;
                                                if single_change.is_none() && !multi_change {
                                                    single_change =
                                                        Some((i, index, old_selected, old_action));
                                                } else {
                                                    multi_change = true;
                                                }
                                            }
                                            if let Some(side) = hit.menu_side {
                                                v.menu_side = side;
                                            }
                                            if let Some(mode) = hit.command {
                                                filter = Some((index, mode));
                                            }
                                            if let Some(side) = hit.double_click {
                                                double_clicked_row = Some((index, side));
                                            } else if let Some(side) = hit.pick {
                                                v.side = side;
                                                v.mark(i, ui.input().shift, ui.input().command);
                                            }
                                            if r.is_dir() && old_selected != r.selected {
                                                folder_selection = Some((
                                                    r.pair,
                                                    r.path(0).to_owned(),
                                                    r.path(1).to_owned(),
                                                    r.selected,
                                                ));
                                            }
                                        });
                                if let Some(i) = jump {
                                    ui.scroll_to_row(&list, i);
                                }
                            });
                        let had_folder = folder_selection.is_some();
                        if let Some((pair, path0, path1, selected)) = folder_selection {
                            for &idx in &v.indices {
                                let r = &mut plan.rows[idx];
                                if r.pair == pair
                                    && !r.omitted
                                    && r.selected != selected
                                    && r.action.target().is_some()
                                    && (r.path(0).starts_with(&path0)
                                        || r.path(1).starts_with(&path1))
                                {
                                    r.selected = selected;
                                }
                            }
                        }
                        let had_filter = filter.is_some();
                        if let Some((id, mode)) = filter {
                            v.highlighted_sides.take();
                            if !v.marked.contains(&id) {
                                v.clear_marked();
                                v.marked.insert(id);
                            }
                            let multi = v.marked.len() > 1;
                            let menu_preferred = if multi && !v.marked_sides.is_empty() {
                                v.side
                            } else {
                                v.menu_side
                            };
                            match mode {
                                RowCommand::External => {
                                    if !multi {
                                        v.side = v.menu_side;
                                        v.marked_sides.insert(id, v.side);
                                    }
                                    v.external_apps_with_side(ui, plan, menu_preferred);
                                }
                                RowCommand::Filter(mode) => v.apply_filter(plan, mode),
                                RowCommand::Copy => {
                                    if !multi {
                                        v.side = v.menu_side;
                                        v.marked_sides.insert(id, v.side);
                                    }
                                    v.copy_to.open(
                                        ui,
                                        plan,
                                        &v.marked,
                                        &v.marked_sides,
                                        menu_preferred,
                                    );
                                }
                                RowCommand::Edit(mode) => {
                                    let side_mismatch = multi
                                        && v.marked.iter().any(|r| {
                                            v.marked_sides.get(r).copied().unwrap_or(v.side)
                                                != v.menu_side
                                        });
                                    if !multi {
                                        v.side = v.menu_side;
                                        v.marked_sides.insert(id, v.side);
                                    }
                                    v.edit_files_with_side(
                                        ui,
                                        plan,
                                        mode,
                                        menu_preferred,
                                        self.settings.confirm.delete || side_mismatch,
                                    );
                                }
                                RowCommand::PermanentExclude => {
                                    v.builder.open(ui, plan, &v.marked);
                                }
                                RowCommand::Properties => {
                                    v.properties_row = Some(id);
                                    ui.open_dialog("file-properties");
                                }
                                RowCommand::RunApp(app_idx) => {
                                    if let Some((_, cmd)) = apps_snapshot.get(app_idx) {
                                        if !multi {
                                            v.side = v.menu_side;
                                            v.marked_sides.insert(id, v.side);
                                        }
                                        let (items, sources) =
                                            v.collect_external_with_side(plan, menu_preferred);
                                        if !items.is_empty() {
                                            let remote = !sources.is_empty()
                                                || items.iter().any(|[p0, p1]| {
                                                    engine::remote::is_path(p0)
                                                        || engine::remote::is_path(p1)
                                                });
                                            if self.settings.confirm.external
                                                || items.len() > 8
                                                || remote
                                            {
                                                v.external.open_with_app(
                                                    ui,
                                                    items,
                                                    sources,
                                                    app_idx,
                                                    apps_snapshot,
                                                );
                                            } else {
                                                match crate::external::prepare(
                                                    Some(cmd.as_str()),
                                                    &items,
                                                    Default::default(),
                                                    Arc::new(Progress::default()),
                                                )
                                                .and_then(crate::external::Prepared::launch)
                                                {
                                                    Ok(()) => (),
                                                    Err(e) => {
                                                        ui.toast(error_text("启动失败：{0}", &e))
                                                            .danger();
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        if let Some((id, clicked_side)) = double_clicked_row {
                            let r = &plan.rows[id];
                            let roots = &plan.pairs[r.pair].roots;
                            let both_local_files = !r.is_dir()
                                && r.sides[0].is_some()
                                && r.sides[1].is_some()
                                && !engine::remote::is_path(&roots[0])
                                && !engine::remote::is_path(&roots[1]);
                            if both_local_files
                                && let Some(app_idx) = default_diff
                                && let Some((_, cmd)) = apps_snapshot.get(app_idx)
                            {
                                let p0 = roots[0].join(r.path(0));
                                let p1 = roots[1].join(r.path(1));
                                if self.settings.confirm.external {
                                    v.external.open_with_app(
                                        ui,
                                        vec![[p0, p1]],
                                        Default::default(),
                                        app_idx,
                                        apps_snapshot,
                                    );
                                } else if let Err(e) = crate::external::prepare(
                                    Some(cmd.as_str()),
                                    &[[p0, p1]],
                                    Default::default(),
                                    Arc::new(Progress::default()),
                                )
                                .and_then(crate::external::Prepared::launch)
                                {
                                    ui.toast(error_text("启动对比工具失败：{0}", &e)).danger();
                                }
                            } else {
                                let side = if r.sides[clicked_side].is_some() {
                                    clicked_side
                                } else {
                                    1 - clicked_side
                                };
                                if r.sides[side].is_some() {
                                    if engine::remote::is_path(&roots[side]) {
                                        v.clear_marked();
                                        v.marked.insert(id);
                                        v.side = side;
                                        v.marked_sides.insert(id, side);
                                        v.external_apps(ui, plan);
                                    } else {
                                        let target = roots[side].join(r.path(side));
                                        if let Err(e) = crate::safety::open_detached_clean(&target)
                                        {
                                            ui.toast(error_text("打开失败：{0}", &e)).danger();
                                        }
                                    }
                                }
                            }
                        }
                        if changed {
                            if !had_folder
                                && !had_filter
                                && !multi_change
                                && let Some((pos, index, old_selected, old_action)) = single_change
                            {
                                v.update_row(plan, pos, index, old_selected, old_action);
                            } else {
                                v.recalculate(plan, true);
                            }
                        }
                    }
                    if self.work.is_none()
                        && v.toolbar(
                            ui,
                            plan,
                            keys && !searching && !step,
                            self.settings.confirm.delete,
                        )
                    {
                        v.recalculate(plan, true)
                    }
                    if let Some(prop_id) = v.properties_row
                        && let Some(r) = plan.rows.get(prop_id)
                    {
                        let roots = &plan.pairs[r.pair].roots;
                        ui.dialog("file-properties")
                            .title(tr("文件属性"))
                            .children(|ui| {
                                let t = ui.theme();
                                ui.text(r.rel.display().to_string())
                                    .font_semibold()
                                    .w_fill()
                                    .truncate();
                                let diff_text = match r.diff {
                                    Diff::Equal => tr("相同"),
                                    Diff::OnlyLeft => tr("仅左侧"),
                                    Diff::OnlyRight => tr("仅右侧"),
                                    Diff::NewLeft => tr("左侧较新"),
                                    Diff::NewRight => tr("右侧较新"),
                                    Diff::Different => tr("内容不同"),
                                    Diff::Moved => tr("移动"),
                                    Diff::Rename => tr("更名"),
                                    Diff::Type => tr("类型冲突"),
                                    Diff::Ambiguous => tr("名称歧义"),
                                };
                                ui.text(tf(
                                    "差异状态：{0}    当前操作：{1}",
                                    &[&diff_text, &tr(r.label(r.action))],
                                ))
                                .muted()
                                .text_size(13);
                                line(ui);
                                for (side, title) in [(0, tr("左侧")), (1, tr("右侧"))] {
                                    ui.column()
                                        .w_fill()
                                        .p(10)
                                        .gap(4)
                                        .rounded(4)
                                        .bg(t.muted)
                                        .children(|ui| {
                                            ui.text(title).font_semibold().text_size(13);
                                            if let Some(m) = &r.sides[side] {
                                                let full = roots[side].join(r.path(side));
                                                let full_str = path_text(&full);
                                                ui.text(&full_str)
                                                    .text_size(12)
                                                    .w_fill()
                                                    .truncate()
                                                    .tooltip(&full_str);
                                                let kind = if let Some(target) = m.link_target() {
                                                    tf("符号链接 → {0}", &[&path_label(target)])
                                                } else if m.dir {
                                                    tr("文件夹").into()
                                                } else {
                                                    tf(
                                                        "文件（{0}，{1} 字节）",
                                                        &[&ByteSize(m.size), &m.size],
                                                    )
                                                };
                                                ui.text(kind).text_size(12).muted();
                                                let modified = m
                                                    .local_time()
                                                    .map(|t| {
                                                        t.format("%Y-%m-%d %H:%M:%S%.f").to_string()
                                                    })
                                                    .unwrap_or_else(|| tr("时间超出范围").into());
                                                ui.text(tf("修改时间：{0}", &[&modified]))
                                                    .text_size(12)
                                                    .muted();
                                            } else {
                                                ui.text(tr("此侧不存在")).muted().text_size(12);
                                            }
                                        });
                                }
                                ui.row().w_fill().justify_end().children(|ui| {
                                    if ui.button(tr("关闭")).primary().clicked() {
                                        ui.close_dialog("file-properties");
                                    }
                                });
                            });
                    }
                }
            });
        if let Some(edit) = self.results.column_edit.take()
            && self.work.is_none()
            && let Some(plan) = &mut self.plan
        {
            let scale = self.scale;
            let mut columns = plan.job.columns_at(scale);
            edit.apply(self.results.prefs.columns, &mut columns);
            plan.job.save_columns(scale, columns);
            self.edit().save_columns(scale, columns);
            self.changed();
        }
    }

    fn folder_panes(&mut self, ui: &mut Ui<'_>) {
        let t = ui.theme();
        let task_idx = self.settings.selected;
        let pair_idx = self.pair;
        let browse = self.job().browse_only();
        let missing = self.missing_path();
        let pair_count = self.job().pairs.len();
        let mode = self.job().mode_for(pair_idx);
        let protection = self.job().protection_for(pair_idx).deletion;
        let left_path = self.job().pairs[pair_idx].left.clone();
        let right_path = self.job().pairs[pair_idx].right.clone();
        let filled = [!left_path.trim().is_empty(), !right_path.trim().is_empty()];
        let ready_to_compare = !browse && missing.is_none();
        let hovering = ui.files_hovering();
        let right = self.drop_right(ui);
        let mut pick: Option<(bool, &'static str)> = None;
        let mut pick_peer: Option<bool> = None;
        let mut pick_remote: Option<bool> = None;
        let mut start_compare = false;
        let mut jump_pair: Option<usize> = None;

        ui.column().fill().children(|ui| {
            if ready_to_compare && !hovering {
                let left_name = short_folder_label(&left_path);
                let right_name = short_folder_label(&right_path);
                let (dir_icon, dir_color, mode_name, mode_desc) = match mode {
                    Mode::TwoWay => (
                        I::ArrowLeftRight,
                        t.accent,
                        tr("双向同步"),
                        tr("双向同步新增、修改与删除，冲突项将交由你决定。"),
                    ),
                    Mode::Mirror => (
                        I::ArrowRight,
                        orange(t),
                        tr("向右镜像"),
                        tr("将右侧同步为与左侧完全一致，会覆盖差异并删除右侧多余项。"),
                    ),
                    Mode::Reverse => (
                        I::ArrowLeft,
                        orange(t),
                        tr("向左镜像"),
                        tr("将左侧同步为与右侧完全一致，会覆盖差异并删除左侧多余项。"),
                    ),
                    Mode::Update => (
                        I::ArrowRight,
                        t.accent,
                        tr("向右更新"),
                        tr("将左侧新增和修改复制到右侧，保留右侧已有文件，不执行删除。"),
                    ),
                    Mode::Custom => (
                        I::ArrowLeftRight,
                        t.accent,
                        tr("按文件差异自定义"),
                        tr("按自定义差异规则决定每类文件的同步方向。"),
                    ),
                    Mode::Changes => (
                        I::ArrowLeftRight,
                        t.accent,
                        tr("按历史变更自定义"),
                        tr("按上次同步后的新增、修改与删除记录决定同步方向。"),
                    ),
                };
                ui.column().fill().center().p(24).children(|ui| {
                    ui.column()
                        .w(540)
                        .p(24)
                        .gap(14)
                        .rounded(10)
                        .border(1, t.border)
                        .bg(t.muted.alpha(0.35))
                        .items_center()
                        .children(|ui| {
                            ui.row()
                                .w_fill()
                                .px(14)
                                .py(10)
                                .gap(10)
                                .rounded(6)
                                .bg(t.background)
                                .border(1, t.border)
                                .items_center()
                                .children(|ui| {
                                    ui.row().w(214).center().gap(6).children(|ui| {
                                        ui.icon(I::Folder).size(16).text_color(t.accent);
                                        ui.text(&left_name)
                                            .font_semibold()
                                            .text_size(13)
                                            .truncate()
                                            .tooltip(path_label(&left_path));
                                    });
                                    ui.icon(dir_icon).size(16).text_color(dir_color);
                                    ui.row().w(214).center().gap(6).children(|ui| {
                                        ui.icon(I::Folder).size(16).text_color(green(t));
                                        ui.text(&right_name)
                                            .font_semibold()
                                            .text_size(13)
                                            .truncate()
                                            .tooltip(path_label(&right_path));
                                    });
                                });
                            ui.row().gap(8).items_center().children(|ui| {
                                ui.text(mode_name)
                                    .font_semibold()
                                    .text_size(13)
                                    .text_color(dir_color);
                                ui.row().w(1).h(12).bg(t.border_strong);
                                let safe = protection != Deletion::Permanent;
                                ui.icon(if safe { I::ShieldCheck } else { I::Warning })
                                    .size(14)
                                    .text_color(if safe { green(t) } else { t.danger });
                                ui.text(tr(protection.label()))
                                    .text_size(13)
                                    .text_color(if safe { t.muted_foreground } else { t.danger });
                                if pair_count > 1 {
                                    ui.row().w(1).h(12).bg(t.border_strong);
                                    ui.text(tf("共 {0} 组文件夹", &[&pair_count]))
                                        .text_size(12)
                                        .muted();
                                }
                            });
                            ui.text(mode_desc).text_size(13).muted();
                            if ui
                                .button(Cmd::Compare.button(ui, "开始比较"))
                                .icon(I::Compare)
                                .large()
                                .primary()
                                .clicked()
                            {
                                start_compare = true;
                            }
                            ui.text(tr("比较仅读取文件信息，不会修改或删除任何文件。"))
                                .text_size(12)
                                .muted();
                        });
                });
            } else if let Some((miss_idx, miss_left)) = missing
                && miss_idx != pair_idx
                && !hovering
            {
                ui.column().fill().center().p(24).children(|ui| {
                    ui.column()
                        .w(460)
                        .p(24)
                        .gap(12)
                        .rounded(10)
                        .border(1, orange(t).alpha(0.35))
                        .bg(orange(t).alpha(0.06))
                        .items_center()
                        .children(|ui| {
                            ui.icon(I::Warning).size(28).text_color(orange(t));
                            ui.text(tf(
                                "第 {0} 组的{1}侧文件夹尚未选择",
                                &[
                                    &(miss_idx + 1),
                                    &if miss_left { tr("左") } else { tr("右") },
                                ],
                            ))
                            .font_semibold()
                            .text_size(15);
                            ui.text(tr("补全全部文件夹对的路径后即可开始比较。"))
                                .text_size(13)
                                .muted();
                            if ui
                                .button(tf("前往第 {0} 组", &[&(miss_idx + 1)]))
                                .primary()
                                .clicked()
                            {
                                jump_pair = Some(miss_idx);
                            }
                        });
                });
            } else {
                ui.row().fill().children(|ui| {
                    for (side, ready) in filled.into_iter().enumerate() {
                        let left = side == 0;
                        if !left {
                            ui.column().w(1).h_fill().bg(t.border);
                        }
                        let color = if left { t.accent } else { green(t) };
                        let target = hovering && left != right;
                        let label = tr(if left {
                            "选择左侧文件夹"
                        } else {
                            "选择右侧文件夹"
                        });
                        let raw = if left { &left_path } else { &right_path };
                        ui.column()
                            .fill()
                            .center()
                            .gap(10)
                            .bg(color.alpha(if target { 0.08 } else { 0. }))
                            .children(|ui| {
                                ui.icon(if ready { I::Success } else { I::FolderOpen })
                                    .size(32)
                                    .text_color(color);
                                if target {
                                    ui.text(tr("松开以填入路径"))
                                        .font_semibold()
                                        .text_color(color);
                                } else if ready {
                                    let shown = path_label(raw);
                                    ui.text(if left {
                                        tr("已选择左侧文件夹")
                                    } else {
                                        tr("已选择右侧文件夹")
                                    })
                                    .font_semibold()
                                    .text_size(14);
                                    ui.row().w_fill().px(28).center().children(|ui| {
                                        ui.text(&shown)
                                            .text_size(12)
                                            .muted()
                                            .w_fill()
                                            .text_align(Align::Center)
                                            .truncate()
                                            .tooltip(&shown);
                                    });
                                } else {
                                    ui.text(tr("拖入文件夹到此处，或选择来源"))
                                        .text_size(13)
                                        .muted();
                                    if ui.button(label).icon(I::FolderOpen).outline().clicked() {
                                        pick = Some((left, label));
                                    }
                                    ui.row().gap(6).children(|ui| {
                                        if ui
                                            .button(tr("局域网联机"))
                                            .icon(I::Network)
                                            .small()
                                            .ghost()
                                            .clicked()
                                        {
                                            pick_peer = Some(left);
                                        }
                                        if ui
                                            .button(tr("远程与手机"))
                                            .icon(I::HardDrive)
                                            .small()
                                            .ghost()
                                            .clicked()
                                        {
                                            pick_remote = Some(left);
                                        }
                                    });
                                }
                            });
                    }
                });
            }
        });

        if start_compare {
            self.start(false);
        } else if let Some(idx) = jump_pair {
            self.pair = idx;
            self.show_all_pairs = true;
        } else if let Some((left, label)) = pick {
            workspace::open_dir_picker(
                ui,
                &mut self.pending_dir_pick,
                left,
                (task_idx, pair_idx),
                FileDialog::open_folder().title(label),
            );
        } else if let Some(left) = pick_peer {
            if let Some(sess) = self.peer.single_controller_session() {
                self.open_peer_browser(ui, sess, left, None);
            } else {
                self.choose_peer_for_side(ui, left);
            }
        } else if let Some(left) = pick_remote {
            let cur = if left { &left_path } else { &right_path };
            self.connection.open(ui, left, cur);
        }
    }
}

fn action_width() -> u16 {
    match crate::i18n::current() {
        crate::i18n::Resolved::En => 108,
        crate::i18n::Resolved::Ja => 104,
        _ => 96,
    }
}

fn action_label(r: &Row) -> &'static str {
    if r.omitted {
        tr("已忽略")
    } else if r.diff == Diff::Equal {
        tr("相同")
    } else if r.action == Action::Conflict {
        tr("冲突")
    } else if r.browse_only {
        tr("浏览")
    } else if !r.active() {
        tr("跳过")
    } else if r.moves_only() {
        if r.diff == Diff::Rename {
            tr("更名")
        } else {
            tr("移动")
        }
    } else if r.action.deletes() {
        if r.action == Action::DeleteLeft {
            tr("删除左侧")
        } else {
            tr("删除右侧")
        }
    } else if r
        .action
        .target()
        .is_some_and(|side| r.sides[side].is_some())
    {
        tr("更新")
    } else {
        tr("新建")
    }
}

fn action_look(a: Action, t: Theme) -> (I, Color) {
    match a {
        Action::ToRight => (I::ArrowRight, t.accent),
        Action::ToLeft => (I::ArrowLeft, green(t)),
        Action::DeleteLeft | Action::DeleteRight => (I::Trash, t.danger),
        Action::Conflict => (I::Alert, orange(t)),
        Action::Skip => (I::Minus, t.muted_foreground),
    }
}

enum RowCommand {
    External,
    RunApp(usize),
    Filter(Selection),
    PermanentExclude,
    Properties,
    Edit(EditMode),
    Copy,
}

fn batch_label(ui: &Ui<'_>, cmd: Cmd, label: &'static str, count: usize) -> String {
    let base = cmd.hint(ui, label);
    if count > 1 {
        tf("{0}（{1} 项）", &[&base, &count])
    } else {
        base
    }
}

fn edit_menu(ui: &mut Ui<'_>, count: usize) -> Option<EditMode> {
    if ui
        .menu_item(batch_label(ui, Cmd::Rename, "重命名", count))
        .icon(I::Edit)
        .clicked()
    {
        return Some(EditMode::Rename);
    }
    if ui
        .menu_item(batch_label(ui, Cmd::Recycle, "删除", count))
        .icon(I::Trash)
        .danger()
        .clicked()
    {
        return Some(EditMode::Recycle);
    }
    None
}

struct RowHit {
    changed: bool,
    pick: Option<usize>,
    double_click: Option<usize>,
    menu_side: Option<usize>,
    command: Option<RowCommand>,
}

struct TableLayout {
    single: Option<usize>,
    multiple: bool,
    icons: bool,
    columns: [FileColumns; 2],
}

#[allow(clippy::too_many_arguments)]
fn show_row(
    ui: &mut Ui<'_>,
    r: &mut Row,
    roots: &[PathBuf; 2],
    layout: &TableLayout,
    i: usize,
    chosen: Option<usize>,
    marked_count: usize,
    external_apps: &[(String, String)],
) -> RowHit {
    let marked = chosen.is_some();
    let source = chosen.map(|side| {
        if r.sides[side].is_some() {
            side
        } else {
            1 - side
        }
    });
    let mut divider = None;
    let mut filter = None;
    let t = ui.theme();
    let mut changed = false;
    let (_, response) = ui
        .row()
        .fill()
        .px(12)
        .gap(9)
        .bg(if marked {
            t.accent.alpha(0.135)
        } else if i.is_multiple_of(2) {
            t.background
        } else {
            t.muted.alpha(0.58)
        })
        .hover(|s| s.bg(t.accent.alpha(if marked { 0.18 } else { 0.07 })))
        .children_with_response(|ui| {
            if let Some(side) = layout.single {
                let (icon, color, label) = if r.omitted {
                    (I::Filter, t.muted_foreground, tr("本次已排除"))
                } else if r.locked() {
                    (I::Alert, orange(t), tr("名称冲突"))
                } else if marked {
                    (I::Check, t.accent, tr("已选中"))
                } else {
                    (I::Minus, t.border_strong, tr("单击选中"))
                };
                ui.icon(icon).size(16).text_color(color).tooltip(label);
                file_cell(ui, r, &roots[side], side, layout, source == Some(side));
                return;
            }
            let mut active = r.active();
            if ui
                .checkbox(&mut active, "")
                .aria_label(tr("勾选同步此项"))
                .disabled(r.omitted || r.action.target().is_none())
                .changed()
            {
                r.selected = active;
                changed = true;
            }
            file_cell(ui, r, &roots[0], 0, layout, source == Some(0));
            let (icon, c) = if r.omitted {
                (I::Filter, t.muted_foreground)
            } else if r.diff == Diff::Equal {
                (I::Check, t.muted_foreground)
            } else if r.browse_only && !r.locked() {
                (I::FolderOpen, t.muted_foreground)
            } else if !r.selected && r.action != Action::Conflict {
                action_look(Action::Skip, t)
            } else {
                action_look(r.action, t)
            };
            let (_, trigger) = ui
                .row()
                .w(action_width() as f32)
                .h(22)
                .px(4)
                .rounded(3)
                .bg(c.alpha(if r.diff == Diff::Equal { 0. } else { 0.095 }))
                .hover(|s| s.bg(c.alpha(if r.diff == Diff::Equal { 0. } else { 0.18 })))
                .children_with_response(|ui| {
                    // Equal gutters keep text centered even for rows without a menu.
                    ui.icon(icon).size(15).text_color(c);
                    ui.row().w_fill().center().children(|ui| {
                        ui.text(action_label(r)).text_size(12).text_color(c);
                    });
                    ui.row().w(15).center().children(|ui| {
                        if r.diff != Diff::Equal && !r.omitted && !r.browse_only {
                            ui.icon(I::ChevronDown).size(11).text_color(c);
                        }
                    });
                });
            divider = Some(trigger.rect());
            if r.omitted {
                if trigger.hovered() {
                    ui.tooltip(&trigger, tr("已临时排除，点击恢复"));
                }
                if trigger.clicked() {
                    filter = Some(RowCommand::Filter(Selection::Include));
                }
            } else if r.browse_only {
                if trigger.hovered() {
                    ui.tooltip(&trigger, tr("单侧浏览模式"));
                }
            } else if r.diff != Diff::Equal {
                if trigger.hovered() {
                    ui.tooltip(
                        &trigger,
                        if r.diff == Diff::Type {
                            tr("文件、目录或链接类型冲突")
                        } else {
                            tr(r.label(r.action))
                        },
                    );
                }
                ui.dropdown_menu(&trigger)
                    .children(|ui| changed |= row_menu(ui, r));
            } else if trigger.hovered() {
                ui.tooltip(&trigger, tr("相同"));
            }
            file_cell(ui, r, &roots[1], 1, layout, source == Some(1));
        });
    ui.context_menu(&response).children(|ui| {
        if r.diff != Diff::Equal && !r.omitted && !r.browse_only {
            changed |= row_menu(ui, r);
            ui.menu_separator()
        }
        if ui
            .menu_item(if r.omitted {
                batch_label(ui, Cmd::Exclude, "恢复忽略项", marked_count)
            } else {
                batch_label(ui, Cmd::Exclude, "本次忽略", marked_count)
            })
            .icon(I::Filter)
            .clicked()
        {
            filter = Some(RowCommand::Filter(if r.omitted {
                Selection::Include
            } else {
                Selection::Exclude
            }));
        }
        if !r.is_dir()
            && let Some(ext) = r.rel.extension()
            && ui
                .menu_item(tf("本次排除同组 *.{0}", &[&ext.to_string_lossy()]))
                .clicked()
        {
            filter = Some(RowCommand::Filter(Selection::Extension));
        }
        if ui
            .menu_item(tr("永久排除到任务规则…"))
            .icon(I::Plus)
            .clicked()
        {
            filter = Some(RowCommand::PermanentExclude);
        }
        ui.menu_separator();
        if !r.omitted && r.diff != Diff::Ambiguous {
            if ui
                .menu_item(batch_label(ui, Cmd::CopyTo, "复制到", marked_count))
                .icon(I::Copy)
                .clicked()
            {
                filter = Some(RowCommand::Copy);
            }
            if let Some(mode) = edit_menu(ui, marked_count) {
                filter = Some(RowCommand::Edit(mode));
            }
            ui.menu_separator();
        }
        for (side, (label, root)) in [
            (tr("打开左侧文件"), &roots[0]),
            (tr("打开右侧文件"), &roots[1]),
        ]
        .iter()
        .enumerate()
        {
            if let Some(m) = &r.sides[side]
                && !m.dir
                && !engine::remote::is_path(root)
                && ui.menu_item(*label).icon(I::FileOpen).clicked()
            {
                let path = Path::new(root).join(r.path(side));
                if let Err(e) = crate::safety::open_detached_clean(&path) {
                    ui.toast(error_text("打开失败：{0}", &e)).danger();
                }
            }
        }
        for (idx, (name, _)) in external_apps.iter().take(6).enumerate() {
            if ui
                .menu_item(tf("用 {0} 打开", &[&name]))
                .icon(I::ExternalLink)
                .clicked()
            {
                filter = Some(RowCommand::RunApp(idx));
            }
        }
        if ui
            .menu_item(batch_label(ui, Cmd::OpenWith, "打开方式", marked_count))
            .icon(I::ExternalLink)
            .clicked()
        {
            filter = Some(RowCommand::External);
        }
        for (side, (label, root)) in [
            (tr("打开左侧所在目录"), &roots[0]),
            (tr("打开右侧所在目录"), &roots[1]),
        ]
        .iter()
        .enumerate()
        {
            if let Some(m) = &r.sides[side]
                && !engine::remote::is_path(root)
                && ui.menu_item(*label).icon(I::FolderOpen).clicked()
            {
                let path = Path::new(root).join(r.path(side));
                let folder = if m.dir {
                    path.as_path()
                } else {
                    path.parent().unwrap_or(path.as_path())
                };
                if let Err(e) = crate::safety::open_detached_clean(folder) {
                    ui.toast(error_text("打开失败：{0}", &e)).danger();
                }
            }
        }
        ui.menu_separator();
        if ui
            .menu_item(Cmd::Copy.hint(ui, "复制相对路径"))
            .icon(I::Copy)
            .clicked()
        {
            let p0 = r.path(0);
            let p1 = r.path(1);
            if p0 != p1 {
                ui.copy_text(format!("{} -> {}", p0.display(), p1.display()));
            } else {
                ui.copy_text(r.rel.display());
            }
        }
        for (side, (label, root)) in [
            (tr("复制左侧完整路径"), &roots[0]),
            (tr("复制右侧完整路径"), &roots[1]),
        ]
        .iter()
        .enumerate()
        {
            if r.sides[side].is_some() && ui.menu_item(*label).icon(I::Copy).clicked() {
                ui.copy_text(path_text(&root.join(r.path(side))))
            }
        }
        if ui
            .menu_item(Cmd::Properties.hint(ui, "文件属性"))
            .icon(I::Info)
            .clicked()
        {
            filter = Some(RowCommand::Properties);
        }
    });
    // Record the side when the menu opens. The cursor may cross the
    // divider later when the user picks a command from the popup.
    let side = layout.single.unwrap_or_else(|| {
        usize::from(
            ui.pointer()
                .zip(divider)
                .is_some_and(|((x, _), rect)| x > rect.x + rect.w / 2.),
        )
    });
    RowHit {
        changed,
        pick: (response.clicked() && !changed && filter.is_none()).then_some(side),
        double_click: (response.double_clicked() && !changed && filter.is_none()).then_some(side),
        menu_side: response.secondary_clicked().then_some(side),
        command: filter,
    }
}

fn row_menu(ui: &mut Ui<'_>, r: &mut Row) -> bool {
    let mut changed = false;
    if !r.locked() {
        for dir in [Direction::Right, Direction::Left] {
            let a = r.directional(dir);
            if a.deletes() && !r.can_delete {
                continue;
            }
            let icon = action_look(a, ui.theme()).0;
            if ui
                .menu_item(tr(r.label(a)))
                .icon(icon)
                .checked(a == r.action)
                .when(a.deletes(), |m| m.danger())
                .clicked()
            {
                r.choose(a);
                changed = true
            }
        }
    }
    if ui.menu_item(tr("跳过")).icon(I::Minus).clicked() {
        r.choose(Action::Skip);
        changed = true
    }
    if ui.menu_item(tr("恢复建议操作")).icon(I::Undo).clicked() {
        r.choose(r.suggested);
        changed = true
    }
    changed
}

fn show_file_tooltip(
    ui: &mut Ui<'_>,
    resp: &Response,
    row: &Row,
    m: &engine::Stamp,
    side: usize,
    full: &Path,
) {
    if let Some(target) = row.followed_path(side) {
        ui.tooltip(
            resp,
            format_args!("{} → {}", path_text(full), path_text(&target)),
        );
    } else if let Some(label) = m.document_label() {
        ui.tooltip(
            resp,
            format_args!("Google {}  {}", tr(label), path_text(full)),
        );
    } else if let Some(target) = m.link_target() {
        ui.tooltip(
            resp,
            format_args!("{} → {}", path_text(full), path_label(target)),
        );
    } else {
        ui.tooltip(resp, path_text(full));
    }
}

fn file_cell(
    ui: &mut Ui<'_>,
    row: &Row,
    root: &Path,
    side: usize,
    layout: &TableLayout,
    chosen: bool,
) {
    let t = ui.theme();
    let col = layout.columns[side];
    ui.row().w_fill().gap(9).children(|ui| {
        let Some(m) = &row.sides[side] else {
            ui.spacer();
            return;
        };
        let relative = row.path(side);
        let extension = if layout.icons || col.extension {
            if m.dir || m.document_label().is_some() {
                ""
            } else {
                relative
                    .extension()
                    .and_then(|s| s.to_str())
                    .unwrap_or_default()
            }
        } else {
            ""
        };
        for field in col.visible() {
            match field {
                FileField::Name => {
                    ui.row().w_fill().gap(7).items_center().children(|ui| {
                        if chosen {
                            let (_, bar_r) = ui
                                .row()
                                .w(3)
                                .h(16)
                                .rounded(2)
                                .bg(t.accent)
                                .children_with_response(|_| {});
                            ui.tooltip(&bar_r, tr("已高亮此侧"));
                        }
                        if layout.icons {
                            let (icon, color) =
                                if m.link_target().is_some() || row.follows_leaf(side) {
                                    (I::ExternalLink, t.accent)
                                } else if m.dir {
                                    (I::Folder, orange(t))
                                } else {
                                    match extension {
                                        "svg" | "jpg" | "png" | "webp" => {
                                            (I::FileImage, Color::hex(0x9576ed))
                                        }
                                        "rs" | "ts" | "toml" | "css" | "json" => {
                                            (I::FileCode, green(t))
                                        }
                                        "csv" | "xlsx" => (I::FileData, green(t)),
                                        _ => (I::FileText, t.accent),
                                    }
                                };
                            ui.icon(icon).size(15).text_color(color);
                        }
                        let color = if chosen {
                            t.accent
                        } else if row.diff == Diff::Equal || row.omitted {
                            t.muted_foreground
                        } else {
                            t.foreground
                        };
                        if col.path == PathFormat::Full {
                            let full = root.join(relative);
                            let resp = ui
                                .text(path_text(&full))
                                .text_color(color)
                                .text_size(13)
                                .w_fill()
                                .truncate()
                                .response();
                            if resp.hovered() {
                                show_file_tooltip(ui, &resp, row, m, side, &full);
                            }
                        } else {
                            let base = match col.path {
                                PathFormat::Item => {
                                    relative.file_name().unwrap_or_default().to_string_lossy()
                                }
                                PathFormat::Relative => relative.to_string_lossy(),
                                PathFormat::Full => unreachable!(),
                            };
                            let resp = if layout.multiple {
                                ui.text(format_args!("[{}] {base}", row.pair + 1))
                                    .text_color(color)
                                    .text_size(13)
                                    .w_fill()
                                    .truncate()
                                    .response()
                            } else {
                                ui.text(base.as_ref())
                                    .text_color(color)
                                    .text_size(13)
                                    .w_fill()
                                    .truncate()
                                    .response()
                            };
                            if resp.hovered() {
                                let full = root.join(relative);
                                show_file_tooltip(ui, &resp, row, m, side, &full);
                            }
                        }
                    });
                }
                FileField::Extension => {
                    let resp = ui
                        .text(extension)
                        .text_size(12)
                        .w(col.extension_width as f32)
                        .muted()
                        .truncate()
                        .response();
                    if resp.hovered() {
                        ui.tooltip(&resp, extension);
                    }
                }
                FileField::Size => {
                    let text = if let Some(kind) = m.document_label() {
                        ui.text(tr(kind))
                    } else if m.link_target().is_some() {
                        ui.text(tr("链接"))
                    } else if m.dir {
                        ui.text("—")
                    } else {
                        ui.text(ByteSize(m.size))
                    };
                    text.text_size(12)
                        .w(col.size_width as f32)
                        .text_align(Align::End)
                        .muted();
                }
                FileField::Date => {
                    let newer = row.diff == [Diff::NewLeft, Diff::NewRight][side];
                    let Some(time) = m.local_time() else {
                        ui.text(tr("时间超限"))
                            .w(col.date_width as f32)
                            .text_size(12)
                            .text_align(Align::End)
                            .text_color(orange(t));
                        continue;
                    };
                    let resp = ui
                        .text(time.format(if col.date_width >= 151 {
                            "%Y-%m-%d  %H:%M:%S"
                        } else {
                            "%m-%d  %H:%M"
                        }))
                        .w(col.date_width as f32)
                        .text_size(12)
                        .text_align(Align::End)
                        .text_color(if newer { t.accent } else { t.muted_foreground })
                        .response();
                    if resp.hovered() {
                        ui.tooltip(&resp, time.format("%Y-%m-%d %H:%M:%S"));
                    }
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn browse_categories_do_not_inherit_comparison_filters() {
        let tmp = tempfile::tempdir().unwrap();
        let left = tmp.path().join("left");
        fs::create_dir_all(left.join("sub")).unwrap();
        fs::write(left.join("sub/file"), "text").unwrap();
        let mut job = Job::default();
        job.pairs[0].left = left.display().to_string();
        let plan = engine::compare(job, &tmp.path().join("state"), &Progress::default()).unwrap();
        let mut view = View::for_scan(&plan.job);
        view.prefs.hidden.fill(true);
        view.refresh(&plan);
        assert_eq!(view.counts, [2, 1, 1, 0, 0, 0, 0]);
        view.category = 2;
        view.refresh(&plan);
        assert_eq!(view.indices.len(), 1);
        assert!(plan.rows[view.indices[0]].is_dir());
    }
    #[test]
    fn scans_open_on_pending_and_all_restores_equal_and_skipped_rows() {
        let tmp = tempfile::tempdir().unwrap();
        let left = tmp.path().join("left");
        let right = tmp.path().join("right");
        for path in [&left, &right] {
            fs::create_dir(path).unwrap();
            fs::write(path.join("same"), "same").unwrap();
        }
        fs::write(left.join("new"), "new").unwrap();
        fs::write(left.join("update"), "new").unwrap();
        fs::write(right.join("update"), "old").unwrap();
        fs::write(right.join("delete"), "obsolete").unwrap();
        fs::write(left.join("skip"), "skip").unwrap();
        let mut job = Job {
            mode: Mode::Mirror,
            compare: Compare::Content,
            detect_moves: false,
            ..Default::default()
        };
        job.pairs[0].left = left.display().to_string();
        job.pairs[0].right = right.display().to_string();
        let mut plan =
            engine::compare(job, &tmp.path().join("state"), &Progress::default()).unwrap();
        plan.rows
            .iter_mut()
            .find(|r| r.rel == Path::new("skip"))
            .unwrap()
            .selected = false;
        let mut view = View::for_scan(&plan.job);
        view.refresh(&plan);
        assert_eq!(view.indices.len(), 3);
        assert!(view.indices.iter().all(|&i| plan.rows[i].active()));
        assert_eq!(view.counts[PENDING], 3);
        assert_eq!(view.hidden_actions(), 0);
        view.toggle();
        view.refilter(&plan);
        assert_eq!(view.indices.len(), 3);
        view.category = 0;
        view.refilter(&plan);
        assert_eq!(view.indices.len(), 5);
        assert_eq!(view.totals.count, 3);
    }

    #[test]
    fn category_and_search_only_change_visible_rows_and_not_the_write_plan() {
        let tmp = tempfile::tempdir().unwrap();
        let left = tmp.path().join("left");
        let right = tmp.path().join("right");
        for path in [&left, &right] {
            fs::create_dir(path).unwrap();
        }
        fs::write(left.join("One.md"), "one").unwrap();
        fs::write(right.join("two.md"), "two").unwrap();
        let mut job = Job {
            mode: Mode::Mirror,
            detect_moves: false,
            ..Default::default()
        };
        job.pairs[0].left = left.display().to_string();
        job.pairs[0].right = right.display().to_string();
        let plan = engine::compare(job, &tmp.path().join("state"), &Progress::default()).unwrap();
        let mut view = View::default();
        view.prefs.hidden[3] = true;
        view.refresh(&plan);
        assert_eq!(view.indices, [1]);
        assert_eq!(view.totals.count, 2);
        view.toggle();
        view.prefs.hidden[13] = true;
        view.query = "one".into();
        view.refresh(&plan);
        assert_eq!(view.indices, [0]);
        assert_eq!(view.totals.remove, 1);
        view.prefs.case_sensitive = true;
        view.refresh(&plan);
        assert!(view.indices.is_empty());
        assert_eq!(view.totals.count, 2);
        assert!(plan.rows.iter().all(Row::active));
    }

    #[test]
    fn highlighted_sides_follow_selection_and_missing_files() {
        let tmp = tempfile::tempdir().unwrap();
        let mut job = Job::default();
        for (side, root) in ["left", "right"].iter().enumerate() {
            let dir = tmp.path().join(root);
            fs::create_dir(&dir).unwrap();
            fs::write(dir.join(root), root).unwrap();
            if side == 0 {
                job.pairs[0].left = dir.display().to_string();
            } else {
                job.pairs[0].right = dir.display().to_string();
            }
        }
        let plan = engine::compare(job, &tmp.path().join("state"), &Progress::default()).unwrap();
        let mut view = View::default();
        view.refresh(&plan);
        view.mark(0, false, false);
        assert_eq!(view.highlighted_sides(&plan), [true, false]);
        view.mark_all_visible();
        assert_eq!(view.highlighted_sides(&plan), [true, true]);
        view.mark(0, false, true);
        assert_eq!(view.highlighted_sides(&plan), [false, true]);
        view.clear_marked();
        assert_eq!(view.highlighted_sides(&plan), [false, false]);
    }

    #[test]
    fn find_next_and_previous_wrap_and_keep_real_row_ids() {
        let mut view = View {
            indices: vec![4, 2, 9],
            ..Default::default()
        };
        assert_eq!(view.next_match(true), Some(2));
        assert!(view.marked.contains(&9));
        assert_eq!(view.next_match(false), Some(0));
        assert_eq!(view.next_match(false), Some(1));
        assert_eq!(view.marked, std::collections::HashSet::from([2]));
        view.indices.clear();
        assert_eq!(view.next_match(true), None);
    }

    #[test]
    fn range_selection_tracks_sorted_visible_row_ids() {
        let mut v = View {
            indices: vec![8, 12, 3, 6, 4],
            ..Default::default()
        };
        v.mark(3, false, false);
        v.mark(1, true, false);
        assert_eq!(v.marked, std::collections::HashSet::from([12, 3, 6]));
        v.mark(0, false, true);
        v.mark(2, false, true);
        assert_eq!(v.marked, std::collections::HashSet::from([8, 12, 6]));
        v.clear_marked();
        v.mark(4, true, false);
        assert_eq!(v.marked, std::collections::HashSet::from([4]));
    }

    #[test]
    fn shift_navigation_extends_and_shrinks_range_from_anchor() {
        let mut v = View {
            indices: vec![10, 20, 30, 40, 50],
            ..Default::default()
        };
        v.mark(1, false, false);
        assert_eq!(v.anchor, Some(1));
        assert_eq!(v.cursor, Some(1));
        assert_eq!(v.marked, std::collections::HashSet::from([20]));

        // Multi-step Shift+Down extends selection across rows while keeping anchor at 1.
        assert_eq!(v.move_cursor(Key::Down, true), Some(2));
        assert_eq!(v.marked, std::collections::HashSet::from([20, 30]));
        assert_eq!(v.move_cursor(Key::Down, true), Some(3));
        assert_eq!(v.marked, std::collections::HashSet::from([20, 30, 40]));
        assert_eq!(v.move_cursor(Key::Down, true), Some(4));
        assert_eq!(v.marked, std::collections::HashSet::from([20, 30, 40, 50]));
        assert_eq!(v.anchor, Some(1));
        assert_eq!(v.cursor, Some(4));

        // Shift+Up shrinks back toward anchor and crosses over to row 0.
        assert_eq!(v.move_cursor(Key::Up, true), Some(3));
        assert_eq!(v.marked, std::collections::HashSet::from([20, 30, 40]));
        assert_eq!(v.move_cursor(Key::Up, true), Some(2));
        assert_eq!(v.marked, std::collections::HashSet::from([20, 30]));
        assert_eq!(v.move_cursor(Key::Up, true), Some(1));
        assert_eq!(v.marked, std::collections::HashSet::from([20]));
        assert_eq!(v.move_cursor(Key::Up, true), Some(0));
        assert_eq!(v.marked, std::collections::HashSet::from([10, 20]));
        assert_eq!(v.anchor, Some(1));
        assert_eq!(v.cursor, Some(0));

        // Plain Down resets anchor to the new cursor position.
        assert_eq!(v.move_cursor(Key::Down, false), Some(1));
        assert_eq!(v.anchor, Some(1));
        assert_eq!(v.cursor, Some(1));
        assert_eq!(v.marked, std::collections::HashSet::from([20]));
    }

    #[test]
    fn contains_ignore_case_matches_ascii_and_unicode() {
        assert!(contains_ignore_case("One.md", "one", true));
        assert!(contains_ignore_case("设计规范.MD", ".md", true));
        assert!(contains_ignore_case("abc/DEF/123.txt", "def/123", true));
        assert!(!contains_ignore_case("ab", "abc", true));
        assert!(!contains_ignore_case("One.md", "two", true));
        assert!(contains_ignore_case("anything", "", true));
        assert!(contains_ignore_case("设计规范.md", "规范", false));
        assert!(contains_ignore_case("Über.txt", "über", false));
        assert!(!contains_ignore_case("设计规范.md", "日志", false));
    }

    #[test]
    fn search_mask_and_hidden_replacement_release_old_indexes() {
        let mut mask = RowMask::new(129);
        for i in [0, 63, 64, 128] {
            mask.insert(i);
        }
        for i in 0..129 {
            assert_eq!(mask.contains(i), matches!(i, 0 | 63 | 64 | 128));
        }
        let mut view = View::default();
        view.indices.reserve(10000);
        view.full_order.reserve(10000);
        view.marked.extend(0..10000);
        view.marked_sides.extend((0..10000).map(|n| (n, 1)));
        view.prepare_plan(Totals::default(), 10);
        assert_eq!(view.indices.capacity() + view.full_order.capacity(), 0);
        assert_eq!(view.marked.capacity() + view.marked_sides.capacity(), 0);
    }

    #[test]
    fn search_cache_and_reused_sort_follow_query_case_and_plan_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let left = tmp.path().join("left");
        fs::create_dir_all(&left).unwrap();
        for (name, data) in [("Aa.txt", "12"), ("Ab.txt", "1"), ("文件.txt", "123")] {
            fs::write(left.join(name), data).unwrap();
        }
        let mut job = Job::default();
        job.pairs[0].left = left.display().to_string();
        let get = || {
            engine::compare(job.clone(), &tmp.path().join("state"), &Progress::default()).unwrap()
        };
        let plan = get();
        let mut v = View::default();
        v.prefs.tree.docked = true;
        v.prefs.sort = 1;
        v.refresh(&plan);
        v.query = "a".into();
        v.refilter(&plan);
        assert_eq!(v.full_order.len(), 3);
        assert_eq!(v.indices, [1, 0]);
        v.prefs.desc = true;
        v.resort(&plan);
        v.prefs.case_sensitive = true;
        v.refilter(&plan);
        assert_eq!(v.indices, [0]);
        let _ = v.build_tree(&plan);
        v.query.clear();
        v.refilter(&plan);
        assert_eq!(v.indices, [2, 0, 1]);
        v.query = "文件".into();
        v.refilter(&plan);
        assert_eq!(v.indices, [2]);
        drop(plan);
        fs::rename(left.join("文件.txt"), left.join("renamed.txt")).unwrap();
        let replacement = get();
        v.prepare_plan(Totals::calculate(&replacement.rows), replacement.rows.len());
        assert!(v.indices.is_empty());
        assert!(v.path_matches.is_none());
        v.ensure_filtered(&replacement);
        assert!(v.indices.is_empty());
        assert!(!v.pending_refilter);
    }

    #[test]
    fn resort_and_incremental_row_update_match_full_refresh() {
        let tmp = tempfile::tempdir().unwrap();
        let left = tmp.path().join("left");
        let right = tmp.path().join("right");
        fs::create_dir_all(&left).unwrap();
        fs::create_dir_all(&right).unwrap();
        fs::write(left.join("b.txt"), "12345").unwrap();
        fs::write(left.join("a.txt"), "1").unwrap();
        fs::write(right.join("c.txt"), "123").unwrap();
        let mut job = Job {
            mode: Mode::Mirror,
            detect_moves: false,
            ..Default::default()
        };
        job.pairs[0].left = left.display().to_string();
        job.pairs[0].right = right.display().to_string();
        let mut plan =
            engine::compare(job, &tmp.path().join("state"), &Progress::default()).unwrap();

        let mut view = View::default();
        view.refresh(&plan);
        view.dock = Some(view.build_tree(&plan));

        // Resort by size ascending then toggle descending via reverse fast path.
        view.prefs.sort = 1;
        view.prefs.desc = false;
        view.resort(&plan);
        assert!(view.dock.is_some());
        let mut expected = View {
            prefs: view.prefs,
            ..Default::default()
        };
        expected.refresh(&plan);
        assert_eq!(view.indices, expected.indices);

        view.prefs.desc = true;
        view.resort(&plan);
        expected.prefs.desc = true;
        expected.refresh(&plan);
        assert_eq!(view.indices, expected.indices);

        // Toggle single row selection incrementally and verify full parity.
        let pos = 0;
        let idx = view.indices[pos];
        let old_selected = plan.rows[idx].selected;
        let old_action = plan.rows[idx].action;
        plan.rows[idx].selected = !old_selected;
        view.update_row(&mut plan, pos, idx, old_selected, old_action);

        let mut full = View {
            prefs: view.prefs,
            ..Default::default()
        };
        full.refresh(&plan);
        let tuple = |t: Totals| {
            (
                t.count,
                t.bytes,
                t.remove,
                t.moved,
                t.replace,
                t.right,
                t.left,
                t.conflicts,
                t.omitted,
            )
        };
        assert_eq!(tuple(view.totals), tuple(full.totals));
        assert_eq!(view.counts, full.counts);
        assert_eq!(view.selected, full.selected);
        assert_eq!(view.selectable, full.selectable);
        assert_eq!(view.indices, full.indices);
        assert!(view.dock.is_some());
    }

    #[test]
    fn hide_omitted_works_in_single_side_browse_mode() {
        let tmp = tempfile::tempdir().unwrap();
        let left = tmp.path().join("left");
        fs::create_dir_all(&left).unwrap();
        fs::write(left.join("keep.txt"), "1").unwrap();
        fs::write(left.join("skip.txt"), "2").unwrap();
        let mut job = Job::default();
        job.pairs[0].left = left.display().to_string();
        job.pairs[0].right.clear();
        assert!(job.browse_only());
        let mut plan =
            engine::compare(job, &tmp.path().join("state"), &Progress::default()).unwrap();
        assert_eq!(plan.rows.len(), 2);
        assert!(plan.rows.iter().all(|r| r.browse_only));

        let skip_idx = plan
            .rows
            .iter()
            .position(|r| r.rel == Path::new("skip.txt"))
            .unwrap();
        let keep_idx = 1 - skip_idx;
        plan.rows[skip_idx].omitted = true;

        let mut view = View::default();
        view.refresh(&plan);
        assert_eq!(view.indices.len(), 2);
        assert_eq!(view.counts[5], 1);

        view.prefs.hidden[2] = true;
        view.refilter(&plan);
        assert_eq!(view.indices, vec![keep_idx]);
        assert_eq!(view.counts[5], 0);

        view.prefs.hidden[2] = false;
        view.refilter(&plan);
        assert_eq!(view.indices.len(), 2);
        assert_eq!(view.counts[5], 1);
    }

    #[test]
    fn recalculate_preserves_search_and_sort_cache_and_release_keeps_totals() {
        let tmp = tempfile::tempdir().unwrap();
        let left = tmp.path().join("left");
        let right = tmp.path().join("right");
        fs::create_dir_all(&left).unwrap();
        fs::create_dir_all(&right).unwrap();
        fs::write(left.join("alpha.txt"), "111").unwrap();
        fs::write(left.join("beta.txt"), "22222").unwrap();
        let mut job = Job::default();
        job.pairs[0].left = left.display().to_string();
        job.pairs[0].right = right.display().to_string();
        let mut plan =
            engine::compare(job, &tmp.path().join("state"), &Progress::default()).unwrap();

        let mut view = View::default();
        view.prefs.sort = 2; // sort by size
        view.query = "alpha".into();
        view.refresh(&plan);
        assert!(view.path_matches.is_some());
        assert_eq!(view.sorted_as, Some(view.sort_key()));
        assert_eq!(view.totals.count, 2);

        // Routine selection change preserves path_matches & sort order.
        plan.rows[0].selected = false;
        view.recalculate(&plan, false);
        assert!(view.path_matches.is_some());
        assert_eq!(view.sorted_as, Some(view.sort_key()));
        assert_eq!(view.totals.count, 1);

        // release_plan_memory frees indexes/caches while preserving totals for transfer meter.
        view.release_plan_memory();
        assert!(view.indices.is_empty());
        assert!(view.full_order.is_empty());
        assert!(view.path_matches.is_none());
        assert_eq!(view.totals.count, 1);
    }
}
