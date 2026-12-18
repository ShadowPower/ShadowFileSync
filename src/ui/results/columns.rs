//! Name takes the space left in its own pane. A divider always adjusts
//! the fixed-width column on the side away from Name.
use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Column {
    side: usize,
    field: FileField,
}

pub(super) enum Edit {
    Width(Column),
    Order(usize),
}
impl Edit {
    // Applying a drag must not save unrelated temporary filters or column settings.
    pub fn apply(self, from: [FileColumns; 2], to: &mut [FileColumns; 2]) {
        match self {
            Self::Order(side) => to[side].order = from[side].order,
            Self::Width(c) => c.set_width(&mut to[c.side], c.width(from[c.side])),
        }
    }
}

impl Column {
    fn sort(self) -> usize {
        let pair = match self.field {
            FileField::Name => [0, 4],
            FileField::Size => [1, 5],
            FileField::Date => [2, 6],
            FileField::Extension => [7, 8],
        };
        pair[self.side]
    }

    fn width(self, cols: FileColumns) -> u16 {
        match self.field {
            FileField::Name => 0,
            FileField::Extension => cols.extension_width,
            FileField::Size => cols.size_width,
            FileField::Date => cols.date_width,
        }
    }

    fn set_width(self, cols: &mut FileColumns, width: u16) {
        match self.field {
            FileField::Name => (),
            FileField::Extension => cols.extension_width = width,
            FileField::Size => cols.size_width = width,
            FileField::Date => cols.date_width = width,
        }
    }
}

const LABELS: [&str; 9] = [
    "左侧文件",
    "大小",
    "修改时间",
    "同步操作",
    "右侧文件",
    "大小",
    "修改时间",
    "扩展名",
    "扩展名",
];

#[derive(Clone, Copy)]
pub(super) struct Resizing {
    column: Column,
    start: f32,
    width: u16,
    grows_right: bool,
}

impl Resizing {
    fn adjusted(self, x: f32, cols: FileColumns, available: f32) -> u16 {
        let delta = if self.grows_right {
            x - self.start
        } else {
            self.start - x
        };
        let mut shown = cols.fit(available);
        let mut width = (self.width as f32 + delta).round().clamp(0., 200.) as u16;
        // Keep the currently visible columns on screen throughout the drag.
        // Only window resizing may hide date/extension automatically.
        let other = shown
            .visible()
            .filter(|&f| f != self.column.field && f != FileField::Name)
            .map(|field| {
                Column {
                    field,
                    ..self.column
                }
                .width(shown)
                    + 9
            })
            .sum::<u16>();
        let reserve = if shown.date {
            155
        } else if shown.extension {
            129
        } else {
            100
        };
        width = width.min((available as u16).saturating_sub(other + reserve));
        self.column.set_width(&mut shown, width);
        self.column.width(shown.fit(f32::MAX))
    }
}

impl View {
    pub(super) fn resize_columns(&mut self, ui: &mut Ui<'_>, available: f32) {
        let Some(drag) = self.resizing else { return };
        let cols = &mut self.prefs.columns[drag.column.side];
        if ui.input().cancel || ui.key_pressed(Key::Escape) {
            drag.column.set_width(cols, drag.width);
            self.resizing = None;
            return;
        }
        if let Some((x, _)) = ui.pointer() {
            drag.column
                .set_width(cols, drag.adjusted(x, *cols, available));
        }
        ui.set_cursor(cpui::CursorIcon::ResizeHorizontal);
        if !ui.input().down {
            if drag.column.width(*cols) != drag.width {
                self.column_edit = Some(Edit::Width(drag.column));
            }
            self.resizing = None;
        }
    }

    fn divider(&mut self, ui: &mut Ui<'_>, column: Column, cols: FileColumns, grows_right: bool) {
        let t = ui.theme();
        let active = self.resizing.is_some_and(|r| r.column == column);
        let (_, hit) = ui
            .row()
            .w(9)
            .h_fill()
            .center()
            .hover(|s| s.bg(t.accent.alpha(0.1)))
            .children_with_response(|ui| {
                ui.row()
                    .w(if active { 2 } else { 1 })
                    .h(if active { 30 } else { 15 })
                    .bg(if active { t.accent } else { t.border_strong });
            });
        if hit.hovered() {
            ui.set_cursor(cpui::CursorIcon::ResizeHorizontal);
            ui.tooltip(
                &hit,
                tf(
                    "拖动调整「{0}」列宽，双击恢复默认",
                    &[&tr(LABELS[column.sort()])],
                ),
            );
        }
        if hit.double_clicked() {
            self.column_edit = Some(Edit::Width(column));
            column.set_width(
                &mut self.prefs.columns[column.side],
                column.width(FileColumns::default()),
            );
            self.resizing = None;
        } else if hit.pressed()
            && ui.input().pressed
            && let Some((x, _)) = ui.pointer()
        {
            self.resizing = Some(Resizing {
                column,
                start: x,
                width: column.width(cols),
                grows_right,
            });
        }
    }

    pub(super) fn headers(&mut self, ui: &mut Ui<'_>, layout: &TableLayout) -> bool {
        let mut refresh = false;
        for (side, cols) in layout.columns.into_iter().enumerate() {
            if layout.single.is_some_and(|s| s != side) {
                continue;
            }
            if side == 1 && layout.single.is_none() {
                refresh |= self.heading(ui, 3, action_width(), None);
            }
            ui.row().h_fill().w_fill().children(|ui| {
                let mut previous = None;
                let mut after_name = false;
                for field in cols.visible() {
                    let column = Column { side, field };
                    if let Some(prev) = previous {
                        self.divider(
                            ui,
                            if after_name { column } else { prev },
                            cols,
                            !after_name,
                        );
                    }
                    after_name |= field == FileField::Name;
                    previous = Some(column);
                    refresh |= self.heading(ui, column.sort(), column.width(cols), Some(column));
                }
            });
        }
        if let Some(column) = ui.drag_payload::<Column>().copied() {
            ui.drag_preview(|ui| {
                ui.text(tr(LABELS[column.sort()]))
                    .font_medium()
                    .text_size(13);
            });
        }
        refresh
    }

    fn heading(
        &mut self,
        ui: &mut Ui<'_>,
        index: usize,
        width: u16,
        column: Option<Column>,
    ) -> bool {
        let t = ui.theme();
        let sorted = self.prefs.sort == index;
        let cell = ui
            .row()
            .h_fill()
            .gap(3)
            .hover(|s| s.bg(t.accent.alpha(0.075)));
        let cell = match index {
            0 | 4 => cell.w_fill(),
            3 => cell
                .w(width as f32)
                .gap(0)
                .pl(if sorted { 11 } else { 0 })
                .justify_center(),
            7 | 8 => cell.w(width as f32),
            _ => cell.w(width as f32).justify_end(),
        };
        let (_, hit) = cell.children_with_response(|ui| {
            ui.text(tr(LABELS[index]))
                .text_color(if sorted { t.accent } else { t.muted_foreground })
                .text_size(12)
                .font_semibold();
            if sorted {
                ui.icon(if self.prefs.desc {
                    I::ChevronDown
                } else {
                    I::ChevronUp
                })
                .size(if index == 3 { 11 } else { 13 })
                .text_color(t.accent);
            }
        });
        if let Some(to) = column {
            ui.drag_source(&hit, || to);
            if let Some(from) = ui.drop_target::<Column>(&hit).drop()
                && from.side == to.side
                && from != to
            {
                let cols = &mut self.prefs.columns[to.side];
                let mut order = cols.fit(f32::MAX).order;
                let a = order.iter().position(|&f| f == from.field).unwrap();
                let b = order.iter().position(|&f| f == to.field).unwrap();
                if a < b {
                    order[a..=b].rotate_left(1);
                } else {
                    order[b..=a].rotate_right(1);
                }
                cols.order = order;
                self.column_edit = Some(Edit::Order(to.side));
            }
        }
        if hit.hovered() && self.resizing.is_none() && !ui.is_dragging() {
            ui.set_cursor(cpui::CursorIcon::Pointer);
            let sort = if sorted && !self.prefs.desc {
                tr("降序排列")
            } else {
                tr("升序排列")
            };
            if column.is_some() {
                ui.tooltip(&hit, tf("单击{0}，拖动调整列顺序", &[&sort]));
            } else {
                ui.tooltip(&hit, sort);
            }
        }
        if hit.clicked() && self.resizing.is_none() {
            self.prefs.desc = sorted && !self.prefs.desc;
            self.prefs.sort = index;
            return true;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn resizing_cannot_collapse_visible_columns_and_preserves_the_other_pane() {
        let cols = FileColumns::default();
        let drag = Resizing {
            column: Column {
                side: 1,
                field: FileField::Date,
            },
            start: 300.,
            width: cols.date_width,
            grows_right: false,
        };
        assert_eq!(drag.adjusted(280., cols, 410.), 121);
        assert_eq!(drag.adjusted(420., cols, 410.), 101);
        let mut adjusted = [cols; 2];
        adjusted[1].date_width = drag.adjusted(110., cols, 356.);
        assert!(adjusted[1].fit(356.).date);
        assert_eq!(adjusted[1].date_width, 126);
        adjusted[1].path = PathFormat::Full;
        let mut stored = [cols; 2];
        Edit::Width(drag.column).apply(adjusted, &mut stored);
        assert_eq!(stored[0], cols);
        assert_eq!(stored[1].path, PathFormat::Relative);
        assert_eq!(stored[1].date_width, 126);
        assert_eq!(
            Resizing {
                grows_right: true,
                ..drag
            }
            .adjusted(325., cols, 410.),
            126
        );
    }

    #[test]
    fn old_layouts_and_malformed_order_keep_one_flexible_name_cell() {
        let cols: FileColumns = serde_json::from_str(r#"{"extension":true}"#).unwrap();
        assert_eq!(cols.order, FileField::DEFAULT_ORDER);
        let bad = FileColumns {
            order: [FileField::Date; 4],
            ..cols
        };
        assert_eq!(
            bad.fit(520.).visible().collect::<Vec<_>>(),
            FileField::DEFAULT_ORDER
        );
    }
}
