//! Controlled-peer (serving) mTLS 1.3 TCP listener and v2 full-duplex pipelined RPC/Data server.
//!
//! Architecture:
//! - 0-RTT pipelined `DataAuth` on data lanes (client sends `DataAuth` + first transfer frame
//!   in one flight; server authenticates inline without adding an RTT).
//! - Unified full-duplex `TransferOpen` handler: 4-stage concurrent pipeline
//!   (Duplex Net Reader -> Disk Stage Writer + Streaming XxHash3_128 -> Async Flush/Verify/Publish
//!   -> Duplex Net Writer emitting coalesced `CreditGrant` and `FileReceipt`).
//! - Zero-re-read large-file resume: retains open `StageFile`, live `XxHash3_128` state, and
//!   trailing 64 KiB ring buffer in memory across lane retries.
//! - Unified full-duplex `FetchOpen` handler: overlapped disk read-ahead + adaptive LZ4 +
//!   asynchronous `CreditPool` flow control for both small and large files.
use crate::flow::{self, CreditPool};
use crate::fs_ops::{
    self, DELTA_BLOCK_SIZE, DELTA_MIN_FILE_SIZE, PeerStage, SecurityPolicy, apply_modified,
    apply_unix_mode, check_expectation_metadata,
};
use crate::host::PeerHost;
use crate::platform::{
    ExclusiveLock, MutexExt, StageFile, drop_page_cache, open_nofollow, open_read_nofollow,
    open_read_with_meta, prepare_nocache_before_io, sync_file_durable,
};
use crate::stream;
use crate::transport::{self, PeerStream, read_frame_poll};
use anyhow::{Context, Result, bail, ensure};
use sfs_protocol::identity::{AccessScope, DeviceForm, LocalIdentity, PeerOs, PeerStore, SasCode};
use sfs_protocol::lz4;
use sfs_protocol::wire::*;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, File};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use twox_hash::XxHash3_128;

/// Live status displayed on the Controlled Peer (被控端) status card (desktop & Android).
#[derive(Clone, Debug, Default)]
pub struct ServerLiveStatus {
    pub serving: bool,
    pub controller_device_id: String,
    pub controller_name: String,
    pub controller_os: PeerOs,
    pub controller_form: DeviceForm,
    pub controller_addr: String,
    pub current_activity: String,
    pub items_processed: u64,
    pub bytes_sent: u64,
    pub bytes_recv: u64,
    pub active_lanes: u32,
}

/// Incoming pairing request sent to UI for user confirmation.
pub struct IncomingPairPrompt {
    pub peer_device_id: String,
    pub peer_pubkey: [u8; 32],
    pub peer_name: String,
    pub peer_os: PeerOs,
    pub peer_form: DeviceForm,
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

/// Retained in-progress large-file stage enabling zero-re-read resume across lane reconnects.
struct StagedResume {
    temp: StageFile,
    target_path: PathBuf,
    created: Instant,
    written: u64,
    expected_total_size: u64,
    hasher: XxHash3_128,
    tail_64k: Vec<u8>,
}

/// Keeps the last up to 64 KiB of written bytes in memory so resume never seeks/reads disk.
struct TailRing {
    buf: Vec<u8>,
}

impl TailRing {
    fn new() -> Self {
        Self {
            buf: Vec::with_capacity(64 * 1024),
        }
    }

    fn clear(&mut self) {
        self.buf.clear();
    }

    fn push(&mut self, data: &[u8]) {
        const CAP: usize = 64 * 1024;
        if data.len() >= CAP {
            self.buf.clear();
            self.buf.extend_from_slice(&data[data.len() - CAP..]);
        } else {
            let total = self.buf.len() + data.len();
            if total > CAP {
                let drop_n = total - CAP;
                self.buf.drain(..drop_n);
            }
            self.buf.extend_from_slice(data);
        }
    }
}

#[derive(Default)]
struct ControlSlotState {
    closed: bool,
    pending: Option<PeerStream>,
}

/// Thread-safe slot for `ResumeControl` replacement streams.
/// Never drops a newer replacement due to a full bounded(1) channel and wakes
/// `accept_control_replacement` immediately on replacement or session shutdown.
#[derive(Default)]
struct ControlSlot {
    state: Mutex<ControlSlotState>,
    changed: Condvar,
}

impl ControlSlot {
    fn is_closed(&self) -> bool {
        self.state.lock_ok().closed
    }

    fn install(&self, stream: PeerStream) -> std::result::Result<(), PeerStream> {
        let mut st = self.state.lock_ok();
        if st.closed {
            return Err(stream);
        }
        let old = st.pending.replace(stream);
        drop(st);
        if let Some(mut stale) = old {
            stale.shutdown();
        }
        self.changed.notify_all();
        Ok(())
    }

    fn try_take(&self) -> Option<PeerStream> {
        self.state.lock_ok().pending.take()
    }

    fn wait_take(&self, cancel: &AtomicBool, deadline: Instant) -> Option<PeerStream> {
        let mut st = self.state.lock_ok();
        loop {
            if let Some(next) = st.pending.take() {
                return Some(next);
            }
            if st.closed || cancel.load(Relaxed) {
                return None;
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let wait = (deadline - now).min(Duration::from_millis(120));
            st = self
                .changed
                .wait_timeout(st, wait)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    fn close(&self) {
        let mut st = self.state.lock_ok();
        st.closed = true;
        let old = st.pending.take();
        drop(st);
        if let Some(mut stale) = old {
            stale.shutdown();
        }
        self.changed.notify_all();
    }
}

struct ActiveController {
    /// RwLock guarantees mutual exclusion: mutating disk workers hold a shared read guard across
    /// filesystem mutations, so disconnect/reconnect teardown never releases `writer.lock` until
    /// every in-flight `publish_stage` / `batch_delete` / `batch_move` / `batch_mkdir` finishes!
    held_locks: RwLock<HashMap<u64, HeldPeerLock>>,
    receipts: Mutex<VecDeque<(u32, Instant, UploadReceipt)>>,
    evicted_receipts: Mutex<HashSet<u32>>,
    completed_tokens: Mutex<(VecDeque<String>, HashMap<String, BatchOpOutcome>)>,
    device_id: String,
    pubkey: [u8; 32],
    remote_ip: std::net::IpAddr,
    session_token: String,
    cancel: Arc<AtomicBool>,
    /// Per-control-generation cancel flag: tripped on BOTH full session cancel AND `ResumeControl`
    /// handoff so running `ScanTree`/`BatchHash`/`ReadRecord` RPCs abort within milliseconds.
    rpc_cancel: Mutex<Arc<AtomicBool>>,
    next_sock_id: AtomicU64,
    sockets: Mutex<HashMap<u64, TcpStream>>,
    resumable: Mutex<HashMap<String, StagedResume>>,
    control_slot: ControlSlot,
}

impl ActiveController {
    fn abort_all(&self) {
        self.cancel.store(true, Relaxed);
        self.rpc_cancel.lock_ok().store(true, Relaxed);
        self.control_slot.close();
        for (id, sock) in self.sockets.lock_ok().drain() {
            // Keep control socket `0` write-half open so `handle_control_session` can still
            // deliver `MsgType::Disconnect` (preventing a 10s client reconnect stall on shutdown),
            // while shutting down read-half to wake any blocked `read_frame_poll` immediately.
            let how = if id == 0 {
                std::net::Shutdown::Read
            } else {
                std::net::Shutdown::Both
            };
            let _ = sock.shutdown(how);
        }
        self.resumable.lock_ok().clear();
    }

    fn release_all_locks(&self) {
        self.held_locks
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    fn current_rpc_cancel(&self) -> Arc<AtomicBool> {
        self.rpc_cancel.lock_ok().clone()
    }

    fn reset_rpc_cancel(&self) {
        *self.rpc_cancel.lock_ok() = Arc::new(AtomicBool::new(self.cancel.load(Relaxed)));
    }

    fn check_writers_locked(locks: &HashMap<u64, HeldPeerLock>, cancel: &AtomicBool) -> Result<()> {
        ensure!(!cancel.load(Relaxed), "ERR_CANCELLED: 会话已取消");
        for lock in locks.values() {
            lock.verify()
                .context("ERR_LOCK: 远程写入锁已丢失，请重新比较")?;
        }
        Ok(())
    }

    fn check_writers(&self) -> Result<()> {
        let locks = self.held_locks.read().unwrap_or_else(|e| e.into_inner());
        Self::check_writers_locked(&locks, &self.cancel)
    }

    fn find_receipt(&self, sid: u32) -> Option<UploadReceipt> {
        self.receipts
            .lock_ok()
            .iter()
            .find(|(id, _, _)| *id == sid)
            .map(|(_, _, r)| r.clone())
    }

    /// Look up or register a stream receipt. Returns `(receipt, fresh_on_server)`.
    /// When `retry == true` and `sid` was never registered (e.g. stale pooled lane or
    /// 0-RTT `TransferOpen` drop before reaching the server) AND was never evicted,
    /// transparently initializes a fresh receipt instead of aborting with `ERR_RECEIPT`.
    fn receipt(&self, sid: u32, retry: bool) -> Result<(UploadReceipt, bool)> {
        let mut entries = self.receipts.lock_ok();
        if let Some((_, at, receipt)) = entries.iter_mut().find(|(id, _, _)| *id == sid) {
            *at = Instant::now();
            return Ok((receipt.clone(), false));
        }
        if retry && self.evicted_receipts.lock_ok().contains(&sid) {
            bail!("文件提交记录已过期，请重新比较");
        }
        if entries.len() >= 64
            && let Some(index) = entries
                .iter()
                .position(|(_, _, r)| Arc::strong_count(r) == 1)
            && let Some((evicted_sid, _, _)) = entries.remove(index)
        {
            let mut ev = self.evicted_receipts.lock_ok();
            if ev.len() >= 4096 {
                ev.clear();
            }
            ev.insert(evicted_sid);
        }
        ensure!(entries.len() < 64, "联机传输通道过多");
        let receipt = UploadReceipt::default();
        entries.push_back((sid, Instant::now(), receipt.clone()));
        Ok((receipt, true))
    }

    fn sweep_expired_state(&self) {
        self.resumable
            .lock_ok()
            .retain(|_, v| v.created.elapsed() < Duration::from_secs(120));
        let mut entries = self.receipts.lock_ok();
        let mut evicted = Vec::new();
        entries.retain(|(sid, at, r)| {
            let expired = Arc::strong_count(r) == 1 && at.elapsed() >= Duration::from_secs(60);
            if expired {
                evicted.push(*sid);
            }
            !expired
        });
        drop(entries);
        if !evicted.is_empty() {
            let mut ev = self.evicted_receipts.lock_ok();
            if ev.len().saturating_add(evicted.len()) >= 4096 {
                ev.clear();
            }
            ev.extend(evicted);
        }
    }

    fn record_token_completion(&self, token: &str, outcome: BatchOpOutcome) {
        if token.is_empty() {
            return;
        }
        const MAX_TOKENS: usize = 4096;
        let mut guard = self.completed_tokens.lock_ok();
        let (order, map) = &mut *guard;
        if map.contains_key(token) {
            map.insert(token.to_owned(), outcome);
            return;
        }
        while order.len() >= MAX_TOKENS {
            if let Some(old) = order.pop_front() {
                map.remove(&old);
            }
        }
        order.push_back(token.to_owned());
        map.insert(token.to_owned(), outcome);
    }

    fn lookup_token_completion(&self, token: &str) -> Option<BatchOpOutcome> {
        if token.is_empty() {
            return None;
        }
        self.completed_tokens.lock_ok().1.get(token).cloned()
    }
}

pub struct ServerConfigState {
    pub store: Arc<RwLock<PeerStore>>,
    pub buffer: Arc<stream::Buffer>,
    pub fetch_buffer: Arc<stream::Buffer>,
    pub data_dir: PathBuf,
    pub host: Arc<dyn PeerHost>,
    pub status: Mutex<ServerLiveStatus>,
    pub bytes_sent: AtomicU64,
    pub bytes_recv: AtomicU64,
    pub items_processed: AtomicU64,
    pub policy_generation: AtomicU64,
    active_ops: AtomicU32,
    cached_policy: Mutex<(u64, Arc<SecurityPolicy>)>,
    /// Optional fault-injection hook for tests (0 = disabled, otherwise `MsgType as u8`).
    pub drop_frame: AtomicU8,
}

struct ActivityGuard<'a> {
    state: &'a ServerConfigState,
    idle_text: &'static str,
}

impl<'a> ActivityGuard<'a> {
    fn begin(state: &'a ServerConfigState, text: impl Into<String>) -> Self {
        state.active_ops.fetch_add(1, Relaxed);
        state.set_activity(text);
        Self {
            state,
            idle_text: "已连接，等待主控端操作",
        }
    }

    fn finish_with(&mut self, text: &'static str) {
        self.idle_text = text;
    }
}

impl Drop for ActivityGuard<'_> {
    fn drop(&mut self) {
        if self
            .state
            .active_ops
            .fetch_sub(1, std::sync::atomic::Ordering::AcqRel)
            == 1
        {
            let mut st = self.state.status.lock_ok();
            if st.serving {
                st.current_activity = self.idle_text.into();
            }
        }
    }
}

impl ServerConfigState {
    pub fn set_drop_frame(&self, kind: Option<MsgType>) {
        self.drop_frame.store(kind.map_or(0, |k| k as u8), Relaxed);
    }

    fn take_drop_frame(&self, kind: MsgType) -> bool {
        let target = kind as u8;
        self.drop_frame
            .compare_exchange(target, 0, Relaxed, Relaxed)
            .is_ok()
    }

    fn interrupt_once(&self, stream: &PeerStream, kind: MsgType) -> Result<()> {
        if self.take_drop_frame(kind) {
            if let Ok(sock) = stream.try_clone_socket() {
                let _ = sock.shutdown(std::net::Shutdown::Both);
            }
            return Err(std::io::Error::from(std::io::ErrorKind::ConnectionReset).into());
        }
        Ok(())
    }

    pub fn security_policy(&self) -> Arc<SecurityPolicy> {
        let policy_gen = self.policy_generation.load(Relaxed);
        let mut guard = self.cached_policy.lock_ok();
        if guard.0 == policy_gen {
            return guard.1.clone();
        }
        let s = self.store.read().unwrap_or_else(|e| e.into_inner());
        let fresh = Arc::new(SecurityPolicy::new(
            self.data_dir.clone(),
            s.access_scope.clone(),
            s.read_only,
        ));
        *guard = (policy_gen, fresh.clone());
        fresh
    }

    pub fn set_activity(&self, text: impl Into<String>) {
        let mut st = self.status.lock_ok();
        if st.serving {
            st.current_activity = text.into();
        }
    }

    fn begin_activity(&self, text: impl Into<String>) -> ActivityGuard<'_> {
        ActivityGuard::begin(self, text)
    }

    pub fn snapshot_status(&self) -> ServerLiveStatus {
        let mut s = self.status.lock_ok().clone();
        s.bytes_sent = self.bytes_sent.load(Relaxed);
        s.bytes_recv = self.bytes_recv.load(Relaxed);
        s.items_processed = self.items_processed.load(Relaxed);
        s
    }
}

/// Running TCP listener for Peer connections.
pub struct PeerServerHandle {
    pub listen_addr: SocketAddr,
    stop_accept: Arc<AtomicBool>,
    active_controller: Arc<Mutex<Option<Arc<ActiveController>>>>,
    pub state: Arc<ServerConfigState>,
    on_serving_changed: Arc<dyn Fn(bool) + Send + Sync>,
    accept_thread: Option<JoinHandle<()>>,
}

impl PeerServerHandle {
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        bind_port: u16,
        identity: LocalIdentity,
        store: Arc<RwLock<PeerStore>>,
        data_dir: PathBuf,
        host: Arc<dyn PeerHost>,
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
        let (mib, init_policy) = {
            let s = store.read().unwrap_or_else(|e| e.into_inner());
            (
                s.buffer_mib,
                Arc::new(SecurityPolicy::new(
                    data_dir.clone(),
                    s.access_scope.clone(),
                    s.read_only,
                )),
            )
        };
        let state = Arc::new(ServerConfigState {
            buffer: stream::Buffer::new(mib as usize * flow::MIB),
            fetch_buffer: stream::Buffer::new(mib as usize * flow::MIB),
            store,
            data_dir,
            host,
            status: Mutex::new(ServerLiveStatus::default()),
            bytes_sent: AtomicU64::new(0),
            bytes_recv: AtomicU64::new(0),
            items_processed: AtomicU64::new(0),
            policy_generation: AtomicU64::new(0),
            active_ops: AtomicU32::new(0),
            cached_policy: Mutex::new((0, init_policy)),
            drop_frame: AtomicU8::new(0),
        });

        let stop_bg = stop_accept.clone();
        let active_bg = active_controller.clone();
        let state_bg = state.clone();
        let on_serving_bg = on_serving_changed.clone();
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
                    on_serving_bg,
                );
            })?;

        Ok(Self {
            listen_addr,
            stop_accept,
            active_controller,
            state,
            on_serving_changed,
            accept_thread: Some(accept_thread),
        })
    }

    pub fn is_serving(&self) -> bool {
        self.active_controller.lock_ok().is_some()
    }

    pub fn notify_policy_changed(&self) {
        self.state.policy_generation.fetch_add(1, Relaxed);
    }

    pub fn update_policy(&self, read_only: bool, access_scope: AccessScope) {
        {
            let mut s = self.state.store.write().unwrap_or_else(|e| e.into_inner());
            s.read_only = read_only;
            s.access_scope = access_scope;
            let _ = s.save(&self.state.data_dir);
        }
        self.notify_policy_changed();
    }

    pub fn serving_device_id(&self) -> Option<String> {
        self.active_controller
            .lock_ok()
            .as_ref()
            .map(|c| c.device_id.clone())
    }

    pub fn disconnect_controller(&self) {
        let current = self.active_controller.lock_ok().clone();
        self.disconnect_controller_inner(current);
    }

    pub fn disconnect_controller_if(&self, device_id: &str) {
        let current = {
            let slot = self.active_controller.lock_ok();
            slot.as_ref().filter(|c| c.device_id == device_id).cloned()
        };
        if current.is_some() {
            self.disconnect_controller_inner(current);
        }
    }

    fn disconnect_controller_inner(&self, current: Option<Arc<ActiveController>>) {
        if let Some(ctrl) = current {
            // Release all writer locks BEFORE clearing `active_controller` so an immediate
            // reconnect cannot observe `active_controller == None` and fail AcquireLock!
            ctrl.abort_all();
            ctrl.release_all_locks();
            let mut slot = self.active_controller.lock_ok();
            if slot.as_ref().is_some_and(|c| Arc::ptr_eq(c, &ctrl)) {
                *slot = None;
                *self.state.status.lock_ok() = ServerLiveStatus::default();
                (self.on_serving_changed)(false);
            }
        } else {
            let slot = self.active_controller.lock_ok();
            if slot.is_none() {
                *self.state.status.lock_ok() = ServerLiveStatus::default();
            }
        }
    }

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

struct ConnGuard(Arc<AtomicU32>);
impl Drop for ConnGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Relaxed);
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
    const MAX_CONCURRENT_CONNS: u32 = 48;
    const MAX_PREAUTH_CONNS: u32 = 12;
    let live_conns = Arc::new(AtomicU32::new(0));
    let preauth_conns = Arc::new(AtomicU32::new(0));
    while !stop.load(Relaxed) {
        match listener.accept() {
            Ok((sock, peer_addr)) => {
                if live_conns.load(Relaxed) >= MAX_CONCURRENT_CONNS {
                    drop(sock);
                    continue;
                }
                let is_active_ip = active_controller
                    .lock_ok()
                    .as_ref()
                    .is_some_and(|c| c.remote_ip == peer_addr.ip());
                let preauth_guard = if is_active_ip {
                    None
                } else {
                    if preauth_conns.load(Relaxed) >= MAX_PREAUTH_CONNS {
                        drop(sock);
                        continue;
                    }
                    preauth_conns.fetch_add(1, Relaxed);
                    Some(ConnGuard(preauth_conns.clone()))
                };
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
                        let _g = ConnGuard(live_bg);
                        handle_incoming_socket(sock, id, cfg, active, st, ptx, cb, preauth_guard);
                    })
                    .is_err()
                {
                    live_conns.fetch_sub(1, Relaxed);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                #[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
                {
                    use std::os::fd::AsRawFd;
                    let mut pfd = libc::pollfd {
                        fd: listener.as_raw_fd(),
                        events: libc::POLLIN,
                        revents: 0,
                    };
                    unsafe {
                        libc::poll(&mut pfd, 1, 40);
                    }
                }
                #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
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

#[allow(clippy::too_many_arguments)]
fn handle_incoming_socket(
    sock: TcpStream,
    identity: LocalIdentity,
    tls_cfg: Arc<rustls::ServerConfig>,
    active_controller: Arc<Mutex<Option<Arc<ActiveController>>>>,
    state: Arc<ServerConfigState>,
    pair_tx: crossbeam_channel::Sender<IncomingPairPrompt>,
    on_serving_changed: Arc<dyn Fn(bool) + Send + Sync>,
    preauth_guard: Option<ConnGuard>,
) {
    let Ok(mut hs) =
        transport::handshake_server(sock, &identity, tls_cfg, false, Duration::from_secs(10))
    else {
        return;
    };

    // Cap pre-auth first frame to 64 KiB and enforce a strict 5s wall-clock deadline on raw TCP I/O!
    let Ok(first) =
        hs.stream
            .read_frame_capped_deadline(64 * 1024, 64 * 1024, Duration::from_secs(5))
    else {
        return;
    };

    match first.msg_type {
        MsgType::DataAuth => {
            handle_data_lane(
                hs.stream,
                hs.peer_pubkey,
                first,
                active_controller,
                state,
                preauth_guard,
            );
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
                preauth_guard,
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
    identity: Option<same_file::Handle>,
    _guard: Option<ExclusiveLock>,
    created: bool,
    created_parent: bool,
}

impl HeldPeerLock {
    fn acquire(root: &Path, host: &dyn PeerHost) -> Result<Self> {
        host.check_external_lock(root)?;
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
        let (file, created) = match open_nofollow(&path, &mut opts) {
            Ok(file) => (file, true),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                (open_nofollow(&path, opts.create_new(false))?, false)
            }
            Err(e) => return Err(e.into()),
        };
        let identity = same_file::Handle::from_file(file.try_clone()?)?;
        let guard = match ExclusiveLock::acquire(file) {
            Ok(g) => Some(g),
            #[cfg(any(target_os = "android", target_os = "ios"))]
            Err(std::fs::TryLockError::Error(e))
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
                ) =>
            {
                None
            }
            Err(e) => {
                drop(identity);
                // Never unlink `writer.lock` when another writer holds the lock (`WouldBlock`)!
                if created && !matches!(e, std::fs::TryLockError::WouldBlock) {
                    let _ = fs::remove_file(&path);
                    if created_parent {
                        let _ = fs::remove_dir(&parent);
                    }
                }
                return Err(anyhow::Error::new(e))
                    .with_context(|| format!("另一同步任务正在写入远程目录：{}", root.display()));
            }
        };
        let lock = Self {
            path,
            identity: Some(identity),
            _guard: guard,
            created,
            created_parent,
        };
        lock.verify()?;
        Ok(lock)
    }

    fn verify(&self) -> Result<()> {
        let Some(identity) = self.identity.as_ref() else {
            bail!("远程写入锁已释放");
        };
        let file = open_read_nofollow(&self.path)?;
        ensure!(
            file.metadata()?.len() == 0 && &same_file::Handle::from_file(file)? == identity,
            "远程写入锁已被替换或修改：{}",
            self.path.display()
        );
        Ok(())
    }
}

impl Drop for HeldPeerLock {
    fn drop(&mut self) {
        let removable = self.created && self.verify().is_ok();
        #[cfg(unix)]
        {
            // On Unix, unlink BEFORE releasing flock so a concurrent acquirer cannot lock the
            // same inode and have us unlink its live lock file out from under it.
            if removable
                && fs::remove_file(&self.path).is_ok()
                && self.created_parent
                && let Some(parent) = self.path.parent()
            {
                let _ = fs::remove_dir(parent);
            }
            self._guard = None;
            self.identity = None;
        }
        #[cfg(not(unix))]
        {
            // On Windows, release OS handles BEFORE unlink so NTFS never leaves `writer.lock`
            // in delete-pending state (which would fail remove_dir & block immediate re-acquire).
            self._guard = None;
            self.identity = None;
            if removable
                && fs::remove_file(&self.path).is_ok()
                && self.created_parent
                && let Some(parent) = self.path.parent()
            {
                let _ = fs::remove_dir(parent);
            }
        }
    }
}

fn local_max_lanes() -> u8 {
    if cfg!(any(target_os = "android", target_os = "ios")) {
        4
    } else {
        6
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
    mut preauth_guard: Option<ConnGuard>,
) {
    let hello_sid = hello_frame.stream_id;
    let Ok(hello) = hello_frame.decode_json::<HelloMsg>() else {
        return;
    };
    drop(hello_frame);
    if let Err(error) = check_protocol(hello.protocol_version, hello.capabilities) {
        let _ = write_frame(
            &mut stream,
            &Frame::error(
                MsgType::HelloAck,
                hello_sid,
                "ERR_VERSION",
                error.to_string(),
            ),
            false,
        );
        return;
    }

    {
        let guard = active_controller.lock_ok();
        if let Some(cur) = guard.as_ref()
            && cur.device_id != peer_device_id
        {
            let _ = write_frame(
                &mut stream,
                &Frame::error(
                    MsgType::HelloAck,
                    hello_sid,
                    "ERR_BUSY",
                    "远程设备正在与另一台设备联机中",
                ),
                false,
            );
            return;
        }
    }

    let last_policy_gen = state.policy_generation.load(Relaxed);
    let (my_name, is_trusted_auto, read_only, restricted, max_buf_bytes) = {
        let s = state.store.read().unwrap_or_else(|e| e.into_inner());
        let trusted = hello.client_trusts_peer
            && s.auto_accept_trusted
            && s.is_trusted(&peer_device_id, &peer_pubkey);
        (
            s.device_name.clone(),
            trusted,
            s.read_only,
            matches!(s.access_scope, AccessScope::RestrictedRoots { .. }),
            s.buffer_mib.saturating_mul(1024 * 1024),
        )
    };

    let session_token = match generate_session_token() {
        Ok(token) => token,
        Err(error) => {
            let _ = write_frame(
                &mut stream,
                &Frame::error(
                    MsgType::HelloAck,
                    hello_sid,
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
        crate::discovery::DEFAULT_TCP_PORT
    };
    let dialback_addr = SocketAddr::new(remote_addr.ip(), dialback_port).to_string();

    enum RegisterOutcome {
        Registered(Arc<ActiveController>),
        Busy,
        Aborted,
    }

    let register_controller = |stream: &PeerStream, token: String| -> RegisterOutcome {
        let cancel = Arc::new(AtomicBool::new(false));
        let mut initial_socks = HashMap::new();
        if let Ok(s) = stream.try_clone_socket() {
            initial_socks.insert(0, s);
        }
        let ctrl = Arc::new(ActiveController {
            control_slot: ControlSlot::default(),
            held_locks: RwLock::default(),
            receipts: Mutex::default(),
            evicted_receipts: Mutex::default(),
            completed_tokens: Mutex::default(),
            device_id: peer_device_id.clone(),
            pubkey: peer_pubkey,
            remote_ip: remote_addr.ip(),
            session_token: token,
            cancel,
            rpc_cancel: Mutex::new(Arc::new(AtomicBool::new(false))),
            next_sock_id: AtomicU64::new(1),
            sockets: Mutex::new(initial_socks),
            resumable: Mutex::new(HashMap::new()),
        });
        let replaced = {
            let mut slot = active_controller.lock_ok();
            if let Some(prev) = slot.as_ref()
                && prev.device_id != peer_device_id
            {
                return RegisterOutcome::Busy;
            }
            slot.replace(ctrl.clone())
        };
        // Release `active_controller` mutex BEFORE waiting on `prev`'s in-flight disk mutations
        // so `writer.lock` is never dropped while `prev`'s `publish_stage` is still running!
        if let Some(prev) = replaced {
            prev.abort_all();
            prev.release_all_locks();
        }
        // Re-acquire `active_controller` and confirm `ctrl` was not superseded or cancelled
        // while waiting for `prev` to drain, updating `state.status` under `slot` to match
        // `unregister_controller` and `LaneGuard` lock order.
        let mut slot = active_controller.lock_ok();
        if !slot.as_ref().is_some_and(|c| Arc::ptr_eq(c, &ctrl)) {
            return RegisterOutcome::Aborted;
        }
        if ctrl.cancel.load(Relaxed) {
            *slot = None;
            *state.status.lock_ok() = ServerLiveStatus::default();
            on_serving_changed(false);
            return RegisterOutcome::Aborted;
        }
        state.bytes_sent.store(0, Relaxed);
        state.bytes_recv.store(0, Relaxed);
        state.items_processed.store(0, Relaxed);
        {
            let mut st = state.status.lock_ok();
            st.serving = true;
            st.active_lanes = 0;
            st.controller_device_id = peer_device_id.clone();
            st.controller_name = hello.device_name.clone();
            st.controller_os = hello.os;
            st.controller_form = hello.form;
            st.controller_addr = remote_addr.ip().to_string();
            st.current_activity = "已连接，等待主控端操作".into();
        }
        on_serving_changed(true);
        drop(slot);
        RegisterOutcome::Registered(ctrl)
    };

    let unregister_controller = |ctrl: &Arc<ActiveController>| {
        ctrl.abort_all();
        let mut slot = active_controller.lock_ok();
        if slot.as_ref().is_some_and(|c| Arc::ptr_eq(c, ctrl)) {
            *slot = None;
            *state.status.lock_ok() = ServerLiveStatus::default();
            on_serving_changed(false);
        }
    };

    let mut is_trusted_auto = is_trusted_auto;
    if is_trusted_auto {
        // Re-verify trust under the write lock before persisting so a concurrent `forget_trusted`
        // cannot be resurrected by a TOCTOU race between read lock and write lock!
        let mut s = state.store.write().unwrap_or_else(|e| e.into_inner());
        if s.auto_accept_trusted && s.is_trusted(&peer_device_id, &peer_pubkey) {
            s.trust_peer_with_form(
                peer_device_id.clone(),
                &peer_pubkey,
                hello.device_name.clone(),
                hello.os,
                hello.form,
                Some(dialback_addr.clone()),
            );
            let _ = s.save(&state.data_dir);
        } else {
            is_trusted_auto = false;
        }
    }

    let (ctrl, sent_policy_gen) = if is_trusted_auto {
        let ctrl = match register_controller(&stream, session_token.clone()) {
            RegisterOutcome::Registered(ctrl) => ctrl,
            RegisterOutcome::Busy => {
                let _ = write_frame(
                    &mut stream,
                    &Frame::error(
                        MsgType::HelloAck,
                        hello_sid,
                        "ERR_BUSY",
                        "远程设备正在与另一台设备联机中",
                    ),
                    false,
                );
                return;
            }
            RegisterOutcome::Aborted => return,
        };
        // Dekker post-registration check: verify trust is still intact AFTER installing
        // `active_controller` so a concurrent `forget_trusted` that ran right before
        // `register_controller` cannot be bypassed!
        let still_trusted = {
            let s = state.store.read().unwrap_or_else(|e| e.into_inner());
            s.auto_accept_trusted && s.is_trusted(&peer_device_id, &peer_pubkey)
        };
        if !still_trusted {
            unregister_controller(&ctrl);
            let _ = write_frame(
                &mut stream,
                &Frame::error(
                    MsgType::HelloAck,
                    hello_sid,
                    "ERR_AUTH",
                    "对方已撤销信任，请重新配对",
                ),
                false,
            );
            return;
        }
        let ack = HelloAckMsg {
            protocol_version: PROTOCOL_VERSION,
            capabilities: local_capabilities(),
            device_id: identity.device_id.clone(),
            device_name: my_name,
            os: PeerOs::current(),
            form: DeviceForm::current(),
            app_version: env!("CARGO_PKG_VERSION").to_owned(),
            authorized: true,
            read_only,
            restricted,
            session_token,
            max_buffer_bytes: max_buf_bytes,
            max_lanes: local_max_lanes(),
        };
        let sent = Frame::json(MsgType::HelloAck, hello_sid, &ack)
            .is_ok_and(|f| write_frame(&mut stream, &f, false).is_ok());
        if !sent {
            unregister_controller(&ctrl);
            return;
        }
        (ctrl, last_policy_gen)
    } else {
        let ack = HelloAckMsg {
            protocol_version: PROTOCOL_VERSION,
            capabilities: local_capabilities(),
            device_id: identity.device_id.clone(),
            device_name: my_name,
            os: PeerOs::current(),
            form: DeviceForm::current(),
            app_version: env!("CARGO_PKG_VERSION").to_owned(),
            authorized: false,
            read_only,
            restricted,
            session_token: String::new(),
            max_buffer_bytes: max_buf_bytes,
            max_lanes: local_max_lanes(),
        };
        if let Ok(f) = Frame::json(MsgType::HelloAck, hello_sid, &ack) {
            if write_frame(&mut stream, &f, false).is_err() {
                return;
            }
        } else {
            return;
        }

        let Ok(req_frame) =
            stream.read_frame_capped_deadline(64 * 1024, 64 * 1024, Duration::from_secs(10))
        else {
            return;
        };
        if req_frame.msg_type != MsgType::PairRequest {
            return;
        }
        let req_sid = req_frame.stream_id;
        let Ok(pair_req) = req_frame.decode_json::<PairRequestMsg>() else {
            return;
        };
        drop(req_frame);
        let (resp_tx, resp_rx) = crossbeam_channel::bounded(1);
        let expired = Arc::new(AtomicBool::new(false));
        let prompt = IncomingPairPrompt {
            peer_device_id: peer_device_id.clone(),
            peer_pubkey,
            peer_name: pair_req.device_name.clone(),
            peer_os: pair_req.os,
            peer_form: pair_req.form,
            remote_addr,
            sas,
            created: Instant::now(),
            expired: expired.clone(),
            respond: resp_tx,
        };
        if pair_tx.try_send(prompt).is_err() {
            let _ = write_frame(
                &mut stream,
                &Frame::json(
                    MsgType::PairDecision,
                    req_sid,
                    &PairDecisionMsg {
                        accepted: false,
                        read_only: false,
                        restricted: false,
                        session_token: String::new(),
                        reason: "远程设备当前配对队列已满或未处于可配对状态".into(),
                    },
                )
                .unwrap(),
                false,
            );
            return;
        }
        // If this same mTLS-authenticated peer still holds a stale serving session (e.g.
        // rapid `repair_peer` raced the old control teardown), abort it so any 12s replacement
        // wait releases immediately and the user sees the re-pair prompt instead of a busy stall.
        let stale_same = {
            let slot = active_controller.lock_ok();
            slot.as_ref()
                .filter(|c| c.device_id == peer_device_id && c.pubkey == peer_pubkey)
                .cloned()
        };
        if let Some(old_ctrl) = stale_same {
            old_ctrl.abort_all();
        }

        let pair_deadline = Instant::now() + Duration::from_secs(60);
        let reply = loop {
            let remaining = pair_deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                expired.store(true, Relaxed);
                let _ = write_frame(
                    &mut stream,
                    &Frame::json(
                        MsgType::PairDecision,
                        req_sid,
                        &PairDecisionMsg {
                            accepted: false,
                            read_only: false,
                            restricted: false,
                            session_token: String::new(),
                            reason: "配对确认超时，对方未响应".into(),
                        },
                    )
                    .unwrap(),
                    false,
                );
                return;
            }
            match resp_rx.recv_timeout(remaining.min(Duration::from_millis(200))) {
                Ok(r) => break r,
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                    if !stream.is_idle_alive() {
                        expired.store(true, Relaxed);
                        return;
                    }
                }
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                    expired.store(true, Relaxed);
                    let _ = write_frame(
                        &mut stream,
                        &Frame::json(
                            MsgType::PairDecision,
                            req_sid,
                            &PairDecisionMsg {
                                accepted: false,
                                read_only: false,
                                restricted: false,
                                session_token: String::new(),
                                reason: "配对确认已取消".into(),
                            },
                        )
                        .unwrap(),
                        false,
                    );
                    return;
                }
            }
        };

        if !reply.accepted {
            let _ = write_frame(
                &mut stream,
                &Frame::json(
                    MsgType::PairDecision,
                    req_sid,
                    &PairDecisionMsg {
                        accepted: false,
                        read_only: false,
                        restricted: false,
                        session_token: String::new(),
                        reason: "远程设备拒绝了本次联机请求".into(),
                    },
                )
                .unwrap(),
                false,
            );
            return;
        }

        // Verify peer socket is still alive before registering controller or mutating trust/policy.
        if !stream.is_idle_alive() {
            expired.store(true, Relaxed);
            return;
        }

        let ctrl = match register_controller(&stream, session_token.clone()) {
            RegisterOutcome::Registered(ctrl) => ctrl,
            RegisterOutcome::Busy => {
                let _ = write_frame(
                    &mut stream,
                    &Frame::json(
                        MsgType::PairDecision,
                        req_sid,
                        &PairDecisionMsg {
                            accepted: false,
                            read_only: false,
                            restricted: false,
                            session_token: String::new(),
                            reason: "远程设备正在与另一台设备联机中".into(),
                        },
                    )
                    .unwrap(),
                    false,
                );
                return;
            }
            RegisterOutcome::Aborted => return,
        };
        let (prev_read_only, prev_access_scope, prev_trusted) = {
            let mut s = state.store.write().unwrap_or_else(|e| e.into_inner());
            let snapshot = (
                s.read_only,
                s.access_scope.clone(),
                s.trusted.get(&peer_device_id).cloned(),
            );
            s.read_only = reply.read_only;
            s.access_scope = reply.access_scope.clone();
            if reply.remember_trust {
                s.trust_peer_with_form(
                    peer_device_id.clone(),
                    &peer_pubkey,
                    pair_req.device_name,
                    pair_req.os,
                    pair_req.form,
                    Some(dialback_addr),
                );
            }
            snapshot
        };
        let decision_policy_gen = state.policy_generation.fetch_add(1, Relaxed) + 1;
        let restricted_now = matches!(reply.access_scope, AccessScope::RestrictedRoots { .. });
        let sent = Frame::json(
            MsgType::PairDecision,
            req_sid,
            &PairDecisionMsg {
                accepted: true,
                read_only: reply.read_only,
                restricted: restricted_now,
                session_token,
                reason: String::new(),
            },
        )
        .is_ok_and(|f| write_frame(&mut stream, &f, false).is_ok());
        if !sent {
            {
                let mut s = state.store.write().unwrap_or_else(|e| e.into_inner());
                s.read_only = prev_read_only;
                s.access_scope = prev_access_scope;
                match prev_trusted {
                    Some(entry) => {
                        s.trusted.insert(peer_device_id.clone(), entry);
                    }
                    None => {
                        s.trusted.remove(&peer_device_id);
                    }
                }
            }
            state.policy_generation.fetch_add(1, Relaxed);
            ctrl.abort_all();
            ctrl.release_all_locks();
            unregister_controller(&ctrl);
            return;
        }
        {
            let s = state.store.read().unwrap_or_else(|e| e.into_inner());
            let _ = s.save(&state.data_dir);
        }
        (ctrl, decision_policy_gen)
    };

    // Control session is now authenticated; release pre-auth concurrency slot!
    drop(preauth_guard.take());

    // --- Main Control RPC Loop ---
    let mut seen_policy_gen = sent_policy_gen;
    // Override the short 15s handshake write timeout so streaming ScanTree / BatchHash / StatusEvent
    // replies survive transient Wi-Fi backpressure without spurious disconnects.
    let _ = stream.set_write_timeout(Some(Duration::from_secs(60)));
    let mut last_rpc_receipt: Option<(u32, Frame, bool)> = None;
    let mut next_lock_id = 1u64;
    let mut last_sweep = Instant::now();

    let send_disconnect_and_close = |stream: &mut PeerStream| {
        let _ = stream.set_write_timeout(Some(Duration::from_millis(100)));
        let _ = write_frame(
            stream,
            &Frame {
                msg_type: MsgType::Disconnect,
                flags: FLAG_EOS,
                stream_id: 0,
                payload: Vec::new(),
            },
            false,
        );
        stream.shutdown();
    };

    loop {
        if ctrl.cancel.load(Relaxed) {
            send_disconnect_and_close(&mut stream);
            break;
        }

        let cur_gen = state.policy_generation.load(Relaxed);
        if cur_gen != seen_policy_gen {
            let s = state.store.read().unwrap_or_else(|e| e.into_inner());
            let ev = StatusEventMsg {
                read_only: s.read_only,
                access_scope: s.access_scope.clone(),
                message: if s.read_only {
                    "对端已切换为只读模式".into()
                } else {
                    "对端权限配置已更新".into()
                },
            };
            drop(s);
            if let Ok(f) = Frame::json(MsgType::StatusEvent, 0, &ev) {
                if write_frame(&mut stream, &f, false).is_err() {
                    stream.shutdown();
                    if let Some(next) = accept_control_replacement(&ctrl) {
                        stream = next;
                        seen_policy_gen = u64::MAX;
                        continue;
                    }
                    break;
                }
                seen_policy_gen = cur_gen;
            }
        }

        let frame = match read_frame_poll(
            &mut stream,
            Duration::from_millis(120),
            Duration::from_secs(30),
        ) {
            Ok(Some(f)) => f,
            Ok(None) => {
                if last_sweep.elapsed() >= Duration::from_secs(10) {
                    last_sweep = Instant::now();
                    ctrl.sweep_expired_state();
                }
                if let Some(next) = ctrl.control_slot.try_take() {
                    stream.shutdown();
                    install_control_socket(&ctrl, &next);
                    ctrl.reset_rpc_cancel();
                    let _ = next.set_write_timeout(Some(Duration::from_secs(60)));
                    stream = next;
                    seen_policy_gen = u64::MAX;
                }
                continue;
            }
            Err(_) => {
                if ctrl.cancel.load(Relaxed) {
                    send_disconnect_and_close(&mut stream);
                    break;
                }
                stream.shutdown();
                if let Some(next) = accept_control_replacement(&ctrl) {
                    stream = next;
                    seen_policy_gen = u64::MAX;
                    continue;
                }
                break;
            }
        };

        if frame.msg_type == MsgType::Disconnect {
            break;
        }

        let sid = frame.stream_id;
        if let Some((last_id, reply, compress)) = &last_rpc_receipt
            && *last_id == sid
        {
            if write_frame(&mut stream, reply, *compress).is_err() {
                stream.shutdown();
                if let Some(next) = accept_control_replacement(&ctrl) {
                    stream = next;
                    seen_policy_gen = u64::MAX;
                    continue;
                }
                break;
            }
            continue;
        }

        let res = dispatch_control_rpc(
            &mut stream,
            frame,
            &ctrl,
            &state,
            &mut next_lock_id,
            &mut last_rpc_receipt,
        );
        if res.is_err() {
            stream.shutdown();
            if let Some(next) = accept_control_replacement(&ctrl) {
                stream = next;
                seen_policy_gen = u64::MAX;
                continue;
            }
            break;
        }
    }

    stream.shutdown();
    ctrl.abort_all();
    ctrl.release_all_locks();
    unregister_controller(&ctrl);
}

fn install_control_socket(ctrl: &ActiveController, stream: &PeerStream) {
    if let Ok(sock) = stream.try_clone_socket() {
        ctrl.sockets.lock_ok().insert(0, sock);
    }
}

fn accept_control_replacement(ctrl: &ActiveController) -> Option<PeerStream> {
    if ctrl.cancel.load(Relaxed) {
        return None;
    }
    let deadline = Instant::now() + Duration::from_secs(12);
    let next = ctrl.control_slot.wait_take(&ctrl.cancel, deadline)?;
    let _ = next.set_write_timeout(Some(Duration::from_secs(60)));
    install_control_socket(ctrl, &next);
    ctrl.reset_rpc_cancel();
    Some(next)
}

fn dispatch_control_rpc(
    stream: &mut PeerStream,
    frame: Frame,
    ctrl: &ActiveController,
    state: &ServerConfigState,
    next_lock_id: &mut u64,
    last_rpc_receipt: &mut Option<(u32, Frame, bool)>,
) -> Result<()> {
    let sid = frame.stream_id;
    let init_policy_gen = state.policy_generation.load(Relaxed);
    let policy = state.security_policy();
    let rpc_cancel = ctrl.current_rpc_cancel();
    let session_cancel = rpc_cancel.as_ref();
    let make_policy_check = |root_path: String, need_write: bool| {
        let last_gen = AtomicU64::new(init_policy_gen);
        move || -> Result<()> {
            let cur_gen = state.policy_generation.load(Relaxed);
            if cur_gen != last_gen.load(Relaxed) {
                let pol = state.security_policy();
                if need_write {
                    pol.require_writable()?;
                }
                pol.authorize_root(&root_path, true)
                    .map_err(|e| anyhow::anyhow!("ERR_AUTH: {e:#}"))?;
                last_gen.store(cur_gen, Relaxed);
            }
            Ok(())
        }
    };

    let mut respond = |stream: &mut PeerStream, reply: &Frame, allow_lz4: bool| -> Result<()> {
        let superseded = session_cancel.load(Relaxed) && !ctrl.cancel.load(Relaxed);
        // Always cache committed non-error replies (e.g. AcquireLock / BatchDelete / BatchMove)
        // so ResumeControl retries replay the true receipt without double-executing mutations;
        // suppress only error frames produced while superseded so read-only RPCs re-run cleanly.
        if !(superseded && reply.is_error()) {
            *last_rpc_receipt = Some((sid, reply.clone(), allow_lz4));
        }
        if superseded {
            return Err(std::io::Error::from(std::io::ErrorKind::ConnectionAborted).into());
        }
        state.interrupt_once(stream, reply.msg_type)?;
        write_frame(stream, reply, allow_lz4)
    };

    match frame.msg_type {
        MsgType::Ping => {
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
        MsgType::GetRoots => {
            let dev_name = state
                .store
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .device_name
                .clone();
            let mut resp = fs_ops::collect_roots(&policy, &dev_name, state.host.as_ref());
            if !frame.payload.is_empty()
                && let Ok(mut first) = serde_json::from_slice::<ListDirReq>(&frame.payload)
            {
                if first.path.is_empty() {
                    first.path = resp.default_path.clone();
                }
                if let Ok(page) = fs_ops::list_directory(&policy, &first) {
                    resp.first_page = Some(page);
                }
            }
            respond(
                stream,
                &Frame::json(MsgType::GetRootsResp, sid, &resp)?,
                true,
            )?;
        }
        MsgType::ListDir => {
            let req: ListDirReq = frame.decode_json()?;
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
            match fs_ops::create_directory(&policy, &req) {
                Ok(resp) => {
                    respond(stream, &Frame::json(MsgType::MkdirResp, sid, &resp)?, false)?;
                }
                Err(e) => {
                    let code = if crate::platform::is_disk_full_error(&e) {
                        "ERR_DISK_FULL"
                    } else {
                        "ERR_MKDIR"
                    };
                    respond(
                        stream,
                        &Frame::error(
                            MsgType::MkdirResp,
                            sid,
                            code,
                            crate::platform::format_item_error(&e, ctrl.cancel.load(Relaxed)),
                        ),
                        false,
                    )?;
                }
            }
        }
        MsgType::ProbeRoot => {
            let req: ProbeRootReq = frame.decode_json()?;
            match fs_ops::probe_root(&policy, &req, state.host.as_ref()) {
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
                        &Frame::error(
                            MsgType::StatPathResp,
                            sid,
                            "ERR_STAT",
                            crate::platform::format_remote_read_error(&e),
                        ),
                        false,
                    )?;
                }
            }
        }
        MsgType::ScanTree => {
            *last_rpc_receipt = None;
            let req: ScanTreeReq = frame.decode_json()?;
            let mut activity = state.begin_activity("正在扫描远程目录");
            let check_pol = make_policy_check(req.root_path.clone(), false);
            let mut scan_chunks: u64 = 0;
            let res = fs_ops::scan_tree_streaming(
                &policy,
                &req,
                state.host.as_ref(),
                session_cancel,
                &check_pol,
                |batches| {
                    ensure!(!session_cancel.load(Relaxed), "会话已取消");
                    let chunk_items: u64 = batches.iter().map(|b| b.entries.len() as u64).sum();
                    if chunk_items > 0 {
                        state.items_processed.fetch_add(chunk_items, Relaxed);
                    }
                    scan_chunks += 1;
                    if scan_chunks.is_multiple_of(8)
                        && let Some(rel) = batches
                            .iter()
                            .rev()
                            .find_map(|b| (!b.rel_path.is_empty()).then_some(b.rel_path.as_str()))
                    {
                        state.set_activity(format!("正在扫描目录 {rel}"));
                    }
                    let payload = encode_scan_chunk(&batches);
                    write_payload(stream, MsgType::ScanChunk, 0, sid, &payload, true)?;
                    state.interrupt_once(stream, MsgType::ScanChunk)
                },
            );
            match res {
                Ok(()) => {
                    write_payload(stream, MsgType::ScanChunk, FLAG_EOS, sid, &[], false)?;
                    activity.finish_with("扫描完成，等待主控端操作");
                }
                Err(e) => {
                    let msg = format!("{e:#}");
                    let code = if msg.starts_with("ERR_AUTH:") {
                        "ERR_AUTH"
                    } else {
                        "ERR_SCAN"
                    };
                    write_frame(
                        stream,
                        &Frame::error(MsgType::ScanChunk, sid, code, msg),
                        false,
                    )?;
                }
            }
        }
        MsgType::BatchHash => {
            *last_rpc_receipt = None;
            let req: BatchHashReq = frame.decode_json()?;
            let mut activity =
                state.begin_activity(format!("正在校验 {} 个文件内容摘要", req.items.len()));
            let check_pol = make_policy_check(req.root_path.clone(), false);
            let res = fs_ops::compute_batch_hashes(
                &policy,
                &req,
                state.host.as_ref(),
                session_cancel,
                &check_pol,
                |items| {
                    ensure!(!session_cancel.load(Relaxed), "会话已取消");
                    state.interrupt_once(stream, MsgType::HashChunk)?;
                    let payload = encode_hash_chunk(&items);
                    write_payload(stream, MsgType::HashChunk, 0, sid, &payload, true)
                },
            );
            match res {
                Ok(()) => {
                    write_payload(stream, MsgType::HashChunk, FLAG_EOS, sid, &[], false)?;
                    activity.finish_with("摘要校验完成，等待主控端操作");
                }
                Err(e) => {
                    let msg = format!("{e:#}");
                    let code = if msg.starts_with("ERR_AUTH:") {
                        "ERR_AUTH"
                    } else {
                        "ERR_HASH"
                    };
                    write_frame(
                        stream,
                        &Frame::error(MsgType::HashChunk, sid, code, msg),
                        false,
                    )?;
                }
            }
        }
        MsgType::ReadRecord => {
            let req: ReadRecordReq = frame.decode_json()?;
            let check_pol = make_policy_check(req.root_path.clone(), false);
            match fs_ops::read_record(&policy, &req, session_cancel, &check_pol) {
                Ok(payload) => {
                    respond(
                        stream,
                        &Frame {
                            msg_type: MsgType::ReadRecordResp,
                            flags: FLAG_EOS,
                            stream_id: sid,
                            payload,
                        },
                        true,
                    )?;
                }
                Err(e) => {
                    let msg = format!("{e:#}");
                    let code = if msg.starts_with("ERR_AUTH:") {
                        "ERR_AUTH"
                    } else {
                        "ERR_RECORD"
                    };
                    respond(
                        stream,
                        &Frame::error(MsgType::ReadRecordResp, sid, code, msg),
                        false,
                    )?;
                }
            }
        }
        MsgType::AcquireLock => {
            let req: AcquireLockReq = frame.decode_json()?;
            let res = (|| -> Result<u64> {
                policy.require_writable()?;
                let root = policy.ensure_root_dir_nofollow(&req.root_path)?;
                let lock = HeldPeerLock::acquire(&root, state.host.as_ref())?;
                let id = *next_lock_id;
                *next_lock_id += 1;
                ctrl.held_locks
                    .write()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(id, lock);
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
            ctrl.held_locks
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&req.lock_id);
            respond(
                stream,
                &Frame {
                    msg_type: MsgType::ReleaseLock,
                    flags: FLAG_EOS,
                    stream_id: sid,
                    payload: Vec::new(),
                },
                false,
            )?;
        }
        MsgType::BatchValidate => {
            let req = BatchValidateReq::decode(&frame.payload)?;
            let check_names = frame.flags & FLAG_CHECK_NAMES != 0;
            let _activity =
                state.begin_activity(format!("正在预检 {} 个远程条目", req.items.len()));
            let check_pol = make_policy_check(req.root_path.clone(), false);
            let res = (|| -> Result<BatchValidateResp> {
                let resp = fs_ops::batch_validate(&policy, &req, session_cancel, &check_pol)?;
                ensure!(!session_cancel.load(Relaxed), "操作已取消");
                check_pol()?;
                if check_names && resp.mismatches.is_empty() {
                    fs_ops::check_validation_names(&policy, &req, session_cancel)?;
                }
                Ok(resp)
            })();
            match res {
                Ok(resp) => {
                    let mut reply = Frame::json(MsgType::BatchValidateResp, sid, &resp)?;
                    reply.flags = FLAG_EOS | if check_names { FLAG_CHECK_NAMES } else { 0 };
                    respond(stream, &reply, true)?;
                }
                Err(e) => {
                    let msg = format!("{e:#}");
                    let code = if msg.starts_with("ERR_AUTH:") {
                        "ERR_AUTH"
                    } else {
                        "ERR_VALIDATE"
                    };
                    respond(
                        stream,
                        &Frame::error(MsgType::BatchValidateResp, sid, code, msg),
                        false,
                    )?;
                }
            }
        }
        MsgType::CheckNames => match fs_ops::check_names(&policy, &frame.payload, session_cancel) {
            Ok(()) => {
                respond(
                    stream,
                    &Frame {
                        msg_type: MsgType::CheckNamesResp,
                        flags: FLAG_EOS,
                        stream_id: sid,
                        payload: Vec::new(),
                    },
                    false,
                )?;
            }
            Err(e) => {
                respond(
                    stream,
                    &Frame::error(MsgType::CheckNamesResp, sid, "ERR_NAMES", format!("{e:#}")),
                    false,
                )?;
            }
        },
        MsgType::BatchMkdir => {
            let req: BatchMkdirReq = frame.decode_json()?;
            let _activity =
                state.begin_activity(format!("正在批量创建 {} 个目录", req.rel_dirs.len()));
            let check_pol = make_policy_check(req.root_path.clone(), true);
            let res = {
                let locks = ctrl.held_locks.read().unwrap_or_else(|e| e.into_inner());
                ActiveController::check_writers_locked(&locks, &ctrl.cancel)
                    .and_then(|_| fs_ops::batch_mkdir(&policy, &req, &check_pol))
            };
            match res {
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
                    let msg = crate::platform::format_item_error(&e, ctrl.cancel.load(Relaxed));
                    let code = if crate::platform::is_disk_full_error(&e) {
                        "ERR_DISK_FULL"
                    } else if msg.starts_with("ERR_READ_ONLY:") {
                        "ERR_READ_ONLY"
                    } else if msg.starts_with("ERR_AUTH:") {
                        "ERR_AUTH"
                    } else {
                        "ERR_MKDIR"
                    };
                    respond(
                        stream,
                        &Frame::error(MsgType::BatchMkdirResp, sid, code, msg),
                        false,
                    )?;
                }
            }
        }
        MsgType::BatchMove => {
            let req: BatchMoveReq = frame.decode_json()?;
            let _activity = state.begin_activity(format!("正在批量移动 {} 项", req.items.len()));
            let check_pol = make_policy_check(req.root_path.clone(), true);
            let res = {
                let locks = ctrl.held_locks.read().unwrap_or_else(|e| e.into_inner());
                ActiveController::check_writers_locked(&locks, &ctrl.cancel)
                    .and_then(|_| fs_ops::batch_move(&policy, &req, &ctrl.cancel, &check_pol))
            };
            match res {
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
                    let msg = crate::platform::format_item_error(&e, ctrl.cancel.load(Relaxed));
                    let code = if crate::platform::is_disk_full_error(&e) {
                        "ERR_DISK_FULL"
                    } else if msg.starts_with("ERR_READ_ONLY:") {
                        "ERR_READ_ONLY"
                    } else if msg.starts_with("ERR_AUTH:") {
                        "ERR_AUTH"
                    } else {
                        "ERR_MOVE"
                    };
                    respond(
                        stream,
                        &Frame::error(MsgType::BatchMoveResp, sid, code, msg),
                        false,
                    )?;
                }
            }
        }
        MsgType::BatchDelete => {
            let req: BatchDeleteReq = frame.decode_json()?;
            let _activity = state.begin_activity(format!("正在批量清理 {} 项", req.items.len()));
            let last_pol_gen = std::sync::atomic::AtomicU64::new(init_policy_gen);
            let check_ver_folder = req.deletion == sfs_protocol::types::Deletion::Versions
                && !req.version_folder.trim().is_empty();
            let refresh_pol = || -> Result<Option<Arc<SecurityPolicy>>> {
                let cur_gen = state.policy_generation.load(Relaxed);
                if cur_gen != last_pol_gen.load(Relaxed) {
                    let pol = state.security_policy();
                    pol.require_writable()?;
                    pol.authorize_root(&req.root_path, true)
                        .map_err(|e| anyhow::anyhow!("ERR_AUTH: {e:#}"))?;
                    if check_ver_folder {
                        pol.authorize_root(&req.version_folder, false)
                            .map_err(|e| anyhow::anyhow!("ERR_AUTH: {e:#}"))?;
                    }
                    last_pol_gen.store(cur_gen, Relaxed);
                    return Ok(Some(pol));
                }
                Ok(None)
            };
            let res = {
                let locks = ctrl.held_locks.read().unwrap_or_else(|e| e.into_inner());
                ActiveController::check_writers_locked(&locks, &ctrl.cancel).and_then(|_| {
                    fs_ops::batch_delete(
                        &policy,
                        &req,
                        state.host.as_ref(),
                        &ctrl.cancel,
                        &refresh_pol,
                    )
                })
            };
            match res {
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
                    let msg = crate::platform::format_item_error(&e, ctrl.cancel.load(Relaxed));
                    let code = if crate::platform::is_disk_full_error(&e) {
                        "ERR_DISK_FULL"
                    } else if msg.starts_with("ERR_READ_ONLY:") {
                        "ERR_READ_ONLY"
                    } else if msg.starts_with("ERR_AUTH:") {
                        "ERR_AUTH"
                    } else {
                        "ERR_DELETE"
                    };
                    respond(
                        stream,
                        &Frame::error(MsgType::BatchDeleteResp, sid, code, msg),
                        false,
                    )?;
                }
            }
        }
        MsgType::FlushVolumes => {
            let req: FlushVolumesReq = frame.decode_json()?;
            let mut activity = state.begin_activity("正在刷盘确认数据持久化");
            let resp = fs_ops::flush_volumes(&policy, &req);
            respond(
                stream,
                &Frame::json(MsgType::FlushVolumesResp, sid, &resp)?,
                false,
            )?;
            activity.finish_with("同步完成，等待主控端操作");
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

// --- v2 High-Throughput 0-RTT Full-Duplex Data Lane Server ---

fn handle_data_lane(
    mut stream: PeerStream,
    peer_pubkey: [u8; 32],
    auth_frame: Frame,
    active_controller: Arc<Mutex<Option<Arc<ActiveController>>>>,
    state: Arc<ServerConfigState>,
    mut preauth_guard: Option<ConnGuard>,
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
            &Frame::error(
                MsgType::DataAuthAck,
                auth_frame.stream_id,
                "ERR_AUTH",
                "数据通道令牌无效或会话已结束",
            ),
            false,
        );
        if !auth.expect_ack {
            stream.drain_after_error(Duration::from_secs(2));
        }
        return;
    };
    // Data lane authenticated against active session; release pre-auth slot immediately!
    drop(preauth_guard.take());

    if ctrl.cancel.load(Relaxed) {
        return;
    }
    if auth.lane_kind == LaneKind::ResumeControl {
        if ctrl.control_slot.is_closed() || ctrl.cancel.load(Relaxed) {
            if auth.expect_ack {
                let _ = write_frame(
                    &mut stream,
                    &Frame::error(
                        MsgType::DataAuthAck,
                        auth_frame.stream_id,
                        "ERR_AUTH",
                        "控制会话已结束",
                    ),
                    false,
                );
            }
            return;
        }
        if auth.expect_ack
            && write_frame(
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
        let old_sock = ctrl
            .sockets
            .lock_ok()
            .get(&0)
            .and_then(|s| s.try_clone().ok());
        let old_rpc_cancel = ctrl.current_rpc_cancel();
        match ctrl.control_slot.install(stream) {
            Ok(()) => {
                // Cancel ONLY the superseded control generation's RPCs so we never poison a
                // newly reset `rpc_cancel` installed by `handle_control_session`.
                old_rpc_cancel.store(true, Relaxed);
                if let Some(old) = old_sock {
                    let _ = old.shutdown(std::net::Shutdown::Both);
                }
            }
            Err(mut rejected) => {
                rejected.shutdown();
            }
        }
        return;
    }

    // 0-RTT optimization: only send DataAuthAck when explicitly requested (e.g. background prewarm).
    if auth.expect_ack
        && write_frame(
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
            let slot = self.active_controller.lock_ok();
            if slot.as_ref().is_some_and(|c| Arc::ptr_eq(c, &self.ctrl)) {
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
        let slot = active_controller.lock_ok();
        if slot.as_ref().is_some_and(|c| Arc::ptr_eq(c, &ctrl)) {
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
                    .retain(|(id, _, r)| *id != frame.stream_id || Arc::strong_count(r) > 1);
                Ok(())
            }
            MsgType::TransferOpen => handle_transfer_upload(&mut stream, frame, &ctrl, &state),
            MsgType::FetchOpen => handle_fetch_download(&mut stream, frame, &ctrl, &state),
            MsgType::ResumeQuery => handle_resume_query(&mut stream, frame, &ctrl, &state),
            MsgType::DeltaSigReq => handle_delta_sig(&mut stream, frame, &ctrl, &state),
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

// --- v2 Unified Full-Duplex Pipelined Upload (`TransferOpen`) ---

enum UploadRxOp {
    Inline(stream::Space, StreamFile),
    LargeBegin(FileBeginRecord),
    LargeChunk(stream::Space, u32, u64, u16, Vec<u8>),
    LargeDelta(stream::Space, u32, Vec<u8>),
    LargeCommit(FileCommitRecord),
}

struct PendingPublish {
    op_id: u32,
    dir_id: u32,
    name: String,
    rel: String,
    size: u64,
    digest: [u8; 16],
    transfer_token: String,
    stage: Result<Option<PeerStage>>,
    is_large: bool,
}

enum UploadTxMsg {
    Credit(usize),
    Receipt(Frame),
    Error(Frame),
    Eos,
}

struct ActiveLargeWriter {
    op_id: u32,
    dir_id: u32,
    name: String,
    rel: String,
    target: PathBuf,
    temp: StageFile,
    expected_size: u64,
    mtime_sec: i64,
    mtime_nsec: u32,
    mode: u32,
    transfer_token: String,
    can_delta: bool,
    old_file: Option<File>,
    delta_buf: Vec<u8>,
    written: u64,
    hasher: XxHash3_128,
    tail: TailRing,
}

fn handle_transfer_upload(
    stream: &mut PeerStream,
    init_frame: Frame,
    ctrl: &ActiveController,
    state: &ServerConfigState,
) -> Result<()> {
    let policy = state.security_policy();
    let sid = init_frame.stream_id;
    let init: TransferOpenReq = init_frame.decode_json()?;
    let (receipt, fresh_on_server) = match ctrl.receipt(sid, init.retry) {
        Ok(r) => r,
        Err(e) => {
            let _ = write_frame(
                stream,
                &Frame::error(MsgType::FileReceipt, sid, "ERR_RECEIPT", format!("{e:#}")),
                false,
            );
            stream.drain_after_error(Duration::from_secs(2));
            return Err(e);
        }
    };
    let effective_retry = init.retry && !fresh_on_server;
    let (root, resolved_dirs) =
        match (|| -> Result<(PathBuf, Vec<std::result::Result<PathBuf, String>>)> {
            ctrl.check_writers()?;
            policy.require_writable()?;
            let root = if effective_retry {
                let r = policy.authorize_root(&init.root_path, false)?;
                ensure!(r.exists(), "重试时目标根目录已消失，请重新比较");
                r
            } else {
                policy.ensure_root_dir_nofollow(&init.root_path)?
            };
            let mut rdirs = Vec::with_capacity(init.dirs.len());
            for rel_dir in &init.dirs {
                if rel_dir.is_empty() {
                    rdirs.push(Ok(root.clone()));
                } else {
                    let res = (|| -> Result<PathBuf> {
                        if effective_retry {
                            let full_dir = policy.resolve_rel(&root, rel_dir, false)?;
                            ensure!(full_dir.exists(), "重试时目标目录已消失，请重新比较");
                            ensure!(
                                full_dir.is_dir(),
                                "目标路径不是目录：{}",
                                full_dir.display()
                            );
                            Ok(full_dir)
                        } else {
                            policy.create_dir_all_nofollow(&root, rel_dir)
                        }
                    })();
                    match res {
                        Ok(dir) => rdirs.push(Ok(dir)),
                        Err(e)
                            if init.continue_on_error
                                && !crate::platform::is_disk_full_error(&e) =>
                        {
                            rdirs.push(Err(crate::platform::format_item_error(&e, false)));
                        }
                        Err(e) => return Err(e),
                    }
                }
            }
            Ok((root, rdirs))
        })() {
            Ok(r) => r,
            Err(e) => {
                let msg = crate::platform::format_item_error(&e, ctrl.cancel.load(Relaxed));
                let code = if crate::platform::is_disk_full_error(&e) {
                    "ERR_DISK_FULL"
                } else if msg.starts_with("ERR_READ_ONLY:") {
                    "ERR_READ_ONLY"
                } else if msg.starts_with("ERR_LOCK:") {
                    "ERR_LOCK"
                } else if msg.starts_with("ERR_AUTH:") {
                    "ERR_AUTH"
                } else {
                    "ERR_PUT_INIT"
                };
                let _ = write_frame(
                    stream,
                    &Frame::error(MsgType::FileReceipt, sid, code, msg),
                    false,
                );
                stream.drain_after_error(Duration::from_secs(2));
                return Err(e);
            }
        };

    let _activity = state.begin_activity("正在高速接收文件");
    let (_attempt, mut saved) = receipt.claim(stream)?;
    let replays: HashSet<u32> = saved.keys().copied().collect();

    let (disk_tx, disk_rx) = crossbeam_channel::unbounded::<UploadRxOp>();
    let (chunk_pool_tx, chunk_pool_rx) = crossbeam_channel::bounded::<Vec<u8>>(16);
    let handles = fs_ops::stage_handle_budget();
    let (pub_tx, pub_rx) = crossbeam_channel::bounded::<PendingPublish>(handles);
    let (out_tx, out_rx) = crossbeam_channel::unbounded::<UploadTxMsg>();
    let disk_failed = Arc::new(AtomicBool::new(false));
    let disk_failed_pub = disk_failed.clone();
    let lane_aborted = Arc::new(AtomicBool::new(false));
    let lane_aborted_disk = lane_aborted.clone();
    let lane_aborted_pub = lane_aborted.clone();
    let lane_aborted_rx = lane_aborted.clone();
    let lane_aborted_tx = lane_aborted.clone();
    let clean_eos = Arc::new(AtomicBool::new(false));
    let clean_eos_disk = clean_eos.clone();
    let clean_eos_rx = clean_eos.clone();

    let socket = stream.try_clone_socket()?;
    let init_ref = &init;
    let root_ref = &root;
    let resolved_dirs_ref = &resolved_dirs;
    let replays_ref = &replays;

    std::thread::scope(|scope| {
        // Stage 2: Disk Stage Writer + Streaming XxHash3_128 (overlapped with Network Rx & Publisher)
        let out_tx_disk = out_tx.clone();
        let disk_worker = std::thread::Builder::new()
            .name("peer-v2-stage".into())
            .spawn_scoped(scope, move || -> Result<()> {
                let mut active_large: Option<ActiveLargeWriter> = None;
                // When `continue_on_error` is enabled and a single large file fails staging
                // (e.g. target subfolder read-only / invalid filename / mid-stream delta/write error),
                // drain its remaining frames cleanly and emit a per-file error receipt on `LargeCommit`
                // instead of aborting the lane!
                let mut active_large_err: Option<(u32, u32, String, String, u64, String, String)> =
                    None;
                let mut active_large_replay: Option<u32> = None;
                let mut cached_pol_gen = state.policy_generation.load(Relaxed);
                let mut cached_pol = state.security_policy();

                let save_resume = |large: ActiveLargeWriter| {
                    if !ctrl.cancel.load(Relaxed)
                        && !large.transfer_token.is_empty()
                        && large.written > 0
                        && large.written < large.expected_size
                    {
                        let mut map = ctrl.resumable.lock_ok();
                        map.retain(|_, v| v.created.elapsed() < Duration::from_secs(120));
                        if map.len() < 16 {
                            map.insert(
                                large.transfer_token,
                                StagedResume {
                                    temp: large.temp,
                                    target_path: large.target,
                                    created: Instant::now(),
                                    written: large.written,
                                    expected_total_size: large.expected_size,
                                    hasher: large.hasher,
                                    tail_64k: large.tail.buf,
                                },
                            );
                        }
                    }
                };

                let result: Result<()> = (|| {
                    for op in disk_rx {
                        ensure!(!ctrl.cancel.load(Relaxed), "会话已取消");
                        if lane_aborted_disk.load(Relaxed) {
                            break;
                        }
                        let cur_gen = state.policy_generation.load(Relaxed);
                        if cur_gen != cached_pol_gen {
                            cached_pol = state.security_policy();
                            cached_pol_gen = cur_gen;
                            cached_pol.require_writable()?;
                            cached_pol
                                .authorize_root(&init_ref.root_path, true)
                                .map_err(|e| anyhow::anyhow!("ERR_AUTH: {e:#}"))?;
                            if let Some(w) = active_large.as_ref() {
                                cached_pol
                                    .check_scope(&w.target, &w.target)
                                    .map_err(|e| anyhow::anyhow!("ERR_AUTH: {e:#}"))?;
                            }
                        }
                        match op {
                            UploadRxOp::Inline(space, file) => {
                                ensure!(
                                    active_large.is_none()
                                        && active_large_err.is_none()
                                        && active_large_replay.is_none(),
                                    "大文件未提交前收到内联小文件"
                                );
                                let credit_bytes = space.bytes();
                                let op_id = file.op_id;
                                let dir = init_ref
                                    .dirs
                                    .get(file.dir_id as usize)
                                    .map(String::as_str)
                                    .unwrap_or("");
                                let rel = if dir.is_empty() {
                                    file.name.clone()
                                } else {
                                    format!("{dir}/{}", file.name)
                                };
                                let size = file.data().len() as u64;
                                let digest = file.xxh3_128;
                                let stage = if replays_ref.contains(&op_id) {
                                    Ok(None)
                                } else {
                                    (|| -> Result<Option<PeerStage>> {
                                        cached_pol.require_writable()?;
                                        ensure!(
                                            XxHash3_128::oneshot(file.data()).to_le_bytes()
                                                == file.xxh3_128,
                                            "小文件数据校验不匹配：{}",
                                            file.name
                                        );
                                        let parent =
                                            match resolved_dirs_ref.get(file.dir_id as usize) {
                                                Some(Ok(p)) => p,
                                                Some(Err(msg)) => bail!("{msg}"),
                                                None => bail!("无效的目录索引"),
                                            };
                                        let _target = cached_pol
                                            .resolve_child_in_dir(parent, &file.name, false)?;
                                        let mut tmp = StageFile::in_dir(parent)?;
                                        tmp.write_all(file.data())?;
                                        apply_modified(
                                            tmp.as_file(),
                                            file.mtime_sec,
                                            file.mtime_nsec,
                                        )?;
                                        apply_unix_mode(tmp.as_file(), file.mode)?;
                                        Ok(Some(PeerStage::seal(tmp, size)?))
                                    })()
                                };
                                let file_dir_id = file.dir_id;
                                let file_name = file.name.clone();
                                // Release RAM immediately after disk write & grant credit back!
                                drop(space);
                                let _ = out_tx_disk.send(UploadTxMsg::Credit(credit_bytes));
                                if pub_tx
                                    .send(PendingPublish {
                                        op_id,
                                        dir_id: file_dir_id,
                                        name: file_name,
                                        rel,
                                        size,
                                        digest,
                                        transfer_token: String::new(),
                                        stage,
                                        is_large: false,
                                    })
                                    .is_err()
                                {
                                    break;
                                }
                            }
                            UploadRxOp::LargeBegin(begin) => {
                                ensure!(
                                    active_large.is_none()
                                        && active_large_err.is_none()
                                        && active_large_replay.is_none(),
                                    "重复收到 FileBegin"
                                );
                                let op_id = begin.op_id;
                                let dir = init_ref
                                    .dirs
                                    .get(begin.dir_id as usize)
                                    .context("无效的目录索引")?;
                                let rel = if dir.is_empty() {
                                    begin.name.clone()
                                } else {
                                    format!("{dir}/{}", begin.name)
                                };
                                if replays_ref.contains(&op_id)
                                    || ctrl
                                        .lookup_token_completion(&begin.transfer_token)
                                        .is_some()
                                {
                                    // Already published; skip writing until commit
                                    active_large_replay = Some(op_id);
                                    let _ = pub_tx.send(PendingPublish {
                                        op_id,
                                        dir_id: begin.dir_id,
                                        name: begin.name,
                                        rel,
                                        size: begin.size,
                                        digest: [0; 16],
                                        transfer_token: begin.transfer_token,
                                        stage: Ok(None),
                                        is_large: true,
                                    });
                                    continue;
                                }
                                let cur_policy = state.security_policy();
                                cur_policy.require_writable()?;
                                let open_stage = (|| -> Result<ActiveLargeWriter> {
                                    let parent = match resolved_dirs_ref.get(begin.dir_id as usize)
                                    {
                                        Some(Ok(p)) => p,
                                        Some(Err(msg)) => bail!("{msg}"),
                                        None => bail!("无效的目录索引"),
                                    };
                                    let target = cur_policy.resolve_child_in_dir(
                                        parent,
                                        &begin.name,
                                        false,
                                    )?;
                                    state.set_activity(format!("正在接收大文件 {rel}"));

                                    // Zero-re-read resume: restore live StageFile + XxHash3_128 + TailRing!
                                    // Always purge stale partial stage when starting at offset 0 so
                                    // multi-GB temp files are unlinked immediately instead of pinned 120s.
                                    let resumed = if !begin.transfer_token.is_empty() {
                                        if begin.resume_offset == 0
                                            || begin.flags & BEGIN_FLAG_RESET_OFFSET != 0
                                        {
                                            ctrl.resumable.lock_ok().remove(&begin.transfer_token);
                                            None
                                        } else {
                                            let mut map = ctrl.resumable.lock_ok();
                                            map.remove(&begin.transfer_token).filter(|s| {
                                                s.target_path == target
                                                    && s.expected_total_size == begin.size
                                                    && s.written == begin.resume_offset
                                                    && s.temp
                                                        .as_file()
                                                        .metadata()
                                                        .is_ok_and(|m| m.len() == s.written)
                                            })
                                        }
                                    } else {
                                        None
                                    };

                                    let (temp, written, hasher, tail) = if let Some(s) = resumed {
                                        (s.temp, s.written, s.hasher, TailRing { buf: s.tail_64k })
                                    } else {
                                        ensure!(
                                            begin.resume_offset == 0
                                                || begin.flags & BEGIN_FLAG_RESET_OFFSET != 0,
                                            "ERR_RESUME_EXPIRED: 续传暂存已失效，请从头重试"
                                        );
                                        let tmp = StageFile::in_dir(parent)?;
                                        prepare_nocache_before_io(tmp.as_file());
                                        crate::platform::preallocate_file(
                                            tmp.as_file(),
                                            begin.size,
                                        );
                                        (tmp, 0, XxHash3_128::new(), TailRing::new())
                                    };

                                    let can_delta = begin.flags & BEGIN_FLAG_DELTA != 0
                                        && begin.flags & BEGIN_FLAG_REPLACE != 0
                                        && begin.size >= DELTA_MIN_FILE_SIZE;

                                    Ok(ActiveLargeWriter {
                                        op_id,
                                        dir_id: begin.dir_id,
                                        name: begin.name.clone(),
                                        rel: rel.clone(),
                                        target,
                                        temp,
                                        expected_size: begin.size,
                                        mtime_sec: begin.mtime_sec,
                                        mtime_nsec: begin.mtime_nsec,
                                        mode: begin.mode,
                                        transfer_token: begin.transfer_token.clone(),
                                        can_delta,
                                        old_file: None,
                                        delta_buf: Vec::new(),
                                        written,
                                        hasher,
                                        tail,
                                    })
                                })();
                                match open_stage {
                                    Ok(writer) => active_large = Some(writer),
                                    Err(e)
                                        if init_ref.continue_on_error
                                            && !crate::platform::is_disk_full_error(&e)
                                            && !format!("{e:#}")
                                                .starts_with("ERR_RESUME_EXPIRED:") =>
                                    {
                                        active_large_err = Some((
                                            op_id,
                                            begin.dir_id,
                                            begin.name,
                                            rel,
                                            begin.size,
                                            begin.transfer_token,
                                            crate::platform::format_item_error(
                                                &e,
                                                ctrl.cancel.load(Relaxed),
                                            ),
                                        ));
                                    }
                                    Err(e) => return Err(e),
                                }
                            }
                            UploadRxOp::LargeChunk(space, op_id, offset, flags, data) => {
                                let credit_bytes = space.bytes();
                                if let Some(w) = active_large.as_mut() {
                                    ensure!(w.op_id == op_id, "大文件块编号不匹配");
                                    if flags & FLAG_RESET_OFFSET != 0 && w.written > 0 {
                                        w.temp.as_file_mut().set_len(0)?;
                                        w.temp.as_file_mut().seek(SeekFrom::Start(0))?;
                                        w.hasher = XxHash3_128::new();
                                        w.tail.clear();
                                        w.written = 0;
                                    }
                                    ensure!(
                                        offset == w.written,
                                        "大文件写入偏移不连续（预期 {}，收到 {}）",
                                        w.written,
                                        offset
                                    );
                                    let chunk = &data[FILE_CHUNK_HDR_LEN..];
                                    ensure!(
                                        w.written
                                            .checked_add(chunk.len() as u64)
                                            .is_some_and(|n| n <= w.expected_size),
                                        "接收数据超出声明的文件大小上限"
                                    );
                                    if let Err(e) = w.temp.write_all(chunk) {
                                        let err: anyhow::Error = e.into();
                                        if init_ref.continue_on_error
                                            && !ctrl.cancel.load(Relaxed)
                                            && !crate::platform::is_disk_full_error(&err)
                                        {
                                            let failed = active_large.take().unwrap();
                                            active_large_err = Some((
                                                failed.op_id,
                                                failed.dir_id,
                                                failed.name,
                                                failed.rel,
                                                failed.expected_size,
                                                failed.transfer_token,
                                                crate::platform::format_item_error(
                                                    &err,
                                                    ctrl.cancel.load(Relaxed),
                                                ),
                                            ));
                                        } else {
                                            return Err(err);
                                        }
                                    } else {
                                        w.hasher.write(chunk);
                                        w.tail.push(chunk);
                                        w.written += chunk.len() as u64;
                                    }
                                } else if let Some((err_op_id, ..)) = active_large_err.as_ref() {
                                    ensure!(*err_op_id == op_id, "大文件块编号不匹配");
                                } else if let Some(rep_op_id) = active_large_replay {
                                    ensure!(rep_op_id == op_id, "大文件块编号不匹配");
                                } else {
                                    bail!("收到未声明的大文件数据块");
                                }
                                drop(space);
                                if data.capacity() >= 256 * 1024 && data.len() >= 256 * 1024 {
                                    let _ = chunk_pool_tx.try_send(data);
                                }
                                let _ = out_tx_disk.send(UploadTxMsg::Credit(credit_bytes));
                            }
                            UploadRxOp::LargeDelta(space, op_id, payload) => {
                                let credit_bytes = space.bytes();
                                if let Some(w) = active_large.as_mut() {
                                    ensure!(w.op_id == op_id && w.can_delta, "差分补丁上下文无效");
                                    let ops = decode_delta_ops(&payload[4..])?;
                                    let delta_res: Result<()> = (|| {
                                        if w.old_file.is_none() {
                                            let f = open_read_nofollow(&w.target)?;
                                            prepare_nocache_before_io(&f);
                                            w.old_file = Some(f);
                                        }
                                        fs_ops::apply_delta_ops(
                                            w.old_file.as_mut().unwrap(),
                                            w.temp.as_file_mut(),
                                            &ops,
                                            &mut w.hasher,
                                            &mut w.written,
                                            w.expected_size,
                                            &mut w.delta_buf,
                                            &ctrl.cancel,
                                            |chunk| w.tail.push(chunk),
                                        )
                                    })(
                                    );
                                    if let Err(err) = delta_res {
                                        if init_ref.continue_on_error
                                            && !ctrl.cancel.load(Relaxed)
                                            && !crate::platform::is_disk_full_error(&err)
                                        {
                                            let failed = active_large.take().unwrap();
                                            active_large_err = Some((
                                                failed.op_id,
                                                failed.dir_id,
                                                failed.name,
                                                failed.rel,
                                                failed.expected_size,
                                                failed.transfer_token,
                                                crate::platform::format_item_error(
                                                    &err,
                                                    ctrl.cancel.load(Relaxed),
                                                ),
                                            ));
                                        } else {
                                            return Err(err);
                                        }
                                    }
                                } else if let Some((err_op_id, ..)) = active_large_err.as_ref() {
                                    ensure!(*err_op_id == op_id, "差分补丁编号不匹配");
                                } else if let Some(rep_op_id) = active_large_replay {
                                    ensure!(rep_op_id == op_id, "差分补丁编号不匹配");
                                } else {
                                    bail!("收到未声明的差分补丁帧");
                                }
                                drop(space);
                                let _ = out_tx_disk.send(UploadTxMsg::Credit(credit_bytes));
                            }
                            UploadRxOp::LargeCommit(commit) => {
                                if let Some((
                                    err_op_id,
                                    dir_id,
                                    name,
                                    rel,
                                    size,
                                    transfer_token,
                                    err_msg,
                                )) = active_large_err.take()
                                {
                                    ensure!(err_op_id == commit.op_id, "大文件提交编号不匹配");
                                    if pub_tx
                                        .send(PendingPublish {
                                            op_id: err_op_id,
                                            dir_id,
                                            name,
                                            rel,
                                            size,
                                            digest: commit.xxh3_128,
                                            transfer_token,
                                            stage: Err(anyhow::anyhow!("{err_msg}")),
                                            is_large: true,
                                        })
                                        .is_err()
                                    {
                                        break;
                                    }
                                    continue;
                                }
                                if let Some(rep_op_id) = active_large_replay.take() {
                                    ensure!(rep_op_id == commit.op_id, "大文件提交编号不匹配");
                                    continue;
                                }
                                let Some(mut w) = active_large.take() else {
                                    bail!("收到未声明的大文件提交帧");
                                };
                                ensure!(w.op_id == commit.op_id, "大文件提交编号不匹配");
                                drop(w.old_file);
                                let stage = (|| -> Result<Option<PeerStage>> {
                                    ensure!(
                                        w.written == commit.total_size
                                            && w.written == w.expected_size,
                                        "大文件写入长度不匹配（预期 {}，实际 {}）",
                                        commit.total_size,
                                        w.written
                                    );
                                    let actual = w.hasher.finish_128().to_le_bytes();
                                    ensure!(
                                        actual == commit.xxh3_128,
                                        "大文件传输后摘要校验不匹配"
                                    );
                                    w.temp.flush()?;
                                    apply_modified(w.temp.as_file(), w.mtime_sec, w.mtime_nsec)?;
                                    apply_unix_mode(w.temp.as_file(), w.mode)?;
                                    Ok(Some(PeerStage::seal(w.temp, w.written)?))
                                })();
                                if pub_tx
                                    .send(PendingPublish {
                                        op_id: w.op_id,
                                        dir_id: w.dir_id,
                                        name: w.name,
                                        rel: w.rel,
                                        size: w.expected_size,
                                        digest: commit.xxh3_128,
                                        transfer_token: w.transfer_token,
                                        stage,
                                        is_large: true,
                                    })
                                    .is_err()
                                {
                                    break;
                                }
                            }
                        }
                    }
                    Ok(())
                })();

                if let Err(ref e) = result {
                    disk_failed.store(true, Ordering::Release);
                    // Drop `active_large` immediately on disk/protocol error (e.g. ENOSPC/EIO)
                    // so multi-GB temp files are unlinked right away instead of pinned for 120s.
                    drop(active_large.take());
                    let msg = crate::platform::format_item_error(e, ctrl.cancel.load(Relaxed));
                    let code = if msg.starts_with("ERR_RESUME_EXPIRED:") {
                        "ERR_RESUME_EXPIRED"
                    } else if msg.starts_with("ERR_READ_ONLY:") {
                        "ERR_READ_ONLY"
                    } else if msg.starts_with("ERR_AUTH:") {
                        "ERR_AUTH"
                    } else if crate::platform::is_disk_full_error(e) {
                        "ERR_DISK_FULL"
                    } else {
                        "ERR_STAGE"
                    };
                    let _ = out_tx_disk.send(UploadTxMsg::Error(Frame::error(
                        MsgType::FileReceipt,
                        sid,
                        code,
                        msg,
                    )));
                } else if let Some(large) = active_large.take() {
                    // Sender disconnected before FileCommit -> keep stage for instant resume!
                    // If the sender explicitly sent clean EOS without FileCommit (e.g. aborted
                    // pipeline after an earlier file's FileReceipt error), drop immediately so
                    // multi-GB partial temp files are not pinned for 120s.
                    if !clean_eos_disk.load(std::sync::atomic::Ordering::Acquire) {
                        save_resume(large);
                    }
                }
                drop(pub_tx);
                result
            })?;

        // Stage 3: Async Flush / Read-Back Verify / Atomic Publish Worker
        // Completely overlapped with Stage 1 & 2 receiving and writing the NEXT files!
        let out_tx_pub = out_tx.clone();
        let saved_ref: &mut HashMap<u32, Frame> = &mut saved;
        let pub_worker = std::thread::Builder::new()
            .name("peer-v2-publish".into())
            .spawn_scoped(scope, move || -> Result<()> {
                #[cfg(any(target_os = "linux", target_os = "android"))]
                let supports_syncfs = fs_ops::supports_volume_syncfs(root_ref);
                #[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
                let root_dev = {
                    use std::os::unix::fs::MetadataExt;
                    fs::metadata(root_ref).ok().map(|m| m.dev())
                };
                #[cfg(target_os = "macos")]
                let root_fullfsync = fs_ops::supports_fullfsync(root_ref);
                let mut detail_budget = 16 * 1024usize;
                let mut batch: Vec<PendingPublish> = Vec::with_capacity(handles);
                let mut last_lock_check: Option<Instant> = None;
                while let Ok(first) = pub_rx.recv() {
                    if lane_aborted_pub.load(Relaxed) || disk_failed_pub.load(Ordering::Acquire) {
                        break;
                    }
                    batch.clear();
                    batch.push(first);
                    // Coalesce small files with a short 2 ms window so `batch.len() == 1`
                    // never triggers per-file `fdatasync` storms on Linux/Android!
                    if !batch[0].is_large {
                        let coalesce_deadline = Instant::now() + Duration::from_millis(2);
                        while batch.len() < handles {
                            match pub_rx.try_recv() {
                                Ok(item) => {
                                    let large = item.is_large;
                                    batch.push(item);
                                    if large {
                                        break;
                                    }
                                }
                                Err(crossbeam_channel::TryRecvError::Empty) => {
                                    let rem =
                                        coalesce_deadline.saturating_duration_since(Instant::now());
                                    if rem.is_zero() {
                                        break;
                                    }
                                    match pub_rx.recv_timeout(rem) {
                                        Ok(item) => {
                                            let large = item.is_large;
                                            batch.push(item);
                                            if large {
                                                break;
                                            }
                                        }
                                        Err(_) => break,
                                    }
                                }
                                Err(crossbeam_channel::TryRecvError::Disconnected) => break,
                            }
                        }
                    }

                    if lane_aborted_pub.load(Relaxed) || disk_failed_pub.load(Ordering::Acquire) {
                        break;
                    }
                    if last_lock_check.is_none_or(|t| t.elapsed() >= Duration::from_millis(250)) {
                        if let Err(e) = ctrl.check_writers() {
                            let _ = out_tx_pub.send(UploadTxMsg::Error(Frame::error(
                                MsgType::FileReceipt,
                                sid,
                                "ERR_LOCK",
                                format!("{e:#}"),
                            )));
                            return Err(e);
                        }
                        last_lock_check = Some(Instant::now());
                    }
                    let current = state.security_policy();
                    if let Err(e) = current.require_writable() {
                        let _ = out_tx_pub.send(UploadTxMsg::Error(Frame::error(
                            MsgType::FileReceipt,
                            sid,
                            "ERR_READ_ONLY",
                            format!("{e:#}"),
                        )));
                        return Err(e);
                    }
                    let check_pub_scope = |pol: &SecurityPolicy| -> Result<()> {
                        pol.authorize_root(&init_ref.root_path, true)
                            .map_err(|e| anyhow::anyhow!("ERR_AUTH: {e:#}"))?;
                        if init_ref.deletion == sfs_protocol::types::Deletion::Versions
                            && !init_ref.version_folder.trim().is_empty()
                        {
                            pol.authorize_root(&init_ref.version_folder, false)
                                .map_err(|e| anyhow::anyhow!("ERR_AUTH: {e:#}"))?;
                        }
                        Ok(())
                    };
                    if let Err(e) = check_pub_scope(&current) {
                        let _ = out_tx_pub.send(UploadTxMsg::Error(Frame::error(
                            MsgType::FileReceipt,
                            sid,
                            "ERR_AUTH",
                            format!("{e:#}"),
                        )));
                        return Err(e);
                    }

                    // Brand-new small files skip per-file `fsync` on trusted Linux/Android volumes
                    // (deferred to end-of-sync `FlushVolumes` `syncfs()`), use fast `F_BARRIERFSYNC`
                    // + deferred parent dir sync on local journaled macOS mounts (`root_fullfsync`,
                    // sealed by `FlushVolumes` directory `F_FULLFSYNC`), and flush per-file + parent
                    // dir on Linux/Android FUSE/sdcardfs/SMB/9P (`!supports_syncfs`), macOS
                    // non-APFS/non-journaled/network/FUSE mounts (`!root_fullfsync`), nested
                    // submounts (`!on_root_dev` on Linux/Android/macOS), and Windows/iOS/BSD (where
                    // `FlushVolumes` does not flush closed files across subdirectories). Overwrites,
                    // verified files, and large files always durably flush (and sync parent dir on
                    // macOS) before publish.
                    #[cfg(any(target_os = "linux", target_os = "android"))]
                    let any_large = batch.iter().any(|e| e.is_large);
                    #[cfg(any(target_os = "linux", target_os = "android"))]
                    let all_on_root_dev = {
                        use std::os::unix::fs::MetadataExt;
                        batch.iter().all(|e| match &e.stage {
                            Ok(Some(s)) => Some(s.metadata().dev()) == root_dev,
                            _ => true,
                        })
                    };
                    #[cfg(any(target_os = "linux", target_os = "android"))]
                    let (batch_needs_pre_flush, use_batch_syncfs) = {
                        let any_replace = batch
                            .iter()
                            .any(|e| init_ref.expected.contains_key(&e.op_id));
                        upload_batch_flush_policy(
                            supports_syncfs,
                            all_on_root_dev,
                            any_replace,
                            init_ref.verify,
                            any_large,
                            batch.len(),
                        )
                    };
                    #[cfg(any(target_os = "linux", target_os = "android"))]
                    let flushed: std::result::Result<bool, std::io::Error> = if use_batch_syncfs {
                        (|| {
                            use std::os::unix::fs::MetadataExt;
                            let mut volumes = HashSet::new();
                            for entry in &batch {
                                if let Ok(Some(stage)) = &entry.stage
                                    && volumes.insert(stage.metadata().dev())
                                {
                                    match rustix::fs::syncfs(stage.file()) {
                                        Ok(()) => {}
                                        #[cfg(target_os = "android")]
                                        Err(
                                            rustix::io::Errno::NOSYS
                                            | rustix::io::Errno::PERM
                                            | rustix::io::Errno::ACCESS
                                            | rustix::io::Errno::INVAL
                                            | rustix::io::Errno::OPNOTSUPP,
                                        ) => return Ok(false),
                                        Err(e) => return Err(std::io::Error::from(e)),
                                    }
                                }
                            }
                            Ok(true)
                        })()
                    } else {
                        Ok(false)
                    };

                    let ids: Vec<u32> = batch.iter().map(|e| e.op_id).collect();
                    let fresh = ids.iter().filter(|id| !replays_ref.contains(id)).count();
                    if saved_ref.len() + fresh > MAX_STREAM_METADATA / 128 {
                        let e = anyhow::anyhow!("联机文件提交记录过多");
                        let _ = out_tx_pub.send(UploadTxMsg::Error(Frame::error(
                            MsgType::FileReceipt,
                            sid,
                            "ERR_LIMIT",
                            format!("{e:#}"),
                        )));
                        return Err(e);
                    }

                    // Pre-resolve token replays & stage errors; publish remaining stages
                    // in parallel when batching multiple files with read-back verify or per-file sync.
                    let run_one = |entry: PendingPublish| -> Option<(u32, String, BatchOpOutcome)> {
                        if disk_failed_pub.load(Ordering::Acquire) {
                            return None;
                        }
                        let op_id = entry.op_id;
                        let token = entry.transfer_token;
                        if let Some(prev) = ctrl.lookup_token_completion(&token) {
                            let mut outcome = prev;
                            outcome.op_id = op_id;
                            return Some((op_id, token, outcome));
                        }
                        let mut stage = match entry.stage {
                            Ok(Some(s)) => s,
                            Ok(None) => return None,
                            Err(e) => {
                                return Some((
                                    op_id,
                                    token,
                                    BatchOpOutcome {
                                        archive: None,
                                        op_id,
                                        ok: false,
                                        skipped: false,
                                        error: crate::platform::format_item_error(
                                            &e,
                                            ctrl.cancel.load(Relaxed),
                                        ),
                                        published_mtime_sec: 0,
                                        published_mtime_nsec: 0,
                                        published_file_id: 0,
                                    },
                                ));
                            }
                        };

                        let is_replace = init_ref.expected.contains_key(&op_id);
                        #[cfg(any(
                            target_os = "linux",
                            target_os = "android",
                            target_os = "macos"
                        ))]
                        let on_root_dev = {
                            use std::os::unix::fs::MetadataExt;
                            Some(stage.metadata().dev()) == root_dev
                        };
                        #[cfg(any(target_os = "linux", target_os = "android"))]
                        let (need_flush, full_sync) = upload_entry_flush_policy(
                            supports_syncfs,
                            on_root_dev,
                            is_replace,
                            init_ref.verify,
                            entry.is_large,
                        );
                        #[cfg(target_os = "macos")]
                        let need_flush = macos_upload_entry_needs_flush(
                            root_fullfsync,
                            on_root_dev,
                            is_replace,
                            init_ref.verify,
                            entry.is_large,
                        );
                        #[cfg(not(any(
                            target_os = "linux",
                            target_os = "android",
                            target_os = "macos"
                        )))]
                        let need_flush = true;
                        let pub_res = (|| -> Result<fs_ops::Publication> {
                            #[cfg(any(target_os = "linux", target_os = "android"))]
                            {
                                // Always fail EVERY entry in a mixed batch (including brand-new
                                // small files with `need_flush == false`) if batch `syncfs()`
                                // failed with `EIO`/`ENOSPC` so nothing publishes onto a failing disk.
                                if let Err(e) = &flushed {
                                    return Err(anyhow::Error::new(
                                        crate::platform::clone_io_error(e),
                                    )
                                    .context("落盘失败，未提交文件"));
                                }
                                if need_flush && matches!(flushed, Ok(false)) {
                                    sync_file_durable(stage.file(), full_sync)?;
                                }
                            }
                            #[cfg(target_os = "macos")]
                            if need_flush {
                                sync_file_durable(stage.file(), true)?;
                            } else {
                                crate::platform::sync_apple_fsync(stage.file()).map_err(|e| {
                                    anyhow::Error::new(e).context("落盘失败，未提交文件")
                                })?;
                            }
                            #[cfg(not(any(
                                target_os = "linux",
                                target_os = "android",
                                target_os = "macos"
                            )))]
                            if need_flush {
                                sync_file_durable(stage.file(), true)?;
                            }
                            if entry.is_large && !init_ref.verify {
                                drop_page_cache(stage.file());
                            }
                            if init_ref.verify {
                                fs_ops::verify_file_stage_until(
                                    stage.file_mut(),
                                    entry.size,
                                    entry.digest,
                                    || {
                                        ctrl.cancel.load(Relaxed)
                                            || lane_aborted_pub.load(Relaxed)
                                            || disk_failed_pub.load(Ordering::Acquire)
                                    },
                                )?;
                            }
                            // Hold shared read guard across target mutation so disconnect/reconnect
                            // teardown can never unlink `writer.lock` while `publish_stage` runs!
                            // Also re-check live policy AFTER slow fsync/verify so mid-verify
                            // read_only or AccessScope changes take effect before touching disk!
                            let _locks = ctrl.held_locks.read().unwrap_or_else(|e| e.into_inner());
                            if disk_failed_pub.load(Ordering::Acquire) {
                                bail!("联机上传写盘失败，中止发布");
                            }
                            ActiveController::check_writers_locked(&_locks, &ctrl.cancel)?;
                            let init_pub_gen = state.policy_generation.load(Relaxed);
                            let live_pol = state.security_policy();
                            live_pol.require_writable()?;
                            check_pub_scope(&live_pol)?;
                            let pub_gen = AtomicU64::new(init_pub_gen);
                            let check_live_pub = || -> Result<()> {
                                let cur_gen = state.policy_generation.load(Relaxed);
                                if cur_gen != pub_gen.load(Relaxed) {
                                    let pol = state.security_policy();
                                    pol.require_writable()?;
                                    check_pub_scope(&pol)?;
                                    pub_gen.store(cur_gen, Relaxed);
                                }
                                Ok(())
                            };
                            #[cfg(target_os = "macos")]
                            let sync_parent = need_flush || !root_fullfsync || !on_root_dev;
                            #[cfg(any(target_os = "linux", target_os = "android"))]
                            let sync_parent = !supports_syncfs || !on_root_dev;
                            #[cfg(all(
                                unix,
                                not(any(
                                    target_os = "macos",
                                    target_os = "linux",
                                    target_os = "android"
                                ))
                            ))]
                            let sync_parent = true;
                            #[cfg(not(unix))]
                            let sync_parent = false;
                            if let Some(Ok(parent)) = resolved_dirs_ref.get(entry.dir_id as usize) {
                                fs_ops::publish_stage_in_dir_with_parent_sync(
                                    &live_pol,
                                    root_ref,
                                    parent,
                                    &entry.name,
                                    &entry.rel,
                                    stage,
                                    is_replace,
                                    init_ref.expected.get(&op_id),
                                    init_ref.deletion,
                                    &init_ref.version_folder,
                                    init_ref.version_style,
                                    &init_ref.timestamp_tag,
                                    init_ref.retain,
                                    state.host.as_ref(),
                                    &ctrl.cancel,
                                    &check_live_pub,
                                    sync_parent,
                                )
                            } else {
                                fs_ops::publish_stage_with_parent_sync(
                                    &live_pol,
                                    root_ref,
                                    &entry.rel,
                                    stage,
                                    is_replace,
                                    init_ref.expected.get(&op_id),
                                    init_ref.deletion,
                                    &init_ref.version_folder,
                                    init_ref.version_style,
                                    &init_ref.timestamp_tag,
                                    init_ref.retain,
                                    state.host.as_ref(),
                                    &ctrl.cancel,
                                    &check_live_pub,
                                    sync_parent,
                                )
                            }
                        })();

                        let outcome = match pub_res {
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
                            Err(e) => {
                                // Never poison UploadJournal with a synthetic failure when the
                                // lane disconnected or disk_worker failed during verify/publish
                                // (and session wasn't cancelled).
                                if (lane_aborted_pub.load(Relaxed)
                                    || disk_failed_pub.load(Ordering::Acquire))
                                    && !ctrl.cancel.load(Relaxed)
                                {
                                    return None;
                                }
                                BatchOpOutcome {
                                    archive: None,
                                    op_id,
                                    ok: false,
                                    skipped: false,
                                    error: crate::platform::format_item_error(
                                        &e,
                                        ctrl.cancel.load(Relaxed),
                                    ),
                                    published_mtime_sec: 0,
                                    published_mtime_nsec: 0,
                                    published_file_id: 0,
                                }
                            }
                        };
                        Some((op_id, token, outcome))
                    };

                    let drained: Vec<PendingPublish> = std::mem::take(&mut batch);
                    #[cfg(any(target_os = "linux", target_os = "android"))]
                    let needs_per_file_sync = batch_needs_pre_flush && matches!(flushed, Ok(false));
                    #[cfg(not(any(target_os = "linux", target_os = "android")))]
                    let needs_per_file_sync = true;
                    let use_parallel = drained.len() > 1
                        && (init_ref.verify
                            || init_ref.retain
                            || !init_ref.expected.is_empty()
                            || needs_per_file_sync);
                    let results: Vec<(u32, String, BatchOpOutcome)> = if use_parallel {
                        use rayon::prelude::*;
                        drained.into_par_iter().filter_map(run_one).collect()
                    } else {
                        drained.into_iter().filter_map(run_one).collect()
                    };

                    for (op_id, token, mut outcome) in results {
                        if outcome.error.len() > detail_budget {
                            outcome.error = if let Some(prefix) =
                                crate::platform::fatal_error_prefix(&outcome.error)
                            {
                                format!("{prefix} 写入失败")
                            } else if outcome.ok {
                                "已写入，清理失败".into()
                            } else {
                                "写入失败".into()
                            };
                        } else {
                            detail_budget -= outcome.error.len();
                        }
                        if outcome.ok {
                            state.items_processed.fetch_add(1, Relaxed);
                        }
                        if !token.is_empty() {
                            // Record both ok and finalized non-aborted error outcomes so ResumeQuery
                            // resolves every committed pipelined file accurately across retries.
                            ctrl.record_token_completion(&token, outcome.clone());
                        }
                        saved_ref.insert(
                            op_id,
                            Frame {
                                msg_type: MsgType::FileReceipt,
                                flags: 0,
                                stream_id: sid,
                                payload: encode_file_ack(&outcome),
                            },
                        );
                    }

                    if disk_failed_pub.load(Ordering::Acquire) {
                        break;
                    }

                    if state.drop_frame.load(Relaxed) == MsgType::FileInline as u8 {
                        continue;
                    }
                    if state.take_drop_frame(MsgType::FileReceipt) {
                        let _ = socket.shutdown(std::net::Shutdown::Both);
                        bail!("测试连接中断");
                    }

                    for op_id in ids {
                        if let Some(frame) = saved_ref.get(&op_id)
                            && out_tx_pub
                                .send(UploadTxMsg::Receipt(frame.clone()))
                                .is_err()
                        {
                            return Ok(());
                        }
                    }
                }
                if disk_failed_pub.load(Ordering::Acquire) {
                    return Ok(());
                }
                if state.take_drop_frame(MsgType::FileInline) {
                    let _ = socket.shutdown(std::net::Shutdown::Both);
                    bail!("测试连接中断");
                }
                let _ = out_tx_pub.send(UploadTxMsg::Eos);
                Ok(())
            })?;

        drop(out_tx);

        // Stage 1 & 4: Full-Duplex Network Reader & Writer
        struct SetOnDrop<'a>(&'a AtomicBool, bool);
        impl Drop for SetOnDrop<'_> {
            fn drop(&mut self) {
                if self.1 {
                    self.0.store(true, Relaxed);
                }
            }
        }
        let err_sent = Arc::new(AtomicBool::new(false));
        let err_sent_rx = err_sent.clone();
        let err_sent_tx = err_sent.clone();
        let socket_tx = stream.try_clone_socket().ok();
        let net_res = stream::duplex(
            stream,
            move |mut input, stopped| {
                let mut abort_guard = SetOnDrop(&lane_aborted_rx, true);
                let mut metadata = 0usize;
                let mut seen = HashSet::new();
                let mut seen_commits = HashSet::new();
                let mut drain_only = false;
                while !ctrl.cancel.load(Relaxed) && !stopped.load(Relaxed) {
                    if !drain_only && err_sent_rx.load(Relaxed) {
                        drain_only = true;
                    }
                    let frame = match read_frame_with_pool(&mut input, |len| {
                        (len >= 64 * 1024)
                            .then(|| chunk_pool_rx.try_recv().ok())
                            .flatten()
                    }) {
                        Ok(f) => f,
                        Err(_) if drain_only || err_sent_rx.load(Relaxed) => {
                            // Peer closed or 3s drain timeout fired after UploadTxMsg::Error:
                            // exit cleanly so net_tx flushes the error frame without TCP RST!
                            abort_guard.1 = false;
                            drop(disk_tx);
                            return Ok(());
                        }
                        Err(e) => return Err(e),
                    };
                    if drain_only {
                        if frame.msg_type == MsgType::FileInline && frame.is_eos() {
                            abort_guard.1 = false;
                            drop(disk_tx);
                            return Ok(());
                        }
                        continue;
                    }
                    ensure!(frame.stream_id == sid, "联机上传流编号不匹配");
                    match frame.msg_type {
                        MsgType::FileInline => {
                            if frame.is_eos() {
                                ensure!(frame.payload.is_empty(), "联机文件流结束标志无效");
                                clean_eos_rx.store(true, std::sync::atomic::Ordering::Release);
                                abort_guard.1 = false;
                                drop(disk_tx);
                                return Ok(());
                            }
                            let space = state.buffer.reserve(frame.payload.len(), stopped)?;
                            let file = decode_stream_file(frame.payload)?;
                            state
                                .bytes_recv
                                .fetch_add(file.data().len() as u64, Relaxed);
                            metadata += 128 + file.name.len();
                            ensure!(metadata <= MAX_STREAM_METADATA, "联机文件元数据过大");
                            ensure!(seen.insert(file.op_id), "联机文件编号重复");
                            if disk_tx.send(UploadRxOp::Inline(space, file)).is_err() {
                                if ctrl.cancel.load(Relaxed) || stopped.load(Relaxed) {
                                    bail!("文件写入已停止");
                                }
                                drain_only = true;
                            }
                        }
                        MsgType::FileBegin => {
                            let begin = decode_file_begin(&frame.payload)?;
                            metadata += 128 + begin.name.len();
                            ensure!(metadata <= MAX_STREAM_METADATA, "联机文件元数据过大");
                            ensure!(seen.insert(begin.op_id), "联机文件编号重复");
                            if disk_tx.send(UploadRxOp::LargeBegin(begin)).is_err() {
                                if ctrl.cancel.load(Relaxed) || stopped.load(Relaxed) {
                                    bail!("文件写入已停止");
                                }
                                drain_only = true;
                            }
                        }
                        MsgType::FileChunk => {
                            let (op_id, offset, data) = decode_file_chunk(&frame.payload)?;
                            state.bytes_recv.fetch_add(data.len() as u64, Relaxed);
                            if state.take_drop_frame(MsgType::FileChunk) {
                                return Err(std::io::Error::from(
                                    std::io::ErrorKind::ConnectionReset,
                                )
                                .into());
                            }
                            let space = state.buffer.reserve(frame.payload.len(), stopped)?;
                            if disk_tx
                                .send(UploadRxOp::LargeChunk(
                                    space,
                                    op_id,
                                    offset,
                                    frame.flags,
                                    frame.payload,
                                ))
                                .is_err()
                            {
                                if ctrl.cancel.load(Relaxed) || stopped.load(Relaxed) {
                                    bail!("文件写入已停止");
                                }
                                drain_only = true;
                            }
                        }
                        MsgType::DeltaPatchFrame => {
                            ensure!(frame.payload.len() >= 4, "差分帧缺少 op_id");
                            let op_id = u32::from_le_bytes(frame.payload[0..4].try_into()?);
                            state
                                .bytes_recv
                                .fetch_add((frame.payload.len() - 4) as u64, Relaxed);
                            let space = state.buffer.reserve(frame.payload.len(), stopped)?;
                            if disk_tx
                                .send(UploadRxOp::LargeDelta(space, op_id, frame.payload))
                                .is_err()
                            {
                                if ctrl.cancel.load(Relaxed) || stopped.load(Relaxed) {
                                    bail!("文件写入已停止");
                                }
                                drain_only = true;
                            }
                        }
                        MsgType::FileCommit => {
                            let commit = decode_file_commit(&frame.payload)?;
                            ensure!(
                                seen.contains(&commit.op_id) && seen_commits.insert(commit.op_id),
                                "收到无效或重复的大文件提交帧"
                            );
                            if disk_tx.send(UploadRxOp::LargeCommit(commit)).is_err() {
                                if ctrl.cancel.load(Relaxed) || stopped.load(Relaxed) {
                                    bail!("文件写入已停止");
                                }
                                drain_only = true;
                            }
                        }
                        MsgType::CreditGrant => {
                            // 0-byte keepalive pulse from client during pause / slow disk read
                        }
                        MsgType::Cancel => bail!("传输已取消"),
                        other => bail!("上传流收到意外帧：{other:?}"),
                    }
                }
                if drain_only || err_sent_rx.load(Relaxed) {
                    abort_guard.1 = false;
                    drop(disk_tx);
                    return Ok(());
                }
                bail!("会话已取消")
            },
            |output, stopped| {
                let mut abort_guard = SetOnDrop(&lane_aborted_tx, true);
                let mut output = BufWriter::with_capacity(256 * 1024, output);
                let mut pending_credit: usize = 0;
                let credit_coalesce: usize = if init_ref.initial_window_bytes > 0 {
                    (init_ref.initial_window_bytes as usize / 8).clamp(256 * 1024, 4 * 1024 * 1024)
                } else {
                    1024 * 1024
                };

                let flush_credit =
                    |out: &mut BufWriter<&mut dyn Write>, credit: &mut usize| -> Result<()> {
                        while *credit > 0 {
                            let take = (*credit).min(u32::MAX as usize) as u32;
                            *credit -= take as usize;
                            let payload = encode_credit_grant(CreditGrantRecord {
                                bytes_delta: take,
                                window_ceiling: 0,
                            });
                            queue_payload(out, MsgType::CreditGrant, 0, sid, &payload, false)?;
                        }
                        Ok(())
                    };

                loop {
                    if stopped.load(Relaxed) {
                        break;
                    }
                    let msg = if pending_credit > 0 {
                        match out_rx.recv_timeout(Duration::from_millis(15)) {
                            Ok(m) => m,
                            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                                flush_credit(&mut output, &mut pending_credit)?;
                                output.flush()?;
                                continue;
                            }
                            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
                        }
                    } else {
                        match out_rx.recv_timeout(Duration::from_secs(12)) {
                            Ok(m) => m,
                            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                                // Keep client alive during slow HDD verify/archive commits
                                let hb = encode_credit_grant(CreditGrantRecord {
                                    bytes_delta: 0,
                                    window_ceiling: 0,
                                });
                                write_payload(
                                    &mut output,
                                    MsgType::CreditGrant,
                                    0,
                                    sid,
                                    &hb,
                                    false,
                                )?;
                                continue;
                            }
                            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
                        }
                    };
                    match msg {
                        UploadTxMsg::Credit(n) => {
                            pending_credit = pending_credit.saturating_add(n);
                            if pending_credit >= credit_coalesce {
                                flush_credit(&mut output, &mut pending_credit)?;
                                output.flush()?;
                            }
                        }
                        UploadTxMsg::Receipt(frame) => {
                            if pending_credit >= credit_coalesce {
                                flush_credit(&mut output, &mut pending_credit)?;
                            }
                            queue_payload(
                                &mut output,
                                MsgType::FileReceipt,
                                0,
                                sid,
                                &frame.payload,
                                false,
                            )?;
                            if out_rx.is_empty() {
                                // Piggyback any pending credit into the same TLS flush!
                                if pending_credit > 0 {
                                    flush_credit(&mut output, &mut pending_credit)?;
                                }
                                output.flush()?;
                            }
                        }
                        UploadTxMsg::Error(frame) => {
                            write_frame(&mut output, &frame, false)?;
                            err_sent_tx.store(true, Relaxed);
                            if let Some(ref sock) = socket_tx {
                                let _ = sock.set_read_timeout(Some(Duration::from_secs(3)));
                            }
                            abort_guard.1 = false;
                            return Ok(());
                        }
                        UploadTxMsg::Eos => {
                            flush_credit(&mut output, &mut pending_credit)?;
                            write_payload(
                                &mut output,
                                MsgType::FileReceipt,
                                FLAG_EOS,
                                sid,
                                &[],
                                false,
                            )?;
                            abort_guard.1 = false;
                            return Ok(());
                        }
                    }
                }
                Ok(())
            },
        );

        let disk_res = disk_worker
            .join()
            .map_err(|_| anyhow::anyhow!("联机暂存写盘线程中断"))?;
        let pub_res = pub_worker
            .join()
            .map_err(|_| anyhow::anyhow!("联机文件发布线程中断"))?;
        net_res.and(disk_res).and(pub_res)
    })
}

// --- Zero-Re-Read Resume Query Handler ---

fn handle_resume_query(
    stream: &mut PeerStream,
    frame: Frame,
    ctrl: &ActiveController,
    state: &ServerConfigState,
) -> Result<()> {
    let policy = state.security_policy();
    let sid = frame.stream_id;
    let req: ResumeQueryReq = frame.decode_json()?;
    // Supersede and drain any half-open previous lane sharing `req.stream_id`
    // so `completed_tokens` and `ctrl.resumable` reflect all committed & staged state.
    if req.stream_id != 0
        && let Some(receipt) = ctrl.find_receipt(req.stream_id)
    {
        let (_attempt, _frames) = receipt.claim(stream)?;
    }
    if let Some(done) = ctrl.lookup_token_completion(&req.transfer_token) {
        return write_frame(
            stream,
            &Frame::json(
                MsgType::ResumeInfo,
                sid,
                &ResumeInfoResp {
                    completed: Some(done),
                    resume_offset: 0,
                    resume_tail_hash: None,
                },
            )?,
            false,
        );
    }
    let res = (|| -> Result<ResumeInfoResp> {
        let root = policy.authorize_root(&req.root_path, false)?;
        let target = policy.resolve_rel_nonempty(&root, &req.rel_path, false)?;
        let mut map = ctrl.resumable.lock_ok();
        map.retain(|_, v| v.created.elapsed() < Duration::from_secs(120));
        let info = if let Some(staged) = map.get(&req.transfer_token).filter(|s| {
            s.target_path == target
                && s.expected_total_size == req.expected_size
                && s.written > 0
                && s.written < req.expected_size
                && s.temp
                    .as_file()
                    .metadata()
                    .is_ok_and(|m| m.len() == s.written)
        }) {
            // Zero disk re-read! Trailing 64 KiB hash is computed directly from RAM!
            let tail_hash = (!staged.tail_64k.is_empty())
                .then(|| XxHash3_128::oneshot(&staged.tail_64k).to_le_bytes());
            ResumeInfoResp {
                completed: None,
                resume_offset: staged.written,
                resume_tail_hash: tail_hash,
            }
        } else {
            ResumeInfoResp {
                completed: None,
                resume_offset: 0,
                resume_tail_hash: None,
            }
        };
        Ok(info)
    })();
    match res {
        Ok(info) => write_frame(
            stream,
            &Frame::json(MsgType::ResumeInfo, sid, &info)?,
            false,
        ),
        Err(e) => {
            let msg = crate::platform::format_item_error(&e, ctrl.cancel.load(Relaxed));
            let code = if msg.starts_with("ERR_AUTH:") {
                "ERR_AUTH"
            } else {
                "ERR_RESUME"
            };
            write_frame(
                stream,
                &Frame::error(MsgType::ResumeInfo, sid, code, msg),
                false,
            )
        }
    }
}

// --- v2 Unified Full-Duplex Pipelined Download (`FetchOpen`) ---

enum FetchProdMsg {
    Inline {
        _lane_space: stream::Space,
        _space: stream::Space,
        data: Vec<u8>,
        preframed: bool,
        credit_cost: usize,
        file_bytes: u64,
    },
    LargeBegin(Vec<u8>),
    LargeChunk {
        _lane_space: stream::Space,
        _space: stream::Space,
        data: Vec<u8>,
        preframed: bool,
        credit_cost: usize,
        chunk_bytes: u64,
    },
    LargeCommit(Vec<u8>),
    ItemError(Vec<u8>),
    Error(String),
}

fn handle_fetch_download(
    stream: &mut PeerStream,
    init_frame: Frame,
    ctrl: &ActiveController,
    state: &ServerConfigState,
) -> Result<()> {
    let init_pol_gen = state.policy_generation.load(Relaxed);
    let policy = state.security_policy();
    let sid = init_frame.stream_id;
    let init: FetchOpenReq = init_frame.decode_json()?;
    let (_root, resolved_dirs) =
        match (|| -> Result<(PathBuf, Vec<std::result::Result<PathBuf, String>>)> {
            let root = policy.authorize_root(&init.root_path, true)?;
            let mut rdirs = Vec::with_capacity(init.dirs.len());
            for rel_dir in &init.dirs {
                if rel_dir.is_empty() {
                    rdirs.push(Ok(root.clone()));
                } else {
                    match policy.resolve_rel(&root, rel_dir, false) {
                        Ok(dir) => rdirs.push(Ok(dir)),
                        Err(e) if init.continue_on_error => rdirs.push(Err(format!("{e:#}"))),
                        Err(e) => return Err(e),
                    }
                }
            }
            Ok((root, rdirs))
        })() {
            Ok(r) => r,
            Err(e) => {
                write_frame(
                    stream,
                    &Frame::error(MsgType::FileInline, sid, "ERR_AUTH", format!("{e:#}")),
                    false,
                )?;
                return Ok(());
            }
        };
    let credits = Arc::new(CreditPool::new(init.window_bytes as usize)?);
    // Cap each lane's read-ahead to its own negotiated window (`init.window_bytes`) so a fast
    // lane cannot hoard 100% of the server-wide `state.fetch_buffer` and starve sibling lanes.
    let lane_fetch_buf =
        stream::Buffer::new((init.window_bytes as usize).max(crate::flow::MIN_WINDOW));
    let _activity = state.begin_activity(if init.files.len() == 1 {
        format!("正在发送 {}", init.files[0].name)
    } else {
        format!("正在发送 {} 个文件", init.files.len())
    });

    let (tx, rx) = crossbeam_channel::unbounded::<FetchProdMsg>();
    let (chunk_pool_tx, chunk_pool_rx) = crossbeam_channel::bounded::<Vec<u8>>(16);
    let chunk_pool_tx_prod = chunk_pool_tx.clone();
    let stopped_prod = Arc::new(AtomicBool::new(false));
    let stopped_bg = stopped_prod.clone();
    let init_ref = &init;
    let resolved_dirs_ref = &resolved_dirs;
    let credits_rx = credits.clone();
    let credits_tx = credits.clone();

    std::thread::scope(|scope| {
        // Producer thread: read ahead from disk, compute streaming xxHash3_128, feed Duplex Writer
        let producer = std::thread::Builder::new()
            .name("peer-v2-fetch-read".into())
            .spawn_scoped(scope, move || -> Result<()> {
                let mut cached_pol_gen = init_pol_gen;
                let mut cached_pol = policy;
                let chunk_cap =
                    ((init_ref.window_bytes as usize) / 8).clamp(256 * 1024, 1024 * 1024);
                for item in &init_ref.files {
                    if ctrl.cancel.load(Relaxed) || stopped_bg.load(Relaxed) {
                        break;
                    }
                    let cur_gen = state.policy_generation.load(Relaxed);
                    if cur_gen != cached_pol_gen {
                        cached_pol = state.security_policy();
                        cached_pol_gen = cur_gen;
                        // Re-authorize root immediately when user narrows/revokes AccessScope live!
                        if let Err(e) = cached_pol.authorize_root(&init_ref.root_path, true) {
                            let msg = format!("ERR_AUTH: {e:#}");
                            let _ = tx.send(FetchProdMsg::Error(msg));
                            return Err(e);
                        }
                    }
                    let mut policy_revoked = false;
                    let item_res: Result<()> = (|| {
                        let rel_dir = init_ref
                            .dirs
                            .get(item.dir_id as usize)
                            .map(String::as_str)
                            .with_context(|| format!("无效的目录索引：{}", item.dir_id))?;
                        let rel = if rel_dir.is_empty() {
                            item.name.clone()
                        } else {
                            format!("{rel_dir}/{}", item.name)
                        };
                        let parent = match resolved_dirs_ref.get(item.dir_id as usize) {
                            Some(Ok(p)) => p,
                            Some(Err(msg)) => bail!("{msg}"),
                            None => bail!("无效的目录索引：{}", item.dir_id),
                        };
                        let full =
                            cached_pol.resolve_child_for_nofollow_open(parent, &item.name)?;
                        let (mut f, meta) = open_read_with_meta(&full)?;
                        ensure!(meta.is_file(), "来源不是普通文件：{rel}");
                        ensure!(
                            item.expected_file_id == 0
                                || item.expected_file_id == fs_ops::meta_file_id(&meta),
                            "来源文件已被替换，请重新比较：{rel}"
                        );
                        if let DownloadSource::Preview(expected) = &item.source {
                            check_expectation_metadata(expected, &meta)?;
                        }
                        let size = meta.len();
                        ensure!(
                            size == item.source.size() && item.offset <= size,
                            "远程文件大小与预览不一致：{rel}"
                        );
                        let (mtime_sec, mtime_nsec) =
                            fs_ops::system_time_to_sec_nsec(meta.modified()?);
                        #[cfg(unix)]
                        let mode = {
                            use std::os::unix::fs::PermissionsExt;
                            meta.permissions().mode()
                        };
                        #[cfg(not(unix))]
                        let mode = 0u32;
                        let file_id = fs_ops::meta_file_id(&meta);

                        if size <= SMALL_FILE_THRESHOLD && item.offset == 0 {
                            let need = size as usize + item.name.len() + 64;
                            let lane_space =
                                lane_fetch_buf.reserve_until(need, &stopped_bg, || {
                                    ctrl.cancel.load(Relaxed)
                                })?;
                            let space =
                                state.fetch_buffer.reserve_until(need, &stopped_bg, || {
                                    ctrl.cancel.load(Relaxed)
                                })?;
                            let (payload, _) = encode_stream_file(
                                &mut f,
                                item.op_id,
                                item.dir_id,
                                &item.name,
                                (mtime_sec, mtime_nsec),
                                mode,
                                size,
                            )?;
                            let after = f.metadata()?;
                            ensure!(
                                after.len() == size && after.modified()? == meta.modified()?,
                                "文件在读取期间发生变化：{rel}"
                            );
                            let credit_cost = payload.len();
                            let (data, preframed) = if init_ref.allow_lz4
                                && !lz4::is_precompressed_name(&item.name)
                            {
                                match try_build_lz4_frame(MsgType::FileInline, 0, sid, &payload)? {
                                    Some(wire) => (wire, true),
                                    None => (payload, false),
                                }
                            } else {
                                (payload, false)
                            };
                            let _ = tx.send(FetchProdMsg::Inline {
                                _lane_space: lane_space,
                                _space: space,
                                data,
                                preframed,
                                credit_cost,
                                file_bytes: size,
                            });
                        } else {
                            prepare_nocache_before_io(&f);
                            let begin = encode_file_begin(&FileBeginRecord {
                                op_id: item.op_id,
                                dir_id: item.dir_id,
                                name: item.name.clone(),
                                size,
                                mtime_sec,
                                mtime_nsec,
                                mode,
                                file_id,
                                flags: 0,
                                resume_offset: item.offset,
                                transfer_token: String::new(),
                            });
                            if tx.send(FetchProdMsg::LargeBegin(begin)).is_err() {
                                return Ok(());
                            }
                            if item.offset > 0 {
                                f.seek(SeekFrom::Start(item.offset))?;
                            }
                            let allow_lz4 =
                                init_ref.allow_lz4 && !lz4::is_precompressed_name(&item.name);
                            let mut lz4_skip_left = 0u32;
                            let mut lz4_miss_streak = 0u32;
                            let mut remaining = size.saturating_sub(item.offset);
                            let mut offset = item.offset;
                            let mut hasher = XxHash3_128::new();
                            let file_chunk_cap = size.clamp(1, chunk_cap as u64) as usize;
                            while remaining > 0 {
                                ensure!(
                                    !ctrl.cancel.load(Relaxed) && !stopped_bg.load(Relaxed),
                                    "联机数据流已停止"
                                );
                                let cur_gen = state.policy_generation.load(Relaxed);
                                if cur_gen != cached_pol_gen {
                                    cached_pol = state.security_policy();
                                    cached_pol_gen = cur_gen;
                                    if let Err(e) = cached_pol
                                        .authorize_root(&init_ref.root_path, true)
                                        .and_then(|_| cached_pol.check_scope(&full, &full))
                                    {
                                        policy_revoked = true;
                                        return Err(e);
                                    }
                                }
                                let want = remaining.min(file_chunk_cap as u64) as usize;
                                let need = want + FILE_CHUNK_HDR_LEN;
                                let lane_space =
                                    lane_fetch_buf.reserve_until(need, &stopped_bg, || {
                                        ctrl.cancel.load(Relaxed)
                                    })?;
                                let space =
                                    state.fetch_buffer.reserve_until(need, &stopped_bg, || {
                                        ctrl.cancel.load(Relaxed)
                                    })?;
                                let need_len = FILE_CHUNK_HDR_LEN + want;
                                let mut payload = chunk_pool_rx.try_recv().unwrap_or_default();
                                if payload.len() < need_len {
                                    payload.resize(need_len, 0);
                                } else {
                                    payload.truncate(need_len);
                                }
                                payload[0..4].copy_from_slice(&item.op_id.to_le_bytes());
                                payload[4..12].copy_from_slice(&offset.to_le_bytes());
                                let start = FILE_CHUNK_HDR_LEN;
                                let mut filled = 0usize;
                                while filled < want {
                                    match f.read(&mut payload[start + filled..start + want]) {
                                        Ok(0) => break,
                                        Ok(n) => filled += n,
                                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {
                                            continue;
                                        }
                                        Err(e) => return Err(e.into()),
                                    }
                                }
                                ensure!(filled > 0, "文件读取期间发生截断：{rel}");
                                payload.truncate(start + filled);
                                let data_slice = &payload[start..];
                                if item.offset == 0 {
                                    hasher.write(data_slice);
                                }
                                let credit_cost = payload.len();
                                let (data, preframed) = if !allow_lz4 {
                                    (payload, false)
                                } else if lz4_skip_left > 0 {
                                    lz4_skip_left -= 1;
                                    (payload, false)
                                } else if let Some(wire) =
                                    try_build_lz4_frame(MsgType::FileChunk, 0, sid, &payload)?
                                {
                                    lz4_miss_streak = 0;
                                    // Recycle uncompressed chunk buffer immediately on producer!
                                    if payload.capacity() >= 256 * 1024
                                        && payload.len() >= 256 * 1024
                                    {
                                        let _ = chunk_pool_tx_prod.try_send(payload);
                                    }
                                    (wire, true)
                                } else {
                                    lz4_miss_streak += 1;
                                    if lz4_miss_streak >= 2 {
                                        lz4_skip_left = 32;
                                        lz4_miss_streak = 0;
                                    }
                                    (payload, false)
                                };
                                offset += filled as u64;
                                remaining -= filled as u64;
                                if tx
                                    .send(FetchProdMsg::LargeChunk {
                                        _lane_space: lane_space,
                                        _space: space,
                                        data,
                                        preframed,
                                        credit_cost,
                                        chunk_bytes: filled as u64,
                                    })
                                    .is_err()
                                {
                                    return Ok(());
                                }
                            }
                            let end = f.metadata()?;
                            ensure!(
                                end.len() == size && end.modified()? == meta.modified()?,
                                "远程文件读取期间改变：{rel}"
                            );
                            drop_page_cache(&f);
                            let commit = encode_file_commit(&FileCommitRecord {
                                op_id: item.op_id,
                                total_size: size,
                                xxh3_128: if item.offset == 0 {
                                    hasher.finish_128().to_le_bytes()
                                } else {
                                    [0; 16]
                                },
                            });
                            let _ = tx.send(FetchProdMsg::LargeCommit(commit));
                        }
                        Ok(())
                    })();
                    if let Err(e) = item_res {
                        if policy_revoked {
                            let _ = tx.send(FetchProdMsg::Error(format!("ERR_AUTH: {e:#}")));
                            return Err(e);
                        }
                        if ctrl.cancel.load(Relaxed) || stopped_bg.load(Relaxed) {
                            break;
                        }
                        if init_ref.continue_on_error {
                            let ack = encode_file_ack(&BatchOpOutcome {
                                archive: None,
                                op_id: item.op_id,
                                ok: false,
                                skipped: true,
                                error: crate::platform::format_item_error(
                                    &e,
                                    ctrl.cancel.load(Relaxed),
                                ),
                                published_mtime_sec: 0,
                                published_mtime_nsec: 0,
                                published_file_id: 0,
                            });
                            if tx.send(FetchProdMsg::ItemError(ack)).is_err() {
                                break;
                            }
                            continue;
                        }
                        let _ = tx.send(FetchProdMsg::Error(
                            crate::platform::format_remote_read_error(&e),
                        ));
                        return Err(e);
                    }
                }
                drop(tx);
                Ok(())
            })?;

        // Full-duplex Network I/O: Writer streams files while Reader continuously absorbs CreditGrants
        struct FetchRxGuard<'a> {
            stopped_prod: &'a AtomicBool,
            credits: &'a CreditPool,
        }
        impl Drop for FetchRxGuard<'_> {
            fn drop(&mut self) {
                self.stopped_prod.store(true, Relaxed);
                self.credits.close();
            }
        }
        let err_sent = Arc::new(AtomicBool::new(false));
        let err_sent_rx = err_sent.clone();
        let err_sent_tx = err_sent.clone();
        let sock_tx = stream.try_clone_socket().ok();
        let stopped_prod_rx = stopped_prod.clone();
        let net_res = stream::duplex(
            stream,
            |mut input, stopped| {
                let _guard = FetchRxGuard {
                    stopped_prod: &stopped_prod_rx,
                    credits: &credits_rx,
                };
                while !ctrl.cancel.load(Relaxed)
                    && !stopped.load(Relaxed)
                    && !err_sent_rx.load(Relaxed)
                {
                    let frame = read_frame(&mut input)?;
                    ensure!(frame.stream_id == sid, "下载流控制帧编号不匹配");
                    match frame.msg_type {
                        MsgType::CreditGrant => {
                            if frame.is_eos() {
                                // Client acknowledged end-of-stream and released the lane!
                                return Ok(());
                            }
                            let grant = decode_credit_grant(&frame.payload)?;
                            credits_rx
                                .grant(grant.bytes_delta as usize, grant.window_ceiling as usize)?;
                        }
                        MsgType::Cancel => {
                            bail!("下载已取消");
                        }
                        other => bail!("下载流收到意外控制帧：{other:?}"),
                    }
                }
                Ok(())
            },
            |output, stopped| {
                let mut output = BufWriter::with_capacity(256 * 1024, output);
                let mut last_tx = Instant::now();
                let maybe_hb =
                    |output: &mut BufWriter<&mut dyn Write>, last_tx: &mut Instant| -> Result<()> {
                        if last_tx.elapsed() >= Duration::from_secs(12) {
                            let hb = encode_credit_grant(CreditGrantRecord {
                                bytes_delta: 0,
                                window_ceiling: 0,
                            });
                            write_payload(output, MsgType::CreditGrant, 0, sid, &hb, false)?;
                            *last_tx = Instant::now();
                        }
                        Ok(())
                    };
                loop {
                    if stopped.load(Relaxed) || ctrl.cancel.load(Relaxed) {
                        stopped_prod.store(true, Relaxed);
                        break;
                    }
                    let wait = if !output.buffer().is_empty() {
                        Duration::from_millis(1)
                    } else {
                        Duration::from_millis(50)
                    };
                    let msg = match rx.recv_timeout(wait) {
                        Ok(msg) => msg,
                        Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                            if !output.buffer().is_empty() {
                                output.flush()?;
                            }
                            maybe_hb(&mut output, &mut last_tx)?;
                            continue;
                        }
                        Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
                    };
                    match msg {
                        FetchProdMsg::Inline {
                            _lane_space,
                            _space,
                            data,
                            preframed,
                            credit_cost,
                            file_bytes,
                        } => {
                            while !credits_tx.try_acquire(credit_cost) {
                                output.flush()?;
                                if credits_tx.acquire_timeout(
                                    credit_cost,
                                    Duration::from_secs(12),
                                    stopped,
                                    || ctrl.cancel.load(Relaxed),
                                )? {
                                    break;
                                }
                                maybe_hb(&mut output, &mut last_tx)?;
                            }
                            if preframed {
                                queue_preframed(&mut output, MsgType::FileInline, &data)?;
                            } else {
                                queue_payload(
                                    &mut output,
                                    MsgType::FileInline,
                                    0,
                                    sid,
                                    &data,
                                    false,
                                )?;
                            }
                            last_tx = Instant::now();
                            state.bytes_sent.fetch_add(file_bytes, Relaxed);
                            state.items_processed.fetch_add(1, Relaxed);
                        }
                        FetchProdMsg::LargeBegin(payload) => {
                            queue_payload(
                                &mut output,
                                MsgType::FileBegin,
                                0,
                                sid,
                                &payload,
                                false,
                            )?;
                            last_tx = Instant::now();
                        }
                        FetchProdMsg::LargeChunk {
                            _lane_space,
                            _space,
                            data,
                            preframed,
                            credit_cost,
                            chunk_bytes,
                        } => {
                            while !credits_tx.try_acquire(credit_cost) {
                                output.flush()?;
                                if credits_tx.acquire_timeout(
                                    credit_cost,
                                    Duration::from_secs(12),
                                    stopped,
                                    || ctrl.cancel.load(Relaxed),
                                )? {
                                    break;
                                }
                                maybe_hb(&mut output, &mut last_tx)?;
                            }
                            if preframed {
                                queue_preframed(&mut output, MsgType::FileChunk, &data)?;
                            } else {
                                queue_payload(
                                    &mut output,
                                    MsgType::FileChunk,
                                    0,
                                    sid,
                                    &data,
                                    false,
                                )?;
                                if data.capacity() >= 256 * 1024 && data.len() >= 256 * 1024 {
                                    let _ = chunk_pool_tx.try_send(data);
                                }
                            }
                            last_tx = Instant::now();
                            state.bytes_sent.fetch_add(chunk_bytes, Relaxed);
                            if state.take_drop_frame(MsgType::FetchOpen) {
                                return Err(std::io::Error::from(
                                    std::io::ErrorKind::ConnectionReset,
                                )
                                .into());
                            }
                        }
                        FetchProdMsg::LargeCommit(payload) => {
                            queue_payload(
                                &mut output,
                                MsgType::FileCommit,
                                0,
                                sid,
                                &payload,
                                false,
                            )?;
                            state.items_processed.fetch_add(1, Relaxed);
                            output.flush()?;
                            last_tx = Instant::now();
                        }
                        FetchProdMsg::ItemError(payload) => {
                            queue_payload(
                                &mut output,
                                MsgType::FileReceipt,
                                0,
                                sid,
                                &payload,
                                false,
                            )?;
                            output.flush()?;
                            last_tx = Instant::now();
                        }
                        FetchProdMsg::Error(msg) => {
                            let code = if msg.starts_with("ERR_AUTH:") {
                                "ERR_AUTH"
                            } else {
                                "ERR_READ"
                            };
                            write_frame(
                                &mut output,
                                &Frame::error(MsgType::FileInline, sid, code, msg),
                                false,
                            )?;
                            err_sent_tx.store(true, Relaxed);
                            if let Some(ref sock) = sock_tx {
                                let _ = sock.set_read_timeout(Some(Duration::from_secs(3)));
                            }
                            stopped_prod.store(true, Relaxed);
                            return Ok(());
                        }
                    }
                }
                if !stopped.load(Relaxed) && !ctrl.cancel.load(Relaxed) {
                    write_payload(&mut output, MsgType::FileInline, FLAG_EOS, sid, &[], false)?;
                }
                Ok(())
            },
        );

        stopped_prod.store(true, Relaxed);
        credits.close();
        let prod_res = producer
            .join()
            .map_err(|_| anyhow::anyhow!("联机预读线程中断"))?;
        net_res.and(prod_res)
    })
}

fn handle_delta_sig(
    stream: &mut PeerStream,
    frame: Frame,
    ctrl: &ActiveController,
    state: &ServerConfigState,
) -> Result<()> {
    let init_pol_gen = state.policy_generation.load(Relaxed);
    let policy = state.security_policy();
    let sid = frame.stream_id;
    let req: DeltaSigReq = frame.decode_json()?;
    let res = (|| -> Result<DeltaSigResp> {
        let root = policy.authorize_root(&req.root_path, true)?;
        let full = policy.resolve_rel_nonempty(&root, &req.rel_path, false)?;
        let meta = fs::symlink_metadata(&full)?;
        ensure!(
            meta.is_file() && meta.len() >= DELTA_MIN_FILE_SIZE,
            "不满足差分条件"
        );
        let bs = if req.block_size == 0 {
            let scaled = (meta.len() / 8192).clamp(DELTA_BLOCK_SIZE as u64, 1024 * 1024);
            ((scaled + 4095) & !4095) as u32
        } else {
            req.block_size
        };
        let last_pol_gen = AtomicU64::new(init_pol_gen);
        let check_pol = || -> Result<()> {
            let cur_gen = state.policy_generation.load(Relaxed);
            if cur_gen != last_pol_gen.load(Relaxed) {
                let pol = state.security_policy();
                pol.authorize_root(&req.root_path, true)
                    .and_then(|_| pol.check_scope(&full, &full))
                    .map_err(|e| anyhow::anyhow!("ERR_AUTH: {e:#}"))?;
                last_pol_gen.store(cur_gen, Relaxed);
            }
            Ok(())
        };
        fs_ops::compute_delta_signatures(&full, bs, &ctrl.cancel, &check_pol)
    })();
    match res {
        Ok(sig) => {
            let payload = encode_delta_sig(&sig);
            write_payload(stream, MsgType::DeltaSigResp, FLAG_EOS, sid, &payload, true)
        }
        Err(e) => {
            let msg = format!("{e:#}");
            let code = if msg.starts_with("ERR_AUTH:") {
                "ERR_AUTH"
            } else {
                "ERR_DELTA"
            };
            write_frame(
                stream,
                &Frame::error(MsgType::DeltaSigResp, sid, code, msg),
                false,
            )
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn upload_batch_flush_policy(
    supports_syncfs: bool,
    all_on_root_dev: bool,
    any_replace: bool,
    verify: bool,
    any_large: bool,
    batch_len: usize,
) -> (bool, bool) {
    let batch_needs_pre_flush =
        !supports_syncfs || !all_on_root_dev || any_replace || verify || any_large;
    let use_batch_syncfs =
        supports_syncfs && all_on_root_dev && batch_needs_pre_flush && !any_large && batch_len > 1;
    (batch_needs_pre_flush, use_batch_syncfs)
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn upload_entry_flush_policy(
    supports_syncfs: bool,
    on_root_dev: bool,
    is_replace: bool,
    verify: bool,
    is_large: bool,
) -> (bool, bool) {
    let need_flush = !supports_syncfs || !on_root_dev || is_replace || verify || is_large;
    let full = is_large || verify || !supports_syncfs || !on_root_dev;
    (need_flush, full)
}

#[cfg(any(target_os = "macos", test))]
fn macos_upload_entry_needs_flush(
    root_fullfsync: bool,
    on_root_dev: bool,
    is_replace: bool,
    verify: bool,
    is_large: bool,
) -> bool {
    is_replace || verify || is_large || !root_fullfsync || !on_root_dev
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn upload_flush_policy_protects_fuse_and_nested_submounts() {
        // Trusted root + same dev: brand-new small defers to FlushVolumes syncfs().
        assert_eq!(
            upload_batch_flush_policy(true, true, false, false, false, 4),
            (false, false)
        );
        assert_eq!(
            upload_entry_flush_policy(true, true, false, false, false),
            (false, false)
        );

        // Trusted root + same dev + multi-file replace batch uses volume syncfs().
        assert_eq!(
            upload_batch_flush_policy(true, true, true, false, false, 4),
            (true, true)
        );
        assert_eq!(
            upload_entry_flush_policy(true, true, true, false, false),
            (true, false)
        );

        // Untrusted root (Linux/Android FUSE): forces per-file full fsync and disables batch syncfs.
        assert_eq!(
            upload_batch_flush_policy(false, true, false, false, false, 4),
            (true, false)
        );
        assert_eq!(
            upload_entry_flush_policy(false, true, false, false, false),
            (true, true)
        );

        // Nested submount (stage_dev != root_dev): disables batch syncfs, enables parallel pre-flush,
        // and forces full per-file fsync on off-root stages while keeping on-root brand-new deferred.
        assert_eq!(
            upload_batch_flush_policy(true, false, false, false, false, 4),
            (true, false)
        );
        assert_eq!(
            upload_entry_flush_policy(true, false, false, false, false),
            (true, true)
        );
        assert_eq!(
            upload_entry_flush_policy(true, true, false, false, false),
            (false, false)
        );

        // Verified and large entries always force full fsync and never batch syncfs when large.
        assert_eq!(
            upload_batch_flush_policy(true, true, false, false, true, 4),
            (true, false)
        );
        assert_eq!(
            upload_entry_flush_policy(true, true, false, true, false),
            (true, true)
        );
        assert_eq!(
            upload_entry_flush_policy(true, true, false, false, true),
            (true, true)
        );
    }

    #[test]
    fn macos_upload_flush_policy_gates_deferral_on_root_fullfsync_and_dev() {
        // Local APFS / journaled HFS+ root on same dev: brand-new small defers full flush to
        // F_BARRIERFSYNC + end-of-sync directory F_FULLFSYNC.
        assert!(!macos_upload_entry_needs_flush(
            true, true, false, false, false
        ));

        // Non-fullfsync root (SMB/NFS/exFAT/FAT32/macFUSE/non-journaled HFS+): forces full flush
        // even for brand-new small files on root dev.
        assert!(macos_upload_entry_needs_flush(
            false, true, false, false, false
        ));

        // Nested submount off root dev: forces full flush.
        assert!(macos_upload_entry_needs_flush(
            true, false, false, false, false
        ));

        // Replace, verify, and large files always force full flush.
        assert!(macos_upload_entry_needs_flush(
            true, true, true, false, false
        ));
        assert!(macos_upload_entry_needs_flush(
            true, true, false, true, false
        ));
        assert!(macos_upload_entry_needs_flush(
            true, true, false, false, true
        ));
    }
}
