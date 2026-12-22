//! ShadowFileSync Peer-to-Peer LAN sync subsystem.
//!
//! Lifecycle guarantees:
//! - When the user has not opened the Peer UI and has no active session, zero UDP/TCP sockets
//!   are bound (state = `Idle`).
//! - Opening the Peer UI enters `Discovering`, starting mDNS + UDP beacons and the mTLS TCP listener.
//! - Connecting as Controller stops local discovery & listening while keeping the active mTLS
//!   session alive so the user can return to the main workspace and operate purely on one device.
//! - Accepting an incoming peer enters `PeerServing`, showing live status & emergency controls.
pub mod client;
pub mod discovery;
pub(crate) mod flow;
pub mod fs_ops;
pub mod identity;
pub mod lz4;
pub mod protocol;
pub mod server;
mod stream;
#[cfg(test)]
mod tests;
pub mod transport;

use crate::safety::MutexExt;
use anyhow::{Context, Result, ensure};
use client::{OutgoingPairState, PeerSession};
use discovery::{DEFAULT_TCP_PORT, DiscoveredPeer, DiscoveryHandle, LocalAdvertisement};
use identity::{AccessScope, LocalIdentity, PeerOs, PeerStore};
use server::{IncomingPairPrompt, PeerServerHandle, ServerLiveStatus, UserPairReply};
use std::collections::HashMap;
use std::net::{SocketAddr, ToSocketAddrs};
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex, RwLock};

/// Process-wide registry of currently connected Controller sessions (`device_id -> PeerSession`)
/// so the sync engine (`engine::remote::peer`) can immediately reuse active sessions.
static ACTIVE_SESSIONS: LazyLock<RwLock<HashMap<String, Arc<PeerSession>>>> =
    LazyLock::new(Default::default);

pub fn register_session(session: Arc<PeerSession>) {
    ACTIVE_SESSIONS
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .insert(session.device_id.clone(), session);
}

pub fn unregister_session(device_id: &str) {
    ACTIVE_SESSIONS
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .remove(device_id);
}

pub fn get_active_session(device_id: &str) -> Option<Arc<PeerSession>> {
    let guard = ACTIVE_SESSIONS.read().unwrap_or_else(|e| e.into_inner());
    guard
        .get(device_id)
        .filter(|s| s.alive.load(std::sync::atomic::Ordering::Relaxed))
        .cloned()
}

fn prune_dead_sessions(owned: &mut std::collections::HashSet<String>) {
    let mut sessions = ACTIVE_SESSIONS.write().unwrap_or_else(|e| e.into_inner());
    sessions.retain(|_, s| s.alive.load(std::sync::atomic::Ordering::Relaxed));
    owned.retain(|id| sessions.contains_key(id));
}

pub fn list_active_sessions() -> Vec<Arc<PeerSession>> {
    let guard = ACTIVE_SESSIONS.read().unwrap_or_else(|e| e.into_inner());
    let mut list: Vec<_> = guard
        .values()
        .filter(|s| s.alive.load(std::sync::atomic::Ordering::Relaxed))
        .cloned()
        .collect();
    list.sort_by(|a, b| a.device_id.cmp(&b.device_id));
    list
}

/// High-level Peer Manager owned by `Desktop` UI.
pub struct PeerManager {
    budget: Arc<flow::Budget>,
    data_dir: PathBuf,
    identity: Option<LocalIdentity>,
    /// Shared with `PeerServerHandle` so server and UI never overwrite each other's updates.
    pub store: Arc<RwLock<PeerStore>>,
    discovery: Option<DiscoveryHandle>,
    server: Option<PeerServerHandle>,
    pair_rx: Option<crossbeam_channel::Receiver<IncomingPairPrompt>>,
    owned_sessions: std::collections::HashSet<String>,
    pub in_peer_view: bool,
    pub pending_incoming: Option<IncomingPairPrompt>,
    pub incoming_prompt_fresh: bool,
    pub outgoing_connect: Option<OutgoingConnectJob>,
    pub last_error: String,
    pub last_notice: String,
    pub unseen_connect_error: Option<String>,
}

pub struct OutgoingConnectJob {
    pub target_label: String,
    pub pair_state: Arc<Mutex<Option<OutgoingPairState>>>,
    pub result_rx: crossbeam_channel::Receiver<Result<Arc<PeerSession>>>,
    pub cancel: Arc<std::sync::atomic::AtomicBool>,
    pub cancel_sock: Arc<Mutex<Option<std::net::TcpStream>>>,
}

impl PeerManager {
    pub fn new(data_dir: PathBuf) -> Self {
        let prefs = PeerStore::load(&data_dir);
        let budget = Arc::new(flow::Budget::new(prefs.buffer_mib));
        let store = Arc::new(RwLock::new(prefs));
        Self {
            budget,
            data_dir,
            identity: None,
            store,
            discovery: None,
            server: None,
            pair_rx: None,
            owned_sessions: std::collections::HashSet::new(),
            in_peer_view: false,
            pending_incoming: None,
            incoming_prompt_fresh: false,
            outgoing_connect: None,
            last_error: String::new(),
            last_notice: String::new(),
            unseen_connect_error: None,
        }
    }

    pub fn store_snapshot(&self) -> PeerStore {
        self.store.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn ensure_identity(&mut self) -> Result<LocalIdentity> {
        if let Some(id) = &self.identity {
            return Ok(id.clone());
        }
        let id = LocalIdentity::load_or_create(&self.data_dir)?;
        self.identity = Some(id.clone());
        Ok(id)
    }

    pub fn device_id(&mut self) -> String {
        self.ensure_identity()
            .map(|id| id.device_id)
            .unwrap_or_default()
    }

    pub fn is_discovering(&self) -> bool {
        self.discovery.is_some()
    }

    pub fn is_serving(&self) -> bool {
        self.server
            .as_ref()
            .is_some_and(PeerServerHandle::is_serving)
    }

    pub fn listen_port(&self) -> Option<u16> {
        self.server.as_ref().map(|s| s.listen_addr.port())
    }

    pub fn serving_status(&self) -> Option<ServerLiveStatus> {
        let srv = self.server.as_ref()?;
        let st = srv.state.snapshot_status();
        st.serving.then_some(st)
    }

    /// Only auto-select when the destination is unambiguous.
    pub fn single_controller_session(&self) -> Option<Arc<PeerSession>> {
        let mut sessions = list_active_sessions();
        (sessions.len() == 1).then(|| sessions.pop().unwrap())
    }

    pub fn has_controller(&self) -> bool {
        self.owned_sessions
            .iter()
            .any(|id| get_active_session(id).is_some())
    }

    pub fn discovered_peers(&self) -> Vec<DiscoveredPeer> {
        self.discovery
            .as_ref()
            .map(DiscoveryHandle::snapshot)
            .unwrap_or_default()
    }

    /// Called when the user opens the 「设备联机」 interface: starts LAN discovery & TCP listener.
    pub fn enter_peer_view(&mut self) {
        self.in_peer_view = true;
        if let Some(err) = self.unseen_connect_error.take() {
            self.last_error = err;
        }
        if self.is_serving() {
            return;
        }
        if let Some(port) = self.server.as_ref().map(|s| s.listen_addr.port()) {
            // Server is already listening but discovery was paused — resume discovery!
            if self.discovery.is_none()
                && let Ok(identity) = self.ensure_identity()
            {
                let adv = LocalAdvertisement {
                    device_id: identity.device_id,
                    device_name: self.store_snapshot().device_name,
                    os: PeerOs::current(),
                    tcp_port: port,
                };
                self.discovery = Some(DiscoveryHandle::start(adv));
            }
            return;
        }
        let identity = match self.ensure_identity() {
            Ok(id) => id,
            Err(e) => {
                self.last_error = format!("{e:#}");
                return;
            }
        };
        let (pair_tx, pair_rx) = crossbeam_channel::bounded(4);
        let serving_cb = Arc::new(|_serving: bool| {});
        match PeerServerHandle::start(
            DEFAULT_TCP_PORT,
            identity.clone(),
            self.store.clone(),
            self.data_dir.clone(),
            pair_tx,
            serving_cb,
        ) {
            Ok(srv) => {
                let port = srv.listen_addr.port();
                let dev_name = self.store_snapshot().device_name;
                let adv = LocalAdvertisement {
                    device_id: identity.device_id,
                    device_name: dev_name,
                    os: PeerOs::current(),
                    tcp_port: port,
                };
                self.discovery = Some(DiscoveryHandle::start(adv));
                self.server = Some(srv);
                self.pair_rx = Some(pair_rx);
            }
            Err(e) => {
                self.last_error = format!("{e:#}");
            }
        }
    }

    /// Called when the user closes the 「设备联机」 interface.
    /// - If idle/discovering: immediately closes discovery & TCP listener (zero background ports).
    /// - If connected as Controller: stops discovery & TCP listener, keeps active Controller session.
    /// - If serving a remote Controller: stays serving until explicitly disconnected.
    pub fn leave_peer_view(&mut self) {
        self.in_peer_view = false;
        if self.is_serving() {
            // Stop advertising while continuing to serve the active controller
            self.discovery = None;
            return;
        }
        self.stop_discovery_and_listener();
    }

    pub fn stop_discovery_and_listener(&mut self) {
        self.discovery = None;
        if let Some(mut srv) = self.server.take() {
            srv.stop_all();
        }
        self.pair_rx = None;
        self.pending_incoming = None;
    }

    /// Update editable local device name and propagate to discovery & disk.
    pub fn set_device_name(&mut self, name: String) {
        let trimmed = name.trim().to_owned();
        if trimmed.is_empty() {
            return;
        }
        {
            let mut s = self.store.write().unwrap_or_else(|e| e.into_inner());
            if trimmed == s.device_name {
                return;
            }
            s.device_name = trimmed.clone();
            let _ = s.save(&self.data_dir);
        }
        if let Some(d) = &self.discovery {
            d.update_device_name(trimmed);
        }
        if let Some(s) = &self.server {
            s.notify_policy_changed();
        }
    }

    pub fn buffer_mib(&self) -> u32 {
        self.store
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .buffer_mib
    }

    pub fn set_buffer_mib(&self, mib: u32) -> Result<()> {
        let mut prefs = self.store.write().unwrap_or_else(|e| e.into_inner());
        let value = mib.clamp(flow::MIN_MIB, flow::MAX_MIB);
        let old = std::mem::replace(&mut prefs.buffer_mib, value);
        if let Err(e) = prefs.save(&self.data_dir) {
            prefs.buffer_mib = old;
            return Err(e);
        }
        self.budget.resize(value);
        if let Some(server) = &self.server {
            server.state.buffer.resize(value as usize * 1024 * 1024);
        }
        Ok(())
    }

    pub fn set_read_only(&mut self, read_only: bool) {
        {
            let mut s = self.store.write().unwrap_or_else(|e| e.into_inner());
            s.read_only = read_only;
            let _ = s.save(&self.data_dir);
        }
        if let Some(s) = &self.server {
            s.notify_policy_changed();
        }
    }

    pub fn set_access_scope(&mut self, scope: AccessScope) {
        {
            let mut s = self.store.write().unwrap_or_else(|e| e.into_inner());
            s.access_scope = scope;
            let _ = s.save(&self.data_dir);
        }
        if let Some(s) = &self.server {
            s.notify_policy_changed();
        }
    }

    pub fn set_auto_accept_trusted(&mut self, auto: bool) {
        {
            let mut s = self.store.write().unwrap_or_else(|e| e.into_inner());
            s.auto_accept_trusted = auto;
            let _ = s.save(&self.data_dir);
        }
        if let Some(s) = &self.server {
            s.notify_policy_changed();
        }
    }

    pub fn forget_trusted(&mut self, device_id: &str) {
        {
            let mut s = self.store.write().unwrap_or_else(|e| e.into_inner());
            s.trusted.remove(device_id);
            let _ = s.save(&self.data_dir);
        }
        if let Some(s) = &self.server {
            s.notify_policy_changed();
        }
    }

    pub fn record_recent_dir(&mut self, device_id: &str, dir: &str) {
        let mut s = self.store.write().unwrap_or_else(|e| e.into_inner());
        s.record_recent_dir(device_id, dir);
        let _ = s.save(&self.data_dir);
    }

    pub fn toggle_pinned_dir(&mut self, device_id: &str, dir: &str) -> bool {
        let mut s = self.store.write().unwrap_or_else(|e| e.into_inner());
        let added = s.toggle_pinned_dir(device_id, dir);
        let _ = s.save(&self.data_dir);
        added
    }

    pub fn disconnect_serving(&mut self) {
        if let Some(srv) = &self.server {
            srv.disconnect_controller();
        }
    }

    pub fn disconnect_controller(&mut self, device_id: &str) {
        self.owned_sessions.remove(device_id);
        if let Some(sess) = get_active_session(device_id) {
            sess.disconnect();
        }
        unregister_session(device_id);
    }

    pub fn disconnect_all(&mut self) {
        self.cancel_outgoing_connect();
        for device_id in self.owned_sessions.drain() {
            if let Some(sess) = get_active_session(&device_id) {
                sess.disconnect();
            }
            unregister_session(&device_id);
        }
        self.stop_discovery_and_listener();
    }

    /// Initiate connection to a discovered LAN peer.
    pub fn connect_discovered(&mut self, peer: &DiscoveredPeer) {
        let expected_pubkey = self
            .store
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .trusted
            .get(&peer.device_id)
            .and_then(|t| t.pubkey_bytes());
        self.start_connect(
            peer.device_name.clone(),
            Some(peer.addrs.clone()),
            expected_pubkey,
        );
    }

    /// Initiate a pinned connection to an already-trusted peer using its saved public key
    /// and known addresses (preferring live LAN discovery addresses if available).
    pub fn connect_trusted(&mut self, device_id: &str) -> Result<()> {
        let tp = self
            .store
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .trusted
            .get(device_id)
            .cloned()
            .context("未找到该已信任设备记录")?;
        let pubkey = tp.pubkey_bytes().context("已信任设备公钥无效")?;
        let mut addrs = Vec::new();
        if let Some(live) = self
            .discovery
            .as_ref()
            .and_then(|d| d.find_by_id(device_id))
        {
            addrs.extend(live.addrs);
        }
        for raw in &tp.last_addrs {
            if let Ok(resolved) = parse_manual_socket_addrs(raw) {
                for a in resolved {
                    if !addrs.contains(&a) {
                        addrs.push(a);
                    }
                }
            }
        }
        ensure!(
            !addrs.is_empty(),
            "没有可用的历史地址，请先在局域网发现或手动输入 IP"
        );
        self.start_connect(tp.name, Some(addrs), Some(pubkey));
        Ok(())
    }

    /// Initiate connection to a manual `IP` or `IP:port` (for cross-subnet / Tailscale / ZeroTier).
    pub fn connect_manual(&mut self, raw: &str) -> Result<()> {
        ensure!(!raw.trim().is_empty(), "请输入目标设备 IP 地址");
        self.start_connect(raw.trim().to_owned(), None, None);
        Ok(())
    }

    /// Cancel any in-flight outgoing connection / SAS pairing attempt immediately.
    pub fn cancel_outgoing_connect(&mut self) {
        if let Some(job) = self.outgoing_connect.take() {
            job.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
            if let Some(sock) = job.cancel_sock.lock_ok().take() {
                let _ = sock.shutdown(std::net::Shutdown::Both);
            }
            self.last_notice = "已取消联机请求".into();
        }
    }

    fn start_connect(
        &mut self,
        label: String,
        addrs: Option<Vec<SocketAddr>>,
        expected_pubkey: Option<[u8; 32]>,
    ) {
        // Cancel any previous in-flight connect attempt cleanly before starting a new one.
        if self.outgoing_connect.is_some() {
            self.cancel_outgoing_connect();
        }
        let identity = match self.ensure_identity() {
            Ok(id) => id,
            Err(e) => {
                self.last_error = format!("{e:#}");
                return;
            }
        };
        let local_name = self.store_snapshot().device_name;
        let listen_port = self.listen_port().unwrap_or(DEFAULT_TCP_PORT);
        let store_ref = self.store.clone();
        let budget = self.budget.clone();
        let pair_state = Arc::new(Mutex::new(None));
        let pair_state_bg = pair_state.clone();
        let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cancel_bg = cancel.clone();
        let cancel_sock: Arc<Mutex<Option<std::net::TcpStream>>> = Arc::new(Mutex::new(None));
        let cancel_sock_bg = cancel_sock.clone();
        let (tx, rx) = crossbeam_channel::bounded(1);

        self.last_error.clear();
        self.last_notice.clear();
        self.unseen_connect_error = None;
        self.outgoing_connect = Some(OutgoingConnectJob {
            target_label: label.clone(),
            pair_state,
            result_rx: rx,
            cancel,
            cancel_sock,
        });

        std::thread::Builder::new()
            .name("peer-connect".into())
            .spawn(move || {
                // Hostname resolution may block. Keep it off the desktop thread.
                let addrs = if let Some(resolved) = addrs {
                    resolved
                } else {
                    match parse_manual_socket_addrs(&label) {
                        Ok(addrs) => addrs,
                        Err(e) => {
                            let _ = tx.send(Err(e));
                            return;
                        }
                    }
                };
                let res = PeerSession::connect_cancellable(
                    &addrs,
                    identity,
                    local_name,
                    listen_port,
                    expected_pubkey,
                    move |dev_id, pubkey| {
                        store_ref
                            .read()
                            .unwrap_or_else(|e| e.into_inner())
                            .is_trusted(dev_id, pubkey)
                    },
                    Some(cancel_bg),
                    Some(cancel_sock_bg),
                    budget,
                    move |state| {
                        *pair_state_bg.lock_ok() = Some(state);
                    },
                );
                let _ = tx.send(res);
            })
            .ok();
    }

    /// Answer an incoming pairing prompt from the UI.
    /// Note: `server.rs` is the single source of truth that persists `PeerStore` policy/trust
    /// after verifying the active-controller slot is not busy.
    pub fn answer_incoming(&mut self, reply: UserPairReply) {
        if let Some(prompt) = self.pending_incoming.take() {
            self.incoming_prompt_fresh = false;
            if prompt.expired.load(std::sync::atomic::Ordering::Relaxed) {
                return;
            }
            if reply.accepted {
                self.discovery = None;
            }
            let _ = prompt.respond.send(reply);
        }
    }

    /// Poll background channels from the UI frame loop. Returns `Some(session)` when a new
    /// Controller session finishes connecting.
    pub fn poll(&mut self) -> Option<Arc<PeerSession>> {
        // 0. Clear timed-out / expired incoming pairing prompt so it never blocks new requests
        if let Some(p) = &self.pending_incoming
            && (p.expired.load(std::sync::atomic::Ordering::Relaxed)
                || p.created.elapsed() > std::time::Duration::from_secs(62))
        {
            self.pending_incoming = None;
            self.incoming_prompt_fresh = false;
        }

        // 1. Check for incoming pairing prompt (drain & reject immediately if already serving!)
        if self.is_serving() {
            if let Some(rx) = &self.pair_rx {
                while let Ok(prompt) = rx.try_recv() {
                    let _ = prompt.respond.send(UserPairReply {
                        accepted: false,
                        remember_trust: false,
                        read_only: true,
                        access_scope: AccessScope::FullAccess,
                    });
                }
            }
        } else if self.pending_incoming.is_none()
            && let Some(rx) = &self.pair_rx
            && let Ok(prompt) = rx.try_recv()
        {
            self.pending_incoming = Some(prompt);
            self.incoming_prompt_fresh = true;
        }

        // 2. Maintain strict on-demand discovery & TCP listener lifecycle
        if self.is_serving() {
            if self.discovery.is_some() {
                self.discovery = None;
            }
        } else if !self.in_peer_view {
            // Serving ended (or never started) while Peer UI is closed -> close TCP listener immediately!
            if self.server.is_some() && self.pending_incoming.is_none() {
                self.stop_discovery_and_listener();
            }
        } else if let Some(port) = self.server.as_ref().map(|s| s.listen_addr.port())
            && self.discovery.is_none()
            && let Ok(identity) = self.ensure_identity()
        {
            // Back in Peer UI and no longer serving -> resume LAN discovery automatically
            let adv = LocalAdvertisement {
                device_id: identity.device_id,
                device_name: self.store_snapshot().device_name,
                os: PeerOs::current(),
                tcp_port: port,
            };
            self.discovery = Some(DiscoveryHandle::start(adv));
        }

        // 3. Check outgoing connect completion
        if let Some(job) = &self.outgoing_connect {
            match job.result_rx.try_recv() {
                Ok(Ok(session)) => {
                    self.outgoing_connect = None;
                    {
                        let mut s = self.store.write().unwrap_or_else(|e| e.into_inner());
                        s.trust_peer(
                            session.device_id.clone(),
                            &session.pubkey,
                            session.device_name.clone(),
                            session.os,
                            Some(session.remote_addr.to_string()),
                        );
                        let _ = s.save(&self.data_dir);
                    }
                    self.owned_sessions.insert(session.device_id.clone());
                    register_session(session.clone());
                    // Stop our own discovery/listener now that we are the active Controller
                    if !self.is_serving() {
                        self.stop_discovery_and_listener();
                    }
                    self.last_notice = format!("已连接到 {}", session.device_name);
                    return Some(session);
                }
                Ok(Err(e)) => {
                    self.outgoing_connect = None;
                    let msg = format!("{e:#}");
                    self.last_error = msg.clone();
                    if !self.in_peer_view {
                        self.unseen_connect_error = Some(msg);
                    }
                }
                Err(crossbeam_channel::TryRecvError::Disconnected) => {
                    self.outgoing_connect = None;
                    let msg = "联机握手线程意外中断".to_owned();
                    self.last_error = msg.clone();
                    if !self.in_peer_view {
                        self.unseen_connect_error = Some(msg);
                    }
                }
                Err(crossbeam_channel::TryRecvError::Empty) => {}
            }
        }

        // 4. Prune dead sessions directly from the global registry
        prune_dead_sessions(&mut self.owned_sessions);
        None
    }
}

impl Drop for PeerManager {
    fn drop(&mut self) {
        self.disconnect_all();
    }
}

/// Parse user-entered `IP`, `IP:port`, `[IPv6]`, `[IPv6]:port`, or `host:port`.
pub fn parse_manual_socket_addrs(raw: &str) -> Result<Vec<SocketAddr>> {
    let trimmed = raw.trim();
    ensure!(!trimmed.is_empty(), "请输入目标设备 IP 地址");
    let addr_str = if trimmed.starts_with('[') {
        if trimmed.ends_with(']') {
            format!("{trimmed}:{DEFAULT_TCP_PORT}")
        } else {
            trimmed.to_owned()
        }
    } else if trimmed.matches(':').count() == 1 {
        trimmed.to_owned()
    } else if trimmed.contains(':') {
        format!("[{trimmed}]:{DEFAULT_TCP_PORT}")
    } else {
        format!("{trimmed}:{DEFAULT_TCP_PORT}")
    };
    let addrs: Vec<SocketAddr> = addr_str
        .to_socket_addrs()
        .with_context(|| format!("无法解析地址：{addr_str}"))?
        .collect();
    ensure!(!addrs.is_empty(), "未能解析出有效的网络地址");
    Ok(addrs)
}

/// Format a `peer://<device_id><wire_path>` URI cleanly.
pub fn format_peer_uri(device_id: &str, remote_wire_path: &str) -> String {
    let path = if remote_wire_path.starts_with('/') {
        remote_wire_path.to_owned()
    } else {
        format!("/{remote_wire_path}")
    };
    format!("peer://{device_id}{path}")
}

/// Parse `peer://<device_id>/<remote_path>` into `(device_id, wire_path)`.
pub fn parse_peer_uri(uri: &str) -> Option<(String, String)> {
    let rest = uri.trim().strip_prefix("peer://")?;
    let (id, path) = match rest.split_once('/') {
        Some((id, p)) => (id, format!("/{}", p.trim_start_matches('/'))),
        None => (rest, "/".to_owned()),
    };
    if id.is_empty()
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return None;
    }
    Some((id.to_owned(), path))
}
