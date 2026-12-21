//! Controlled-peer (serving) mTLS 1.3 TCP listener and RPC / Data Lane server.
//! Runs ONLY while active in the Peer UI (or while serving an authorized controller).
//! Automatically stops and releases all OS locks & temp files on disconnect or drop.
use super::fs_ops::{self, DELTA_BLOCK_SIZE, DELTA_MIN_FILE_SIZE, SecurityPolicy};
use super::identity::{AccessScope, LocalIdentity, PeerOs, PeerStore, SasCode};
use super::lz4;
use super::protocol::*;
use super::transport::{self, PeerStream};
use crate::safety::MutexExt;
use anyhow::{Context, Result, bail, ensure};
use rayon::prelude::*;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use twox_hash::XxHash3_128;

/// Live status displayed on the Controlled Peer (被控端) status card.
#[derive(Clone, Debug, Default)]
pub struct ServerLiveStatus {
    pub serving: bool,
    pub controller_device_id: String,
    pub controller_name: String,
    pub controller_os: PeerOs,
    pub controller_addr: String,
    pub current_activity: String,
    pub items_processed: u64,
    pub bytes_sent: u64,
    pub bytes_recv: u64,
    pub active_lanes: u32,
}

/// Incoming pairing request sent to UI for user confirmation.
#[allow(dead_code)]
pub struct IncomingPairPrompt {
    pub peer_device_id: String,
    pub peer_pubkey: [u8; 32],
    pub peer_name: String,
    pub peer_os: PeerOs,
    pub remote_addr: SocketAddr,
    pub sas: SasCode,
    pub created: Instant,
    pub expired: Arc<AtomicBool>,
    pub respond: crossbeam_channel::Sender<UserPairReply>,
}

#[derive(Clone, Debug)]
pub struct UserPairReply {
    pub accepted: bool,
    pub remember_trust: bool,
    pub read_only: bool,
    pub access_scope: AccessScope,
}

struct ActiveController {
    device_id: String,
    pubkey: [u8; 32],
    session_token: String,
    cancel: Arc<AtomicBool>,
    next_sock_id: AtomicU64,
    sockets: Mutex<HashMap<u64, TcpStream>>,
    resumable: Mutex<HashMap<String, StagedResume>>,
}

struct StagedResume {
    temp_path: PathBuf,
    target_path: PathBuf,
    created: Instant,
    size: u64,
    expected_total_size: u64,
}

pub struct ServerConfigState {
    pub store: Arc<RwLock<PeerStore>>,
    pub data_dir: PathBuf,
    pub status: Mutex<ServerLiveStatus>,
    pub bytes_sent: AtomicU64,
    pub bytes_recv: AtomicU64,
    pub items_processed: AtomicU64,
    pub policy_generation: AtomicU64,
}

impl ServerConfigState {
    pub fn security_policy(&self) -> SecurityPolicy {
        let s = self.store.read().unwrap_or_else(|e| e.into_inner());
        SecurityPolicy {
            data_dir: self.data_dir.clone(),
            access_scope: s.access_scope.clone(),
            read_only: s.read_only,
        }
    }

    pub fn set_activity(&self, text: impl Into<String>) {
        self.status.lock_ok().current_activity = text.into();
    }

    pub fn snapshot_status(&self) -> ServerLiveStatus {
        let mut s = self.status.lock_ok().clone();
        s.bytes_sent = self.bytes_sent.load(Relaxed);
        s.bytes_recv = self.bytes_recv.load(Relaxed);
        s.items_processed = self.items_processed.load(Relaxed);
        s
    }
}

/// Running TCP listener for Peer connections. Dropping stops accepting and disconnects active peer.
pub struct PeerServerHandle {
    pub listen_addr: SocketAddr,
    stop_accept: Arc<AtomicBool>,
    active_controller: Arc<Mutex<Option<Arc<ActiveController>>>>,
    pub state: Arc<ServerConfigState>,
    accept_thread: Option<JoinHandle<()>>,
}

impl PeerServerHandle {
    pub fn start(
        bind_port: u16,
        identity: LocalIdentity,
        store: Arc<RwLock<PeerStore>>,
        data_dir: PathBuf,
        pair_tx: crossbeam_channel::Sender<IncomingPairPrompt>,
        on_serving_changed: Arc<dyn Fn(bool) + Send + Sync>,
    ) -> Result<Self> {
        let listener = TcpListener::bind(("0.0.0.0", bind_port))
            .or_else(|_| TcpListener::bind(("0.0.0.0", 0)))
            .context("无法绑定联机监听端口")?;
        listener.set_nonblocking(true)?;
        let listen_addr = listener.local_addr()?;

        let tls_cfg = transport::build_server_config(&identity)?;
        let stop_accept = Arc::new(AtomicBool::new(false));
        let active_controller: Arc<Mutex<Option<Arc<ActiveController>>>> =
            Arc::new(Mutex::new(None));
        let state = Arc::new(ServerConfigState {
            store,
            data_dir,
            status: Mutex::new(ServerLiveStatus::default()),
            bytes_sent: AtomicU64::new(0),
            bytes_recv: AtomicU64::new(0),
            items_processed: AtomicU64::new(0),
            policy_generation: AtomicU64::new(0),
        });

        let stop_bg = stop_accept.clone();
        let active_bg = active_controller.clone();
        let state_bg = state.clone();
        let accept_thread = std::thread::Builder::new()
            .name("peer-accept".into())
            .spawn(move || {
                accept_loop(
                    listener,
                    identity,
                    tls_cfg,
                    stop_bg,
                    active_bg,
                    state_bg,
                    pair_tx,
                    on_serving_changed,
                );
            })?;

        Ok(Self {
            listen_addr,
            stop_accept,
            active_controller,
            state,
            accept_thread: Some(accept_thread),
        })
    }

    pub fn is_serving(&self) -> bool {
        self.active_controller.lock_ok().is_some()
    }

    pub fn notify_policy_changed(&self) {
        self.state.policy_generation.fetch_add(1, Relaxed);
    }

    #[cfg(test)]
    pub fn update_policy(&self, read_only: bool, access_scope: AccessScope) {
        {
            let mut s = self.state.store.write().unwrap_or_else(|e| e.into_inner());
            s.read_only = read_only;
            s.access_scope = access_scope;
            let _ = s.save(&self.state.data_dir);
        }
        self.notify_policy_changed();
    }

    /// Immediately disconnect any connected controller, wake blocked sockets, cancel ops, and release locks.
    pub fn disconnect_controller(&self) {
        if let Some(ctrl) = self.active_controller.lock_ok().take() {
            ctrl.cancel.store(true, Relaxed);
            for (_, sock) in ctrl.sockets.lock_ok().drain() {
                let _ = sock.shutdown(std::net::Shutdown::Both);
            }
            cleanup_resumables(&ctrl);
        }
        *self.state.status.lock_ok() = ServerLiveStatus::default();
    }

    /// Stop listening for new connections while optionally keeping nothing active.
    pub fn stop_all(&mut self) {
        self.stop_accept.store(true, Relaxed);
        self.disconnect_controller();
        if let Some(h) = self.accept_thread.take() {
            let _ = h.join();
        }
    }
}

impl Drop for PeerServerHandle {
    fn drop(&mut self) {
        self.stop_all();
    }
}

fn cleanup_resumables(ctrl: &ActiveController) {
    let mut map = ctrl.resumable.lock_ok();
    for (_, staged) in map.drain() {
        let _ = fs::remove_file(&staged.temp_path);
    }
}

#[allow(clippy::too_many_arguments)]
fn accept_loop(
    listener: TcpListener,
    identity: LocalIdentity,
    tls_cfg: Arc<rustls::ServerConfig>,
    stop: Arc<AtomicBool>,
    active_controller: Arc<Mutex<Option<Arc<ActiveController>>>>,
    state: Arc<ServerConfigState>,
    pair_tx: crossbeam_channel::Sender<IncomingPairPrompt>,
    on_serving_changed: Arc<dyn Fn(bool) + Send + Sync>,
) {
    const MAX_CONCURRENT_CONNS: u32 = 32;
    let live_conns = Arc::new(AtomicU32::new(0));
    while !stop.load(Relaxed) {
        match listener.accept() {
            Ok((sock, _)) => {
                if live_conns.load(Relaxed) >= MAX_CONCURRENT_CONNS {
                    drop(sock);
                    continue;
                }
                let _ = sock.set_nonblocking(false);
                live_conns.fetch_add(1, Relaxed);
                let live_bg = live_conns.clone();
                let id = identity.clone();
                let cfg = tls_cfg.clone();
                let active = active_controller.clone();
                let st = state.clone();
                let ptx = pair_tx.clone();
                let cb = on_serving_changed.clone();
                if std::thread::Builder::new()
                    .name("peer-conn".into())
                    .spawn(move || {
                        struct ConnGuard(Arc<AtomicU32>);
                        impl Drop for ConnGuard {
                            fn drop(&mut self) {
                                self.0.fetch_sub(1, Relaxed);
                            }
                        }
                        let _g = ConnGuard(live_bg);
                        handle_incoming_socket(sock, id, cfg, active, st, ptx, cb);
                    })
                    .is_err()
                {
                    live_conns.fetch_sub(1, Relaxed);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(40));
            }
            Err(_) => {
                std::thread::sleep(Duration::from_millis(80));
            }
        }
    }
}

fn generate_session_token() -> String {
    let mut raw = [0u8; 24];
    let _ = getrandom::fill(&mut raw);
    let mut out = String::with_capacity(48);
    for b in raw {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn handle_incoming_socket(
    sock: TcpStream,
    identity: LocalIdentity,
    tls_cfg: Arc<rustls::ServerConfig>,
    active_controller: Arc<Mutex<Option<Arc<ActiveController>>>>,
    state: Arc<ServerConfigState>,
    pair_tx: crossbeam_channel::Sender<IncomingPairPrompt>,
    on_serving_changed: Arc<dyn Fn(bool) + Send + Sync>,
) {
    let Ok(mut hs) =
        transport::handshake_server(sock, &identity, tls_cfg, false, Duration::from_secs(15))
    else {
        return;
    };

    let Ok(first) = read_frame(&mut hs.stream) else {
        return;
    };

    match first.msg_type {
        MsgType::DataAuth => {
            handle_data_lane(hs.stream, hs.peer_pubkey, first, active_controller, state);
        }
        MsgType::Hello => {
            handle_control_session(
                hs.stream,
                hs.peer_pubkey,
                hs.peer_device_id,
                hs.sas,
                hs.remote_addr,
                first,
                identity,
                active_controller,
                state,
                pair_tx,
                on_serving_changed,
            );
        }
        _ => {
            let err = Frame::error(
                MsgType::HelloAck,
                first.stream_id,
                "ERR_PROTOCOL",
                "无效的首包消息类型",
            );
            let _ = write_frame(&mut hs.stream, &err, false);
        }
    }
}

struct HeldPeerLock {
    path: PathBuf,
    guard: Option<crate::lock::Exclusive>,
}

impl Drop for HeldPeerLock {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            // On Unix, unlink BEFORE releasing flock so another writer cannot lock the same
            // inode and then have its active lock file unlinked underneath it.
            let _ = fs::remove_file(&self.path);
            if let Some(parent) = self.path.parent()
                && parent.file_name().is_some_and(|n| n == ".shadowfilesync")
            {
                let _ = fs::remove_dir(parent);
            }
            drop(self.guard.take());
        }
        #[cfg(not(unix))]
        {
            // On Windows, release the OS handle BEFORE removing the file.
            drop(self.guard.take());
            let _ = fs::remove_file(&self.path);
            if let Some(parent) = self.path.parent()
                && parent.file_name().is_some_and(|n| n == ".shadowfilesync")
            {
                let _ = fs::remove_dir(parent);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_control_session(
    mut stream: PeerStream,
    peer_pubkey: [u8; 32],
    peer_device_id: String,
    sas: SasCode,
    remote_addr: SocketAddr,
    hello_frame: Frame,
    identity: LocalIdentity,
    active_controller: Arc<Mutex<Option<Arc<ActiveController>>>>,
    state: Arc<ServerConfigState>,
    pair_tx: crossbeam_channel::Sender<IncomingPairPrompt>,
    on_serving_changed: Arc<dyn Fn(bool) + Send + Sync>,
) {
    let Ok(hello) = hello_frame.decode_json::<HelloMsg>() else {
        return;
    };
    if hello.protocol_version != PROTOCOL_VERSION {
        let _ = write_frame(
            &mut stream,
            &Frame::error(
                MsgType::HelloAck,
                hello_frame.stream_id,
                "ERR_VERSION",
                format!(
                    "协议版本不兼容（本机 v{PROTOCOL_VERSION}，对端 v{}）",
                    hello.protocol_version
                ),
            ),
            false,
        );
        return;
    }

    // Reject if already actively serving another controller
    {
        let guard = active_controller.lock_ok();
        if let Some(cur) = guard.as_ref()
            && cur.device_id != peer_device_id
        {
            let _ = write_frame(
                &mut stream,
                &Frame::error(
                    MsgType::HelloAck,
                    hello_frame.stream_id,
                    "ERR_BUSY",
                    "远程设备正在与另一台设备联机中",
                ),
                false,
            );
            return;
        }
    }

    let last_policy_gen = state.policy_generation.load(Relaxed);
    let (my_name, is_trusted_auto, read_only, restricted) = {
        let s = state.store.read().unwrap_or_else(|e| e.into_inner());
        // Auto-authorize only when BOTH sides mutually trust each other (prevents asymmetric
        // trust deadlocks and ensures unpinned clients always go through SAS pairing).
        let trusted = hello.client_trusts_peer
            && s.auto_accept_trusted
            && s.is_trusted(&peer_device_id, &peer_pubkey);
        (
            s.device_name.clone(),
            trusted,
            s.read_only,
            matches!(s.access_scope, AccessScope::RestrictedRoots { .. }),
        )
    };

    let session_token = if is_trusted_auto {
        generate_session_token()
    } else {
        String::new()
    };

    let ack = HelloAckMsg {
        protocol_version: PROTOCOL_VERSION,
        capabilities: ALL_CAPABILITIES,
        device_id: identity.device_id.clone(),
        device_name: my_name,
        os: PeerOs::current(),
        app_version: env!("CARGO_PKG_VERSION").to_owned(),
        authorized: is_trusted_auto,
        read_only,
        restricted,
        session_token: session_token.clone(),
    };
    if let Ok(f) = Frame::json(MsgType::HelloAck, hello_frame.stream_id, &ack) {
        if write_frame(&mut stream, &f, false).is_err() {
            return;
        }
    } else {
        return;
    }

    let dialback_port = if hello.listen_port != 0 {
        hello.listen_port
    } else {
        super::discovery::DEFAULT_TCP_PORT
    };
    let dialback_addr = SocketAddr::new(remote_addr.ip(), dialback_port).to_string();

    let final_token = if is_trusted_auto {
        // Refresh last_seen / name in store
        {
            let mut s = state.store.write().unwrap_or_else(|e| e.into_inner());
            s.trust_peer(
                peer_device_id.clone(),
                &peer_pubkey,
                hello.device_name.clone(),
                hello.os,
                Some(dialback_addr.clone()),
            );
            let _ = s.save(&state.data_dir);
        }
        session_token
    } else {
        // Wait for PairRequest and prompt local user
        let _ = stream.set_read_timeout(Some(Duration::from_secs(65)));
        let Ok(req_frame) = read_frame(&mut stream) else {
            return;
        };
        if req_frame.msg_type != MsgType::PairRequest {
            return;
        }
        let Ok(pair_req) = req_frame.decode_json::<PairRequestMsg>() else {
            return;
        };
        let (resp_tx, resp_rx) = crossbeam_channel::bounded(1);
        let expired = Arc::new(AtomicBool::new(false));
        let prompt = IncomingPairPrompt {
            peer_device_id: peer_device_id.clone(),
            peer_pubkey,
            peer_name: pair_req.device_name.clone(),
            peer_os: pair_req.os,
            remote_addr,
            sas,
            created: Instant::now(),
            expired: expired.clone(),
            respond: resp_tx,
        };
        if pair_tx.send(prompt).is_err() {
            let _ = write_frame(
                &mut stream,
                &Frame::json(
                    MsgType::PairDecision,
                    req_frame.stream_id,
                    &PairDecisionMsg {
                        accepted: false,
                        read_only: false,
                        restricted: false,
                        session_token: String::new(),
                        reason: "远程设备当前未处于可配对状态".into(),
                    },
                )
                .unwrap(),
                false,
            );
            return;
        }

        let decision = match resp_rx.recv_timeout(Duration::from_secs(60)) {
            Ok(d) => d,
            Err(_) => {
                expired.store(true, Relaxed);
                UserPairReply {
                    accepted: false,
                    remember_trust: false,
                    read_only: false,
                    access_scope: AccessScope::FullAccess,
                }
            }
        };

        if !decision.accepted {
            let dec_msg = PairDecisionMsg {
                accepted: false,
                read_only: false,
                restricted: false,
                session_token: String::new(),
                reason: "对端已拒绝联机请求或确认超时".into(),
            };
            if let Ok(f) = Frame::json(MsgType::PairDecision, req_frame.stream_id, &dec_msg) {
                let _ = write_frame(&mut stream, &f, false);
            }
            return;
        }

        // Re-check busy under mutex before granting session (prevents concurrent pairing TOCTOU)
        {
            let guard = active_controller.lock_ok();
            if let Some(cur) = guard.as_ref()
                && cur.device_id != peer_device_id
            {
                let dec_msg = PairDecisionMsg {
                    accepted: false,
                    read_only: false,
                    restricted: false,
                    session_token: String::new(),
                    reason: "远程设备已与另一台设备建立联机".into(),
                };
                if let Ok(f) = Frame::json(MsgType::PairDecision, req_frame.stream_id, &dec_msg) {
                    let _ = write_frame(&mut stream, &f, false);
                }
                return;
            }
        }

        let tok = generate_session_token();
        {
            let mut s = state.store.write().unwrap_or_else(|e| e.into_inner());
            s.read_only = decision.read_only;
            s.access_scope = decision.access_scope.clone();
            if decision.remember_trust {
                s.trust_peer(
                    peer_device_id.clone(),
                    &peer_pubkey,
                    pair_req.device_name.clone(),
                    pair_req.os,
                    Some(dialback_addr),
                );
            }
            let _ = s.save(&state.data_dir);
        }
        let dec_msg = PairDecisionMsg {
            accepted: true,
            read_only: decision.read_only,
            restricted: matches!(decision.access_scope, AccessScope::RestrictedRoots { .. }),
            session_token: tok.clone(),
            reason: String::new(),
        };
        if let Ok(f) = Frame::json(MsgType::PairDecision, req_frame.stream_id, &dec_msg) {
            if write_frame(&mut stream, &f, false).is_err() {
                return;
            }
        } else {
            return;
        }
        tok
    };

    // Register active controller session atomically (re-checking busy!)
    let cancel = Arc::new(AtomicBool::new(false));
    let mut initial_socks = HashMap::new();
    if let Ok(s) = stream.try_clone_socket() {
        initial_socks.insert(0, s);
    }
    let ctrl = Arc::new(ActiveController {
        device_id: peer_device_id.clone(),
        pubkey: peer_pubkey,
        session_token: final_token,
        cancel: cancel.clone(),
        next_sock_id: AtomicU64::new(1),
        sockets: Mutex::new(initial_socks),
        resumable: Mutex::new(HashMap::new()),
    });
    {
        let mut slot = active_controller.lock_ok();
        if let Some(prev) = slot.as_ref()
            && prev.device_id != peer_device_id
        {
            let _ = write_frame(
                &mut stream,
                &Frame {
                    msg_type: MsgType::Disconnect,
                    flags: FLAG_EOS,
                    stream_id: 0,
                    payload: Vec::new(),
                },
                false,
            );
            stream.shutdown();
            return;
        }
        if let Some(prev) = slot.replace(ctrl.clone()) {
            prev.cancel.store(true, Relaxed);
            for (_, s) in prev.sockets.lock_ok().drain() {
                let _ = s.shutdown(std::net::Shutdown::Both);
            }
            cleanup_resumables(&prev);
        }
    }
    state.bytes_sent.store(0, Relaxed);
    state.bytes_recv.store(0, Relaxed);
    state.items_processed.store(0, Relaxed);
    {
        let mut st = state.status.lock_ok();
        st.serving = true;
        st.controller_device_id = peer_device_id.clone();
        st.controller_name = hello.device_name.clone();
        st.controller_os = hello.os;
        st.controller_addr = remote_addr.ip().to_string();
        st.current_activity = "已连接，等待主控端操作".into();
    }
    on_serving_changed(true);

    // Run control RPC loop (start from `last_policy_gen` captured BEFORE HelloAck so updates
    // triggered right after handshake are never missed).
    let mut held_locks: HashMap<u64, HeldPeerLock> = HashMap::new();
    let mut next_lock_id: u64 = 1;
    let mut last_policy_gen = last_policy_gen;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));

    while !cancel.load(Relaxed) {
        // Push policy update notification if local user toggled ReadOnly / AccessScope
        let cur_gen = state.policy_generation.load(Relaxed);
        if cur_gen != last_policy_gen {
            last_policy_gen = cur_gen;
            let p = state.security_policy();
            let ev = StatusEventMsg {
                read_only: p.read_only,
                access_scope: p.access_scope,
                message: if p.read_only {
                    "远程设备已切换为只读模式".into()
                } else {
                    "远程设备已更新访问权限".into()
                },
            };
            if let Ok(f) = Frame::json(MsgType::StatusEvent, 0, &ev)
                && write_frame(&mut stream, &f, false).is_err()
            {
                break;
            }
        }

        let frame = match read_frame_poll(
            &mut stream,
            Duration::from_millis(250),
            Duration::from_secs(30),
        ) {
            Ok(Some(f)) => f,
            Ok(None) => continue,
            Err(_) => break,
        };

        if frame.msg_type == MsgType::Disconnect {
            break;
        }
        if frame.msg_type == MsgType::Cancel {
            // Cancel signal applies to ongoing streamed op if any
            continue;
        }

        if let Err(_e) = dispatch_control_rpc(
            &mut stream,
            frame,
            &state,
            &cancel,
            &mut held_locks,
            &mut next_lock_id,
        ) {
            break;
        }
    }

    // Cleanup on exit: notify peer if server-initiated, then cancel and shut down all data lanes
    if cancel.load(Relaxed) {
        let _ = write_frame(
            &mut stream,
            &Frame {
                msg_type: MsgType::Disconnect,
                flags: FLAG_EOS,
                stream_id: 0,
                payload: Vec::new(),
            },
            false,
        );
    }
    ctrl.cancel.store(true, Relaxed);
    // Send clean TLS close_notify on control stream BEFORE shutting down cloned sockets.
    stream.shutdown();
    for (_, sock) in ctrl.sockets.lock_ok().drain() {
        let _ = sock.shutdown(std::net::Shutdown::Both);
    }
    drop(held_locks);
    cleanup_resumables(&ctrl);
    {
        let mut slot = active_controller.lock_ok();
        if slot.as_ref().is_some_and(|c| Arc::ptr_eq(c, &ctrl)) {
            *slot = None;
            *state.status.lock_ok() = ServerLiveStatus::default();
            on_serving_changed(false);
        }
    }
}

fn dispatch_control_rpc(
    stream: &mut PeerStream,
    frame: Frame,
    state: &ServerConfigState,
    session_cancel: &Arc<AtomicBool>,
    held_locks: &mut HashMap<u64, HeldPeerLock>,
    next_lock_id: &mut u64,
) -> Result<()> {
    let policy = state.security_policy();
    let sid = frame.stream_id;

    match frame.msg_type {
        MsgType::Ping => {
            write_frame(
                stream,
                &Frame {
                    msg_type: MsgType::Pong,
                    flags: FLAG_EOS,
                    stream_id: sid,
                    payload: frame.payload,
                },
                false,
            )?;
        }
        MsgType::GetRoots => {
            state.set_activity("正在浏览目录列表");
            let dev_name = state
                .store
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .device_name
                .clone();
            let resp = fs_ops::collect_roots(&policy, &dev_name);
            write_frame(
                stream,
                &Frame::json(MsgType::GetRootsResp, sid, &resp)?,
                true,
            )?;
        }
        MsgType::ListDir => {
            let req: ListDirReq = frame.decode_json()?;
            state.set_activity(format!("正在浏览 {}", req.path));
            match fs_ops::list_directory(&policy, &req) {
                Ok(resp) => {
                    write_frame(
                        stream,
                        &Frame::json(MsgType::ListDirResp, sid, &resp)?,
                        true,
                    )?;
                }
                Err(e) => {
                    write_frame(
                        stream,
                        &Frame::error(MsgType::ListDirResp, sid, "ERR_LIST", format!("{e:#}")),
                        false,
                    )?;
                }
            }
        }
        MsgType::Mkdir => {
            let req: MkdirReq = frame.decode_json()?;
            state.set_activity(format!("正在创建目录 {}", req.name));
            match fs_ops::create_directory(&policy, &req) {
                Ok(resp) => {
                    write_frame(stream, &Frame::json(MsgType::MkdirResp, sid, &resp)?, false)?;
                }
                Err(e) => {
                    write_frame(
                        stream,
                        &Frame::error(MsgType::MkdirResp, sid, "ERR_MKDIR", format!("{e:#}")),
                        false,
                    )?;
                }
            }
        }
        MsgType::ProbeRoot => {
            let req: ProbeRootReq = frame.decode_json()?;
            match fs_ops::probe_root(&policy, &req) {
                Ok(resp) => {
                    write_frame(
                        stream,
                        &Frame::json(MsgType::ProbeRootResp, sid, &resp)?,
                        false,
                    )?;
                }
                Err(e) => {
                    write_frame(
                        stream,
                        &Frame::error(MsgType::ProbeRootResp, sid, "ERR_PROBE", format!("{e:#}")),
                        false,
                    )?;
                }
            }
        }
        MsgType::StatPath => {
            let req: StatPathReq = frame.decode_json()?;
            match fs_ops::stat_path(&policy, &req) {
                Ok(resp) => {
                    write_frame(
                        stream,
                        &Frame::json(MsgType::StatPathResp, sid, &resp)?,
                        false,
                    )?;
                }
                Err(e) => {
                    write_frame(
                        stream,
                        &Frame::error(MsgType::StatPathResp, sid, "ERR_STAT", format!("{e:#}")),
                        false,
                    )?;
                }
            }
        }
        MsgType::ScanTree => {
            let req: ScanTreeReq = frame.decode_json()?;
            state.set_activity(format!("正在高速扫描 {}", req.root_path));
            let op_cancel = Arc::new(AtomicBool::new(false));
            let mut total_scanned = 0u64;
            let res = fs_ops::scan_tree_streaming(&policy, &req, &op_cancel, |batches| {
                if session_cancel.load(Relaxed) {
                    op_cancel.store(true, Relaxed);
                    bail!("会话已断开");
                }
                let n: u64 = batches.iter().map(|b| b.entries.len() as u64).sum();
                total_scanned += n;
                state.items_processed.fetch_add(n, Relaxed);
                state.set_activity(format!(
                    "正在扫描 {}（已扫描 {} 项）",
                    req.root_path, total_scanned
                ));
                let payload = encode_scan_chunk(&batches);
                write_frame(
                    stream,
                    &Frame {
                        msg_type: MsgType::ScanChunk,
                        flags: 0,
                        stream_id: sid,
                        payload,
                    },
                    true,
                )
            });
            match res {
                Ok(()) => {
                    write_frame(
                        stream,
                        &Frame {
                            msg_type: MsgType::ScanChunk,
                            flags: FLAG_EOS,
                            stream_id: sid,
                            payload: Vec::new(),
                        },
                        false,
                    )?;
                    state.set_activity("扫描完成，等待主控端操作");
                }
                Err(e) => {
                    write_frame(
                        stream,
                        &Frame::error(MsgType::ScanChunk, sid, "ERR_SCAN", format!("{e:#}")),
                        false,
                    )?;
                }
            }
        }
        MsgType::BatchHash => {
            let req: BatchHashReq = frame.decode_json()?;
            state.set_activity(format!("正在计算 {} 个文件的内容摘要", req.items.len()));
            let res = fs_ops::compute_batch_hashes(&policy, &req, session_cancel, |items| {
                state.items_processed.fetch_add(items.len() as u64, Relaxed);
                let payload = encode_hash_chunk(&items);
                write_frame(
                    stream,
                    &Frame {
                        msg_type: MsgType::HashChunk,
                        flags: 0,
                        stream_id: sid,
                        payload,
                    },
                    true,
                )
            });
            match res {
                Ok(()) => {
                    write_frame(
                        stream,
                        &Frame {
                            msg_type: MsgType::HashChunk,
                            flags: FLAG_EOS,
                            stream_id: sid,
                            payload: Vec::new(),
                        },
                        false,
                    )?;
                    state.set_activity("摘要计算完成，等待主控端操作");
                }
                Err(e) => {
                    write_frame(
                        stream,
                        &Frame::error(MsgType::HashChunk, sid, "ERR_HASH", format!("{e:#}")),
                        false,
                    )?;
                }
            }
        }
        MsgType::AcquireLock => {
            let req: AcquireLockReq = frame.decode_json()?;
            let res = (|| -> Result<u64> {
                policy.require_writable()?;
                let root = policy.authorize_root(&req.root_path, false)?;
                let (anc, _) = fs_ops::split_existing_ancestor(&root)?;
                // Coordinate with FreeFileSync directory locks
                for ffs_name in ["sync.ffs_lock", ".sync.ffs_lock"] {
                    let ffs_lock = anc.join(ffs_name);
                    ensure!(
                        fs::symlink_metadata(&ffs_lock).is_err(),
                        "远程目录发现 FreeFileSync 同步锁，请等待原任务完成：{}",
                        ffs_lock.display()
                    );
                }
                // Coordinate with local ShadowFileSync via the exact same `.shadowfilesync/writer.lock`
                let meta_dir = anc.join(".shadowfilesync");
                if let Ok(m) = fs::symlink_metadata(&meta_dir) {
                    ensure!(
                        m.is_dir() && !m.file_type().is_symlink(),
                        "远程目录的 .shadowfilesync 不是真实目录"
                    );
                } else {
                    fs::create_dir_all(&meta_dir)?;
                }
                let lock_file = meta_dir.join("writer.lock");
                let mut opts = File::options();
                opts.read(true).write(true).create(true).truncate(false);
                let handle = crate::safety::open_nofollow(&lock_file, &mut opts)
                    .with_context(|| format!("无法创建远程目录写入锁：{}", lock_file.display()))?;
                let guard = crate::lock::Exclusive::acquire(handle)
                    .with_context(|| format!("另一同步任务正在写入远程目录：{}", anc.display()))?;
                let id = *next_lock_id;
                *next_lock_id += 1;
                held_locks.insert(
                    id,
                    HeldPeerLock {
                        path: lock_file,
                        guard: Some(guard),
                    },
                );
                Ok(id)
            })();
            match res {
                Ok(lock_id) => {
                    write_frame(
                        stream,
                        &Frame::json(MsgType::AcquireLockResp, sid, &AcquireLockResp { lock_id })?,
                        false,
                    )?;
                }
                Err(e) => {
                    write_frame(
                        stream,
                        &Frame::error(MsgType::AcquireLockResp, sid, "ERR_LOCK", format!("{e:#}")),
                        false,
                    )?;
                }
            }
        }
        MsgType::ReleaseLock => {
            let req: ReleaseLockReq = frame.decode_json()?;
            held_locks.remove(&req.lock_id);
            write_frame(
                stream,
                &Frame {
                    msg_type: MsgType::Pong,
                    flags: FLAG_EOS,
                    stream_id: sid,
                    payload: Vec::new(),
                },
                false,
            )?;
        }
        MsgType::BatchValidate => {
            let req: BatchValidateReq = frame.decode_json()?;
            state.set_activity(format!("正在批量校验 {} 项文件状态", req.items.len()));
            match fs_ops::batch_validate(&policy, &req) {
                Ok(resp) => {
                    write_frame(
                        stream,
                        &Frame::json(MsgType::BatchValidateResp, sid, &resp)?,
                        true,
                    )?;
                }
                Err(e) => {
                    write_frame(
                        stream,
                        &Frame::error(
                            MsgType::BatchValidateResp,
                            sid,
                            "ERR_VALIDATE",
                            format!("{e:#}"),
                        ),
                        false,
                    )?;
                }
            }
        }
        MsgType::BatchMkdir => {
            let req: BatchMkdirReq = frame.decode_json()?;
            state.set_activity(format!("正在批量创建 {} 个目录", req.rel_dirs.len()));
            match fs_ops::batch_mkdir(&policy, &req) {
                Ok(outcomes) => {
                    write_frame(
                        stream,
                        &Frame {
                            msg_type: MsgType::BatchMkdirResp,
                            flags: FLAG_EOS,
                            stream_id: sid,
                            payload: encode_batch_ack(&outcomes),
                        },
                        true,
                    )?;
                }
                Err(e) => {
                    write_frame(
                        stream,
                        &Frame::error(MsgType::BatchMkdirResp, sid, "ERR_MKDIR", format!("{e:#}")),
                        false,
                    )?;
                }
            }
        }
        MsgType::BatchMove => {
            let req: BatchMoveReq = frame.decode_json()?;
            state.set_activity(format!("正在批量移动/重命名 {} 项", req.items.len()));
            match fs_ops::batch_move(&policy, &req) {
                Ok(outcomes) => {
                    write_frame(
                        stream,
                        &Frame {
                            msg_type: MsgType::BatchMoveResp,
                            flags: FLAG_EOS,
                            stream_id: sid,
                            payload: encode_batch_ack(&outcomes),
                        },
                        true,
                    )?;
                }
                Err(e) => {
                    write_frame(
                        stream,
                        &Frame::error(MsgType::BatchMoveResp, sid, "ERR_MOVE", format!("{e:#}")),
                        false,
                    )?;
                }
            }
        }
        MsgType::BatchDelete => {
            let req: BatchDeleteReq = frame.decode_json()?;
            state.set_activity(format!("正在批量清理 {} 项", req.items.len()));
            match fs_ops::batch_delete(&policy, &req) {
                Ok(outcomes) => {
                    write_frame(
                        stream,
                        &Frame {
                            msg_type: MsgType::BatchDeleteResp,
                            flags: FLAG_EOS,
                            stream_id: sid,
                            payload: encode_batch_ack(&outcomes),
                        },
                        true,
                    )?;
                }
                Err(e) => {
                    write_frame(
                        stream,
                        &Frame::error(
                            MsgType::BatchDeleteResp,
                            sid,
                            "ERR_DELETE",
                            format!("{e:#}"),
                        ),
                        false,
                    )?;
                }
            }
        }
        MsgType::FlushVolumes => {
            let req: FlushVolumesReq = frame.decode_json()?;
            state.set_activity("正在刷盘确认数据持久化");
            let resp = fs_ops::flush_volumes(&policy, &req);
            write_frame(
                stream,
                &Frame::json(MsgType::FlushVolumesResp, sid, &resp)?,
                false,
            )?;
            state.set_activity("同步完成，等待主控端操作");
        }
        _ => {
            write_frame(
                stream,
                &Frame::error(
                    frame.msg_type,
                    sid,
                    "ERR_UNSUPPORTED",
                    "控制通道不支持该消息",
                ),
                false,
            )?;
        }
    }
    Ok(())
}

// --- High-Throughput Data Lane Server ---

fn handle_data_lane(
    mut stream: PeerStream,
    peer_pubkey: [u8; 32],
    auth_frame: Frame,
    active_controller: Arc<Mutex<Option<Arc<ActiveController>>>>,
    state: Arc<ServerConfigState>,
) {
    let Ok(auth) = auth_frame.decode_json::<DataAuthMsg>() else {
        return;
    };
    let ctrl = {
        let guard = active_controller.lock_ok();
        guard
            .as_ref()
            .filter(|c| c.pubkey == peer_pubkey && c.session_token == auth.session_token)
            .cloned()
    };
    let Some(ctrl) = ctrl else {
        let _ = write_frame(
            &mut stream,
            &Frame::json(
                MsgType::DataAuthAck,
                auth_frame.stream_id,
                &DataAuthAckMsg {
                    ok: false,
                    message: "数据通道令牌无效或会话已结束".into(),
                },
            )
            .unwrap(),
            false,
        );
        return;
    };

    if write_frame(
        &mut stream,
        &Frame::json(
            MsgType::DataAuthAck,
            auth_frame.stream_id,
            &DataAuthAckMsg {
                ok: true,
                message: String::new(),
            },
        )
        .unwrap(),
        false,
    )
    .is_err()
    {
        return;
    }

    // Register lane socket keyed by unique ID so emergency disconnect wakes blocked reads
    // and exiting lanes cleanly remove their socket FD without leaking.
    let sock_id = ctrl.next_sock_id.fetch_add(1, Relaxed);
    if let Ok(s) = stream.try_clone_socket() {
        ctrl.sockets.lock_ok().insert(sock_id, s);
    }
    struct LaneGuard {
        ctrl: Arc<ActiveController>,
        active_controller: Arc<Mutex<Option<Arc<ActiveController>>>>,
        state: Arc<ServerConfigState>,
        sock_id: u64,
    }
    impl Drop for LaneGuard {
        fn drop(&mut self) {
            self.ctrl.sockets.lock_ok().remove(&self.sock_id);
            let same_session = self
                .active_controller
                .lock_ok()
                .as_ref()
                .is_some_and(|c| Arc::ptr_eq(c, &self.ctrl));
            if same_session {
                let mut st = self.state.status.lock_ok();
                st.active_lanes = st.active_lanes.saturating_sub(1);
            }
        }
    }
    let _lane_guard = LaneGuard {
        ctrl: ctrl.clone(),
        active_controller: active_controller.clone(),
        state: state.clone(),
        sock_id,
    };

    let _ = stream.set_read_timeout(Some(Duration::from_secs(60)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(60)));
    {
        let same_session = active_controller
            .lock_ok()
            .as_ref()
            .is_some_and(|c| Arc::ptr_eq(c, &ctrl));
        if same_session {
            state.status.lock_ok().active_lanes += 1;
        }
    }

    while !ctrl.cancel.load(Relaxed) {
        let frame = match read_frame(&mut stream) {
            Ok(f) => f,
            Err(_) => break,
        };
        if frame.msg_type == MsgType::Disconnect {
            break;
        }
        let res = match frame.msg_type {
            MsgType::StreamPutInit => handle_stream_put(&mut stream, frame, &ctrl, &state),
            MsgType::StreamGetInit => handle_stream_get(&mut stream, frame, &ctrl, &state),
            MsgType::PutFileInit => handle_put_file(&mut stream, frame, &ctrl, &state),
            MsgType::GetFileInit => handle_get_file(&mut stream, frame, &ctrl, &state),
            MsgType::DeltaSigReq => handle_delta_sig(&mut stream, frame, &state),
            MsgType::Ping => write_frame(
                &mut stream,
                &Frame {
                    msg_type: MsgType::Pong,
                    flags: FLAG_EOS,
                    stream_id: frame.stream_id,
                    payload: Vec::new(),
                },
                false,
            ),
            _ => break,
        };
        if res.is_err() {
            break;
        }
    }

    stream.shutdown();
}

/// Receive pipelined small-file PackFrames, write files in parallel, and stream back BatchAcks.
fn handle_stream_put(
    stream: &mut PeerStream,
    init_frame: Frame,
    ctrl: &ActiveController,
    state: &ServerConfigState,
) -> Result<()> {
    let policy = state.security_policy();
    let sid = init_frame.stream_id;
    let init: StreamPutInitReq = init_frame.decode_json()?;
    let root = match (|| -> Result<PathBuf> {
        policy.require_writable()?;
        let root = policy.authorize_root(&init.root_path, false)?;
        if !root.exists() {
            fs::create_dir_all(&root)?;
        }
        // Pre-create all referenced directories once to avoid per-file stat overhead
        for rel_dir in &init.dirs {
            if !rel_dir.is_empty() {
                let full_dir = policy.resolve_rel(&root, rel_dir, false)?;
                if !full_dir.exists() {
                    fs::create_dir_all(&full_dir)?;
                }
            }
        }
        Ok(root)
    })() {
        Ok(r) => r,
        Err(e) => {
            let _ = write_frame(
                stream,
                &Frame::error(MsgType::BatchAck, sid, "ERR_PUT_INIT", format!("{e:#}")),
                false,
            );
            return Err(e);
        }
    };

    state.set_activity("正在接收小文件打包流");

    loop {
        ensure!(!ctrl.cancel.load(Relaxed), "会话已取消");
        let frame = read_frame(stream)?;
        ensure!(frame.msg_type == MsgType::PackFrame, "期望 PackFrame");
        let eos = frame.is_eos();
        if !frame.payload.is_empty() {
            let files = decode_pack_frame(&frame.payload)?;
            let batch_bytes: u64 = files.iter().map(|f| f.data.len() as u64).sum();
            state.bytes_recv.fetch_add(batch_bytes, Relaxed);
            state.items_processed.fetch_add(files.len() as u64, Relaxed);

            // Re-check write permission per batch in case user clicked "切换为只读" mid-sync
            let cur_policy = state.security_policy();
            let outcomes: Vec<BatchOpOutcome> = files
                .par_iter()
                .map(|f| {
                    let Some(rel_dir) = init.dirs.get(f.dir_id as usize).map(String::as_str) else {
                        return BatchOpOutcome {
                            op_id: f.op_id,
                            ok: false,
                            skipped: false,
                            error: format!("无效的目录索引：{}", f.dir_id),
                            published_mtime_sec: 0,
                            published_mtime_nsec: 0,
                            published_file_id: 0,
                        };
                    };
                    match fs_ops::write_packed_file(
                        &cur_policy,
                        &root,
                        rel_dir,
                        f,
                        init.replace_existing,
                        init.deletion,
                        &init.version_folder,
                        init.version_style,
                        &init.timestamp_tag,
                    ) {
                        Ok((sec, nsec, fid)) => BatchOpOutcome {
                            op_id: f.op_id,
                            ok: true,
                            skipped: false,
                            error: String::new(),
                            published_mtime_sec: sec,
                            published_mtime_nsec: nsec,
                            published_file_id: fid,
                        },
                        Err(e) => BatchOpOutcome {
                            op_id: f.op_id,
                            ok: false,
                            skipped: false,
                            error: format!("{e:#}"),
                            published_mtime_sec: 0,
                            published_mtime_nsec: 0,
                            published_file_id: 0,
                        },
                    }
                })
                .collect();

            write_frame(
                stream,
                &Frame {
                    msg_type: MsgType::BatchAck,
                    flags: if eos { FLAG_EOS } else { 0 },
                    stream_id: sid,
                    payload: encode_batch_ack(&outcomes),
                },
                true,
            )?;
        } else if eos {
            write_frame(
                stream,
                &Frame {
                    msg_type: MsgType::BatchAck,
                    flags: FLAG_EOS,
                    stream_id: sid,
                    payload: encode_batch_ack(&[]),
                },
                false,
            )?;
        }
        if eos {
            break;
        }
    }
    Ok(())
}

/// Read requested small files in parallel and stream packed PackFrames back continuously.
fn handle_stream_get(
    stream: &mut PeerStream,
    init_frame: Frame,
    ctrl: &ActiveController,
    state: &ServerConfigState,
) -> Result<()> {
    let policy = state.security_policy();
    let sid = init_frame.stream_id;
    let init: StreamGetInitReq = init_frame.decode_json()?;
    let root = policy.authorize_root(&init.root_path, true)?;
    state.set_activity(format!("正在打包发送 {} 个小文件", init.files.len()));

    // Process in windows of 256 files using rayon parallel reads so disk I/O overlaps network send
    const WINDOW: usize = 256;
    const TARGET_PACK_BYTES: usize = 1536 * 1024; // 1.5 MiB per PackFrame

    let mut current_pack: Vec<PackedFile> = Vec::new();
    let mut current_bytes = 0usize;

    const MAX_STREAM_GET_FILE: u64 = 4 * 1024 * 1024;
    for window in init.files.chunks(WINDOW) {
        ensure!(!ctrl.cancel.load(Relaxed), "会话已取消");
        let read_results: Vec<Result<PackedFile>> = window
            .par_iter()
            .map(|item| {
                let rel_dir = init
                    .dirs
                    .get(item.dir_id as usize)
                    .map(String::as_str)
                    .with_context(|| format!("无效的目录索引：{}", item.dir_id))?;
                ensure!(
                    item.expected_size <= MAX_STREAM_GET_FILE,
                    "批量小文件通道不支持超过 4 MiB 的文件：{}",
                    item.name
                );
                let rel = if rel_dir.is_empty() {
                    item.name.clone()
                } else {
                    format!("{rel_dir}/{}", item.name)
                };
                let full = policy.resolve_rel_nonempty(&root, &rel, false)?;
                let f = crate::safety::open_read_nofollow(&full)?;
                let meta = f.metadata()?;
                ensure!(meta.is_file(), "来源不是普通文件：{rel}");
                ensure!(
                    meta.len() == item.expected_size,
                    "文件大小在读取时发生变化：{rel}"
                );
                let mut data = Vec::with_capacity(item.expected_size as usize);
                f.take(item.expected_size + 1).read_to_end(&mut data)?;
                ensure!(
                    data.len() as u64 == item.expected_size,
                    "文件大小在读取时发生变化：{rel}"
                );
                let digest = XxHash3_128::oneshot(&data).to_le_bytes();
                let (mtime_sec, mtime_nsec) = meta
                    .modified()
                    .ok()
                    .map(fs_ops::system_time_to_sec_nsec)
                    .unwrap_or((0, 0));
                #[cfg(unix)]
                let mode = {
                    use std::os::unix::fs::PermissionsExt;
                    meta.permissions().mode()
                };
                #[cfg(not(unix))]
                let mode = 0u32;
                Ok(PackedFile {
                    op_id: item.op_id,
                    dir_id: item.dir_id,
                    name: item.name.clone(),
                    mtime_sec,
                    mtime_nsec,
                    mode,
                    xxh3_128: digest,
                    data,
                })
            })
            .collect();

        for res in read_results {
            let pf = match res {
                Ok(p) => p,
                Err(e) => {
                    write_frame(
                        stream,
                        &Frame::error(MsgType::PackFrame, sid, "ERR_READ", format!("{e:#}")),
                        false,
                    )?;
                    return Ok(());
                }
            };
            state.bytes_sent.fetch_add(pf.data.len() as u64, Relaxed);
            state.items_processed.fetch_add(1, Relaxed);
            current_bytes += pf.data.len();
            current_pack.push(pf);
            if current_bytes >= TARGET_PACK_BYTES || current_pack.len() >= 128 {
                let payload = encode_pack_frame(&current_pack);
                write_frame(
                    stream,
                    &Frame {
                        msg_type: MsgType::PackFrame,
                        flags: 0,
                        stream_id: sid,
                        payload,
                    },
                    true,
                )?;
                current_pack.clear();
                current_bytes = 0;
            }
        }
    }

    let final_payload = if current_pack.is_empty() {
        Vec::new()
    } else {
        encode_pack_frame(&current_pack)
    };
    write_frame(
        stream,
        &Frame {
            msg_type: MsgType::PackFrame,
            flags: FLAG_EOS,
            stream_id: sid,
            payload: final_payload,
        },
        !current_pack.is_empty(),
    )?;
    Ok(())
}

/// Receive a single large file (supports full stream, resume from offset, and block-level DeltaPatch).
fn handle_put_file(
    stream: &mut PeerStream,
    init_frame: Frame,
    ctrl: &ActiveController,
    state: &ServerConfigState,
) -> Result<()> {
    let policy = state.security_policy();
    let sid = init_frame.stream_id;
    let init: PutFileInitReq = init_frame.decode_json()?;
    if let Err(e) = policy.require_writable() {
        write_frame(
            stream,
            &Frame::error(
                MsgType::PutFileInitResp,
                sid,
                "ERR_READ_ONLY",
                format!("{e:#}"),
            ),
            false,
        )?;
        return Ok(());
    }
    let root = match policy.authorize_root(&init.root_path, false) {
        Ok(r) => r,
        Err(e) => {
            write_frame(
                stream,
                &Frame::error(MsgType::PutFileInitResp, sid, "ERR_AUTH", format!("{e:#}")),
                false,
            )?;
            return Ok(());
        }
    };
    let target = match policy.resolve_rel_nonempty(&root, &init.rel_path, false) {
        Ok(t) => t,
        Err(e) => {
            write_frame(
                stream,
                &Frame::error(MsgType::PutFileInitResp, sid, "ERR_PATH", format!("{e:#}")),
                false,
            )?;
            return Ok(());
        }
    };
    if let Some(par) = target.parent() {
        fs::create_dir_all(par)?;
    }
    state.set_activity(format!("正在接收大文件 {}", init.rel_path));

    // Check existing destination for delta sync eligibility
    let existing_meta = fs::symlink_metadata(&target).ok().filter(|m| m.is_file());
    let existing_size = existing_meta.as_ref().map(|m| m.len()).unwrap_or(0);
    let can_delta = init.want_delta
        && init.replace_existing
        && existing_size >= DELTA_MIN_FILE_SIZE
        && init.size >= DELTA_MIN_FILE_SIZE;

    // Check resumable staged temp file (strictly bound to same target_path & expected_total_size!)
    let mut resume_stage: Option<(PathBuf, u64, [u8; 16])> = None;
    if !init.transfer_token.is_empty() {
        let mut map = ctrl.resumable.lock_ok();
        map.retain(|_, v| {
            let keep = v.created.elapsed() < Duration::from_secs(120);
            if !keep {
                let _ = fs::remove_file(&v.temp_path);
            }
            keep
        });
        if let Some(staged) = map.remove(&init.transfer_token) {
            if staged.target_path == target
                && staged.expected_total_size == init.size
                && let Ok(meta) = fs::symlink_metadata(&staged.temp_path)
                && meta.is_file()
                && meta.len() == staged.size
                && staged.size > 0
                && staged.size < init.size
            {
                if let Ok(mut f) = File::open(&staged.temp_path) {
                    let tail_len = staged.size.min(64 * 1024);
                    let mut tail = vec![0u8; tail_len as usize];
                    if f.seek(SeekFrom::Start(staged.size - tail_len)).is_ok()
                        && f.read_exact(&mut tail).is_ok()
                    {
                        let tail_hash = XxHash3_128::oneshot(&tail).to_le_bytes();
                        resume_stage = Some((staged.temp_path, staged.size, tail_hash));
                    } else {
                        let _ = fs::remove_file(&staged.temp_path);
                    }
                } else {
                    let _ = fs::remove_file(&staged.temp_path);
                }
            } else {
                let _ = fs::remove_file(&staged.temp_path);
            }
        }
    }

    let (temp_path, resume_offset, resume_tail_hash) = if let Some((p, off, th)) = resume_stage {
        (p, off, Some(th))
    } else {
        let parent = target.parent().context("目标缺少父目录")?;
        let mut rand_bytes = [0u8; 12];
        let _ = getrandom::fill(&mut rand_bytes);
        let hex: String = rand_bytes.iter().map(|b| format!("{b:02x}")).collect();
        (parent.join(format!(".shadow-{hex}.sfs_tmp")), 0u64, None)
    };

    write_frame(
        stream,
        &Frame::json(
            MsgType::PutFileInitResp,
            sid,
            &PutFileInitResp {
                resume_offset,
                resume_tail_hash,
                can_delta,
                existing_size,
            },
        )?,
        false,
    )?;

    let mut dst_file = if resume_offset > 0 {
        let mut f = File::options().read(true).write(true).open(&temp_path)?;
        f.seek(SeekFrom::Start(resume_offset))?;
        f
    } else {
        File::create(&temp_path)?
    };
    prepare_nocache_before_io(&dst_file);

    // Pre-hash existing resumed prefix if resuming
    let mut hasher = XxHash3_128::new();
    let mut written = 0u64;
    if resume_offset > 0 {
        let mut rf = File::open(&temp_path)?;
        let mut buf = vec![0u8; 256 * 1024];
        let mut rem = resume_offset;
        while rem > 0 {
            let take = (rem as usize).min(buf.len());
            rf.read_exact(&mut buf[..take])?;
            hasher.write(&buf[..take]);
            rem -= take as u64;
        }
        written = resume_offset;
    }

    let mut old_file_for_delta: Option<File> = None;

    let receive_result: Result<PutFileFinishReq> = (|| {
        loop {
            ensure!(!ctrl.cancel.load(Relaxed), "会话已取消");
            let frame = read_frame(stream)?;
            match frame.msg_type {
                MsgType::FileDataChunk => {
                    if frame.flags & FLAG_RESET_OFFSET != 0 && written > 0 {
                        dst_file.set_len(0)?;
                        dst_file.seek(SeekFrom::Start(0))?;
                        hasher = XxHash3_128::new();
                        written = 0;
                    }
                    ensure!(
                        written
                            .checked_add(frame.payload.len() as u64)
                            .is_some_and(|w| w <= init.size),
                        "接收数据超出声明的文件大小上限"
                    );
                    state
                        .bytes_recv
                        .fetch_add(frame.payload.len() as u64, Relaxed);
                    dst_file.write_all(&frame.payload)?;
                    hasher.write(&frame.payload);
                    written += frame.payload.len() as u64;
                }
                MsgType::DeltaPatchFrame => {
                    ensure!(can_delta, "当前文件传输未启用差分补丁");
                    if old_file_for_delta.is_none() {
                        old_file_for_delta = Some(crate::safety::open_read_nofollow(&target)?);
                    }
                    let ops = decode_delta_ops(&frame.payload)?;
                    state
                        .bytes_recv
                        .fetch_add(frame.payload.len() as u64, Relaxed);
                    fs_ops::apply_delta_ops(
                        old_file_for_delta.as_mut().unwrap(),
                        &mut dst_file,
                        &ops,
                        &mut hasher,
                        &mut written,
                        init.size,
                    )?;
                }
                MsgType::PutFileFinish => {
                    let fin: PutFileFinishReq = frame.decode_json()?;
                    return Ok(fin);
                }
                MsgType::Cancel => {
                    bail!("传输已取消");
                }
                other => bail!("大文件接收阶段收到意外消息：{other:?}"),
            }
        }
    })();

    let finish = match receive_result {
        Ok(fin) => fin,
        Err(e) => {
            let _ = dst_file.flush();
            drop(dst_file);
            // Hold resumable lock while checking cancel so control-exit cleanup never races.
            let mut map = ctrl.resumable.lock_ok();
            if !ctrl.cancel.load(Relaxed)
                && !init.transfer_token.is_empty()
                && written > 0
                && written < init.size
            {
                map.insert(
                    init.transfer_token.clone(),
                    StagedResume {
                        temp_path,
                        target_path: target,
                        created: Instant::now(),
                        size: written,
                        expected_total_size: init.size,
                    },
                );
            } else {
                let _ = fs::remove_file(&temp_path);
            }
            return Err(e);
        }
    };

    drop(old_file_for_delta);
    dst_file.flush()?;
    let mtime = fs_ops::sec_nsec_to_system_time(init.mtime_sec, init.mtime_nsec);
    let _ = dst_file.set_modified(mtime);
    #[cfg(not(target_os = "linux"))]
    let _ = dst_file.sync_all();
    drop_file_page_cache(&dst_file);
    drop(dst_file);

    let publish_res: Result<(i64, u32, u64)> = (|| {
        let cur_policy = state.security_policy();
        cur_policy.require_writable()?;
        ensure!(
            written == finish.total_size && written == init.size,
            "大文件写入长度不匹配（预期 {}，实际 {}）",
            finish.total_size,
            written
        );
        let actual_hash = hasher.finish_128().to_le_bytes();
        ensure!(actual_hash == finish.xxh3_128, "大文件传输后摘要校验不匹配");
        fs_ops::apply_unix_mode(&temp_path, init.mode);

        if let Ok(existing_meta) = fs::symlink_metadata(&target) {
            ensure!(
                !existing_meta.is_dir(),
                "目标已存在同名目录，不能用文件覆盖：{}",
                init.rel_path
            );
            ensure!(init.replace_existing, "目标文件已存在且未允许覆盖");
            if init.deletion != crate::model::Deletion::Permanent {
                fs_ops::archive_or_trash_file(
                    &cur_policy,
                    &root,
                    &target,
                    &init.rel_path,
                    init.deletion,
                    &init.version_folder,
                    init.version_style,
                    &init.timestamp_tag,
                )?;
            } else {
                fs_ops::clear_readonly_windows(&target);
            }
        }
        fs::rename(&temp_path, &target)?;
        let meta = fs::symlink_metadata(&target)?;
        let (sec, nsec) = meta
            .modified()
            .ok()
            .map(fs_ops::system_time_to_sec_nsec)
            .unwrap_or((init.mtime_sec, init.mtime_nsec));
        state.items_processed.fetch_add(1, Relaxed);
        Ok((sec, nsec, fs_ops::meta_file_id(&meta)))
    })();

    let outcome = match publish_res {
        Ok((sec, nsec, fid)) => BatchOpOutcome {
            op_id: 0,
            ok: true,
            skipped: false,
            error: String::new(),
            published_mtime_sec: sec,
            published_mtime_nsec: nsec,
            published_file_id: fid,
        },
        Err(e) => {
            let _ = fs::remove_file(&temp_path);
            BatchOpOutcome {
                op_id: 0,
                ok: false,
                skipped: false,
                error: format!("{e:#}"),
                published_mtime_sec: 0,
                published_mtime_nsec: 0,
                published_file_id: 0,
            }
        }
    };
    write_frame(
        stream,
        &Frame::json(MsgType::PutFileFinishResp, sid, &outcome)?,
        false,
    )?;
    Ok(())
}

/// Stream a single large file to the controller with adaptive LZ4 compression & page-cache drop.
fn handle_get_file(
    stream: &mut PeerStream,
    init_frame: Frame,
    ctrl: &ActiveController,
    state: &ServerConfigState,
) -> Result<()> {
    let policy = state.security_policy();
    let sid = init_frame.stream_id;
    let init: GetFileInitReq = init_frame.decode_json()?;
    let root = match policy.authorize_root(&init.root_path, true) {
        Ok(r) => r,
        Err(e) => {
            write_frame(
                stream,
                &Frame::error(MsgType::GetFileInitResp, sid, "ERR_AUTH", format!("{e:#}")),
                false,
            )?;
            return Ok(());
        }
    };
    let full = match policy.resolve_rel_nonempty(&root, &init.rel_path, false) {
        Ok(f) => f,
        Err(e) => {
            write_frame(
                stream,
                &Frame::error(MsgType::GetFileInitResp, sid, "ERR_PATH", format!("{e:#}")),
                false,
            )?;
            return Ok(());
        }
    };
    let mut file = match crate::safety::open_read_nofollow(&full) {
        Ok(f) => f,
        Err(e) => {
            write_frame(
                stream,
                &Frame::error(MsgType::GetFileInitResp, sid, "ERR_OPEN", format!("{e:#}")),
                false,
            )?;
            return Ok(());
        }
    };
    prepare_nocache_before_io(&file);
    let meta = file.metadata()?;
    if !meta.is_file() {
        write_frame(
            stream,
            &Frame::error(
                MsgType::GetFileInitResp,
                sid,
                "ERR_TYPE",
                "来源不是普通文件",
            ),
            false,
        )?;
        return Ok(());
    }
    let size = meta.len();
    let (mtime_sec, mtime_nsec) = meta
        .modified()
        .ok()
        .map(fs_ops::system_time_to_sec_nsec)
        .unwrap_or((0, 0));
    #[cfg(unix)]
    let mode = {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode()
    };
    #[cfg(not(unix))]
    let mode = 0u32;

    write_frame(
        stream,
        &Frame::json(
            MsgType::GetFileInitResp,
            sid,
            &GetFileInitResp {
                size,
                mtime_sec,
                mtime_nsec,
                mode,
            },
        )?,
        false,
    )?;

    state.set_activity(format!("正在发送大文件 {}", init.rel_path));
    if init.offset > 0 {
        file.seek(SeekFrom::Start(init.offset.min(size)))?;
    }

    let mut use_lz4 = init.allow_lz4 && !lz4::is_precompressed_name(&init.rel_path);
    let mut probed = false;
    let mut remaining = size.saturating_sub(init.offset);
    let mut buf = vec![0u8; 1024 * 1024]; // 1 MiB chunks

    while remaining > 0 {
        ensure!(!ctrl.cancel.load(Relaxed), "会话已取消");
        let want = (remaining as usize).min(buf.len());
        let mut filled = 0usize;
        while filled < want {
            let n = file.read(&mut buf[filled..want])?;
            if n == 0 {
                break;
            }
            filled += n;
        }
        if filled == 0 {
            break;
        }
        remaining -= filled as u64;
        state.bytes_sent.fetch_add(filled as u64, Relaxed);

        // Adaptive compressibility probe on first 64 KiB block
        if use_lz4 && !probed {
            probed = true;
            let sample = &buf[..filled.min(64 * 1024)];
            if lz4::compress_if_smaller(sample).is_none() {
                use_lz4 = false;
            }
        }

        write_frame(
            stream,
            &Frame {
                msg_type: MsgType::FileDataChunk,
                flags: if remaining == 0 { FLAG_EOS } else { 0 },
                stream_id: sid,
                payload: buf[..filled].to_vec(),
            },
            use_lz4,
        )?;
    }

    if remaining > 0 {
        write_frame(
            stream,
            &Frame::error(
                MsgType::FileDataChunk,
                sid,
                "ERR_TRUNCATED",
                "文件读取期间发生截断",
            ),
            false,
        )?;
        return Ok(());
    }

    if size == init.offset {
        write_frame(
            stream,
            &Frame {
                msg_type: MsgType::FileDataChunk,
                flags: FLAG_EOS,
                stream_id: sid,
                payload: Vec::new(),
            },
            false,
        )?;
    }

    drop_file_page_cache(&file);
    state.items_processed.fetch_add(1, Relaxed);
    Ok(())
}

fn handle_delta_sig(
    stream: &mut PeerStream,
    frame: Frame,
    state: &ServerConfigState,
) -> Result<()> {
    let policy = state.security_policy();
    let sid = frame.stream_id;
    let req: DeltaSigReq = frame.decode_json()?;
    let res = (|| -> Result<DeltaSigResp> {
        let root = policy.authorize_root(&req.root_path, true)?;
        let full = policy.resolve_rel_nonempty(&root, &req.rel_path, false)?;
        let meta = fs::symlink_metadata(&full)?;
        ensure!(
            meta.is_file() && meta.len() >= DELTA_MIN_FILE_SIZE,
            "目标文件不满足差分同步条件"
        );
        let bs = if req.block_size == 0 {
            let mut b = DELTA_BLOCK_SIZE;
            while meta.len() / (b as u64) > 250_000 && b < 1024 * 1024 {
                b *= 2;
            }
            b
        } else {
            req.block_size
        };
        fs_ops::compute_delta_signatures(&full, bs)
    })();
    match res {
        Ok(sig) => {
            write_frame(
                stream,
                &Frame {
                    msg_type: MsgType::DeltaSigResp,
                    flags: FLAG_EOS,
                    stream_id: sid,
                    payload: encode_delta_sig(&sig),
                },
                true,
            )?;
        }
        Err(e) => {
            write_frame(
                stream,
                &Frame::error(MsgType::DeltaSigResp, sid, "ERR_DELTA", format!("{e:#}")),
                false,
            )?;
        }
    }
    Ok(())
}

fn prepare_nocache_before_io(file: &File) {
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd;
        unsafe {
            libc::fcntl(file.as_raw_fd(), libc::F_NOCACHE, 1);
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = file;
}

fn drop_file_page_cache(file: &File) {
    #[cfg(target_os = "linux")]
    {
        let _ = rustix::fs::fadvise(file, 0, None, rustix::fs::Advice::DontNeed);
    }
    #[cfg(not(target_os = "linux"))]
    let _ = file;
}
