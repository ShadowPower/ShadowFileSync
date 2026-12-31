//! Peer-to-Peer LAN pairing, discovery, trust management, and controlled-peer status UI.
//! Strictly on-demand: opening the "peer" sheet enables discovery & TCP listening;
//! closing it stops them immediately unless actively serving a connected controller.
use super::*;
use crate::peer::discovery::primary_lan_ip;
use crate::peer::identity::{AccessScope, DeviceForm, PeerOs, PeerStore, SasCode, short_id};
use crate::peer::server::UserPairReply;

const SAS_PALETTE: [u32; 8] = [
    0x2563eb, 0x059669, 0xd97706, 0xdc2626, 0x7c3aed, 0x0891b2, 0xdb2777, 0x4f46e5,
];

pub(super) struct PeerUi {
    was_open: bool,
    tab: u8,
    name_draft: String,
    manual_addr: String,
    pair_remember: bool,
    pair_read_only: bool,
    editing_name: bool,
    focus_name: bool,
    show_status: bool,
    preferred_left: bool,
    cached_ip: Option<(Instant, Option<std::net::IpAddr>)>,
    /// Cumulative network counters, independent of disk commit progress.
    rate_samples: std::collections::VecDeque<(Instant, u64, u64)>,
    send_bps: f64,
    recv_bps: f64,
}

impl Default for PeerUi {
    fn default() -> Self {
        Self {
            was_open: false,
            tab: 0,
            name_draft: String::new(),
            manual_addr: String::new(),
            pair_remember: true,
            pair_read_only: false,
            editing_name: false,
            focus_name: false,
            show_status: false,
            preferred_left: false,
            cached_ip: None,
            rate_samples: Default::default(),
            send_bps: 0.0,
            recv_bps: 0.0,
        }
    }
}

impl PeerUi {
    fn lan_ip(&mut self) -> Option<std::net::IpAddr> {
        if let Some((at, ip)) = self.cached_ip
            && at.elapsed() < Duration::from_secs(5)
        {
            return ip;
        }
        let ip = primary_lan_ip();
        self.cached_ip = Some((Instant::now(), ip));
        ip
    }

    fn update_serving_rate(&mut self, now: Instant, sent: u64, recv: u64) {
        let window = Duration::from_secs(2);
        if let Some(&(at, s, r)) = self.rate_samples.back() {
            let age = now.saturating_duration_since(at);
            if sent < s || recv < r || age > window {
                self.reset_serving_rate();
            } else if age < Duration::from_millis(250) {
                return;
            }
        }
        self.rate_samples.push_back((now, sent, recv));
        while self.rate_samples.len() > 2 && now - self.rate_samples[1].0 >= window {
            self.rate_samples.pop_front();
        }
        let (start, s, r) = self.rate_samples[0];
        let seconds = (now - start).as_secs_f64();
        if seconds > 0. {
            self.send_bps = (sent - s) as f64 / seconds;
            self.recv_bps = (recv - r) as f64 / seconds;
        }
    }

    fn reset_serving_rate(&mut self) {
        self.rate_samples.clear();
        self.send_bps = 0.0;
        self.recv_bps = 0.0;
    }
}

pub(super) fn pill(ui: &mut Ui<'_>, text: &str, color: Color) {
    ui.row()
        .px(8)
        .h(21)
        .rounded(10)
        .bg(color.alpha(0.11))
        .items_center()
        .children(|ui| {
            ui.text(text).text_size(11).font_medium().text_color(color);
        });
}

fn sas_badge(ui: &mut Ui<'_>, sas: &SasCode) {
    let t = ui.theme();
    ui.row()
        .w_fill()
        .px(14)
        .py(10)
        .rounded(8)
        .bg(t.background)
        .border(1, t.accent.alpha(0.32))
        .items_center()
        .gap(12)
        .children(|ui| {
            ui.row().items_center().gap(6).children(|ui| {
                for &idx in &sas.colors {
                    let c = Color::hex(SAS_PALETTE[(idx as usize) % SAS_PALETTE.len()]);
                    ui.row().size(16, 16).rounded(8).bg(c);
                }
            });
            ui.text(&sas.digits)
                .font_semibold()
                .text_size(26)
                .text_color(t.accent);
            ui.spacer();
            ui.text(tr("请核对两端一致")).text_size(12).muted();
        });
}

pub(super) fn device_icon(ui: &mut Ui<'_>, icon: I, tint: Color, size: u32) {
    ui.row()
        .size(size, size)
        .rounded(size / 4)
        .bg(tint.alpha(0.11))
        .center()
        .children(|ui| {
            ui.icon(icon).size(size / 2 + 1).text_color(tint);
        });
}

fn scope_label(scope: &AccessScope) -> String {
    match scope {
        AccessScope::FullAccess => tr("全部磁盘目录").to_string(),
        AccessScope::RestrictedRoots { roots } => tf("已指定 {0} 个文件夹", &[&roots.len()]),
    }
}

pub(super) fn translate_peer_activity(raw: &str) -> String {
    match raw {
        "已连接，等待主控端操作" => tr("已连接，等待主控端操作").to_owned(),
        "正在扫描远程目录" => tr("正在扫描远程目录").to_owned(),
        "扫描完成，等待主控端操作" => tr("扫描完成，等待主控端操作").to_owned(),
        "摘要校验完成，等待主控端操作" => {
            tr("摘要校验完成，等待主控端操作").to_owned()
        }
        "正在刷盘确认数据持久化" => tr("正在刷盘确认数据持久化").to_owned(),
        "同步完成，等待主控端操作" => tr("同步完成，等待主控端操作").to_owned(),
        "正在高速接收文件" => tr("正在高速接收文件").to_owned(),
        _ => {
            if let Some(n) = raw
                .strip_prefix("正在校验 ")
                .and_then(|s| s.strip_suffix(" 个文件内容摘要"))
            {
                tf("正在校验 {0} 个文件内容摘要", &[&n])
            } else if let Some(n) = raw
                .strip_prefix("正在预检 ")
                .and_then(|s| s.strip_suffix(" 个远程条目"))
            {
                tf("正在预检 {0} 个远程条目", &[&n])
            } else if let Some(n) = raw
                .strip_prefix("正在批量创建 ")
                .and_then(|s| s.strip_suffix(" 个目录"))
            {
                tf("正在批量创建 {0} 个目录", &[&n])
            } else if let Some(n) = raw
                .strip_prefix("正在批量移动 ")
                .and_then(|s| s.strip_suffix(" 项"))
            {
                tf("正在批量移动 {0} 项", &[&n])
            } else if let Some(n) = raw
                .strip_prefix("正在批量清理 ")
                .and_then(|s| s.strip_suffix(" 项"))
            {
                tf("正在批量清理 {0} 项", &[&n])
            } else if let Some(rel) = raw.strip_prefix("正在扫描目录 ") {
                tf("正在扫描目录 {0}", &[&rel])
            } else if let Some(rel) = raw.strip_prefix("正在接收大文件 ") {
                tf("正在接收大文件 {0}", &[&rel])
            } else if let Some(n) = raw
                .strip_prefix("正在发送 ")
                .and_then(|s| s.strip_suffix(" 个文件"))
            {
                tf("正在发送 {0} 个文件", &[&n])
            } else if let Some(name) = raw.strip_prefix("正在发送 ") {
                tf("正在发送 {0}", &[&name])
            } else {
                raw.to_owned()
            }
        }
    }
}

fn os_label(os: PeerOs) -> &'static str {
    os.label()
}

pub(super) fn peer_device_icon(os: PeerOs, form: DeviceForm) -> I {
    match form {
        DeviceForm::Tablet => I::Tablet,
        DeviceForm::Phone => I::Smartphone,
        _ if os.is_mobile() => I::Smartphone,
        _ => I::Laptop,
    }
}

impl Desktop {
    pub(super) fn open_peer_sheet(&mut self, ui: &mut Ui<'_>) {
        self.peer_ui.tab = 0;
        self.peer_ui.preferred_left = false;
        self.peer_ui.show_status = true;
        self.peer.enter_peer_view();
        ui.open_dialog("peer");
    }

    pub(super) fn choose_peer_for_side(&mut self, ui: &mut Ui<'_>, left: bool) {
        self.open_peer_sheet(ui);
        self.peer_ui.preferred_left = left;
    }

    pub(super) fn poll_peer(&mut self, ui: &mut Ui<'_>) {
        if let Some(session) = self.peer.poll() {
            self.peer_ui.show_status = true;
            ui.toast(tf("已联机：{0}", &[&session.device_name]))
                .success();
            ui.request_repaint();
        }
        if !ui.is_dialog_open("peer")
            && let Some(err) = self.peer.unseen_connect_error.take()
        {
            ui.toast(message_text(&err)).danger();
        }
        // Handle adding a folder to RestrictedRoots via native folder picker
        if let Some(paths) = ui.file_dialog_result("peer-share-root")
            && let Some(dir) = paths.first().cloned()
        {
            let mut roots = match self.peer.store_snapshot().access_scope {
                AccessScope::RestrictedRoots { roots } => roots,
                AccessScope::FullAccess => Vec::new(),
            };
            if !roots.contains(&dir) {
                roots.push(dir);
            }
            self.peer
                .set_access_scope(AccessScope::RestrictedRoots { roots });
        }
        // Keep UI fresh while discovering, connecting, waiting on pairing, or serving
        if ui.is_dialog_open("peer")
            || self.peer.is_discovering()
            || self.peer.is_serving()
            || self.peer.has_controller()
            || self.peer.outgoing_connect.is_some()
            || self.peer.pending_incoming.is_some()
        {
            ui.request_repaint_after(Duration::from_millis(250));
        }
        // Whenever a fresh incoming pairing prompt arrives, ALWAYS initialize prompt toggles
        // from the current persisted `store.read_only` policy (even if "peer" sheet is already open!).
        if self.peer.incoming_prompt_fresh {
            self.peer.incoming_prompt_fresh = false;
            self.peer_ui.show_status = true;
            let snap = self.peer.store_snapshot();
            self.peer_ui.pair_remember = true;
            self.peer_ui.pair_read_only = snap.read_only;
            if !ui.is_dialog_open("peer") {
                ui.open_dialog("peer");
            }
        }
    }

    pub(super) fn peer_sheet(&mut self, ui: &mut Ui<'_>) {
        let is_open = ui.is_dialog_open("peer");
        if is_open && !self.peer_ui.was_open {
            self.peer_ui.editing_name = false;
            self.peer_ui.name_draft = self.peer.store_snapshot().device_name;
            self.peer.enter_peer_view();
        } else if !is_open && self.peer_ui.was_open {
            self.peer.leave_peer_view();
        }
        self.peer_ui.was_open = is_open;
        if !is_open {
            return;
        }

        let mut open_browser_for: Option<(std::sync::Arc<crate::peer::client::PeerSession>, bool)> =
            None;
        let width = (ui.window_size().0 - 120.).clamp(560., 680.) as u32;
        let store_snap = self.peer.store_snapshot();

        sheet(ui, "peer", "设备联机", width, |ui| {
            let t = ui.theme();
            let connecting = self.peer.outgoing_connect.is_some();
            let (_, area) = ui
                .scroll()
                .fill()
                .pr(10)
                .gap(14)
                .children_with_response(|ui| {
                    // 1. Incoming Pairing Confirmation (highest priority)
                    if let Some(prompt) = &self.peer.pending_incoming {
                        let req_name = prompt.peer_name.clone();
                        let req_os = os_label(prompt.peer_os);
                        let req_ip = prompt.remote_addr.ip().to_string();
                        let sas = prompt.sas.clone();
                        let mut reply: Option<bool> = None;

                        ui.column()
                            .w_fill()
                            .p(14)
                            .gap(10)
                            .rounded(8)
                            .bg(t.secondary)
                            .border(1, t.accent.alpha(0.35))
                            .children(|ui| {
                                ui.row().w_fill().items_center().gap(8).children(|ui| {
                                    ui.icon(I::ShieldCheck).size(18).text_color(t.accent);
                                    ui.text(tf("{0} 请求联机", &[&req_name]))
                                        .font_semibold()
                                        .text_size(14)
                                        .w_fill()
                                        .truncate()
                                        .tooltip(&req_name);
                                    ui.text(format!("{req_os}    {req_ip}"))
                                        .text_size(12)
                                        .muted();
                                });
                                sas_badge(ui, &sas);
                                let scope = scope_label(&store_snap.access_scope);
                                let access = if self.peer_ui.pair_read_only {
                                    tr("只读")
                                } else {
                                    tr("可读写")
                                };
                                ui.row().w_fill().items_center().gap(8).children(|ui| {
                                    ui.text(tf("本机访问权限  {0}（{1}）", &[&scope, &access]))
                                        .font_medium()
                                        .text_size(13)
                                        .w_fill()
                                        .truncate();
                                    if ui.button(tr("调整访问范围")).small().ghost().clicked() {
                                        self.peer_ui.tab = 1;
                                    }
                                });
                                ui.row().w_fill().items_center().gap(14).children(|ui| {
                                    ui.checkbox(
                                        &mut self.peer_ui.pair_remember,
                                        if store_snap.auto_accept_trusted {
                                            tr("信任此设备（下次免确认）")
                                        } else {
                                            tr("信任此设备")
                                        },
                                    );
                                    ui.checkbox(&mut self.peer_ui.pair_read_only, tr("仅只读访问"));
                                });
                                ui.row()
                                    .w_fill()
                                    .items_center()
                                    .gap(8)
                                    .justify_end()
                                    .children(|ui| {
                                        if ui.button(tr("拒绝")).outline().clicked() {
                                            reply = Some(false);
                                        }
                                        if ui.button(tr("允许连接")).primary().clicked() {
                                            reply = Some(true);
                                        }
                                    });
                            });

                        if let Some(accepted) = reply {
                            let scope = store_snap.access_scope.clone();
                            self.peer.answer_incoming(UserPairReply {
                                accepted,
                                remember_trust: self.peer_ui.pair_remember,
                                read_only: self.peer_ui.pair_read_only,
                                access_scope: scope,
                            });
                        }
                    }

                    // 2. Controlled Peer Active Serving Card (被控端状态)
                    let serving_now = self.peer.serving_status();
                    if let Some(st) = serving_now.as_ref() {
                        self.peer_ui.update_serving_rate(
                            Instant::now(),
                            st.bytes_sent,
                            st.bytes_recv,
                        );
                        let mut do_disconnect = false;
                        let mut do_tray = false;
                        let mut toggle_ro = None;
                        let cur_ro = store_snap.read_only;
                        let send_rate = self.peer_ui.send_bps as u64;
                        let recv_rate = self.peer_ui.recv_bps as u64;

                        let serving_bg = green(t).alpha(if t.is_dark() { 0.13 } else { 0.08 });
                        ui.column()
                            .w_fill()
                            .p(14)
                            .gap(8)
                            .rounded(8)
                            .bg(serving_bg)
                            .border(1, green(t).alpha(0.35))
                            .children(|ui| {
                                ui.row().w_fill().items_center().gap(8).children(|ui| {
                                    ui.icon(I::Success).size(18).text_color(green(t));
                                    ui.text(tf("正由 {0} 控制", &[&st.controller_name]))
                                        .font_semibold()
                                        .text_size(14)
                                        .w_fill()
                                        .truncate()
                                        .tooltip(&st.controller_name);
                                    if cur_ro {
                                        pill(ui, tr("只读"), orange(t));
                                    }
                                    ui.text(format!(
                                        "{}    {}",
                                        os_label(st.controller_os),
                                        st.controller_addr
                                    ))
                                    .text_size(12)
                                    .muted();
                                });
                                ui.row().w_fill().items_center().gap(10).children(|ui| {
                                    ui.text(translate_peer_activity(&st.current_activity))
                                        .text_size(13)
                                        .text_color(green(t))
                                        .w_fill()
                                        .truncate();
                                    if send_rate > 1024 {
                                        ui.text(format!("↑ {}/s", bytes(send_rate)))
                                            .text_size(12)
                                            .font_medium()
                                            .text_color(green(t));
                                    }
                                    if recv_rate > 1024 {
                                        ui.text(format!("↓ {}/s", bytes(recv_rate)))
                                            .text_size(12)
                                            .font_medium()
                                            .text_color(t.accent);
                                    }
                                });
                                ui.row().w_fill().items_center().gap(14).children(|ui| {
                                    ui.text(tf("已发送：{0}", &[&bytes(st.bytes_sent)]))
                                        .text_size(12)
                                        .muted();
                                    ui.text(tf("已接收：{0}", &[&bytes(st.bytes_recv)]))
                                        .text_size(12)
                                        .muted();
                                    ui.text(tf("已处理：{0} 项", &[&st.items_processed]))
                                        .text_size(12)
                                        .muted();
                                    if st.active_lanes > 0 {
                                        ui.text(tf("数据通道：{0} 路", &[&st.active_lanes]))
                                            .text_size(12)
                                            .muted();
                                    }
                                });
                                ui.row()
                                    .w_fill()
                                    .items_center()
                                    .gap(8)
                                    .pt(4)
                                    .children(|ui| {
                                        if ui
                                            .button(if cur_ro {
                                                tr("恢复读写")
                                            } else {
                                                tr("切换为只读")
                                            })
                                            .small()
                                            .outline()
                                            .clicked()
                                        {
                                            toggle_ro = Some(!cur_ro);
                                        }
                                        if ui.button(tr("最小化到托盘")).small().outline().clicked()
                                        {
                                            do_tray = true;
                                        }
                                        ui.spacer();
                                        if ui.button(tr("立即断开")).small().danger().clicked()
                                        {
                                            do_disconnect = true;
                                        }
                                    });
                            });

                        if let Some(ro) = toggle_ro {
                            self.peer.set_read_only(ro);
                        }
                        if do_tray {
                            self.tray.request = true;
                            ui.waker().wake();
                        }
                        if do_disconnect {
                            self.peer.disconnect_serving();
                            self.peer_ui.reset_serving_rate();
                            ui.toast(tr("已断开远程控制")).success();
                        }
                    } else {
                        self.peer_ui.reset_serving_rate();
                    }

                    // Split connection flow from local access permissions & trusted devices.
                    let perm_label = if store_snap.trusted.is_empty() {
                        tr("访问权限与信任").to_owned()
                    } else {
                        tf("访问权限与信任（{0}）", &[&store_snap.trusted.len()])
                    };
                    ui.segmented(&mut self.peer_ui.tab)
                        .w_fill()
                        .aria_label(tr("设备联机分页"))
                        .children(|g| {
                            g.item(0, tr("连接设备")).icon(I::Network);
                            g.item(1, perm_label).icon(I::ShieldCheck);
                        });

                    if self.peer_ui.tab == 1 {
                        self.peer_permissions(ui, &store_snap);

                        let discovered = self.peer.discovered_peers();
                        let mut connect_trusted_id: Option<String> = None;
                        let mut forget_id: Option<String> = None;
                        ui.row().w_fill().items_center().gap(6).children(|ui| {
                            ui.text(tr("已信任设备")).font_semibold().text_size(14);
                            ui.spacer();
                            if !store_snap.trusted.is_empty() {
                                ui.text(tf("共 {0} 台", &[&store_snap.trusted.len()]))
                                    .text_size(12)
                                    .muted();
                            }
                        });
                        if store_snap.trusted.is_empty() {
                            ui.row()
                                .w_fill()
                                .p(14)
                                .rounded(8)
                                .bg(t.muted)
                                .center()
                                .children(|ui| {
                                    ui.text(tr("暂无已信任设备，首次配对时勾选「信任此设备」即可保存。"))
                                        .text_size(12)
                                        .muted();
                                });
                        } else {
                            let mut trusted_list: Vec<_> =
                                store_snap.trusted.values().cloned().collect();
                            trusted_list.sort_by(|a, b| {
                                a.name
                                    .to_lowercase()
                                    .cmp(&b.name.to_lowercase())
                                    .then_with(|| a.device_id.cmp(&b.device_id))
                            });
                            ui.column().w_fill().gap(6).children(|ui| {
                                for tp in trusted_list {
                                    let is_nearby = crate::peer::get_active_session(&tp.device_id)
                                        .is_some()
                                        || discovered.iter().any(|d| d.device_id == tp.device_id);
                                    ui.row()
                                        .w_fill()
                                        .px(12)
                                        .py(8)
                                        .rounded(6)
                                        .bg(t.muted)
                                        .border(1, t.border)
                                        .items_center()
                                        .gap(8)
                                        .children(|ui| {
                                            device_icon(
                                                ui,
                                                peer_device_icon(tp.os, tp.form),
                                                if is_nearby { green(t) } else { t.accent },
                                                30,
                                            );
                                            ui.text(&tp.name)
                                                .w_fill()
                                                .truncate()
                                                .tooltip(&tp.name)
                                                .font_medium()
                                                .text_size(13);
                                            if is_nearby {
                                                pill(ui, tr("在线"), green(t));
                                            }
                                            let addr_or_id = tp
                                                .last_addrs
                                                .first()
                                                .cloned()
                                                .unwrap_or_else(|| short_id(&tp.device_id));
                                            let detail = if tp.os != PeerOs::Other {
                                                format!("{} · {addr_or_id}", os_label(tp.os))
                                            } else {
                                                addr_or_id
                                            };
                                            ui.text(detail)
                                                .text_size(12)
                                                .muted()
                                                .w_fill()
                                                .truncate();
                                            if crate::peer::get_active_session(&tp.device_id)
                                                .is_none()
                                                && (is_nearby || !tp.last_addrs.is_empty())
                                                && ui
                                                    .button(tr("直连"))
                                                    .small()
                                                    .outline()
                                                    .disabled(self.peer.outgoing_connect.is_some())
                                                    .clicked()
                                            {
                                                connect_trusted_id = Some(tp.device_id.clone());
                                            }
                                            if ui
                                                .button(tr("移除信任"))
                                                .small()
                                                .ghost()
                                                .icon(I::Trash)
                                                .icon_only()
                                                .tooltip(tr("移除信任"))
                                                .disabled(self.work.is_some())
                                                .clicked()
                                            {
                                                forget_id = Some(tp.device_id.clone());
                                            }
                                        });
                                }
                            });
                        }
                        if let Some(id) = connect_trusted_id {
                            self.peer_ui.tab = 0;
                            if let Err(e) = self.peer.connect_trusted(&id) {
                                self.peer.last_error = format!("{e:#}");
                            }
                        }
                        if let Some(id) = forget_id {
                            let was_active =
                                crate::peer::get_active_session(&id).is_some();
                            self.peer.forget_trusted(&id);
                            if was_active {
                                self.peer.enter_peer_view();
                            }
                        }
                        return;
                    }

                    // 3. Active Controller Session Cards (主控端已连 — render all connected peers!)
                    let active_sessions = crate::peer::list_active_sessions();
                    let has_active_controller = !active_sessions.is_empty();
                    let is_connected_or_serving = has_active_controller || serving_now.is_some();
                    let mut disconnect_id: Option<String> = None;
                    let mut remove_id: Option<String> = None;
                    let mut repair_target: Option<(String, String, std::net::SocketAddr)> = None;
                    let busy_work = self.work.is_some();
                    // Live two-sided scan progress card inside the Peer panel whenever a compare/scan is active!
                    if let Some(w) = &mut self.work
                        && w.progress.scan_active()
                        && matches!(
                            w.progress.phase(),
                            engine::Phase::Scanning | engine::Phase::Rechecking
                        )
                    {
                        let elapsed = w.meter.elapsed(w.start, &w.progress);
                        // Sheet inner width = `width` minus sheet horizontal padding (40) - scroll pr (10) - card padding (28).
                        let cards_w = width.saturating_sub(78);
                        ui.column()
                            .w_fill()
                            .p(14)
                            .gap(10)
                            .rounded(8)
                            .bg(t.accent.alpha(if t.is_dark() { 0.10 } else { 0.05 }))
                            .border(1, t.accent.alpha(0.28))
                            .children(|ui| {
                                ui.row().w_fill().items_center().gap(8).children(|ui| {
                                    ui.spinner();
                                    ui.text(tr("正在对比两侧文件夹"))
                                        .font_semibold()
                                        .text_size(14)
                                        .w_fill();
                                    pill(ui, &meter::duration(elapsed), t.accent);
                                });
                                meter::scan_side_cards(ui, &w.progress, t.background, cards_w);
                            });
                    }
                    for sess in active_sessions {
                        let ro = sess.read_only.load(Relaxed);
                        let recovering = sess.reconnecting.load(Relaxed);
                        let rtt_ms = (sess.rtt.as_secs_f64() * 1000.0).max(0.1);

                        ui.column()
                            .w_fill()
                            .p(14)
                            .gap(10)
                            .rounded(8)
                            .bg(t.background)
                            .border(1, t.accent.alpha(0.30))
                            .children(|ui| {
                                ui.row().w_fill().items_center().gap(8).children(|ui| {
                                    device_icon(
                                        ui,
                                        peer_device_icon(sess.os, sess.form),
                                        if recovering { orange(t) } else { green(t) },
                                        42,
                                    );
                                    ui.column().w_fill().gap(3).children(|ui| {
                                        ui.text(&sess.device_name)
                                            .font_semibold()
                                            .text_size(15)
                                            .w_fill()
                                            .truncate()
                                            .tooltip(&sess.device_name);
                                        ui.text(format!(
                                            "{}    {}    {:.1} ms",
                                            os_label(sess.os),
                                            sess.remote_addr.ip(),
                                            rtt_ms
                                        ))
                                        .text_size(12)
                                        .muted();
                                    });
                                    if recovering {
                                        pill(ui, tr("正在重新连接…"), orange(t));
                                    } else {
                                        pill(ui, tr("已联机"), green(t));
                                    }
                                    if ro {
                                        pill(ui, tr("只读"), orange(t));
                                    }
                                });
                                ui.text(tr("选择远程文件夹放在哪一侧，确认后可在工作区比较文件。"))
                                    .text_size(12)
                                    .muted()
                                    .w_fill();
                                ui.row().w_fill().items_center().gap(8).children(|ui| {
                                    if ui
                                        .button(tr("选择左侧目录"))
                                        .icon(I::FolderOpen)
                                        .when(self.peer_ui.preferred_left, |btn| btn.primary())
                                        .when(!self.peer_ui.preferred_left, |btn| btn.outline())
                                        .disabled(busy_work || recovering)
                                        .clicked()
                                    {
                                        open_browser_for = Some((sess.clone(), true));
                                    }
                                    if ui
                                        .button(tr("选择右侧目录"))
                                        .icon(I::FolderOpen)
                                        .when(!self.peer_ui.preferred_left, |btn| btn.primary())
                                        .when(self.peer_ui.preferred_left, |btn| btn.outline())
                                        .disabled(busy_work || recovering)
                                        .clicked()
                                    {
                                        open_browser_for = Some((sess.clone(), false));
                                    }
                                });
                                ui.row().w_fill().items_center().gap(6).children(|ui| {
                                    ui.spacer();
                                    if ui
                                        .button(tr("重新配对"))
                                        .small()
                                        .ghost()
                                        .disabled(busy_work || self.peer.outgoing_connect.is_some())
                                        .clicked()
                                    {
                                        repair_target = Some((
                                            sess.device_id.clone(),
                                            sess.device_name.clone(),
                                            sess.remote_addr,
                                        ));
                                    }
                                    if ui
                                        .button(tr("移除信任"))
                                        .small()
                                        .ghost()
                                        .disabled(busy_work)
                                        .clicked()
                                    {
                                        remove_id = Some(sess.device_id.clone());
                                    }
                                    if ui
                                        .button(tr("断开"))
                                        .small()
                                        .ghost()
                                        .disabled(busy_work)
                                        .clicked()
                                    {
                                        disconnect_id = Some(sess.device_id.clone());
                                    }
                                });
                            });
                    }
                    if let Some((id, name, addr)) = repair_target {
                        self.peer.repair_peer(&id, name, addr);
                    } else if let Some(id) = remove_id {
                        self.peer.forget_trusted(&id);
                        self.peer.enter_peer_view();
                    } else if let Some(id) = disconnect_id {
                        self.peer.disconnect_controller(&id);
                        self.peer.enter_peer_view();
                    }

                    // 4. Outgoing Connect / Waiting for SAS Confirmation (with Cancel button!)
                    let mut cancel_outgoing = false;
                    if let Some(job) = &self.peer.outgoing_connect {
                        let pair_state = job.pair_state.lock_ok().clone();
                        let label = job.target_label.clone();
                        ui.column()
                            .w_fill()
                            .p(14)
                            .gap(10)
                            .rounded(8)
                            .bg(t.background)
                            .border(1, t.accent.alpha(0.30))
                            .children(|ui| {
                                if let Some(ps) = pair_state {
                                    ui.row().w_fill().items_center().gap(8).children(|ui| {
                                        ui.icon(I::ShieldCheck).size(16).text_color(t.accent);
                                        ui.text(tf("等待 {0} 确认联机…", &[&ps.peer_name]))
                                            .font_semibold()
                                            .text_size(13)
                                            .w_fill()
                                            .truncate()
                                            .tooltip(&ps.peer_name);
                                        if ui.button(tr("取消")).small().ghost().clicked() {
                                            cancel_outgoing = true;
                                        }
                                    });
                                    sas_badge(ui, &ps.sas);
                                    ui.text(if ps.re_pair {
                                        tr("对方需要重新确认本次联机（可能关闭了自动连接或已移除本机信任）。请核对上述 6 位代码并在对方设备上点击「允许连接」。")
                                    } else {
                                        tr("请在对方设备的联机界面核对上述 6 位代码并点击「允许连接」。")
                                    })
                                    .text_size(12)
                                    .muted()
                                    .w_fill();
                                } else {
                                    ui.row().w_fill().items_center().gap(8).children(|ui| {
                                        ui.icon(I::Sync).size(16).text_color(t.accent);
                                        ui.text(tf("正在连接 {0}…", &[&label]))
                                            .text_size(13)
                                            .w_fill()
                                            .truncate()
                                            .tooltip(&label);
                                        if ui.button(tr("取消")).small().ghost().clicked() {
                                            cancel_outgoing = true;
                                        }
                                    });
                                }
                            });
                    }
                    if cancel_outgoing {
                        self.peer.cancel_outgoing_connect();
                    }

                    if !self.peer.last_error.is_empty() {
                        ui.row()
                            .w_fill()
                            .px(12)
                            .py(8)
                            .rounded(6)
                            .bg(t.danger.alpha(0.10))
                            .border(1, t.danger.alpha(0.30))
                            .items_center()
                            .gap(8)
                            .children(|ui| {
                                ui.icon(I::Alert).size(15).text_color(t.danger);
                                ui.text(message_text(&self.peer.last_error))
                                    .text_size(12)
                                    .text_color(t.danger)
                                    .w_fill();
                                if icon_btn(ui, I::Close, "关闭").clicked() {
                                    self.peer.last_error.clear();
                                }
                            });
                    }

                    self.local_peer_card(ui, &store_snap);
                    // 6. Discovered Nearby LAN Devices
                    let mut discovered = self.peer.discovered_peers();
                    discovered.retain(|p| crate::peer::get_active_session(&p.device_id).is_none());
                    let mut connect_peer = None;
                    if (!is_connected_or_serving || !discovered.is_empty())
                        && self.peer.outgoing_connect.is_none()
                        && self.peer.pending_incoming.is_none()
                    {
                        let discovering = self.peer.is_discovering();
                        ui.row().w_fill().items_center().gap(6).children(|ui| {
                            ui.text(tr("附近的设备")).font_semibold().text_size(14);
                            ui.spacer();
                            if discovering {
                                ui.row().size(7, 7).rounded(4).bg(green(t));
                            }
                            ui.text(if discovering {
                                tr("正在局域网自动发现…")
                            } else {
                                tr("已暂停广播")
                            })
                            .text_size(12)
                            .muted();
                        });

                        if discovered.is_empty() {
                            ui.column()
                                .w_fill()
                                .py(20)
                                .rounded(10)
                                .border(1, t.border)
                                .center()
                                .gap(6)
                                .children(|ui| {
                                    ui.row().items_center().gap(7).pb(4).children(|ui| {
                                        device_icon(ui, I::Monitor, t.accent, 40);
                                        for c in [
                                            t.accent.alpha(0.3),
                                            t.accent.alpha(0.6),
                                            green(t).alpha(0.6),
                                        ] {
                                            ui.row().size(4, 4).rounded(2).bg(c);
                                        }
                                        device_icon(ui, I::Laptop, green(t), 40);
                                    });
                                    ui.text(tr("连接另一台设备")).font_semibold().text_size(14);
                                    ui.text(tr("在同一局域网的另一台设备上打开「设备联机」并保持面板打开"))
                                        .text_size(12)
                                        .muted();
                                });
                        } else {
                            ui.column().w_fill().gap(6).children(|ui| {
                                for p in &discovered {
                                    let trusted = store_snap.trusted.contains_key(&p.device_id);
                                    let ip_shown = p
                                        .addrs
                                        .first()
                                        .map(|a| a.ip().to_string())
                                        .unwrap_or_default();
                                    ui.row()
                                        .w_fill()
                                        .px(12)
                                        .py(10)
                                        .rounded(8)
                                        .bg(t.muted)
                                        .border(1, t.border)
                                        .items_center()
                                        .gap(10)
                                        .children(|ui| {
                                            device_icon(
                                                ui,
                                                peer_device_icon(p.os, p.form),
                                                t.accent,
                                                38,
                                            );
                                            ui.column().w_fill().gap(2).children(|ui| {
                                                ui.row().w_fill().items_center().gap(6).children(
                                                    |ui| {
                                                        ui.text(&p.device_name)
                                                            .layout_priority(-1.)
                                                            .truncate()
                                                            .tooltip(&p.device_name)
                                                            .font_semibold()
                                                            .text_size(13);
                                                        if trusted {
                                                            pill(ui, tr("已信任"), green(t));
                                                        }
                                                    },
                                                );
                                                ui.text(format!(
                                                    "{}    {}    {}",
                                                    os_label(p.os),
                                                    ip_shown,
                                                    short_id(&p.device_id)
                                                ))
                                                .text_size(12)
                                                .muted();
                                            });
                                            if ui
                                                .button(if trusted {
                                                    tr("一键连接")
                                                } else {
                                                    tr("发起联机")
                                                })
                                                .icon(I::Link)
                                                .primary()
                                                .disabled(
                                                    self.peer.outgoing_connect.is_some()
                                                        || self.peer.pending_incoming.is_some(),
                                                )
                                                .clicked()
                                            {
                                                connect_peer = Some(p.clone());
                                            }
                                        });
                                }
                            });
                        }
                    }
                    if let Some(p) = connect_peer {
                        self.peer.connect_discovered(&p);
                    }

                    // 7. Cross-Subnet / Tailscale / ZeroTier Direct IP Connect
                    line(ui);
                    ui.row().w_fill().items_center().gap(9).children(|ui| {
                        ui.text(tr("通过地址连接")).font_semibold().text_size(14);
                        ui.text(tr("找不到设备时，粘贴对方复制的地址"))
                            .text_size(12)
                            .muted()
                            .w_fill()
                            .truncate();
                    });
                    ui.row().w_fill().items_center().gap(8).children(|ui| {
                        let resp = ui
                            .text_input(&mut self.peer_ui.manual_addr)
                            .icon(I::Link)
                            .w_fill()
                            .placeholder(tr("对方的 IP 或主机名，可附加端口"))
                            .clearable()
                            .response();
                        let can_connect = !self.peer_ui.manual_addr.trim().is_empty()
                            && self.peer.outgoing_connect.is_none()
                            && self.peer.pending_incoming.is_none();
                        let go = ui
                            .button(tr("直连"))
                            .icon(I::ArrowRight)
                            .outline()
                            .disabled(!can_connect)
                            .clicked();
                        if go || (resp.submitted() && can_connect) {
                            let addr = self.peer_ui.manual_addr.clone();
                            if let Err(e) = self.peer.connect_manual(&addr) {
                                self.peer.last_error = format!("{e:#}");
                            }
                        }
                    });
                });
            if std::mem::take(&mut self.peer_ui.show_status)
                || connecting != self.peer.outgoing_connect.is_some()
            {
                ui.set_scroll_offset(&area, 0);
            }

            line(ui);
            ui.row().w_fill().items_center().gap(8).children(|ui| {
                ui.icon(I::ShieldCheck).size(16).text_color(green(t));
                ui.text(tr("传输已加密，关闭面板后停止发现新设备"))
                    .muted()
                    .text_size(12)
                    .w_fill();
                if ui.button(tr("关闭")).outline().clicked() {
                    ui.close_dialog("peer");
                }
            });
        });

        if let Some((sess, left)) = open_browser_for {
            ui.close_dialog("peer");
            self.open_peer_browser(ui, sess, left, None);
        }
    }

    fn local_peer_card(&mut self, ui: &mut Ui<'_>, snap: &PeerStore) {
        let t = ui.theme();
        let addr = self.peer.listen_port().and_then(|port| {
            self.peer_ui
                .lan_ip()
                .map(|ip| std::net::SocketAddr::new(ip, port).to_string())
        });
        let id = short_id(&self.peer.device_id());
        ui.row()
            .w_fill()
            .p(16)
            .gap(12)
            .items_center()
            .rounded(10)
            .bg(t.accent.alpha(if t.is_dark() { 0.12 } else { 0.055 }))
            .border(1, t.accent.alpha(0.19))
            .children(|ui| {
                device_icon(ui, I::Monitor, t.accent, 46);
                if self.peer_ui.editing_name {
                    let resp = ui
                        .text_input(&mut self.peer_ui.name_draft)
                        .w_fill()
                        .autofocus()
                        .placeholder(tr("设备名称"))
                        .response();
                    if std::mem::take(&mut self.peer_ui.focus_name) {
                        ui.focus(&resp);
                    }
                    let valid = !self.peer_ui.name_draft.trim().is_empty();
                    let save = ui.button(tr("保存")).primary().disabled(!valid).clicked();
                    if save || resp.submitted() && valid {
                        self.peer.set_device_name(self.peer_ui.name_draft.clone());
                        self.peer_ui.editing_name = false;
                    }
                    if ui.button(tr("取消")).ghost().clicked() {
                        self.peer_ui.editing_name = false;
                    }
                } else {
                    ui.column().w_fill().gap(3).children(|ui| {
                        ui.row().w_fill().items_center().gap(4).children(|ui| {
                            pill(ui, tr("本机"), t.accent);
                            ui.text(&snap.device_name)
                                .font_semibold()
                                .text_size(16)
                                .layout_priority(-1.)
                                .truncate()
                                .tooltip(&snap.device_name);
                            if icon_btn(ui, I::Edit, "重命名").clicked() {
                                self.peer_ui.name_draft = snap.device_name.clone();
                                self.peer_ui.editing_name = true;
                                self.peer_ui.focus_name = true;
                            }
                        });
                        let detail = match &addr {
                            Some(ip) => {
                                format!("{}    {ip}    {id}", PeerOs::current().label())
                            }
                            None => format!("{}    {id}", PeerOs::current().label()),
                        };
                        ui.text(&detail)
                            .text_size(12)
                            .muted()
                            .w_fill()
                            .truncate()
                            .tooltip(&detail);
                    });
                    if !self.peer.is_serving()
                        && let Some(addr) = addr
                        && ui
                            .button(tr("复制地址"))
                            .icon(I::Copy)
                            .outline()
                            .small()
                            .tooltip(tr("复制本机地址"))
                            .clicked()
                    {
                        ui.copy_text(&addr);
                        ui.toast(tr("已复制本机地址")).success();
                    }
                }
            });
    }

    fn peer_permissions(&mut self, ui: &mut Ui<'_>, store_snap: &PeerStore) {
        let t = ui.theme();
        ui.column()
            .w_fill()
            .p(14)
            .gap(12)
            .rounded(10)
            .border(1, t.border)
            .children(|ui| {
                ui.row().w_fill().items_center().gap(7).children(|ui| {
                    ui.icon(I::ShieldCheck).size(17).text_color(t.accent);
                    ui.text(tr("本机访问权限")).font_semibold().text_size(14);
                    ui.spacer();
                    if store_snap.read_only {
                        pill(ui, tr("只读"), orange(t));
                    } else {
                        pill(ui, tr("可读写"), green(t));
                    }
                });
                ui.text(tr(
                    "以下设置仅在其他设备访问本机时生效。默认允许已联机设备直接读写本机目录，如需限制可切换为只读或指定文件夹。",
                ))
                .muted()
                .text_size(12)
                .w_fill();
                let mut auto_trust = store_snap.auto_accept_trusted;
                let mut read_only = store_snap.read_only;
                let mut restricted =
                    matches!(store_snap.access_scope, AccessScope::RestrictedRoots { .. });

                ui.row().w_fill().items_center().gap(16).children(|ui| {
                    if ui
                        .checkbox(&mut auto_trust, tr("已信任设备自动连接"))
                        .changed()
                    {
                        self.peer.set_auto_accept_trusted(auto_trust);
                    }
                    if ui.checkbox(&mut read_only, tr("仅允许读取")).changed() {
                        self.peer.set_read_only(read_only);
                        self.peer_ui.pair_read_only = read_only;
                    }
                });

                ui.row().w_fill().items_center().gap(10).children(|ui| {
                    ui.text(tr("允许访问")).text_size(13).muted();
                    let before = restricted;
                    ui.segmented(&mut restricted)
                        .aria_label(tr("被控访问范围"))
                        .children(|g| {
                            g.item(false, tr("全部磁盘目录"));
                            g.item(true, tr("仅指定文件夹"));
                        });
                    if restricted != before {
                        if restricted {
                            self.peer.set_access_scope(AccessScope::RestrictedRoots {
                                roots: Vec::new(),
                            });
                        } else {
                            self.peer.set_access_scope(AccessScope::FullAccess);
                        }
                    }
                });

                if let AccessScope::RestrictedRoots { roots } = &store_snap.access_scope {
                    let mut remove_idx = None;
                    ui.column().w_fill().gap(6).children(|ui| {
                        if roots.is_empty() {
                            ui.row()
                                .w_fill()
                                .px(10)
                                .py(6)
                                .rounded(6)
                                .bg(orange(t).alpha(0.10))
                                .border(1, orange(t).alpha(0.28))
                                .items_center()
                                .gap(6)
                                .children(|ui| {
                                    ui.icon(I::Warning).size(14).text_color(orange(t));
                                    ui.text(tr("暂未添加任何允许访问的目录，对方将无法浏览文件"))
                                        .text_size(12)
                                        .text_color(orange(t))
                                        .w_fill();
                                });
                        }
                        for (idx, r) in roots.iter().enumerate() {
                            ui.row()
                                .w_fill()
                                .px(8)
                                .py(5)
                                .rounded(6)
                                .bg(t.background)
                                .border(1, t.border)
                                .items_center()
                                .gap(6)
                                .children(|ui| {
                                    ui.icon(I::Folder).size(14).text_color(t.accent);
                                    ui.text(path_text(r)).text_size(12).w_fill().truncate();
                                    if icon_btn(ui, I::Close, "移除").clicked() {
                                        remove_idx = Some(idx);
                                    }
                                });
                        }
                        if ui
                            .button(tr("添加允许访问的文件夹"))
                            .icon(I::Plus)
                            .small()
                            .outline()
                            .clicked()
                        {
                            ui.show_file_dialog(
                                "peer-share-root",
                                FileDialog::open_folder().title(tr("选择允许远程访问的目录")),
                            );
                        }
                    });
                    if let Some(idx) = remove_idx {
                        let mut next = roots.clone();
                        next.remove(idx);
                        self.peer
                            .set_access_scope(AccessScope::RestrictedRoots { roots: next });
                    }
                }
            });
    }
}

#[test]
fn serving_rates_cover_complete_intervals_and_expire_while_idle() {
    let mut ui = PeerUi::default();
    let start = Instant::now();
    for tick in 0..=48 {
        let n = (tick.min(40) / 4) * 4096;
        ui.update_serving_rate(start + Duration::from_millis(250 * tick), n, 2 * n);
        if (8..=40).contains(&tick) {
            assert_eq!((ui.send_bps, ui.recv_bps), (4096., 8192.));
        }
        assert!(ui.rate_samples.len() <= 9);
    }
    assert_eq!((ui.send_bps, ui.recv_bps), (0., 0.));
    ui.update_serving_rate(start + Duration::from_secs(13), 0, 0);
    assert_eq!(ui.rate_samples.len(), 1);
}
