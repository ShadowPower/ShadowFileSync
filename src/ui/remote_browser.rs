//! Native-grade Remote Directory Browser for connected ShadowFileSync Peer devices.
//! Features:
//! - Left sidebar with Quick Locations (Home/Desktop/Documents/Downloads/Pictures),
//!   Volumes/Drives (with free/total capacity), Starred/Pinned dirs, and Recent dirs
//! - Top navigation bar with Back/Forward/Up/Refresh, clickable interactive Breadcrumbs,
//!   editable path bar toggle, instant local filter, and in-place New Folder creation
//! - Virtualized directory list with folders-first + grayed-out reference files,
//!   single-click highlight + background Prefetch, double-click / Enter navigation,
//!   Backspace up, Up/Down arrow navigation, and 10s directory cache
use super::*;
use crate::peer::client::PeerSession;
use crate::peer::protocol::{DirEntryItem, GetRootsResp, ListDirResp, QuickKind};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum SortColumn {
    #[default]
    Name,
    Modified,
    Size,
}

#[derive(Clone, Debug, Default)]
enum NavHistoryOp {
    #[default]
    None,
    Push(String),
    Back,
    Forward,
}

#[derive(Default)]
pub(super) struct RemoteBrowser {
    session: Option<Arc<PeerSession>>,
    left: bool,
    roots: Option<GetRootsResp>,
    seen_policy_epoch: u64,
    current_path: String,
    parent_path: Option<String>,
    entries: Vec<DirEntryItem>,
    truncated: bool,
    selected_idx: Option<usize>,
    sort_col: SortColumn,
    sort_desc: bool,
    back_stack: Vec<String>,
    forward_stack: Vec<String>,
    pending_history: NavHistoryOp,
    filter_query: String,
    editing_path: bool,
    path_draft: String,
    show_hidden: bool,
    folders_only: bool,
    creating_folder: bool,
    new_folder_name: String,
    loading: bool,
    error: String,
    roots_rx: Option<mpsc::Receiver<Result<GetRootsResp>>>,
    list_rx: Option<mpsc::Receiver<(String, Result<ListDirResp>)>>,
    mkdir_rx: Option<mpsc::Receiver<Result<String>>>,
    last_prefetched: String,
}

impl RemoteBrowser {
    fn reset_nav(&mut self) {
        self.roots = None;
        self.seen_policy_epoch = self
            .session
            .as_ref()
            .map(|s| s.policy_epoch.load(Relaxed))
            .unwrap_or(0);
        self.current_path.clear();
        self.parent_path = None;
        self.entries.clear();
        self.truncated = false;
        self.selected_idx = None;
        self.back_stack.clear();
        self.forward_stack.clear();
        self.pending_history = NavHistoryOp::None;
        self.filter_query.clear();
        self.editing_path = false;
        self.path_draft.clear();
        self.creating_folder = false;
        self.new_folder_name.clear();
        self.loading = false;
        self.error.clear();
        self.roots_rx = None;
        self.list_rx = None;
        self.mkdir_rx = None;
        self.last_prefetched.clear();
    }

    fn request_roots(&mut self, initial_path: Option<String>) {
        let Some(sess) = self.session.clone() else {
            return;
        };
        let (tx, rx) = mpsc::channel();
        self.roots_rx = Some(rx);
        self.loading = true;
        std::thread::Builder::new()
            .name("peer-roots".into())
            .spawn(move || {
                let _ = tx.send(sess.get_roots());
            })
            .ok();
        if let Some(p) = initial_path
            && !p.is_empty()
        {
            self.navigate_with_op(p, NavHistoryOp::None, false);
        }
    }

    fn navigate_to(&mut self, path: String, record_history: bool, bypass_cache: bool) {
        let op = if record_history && !self.current_path.is_empty() && self.current_path != path {
            NavHistoryOp::Push(self.current_path.clone())
        } else {
            NavHistoryOp::None
        };
        self.navigate_with_op(path, op, bypass_cache);
    }

    fn navigate_with_op(&mut self, path: String, history_op: NavHistoryOp, bypass_cache: bool) {
        let Some(sess) = self.session.clone() else {
            return;
        };
        self.pending_history = history_op;
        self.selected_idx = None;
        self.filter_query.clear();
        self.editing_path = false;
        self.creating_folder = false;
        self.error.clear();
        self.loading = true;

        let include_files = !self.folders_only;
        let include_hidden = self.show_hidden;
        let req_path = path.clone();
        let (tx, rx) = mpsc::channel();
        self.list_rx = Some(rx);
        std::thread::Builder::new()
            .name("peer-list".into())
            .spawn(move || {
                let res =
                    sess.list_dir_cached(&req_path, include_files, include_hidden, bypass_cache);
                let _ = tx.send((req_path, res));
            })
            .ok();
    }

    /// Background silent prefetch when user highlights a subfolder so opening it feels instant.
    fn prefetch_child(&mut self, child_path: String) {
        if child_path == self.last_prefetched {
            return;
        }
        let Some(sess) = self.session.clone() else {
            return;
        };
        self.last_prefetched = child_path.clone();
        let include_files = !self.folders_only;
        let include_hidden = self.show_hidden;
        std::thread::Builder::new()
            .name("peer-prefetch".into())
            .spawn(move || {
                let _ = sess.list_dir_cached(&child_path, include_files, include_hidden, false);
            })
            .ok();
    }

    fn join_child(&self, name: &str) -> String {
        if self.current_path == "/" || self.current_path.is_empty() {
            format!("/{name}")
        } else {
            format!("{}/{name}", self.current_path.trim_end_matches('/'))
        }
    }

    fn toggle_sort(&mut self, col: SortColumn) {
        if self.sort_col == col {
            self.sort_desc = !self.sort_desc;
        } else {
            self.sort_col = col;
            // Default descending for Modified/Size (newest/largest first), ascending for Name.
            self.sort_desc = col != SortColumn::Name;
        }
        self.selected_idx = None;
    }

    fn filtered_indices(&self) -> Vec<usize> {
        let q = self.filter_query.trim().to_lowercase();
        let mut indices: Vec<usize> = if q.is_empty() {
            (0..self.entries.len()).collect()
        } else {
            self.entries
                .iter()
                .enumerate()
                .filter(|(_, e)| e.name.to_lowercase().contains(&q))
                .map(|(i, _)| i)
                .collect()
        };
        let col = self.sort_col;
        let desc = self.sort_desc;
        indices.sort_by(|&ai, &bi| {
            let a = &self.entries[ai];
            let b = &self.entries[bi];
            // Always keep folders grouped before files
            b.is_dir.cmp(&a.is_dir).then_with(|| {
                let ord = match col {
                    SortColumn::Name => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
                    SortColumn::Modified => a
                        .modified_sec
                        .cmp(&b.modified_sec)
                        .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())),
                    SortColumn::Size => a
                        .size
                        .cmp(&b.size)
                        .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())),
                };
                if desc { ord.reverse() } else { ord }
            })
        });
        indices
    }

    fn poll(&mut self, ui: &mut Ui<'_>) {
        // React immediately if remote peer hot-switched ReadOnly or AccessScope
        if let Some(sess) = &self.session {
            let epoch = sess.policy_epoch.load(Relaxed);
            if epoch != self.seen_policy_epoch {
                self.seen_policy_epoch = epoch;
                self.last_prefetched.clear();
                let cur = if self.current_path.is_empty() {
                    None
                } else {
                    Some(self.current_path.clone())
                };
                self.request_roots(cur);
            }
        }

        if let Some(rx) = &self.roots_rx {
            match rx.try_recv() {
                Ok(Ok(r)) => {
                    let default_path = r.default_path.clone();
                    self.roots = Some(r);
                    self.roots_rx = None;
                    if self.current_path.is_empty() && self.list_rx.is_none() {
                        self.navigate_with_op(default_path, NavHistoryOp::None, false);
                    }
                }
                Ok(Err(e)) => {
                    self.error = format!("{e:#}");
                    self.loading = false;
                    self.roots_rx = None;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.roots_rx = None;
                    self.loading = false;
                }
                Err(mpsc::TryRecvError::Empty) => {
                    ui.request_repaint_after(Duration::from_millis(40));
                }
            }
        }

        if let Some(rx) = &self.list_rx {
            match rx.try_recv() {
                Ok((_, Ok(resp))) => {
                    // Commit history transition ONLY on navigation success!
                    match std::mem::take(&mut self.pending_history) {
                        NavHistoryOp::None => {}
                        NavHistoryOp::Push(prev) => {
                            if prev != resp.canonical_path {
                                self.back_stack.push(prev);
                                self.forward_stack.clear();
                            }
                        }
                        NavHistoryOp::Back => {
                            let _ = self.back_stack.pop();
                            if !self.current_path.is_empty()
                                && self.current_path != resp.canonical_path
                            {
                                self.forward_stack.push(self.current_path.clone());
                            }
                        }
                        NavHistoryOp::Forward => {
                            let _ = self.forward_stack.pop();
                            if !self.current_path.is_empty()
                                && self.current_path != resp.canonical_path
                            {
                                self.back_stack.push(self.current_path.clone());
                            }
                        }
                    }
                    self.current_path = resp.canonical_path.clone();
                    self.path_draft = resp.canonical_path;
                    self.parent_path = resp.parent_path;
                    self.entries = resp.entries;
                    self.truncated = resp.truncated;
                    self.selected_idx = None;
                    self.loading = false;
                    self.error.clear();
                    self.list_rx = None;
                }
                Ok((failed_path, Err(e))) => {
                    self.pending_history = NavHistoryOp::None;
                    self.list_rx = None;
                    // If initial/recent directory failed and roots already arrived, auto-fallback
                    // to `roots.default_path` so the browser never stalls on an empty screen.
                    if self.current_path.is_empty()
                        && let Some(default_path) =
                            self.roots.as_ref().map(|r| r.default_path.clone())
                        && !default_path.is_empty()
                        && failed_path != default_path
                    {
                        self.navigate_with_op(default_path, NavHistoryOp::None, false);
                    } else {
                        self.error = format!("{e:#}");
                        self.loading = false;
                    }
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.pending_history = NavHistoryOp::None;
                    self.loading = false;
                    self.list_rx = None;
                }
                Err(mpsc::TryRecvError::Empty) => {
                    ui.request_repaint_after(Duration::from_millis(40));
                }
            }
        }

        if let Some(rx) = &self.mkdir_rx {
            match rx.try_recv() {
                Ok(Ok(created)) => {
                    self.mkdir_rx = None;
                    self.creating_folder = false;
                    self.new_folder_name.clear();
                    self.navigate_to(created, true, true);
                }
                Ok(Err(e)) => {
                    self.mkdir_rx = None;
                    self.error = format!("{e:#}");
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.mkdir_rx = None;
                }
                Err(mpsc::TryRecvError::Empty) => {
                    ui.request_repaint_after(Duration::from_millis(40));
                }
            }
        }
    }
}

fn breadcrumb_segments(path: &str) -> Vec<(String, String)> {
    let trimmed = path.trim();
    if trimmed.is_empty() || trimmed == "/" {
        return vec![("/".to_owned(), "/".to_owned())];
    }
    let mut segs = Vec::new();
    let without_lead = trimmed.trim_start_matches('/');
    let parts: Vec<&str> = without_lead.split('/').filter(|s| !s.is_empty()).collect();
    // Detect Windows drive style `/C:/Users/...`
    let is_win_drive = parts
        .first()
        .is_some_and(|p| p.len() == 2 && p.ends_with(':'));
    if !is_win_drive {
        segs.push(("/".to_owned(), "/".to_owned()));
    }
    let mut acc = String::new();
    for part in parts {
        acc.push('/');
        acc.push_str(part);
        segs.push((part.to_owned(), acc.clone()));
    }
    segs
}

fn quick_icon(kind: QuickKind) -> I {
    match kind {
        QuickKind::Home => I::Folders,
        QuickKind::Desktop => I::SplitView,
        QuickKind::Documents => I::FileText,
        QuickKind::Downloads => I::Download,
        QuickKind::Pictures => I::FileImage,
        QuickKind::Root => I::Folder,
    }
}

fn sidebar_item(ui: &mut Ui<'_>, icon: I, label: &str, active: bool, tip: Option<&str>) -> bool {
    let t = ui.theme();
    let fg = if active { t.accent } else { t.foreground };
    let icon_fg = if active { t.accent } else { t.muted_foreground };
    let (_, r) = ui
        .row()
        .w_fill()
        .h(28)
        .px(8)
        .rounded(5)
        .gap(7)
        .items_center()
        .bg(t.accent.alpha(if active { 0.14 } else { 0. }))
        .hover(|s| s.bg(t.accent.alpha(if active { 0.19 } else { 0.08 })))
        .children_with_response(|ui| {
            ui.icon(icon).size(14).text_color(icon_fg);
            ui.text(label)
                .text_size(12)
                .when(active, |tx| tx.font_medium())
                .text_color(fg)
                .w_fill()
                .truncate();
        });
    if let Some(tip) = tip {
        ui.tooltip(&r, tip);
    }
    if r.hovered() {
        ui.set_cursor(cpui::CursorIcon::Pointer);
    }
    r.clicked()
}

fn format_mtime(sec: i64) -> String {
    if sec == 0 {
        return String::new();
    }
    chrono::DateTime::from_timestamp(sec, 0)
        .map(|dt| {
            dt.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_default()
}

impl Desktop {
    pub(super) fn open_peer_browser(
        &mut self,
        ui: &mut Ui<'_>,
        session: Arc<PeerSession>,
        left: bool,
        initial_path: Option<String>,
    ) {
        if !self.has_job() {
            self.insert_job(self.settings.new_job());
        }
        let dev_id = session.device_id.clone();
        let fallback_recent = self
            .peer
            .store_snapshot()
            .trusted
            .get(&dev_id)
            .and_then(|t| t.recent_dirs.first().cloned());
        self.peer_browser.reset_nav();
        self.peer_browser.session = Some(session);
        self.peer_browser.left = left;
        self.peer_browser
            .request_roots(initial_path.or(fallback_recent));
        ui.open_dialog("peer-browser");
    }

    pub(super) fn peer_browser_sheet(&mut self, ui: &mut Ui<'_>) {
        if !ui.is_dialog_open("peer-browser") {
            if self.peer_browser.session.is_some() {
                self.peer_browser.session = None;
                self.peer_browser.reset_nav();
            }
            return;
        }
        let Some(sess) = self.peer_browser.session.clone() else {
            ui.close_dialog("peer-browser");
            return;
        };
        if !sess.alive.load(Relaxed) {
            ui.close_dialog("peer-browser");
            self.peer_browser.session = None;
            self.peer_browser.reset_nav();
            ui.toast(tr("与远程设备的联机已断开")).danger();
            return;
        }

        self.peer_browser.poll(ui);

        let dev_id = sess.device_id.clone();
        let dev_name = sess.device_name.clone();
        let dev_os = sess.os.label();
        let dev_ip = sess.remote_addr.ip().to_string();
        let rtt_ms = (sess.rtt.as_secs_f64() * 1000.0).max(0.1);
        let read_only = sess.read_only.load(Relaxed);
        let left = self.peer_browser.left;

        let store_snap = self.peer.store_snapshot();
        let pinned_dirs: Vec<String> = store_snap
            .trusted
            .get(&dev_id)
            .map(|t| t.pinned_dirs.clone())
            .unwrap_or_default();
        let recent_dirs: Vec<String> = store_snap
            .trusted
            .get(&dev_id)
            .map(|t| t.recent_dirs.clone())
            .unwrap_or_default();

        let width = (ui.window_size().0 - 60.).clamp(680., 880.) as u32;
        let title = if left {
            "选择左侧远程设备目录"
        } else {
            "选择右侧远程设备目录"
        };

        let mut apply_path: Option<String> = None;
        let mut toggle_pin: Option<String> = None;

        sheet(ui, "peer-browser", title, width, |ui| {
            let t = ui.theme();
            let b = &mut self.peer_browser;

            // 1. Device Identity Banner
            ui.row()
                .w_fill()
                .px(12)
                .py(8)
                .rounded(8)
                .bg(t.muted)
                .border(1, t.border)
                .items_center()
                .gap(8)
                .children(|ui| {
                    ui.icon(I::HardDrive).size(16).text_color(green(t));
                    ui.text(&dev_name).font_semibold().text_size(13);
                    ui.text(format!("{dev_os} · {dev_ip} · {rtt_ms:.1} ms"))
                        .text_size(12)
                        .muted();
                    if read_only {
                        ui.row()
                            .px(6)
                            .h(18)
                            .rounded(4)
                            .bg(orange(t).alpha(0.14))
                            .items_center()
                            .children(|ui| {
                                ui.text(tr("只读"))
                                    .text_size(11)
                                    .font_medium()
                                    .text_color(orange(t));
                            });
                    }
                    if b.loading && !b.entries.is_empty() {
                        ui.text(tr("正在读取…")).text_size(12).text_color(t.accent);
                    }
                    ui.spacer();
                    if !b.current_path.is_empty() {
                        let is_pinned = pinned_dirs.contains(&b.current_path);
                        let star_color = if is_pinned {
                            orange(t)
                        } else {
                            t.muted_foreground
                        };
                        let (_, star_r) = ui
                            .row()
                            .px(8)
                            .h(24)
                            .rounded(5)
                            .items_center()
                            .gap(5)
                            .bg(orange(t).alpha(if is_pinned { 0.12 } else { 0. }))
                            .hover(|s| {
                                s.bg(if is_pinned {
                                    orange(t).alpha(0.18)
                                } else {
                                    t.accent.alpha(0.08)
                                })
                            })
                            .children_with_response(|ui| {
                                ui.icon(I::Star).size(14).text_color(star_color);
                                ui.text(if is_pinned {
                                    tr("已收藏")
                                } else {
                                    tr("收藏")
                                })
                                .text_size(12)
                                .when(is_pinned, |tx| tx.font_medium().text_color(orange(t)))
                                .when(!is_pinned, |tx| tx.muted());
                            });
                        ui.tooltip(
                            &star_r,
                            if is_pinned {
                                tr("取消收藏此目录")
                            } else {
                                tr("收藏当前目录以便快速访问")
                            },
                        );
                        if star_r.hovered() {
                            ui.set_cursor(cpui::CursorIcon::Pointer);
                        }
                        if star_r.clicked() {
                            toggle_pin = Some(b.current_path.clone());
                        }
                    }
                });

            // 2. Navigation Toolbar (Back / Forward / Up / Refresh / Breadcrumbs / Filter / Mkdir)
            let mut nav_target: Option<(String, NavHistoryOp, bool)> = None;
            let mut filter_active = false;
            ui.row().w_fill().items_center().gap(4).children(|ui| {
                if ui
                    .button(tr("后退"))
                    .small()
                    .ghost()
                    .icon(I::ArrowLeft)
                    .icon_only()
                    .tooltip(tr("后退"))
                    .disabled(b.back_stack.is_empty() || b.loading)
                    .clicked()
                    && let Some(prev) = b.back_stack.last().cloned()
                {
                    nav_target = Some((prev, NavHistoryOp::Back, false));
                }
                if ui
                    .button(tr("前进"))
                    .small()
                    .ghost()
                    .icon(I::ArrowRight)
                    .icon_only()
                    .tooltip(tr("前进"))
                    .disabled(b.forward_stack.is_empty() || b.loading)
                    .clicked()
                    && let Some(next) = b.forward_stack.last().cloned()
                {
                    nav_target = Some((next, NavHistoryOp::Forward, false));
                }
                if ui
                    .button(tr("上级目录"))
                    .small()
                    .ghost()
                    .icon(I::ArrowUp)
                    .icon_only()
                    .tooltip(tr("上级目录"))
                    .disabled(b.parent_path.is_none())
                    .clicked()
                    && let Some(par) = b.parent_path.clone()
                {
                    nav_target = Some((par, NavHistoryOp::Push(b.current_path.clone()), false));
                }
                if icon_btn(ui, I::Sync, "刷新").clicked() && !b.current_path.is_empty() {
                    sess.invalidate_dir_cache(&b.current_path);
                    b.last_prefetched.clear();
                    nav_target = Some((b.current_path.clone(), NavHistoryOp::None, true));
                }

                // Breadcrumbs OR Editable Path Input
                if b.editing_path {
                    let inp = ui
                        .text_input(&mut b.path_draft)
                        .w_fill()
                        .autofocus()
                        .placeholder(tr("输入远程目录路径后按回车"))
                        .response();
                    if inp.submitted() && !b.path_draft.trim().is_empty() {
                        nav_target = Some((
                            b.path_draft.trim().to_owned(),
                            NavHistoryOp::Push(b.current_path.clone()),
                            false,
                        ));
                    }
                    if ui.key_pressed(Key::Escape) {
                        b.editing_path = false;
                    }
                } else {
                    let segs = breadcrumb_segments(&b.current_path);
                    let collapsed = segs.len() > 5;
                    let visible_segs = if collapsed {
                        &segs[segs.len() - 4..]
                    } else {
                        &segs[..]
                    };
                    ui.row()
                        .w_fill()
                        .h(29)
                        .px(6)
                        .rounded(6)
                        .bg(t.muted)
                        .border(1, t.border)
                        .items_center()
                        .gap(2)
                        .children(|ui| {
                            if collapsed {
                                // Keep root always clickable + clickable `…` jumping to nearest hidden ancestor
                                let (root_label, root_full) = &segs[0];
                                if ui.button(root_label).small().ghost().clicked() {
                                    nav_target = Some((
                                        root_full.clone(),
                                        NavHistoryOp::Push(b.current_path.clone()),
                                        false,
                                    ));
                                }
                                ui.icon(I::ChevronRight)
                                    .size(12)
                                    .text_color(t.muted_foreground);
                                let hidden_parent = &segs[segs.len() - 5];
                                if ui
                                    .button("…")
                                    .small()
                                    .ghost()
                                    .tooltip(&hidden_parent.1)
                                    .clicked()
                                {
                                    nav_target = Some((
                                        hidden_parent.1.clone(),
                                        NavHistoryOp::Push(b.current_path.clone()),
                                        false,
                                    ));
                                }
                                ui.icon(I::ChevronRight)
                                    .size(12)
                                    .text_color(t.muted_foreground);
                            }
                            for (i, (label, full)) in visible_segs.iter().enumerate() {
                                if i > 0 {
                                    ui.icon(I::ChevronRight)
                                        .size(12)
                                        .text_color(t.muted_foreground);
                                }
                                if ui.button(label).small().ghost().clicked() {
                                    nav_target = Some((
                                        full.clone(),
                                        NavHistoryOp::Push(b.current_path.clone()),
                                        false,
                                    ));
                                }
                            }
                            ui.spacer();
                            if icon_btn(ui, I::Edit, "手动编辑路径").clicked() {
                                b.path_draft = b.current_path.clone();
                                b.editing_path = true;
                            }
                        });
                }

                let filter_resp = ui
                    .text_input(&mut b.filter_query)
                    .w(148)
                    .icon(I::Search)
                    .placeholder(tr("筛选当前目录"))
                    .clearable()
                    .response();
                filter_active = filter_resp.focused() || filter_resp.changed();

                if !read_only
                    && ui
                        .button(tr("新建文件夹"))
                        .small()
                        .outline()
                        .icon(I::Plus)
                        .icon_only()
                        .tooltip(tr("新建文件夹"))
                        .clicked()
                {
                    b.creating_folder = !b.creating_folder;
                    b.new_folder_name.clear();
                }
            });

            // Optional inline New Folder bar
            if b.creating_folder && !read_only {
                ui.row()
                    .w_fill()
                    .px(10)
                    .py(8)
                    .rounded(6)
                    .bg(t.secondary)
                    .border(1, t.accent.alpha(0.30))
                    .items_center()
                    .gap(8)
                    .children(|ui| {
                        ui.icon(I::Folder).size(15).text_color(t.accent);
                        let inp = ui
                            .text_input(&mut b.new_folder_name)
                            .w_fill()
                            .autofocus()
                            .placeholder(tr("输入新文件夹名称，按回车创建"))
                            .response();
                        let can_mkdir = !b.new_folder_name.trim().is_empty()
                            && b.mkdir_rx.is_none()
                            && !b.current_path.is_empty();
                        let submit = (inp.submitted() && can_mkdir)
                            || ui
                                .button(tr("创建"))
                                .small()
                                .primary()
                                .disabled(!can_mkdir)
                                .clicked();
                        if ui.button(tr("取消")).small().ghost().clicked() {
                            b.creating_folder = false;
                        }
                        if submit && can_mkdir {
                            let s = sess.clone();
                            let parent = b.current_path.clone();
                            let name = b.new_folder_name.trim().to_owned();
                            let (tx, rx) = mpsc::channel();
                            b.mkdir_rx = Some(rx);
                            std::thread::Builder::new()
                                .name("peer-mkdir".into())
                                .spawn(move || {
                                    let _ =
                                        tx.send(s.mkdir(&parent, &name).map(|r| r.created_path));
                                })
                                .ok();
                        }
                    });
            }

            if !b.error.is_empty() {
                ui.row()
                    .w_fill()
                    .px(10)
                    .py(7)
                    .rounded(6)
                    .bg(t.danger.alpha(0.10))
                    .border(1, t.danger.alpha(0.30))
                    .items_center()
                    .gap(8)
                    .children(|ui| {
                        ui.icon(I::Alert).size(14).text_color(t.danger);
                        ui.text(message_text(&b.error))
                            .text_size(12)
                            .text_color(t.danger)
                            .w_fill();
                    });
            }

            // 3. Split Body: Left Quick/Volumes/Pinned Sidebar + Right Directory Virtual List
            let filtered = b.filtered_indices();
            if filtered.is_empty() {
                b.selected_idx = None;
            } else if let Some(sel) = b.selected_idx
                && sel >= filtered.len()
            {
                b.selected_idx = Some(filtered.len() - 1);
            }

            // Keyboard navigation only when NOT typing in path, mkdir, or filter input
            if !b.editing_path && !b.creating_folder && !filter_active {
                if ui.key_pressed(Key::Down) && !filtered.is_empty() {
                    let next = match b.selected_idx {
                        Some(cur) => (cur + 1).min(filtered.len() - 1),
                        None => 0,
                    };
                    b.selected_idx = Some(next);
                } else if ui.key_pressed(Key::Up) && !filtered.is_empty() {
                    let prev = match b.selected_idx {
                        Some(cur) => cur.saturating_sub(1),
                        None => 0,
                    };
                    b.selected_idx = Some(prev);
                } else if ui.key_pressed(Key::Enter)
                    && let Some(pos) = b.selected_idx
                    && let Some(&real_idx) = filtered.get(pos)
                    && let Some(entry) = b.entries.get(real_idx)
                    && entry.is_dir
                {
                    let child = b.join_child(&entry.name);
                    nav_target = Some((child, NavHistoryOp::Push(b.current_path.clone()), false));
                } else if ui.key_pressed(Key::Backspace)
                    && b.filter_query.is_empty()
                    && let Some(par) = b.parent_path.clone()
                {
                    nav_target = Some((par, NavHistoryOp::Push(b.current_path.clone()), false));
                }
            }

            ui.row().fill().gap(10).children(|ui| {
                // Left Sidebar
                ui.scroll()
                    .w(208)
                    .h_fill()
                    .p(8)
                    .rounded(8)
                    .bg(t.muted)
                    .border(1, t.border)
                    .gap(3)
                    .children(|ui| {
                        let mut first_section = true;
                        let mut section_hdr = |ui: &mut Ui<'_>, title: &str| {
                            ui.row()
                                .w_fill()
                                .px(6)
                                .pt(if first_section { 2 } else { 8 })
                                .pb(2)
                                .children(|ui| {
                                    ui.text(title).text_size(11).font_semibold().muted();
                                });
                            first_section = false;
                        };
                        if let Some(roots) = &b.roots {
                            if !roots.quick.is_empty() {
                                section_hdr(ui, tr("常用位置"));
                                for q in &roots.quick {
                                    let active = b.current_path == q.path;
                                    if sidebar_item(
                                        ui,
                                        quick_icon(q.kind),
                                        &q.label,
                                        active,
                                        Some(&q.path),
                                    ) {
                                        nav_target = Some((
                                            q.path.clone(),
                                            NavHistoryOp::Push(b.current_path.clone()),
                                            false,
                                        ));
                                    }
                                }
                            }
                            if !roots.volumes.is_empty() {
                                section_hdr(ui, tr("存储卷 / 磁盘"));
                                for vol in &roots.volumes {
                                    let active = b.current_path == vol.path;
                                    let (_, hit) = ui
                                        .column()
                                        .w_fill()
                                        .px(8)
                                        .py(6)
                                        .rounded(5)
                                        .bg(t.accent.alpha(if active { 0.14 } else { 0. }))
                                        .hover(|s| {
                                            s.bg(t.accent.alpha(if active { 0.19 } else { 0.08 }))
                                        })
                                        .gap(3)
                                        .children_with_response(|ui| {
                                            ui.row().w_fill().items_center().gap(6).children(
                                                |ui| {
                                                    ui.icon(I::HardDrive).size(14).text_color(
                                                        if active {
                                                            t.accent
                                                        } else {
                                                            t.muted_foreground
                                                        },
                                                    );
                                                    ui.text(&vol.name)
                                                        .text_size(12)
                                                        .font_medium()
                                                        .when(active, |tx| tx.text_color(t.accent))
                                                        .w_fill()
                                                        .truncate();
                                                },
                                            );
                                            if vol.total_bytes > 0 {
                                                ui.text(tf(
                                                    "可用 {0} / {1}",
                                                    &[
                                                        &bytes(vol.free_bytes),
                                                        &bytes(vol.total_bytes),
                                                    ],
                                                ))
                                                .text_size(11)
                                                .muted();
                                                let used_ratio = (1.0
                                                    - (vol.free_bytes as f64
                                                        / vol.total_bytes as f64)
                                                        .clamp(0.0, 1.0))
                                                .clamp(0.0, 1.0);
                                                let mut bar_theme = t;
                                                bar_theme.muted = t.border;
                                                bar_theme.accent = if used_ratio > 0.90 {
                                                    t.danger
                                                } else if used_ratio > 0.80 {
                                                    orange(t)
                                                } else {
                                                    t.accent
                                                };
                                                ui.with_theme(bar_theme, |ui| {
                                                    ui.progress(used_ratio).w_fill();
                                                });
                                            }
                                        });
                                    ui.tooltip(&hit, &vol.path);
                                    if hit.hovered() {
                                        ui.set_cursor(cpui::CursorIcon::Pointer);
                                    }
                                    if hit.clicked() {
                                        nav_target = Some((
                                            vol.path.clone(),
                                            NavHistoryOp::Push(b.current_path.clone()),
                                            false,
                                        ));
                                    }
                                }
                            }
                        }

                        if !pinned_dirs.is_empty() {
                            section_hdr(ui, tr("收藏目录"));
                            for p in &pinned_dirs {
                                let label = p
                                    .trim_end_matches('/')
                                    .rsplit('/')
                                    .next()
                                    .filter(|s| !s.is_empty())
                                    .unwrap_or(p);
                                let active = b.current_path == *p;
                                if sidebar_item(ui, I::Star, label, active, Some(p)) {
                                    nav_target = Some((
                                        p.clone(),
                                        NavHistoryOp::Push(b.current_path.clone()),
                                        false,
                                    ));
                                }
                            }
                        }

                        if !recent_dirs.is_empty() {
                            section_hdr(ui, tr("最近访问"));
                            for p in recent_dirs.iter().take(5) {
                                let label = p
                                    .trim_end_matches('/')
                                    .rsplit('/')
                                    .next()
                                    .filter(|s| !s.is_empty())
                                    .unwrap_or(p);
                                let active = b.current_path == *p;
                                if sidebar_item(ui, I::History, label, active, Some(p)) {
                                    nav_target = Some((
                                        p.clone(),
                                        NavHistoryOp::Push(b.current_path.clone()),
                                        false,
                                    ));
                                }
                            }
                        }
                    });

                // Right Main Virtual Directory List
                ui.column()
                    .fill()
                    .rounded(8)
                    .bg(t.background)
                    .border(1, t.border)
                    .overflow_hidden()
                    .children(|ui| {
                        // Sortable Column Header (aligned identically to row columns: Name | Modified | Size)
                        let mut toggle_col: Option<SortColumn> = None;
                        let sort_arrow = |col: SortColumn| -> Option<I> {
                            (b.sort_col == col).then_some(if b.sort_desc {
                                I::ChevronDown
                            } else {
                                I::ChevronUp
                            })
                        };
                        ui.row()
                            .w_fill()
                            .h(30)
                            .px(10)
                            .bg(t.muted)
                            .items_center()
                            .gap(8)
                            .children(|ui| {
                                let (_, name_r) = ui
                                    .row()
                                    .w_fill()
                                    .h(24)
                                    .items_center()
                                    .gap(4)
                                    .children_with_response(|ui| {
                                        ui.text(tr("名称"))
                                            .text_size(12)
                                            .font_medium()
                                            .when(b.sort_col == SortColumn::Name, |tx| {
                                                tx.text_color(t.foreground)
                                            })
                                            .when(b.sort_col != SortColumn::Name, |tx| tx.muted());
                                        if let Some(ic) = sort_arrow(SortColumn::Name) {
                                            ui.icon(ic).size(12).text_color(t.accent);
                                        }
                                    });
                                if name_r.hovered() {
                                    ui.set_cursor(cpui::CursorIcon::Pointer);
                                }
                                if name_r.clicked() {
                                    toggle_col = Some(SortColumn::Name);
                                }

                                let (_, mod_r) = ui
                                    .row()
                                    .w(128)
                                    .h(24)
                                    .items_center()
                                    .gap(4)
                                    .children_with_response(|ui| {
                                        ui.text(tr("修改时间"))
                                            .text_size(12)
                                            .font_medium()
                                            .when(b.sort_col == SortColumn::Modified, |tx| {
                                                tx.text_color(t.foreground)
                                            })
                                            .when(b.sort_col != SortColumn::Modified, |tx| {
                                                tx.muted()
                                            });
                                        if let Some(ic) = sort_arrow(SortColumn::Modified) {
                                            ui.icon(ic).size(12).text_color(t.accent);
                                        }
                                    });
                                if mod_r.hovered() {
                                    ui.set_cursor(cpui::CursorIcon::Pointer);
                                }
                                if mod_r.clicked() {
                                    toggle_col = Some(SortColumn::Modified);
                                }

                                let (_, size_r) = ui
                                    .row()
                                    .w(76)
                                    .h(24)
                                    .items_center()
                                    .justify_end()
                                    .gap(4)
                                    .children_with_response(|ui| {
                                        if let Some(ic) = sort_arrow(SortColumn::Size) {
                                            ui.icon(ic).size(12).text_color(t.accent);
                                        }
                                        ui.text(tr("大小"))
                                            .text_size(12)
                                            .font_medium()
                                            .when(b.sort_col == SortColumn::Size, |tx| {
                                                tx.text_color(t.foreground)
                                            })
                                            .when(b.sort_col != SortColumn::Size, |tx| tx.muted());
                                    });
                                if size_r.hovered() {
                                    ui.set_cursor(cpui::CursorIcon::Pointer);
                                }
                                if size_r.clicked() {
                                    toggle_col = Some(SortColumn::Size);
                                }
                            });
                        line(ui);
                        if let Some(col) = toggle_col {
                            b.toggle_sort(col);
                        }

                        if b.loading && b.entries.is_empty() {
                            ui.column().fill().center().gap(6).children(|ui| {
                                ui.icon(I::Sync).size(24).text_color(t.accent);
                                ui.text(tr("正在读取远程目录…")).text_size(13).muted();
                            });
                        } else if filtered.is_empty() {
                            ui.column().fill().center().gap(6).children(|ui| {
                                ui.icon(I::FolderOpen)
                                    .size(26)
                                    .text_color(t.muted_foreground);
                                ui.text(if b.filter_query.is_empty() {
                                    tr("当前目录为空")
                                } else {
                                    tr("没有匹配的文件夹或文件")
                                })
                                .text_size(13)
                                .muted();
                            });
                        } else {
                            let mut clicked_row: Option<(usize, bool, bool)> = None;
                            let count = filtered.len();
                            ui.list(count).row_height(32).fill().show(|ui, i| {
                                let real_idx = filtered[i];
                                let entry = &b.entries[real_idx];
                                let selected = b.selected_idx == Some(i);
                                let row_bg = t.accent.alpha(if selected { 0.16 } else { 0. });
                                let (_, resp) = ui
                                    .row()
                                    .w_fill()
                                    .h(32)
                                    .px(10)
                                    .gap(8)
                                    .items_center()
                                    .bg(row_bg)
                                    .hover(|s| {
                                        s.bg(t.accent.alpha(if selected { 0.21 } else { 0.08 }))
                                    })
                                    .children_with_response(|ui| {
                                        let icon =
                                            if entry.is_dir { I::Folder } else { I::FileText };
                                        let icon_color = if !entry.is_dir {
                                            t.muted_foreground
                                        } else if !entry.readable {
                                            orange(t)
                                        } else {
                                            t.accent
                                        };
                                        ui.icon(icon).size(15).text_color(icon_color);
                                        let name_text =
                                            ui.text(&entry.name).text_size(13).w_fill().truncate();
                                        if entry.is_dir {
                                            name_text.font_medium();
                                        } else {
                                            name_text.muted();
                                        }
                                        if !entry.readable {
                                            ui.icon(I::Warning).size(13).text_color(orange(t));
                                        }
                                        ui.text(format_mtime(entry.modified_sec))
                                            .text_size(12)
                                            .muted()
                                            .w(128);
                                        ui.text(if entry.is_dir {
                                            String::from("—")
                                        } else {
                                            bytes(entry.size)
                                        })
                                        .text_size(12)
                                        .muted()
                                        .text_align(cpui::Align::End)
                                        .w(76);
                                    });
                                if resp.hovered() && entry.is_dir {
                                    ui.set_cursor(cpui::CursorIcon::Pointer);
                                }
                                if resp.double_clicked() && entry.is_dir {
                                    clicked_row = Some((i, true, true));
                                } else if resp.clicked() && entry.is_dir {
                                    clicked_row = Some((i, false, true));
                                }
                            });

                            if let Some((vis_i, dbl, is_dir)) = clicked_row
                                && is_dir
                            {
                                let real_idx = filtered[vis_i];
                                let child_path = b.join_child(&b.entries[real_idx].name);
                                if dbl {
                                    nav_target = Some((
                                        child_path,
                                        NavHistoryOp::Push(b.current_path.clone()),
                                        false,
                                    ));
                                } else if b.selected_idx == Some(vis_i) {
                                    // Clicking an already-selected folder deselects it (reverts to current dir)
                                    b.selected_idx = None;
                                } else {
                                    b.selected_idx = Some(vis_i);
                                    b.prefetch_child(child_path);
                                }
                            }
                        }
                    });
            });

            // 4. Footer: Options + Item Counts + Target Preview + Confirm Buttons
            line(ui);
            let selected_sub = b
                .selected_idx
                .and_then(|pos| filtered.get(pos))
                .and_then(|&ri| b.entries.get(ri))
                .filter(|e| e.is_dir)
                .map(|e| b.join_child(&e.name));
            let has_selected_sub = selected_sub.is_some();
            let chosen_path = selected_sub.unwrap_or_else(|| b.current_path.clone());
            let dir_count = filtered.iter().filter(|&&ri| b.entries[ri].is_dir).count();
            let file_count = filtered.len().saturating_sub(dir_count);

            let mut reload_opts = false;
            ui.row().w_fill().items_center().gap(10).children(|ui| {
                if ui.checkbox(&mut b.show_hidden, tr("显示隐藏")).changed() {
                    reload_opts = true;
                }
                if ui.checkbox(&mut b.folders_only, tr("仅文件夹")).changed() {
                    reload_opts = true;
                }
                ui.text(tf("{0} 个文件夹 · {1} 个文件", &[&dir_count, &file_count]))
                    .text_size(12)
                    .muted();
                ui.spacer();
                let target_preview = format!("[{dev_name}] {chosen_path}");
                ui.text(&target_preview)
                    .text_size(12)
                    .font_medium()
                    .text_color(t.accent)
                    .truncate()
                    .tooltip(&target_preview);
                if has_selected_sub && ui.button(tr("改用当前目录")).small().ghost().clicked()
                {
                    b.selected_idx = None;
                }
            });

            if reload_opts && !b.current_path.is_empty() {
                nav_target = Some((b.current_path.clone(), NavHistoryOp::None, false));
            }
            if let Some((path, history_op, bypass)) = nav_target {
                b.navigate_with_op(path, history_op, bypass);
            }

            ui.row().w_fill().pt(2).justify_end().gap(8).children(|ui| {
                if ui.button(tr("取消")).outline().clicked() {
                    ui.close_dialog("peer-browser");
                }
                let confirm_label = match (left, has_selected_sub) {
                    (true, true) => tr("使用选中文件夹（左侧）"),
                    (false, true) => tr("使用选中文件夹（右侧）"),
                    (true, false) => tr("使用此目录（左侧）"),
                    (false, false) => tr("使用此目录（右侧）"),
                };
                if ui
                    .button(confirm_label)
                    .primary()
                    .disabled(chosen_path.is_empty())
                    .clicked()
                {
                    apply_path = Some(chosen_path);
                    ui.close_dialog("peer-browser");
                }
            });
        });

        if let Some(pin_path) = toggle_pin {
            let added = self.peer.toggle_pinned_dir(&dev_id, &pin_path);
            ui.toast(if added {
                tr("已收藏此远程目录")
            } else {
                tr("已取消收藏")
            })
            .success();
        }

        if let Some(remote_path) = apply_path {
            self.peer.record_recent_dir(&dev_id, &remote_path);
            let uri = crate::peer::format_peer_uri(&dev_id, &remote_path);
            let index = self.pair;
            let pair = &mut self.edit().pairs[index];
            if left {
                pair.left = uri;
            } else {
                pair.right = uri;
            }
            self.reset();
            self.changed();
        }
    }
}
