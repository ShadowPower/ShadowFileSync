//! Controlled-peer (serving) mTLS 1.3 TCP listener and RPC / Data Lane server.
//! Runs ONLY while active in the Peer UI (or while serving an authorized controller).
//! Automatically stops and releases all OS locks & temp files on disconnect or drop.
use super::flow::{self, SendWindow};
use super::fs_ops::{self, DELTA_BLOCK_SIZE, DELTA_MIN_FILE_SIZE, SecurityPolicy};
use super::identity::{AccessScope, LocalIdentity, PeerOs, PeerStore, SasCode};
use super::lz4;
use super::protocol::*;
use super::stream;
use super::transport::{self, PeerStream};
use crate::safety::MutexExt;
use anyhow::{Context, Result, bail, ensure};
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

#[derive(Default)]
struct UploadJournal {
    next_attempt: AtomicU64,
    active: Mutex<Option<(u64, TcpStream)>>,
    frames: Mutex<HashMap<u32, Frame>>,
}

struct ActiveAttempt<'a> {
    journal: &'a UploadJournal,
    id: u64,
}

impl Drop for ActiveAttempt<'_> {
    fn drop(&mut self) {
        let mut slot = self.journal.active.lock_ok();
        if slot.as_ref().is_some_and(|(id, _)| *id == self.id) {
            *slot = None;
        }
    }
}

impl UploadJournal {
    /// Wake any superseded half-open lane immediately, then wait for its
    /// in-progress disk commit to finish journaling before proceeding.
    fn claim(
        &self,
        stream: &PeerStream,
    ) -> Result<(
        ActiveAttempt<'_>,
        std::sync::MutexGuard<'_, HashMap<u32, Frame>>,
    )> {
        let id = self.next_attempt.fetch_add(1, Relaxed);
        let sock = stream.try_clone_socket()?;
        let previous = self.active.lock_ok().replace((id, sock));
        if let Some((_, old)) = previous {
            let _ = old.shutdown(std::net::Shutdown::Both);
        }
        let guard = ActiveAttempt { journal: self, id };
        let frames = self.frames.lock_ok();
        ensure!(
            self.active
                .lock_ok()
                .as_ref()
                .is_some_and(|(active, _)| *active == id),
            "联机传输已由新连接接管"
        );
        Ok((guard, frames))
    }
}

type UploadReceipt = Arc<UploadJournal>;

struct ActiveController {
    held_locks: Mutex<HashMap<u64, HeldPeerLock>>,
    receipts: Mutex<std::collections::VecDeque<(u32, UploadReceipt)>>,
    device_id: String,
    pubkey: [u8; 32],
    session_token: String,
    cancel: Arc<AtomicBool>,
    next_sock_id: AtomicU64,
    sockets: Mutex<HashMap<u64, TcpStream>>,
    resumable: Mutex<HashMap<String, StagedResume>>,
    resume_control: crossbeam_channel::Sender<PeerStream>,
}

impl ActiveController {
    fn check_writers(&self) -> Result<()> {
        ensure!(!self.cancel.load(Relaxed), "会话已取消");
        for lock in self.held_locks.lock_ok().values() {
            lock.verify().context("远程写入锁已丢失，请重新比较")?;
        }
        Ok(())
    }

    // Keep a bounded receipt window for each stream. Serialize a retry with a
    // previous attempt that may still be committing, even on a different lane.
    fn receipt(&self, sid: u32, retry: bool) -> Result<UploadReceipt> {
        let mut entries = self.receipts.lock_ok();
        if let Some((_, receipt)) = entries.iter().find(|(id, _)| *id == sid) {
            return Ok(receipt.clone());
        }
        ensure!(!retry, "文件提交记录已过期，请重新比较");
        if entries.len() >= 64
            && let Some(index) = entries.iter().position(|(_, r)| Arc::strong_count(r) == 1)
        {
            entries.remove(index);
        }
        ensure!(entries.len() < 64, "联机传输通道过多");
        let receipt = UploadReceipt::default();
        entries.push_back((sid, receipt.clone()));
        Ok(receipt)
    }
}

struct StagedResume {
    temp: tempfile::NamedTempFile,
    target_path: PathBuf,
    created: Instant,
    size: u64,
    expected_total_size: u64,
}

pub struct ServerConfigState {
    pub store: Arc<RwLock<PeerStore>>,
    pub(super) buffer: Arc<stream::Buffer>,
    pub data_dir: PathBuf,
    pub status: Mutex<ServerLiveStatus>,
    pub bytes_sent: AtomicU64,
    pub bytes_recv: AtomicU64,
    pub items_processed: AtomicU64,
    pub policy_generation: AtomicU64,
    #[cfg(test)]
    pub drop_frame: Mutex<Option<MsgType>>,
}

impl ServerConfigState {
    #[cfg(test)]
    fn interrupt_once(&self, stream: &mut PeerStream, kind: MsgType) -> Result<()> {
        let mut slot = self.drop_frame.lock_ok();
        if *slot == Some(kind) {
            *slot = None;
            stream
                .try_clone_socket()?
                .shutdown(std::net::Shutdown::Both)?;
            return Err(std::io::Error::from(std::io::ErrorKind::ConnectionReset).into());
        }
        Ok(())
    }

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
        let mib = store.read().unwrap_or_else(|e| e.into_inner()).buffer_mib;
        let state = Arc::new(ServerConfigState {
            buffer: stream::Buffer::new(mib as usize * 1024 * 1024),
            store,
            data_dir,
            status: Mutex::new(ServerLiveStatus::default()),
            bytes_sent: AtomicU64::new(0),
            bytes_recv: AtomicU64::new(0),
            items_processed: AtomicU64::new(0),
            policy_generation: AtomicU64::new(0),
            #[cfg(test)]
            drop_frame: Mutex::new(None),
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
    ctrl.resumable.lock_ok().clear();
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
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                {
                    use std::os::fd::AsRawFd;
                    let mut pfd = libc::pollfd {
                        fd: listener.as_raw_fd(),
                        events: libc::POLLIN,
                        revents: 0,
                    };
                    // SAFETY: pfd points at a single live pollfd, and the
                    // listener outlives this bounded wait.
                    unsafe {
                        libc::poll(&mut pfd, 1, 40);
                    }
                }
                #[cfg(not(any(target_os = "linux", target_os = "macos")))]
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => {
                std::thread::sleep(Duration::from_millis(80));
            }
        }
    }
}

fn generate_session_token() -> Result<String> {
    let mut raw = [0u8; 24];
    getrandom::fill(&mut raw).map_err(|e| anyhow::anyhow!("无法初始化联机会话：{e}"))?;
    let mut out = String::with_capacity(48);
    for b in raw {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    Ok(out)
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
    identity: same_file::Handle,
    _guard: crate::lock::Exclusive,
    created: bool,
    created_parent: bool,
}

impl HeldPeerLock {
    fn acquire(root: &std::path::Path) -> Result<Self> {
        crate::engine::check_ffs_lock(root)?;
        let parent = root.join(".shadowfilesync");
        let created_parent = match fs::create_dir(&parent) {
            Ok(()) => true,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                ensure!(
                    fs::symlink_metadata(&parent)?.is_dir(),
                    "远程目录的 .shadowfilesync 不是真实目录"
                );
                false
            }
            Err(e) => return Err(e.into()),
        };
        let path = parent.join("writer.lock");
        let mut opts = File::options();
        opts.read(true).write(true).create_new(true);
        let (file, created) = match crate::safety::open_nofollow(&path, &mut opts) {
            Ok(file) => (file, true),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (
                crate::safety::open_nofollow(&path, opts.create_new(false))?,
                false,
            ),
            Err(e) => return Err(e.into()),
        };
        let identity = same_file::Handle::from_file(file.try_clone()?)?;
        let guard = crate::lock::Exclusive::acquire(file)
            .with_context(|| format!("另一同步任务正在写入远程目录：{}", root.display()))?;
        let lock = Self {
            path,
            identity,
            _guard: guard,
            created,
            created_parent,
        };
        // A previous owner may have removed the name while we were opening it.
        lock.verify()?;
        Ok(lock)
    }

    fn verify(&self) -> Result<()> {
        let file = crate::safety::open_read_nofollow(&self.path)?;
        ensure!(
            file.metadata()?.len() == 0 && same_file::Handle::from_file(file)? == self.identity,
            "远程写入锁已被替换或修改：{}",
            self.path.display()
        );
        Ok(())
    }
}

impl Drop for HeldPeerLock {
    fn drop(&mut self) {
        // Keep the OS lock until cleanup completes and never remove a marker
        // left by a local sync, a replacement file, or a pre-existing folder.
        if self.created
            && self.verify().is_ok()
            && fs::remove_file(&self.path).is_ok()
            && self.created_parent
            && let Some(parent) = self.path.parent()
        {
            let _ = fs::remove_dir(parent);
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
    if let Err(error) = check_protocol(hello.protocol_version, hello.capabilities) {
        let _ = write_frame(
            &mut stream,
            &Frame::error(
                MsgType::HelloAck,
                hello_frame.stream_id,
                "ERR_VERSION",
                error.to_string(),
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

    let session_token = match generate_session_token() {
        Ok(token) => token,
        Err(error) => {
            let _ = write_frame(
                &mut stream,
                &Frame::error(
                    MsgType::HelloAck,
                    hello_frame.stream_id,
                    "ERR_SESSION",
                    error.to_string(),
                ),
                false,
            );
            return;
        }
    };

    let dialback_port = if hello.listen_port != 0 {
        hello.listen_port
    } else {
        super::discovery::DEFAULT_TCP_PORT
    };
    let dialback_addr = SocketAddr::new(remote_addr.ip(), dialback_port).to_string();

    let register_controller = |stream: &PeerStream, token: String| {
        let cancel = Arc::new(AtomicBool::new(false));
        let mut initial_socks = HashMap::new();
        if let Ok(s) = stream.try_clone_socket() {
            initial_socks.insert(0, s);
        }
        let (resume_control, replacements) = crossbeam_channel::bounded(1);
        let ctrl = Arc::new(ActiveController {
            resume_control,
            held_locks: Mutex::default(),
            receipts: Mutex::default(),
            device_id: peer_device_id.clone(),
            pubkey: peer_pubkey,
            session_token: token,
            cancel,
            next_sock_id: AtomicU64::new(1),
            sockets: Mutex::new(initial_socks),
            resumable: Mutex::new(HashMap::new()),
        });
        {
            let mut slot = active_controller.lock_ok();
            if let Some(prev) = slot.as_ref()
                && prev.device_id != peer_device_id
            {
                return None;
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
        Some((ctrl, replacements))
    };

    let unregister_controller = |ctrl: &Arc<ActiveController>| {
        ctrl.cancel.store(true, Relaxed);
        let mut slot = active_controller.lock_ok();
        if slot.as_ref().is_some_and(|c| Arc::ptr_eq(c, ctrl)) {
            *slot = None;
            *state.status.lock_ok() = ServerLiveStatus::default();
            on_serving_changed(false);
        }
    };

    let (ctrl, replacements) = if is_trusted_auto {
        // Refresh last_seen / name in store and install the session BEFORE
        // sending the session token so immediate data lanes always authenticate.
        {
            let mut s = state.store.write().unwrap_or_else(|e| e.into_inner());
            s.trust_peer(
                peer_device_id.clone(),
                &peer_pubkey,
                hello.device_name.clone(),
                hello.os,
                Some(dialback_addr),
            );
            let _ = s.save(&state.data_dir);
        }
        let Some((ctrl, replacements)) = register_controller(&stream, session_token.clone()) else {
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
        };
        let ack = HelloAckMsg {
            protocol_version: PROTOCOL_VERSION,
            capabilities: ALL_CAPABILITIES,
            device_id: identity.device_id.clone(),
            device_name: my_name,
            os: PeerOs::current(),
            app_version: env!("CARGO_PKG_VERSION").to_owned(),
            authorized: true,
            read_only,
            restricted,
            session_token,
        };
        let sent = Frame::json(MsgType::HelloAck, hello_frame.stream_id, &ack)
            .is_ok_and(|f| write_frame(&mut stream, &f, false).is_ok());
        if !sent {
            unregister_controller(&ctrl);
            return;
        }
        (ctrl, replacements)
    } else {
        let ack = HelloAckMsg {
            protocol_version: PROTOCOL_VERSION,
            capabilities: ALL_CAPABILITIES,
            device_id: identity.device_id.clone(),
            device_name: my_name,
            os: PeerOs::current(),
            app_version: env!("CARGO_PKG_VERSION").to_owned(),
            authorized: false,
            read_only,
            restricted,
            session_token: String::new(),
        };
        if let Ok(f) = Frame::json(MsgType::HelloAck, hello_frame.stream_id, &ack) {
            if write_frame(&mut stream, &f, false).is_err() {
                return;
            }
        } else {
            return;
        }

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

        // Register active controller atomically before granting the session token.
        let Some((ctrl, replacements)) = register_controller(&stream, session_token.clone()) else {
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
        };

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
            session_token,
            reason: String::new(),
        };
        let sent = Frame::json(MsgType::PairDecision, req_frame.stream_id, &dec_msg)
            .is_ok_and(|f| write_frame(&mut stream, &f, false).is_ok());
        if !sent {
            unregister_controller(&ctrl);
            return;
        }
        (ctrl, replacements)
    };
    let cancel = ctrl.cancel.clone();

    // Run control RPC loop (start from `last_policy_gen` captured BEFORE HelloAck so updates
    // triggered right after handshake are never missed).
    let mut next_lock_id: u64 = 1;
    let mut last_policy_gen = last_policy_gen;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));

    let mut last_reply = None;
    let mut last_cleanup = Instant::now();
    'session: loop {
        while !cancel.load(Relaxed) {
            if last_cleanup.elapsed() >= Duration::from_secs(10) {
                ctrl.resumable
                    .lock_ok()
                    .retain(|_, v| v.created.elapsed() < Duration::from_secs(120));
                last_cleanup = Instant::now();
            }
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
                break 'session;
            }
            if frame.msg_type == MsgType::Cancel {
                // Cancel signal applies to ongoing streamed op if any
                continue;
            }

            if let Err(_e) = dispatch_control_rpc(
                &mut stream,
                frame,
                &state,
                &ctrl,
                &mut next_lock_id,
                &mut last_reply,
            ) {
                break;
            }
        }

        // A replacement socket must authenticate against this exact live session.
        // Hold its locks and private stages for a short, bounded grace period.
        if cancel.load(Relaxed) {
            break;
        }
        state.set_activity("网络中断，正在等待恢复联机");
        let deadline = Instant::now() + Duration::from_secs(15);
        while !cancel.load(Relaxed) && Instant::now() < deadline {
            let Ok(mut next) = replacements.recv_timeout(Duration::from_millis(100)) else {
                continue;
            };
            let Ok(raw) = next.try_clone_socket() else {
                continue;
            };
            ctrl.sockets.lock_ok().insert(0, raw);
            if cancel.load(Relaxed) {
                break;
            }
            let ack = DataAuthAckMsg {
                ok: true,
                message: String::new(),
            };
            if write_frame(
                &mut next,
                &Frame::json(MsgType::DataAuthAck, 1, &ack).unwrap(),
                false,
            )
            .is_err()
            {
                continue;
            }
            stream = next;
            let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
            last_policy_gen = state.policy_generation.load(Relaxed).wrapping_sub(1);
            state.set_activity("已恢复联机");
            continue 'session;
        }
        break;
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
    ctrl: &ActiveController,
    next_lock_id: &mut u64,
    last_reply: &mut Option<Frame>,
) -> Result<()> {
    let policy = state.security_policy();
    let sid = frame.stream_id;

    let session_cancel = &ctrl.cancel;
    // The control mutex permits one outstanding request. Retain its mutation
    // receipt before writing it, so losing the reply never replays a mutation.
    if let Some(reply) = last_reply.as_ref().filter(|r| r.stream_id == sid) {
        return write_frame(stream, reply, true);
    }
    *last_reply = None;
    let mut respond = |stream: &mut PeerStream, response: &Frame, compress| {
        if matches!(
            frame.msg_type,
            MsgType::Mkdir
                | MsgType::AcquireLock
                | MsgType::ReleaseLock
                | MsgType::BatchMkdir
                | MsgType::BatchMove
                | MsgType::BatchDelete
                | MsgType::FlushVolumes
        ) {
            *last_reply = Some(response.clone());
        }
        #[cfg(test)]
        state.interrupt_once(stream, response.msg_type)?;
        write_frame(stream, response, compress)
    };

    match frame.msg_type {
        MsgType::Ping => {
            respond(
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
            let mut resp = fs_ops::collect_roots(&policy, &dev_name);
            if !frame.payload.is_empty() && (!resp.restricted || !resp.quick.is_empty()) {
                let mut req: ListDirReq = frame.decode_json()?;
                req.unlimited = false;
                if req.path.is_empty() {
                    req.path.clone_from(&resp.default_path);
                }
                // An unavailable last folder must not hide the other shares.
                resp.first_page = fs_ops::list_directory(&policy, &req).ok();
            }
            respond(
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
                    respond(
                        stream,
                        &Frame::json(MsgType::ListDirResp, sid, &resp)?,
                        true,
                    )?;
                }
                Err(e) => {
                    respond(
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
            match ctrl
                .check_writers()
                .and_then(|_| fs_ops::create_directory(&policy, &req))
            {
                Ok(resp) => {
                    respond(stream, &Frame::json(MsgType::MkdirResp, sid, &resp)?, false)?;
                }
                Err(e) => {
                    respond(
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
                    respond(
                        stream,
                        &Frame::json(MsgType::ProbeRootResp, sid, &resp)?,
                        false,
                    )?;
                }
                Err(e) => {
                    respond(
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
                    respond(
                        stream,
                        &Frame::json(MsgType::StatPathResp, sid, &resp)?,
                        false,
                    )?;
                }
                Err(e) => {
                    respond(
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
                respond(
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
                    respond(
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
                    respond(
                        stream,
                        &Frame::error(MsgType::ScanChunk, sid, "ERR_SCAN", format!("{e:#}")),
                        false,
                    )?;
                }
            }
        }
        MsgType::ReadRecord => {
            let req = frame.decode_json()?;
            let reply = match fs_ops::read_record(&policy, &req, session_cancel) {
                Ok(payload) => Frame {
                    msg_type: MsgType::ReadRecordResp,
                    stream_id: sid,
                    flags: FLAG_EOS,
                    payload,
                },
                Err(e) => {
                    Frame::error(MsgType::ReadRecordResp, sid, "ERR_RECORD", format!("{e:#}"))
                }
            };
            respond(stream, &reply, true)?;
        }
        MsgType::BatchHash => {
            let req: BatchHashReq = frame.decode_json()?;
            state.set_activity(format!("正在计算 {} 个文件的内容摘要", req.items.len()));
            let res = fs_ops::compute_batch_hashes(&policy, &req, session_cancel, |items| {
                state.items_processed.fetch_add(items.len() as u64, Relaxed);
                let payload = encode_hash_chunk(&items);
                respond(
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
                    respond(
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
                    respond(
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
                let lock = HeldPeerLock::acquire(&anc)?;
                let id = *next_lock_id;
                *next_lock_id += 1;
                ctrl.held_locks.lock_ok().insert(id, lock);
                Ok(id)
            })();
            match res {
                Ok(lock_id) => {
                    respond(
                        stream,
                        &Frame::json(MsgType::AcquireLockResp, sid, &AcquireLockResp { lock_id })?,
                        false,
                    )?;
                }
                Err(e) => {
                    respond(
                        stream,
                        &Frame::error(MsgType::AcquireLockResp, sid, "ERR_LOCK", format!("{e:#}")),
                        false,
                    )?;
                }
            }
        }
        MsgType::ReleaseLock => {
            let req: ReleaseLockReq = frame.decode_json()?;
            ctrl.held_locks.lock_ok().remove(&req.lock_id);
            respond(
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
        MsgType::CheckNames => {
            let reply = match fs_ops::check_names(&policy, &frame.payload, session_cancel) {
                Ok(()) => Frame {
                    msg_type: MsgType::CheckNamesResp,
                    stream_id: sid,
                    flags: FLAG_EOS,
                    payload: Vec::new(),
                },
                Err(e) => Frame::error(MsgType::CheckNamesResp, sid, "ERR_NAMES", format!("{e:#}")),
            };
            respond(stream, &reply, false)?;
        }
        MsgType::BatchValidate => {
            let req = BatchValidateReq::decode(&frame.payload)?;
            state.set_activity(format!("正在批量校验 {} 项文件状态", req.items.len()));
            let check_names = frame.flags & FLAG_CHECK_NAMES != 0;
            let result = fs_ops::batch_validate(&policy, &req).and_then(|resp| {
                if check_names && resp.mismatches.is_empty() {
                    fs_ops::check_validation_names(&policy, &req, session_cancel)?;
                }
                Ok(resp)
            });
            match result {
                Ok(resp) => {
                    let mut reply = Frame::json(MsgType::BatchValidateResp, sid, &resp)?;
                    if check_names && resp.mismatches.is_empty() {
                        reply.flags |= FLAG_CHECK_NAMES;
                    }
                    respond(stream, &reply, true)?;
                }
                Err(e) => {
                    respond(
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
            match ctrl
                .check_writers()
                .and_then(|_| fs_ops::batch_mkdir(&policy, &req))
            {
                Ok(outcomes) => {
                    respond(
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
                    respond(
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
            match ctrl
                .check_writers()
                .and_then(|_| fs_ops::batch_move(&policy, &req))
            {
                Ok(outcomes) => {
                    respond(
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
                    respond(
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
            match ctrl
                .check_writers()
                .and_then(|_| fs_ops::batch_delete(&policy, &req, session_cancel))
            {
                Ok(outcomes) => {
                    respond(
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
                    respond(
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
            respond(
                stream,
                &Frame::json(MsgType::FlushVolumesResp, sid, &resp)?,
                false,
            )?;
            state.set_activity("同步完成，等待主控端操作");
        }
        _ => {
            respond(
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

    if ctrl.cancel.load(Relaxed) {
        return;
    }
    if auth.lane_kind == LaneKind::ResumeControl {
        // Wake the old reader even if only one direction of TCP failed.
        let sockets = ctrl.sockets.lock_ok();
        if ctrl.resume_control.try_send(stream).is_ok()
            && let Some(old) = sockets.get(&0)
        {
            let _ = old.shutdown(std::net::Shutdown::Both);
        }
        return;
    }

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

    if let Ok(socket) = stream.try_clone_socket() {
        transport::tune_socket(&socket, true);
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
            MsgType::StreamRelease => {
                ctrl.receipts
                    .lock_ok()
                    .retain(|(id, r)| *id != frame.stream_id || Arc::strong_count(r) > 1);
                Ok(())
            }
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

/// Read ahead while staged files are verified, published and acknowledged.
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
        ctrl.check_writers()?;
        policy.require_writable()?;
        let root = policy.authorize_root(&init.root_path, false)?;
        if !root.exists() {
            ensure!(!init.retry, "重试时目标根目录已消失，请重新比较");
            fs::create_dir_all(&root)?;
        }
        // Pre-create all referenced directories once to avoid per-file stat overhead
        for rel_dir in &init.dirs {
            if !rel_dir.is_empty() {
                let full_dir = policy.resolve_rel(&root, rel_dir, false)?;
                if !full_dir.exists() {
                    ensure!(!init.retry, "重试时目标目录已消失，请重新比较");
                    fs::create_dir_all(&full_dir)?;
                }
                ensure!(
                    full_dir.is_dir(),
                    "目标路径不是目录：{}",
                    full_dir.display()
                );
            }
        }
        Ok(root)
    })() {
        Ok(r) => r,
        Err(e) => {
            let _ = write_frame(
                stream,
                &Frame::error(MsgType::FileAck, sid, "ERR_PUT_INIT", format!("{e:#}")),
                false,
            );
            return Err(e);
        }
    };

    state.set_activity("正在接收小文件");
    let receipt = match ctrl.receipt(sid, init.retry) {
        Ok(receipt) => receipt,
        Err(e) => {
            write_frame(
                stream,
                &Frame::error(MsgType::FileAck, sid, "ERR_RECEIPT", format!("{e:#}")),
                false,
            )?;
            return Err(e);
        }
    };
    // Reconnects wake any superseded lane and serialize with in-progress writes.
    let (_attempt, mut saved) = receipt.claim(stream)?;
    let replays: std::collections::HashSet<_> = saved.keys().copied().collect();
    let (tx, rx) = crossbeam_channel::unbounded::<stream::Ready>();
    #[cfg(test)]
    let socket = stream.try_clone_socket()?;
    stream::duplex(
        stream,
        move |mut input, stopped| {
            let mut metadata = 0usize;
            let mut seen = std::collections::HashSet::new();
            while !ctrl.cancel.load(Relaxed) {
                let frame = read_frame(&mut input)?;
                ensure!(
                    frame.stream_id == sid
                        && frame.msg_type == MsgType::SmallFile
                        && matches!(frame.flags, 0 | FLAG_EOS),
                    "期望联机文件记录"
                );
                if frame.is_eos() {
                    ensure!(frame.payload.is_empty(), "联机文件流结束标志无效");
                    return Ok(());
                }
                let space = state.buffer.reserve(frame.payload.len(), stopped)?;
                let file = decode_stream_file(&frame.payload)?;
                state.bytes_recv.fetch_add(file.data.len() as u64, Relaxed);
                // Bound journal storage independently of payload and file count.
                metadata += 128 + file.name.len();
                ensure!(metadata <= MAX_STREAM_METADATA, "联机文件元数据过大");
                ensure!(seen.insert(file.op_id), "联机文件编号重复");
                tx.send((space, file))
                    .map_err(|_| anyhow::anyhow!("文件写入已停止"))?;
            }
            bail!("会话已取消")
        },
        |mut output, stopped| {
            let mut detail_budget = 16 * 1024usize;
            let mut output = std::io::BufWriter::new(&mut output);
            fs_ops::stage_stream(
                rx,
                |file| {
                    ensure!(
                        !stopped.load(Relaxed) && !ctrl.cancel.load(Relaxed),
                        "联机数据流已停止"
                    );
                    if replays.contains(&file.op_id) {
                        return Ok(None);
                    }
                    fs_ops::prepare_upload(&state.security_policy(), &root, file, &init).map(Some)
                },
                |files| {
                    ensure!(!stopped.load(Relaxed), "联机数据流已停止");
                    if let Err(e) = ctrl.check_writers() {
                        let _ = write_frame(
                            &mut output,
                            &Frame::error(MsgType::FileAck, sid, "ERR_LOCK", format!("{e:#}")),
                            false,
                        );
                        return Err(e);
                    }
                    let current = state.security_policy();
                    if let Err(e) = current.require_writable() {
                        let _ = write_frame(
                            &mut output,
                            &Frame::error(MsgType::FileAck, sid, "ERR_READ_ONLY", format!("{e:#}")),
                            false,
                        );
                        return Err(e);
                    }
                    let ids: Vec<_> = files.iter().map(|entry| entry.file.op_id).collect();
                    let fresh = ids.iter().filter(|id| !replays.contains(id)).count();
                    ensure!(
                        saved.len() + fresh <= MAX_STREAM_METADATA / 128,
                        "联机文件提交记录过多"
                    );
                    let writes =
                        fs_ops::publish_ready(files, init.verify, true, |file, tmp, rel| {
                            fs_ops::publish_stage(
                                &current,
                                &root,
                                &rel,
                                tmp,
                                init.expected.contains_key(&file.op_id),
                                init.expected.get(&file.op_id),
                                init.deletion,
                                &init.version_folder,
                                init.version_style,
                                &init.timestamp_tag,
                                init.retain,
                                &ctrl.cancel,
                            )
                        });
                    for (op_id, result) in writes {
                        let mut outcome = match result {
                            Ok((sec, nsec, fid, archive)) => BatchOpOutcome {
                                archive: archive.receipt,
                                op_id,
                                ok: true,
                                skipped: false,
                                error: archive.warning,
                                published_mtime_sec: sec,
                                published_mtime_nsec: nsec,
                                published_file_id: fid,
                            },
                            Err(e) => BatchOpOutcome {
                                archive: None,
                                op_id,
                                ok: false,
                                skipped: false,
                                error: format!("{e:#}"),
                                published_mtime_sec: 0,
                                published_mtime_nsec: 0,
                                published_file_id: 0,
                            },
                        };
                        if outcome.error.len() > detail_budget {
                            outcome.error = if outcome.ok {
                                "已写入，清理失败"
                            } else {
                                "写入失败"
                            }
                            .into();
                        } else {
                            detail_budget -= outcome.error.len();
                        }
                        if outcome.ok {
                            state.items_processed.fetch_add(1, Relaxed);
                        }
                        saved.insert(
                            op_id,
                            Frame {
                                msg_type: MsgType::FileAck,
                                flags: 0,
                                stream_id: sid,
                                payload: encode_file_ack(&outcome),
                            },
                        );
                    }
                    // Journal every completed publication before sending any reply.
                    #[cfg(test)]
                    {
                        let mut drop_frame = state.drop_frame.lock_ok();
                        if *drop_frame == Some(MsgType::SmallFile) {
                            return Ok(());
                        }
                        if *drop_frame == Some(MsgType::FileAck) {
                            *drop_frame = None;
                            socket.shutdown(std::net::Shutdown::Both)?;
                            bail!("测试连接中断");
                        }
                    }
                    for op_id in ids {
                        queue_payload(
                            &mut output,
                            MsgType::FileAck,
                            0,
                            sid,
                            &saved[&op_id].payload,
                            false,
                        )?;
                    }
                    output.flush()?;
                    Ok(())
                },
            )?;
            #[cfg(test)]
            {
                let mut drop_frame = state.drop_frame.lock_ok();
                if *drop_frame == Some(MsgType::SmallFile) {
                    *drop_frame = None;
                    socket.shutdown(std::net::Shutdown::Both)?;
                    bail!("测试连接中断");
                }
            }
            write_payload(&mut output, MsgType::FileAck, FLAG_EOS, sid, &[], false)
        },
    )
}

fn handle_stream_get(
    stream: &mut PeerStream,
    init_frame: Frame,
    ctrl: &ActiveController,
    state: &ServerConfigState,
) -> Result<()> {
    let policy = state.security_policy();
    let sid = init_frame.stream_id;
    let init: StreamGetInitReq = init_frame.decode_json()?;
    // Include names and the fixed fields of each record.
    let upper_bound = init.files.iter().fold(0u64, |bytes, item| {
        bytes
            .saturating_add(item.expected_size)
            .saturating_add(80 + item.name.len() as u64)
    });
    let mut flow = SendWindow::download(sid, init.window_bytes, upper_bound)?;
    let root = policy.authorize_root(&init.root_path, true)?;
    state.set_activity("正在发送小文件");
    stream::pipe(
        |tx, stopped| {
            for item in &init.files {
                ensure!(!ctrl.cancel.load(Relaxed), "会话已取消");
                let result = (|| -> Result<_> {
                    ensure!(item.expected_size <= 2 << 20, "联机小文件超过大小限制");
                    let space = state
                        .buffer
                        .prefetch(item.expected_size as usize + item.name.len() + 64, stopped)?;
                    let file = (|| -> Result<StreamFile> {
                        let rel_dir = init
                            .dirs
                            .get(item.dir_id as usize)
                            .map(String::as_str)
                            .with_context(|| format!("无效的目录索引：{}", item.dir_id))?;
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
                            item.expected_file_id == 0
                                || item.expected_file_id == fs_ops::meta_file_id(&meta),
                            "来源文件已被替换，请重新比较：{rel}"
                        );
                        ensure!(
                            meta.len() == item.expected_size,
                            "文件大小在读取时发生变化：{rel}"
                        );
                        let mut data = vec![0; item.expected_size as usize];
                        (&f).read_exact(&mut data)?;
                        let after = f.metadata()?;
                        ensure!(
                            after.len() == item.expected_size
                                && after.modified()? == meta.modified()?,
                            "文件大小在读取时发生变化：{rel}"
                        );
                        let digest = XxHash3_128::oneshot(&data).to_le_bytes();
                        let (mtime_sec, mtime_nsec) =
                            fs_ops::system_time_to_sec_nsec(meta.modified()?);
                        #[cfg(unix)]
                        let mode = {
                            use std::os::unix::fs::PermissionsExt;
                            meta.permissions().mode()
                        };
                        #[cfg(not(unix))]
                        let mode = 0u32;
                        Ok(StreamFile {
                            op_id: item.op_id,
                            dir_id: item.dir_id,
                            name: item.name.clone(),
                            mtime_sec,
                            mtime_nsec,
                            mode,
                            xxh3_128: digest,
                            data,
                        })
                    })()?;
                    Ok((space, file))
                })();
                let failed = result.is_err();
                if tx.send(result).is_err() || failed {
                    break;
                }
            }
            Ok(())
        },
        |rx| {
            let mut output = stream::BufferedOutput::new(stream);
            for result in &rx {
                let (_space, file) = match result {
                    Ok(value) => value,
                    Err(e) => {
                        write_frame(
                            &mut output,
                            &Frame::error(MsgType::SmallFile, sid, "ERR_READ", format!("{e:#}")),
                            false,
                        )?;
                        return Err(e);
                    }
                };
                flow.send(
                    &mut output,
                    MsgType::SmallFile,
                    0,
                    &encode_stream_file(&file),
                    !lz4::is_precompressed_name(&file.name),
                )?;
                if rx.is_empty() {
                    output.flush()?;
                }
                state.bytes_sent.fetch_add(file.data.len() as u64, Relaxed);
                state.items_processed.fetch_add(1, Relaxed);
            }
            flow.send(&mut output, MsgType::SmallFile, FLAG_EOS, &[], false)?;
            flow.finish(&mut output)
        },
    )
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
    let receipt = ctrl.receipt(sid, false)?;
    let (_attempt, mut last) = receipt.claim(stream)?;
    if let Some(reply) = last.get(&0) {
        return write_frame(stream, reply, false);
    }
    if let Err(e) = policy.require_writable().and_then(|_| ctrl.check_writers()) {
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
    let existing_size = if init.want_delta {
        fs::symlink_metadata(&target)
            .ok()
            .filter(|m| m.is_file())
            .map_or(0, |m| m.len())
    } else {
        0
    };
    let can_delta = init.want_delta
        && init.replace_existing
        && existing_size >= DELTA_MIN_FILE_SIZE
        && init.size >= DELTA_MIN_FILE_SIZE;
    ensure!(
        !init.fresh || !init.want_delta || can_delta,
        "差分来源已改变"
    );

    // Keep the owned file handle across retries, never reopen a temporary
    // pathname. Dropping an expired or failed transfer cleans up its stage.
    let resume = if init.fresh {
        None
    } else {
        let mut map = ctrl.resumable.lock_ok();
        map.retain(|_, v| v.created.elapsed() < Duration::from_secs(120));
        map.remove(&init.transfer_token).filter(|s| {
            s.target_path == target
                && s.expected_total_size == init.size
                && s.size > 0
                && s.size < init.size
                && s.temp.as_file().metadata().is_ok_and(|m| m.len() == s.size)
        })
    };
    let (mut temp, resume_offset, resume_tail_hash) = if let Some(mut staged) = resume {
        let tail_len = staged.size.min(64 * 1024);
        let mut tail = vec![0; tail_len as usize];
        staged.temp.seek(SeekFrom::Start(staged.size - tail_len))?;
        staged.temp.read_exact(&mut tail)?;
        (
            staged.temp,
            staged.size,
            Some(XxHash3_128::oneshot(&tail).to_le_bytes()),
        )
    } else {
        let parent = target.parent().context("目标缺少父目录")?;
        (
            tempfile::Builder::new()
                .prefix(".shadow-")
                .suffix(".sfs_tmp")
                .tempfile_in(parent)?,
            0,
            None,
        )
    };

    if !init.fresh {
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
    }
    let dst_file = temp.as_file_mut();
    prepare_nocache_before_io(dst_file);

    // Pre-hash existing resumed prefix if resuming
    let mut hasher = XxHash3_128::new();
    let mut written = 0u64;
    if resume_offset > 0 {
        dst_file.rewind()?;
        let mut buf = vec![0u8; 256 * 1024];
        let mut rem = resume_offset;
        while rem > 0 {
            let take = (rem as usize).min(buf.len());
            ensure!(!ctrl.cancel.load(Relaxed), "会话已取消");
            dst_file.read_exact(&mut buf[..take])?;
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
            ensure!(frame.stream_id == sid, "文件传输编号不匹配");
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
                    #[cfg(test)]
                    state.interrupt_once(stream, MsgType::FileDataChunk)?;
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
                        dst_file,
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
            flow::acknowledge(stream, &frame, None)?;
        }
    })();

    let finish = match receive_result {
        Ok(fin) => fin,
        Err(e) => {
            // Hold resumable lock while checking cancel so control-exit cleanup never races.
            let mut map = ctrl.resumable.lock_ok();
            if !ctrl.cancel.load(Relaxed)
                && !init.transfer_token.is_empty()
                && written > 0
                && written < init.size
                && map.len() < 16
            {
                map.insert(
                    init.transfer_token.clone(),
                    StagedResume {
                        temp,
                        target_path: target,
                        created: Instant::now(),
                        size: written,
                        expected_total_size: init.size,
                    },
                );
            }
            return Err(e);
        }
    };

    drop(old_file_for_delta);
    let publish_res: Result<fs_ops::Publication> = (|| {
        ensure!(
            written == finish.total_size && written == init.size,
            "大文件写入长度不匹配（预期 {}，实际 {}）",
            finish.total_size,
            written
        );
        let actual_hash = hasher.finish_128().to_le_bytes();
        ensure!(actual_hash == finish.xxh3_128, "大文件传输后摘要校验不匹配");
        temp.flush()?;
        temp.as_file()
            .set_modified(fs_ops::sec_nsec_to_system_time(
                init.mtime_sec,
                init.mtime_nsec,
            ))?;
        fs_ops::apply_unix_mode(temp.as_file(), init.mode)?;
        temp.as_file().sync_all()?;
        drop_file_page_cache(temp.as_file());
        if init.verify {
            fs_ops::verify_file_stage(temp.as_file_mut(), written, actual_hash, &ctrl.cancel)?;
            drop_file_page_cache(temp.as_file());
        }
        let cur_policy = state.security_policy();
        ctrl.check_writers()?;
        let published = fs_ops::publish_stage(
            &cur_policy,
            &root,
            &init.rel_path,
            temp,
            init.replace_existing,
            init.expected.as_ref(),
            init.deletion,
            &init.version_folder,
            init.version_style,
            &init.timestamp_tag,
            init.retain,
            &ctrl.cancel,
        )?;
        state.items_processed.fetch_add(1, Relaxed);
        Ok(published)
    })();

    let outcome = match publish_res {
        Ok((sec, nsec, fid, archive)) => BatchOpOutcome {
            archive: archive.receipt,
            op_id: 0,
            ok: true,
            skipped: false,
            error: archive.warning,
            published_mtime_sec: sec,
            published_mtime_nsec: nsec,
            published_file_id: fid,
        },
        Err(e) => BatchOpOutcome {
            archive: None,
            op_id: 0,
            ok: false,
            skipped: false,
            error: format!("{e:#}"),
            published_mtime_sec: 0,
            published_mtime_nsec: 0,
            published_file_id: 0,
        },
    };
    let reply = Frame::json(MsgType::PutFileFinishResp, sid, &outcome)?;
    last.insert(0, reply.clone());
    drop(last);
    #[cfg(test)]
    state.interrupt_once(stream, MsgType::PutFileFinishResp)?;
    write_frame(stream, &reply, false)?;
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
    if let DownloadSource::Preview(expected) = &init.source
        && let Err(e) = expected.check_metadata(&meta)
    {
        return write_frame(
            stream,
            &Frame::error(
                MsgType::GetFileInitResp,
                sid,
                "ERR_CHANGE",
                format!("{e:#}"),
            ),
            false,
        );
    }
    if size != init.source.size() || init.offset > size {
        return write_frame(
            stream,
            &Frame::error(
                MsgType::GetFileInitResp,
                sid,
                "ERR_SIZE",
                "远程文件大小与预览不一致",
            ),
            false,
        );
    }
    let (mtime_sec, mtime_nsec) = fs_ops::system_time_to_sec_nsec(meta.modified()?);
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
                file_id: fs_ops::meta_file_id(&meta),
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
    let mut flow = SendWindow::download(sid, init.window_bytes, remaining)?;
    let mut buf = vec![0u8; size.clamp(1, 1024 * 1024) as usize];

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
        if remaining == 0 {
            let end = file.metadata()?;
            if end.len() != size || end.modified()? != meta.modified()? {
                return write_frame(
                    stream,
                    &Frame::error(
                        MsgType::FileDataChunk,
                        sid,
                        "ERR_CHANGE",
                        "远程文件读取期间改变",
                    ),
                    false,
                );
            }
        }
        state.bytes_sent.fetch_add(filled as u64, Relaxed);

        // Adaptive compressibility probe on first 64 KiB block
        if use_lz4 && !probed {
            probed = true;
            let sample = &buf[..filled.min(64 * 1024)];
            if lz4::compress_if_smaller(sample).is_none() {
                use_lz4 = false;
            }
        }

        flow.send(
            stream,
            MsgType::FileDataChunk,
            if remaining == 0 { FLAG_EOS } else { 0 },
            &buf[..filled],
            use_lz4,
        )?;
        #[cfg(test)]
        state.interrupt_once(stream, MsgType::GetFileInitResp)?;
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

    flow.finish(stream)?;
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
