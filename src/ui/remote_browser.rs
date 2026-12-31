//! Native-grade Remote Directory Browser for connected ShadowFileSync Peer devices.
//! Features:
//! - Left sidebar with Quick Locations (Home/Desktop/Documents/Downloads/Pictures),
//!   Volumes/Drives (with free/total capacity), Starred/Pinned dirs, and Recent dirs
//! - Top navigation bar with Back/Forward/Up/Refresh, clickable interactive Breadcrumbs,
//!   editable path bar toggle, instant local filter, and in-place New Folder creation
//! - Virtualized directory list with folders-first + grayed-out reference files,
//!   single-click highlight + background Prefetch, double-click / Enter navigation,
//!   Backspace up, Up/Down arrow navigation, and 10s directory cache
use super::peer::{device_icon, peer_device_icon, pill};
use super::*;
use crate::peer::client::PeerSession;
use crate::peer::protocol::{GetRootsResp, ListDirResp, QuickKind};
use std::collections::VecDeque;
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

/// The virtual list renders many frames for one directory. Sort once per
/// column change and only filter that order when the search text changes.
#[derive(Default)]
struct DirectoryView {
    names: Vec<String>,
    order: Vec<usize>,
    query: Option<String>,
    filtered: Arc<Vec<usize>>,
    directories: usize,
}

#[derive(Default)]
pub(super) struct RemoteBrowser {
    session: Option<Arc<PeerSession>>,
    left: bool,
    roots: Option<GetRootsResp>,
    seen_policy_epoch: u64,
    current_path: String,
    breadcrumbs: std::sync::OnceLock<Vec<(String, String)>>,
    page: Arc<ListDirResp>,
    selected_idx: Option<usize>,
    view: DirectoryView,
    reveal_row: Option<usize>,
    destination: (usize, usize),
    prefetch: Option<std::thread::JoinHandle<()>>,
    requested_path: Option<String>,
    sort_col: SortColumn,
    sort_desc: bool,
    back_stack: VecDeque<String>,
    forward_stack: VecDeque<String>,
    pending_history: NavHistoryOp,
    filter_query: String,
    editing_path: bool,
    focus_input: bool,
    path_draft: String,
    show_hidden: bool,
    folders_only: bool,
    creating_folder: bool,
    new_folder_name: String,
    loading: bool,
    error: String,
    fallback_initial: bool,
    roots_rx: Option<mpsc::Receiver<Result<GetRootsResp>>>,
    list_rx: Option<mpsc::Receiver<(String, Result<Arc<ListDirResp>>)>>,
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
        self.breadcrumbs.take();
        self.page = Arc::default();
        self.view = DirectoryView::default();
        self.reveal_row = None;
        self.requested_path = None;
        self.selected_idx = None;
        self.back_stack.clear();
        self.forward_stack.clear();
        self.pending_history = NavHistoryOp::None;
        self.filter_query.clear();
        self.editing_path = false;
        self.focus_input = false;
        self.path_draft.clear();
        self.creating_folder = false;
        self.new_folder_name.clear();
        self.loading = false;
        self.error.clear();
        self.fallback_initial = false;
        self.roots_rx = None;
        self.list_rx = None;
        self.mkdir_rx = None;
        self.last_prefetched.clear();
    }

    fn request_roots(&mut self, initial_path: Option<String>, fallback_initial: bool) {
        let Some(sess) = self.session.clone() else {
            return;
        };
        let (tx, rx) = mpsc::channel();
        let first = crate::peer::protocol::ListDirReq {
            path: initial_path.clone().unwrap_or_default(),
            include_files: !self.folders_only,
            include_hidden: self.show_hidden,
            unlimited: false,
        };
        self.requested_path = initial_path;
        self.fallback_initial = fallback_initial;
        self.roots_rx = Some(rx);
        self.loading = true;
        std::thread::Builder::new()
            .name("peer-roots".into())
            .spawn(move || {
                let _ = tx.send(sess.get_roots(Some(first)));
            })
            .ok();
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
        if self.mkdir_rx.is_some() || self.list_rx.is_some() || self.roots_rx.is_some() {
            return;
        }
        self.requested_path = None;
        self.pending_history = history_op;
        self.selected_idx = None;
        self.filter_query.clear();
        self.editing_path = false;
        self.focus_input = false;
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
        if child_path == self.last_prefetched
            || self.prefetch.as_ref().is_some_and(|h| !h.is_finished())
        {
            return;
        }
        let Some(sess) = self.session.clone() else {
            return;
        };
        self.last_prefetched = child_path.clone();
        let include_files = !self.folders_only;
        let include_hidden = self.show_hidden;
        self.prefetch = std::thread::Builder::new()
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
        self.view.order.clear();
        self.view.query = None;
        self.selected_idx = None;
    }

    fn filtered_indices(&mut self) -> Arc<Vec<usize>> {
        let v = &mut self.view;
        if v.order.is_empty() && !self.page.entries.is_empty() {
            if v.names.is_empty() {
                v.names = self
                    .page
                    .entries
                    .iter()
                    .map(|e| e.name.to_lowercase())
                    .collect();
            }
            v.order = (0..self.page.entries.len()).collect();
            v.order.sort_unstable_by(|&i, &j| {
                let a = &self.page.entries[i];
                let b = &self.page.entries[j];
                b.is_dir.cmp(&a.is_dir).then_with(|| {
                    let ord = match self.sort_col {
                        SortColumn::Name => std::cmp::Ordering::Equal,
                        SortColumn::Modified => (a.modified_sec, a.modified_nsec)
                            .cmp(&(b.modified_sec, b.modified_nsec)),
                        SortColumn::Size => a.size.cmp(&b.size),
                    }
                    .then_with(|| v.names[i].cmp(&v.names[j]))
                    .then_with(|| a.name.cmp(&b.name));
                    if self.sort_desc { ord.reverse() } else { ord }
                })
            });
        }
        if v.query.as_ref() != Some(&self.filter_query) {
            let query = self.filter_query.trim().to_lowercase();
            let visible: Vec<_> = v
                .order
                .iter()
                .copied()
                .filter(|&i| query.is_empty() || v.names[i].contains(&query))
                .collect();
            v.directories = visible.partition_point(|&i| self.page.entries[i].is_dir);
            v.filtered = Arc::new(visible);
            v.query = Some(self.filter_query.clone());
            self.selected_idx = None;
            self.reveal_row = Some(0);
        }
        Arc::clone(&v.filtered)
    }

    fn ready(&self) -> bool {
        !self.loading
            && self.error.is_empty()
            && !self.current_path.is_empty()
            && !self.editing_path
            && !self.creating_folder
            && self.mkdir_rx.is_none()
            && self.session.as_ref().is_some_and(|s| {
                s.alive.load(Relaxed)
                    && !s.reconnecting.load(Relaxed)
                    && s.policy_epoch.load(Relaxed) == self.seen_policy_epoch
            })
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
                self.reset_nav();
                self.request_roots(cur, true);
            }
        }

        if let Some(rx) = &self.roots_rx {
            match rx.try_recv() {
                Ok(Ok(r)) => {
                    let path = self
                        .requested_path
                        .take()
                        .filter(|p| !p.is_empty())
                        .unwrap_or_else(|| r.default_path.clone());
                    let unavailable = r.restricted && r.quick.is_empty();
                    self.roots = Some(r);
                    self.roots_rx = None;
                    if unavailable {
                        self.loading = false;
                        self.error = tr("对方尚未共享可用的文件夹").into();
                    } else {
                        self.navigate_with_op(path, NavHistoryOp::None, false);
                    }
                }
                Ok(Err(e)) => {
                    self.error = format!("{e:#}");
                    self.loading = false;
                    self.roots_rx = None;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.error = tr("远程操作已中断，请重试").into();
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
                            if !prev.is_empty() && prev != resp.canonical_path {
                                // Back/Forward only transfer entries between stacks.
                                // Bound the sum on new navigation in long-lived dialogs.
                                if self.back_stack.len() >= 512 {
                                    self.back_stack.pop_front();
                                }
                                self.back_stack.push_back(prev);
                                self.forward_stack.clear();
                            }
                        }
                        NavHistoryOp::Back => {
                            let _ = self.back_stack.pop_back();
                            if !self.current_path.is_empty()
                                && self.current_path != resp.canonical_path
                            {
                                self.forward_stack.push_back(self.current_path.clone());
                            }
                        }
                        NavHistoryOp::Forward => {
                            let _ = self.forward_stack.pop_back();
                            if !self.current_path.is_empty()
                                && self.current_path != resp.canonical_path
                            {
                                self.back_stack.push_back(self.current_path.clone());
                            }
                        }
                    }
                    self.current_path = resp.canonical_path.clone();
                    self.fallback_initial = false;
                    self.breadcrumbs.take();
                    self.path_draft = resp.canonical_path.clone();
                    self.page = resp;
                    self.view = DirectoryView::default();
                    self.selected_idx = None;
                    self.loading = false;
                    self.error.clear();
                    self.list_rx = None;
                }
                Ok((failed_path, Err(e))) => {
                    self.pending_history = NavHistoryOp::None;
                    self.list_rx = None;
                    // Auto-recover ONCE when an auto-populated `recent_dirs[0]` or a live
                    // `policy_epoch` hot-switch points to a deleted or newly restricted path;
                    // never substitute another folder for an explicit user-navigated path.
                    if self.fallback_initial
                        && let Some(default_path) = self
                            .roots
                            .as_ref()
                            .map(|r| r.default_path.clone())
                            .filter(|d| !d.is_empty() && *d != failed_path)
                    {
                        self.fallback_initial = false;
                        self.navigate_with_op(default_path, NavHistoryOp::None, false);
                    } else {
                        self.fallback_initial = false;
                        self.path_draft = failed_path.clone();
                        self.requested_path = Some(failed_path);
                        self.error = format!("{e:#}");
                        self.loading = false;
                    }
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.error = tr("远程操作已中断，请重试").into();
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
                    self.error = tr("远程操作已中断，请重试").into();
                    self.mkdir_rx = None;
                }
                Err(mpsc::TryRecvError::Empty) => {
                    ui.request_repaint_after(Duration::from_millis(40));
                }
            }
        }
    }
}

// A picked directory is a literal path. Reject selections that the task
// parser would reinterpret as options, macros or a different directory.
fn literal_folder(path: &str) -> bool {
    !path.contains('|')
        && !path.chars().any(char::is_control)
        && path == path.trim_end()
        && (!path.contains('%')
            || crate::paths::expand_macros(path, chrono::Local::now(), false)
                .is_ok_and(|expanded| expanded == path))
}

fn breadcrumb_segments(path: &str) -> Vec<(String, String)> {
    let trimmed = path;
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

fn norm_wire_root(p: &str) -> &str {
    let t = p.trim_end_matches('/');
    if t.is_empty() { "/" } else { t }
}

/// Restricted shares have no navigable ancestors above the shared root.
fn shared_segments<'a>(
    segs: &'a [(String, String)],
    roots: Option<&GetRootsResp>,
) -> &'a [(String, String)] {
    if let Some(roots) = roots.filter(|r| r.restricted) {
        let start = segs
            .iter()
            .position(|(_, path)| {
                roots
                    .quick
                    .iter()
                    .any(|q| norm_wire_root(&q.path) == norm_wire_root(path))
            })
            .unwrap_or(segs.len().saturating_sub(1));
        &segs[start..]
    } else {
        segs
    }
}

fn quick_icon(kind: QuickKind) -> I {
    match kind {
        QuickKind::Home => I::Folders,
        QuickKind::Desktop => I::SplitView,
        QuickKind::Documents => I::FileText,
        QuickKind::Downloads => I::Download,
        QuickKind::Pictures | QuickKind::Camera => I::FileImage,
        QuickKind::Videos | QuickKind::Music | QuickKind::Root => I::Folder,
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
        self.peer_browser.session = Some(session);
        self.peer_browser.reset_nav();
        self.peer_browser.destination = (self.settings.selected, self.pair);
        self.peer_browser.left = left;
        let is_fallback = initial_path.is_none() && fallback_recent.is_some();
        self.peer_browser
            .request_roots(initial_path.or(fallback_recent), is_fallback);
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
        if !sess.alive.load(Relaxed)
            || !crate::peer::get_active_session(&sess.device_id)
                .is_some_and(|s| Arc::ptr_eq(&s, &sess))
        {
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

        let (pinned_dirs, mut recent_dirs) = self
            .peer
            .store
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .trusted
            .get(&dev_id)
            .map(|t| (t.pinned_dirs.clone(), t.recent_dirs.clone()))
            .unwrap_or_default();

        recent_dirs.retain(|path| !pinned_dirs.contains(path));
        let width = (ui.window_size().0 - 60.).clamp(680., 880.) as u32;
        let title = if left {
            "选择左侧远程设备目录"
        } else {
            "选择右侧远程设备目录"
        };

        let destination_ok = self.has_job()
            && self.work.is_none()
            && self.peer_browser.destination == (self.settings.selected, self.pair)
            && self.pair < self.job().pairs.len();
        let mut apply_path: Option<String> = None;
        let mut toggle_pin: Option<String> = None;

        sheet(ui, "peer-browser", title, width, |ui| {
            let t = ui.theme();
            let b = &mut self.peer_browser;

            let busy = b.loading || b.mkdir_rx.is_some() || sess.reconnecting.load(Relaxed);
            ui.row()
                .w_fill()
                .px(12)
                .py(10)
                .rounded(9)
                .bg(t.accent.alpha(if t.is_dark() { 0.12 } else { 0.055 }))
                .border(1, t.accent.alpha(0.19))
                .items_center()
                .gap(10)
                .children(|ui| {
                    device_icon(ui, peer_device_icon(sess.os, sess.form), t.accent, 36);
                    ui.column().w_fill().gap(2).children(|ui| {
                        ui.text(&dev_name)
                            .font_semibold()
                            .text_size(14)
                            .w_fill()
                            .truncate()
                            .tooltip(&dev_name);
                        ui.text(format!("{dev_os}    {dev_ip}    {rtt_ms:.1} ms"))
                            .text_size(12)
                            .muted()
                            .w_fill()
                            .truncate();
                    });
                    if sess.reconnecting.load(Relaxed) {
                        pill(ui, tr("正在重新连接…"), orange(t));
                    } else if read_only {
                        pill(ui, tr("只读"), orange(t));
                    } else {
                        pill(ui, tr("可读写"), green(t));
                    }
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
                        if star_r.clicked() && b.ready() {
                            toggle_pin = Some(b.current_path.clone());
                        }
                    }
                });

            // 2. Navigation Toolbar (Back / Forward / Up / Refresh / Breadcrumbs / Filter / Mkdir)
            let mut nav_target: Option<(String, NavHistoryOp, bool)> = None;
            let mut filter_active = false;
            ui.row()
                .w_fill()
                .items_center()
                .gap(4)
                .disabled(busy)
                .children(|ui| {
                    if ui
                        .button(tr("后退"))
                        .small()
                        .ghost()
                        .icon(I::ArrowLeft)
                        .icon_only()
                        .tooltip(tr("后退"))
                        .disabled(b.back_stack.is_empty() || b.loading)
                        .clicked()
                        && let Some(prev) = b.back_stack.back().cloned()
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
                        && let Some(next) = b.forward_stack.back().cloned()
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
                        .disabled(b.page.parent_path.is_none())
                        .clicked()
                        && let Some(par) = b.page.parent_path.clone()
                    {
                        nav_target = Some((par, NavHistoryOp::Push(b.current_path.clone()), false));
                    }
                    let refresh = icon_btn(ui, I::Sync, "刷新").clicked();
                    if refresh && b.current_path.is_empty() {
                        b.error.clear();
                        let initial = b.requested_path.take();
                        b.request_roots(initial, false);
                    } else if refresh {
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
                        if std::mem::take(&mut b.focus_input) {
                            ui.focus(&inp);
                        }
                        let valid = !b.path_draft.trim().is_empty();
                        let go = ui
                            .button(tr("前往"))
                            .small()
                            .primary()
                            .disabled(!valid)
                            .clicked();
                        if (go || inp.submitted()) && valid {
                            ui.clear_focus();
                            nav_target = Some((
                                b.path_draft.trim_start().to_owned(),
                                NavHistoryOp::Push(b.current_path.clone()),
                                false,
                            ));
                        }
                        if icon_btn(ui, I::Close, "取消").clicked() || ui.key_pressed(Key::Escape)
                        {
                            ui.clear_focus();
                            b.editing_path = false;
                        }
                    } else {
                        let all = b
                            .breadcrumbs
                            .get_or_init(|| breadcrumb_segments(&b.current_path));
                        let segs = shared_segments(all, b.roots.as_ref());
                        let mut first = segs.len() - 1;
                        let mut space = width.saturating_sub(570) as usize;
                        while first > 0 {
                            let cost = 36
                                + segs[first - 1]
                                    .0
                                    .chars()
                                    .map(|c| if c.is_ascii() { 8 } else { 15 })
                                    .sum::<usize>();
                            if cost > space {
                                break;
                            }
                            first -= 1;
                            space -= cost;
                        }
                        let visible_segs = &segs[first..];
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
                                if first > 0 {
                                    let (label, full) = &segs[first - 1];
                                    if ui
                                        .button(if first == 1 && label.len() < 6 {
                                            label.as_str()
                                        } else {
                                            "…"
                                        })
                                        .small()
                                        .ghost()
                                        .tooltip(full)
                                        .clicked()
                                    {
                                        nav_target = Some((
                                            full.clone(),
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
                                    if i + 1 == visible_segs.len() {
                                        ui.text(label)
                                            .font_medium()
                                            .text_size(13)
                                            .w_fill()
                                            .truncate()
                                            .tooltip(full);
                                    } else if ui
                                        .button(label)
                                        .small()
                                        .ghost()
                                        .tooltip(full)
                                        .clicked()
                                    {
                                        nav_target = Some((
                                            full.clone(),
                                            NavHistoryOp::Push(b.current_path.clone()),
                                            false,
                                        ));
                                    }
                                }
                                if icon_btn(ui, I::Edit, "手动编辑路径").clicked() {
                                    b.path_draft = b
                                        .requested_path
                                        .clone()
                                        .unwrap_or_else(|| b.current_path.clone());
                                    b.editing_path = true;
                                    b.focus_input = true;
                                    b.creating_folder = false;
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
                            .disabled(
                                b.current_path.is_empty() || !b.error.is_empty() || b.editing_path,
                            )
                            .clicked()
                    {
                        b.creating_folder = !b.creating_folder;
                        b.focus_input = b.creating_folder;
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
                            .disabled(b.mkdir_rx.is_some())
                            .placeholder(tr("输入新文件夹名称，按回车创建"))
                            .response();
                        if std::mem::take(&mut b.focus_input) {
                            ui.focus(&inp);
                        }
                        let can_mkdir = !b.new_folder_name.trim().is_empty()
                            && b.mkdir_rx.is_none()
                            && !b.current_path.is_empty();
                        let submit = ui
                            .button(tr("创建"))
                            .small()
                            .primary()
                            .disabled(!can_mkdir)
                            .clicked();
                        if ui
                            .button(tr("取消"))
                            .small()
                            .ghost()
                            .disabled(b.mkdir_rx.is_some())
                            .clicked()
                        {
                            b.creating_folder = false;
                            b.error.clear();
                        }
                        if (submit || inp.submitted()) && can_mkdir {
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
                            .w_fill()
                            .truncate()
                            .tooltip(message_text(&b.error));
                        if !b.creating_folder
                            && ui
                                .button(tr("重试"))
                                .small()
                                .outline()
                                .disabled(busy)
                                .clicked()
                        {
                            let next = b.requested_path.take();
                            b.error.clear();
                            if b.roots.is_none()
                                || b.roots
                                    .as_ref()
                                    .is_some_and(|r| r.restricted && r.quick.is_empty())
                            {
                                b.request_roots(next, false);
                            } else {
                                b.navigate_to(
                                    next.unwrap_or_else(|| b.current_path.clone()),
                                    true,
                                    true,
                                );
                            }
                        }
                    });
            }

            // 3. Split Body: Left Quick/Volumes/Pinned Sidebar + Right Directory Virtual List
            let filtered = b.filtered_indices();

            // Keyboard navigation only when NOT typing in path, mkdir, or filter input
            if b.ready() && !filter_active {
                if ui.key_pressed(Key::Down) && b.view.directories > 0 {
                    let next = match b.selected_idx {
                        Some(cur) => (cur + 1).min(b.view.directories - 1),
                        None => 0,
                    };
                    b.selected_idx = Some(next);
                    b.reveal_row = Some(next);
                } else if ui.key_pressed(Key::Up) && b.view.directories > 0 {
                    let prev = match b.selected_idx {
                        Some(cur) => cur.saturating_sub(1),
                        None => 0,
                    };
                    b.selected_idx = Some(prev);
                    b.reveal_row = Some(prev);
                } else if ui.key_pressed(Key::Enter)
                    && let Some(pos) = b.selected_idx
                    && let Some(&real_idx) = filtered.get(pos)
                    && let Some(entry) = b.page.entries.get(real_idx)
                    && entry.is_dir
                {
                    let child = b.join_child(&entry.name);
                    nav_target = Some((child, NavHistoryOp::Push(b.current_path.clone()), false));
                } else if ui.key_pressed(Key::Backspace)
                    && b.filter_query.is_empty()
                    && let Some(par) = b.page.parent_path.clone()
                {
                    nav_target = Some((par, NavHistoryOp::Push(b.current_path.clone()), false));
                }
            }

            ui.row()
                .fill()
                .gap(10)
                .disabled(b.mkdir_rx.is_some())
                .children(|ui| {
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
                                if !roots.quick.is_empty()
                                    && (!roots.restricted || roots.volumes.is_empty())
                                {
                                    let visible_quick: Vec<_> = roots
                                        .quick
                                        .iter()
                                        .filter(|q| {
                                            !roots.volumes.iter().any(|v| v.path == q.path)
                                        })
                                        .collect();
                                    if !visible_quick.is_empty() {
                                        section_hdr(ui, tr("常用位置"));
                                        for q in visible_quick {
                                            let active = b.current_path == q.path;
                                            if sidebar_item(
                                                ui,
                                                quick_icon(q.kind),
                                                match q.kind {
                                                    QuickKind::Home => tr("主目录"),
                                                    QuickKind::Desktop => tr("桌面"),
                                                    QuickKind::Downloads => tr("下载"),
                                                    QuickKind::Documents => tr("文档目录"),
                                                    QuickKind::Pictures => tr("图片"),
                                                    QuickKind::Camera => tr("相机"),
                                                    QuickKind::Videos => tr("视频"),
                                                    QuickKind::Music => tr("音乐"),
                                                    QuickKind::Root => &q.label,
                                                },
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
                                }
                                if !roots.volumes.is_empty() {
                                    section_hdr(
                                        ui,
                                        if roots.restricted {
                                            tr("共享文件夹")
                                        } else {
                                            tr("存储卷 / 磁盘")
                                        },
                                    );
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
                                                s.bg(t.accent.alpha(if active {
                                                    0.19
                                                } else {
                                                    0.08
                                                }))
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
                                                            .when(active, |tx| {
                                                                tx.text_color(t.accent)
                                                            })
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
                                                .when(b.sort_col != SortColumn::Name, |tx| {
                                                    tx.muted()
                                                });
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
                                                .when(b.sort_col != SortColumn::Size, |tx| {
                                                    tx.muted()
                                                });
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

                            if b.loading {
                                ui.column().fill().center().gap(6).children(|ui| {
                                    ui.icon(I::Sync).size(24).text_color(t.accent);
                                    ui.text(tr("正在读取远程目录…")).text_size(13).muted();
                                });
                            } else if !b.error.is_empty() && !b.creating_folder {
                                ui.column().fill().center().gap(8).children(|ui| {
                                    device_icon(ui, I::Alert, orange(t), 42);
                                    ui.text(tr("无法读取远程目录")).text_size(13).font_medium();
                                    if !b.current_path.is_empty()
                                        && ui.button(tr("返回原目录")).outline().clicked()
                                    {
                                        nav_target = Some((
                                            b.current_path.clone(),
                                            NavHistoryOp::None,
                                            true,
                                        ));
                                    } else if b.current_path.is_empty()
                                        && let Some(default_path) = b
                                            .roots
                                            .as_ref()
                                            .map(|r| r.default_path.clone())
                                            .filter(|d| !d.is_empty())
                                        && ui.button(tr("前往默认目录")).outline().clicked()
                                    {
                                        nav_target = Some((default_path, NavHistoryOp::None, true));
                                    }
                                });
                            } else if filtered.is_empty() {
                                ui.column().fill().center().gap(6).children(|ui| {
                                    device_icon(
                                        ui,
                                        if b.filter_query.is_empty() {
                                            I::FolderOpen
                                        } else {
                                            I::Search
                                        },
                                        t.accent,
                                        44,
                                    );
                                    ui.text(if b.filter_query.is_empty() {
                                        tr("当前目录为空")
                                    } else {
                                        tr("没有匹配的文件夹或文件")
                                    })
                                    .text_size(13)
                                    .muted();
                                });
                            } else {
                                let mut clicked_row: Option<(usize, bool)> = None;
                                let count = filtered.len();
                                let list = ui.list(count).row_height(34).fill().show(|ui, i| {
                                    let real_idx = filtered[i];
                                    let entry = &b.page.entries[real_idx];
                                    let selected = b.selected_idx == Some(i);
                                    let row_bg = t.accent.alpha(if selected { 0.16 } else { 0. });
                                    let (_, resp) = ui
                                        .row()
                                        .w_fill()
                                        .h(34)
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
                                            let name_text = ui
                                                .text(&entry.name)
                                                .text_size(13)
                                                .w_fill()
                                                .truncate()
                                                .tooltip(&entry.name);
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
                                        clicked_row = Some((i, true));
                                    } else if resp.clicked() && entry.is_dir {
                                        clicked_row = Some((i, false));
                                    }
                                });

                                if let Some(row) = b.reveal_row.take() {
                                    ui.scroll_to_row(&list, row);
                                }
                                if let Some((vis_i, dbl)) = clicked_row
                                    && b.ready()
                                {
                                    let real_idx = filtered[vis_i];
                                    let child_path = b.join_child(&b.page.entries[real_idx].name);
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
                .and_then(|&ri| b.page.entries.get(ri))
                .filter(|e| e.is_dir)
                .map(|e| b.join_child(&e.name));
            let has_selected_sub = selected_sub.is_some();
            let chosen_path = selected_sub.unwrap_or_else(|| b.current_path.clone());
            let usable = literal_folder(&chosen_path);
            let dir_count = b.view.directories;
            let file_count = filtered.len().saturating_sub(dir_count);

            let mut reload_opts = false;
            ui.row()
                .w_fill()
                .items_center()
                .gap(10)
                .disabled(busy)
                .children(|ui| {
                    if ui.checkbox(&mut b.show_hidden, tr("显示隐藏")).changed() {
                        reload_opts = true;
                    }
                    if ui.checkbox(&mut b.folders_only, tr("仅文件夹")).changed() {
                        reload_opts = true;
                    }
                    if b.ready() {
                        ui.text(tf("{0} 个文件夹，{1} 个文件", &[&dir_count, &file_count]))
                            .text_size(12)
                            .muted();
                    }
                    ui.spacer();
                    if b.page.truncated && b.ready() {
                        pill(ui, tr("仅显示部分项目"), orange(t));
                    }
                });
            ui.row()
                .w_fill()
                .items_center()
                .gap(8)
                .px(10)
                .h(36)
                .rounded(7)
                .bg(t.accent.alpha(0.065))
                .children(|ui| {
                    ui.icon(I::FolderOpen).size(16).text_color(t.accent);
                    let target_preview = if busy {
                        tr("正在读取…")
                    } else if !b.ready() {
                        tr("请选择目录")
                    } else {
                        chosen_path.as_str()
                    };
                    ui.text(target_preview)
                        .w_fill()
                        .text_size(12)
                        .font_medium()
                        .text_color(t.accent)
                        .truncate()
                        .tooltip(target_preview);
                    if has_selected_sub
                        && b.ready()
                        && ui.button(tr("改用当前目录")).small().ghost().clicked()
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

            ui.row()
                .w_fill()
                .pt(2)
                .items_center()
                .gap(8)
                .children(|ui| {
                    let hint = if !usable && b.ready() {
                        tr("路径含末尾空格、特殊符号或变量，请改选其他目录")
                    } else if b.editing_path {
                        tr("输入远程目录路径后按回车")
                    } else if b.creating_folder {
                        tr("输入新文件夹名称，按回车创建")
                    } else {
                        tr("单击选中文件夹，双击进入。文件仅供查看。")
                    };
                    ui.text(hint)
                        .text_size(12)
                        .muted()
                        .w_fill()
                        .truncate()
                        .tooltip(hint);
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
                        .icon(I::Check)
                        .disabled(
                            chosen_path.is_empty() || !usable || !b.ready() || !destination_ok,
                        )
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selected_folder_must_stay_literal_in_a_job() {
        for path in ["/home/user/a ", "/home/a|timeout=4", "/home/%Date%"] {
            assert!(!literal_folder(path));
        }
        for path in ["/home/user/a b", "/C:/工作/100%", "/home/%20backup%20"] {
            assert!(literal_folder(path));
        }
    }

    use crate::peer::protocol::DirEntryItem;

    fn entry(name: &str, is_dir: bool, modified_nsec: u32) -> DirEntryItem {
        DirEntryItem {
            name: name.into(),
            is_dir,
            is_symlink: false,
            hidden: false,
            readable: true,
            size: 0,
            modified_sec: 42,
            modified_nsec,
        }
    }

    #[test]
    fn filtering_never_retargets_a_selection_and_reuses_the_visible_list() {
        let mut b = RemoteBrowser {
            page: Arc::new(ListDirResp {
                entries: vec![
                    entry("a.txt", false, 9),
                    entry("Beta", true, 4),
                    entry("alpha", true, 2),
                ],
                ..Default::default()
            }),
            ..Default::default()
        };
        let list = b.filtered_indices();
        assert_eq!(*list, [2, 1, 0]);
        assert_eq!(b.view.directories, 2);
        b.selected_idx = Some(0);
        assert!(Arc::ptr_eq(&list, &b.filtered_indices()));
        assert_eq!(b.selected_idx, Some(0));
        b.filter_query = "be".into();
        assert_eq!(*b.filtered_indices(), [1]);
        assert_eq!(b.selected_idx, None);
        b.filter_query.clear();
        b.toggle_sort(SortColumn::Modified);
        assert_eq!(*b.filtered_indices(), [1, 2, 0]);
        b.reset_nav();
        assert!(b.filtered_indices().is_empty());
    }
}
