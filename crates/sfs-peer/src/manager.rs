//! High-level `PeerManager` & active session registry shared by Desktop UI and Android JNI.
use crate::client::{OutgoingPairState, PeerSession};
use crate::discovery::{DEFAULT_TCP_PORT, DiscoveredPeer, DiscoveryHandle, LocalAdvertisement};
use crate::flow;
use crate::host::{DefaultPeerHost, PeerHost};
use crate::platform::MutexExt;
use crate::server::{IncomingPairPrompt, PeerServerHandle, ServerLiveStatus, UserPairReply};
use anyhow::{Context, Result, ensure};
use sfs_protocol::identity::{AccessScope, DeviceForm, LocalIdentity, PeerOs, PeerStore};
use std::collections::{HashMap, HashSet, VecDeque};
use std::net::{SocketAddr, ToSocketAddrs};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, LazyLock, Mutex, RwLock};
use std::time::{Duration, Instant};

static ACTIVE_SESSIONS: LazyLock<RwLock<HashMap<String, Arc<PeerSession>>>> =
    LazyLock::new(Default::default);

pub fn register_session(session: Arc<PeerSession>) {
    let old = ACTIVE_SESSIONS
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .insert(session.device_id.clone(), session.clone());
    if let Some(prev) = old
        && !Arc::ptr_eq(&prev, &session)
    {
        prev.disconnect();
    }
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
        .filter(|s| s.alive.load(Relaxed))
        .cloned()
}

fn prune_dead_sessions(owned: &mut HashSet<String>) {
    let mut sessions = ACTIVE_SESSIONS.write().unwrap_or_else(|e| e.into_inner());
    sessions.retain(|_, s| s.alive.load(Relaxed));
    owned.retain(|id| sessions.contains_key(id));
}

pub fn list_active_sessions() -> Vec<Arc<PeerSession>> {
    let guard = ACTIVE_SESSIONS.read().unwrap_or_else(|e| e.into_inner());
    let mut list: Vec<_> = guard
        .values()
        .filter(|s| s.alive.load(Relaxed))
        .cloned()
        .collect();
    list.sort_by(|a, b| a.device_id.cmp(&b.device_id));
    list
}

pub struct OutgoingConnectJob {
    pub target_label: String,
    pub target_device_id: Option<String>,
    pub pair_state: Arc<Mutex<Option<OutgoingPairState>>>,
    pub result_rx: crossbeam_channel::Receiver<Result<Arc<PeerSession>>>,
    pub cancel: Arc<AtomicBool>,
    pub cancel_sock: Arc<Mutex<Option<std::net::TcpStream>>>,
    /// Devices explicitly forgotten while this connect job was in flight (blocks manual-IP
    /// connects whose `target_device_id` was `None` from resurrecting trust on completion).
    pub forgotten: HashSet<String>,
}

/// High-level Peer Manager owned by Desktop UI or Android Native Bridge.
pub struct PeerManager {
    budget: Arc<flow::Budget>,
    host: Arc<dyn PeerHost>,
    data_dir: PathBuf,
    identity: Option<LocalIdentity>,
    pub store: Arc<RwLock<PeerStore>>,
    discovery: Option<DiscoveryHandle>,
    server: Option<PeerServerHandle>,
    pair_rx: Option<crossbeam_channel::Receiver<IncomingPairPrompt>>,
    owned_sessions: HashSet<String>,
    pub in_peer_view: bool,
    /// Keep LAN discovery & incoming listener active even after opening outgoing connections
    /// (enabled on Android where the Connect screen stays open as the main hub; disabled on Desktop).
    pub keep_listening_while_connected: bool,
    pub pending_incoming: Option<IncomingPairPrompt>,
    queued_incoming: VecDeque<IncomingPairPrompt>,
    pub incoming_prompt_fresh: bool,
    pub outgoing_connect: Option<OutgoingConnectJob>,
    pub last_error: String,
    pub last_notice: String,
    pub unseen_connect_error: Option<String>,
    last_restart_attempt: Option<Instant>,
    accepting_until: Option<Instant>,
}

impl PeerManager {
    pub fn new(data_dir: PathBuf) -> Self {
        Self::with_host(data_dir, Arc::new(DefaultPeerHost))
    }

    pub fn with_host(data_dir: PathBuf, host: Arc<dyn PeerHost>) -> Self {
        let prefs = PeerStore::load(&data_dir);
        let budget = Arc::new(flow::Budget::new(prefs.buffer_mib));
        let store = Arc::new(RwLock::new(prefs));
        Self {
            budget,
            host,
            data_dir,
            identity: None,
            store,
            discovery: None,
            server: None,
            pair_rx: None,
            owned_sessions: HashSet::new(),
            in_peer_view: false,
            keep_listening_while_connected: false,
            pending_incoming: None,
            queued_incoming: VecDeque::new(),
            incoming_prompt_fresh: false,
            outgoing_connect: None,
            last_error: String::new(),
            last_notice: String::new(),
            unseen_connect_error: None,
            last_restart_attempt: None,
            accepting_until: None,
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

    pub fn is_serving_or_accepting(&self) -> bool {
        self.is_serving()
            || self
                .accepting_until
                .is_some_and(|deadline| Instant::now() < deadline)
    }

    pub fn listen_port(&self) -> Option<u16> {
        self.server.as_ref().map(|s| s.listen_addr.port())
    }

    pub fn serving_status(&self) -> Option<ServerLiveStatus> {
        let srv = self.server.as_ref()?;
        let st = srv.state.snapshot_status();
        st.serving.then_some(st)
    }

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

    /// Inject a peer discovered by platform-native discovery (e.g. Android NsdManager).
    pub fn inject_discovered_peer(
        &self,
        device_id: String,
        device_name: String,
        os: PeerOs,
        form: DeviceForm,
        tcp_port: u16,
        addrs: Vec<SocketAddr>,
    ) {
        if let Some(d) = &self.discovery {
            d.inject_peer(device_id, device_name, os, form, tcp_port, addrs);
        }
    }

    pub fn enter_peer_view(&mut self) {
        self.in_peer_view = true;
        if let Some(err) = self.unseen_connect_error.take() {
            self.last_error = err;
        }
        if self.is_serving() {
            return;
        }
        if let Some(port) = self.server.as_ref().map(|s| s.listen_addr.port()) {
            if self.discovery.is_none()
                && let Ok(identity) = self.ensure_identity()
            {
                let adv = LocalAdvertisement {
                    device_id: identity.device_id,
                    device_name: self.store_snapshot().device_name,
                    os: PeerOs::current(),
                    form: DeviceForm::current(),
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
            self.host.clone(),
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
                    form: DeviceForm::current(),
                    tcp_port: port,
                };
                self.discovery = Some(DiscoveryHandle::start(adv));
                self.server = Some(srv);
                self.pair_rx = Some(pair_rx);
                self.last_restart_attempt = None;
            }
            Err(e) => {
                self.last_error = format!("{e:#}");
            }
        }
    }

    pub fn leave_peer_view(&mut self) {
        self.in_peer_view = false;
        if self.is_serving_or_accepting() {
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
        if let Some(old) = self.pending_incoming.take() {
            reject_pair_prompt(old);
        }
        while let Some(old) = self.queued_incoming.pop_front() {
            reject_pair_prompt(old);
        }
        self.incoming_prompt_fresh = false;
        self.accepting_until = None;
    }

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
            server.state.buffer.resize(value as usize * flow::MIB);
            server.state.fetch_buffer.resize(value as usize * flow::MIB);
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
        // Cancel any in-flight outgoing connect to the forgotten peer, and record `device_id`
        // on any manual-IP connect whose target ID isn't known yet so it cannot resurrect trust.
        let cancel_job = if let Some(job) = self.outgoing_connect.as_mut() {
            job.forgotten.insert(device_id.to_owned());
            job.target_device_id.as_deref() == Some(device_id)
                || job
                    .pair_state
                    .lock_ok()
                    .as_ref()
                    .is_some_and(|ps| ps.peer_device_id == device_id)
        } else {
            false
        };
        if cancel_job {
            self.cancel_outgoing_connect();
        }
        // Sever any active controller session or serving link with the forgotten peer so trust
        // revocation takes effect immediately (and next connect triggers fresh SAS re-pairing).
        if self.owned_sessions.contains(device_id) || get_active_session(device_id).is_some() {
            self.disconnect_controller(device_id);
        }
        if let Some(srv) = &self.server {
            srv.disconnect_controller_if(device_id);
            srv.notify_policy_changed();
        }
    }

    pub fn repair_peer(&mut self, device_id: &str, name: String, remote_addr: SocketAddr) {
        self.forget_trusted(device_id);
        self.start_connect(
            name,
            Some(device_id.to_owned()),
            Some(vec![remote_addr]),
            None,
        );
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
            Some(peer.device_id.clone()),
            Some(peer.addrs.clone()),
            expected_pubkey,
        );
    }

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
        self.start_connect(
            tp.name,
            Some(device_id.to_owned()),
            Some(addrs),
            Some(pubkey),
        );
        Ok(())
    }

    pub fn connect_manual(&mut self, raw: &str) -> Result<()> {
        ensure!(!raw.trim().is_empty(), "请输入目标设备 IP 地址");
        self.start_connect(raw.trim().to_owned(), None, None, None);
        Ok(())
    }

    pub fn cancel_outgoing_connect(&mut self) {
        if let Some(job) = self.outgoing_connect.take() {
            job.cancel.store(true, Relaxed);
            if let Some(sock) = job.cancel_sock.lock_ok().take() {
                let _ = sock.shutdown(std::net::Shutdown::Both);
            }
            self.last_notice = "已取消联机请求".into();
        }
    }

    fn start_connect(
        &mut self,
        label: String,
        target_device_id: Option<String>,
        addrs: Option<Vec<SocketAddr>>,
        expected_pubkey: Option<[u8; 32]>,
    ) {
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
        let host = self.host.clone();
        let pair_state = Arc::new(Mutex::new(None));
        let pair_state_bg = pair_state.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = cancel.clone();
        let cancel_sock: Arc<Mutex<Option<std::net::TcpStream>>> = Arc::new(Mutex::new(None));
        let cancel_sock_bg = cancel_sock.clone();
        let (tx, rx) = crossbeam_channel::bounded(1);

        self.last_error.clear();
        self.last_notice.clear();
        self.unseen_connect_error = None;
        self.outgoing_connect = Some(OutgoingConnectJob {
            target_label: label.clone(),
            target_device_id,
            pair_state,
            result_rx: rx,
            cancel,
            cancel_sock,
            forgotten: HashSet::new(),
        });

        std::thread::Builder::new()
            .name("peer-connect".into())
            .spawn(move || {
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
                    host,
                    move |state| {
                        *pair_state_bg.lock_ok() = Some(state);
                    },
                );
                if let Err(crossbeam_channel::SendError(Ok(sess))) = tx.send(res) {
                    sess.disconnect();
                }
            })
            .ok();
    }

    pub fn answer_incoming(&mut self, reply: UserPairReply) {
        if let Some(prompt) = self.pending_incoming.take() {
            self.incoming_prompt_fresh = false;
            if prompt.expired.load(Relaxed) {
                return;
            }
            if reply.accepted {
                self.discovery = None;
                self.accepting_until = Some(Instant::now() + Duration::from_secs(2));
            }
            let _ = prompt.respond.send(reply);
        }
    }

    pub fn poll(&mut self) -> Option<Arc<PeerSession>> {
        if self.is_serving()
            || self
                .accepting_until
                .is_some_and(|deadline| Instant::now() >= deadline)
        {
            self.accepting_until = None;
        }
        if let Some(p) = &self.pending_incoming
            && is_prompt_stale(p)
        {
            self.pending_incoming = None;
            self.incoming_prompt_fresh = false;
        }

        // Always drain `pair_rx` even when `pending_incoming.is_some()` so a newer retry from the
        // same peer immediately supersedes a stale prompt and cannot fill the bounded channel.
        self.queued_incoming.retain(|p| !is_prompt_stale(p));
        if let Some(rx) = &self.pair_rx {
            while let Ok(prompt) = rx.try_recv() {
                if is_prompt_stale(&prompt) {
                    continue;
                }
                if let Some(pos) = self
                    .queued_incoming
                    .iter()
                    .position(|q| q.peer_device_id == prompt.peer_device_id)
                    && let Some(old) = self.queued_incoming.remove(pos)
                {
                    reject_pair_prompt(old);
                }
                if self.queued_incoming.len() >= 8 {
                    reject_pair_prompt(prompt);
                } else {
                    self.queued_incoming.push_back(prompt);
                }
            }
        }

        if let Some(cur_serving_id) = self
            .server
            .as_ref()
            .and_then(PeerServerHandle::serving_device_id)
        {
            if let Some(prompt) = self.pending_incoming.take() {
                if !cur_serving_id.is_empty() && prompt.peer_device_id == cur_serving_id {
                    self.pending_incoming = Some(prompt);
                } else {
                    self.incoming_prompt_fresh = false;
                    reject_pair_prompt(prompt);
                }
            }
            let mut same_peer_repair: Option<IncomingPairPrompt> = None;
            while let Some(prompt) = self.queued_incoming.pop_front() {
                // Allow the currently serving peer (same mTLS-authenticated device_id) to
                // re-pair seamlessly, superseding any older pending prompt from that peer.
                if !cur_serving_id.is_empty() && prompt.peer_device_id == cur_serving_id {
                    if let Some(old) = same_peer_repair.replace(prompt) {
                        reject_pair_prompt(old);
                    }
                } else {
                    reject_pair_prompt(prompt);
                }
            }
            if let Some(prompt) = same_peer_repair {
                if let Some(old) = self.pending_incoming.take() {
                    reject_pair_prompt(old);
                }
                if let Some(srv) = &self.server {
                    srv.disconnect_controller_if(&cur_serving_id);
                }
                self.pending_incoming = Some(prompt);
                self.incoming_prompt_fresh = true;
            }
        } else if let Some(cur_id) = self
            .pending_incoming
            .as_ref()
            .map(|p| p.peer_device_id.clone())
        {
            if let Some(pos) = self
                .queued_incoming
                .iter()
                .position(|q| q.peer_device_id == cur_id)
                && let Some(newer) = self.queued_incoming.remove(pos)
            {
                if let Some(old) = self.pending_incoming.take() {
                    reject_pair_prompt(old);
                }
                self.pending_incoming = Some(newer);
                self.incoming_prompt_fresh = true;
            }
        } else if let Some(prompt) = self.queued_incoming.pop_front() {
            self.pending_incoming = Some(prompt);
            self.incoming_prompt_fresh = true;
        }

        if self.is_serving_or_accepting() {
            if self.discovery.is_some() {
                self.discovery = None;
            }
        } else if !self.in_peer_view {
            if self.server.is_some() && self.pending_incoming.is_none() {
                self.stop_discovery_and_listener();
            }
        } else if let Some(port) = self.server.as_ref().map(|s| s.listen_addr.port())
            && self.discovery.is_none()
            && let Ok(identity) = self.ensure_identity()
        {
            let adv = LocalAdvertisement {
                device_id: identity.device_id,
                device_name: self.store_snapshot().device_name,
                os: PeerOs::current(),
                form: DeviceForm::current(),
                tcp_port: port,
            };
            self.discovery = Some(DiscoveryHandle::start(adv));
        }

        if let Some(job) = &self.outgoing_connect {
            match job.result_rx.try_recv() {
                Ok(Ok(session)) => {
                    let was_forgotten = job.forgotten.contains(&session.device_id);
                    self.outgoing_connect = None;
                    if was_forgotten {
                        session.disconnect();
                        return None;
                    }
                    {
                        let mut s = self.store.write().unwrap_or_else(|e| e.into_inner());
                        s.trust_peer_with_form(
                            session.device_id.clone(),
                            &session.pubkey,
                            session.device_name.clone(),
                            session.os,
                            session.form,
                            Some(session.remote_addr.to_string()),
                        );
                        let _ = s.save(&self.data_dir);
                    }
                    self.owned_sessions.insert(session.device_id.clone());
                    register_session(session.clone());
                    if !self.is_serving_or_accepting() && !self.keep_listening_while_connected {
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

        prune_dead_sessions(&mut self.owned_sessions);
        if self.in_peer_view
            && self.server.is_none()
            && !self.is_serving()
            && !self.has_controller()
            && self.outgoing_connect.is_none()
            && self
                .last_restart_attempt
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(3))
        {
            self.last_restart_attempt = Some(Instant::now());
            self.enter_peer_view();
        }
        None
    }
}

fn reject_pair_prompt(prompt: IncomingPairPrompt) {
    prompt.expired.store(true, Relaxed);
    let _ = prompt.respond.send(UserPairReply {
        accepted: false,
        remember_trust: false,
        read_only: true,
        access_scope: AccessScope::FullAccess,
    });
}

fn is_prompt_stale(p: &IncomingPairPrompt) -> bool {
    p.expired.load(Relaxed) || p.created.elapsed() > Duration::from_secs(62)
}

impl Drop for PeerManager {
    fn drop(&mut self) {
        self.disconnect_all();
    }
}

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

pub fn format_peer_uri(device_id: &str, remote_wire_path: &str) -> String {
    let path = if remote_wire_path.starts_with('/') {
        remote_wire_path.to_owned()
    } else {
        format!("/{remote_wire_path}")
    };
    format!("peer://{device_id}{path}")
}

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

#[cfg(test)]
mod tests {
    use super::*;
    use sfs_protocol::identity::SasCode;

    fn make_prompt(
        peer_id: &str,
        sas_num: &str,
    ) -> (
        IncomingPairPrompt,
        Arc<AtomicBool>,
        crossbeam_channel::Receiver<UserPairReply>,
    ) {
        let (tx, rx) = crossbeam_channel::bounded(1);
        let expired = Arc::new(AtomicBool::new(false));
        let prompt = IncomingPairPrompt {
            peer_device_id: peer_id.to_owned(),
            peer_pubkey: [1u8; 32],
            peer_name: "Phone".into(),
            peer_os: PeerOs::Android,
            peer_form: DeviceForm::Phone,
            remote_addr: "127.0.0.1:45000".parse().unwrap(),
            sas: SasCode {
                digits: sas_num.to_owned(),
                colors: [0, 1, 2],
            },
            created: Instant::now(),
            expired: expired.clone(),
            respond: tx,
        };
        (prompt, expired, rx)
    }

    #[test]
    fn poll_replaces_stale_pending_prompt_from_same_peer() {
        let tmp = tempfile::tempdir().unwrap();
        let mut mgr = PeerManager::new(tmp.path().to_path_buf());
        let (tx, rx) = crossbeam_channel::bounded(4);
        mgr.pair_rx = Some(rx);

        let (p1, exp1, resp1) = make_prompt("peer-alpha", "111111");
        tx.send(p1).unwrap();
        mgr.poll();
        assert_eq!(mgr.pending_incoming.as_ref().unwrap().sas.digits, "111111");
        mgr.incoming_prompt_fresh = false;

        // A second peer prompt queues cleanly while peer-alpha is pending, and a newer
        // peer-alpha prompt supersedes the stale pending prompt immediately.
        let (p_other, exp_other, _resp_other) = make_prompt("peer-beta", "999999");
        let (p2, exp2, _resp2) = make_prompt("peer-alpha", "222222");
        tx.send(p_other).unwrap();
        tx.send(p2).unwrap();
        mgr.poll();

        assert!(exp1.load(Relaxed), "stale prompt must be marked expired");
        let old_reply = resp1
            .try_recv()
            .expect("stale prompt must receive rejection");
        assert!(!old_reply.accepted);
        assert!(!exp2.load(Relaxed));
        assert!(!exp_other.load(Relaxed));
        assert_eq!(mgr.pending_incoming.as_ref().unwrap().sas.digits, "222222");
        assert!(mgr.incoming_prompt_fresh);
    }
}
