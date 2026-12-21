//! Peer-to-Peer LAN pairing, discovery, trust management, and controlled-peer status UI.
//! Strictly on-demand: opening the "peer" sheet enables discovery & TCP listening;
//! closing it stops them immediately unless actively serving a connected controller.
use super::*;
use crate::peer::discovery::{DEFAULT_TCP_PORT, primary_lan_ip};
use crate::peer::identity::{AccessScope, PeerOs, SasCode, short_id};
use crate::peer::server::UserPairReply;

const SAS_PALETTE: [u32; 8] = [
    0x2563eb, 0x059669, 0xd97706, 0xdc2626, 0x7c3aed, 0x0891b2, 0xdb2777, 0x4f46e5,
];

pub(super) struct PeerUi {
    was_open: bool,
    name_draft: String,
    manual_addr: String,
    pair_remember: bool,
    pair_read_only: bool,
    show_trusted: bool,
    show_local_settings: bool,
    cached_ip: Option<(Instant, Option<std::net::IpAddr>)>,
    /// Last sampled serving byte counters for computing live transfer throughput (B/s).
    rate_sample: Option<(Instant, u64, u64)>,
    send_bps: f64,
    recv_bps: f64,
}

impl Default for PeerUi {
    fn default() -> Self {
        Self {
            was_open: false,
            name_draft: String::new(),
            manual_addr: String::new(),
            pair_remember: true,
            pair_read_only: false,
            show_trusted: false,
            show_local_settings: false,
            cached_ip: None,
            rate_sample: None,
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

    fn update_serving_rate(&mut self, sent: u64, recv: u64) {
        let now = Instant::now();
        if let Some((prev_t, prev_s, prev_r)) = self.rate_sample {
            let dt = now.duration_since(prev_t).as_secs_f64();
            if dt >= 0.45 {
                let ds = sent.saturating_sub(prev_s) as f64 / dt;
                let dr = recv.saturating_sub(prev_r) as f64 / dt;
                self.send_bps = if ds > 0.0 {
                    self.send_bps * 0.4 + ds * 0.6
                } else {
                    0.0
                };
                self.recv_bps = if dr > 0.0 {
                    self.recv_bps * 0.4 + dr * 0.6
                } else {
                    0.0
                };
                self.rate_sample = Some((now, sent, recv));
            }
        } else {
            self.rate_sample = Some((now, sent, recv));
            self.send_bps = 0.0;
            self.recv_bps = 0.0;
        }
    }

    fn reset_serving_rate(&mut self) {
        self.rate_sample = None;
        self.send_bps = 0.0;
        self.recv_bps = 0.0;
    }
}

fn pill(ui: &mut Ui<'_>, text: &str, color: Color) {
    ui.row()
        .px(6)
        .h(18)
        .rounded(4)
        .bg(color.alpha(0.14))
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
                    ui.row().size(11, 11).rounded(6).bg(c);
                }
            });
            ui.text(&sas.digits)
                .font_semibold()
                .text_size(21)
                .text_color(t.accent);
            ui.spacer();
            ui.text(tr("请核对两端一致")).text_size(12).muted();
        });
}

fn os_label(os: PeerOs) -> &'static str {
    os.label()
}

impl Desktop {
    pub(super) fn open_peer_sheet(&mut self, ui: &mut Ui<'_>) {
        self.peer_ui.name_draft = self.peer.store_snapshot().device_name;
        self.peer.enter_peer_view();
        ui.open_dialog("peer");
    }

    pub(super) fn poll_peer(&mut self, ui: &mut Ui<'_>) {
        if let Some(session) = self.peer.poll() {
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
            || self.peer.outgoing_connect.is_some()
            || self.peer.pending_incoming.is_some()
        {
            ui.request_repaint_after(Duration::from_millis(250));
        }
        // Whenever a fresh incoming pairing prompt arrives, ALWAYS initialize prompt toggles
        // from the current persisted `store.read_only` policy (even if "peer" sheet is already open!).
        if self.peer.incoming_prompt_fresh {
            self.peer.incoming_prompt_fresh = false;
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
            ui.scroll().fill().pr(10).gap(12).children(|ui| {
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
                                    .text_size(14);
                                ui.spacer();
                                ui.text(format!("{req_os} · {req_ip}"))
                                    .text_size(12)
                                    .muted();
                            });
                            sas_badge(ui, &sas);
                            ui.row().w_fill().items_center().gap(14).children(|ui| {
                                ui.checkbox(&mut self.peer_ui.pair_remember, tr("信任此设备（下次免确认）"));
                                ui.checkbox(&mut self.peer_ui.pair_read_only, tr("仅只读访问"));
                            });
                            ui.row().w_fill().items_center().gap(8).justify_end().children(|ui| {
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
                    self.peer_ui.update_serving_rate(st.bytes_sent, st.bytes_recv);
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
                                    .text_size(14);
                                if cur_ro {
                                    pill(ui, tr("只读"), orange(t));
                                }
                                ui.spacer();
                                ui.text(format!(
                                    "{} · {}",
                                    os_label(st.controller_os),
                                    st.controller_addr
                                ))
                                .text_size(12)
                                .muted();
                            });
                            ui.row().w_fill().items_center().gap(10).children(|ui| {
                                ui.text(&st.current_activity)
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
                            ui.row().w_fill().items_center().gap(8).pt(4).children(|ui| {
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
                                if ui.button(tr("最小化到托盘")).small().outline().clicked() {
                                    do_tray = true;
                                }
                                ui.spacer();
                                if ui.button(tr("立即断开")).small().danger().clicked() {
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

                // 3. Active Controller Session Cards (主控端已连 — render all connected peers!)
                let active_sessions = crate::peer::list_active_sessions();
                let has_active_controller = !active_sessions.is_empty();
                let is_connected_or_serving = has_active_controller || serving_now.is_some();
                let mut disconnect_id: Option<String> = None;
                let busy_work = self.work.is_some();
                for sess in active_sessions {
                    let ro = sess.read_only.load(Relaxed);
                    let rtt_ms = (sess.rtt.as_secs_f64() * 1000.0).max(0.1);

                    ui.column()
                        .w_fill()
                        .p(14)
                        .gap(10)
                        .rounded(8)
                        .bg(t.secondary)
                        .border(1, t.accent.alpha(0.30))
                        .children(|ui| {
                            ui.row().w_fill().items_center().gap(8).children(|ui| {
                                ui.icon(I::Success).size(18).text_color(green(t));
                                ui.text(tf("已联机：{0}", &[&sess.device_name]))
                                    .font_semibold()
                                    .text_size(14);
                                if ro {
                                    pill(ui, tr("只读"), orange(t));
                                }
                                ui.spacer();
                                ui.text(format!(
                                    "{} · {} · {:.1} ms",
                                    os_label(sess.os),
                                    sess.remote_addr.ip(),
                                    rtt_ms
                                ))
                                .text_size(12)
                                .muted();
                            });
                            ui.text(tr("现在可以只在本机操作：直接浏览远程设备目录并开始比较与同步。"))
                                .text_size(12)
                                .muted()
                                .w_fill();
                            ui.row().w_fill().items_center().gap(8).children(|ui| {
                                if ui
                                    .button(tr("浏览并设为右侧目录"))
                                    .icon(I::FolderOpen)
                                    .primary()
                                    .disabled(busy_work)
                                    .clicked()
                                {
                                    open_browser_for = Some((sess.clone(), false));
                                }
                                if ui
                                    .button(tr("设为左侧目录"))
                                    .icon(I::Folder)
                                    .outline()
                                    .disabled(busy_work)
                                    .clicked()
                                {
                                    open_browser_for = Some((sess.clone(), true));
                                }
                                ui.spacer();
                                if ui.button(tr("断开")).ghost().disabled(busy_work).clicked() {
                                    disconnect_id = Some(sess.device_id.clone());
                                }
                            });
                        });
                }
                if let Some(id) = disconnect_id {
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
                        .bg(t.secondary)
                        .border(1, t.accent.alpha(0.30))
                        .children(|ui| {
                            if let Some(ps) = pair_state {
                                ui.row().w_fill().items_center().gap(8).children(|ui| {
                                    ui.icon(I::ShieldCheck).size(16).text_color(t.accent);
                                    ui.text(tf(
                                        "等待 {0} 确认联机…",
                                        &[&ps.peer_name],
                                    ))
                                    .font_semibold()
                                    .text_size(13);
                                    ui.spacer();
                                    if ui.button(tr("取消")).small().ghost().clicked() {
                                        cancel_outgoing = true;
                                    }
                                });
                                sas_badge(ui, &ps.sas);
                                ui.text(tr("请在对方设备的联机界面核对上述 6 位代码并点击「允许连接」。"))
                                    .text_size(12)
                                    .muted()
                                    .w_fill();
                            } else {
                                ui.row().w_fill().items_center().gap(8).children(|ui| {
                                    ui.icon(I::Sync).size(16).text_color(t.accent);
                                    ui.text(tf("正在连接 {0}…", &[&label])).text_size(13);
                                    ui.spacer();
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
                        });
                }

                // 5. Local Device Card & Access Scope Controls (compact summary bar when collapsed)
                let ip_pair = self.peer_ui.lan_ip().map(|ip| {
                    let port = self.peer.listen_port().unwrap_or(DEFAULT_TCP_PORT);
                    format!("{ip}:{port}")
                });
                let ip_text = ip_pair
                    .clone()
                    .unwrap_or_else(|| tr("未检测到局域网 IP").into());
                let dev_id = short_id(&self.peer.device_id());
                let scope_summary = match &store_snap.access_scope {
                    AccessScope::FullAccess => tr("全部磁盘目录").to_string(),
                    AccessScope::RestrictedRoots { roots } => {
                        tf("仅指定文件夹", &[])
                            + &format!(" ({})", roots.len())
                    }
                };
                // Keep settings compact by default while connected/serving (user can expand anytime)
                let expanded_settings = !is_connected_or_serving || self.peer_ui.show_local_settings;

                ui.column()
                    .w_fill()
                    .px(12)
                    .py(if expanded_settings { 12 } else { 8 })
                    .gap(10)
                    .rounded(8)
                    .bg(t.muted)
                    .border(1, t.border)
                    .children(|ui| {
                        ui.row().w_fill().items_center().gap(6).children(|ui| {
                            if is_connected_or_serving {
                                if ui
                                    .button(tr("本机被控设置"))
                                    .icon(if self.peer_ui.show_local_settings {
                                        I::ChevronDown
                                    } else {
                                        I::ChevronRight
                                    })
                                    .small()
                                    .ghost()
                                    .tooltip(if self.peer_ui.show_local_settings {
                                        tr("收起本机设置")
                                    } else {
                                        tr("展开本机设置")
                                    })
                                    .clicked()
                                {
                                    self.peer_ui.show_local_settings =
                                        !self.peer_ui.show_local_settings;
                                }
                                ui.text(format!("· {scope_summary}"))
                                    .text_size(12)
                                    .muted();
                            } else {
                                ui.text(tr("本机名称")).font_medium().text_size(13);
                                let name_resp = ui
                                    .text_input(&mut self.peer_ui.name_draft)
                                    .w(176)
                                    .placeholder(tr("设备名称"))
                                    .response();
                                if name_resp.submitted()
                                    || (!name_resp.focused()
                                        && self.peer_ui.name_draft.trim() != store_snap.device_name)
                                {
                                    let n = self.peer_ui.name_draft.clone();
                                    self.peer.set_device_name(n);
                                }
                            }
                            ui.spacer();
                            ui.text(format!("{ip_text}  ({dev_id})"))
                                .text_size(12)
                                .muted();
                            if let Some(copy_addr) = &ip_pair
                                && icon_btn(ui, I::Copy, "复制本机地址").clicked()
                            {
                                ui.copy_text(copy_addr);
                                ui.toast(tr("已复制本机地址")).success();
                            }
                        });

                        if expanded_settings {
                            if is_connected_or_serving {
                                ui.row().w_fill().items_center().gap(8).children(|ui| {
                                    ui.text(tr("本机名称")).font_medium().text_size(13);
                                    let name_resp = ui
                                        .text_input(&mut self.peer_ui.name_draft)
                                        .w(180)
                                        .placeholder(tr("设备名称"))
                                        .response();
                                    if name_resp.submitted()
                                        || (!name_resp.focused()
                                            && self.peer_ui.name_draft.trim()
                                                != store_snap.device_name)
                                    {
                                        let n = self.peer_ui.name_draft.clone();
                                        self.peer.set_device_name(n);
                                    }
                                });
                            }

                            let mut auto_trust = store_snap.auto_accept_trusted;
                            let mut read_only = store_snap.read_only;
                            let mut restricted = matches!(
                                store_snap.access_scope,
                                AccessScope::RestrictedRoots { .. }
                            );

                            ui.row().w_fill().items_center().gap(16).children(|ui| {
                                if ui
                                    .checkbox(&mut auto_trust, tr("已信任设备自动连接"))
                                    .changed()
                                {
                                    self.peer.set_auto_accept_trusted(auto_trust);
                                }
                                if ui.checkbox(&mut read_only, tr("被控时仅只读")).changed() {
                                    self.peer.set_read_only(read_only);
                                }
                            });

                            ui.row().w_fill().items_center().gap(10).children(|ui| {
                                ui.text(tr("被控访问范围")).text_size(12).muted();
                                let before = restricted;
                                ui.segmented(&mut restricted)
                                    .aria_label(tr("被控访问范围"))
                                    .children(|g| {
                                        g.item(false, tr("全部磁盘目录"));
                                        g.item(true, tr("仅指定文件夹"));
                                    });
                                if restricted != before {
                                    if restricted {
                                        let existing = match &store_snap.access_scope {
                                            AccessScope::RestrictedRoots { roots } => roots.clone(),
                                            AccessScope::FullAccess => Vec::new(),
                                        };
                                        self.peer.set_access_scope(AccessScope::RestrictedRoots {
                                            roots: existing,
                                        });
                                    } else {
                                        self.peer.set_access_scope(AccessScope::FullAccess);
                                    }
                                }
                            });

                            if let AccessScope::RestrictedRoots { roots } = &store_snap.access_scope
                            {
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
                                                ui.text(path_text(r))
                                                    .text_size(12)
                                                    .w_fill()
                                                    .truncate();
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
                                            FileDialog::open_folder()
                                                .title(tr("选择允许远程访问的目录")),
                                        );
                                    }
                                });
                                if let Some(idx) = remove_idx {
                                    let mut next = roots.clone();
                                    next.remove(idx);
                                    self.peer.set_access_scope(AccessScope::RestrictedRoots {
                                        roots: next,
                                    });
                                }
                            }
                        }
                    });

                // 6. Discovered Nearby LAN Devices (hide large empty placeholder while already connected/serving)
                let discovered = self.peer.discovered_peers();
                let mut connect_peer = None;
                if !is_connected_or_serving || !discovered.is_empty() {
                    let discovering = self.peer.is_discovering();
                    ui.row().w_fill().items_center().gap(6).children(|ui| {
                        ui.text(tr("附近的设备")).font_semibold().text_size(13);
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
                            .px(16)
                            .py(22)
                            .rounded(8)
                            .bg(t.muted)
                            .border(1, t.border)
                            .center()
                            .gap(6)
                            .children(|ui| {
                                ui.icon(I::Sync).size(24).text_color(t.muted_foreground);
                                ui.text(tr("暂未发现局域网内其他运行 ShadowFileSync 的设备"))
                                    .text_size(13)
                                    .muted();
                                ui.text(tr("请在另一台设备打开本软件并点击左侧「设备联机」"))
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
                                        ui.icon(I::HardDrive).size(18).text_color(t.accent);
                                        ui.column().w_fill().gap(2).children(|ui| {
                                            ui.row().items_center().gap(6).children(|ui| {
                                                ui.text(&p.device_name)
                                                    .font_semibold()
                                                    .text_size(13);
                                                if trusted {
                                                    pill(ui, tr("已信任"), green(t));
                                                }
                                            });
                                            ui.text(format!(
                                                "{} · {} · {}",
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
                                            .small()
                                            .primary()
                                            .disabled(self.peer.outgoing_connect.is_some())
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

                // 7. Trusted Devices (Quick Pinned Direct Reconnect / Forget)
                if !store_snap.trusted.is_empty() {
                    let mut connect_trusted_id: Option<String> = None;
                    let mut forget_id: Option<String> = None;
                    ui.row().w_fill().items_center().gap(6).children(|ui| {
                        if ui
                            .button(tf(
                                "已信任设备（{0}）",
                                &[&store_snap.trusted.len()],
                            ))
                            .icon(if self.peer_ui.show_trusted {
                                I::ChevronDown
                            } else {
                                I::ChevronRight
                            })
                            .ghost()
                            .small()
                            .clicked()
                        {
                            self.peer_ui.show_trusted = !self.peer_ui.show_trusted;
                        }
                    });
                    if self.peer_ui.show_trusted {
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
                                let is_nearby = discovered
                                    .iter()
                                    .any(|d| d.device_id == tp.device_id);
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
                                        ui.text(&tp.name).font_medium().text_size(13);
                                        if is_nearby {
                                            pill(ui, tr("在线"), green(t));
                                        }
                                        ui.text(
                                            tp.last_addrs
                                                .first()
                                                .cloned()
                                                .unwrap_or_else(|| short_id(&tp.device_id)),
                                        )
                                        .text_size(12)
                                        .muted()
                                        .w_fill()
                                        .truncate();
                                        if !tp.last_addrs.is_empty()
                                            && ui
                                                .button(tr("直连"))
                                                .small()
                                                .outline()
                                                .disabled(self.peer.outgoing_connect.is_some())
                                                .clicked()
                                        {
                                            connect_trusted_id = Some(tp.device_id.clone());
                                        }
                                        if icon_btn(ui, I::Trash, "移除信任").clicked() {
                                            forget_id = Some(tp.device_id.clone());
                                        }
                                    });
                            }
                        });
                    }
                    if let Some(id) = connect_trusted_id
                        && let Err(e) = self.peer.connect_trusted(&id)
                    {
                        self.peer.last_error = format!("{e:#}");
                    }
                    if let Some(id) = forget_id {
                        self.peer.forget_trusted(&id);
                    }
                }

                // 8. Cross-Subnet / Tailscale / ZeroTier Direct IP Connect
                line(ui);
                ui.text(tr("跨网段 / IP 直连")).font_medium().text_size(13);
                ui.row().w_fill().items_center().gap(8).children(|ui| {
                    let resp = ui
                        .text_input(&mut self.peer_ui.manual_addr)
                        .w_fill()
                        .placeholder(tr("输入对端 IP 或 IP:端口（如 192.168.1.25 或 Tailscale IP）"))
                        .clearable()
                        .response();
                    let can_connect = !self.peer_ui.manual_addr.trim().is_empty()
                        && self.peer.outgoing_connect.is_none();
                    let go = (resp.submitted() && can_connect)
                        || ui
                            .button(tr("直连"))
                            .outline()
                            .disabled(!can_connect)
                            .clicked();
                    if go {
                        let addr = self.peer_ui.manual_addr.clone();
                        if let Err(e) = self.peer.connect_manual(&addr) {
                            self.peer.last_error = format!("{e:#}");
                        }
                    }
                });
            });

            line(ui);
            ui.row().w_fill().justify_end().gap(8).children(|ui| {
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
}
