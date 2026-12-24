//! Controller-side PeerSession client: manages mTLS control stream + parallel Data TCP lanes,
//! directory browser cache/prefetch, streaming tree scan, remote batch hashing, zero-RTT
//! per-file pipelines, and large-file adaptive/delta transfers.
use super::flow::{self, Budget, SendWindow};
use super::fs_ops::{self, DELTA_MIN_FILE_SIZE};
use super::identity::{LocalIdentity, PeerOs, SasCode};
use super::protocol::*;
use super::transport::{self, PeerStream};
use super::{lz4, stream};
use crate::engine::Progress;
use crate::model::{Deletion, Style};
use crate::safety::{MutexExt, open_read_with_meta};
use anyhow::{Context, Result, bail, ensure};
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use twox_hash::XxHash3_128;

fn interrupted(error: &anyhow::Error) -> bool {
    use std::io::ErrorKind::*;
    error.downcast_ref::<std::io::Error>().is_some_and(|e| {
        matches!(
            e.kind(),
            UnexpectedEof
                | TimedOut
                | WouldBlock
                | ConnectionAborted
                | ConnectionReset
                | ConnectionRefused
                | BrokenPipe
                | NotConnected
                | HostUnreachable
                | NetworkUnreachable
                | NetworkDown
        )
    })
}

fn checked_ack(
    frame: &Frame,
    kind: MsgType,
    ids: impl Iterator<Item = u32>,
) -> Result<Vec<BatchOpOutcome>> {
    frame.check_error()?;
    ensure!(frame.msg_type == kind, "批量确认类型不匹配");
    let outcomes = decode_batch_ack(&frame.payload)?;
    ensure!(
        outcomes.iter().map(|o| o.op_id).eq(ids),
        "批量确认缺失、重复或编号不匹配"
    );
    ensure!(
        kind == MsgType::BatchDeleteResp || !outcomes.iter().any(|o| o.skipped),
        "远程操作未完成"
    );
    Ok(outcomes)
}

/// A group can share its byte budget with concurrent large files.
#[derive(Clone, Copy)]
pub struct BatchLanes {
    pub limit: usize,
    pub other: usize,
}
impl BatchLanes {
    pub fn only(limit: usize) -> Self {
        Self { limit, other: 0 }
    }
}

// Include both per-file work and payload size. Otherwise a directory of
// thumbnails can use just one connection, or all assets can land on one lane.
fn for_data_lanes<T: Sync>(
    files: &[T],
    lanes: BatchLanes,
    size: impl Fn(&T) -> u64,
    path_len: impl Fn(&T) -> usize + Sync,
    send: impl Fn(&[T], usize) -> Result<()> + Sync,
) -> Result<()> {
    let weight = |f: &T| size(f).saturating_add(crate::engine::ITEM_COST_BYTES);
    let mut remaining = files.iter().map(&weight).fold(0u64, u64::saturating_add);
    let count = lanes
        .limit
        .clamp(1, 6)
        .min(files.len())
        .min(remaining.div_ceil(1536 * 1024) as usize);
    // Waiting for a shared reservation must never block a disk worker
    // needed to complete and release another lane's reservation.
    std::thread::scope(|scope| {
        let mut jobs = Vec::with_capacity(count);
        let mut rest = files;
        for slots in (1..=count).rev() {
            let target = remaining.div_ceil(slots as u64);
            let mut work = 0u64;
            let mut n = 0;
            while n < rest.len() - (slots - 1) && (work < target || slots == 1 || n == 0) {
                work = work.saturating_add(weight(&rest[n]));
                n += 1;
            }
            remaining = remaining.saturating_sub(work);
            let (mut lane, tail) = rest.split_at(n);
            rest = tail;
            let send = &send;
            let path_len = &path_len;
            jobs.push(
                std::thread::Builder::new()
                    .name("peer-stream".into())
                    .spawn_scoped(scope, move || {
                        while !lane.is_empty() {
                            let mut bytes = 0usize;
                            let n = lane
                                .iter()
                                .take_while(|f| {
                                    bytes += path_len(f) + 128;
                                    bytes <= MAX_STREAM_METADATA
                                })
                                .count()
                                .max(1);
                            let (items, rest) = lane.split_at(n);
                            send(items, count + lanes.other)?;
                            lane = rest;
                        }
                        Ok::<_, anyhow::Error>(())
                    })?,
            );
        }
        for job in jobs {
            job.join()
                .map_err(|_| anyhow::anyhow!("小文件传输线程中断"))??;
        }
        Ok(())
    })
}

pub type IncomingFiles = crossbeam_channel::Receiver<stream::Ready>;

pub struct UploadFile {
    pub op_id: u32,
    pub rel: String,
    pub path: std::path::PathBuf,
    pub source: FileExpectation,
    pub target: Option<FileExpectation>,
    /// The engine may have already checked and staged a stream locally.
    pub staged: bool,
}

impl UploadFile {
    fn check_source(
        &self,
        opened: Option<(&std::fs::File, std::fs::Metadata)>,
    ) -> Result<std::fs::Metadata> {
        let (_handle, meta) = match opened {
            Some((file, meta)) => (Some(file), meta),
            None => (None, std::fs::symlink_metadata(&self.path)?),
        };
        if self.staged {
            return Ok(meta);
        }
        // Windows metadata does not expose the file ID. Check it through
        // a handle instead of comparing an NTFS file index with zero.
        #[cfg(windows)]
        if self.source.file_id != 0 {
            ensure!(
                crate::engine::source_file_id(&self.path, _handle).map(|v| v.get())
                    == Some(self.source.file_id),
                "源文件已被替换，请重新比较：{}",
                self.path.display()
            );
            FileExpectation {
                file_id: 0,
                ..self.source.clone()
            }
            .check_metadata(&meta)?;
            return Ok(meta);
        }
        self.source.check_metadata(&meta)?;
        Ok(meta)
    }
}

/// An authorized, live mTLS 1.3 connection to a remote ShadowFileSync Peer.
pub struct PeerSession {
    pub device_id: String,
    pub pubkey: [u8; 32],
    pub device_name: String,
    pub os: PeerOs,
    pub remote_addr: SocketAddr,
    pub rtt: Duration,
    pub read_only: AtomicBool,
    pub restricted: AtomicBool,
    pub alive: AtomicBool,
    pub reconnecting: AtomicBool,
    /// Incremented whenever the remote peer pushes a `StatusEvent` (ReadOnly / AccessScope change).
    pub policy_epoch: AtomicU64,
    pub bytes_sent: AtomicU64,
    pub bytes_recv: AtomicU64,

    local_identity: LocalIdentity,
    session_token: String,
    control: Mutex<PeerStream>,
    control_raw: Mutex<Option<std::net::TcpStream>>,
    data_pool: Mutex<Vec<(PeerStream, Instant)>>,
    pub(super) budget: Arc<Budget>,
    next_stream_id: AtomicU32,
    /// Short-term directory browse cache (10s TTL) for instant Back/Forward & Prefetch.
    dir_cache: Mutex<DirCache>,
    listing: Mutex<()>,
}

type DirCacheKey = (String, bool, bool);
const LISTING_TTL: Duration = Duration::from_secs(10);
const LANE_TTL: Duration = Duration::from_secs(25);

#[derive(Default)]
struct DirCache {
    generation: u64,
    pages: HashMap<DirCacheKey, (Instant, Arc<ListDirResp>)>,
}

impl DirCache {
    fn clear(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.pages.clear();
    }
}

/// Progress notification while waiting for remote peer to confirm pairing.
#[allow(dead_code)]
#[derive(Clone, Debug)]
pub struct OutgoingPairState {
    pub peer_device_id: String,
    pub peer_name: String,
    pub peer_os: PeerOs,
    pub remote_addr: SocketAddr,
    pub sas: SasCode,
}

impl PeerSession {
    /// Connect to candidate addresses, complete mTLS 1.3 handshake, and either auto-authorize
    /// (if trusted) or wait for remote user confirmation (reporting SAS code via `on_pair_prompt`).
    #[cfg(test)]
    pub fn connect(
        addrs: &[SocketAddr],
        local_identity: LocalIdentity,
        local_device_name: String,
        expected_pubkey: Option<[u8; 32]>,
        on_pair_prompt: impl FnOnce(OutgoingPairState),
    ) -> Result<Arc<Self>> {
        Self::connect_cancellable(
            addrs,
            local_identity,
            local_device_name,
            0,
            expected_pubkey,
            |_, _| false,
            None,
            None,
            Arc::new(Budget::new(flow::DEFAULT_MIB)),
            on_pair_prompt,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn connect_cancellable(
        addrs: &[SocketAddr],
        local_identity: LocalIdentity,
        local_device_name: String,
        listen_port: u16,
        expected_pubkey: Option<[u8; 32]>,
        is_locally_trusted: impl Fn(&str, &[u8; 32]) -> bool,
        cancel_flag: Option<Arc<AtomicBool>>,
        cancel_sock: Option<Arc<Mutex<Option<std::net::TcpStream>>>>,
        budget: Arc<Budget>,
        on_pair_prompt: impl FnOnce(OutgoingPairState),
    ) -> Result<Arc<Self>> {
        if cancel_flag.as_ref().is_some_and(|c| c.load(Relaxed)) {
            bail!("已取消连接");
        }
        let (sock, remote_addr, rtt) = transport::connect_fastest(addrs, Duration::from_secs(6))?;
        if let Some(slot) = &cancel_sock {
            if let Ok(cloned) = sock.try_clone() {
                *slot.lock_ok() = Some(cloned);
            }
            if cancel_flag.as_ref().is_some_and(|c| c.load(Relaxed)) {
                let _ = sock.shutdown(std::net::Shutdown::Both);
                bail!("已取消连接");
            }
        }
        let mut hs = transport::handshake_client(
            sock,
            &local_identity,
            expected_pubkey,
            false,
            Duration::from_secs(15),
        )?;

        // Check whether WE locally trust this peer's verified Ed25519 pubkey (works for both
        // pinned reconnects AND cross-subnet manual IP reconnects to already-trusted peers).
        let client_trusts_peer = expected_pubkey == Some(hs.peer_pubkey)
            || is_locally_trusted(&hs.peer_device_id, &hs.peer_pubkey);

        let hello = HelloMsg {
            protocol_version: PROTOCOL_VERSION,
            capabilities: ALL_CAPABILITIES,
            device_id: local_identity.device_id.clone(),
            device_name: local_device_name.clone(),
            os: PeerOs::current(),
            app_version: env!("CARGO_PKG_VERSION").to_owned(),
            listen_port,
            client_trusts_peer,
        };
        let hello_start = Instant::now();
        write_frame(
            &mut hs.stream,
            &Frame::json(MsgType::Hello, 1, &hello)?,
            false,
        )?;

        let ack_frame = read_frame(&mut hs.stream)?;
        let rtt = rtt.max(hello_start.elapsed());
        ensure!(
            ack_frame.msg_type == MsgType::HelloAck && ack_frame.stream_id == 1,
            "联机握手响应不匹配"
        );
        let ack: HelloAckMsg = ack_frame.decode_json()?;
        check_protocol(ack.protocol_version, ack.capabilities)?;
        ensure!(
            ack.device_id == hs.peer_device_id,
            "远程设备标识与证书公钥不一致"
        );

        let (session_token, read_only, restricted) = if ack.authorized {
            // Security invariant: NEVER accept unprompted `authorized == true` from a peer we do
            // not locally trust — prevents rogue LAN hosts from silently poisoning `peers.json`.
            ensure!(
                client_trusts_peer,
                "未信任的远程设备试图跳过配对确认，已拒绝连接"
            );
            (ack.session_token, ack.read_only, ack.restricted)
        } else {
            if cancel_flag.as_ref().is_some_and(|c| c.load(Relaxed)) {
                bail!("已取消连接");
            }
            on_pair_prompt(OutgoingPairState {
                peer_device_id: ack.device_id.clone(),
                peer_name: ack.device_name.clone(),
                peer_os: ack.os,
                remote_addr,
                sas: hs.sas.clone(),
            });
            let pair_req = PairRequestMsg {
                device_name: local_device_name,
                os: PeerOs::current(),
            };
            write_frame(
                &mut hs.stream,
                &Frame::json(MsgType::PairRequest, 2, &pair_req)?,
                false,
            )?;
            hs.stream.set_read_timeout(Some(Duration::from_secs(65)))?;
            let dec_frame = read_frame(&mut hs.stream).map_err(|e| {
                if cancel_flag.as_ref().is_some_and(|c| c.load(Relaxed)) {
                    anyhow::anyhow!("已取消配对请求")
                } else {
                    e
                }
            })?;
            let dec: PairDecisionMsg = dec_frame.decode_json()?;
            ensure!(dec.accepted, "{}", dec.reason);
            (dec.session_token, dec.read_only, dec.restricted)
        };

        if let Some(slot) = &cancel_sock {
            *slot.lock_ok() = None;
        }
        hs.stream.set_read_timeout(Some(Duration::from_secs(30)))?;
        hs.stream.set_write_timeout(Some(Duration::from_secs(30)))?;
        let control_raw = hs.stream.try_clone_socket().ok();

        let session = Arc::new(Self {
            device_id: hs.peer_device_id,
            pubkey: hs.peer_pubkey,
            device_name: ack.device_name,
            os: ack.os,
            remote_addr,
            rtt,
            read_only: AtomicBool::new(read_only),
            restricted: AtomicBool::new(restricted),
            alive: AtomicBool::new(true),
            reconnecting: AtomicBool::new(false),
            policy_epoch: AtomicU64::new(0),
            bytes_sent: AtomicU64::new(0),
            bytes_recv: AtomicU64::new(0),
            local_identity,
            session_token,
            control: Mutex::new(hs.stream),
            control_raw: Mutex::new(control_raw),
            data_pool: Mutex::new(Vec::new()),
            budget,
            next_stream_id: AtomicU32::new(10),
            dir_cache: Mutex::default(),
            listing: Mutex::new(()),
        });

        // Background control watcher: drains async `StatusEvent` (ReadOnly / AccessScope toggle)
        // and `Disconnect`/EOF while idle so the Controller UI & Remote Browser update immediately.
        let weak = Arc::downgrade(&session);
        let _ = std::thread::Builder::new()
            .name("peer-ctrl-watch".into())
            .spawn(move || {
                let mut last_sweep = Instant::now();
                while let Some(sess) = weak.upgrade() {
                    if !sess.alive.load(Relaxed) {
                        break;
                    }
                    if last_sweep.elapsed() >= Duration::from_secs(1) {
                        last_sweep = Instant::now();
                        sess.expire_idle(last_sweep);
                    }
                    if let Ok(mut ctrl) = sess.control.try_lock() {
                        if !sess.alive.load(Relaxed) {
                            break;
                        }
                        match read_frame_poll(
                            &mut ctrl,
                            Duration::from_millis(2),
                            Duration::from_secs(10),
                        ) {
                            Ok(Some(frame)) => {
                                if sess.handle_async_control(&frame).is_err() {
                                    break;
                                }
                            }
                            Ok(None) => {}
                            Err(e) => {
                                if !sess.recover_control(&mut ctrl, &e) {
                                    sess.mark_dead_locked(&mut ctrl);
                                    break;
                                }
                            }
                        }
                        let _ = ctrl.set_read_timeout(Some(Duration::from_secs(30)));
                    }
                    drop(sess);
                    std::thread::sleep(Duration::from_millis(180));
                }
            });

        Ok(session)
    }

    // Checkout is LIFO. Idle lanes at the bottom may never be visited
    // again, even when the same session is used continuously.
    pub(super) fn expire_idle(&self, now: Instant) {
        self.dir_cache
            .lock_ok()
            .pages
            .retain(|_, (at, _)| now.duration_since(*at) < LISTING_TTL);
        self.data_pool
            .lock_ok()
            .retain(|(_, at)| now.duration_since(*at) < LANE_TTL);
    }

    fn release_idle(&self) {
        self.dir_cache.lock_ok().clear();
        let lanes = std::mem::take(&mut *self.data_pool.lock_ok());
        for (mut lane, _) in lanes {
            lane.shutdown();
        }
    }

    #[cfg(test)]
    pub(super) fn stream_counter(&self) -> u32 {
        self.next_stream_id.load(Relaxed)
    }

    fn next_id(&self) -> u32 {
        self.next_stream_id.fetch_add(1, Relaxed)
    }

    /// Mark session dead and immediately shut down the control socket + pooled data lanes
    /// so the serving peer releases `.shadowfilesync/writer.lock` and exits serving mode promptly.
    fn mark_dead_locked(&self, ctrl: &mut PeerStream) {
        self.alive.store(false, Relaxed);
        ctrl.shutdown();
        if let Some(raw) = self.control_raw.lock_ok().take() {
            let _ = raw.shutdown(std::net::Shutdown::Both);
        }
        self.release_idle();
    }

    /// Execute a request/response RPC on the control stream with default 30s timeout.
    fn control_rpc(&self, req: &Frame, allow_lz4: bool) -> Result<Frame> {
        self.control_rpc_with_timeout(req, allow_lz4, Duration::from_secs(30))
    }

    /// Execute a request/response RPC on the control stream with a custom read timeout,
    /// transparently handling any interleaved async `StatusEvent` / `Disconnect` frames.
    fn control_rpc_with_timeout(
        &self,
        req: &Frame,
        allow_lz4: bool,
        read_timeout: Duration,
    ) -> Result<Frame> {
        self.control_request(req, allow_lz4, read_timeout, |ctrl| {
            loop {
                let frame = read_frame(ctrl)?;
                if self.handle_async_control(&frame)? {
                    continue;
                }
                ensure!(frame.stream_id == req.stream_id, "联机响应编号不匹配");
                return Ok(frame);
            }
        })
    }

    fn recover_control(&self, ctrl: &mut PeerStream, error: &anyhow::Error) -> bool {
        if !interrupted(error) {
            return false;
        }
        self.reconnecting.store(true, Relaxed);
        let recovered = self.replace_control(ctrl);
        self.reconnecting.store(false, Relaxed);
        recovered
    }

    fn replace_control(&self, ctrl: &mut PeerStream) -> bool {
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.alive.load(Relaxed) && Instant::now() < deadline {
            match self.open_lane(LaneKind::ResumeControl) {
                Ok(next) => {
                    let Ok(raw) = next.try_clone_socket() else {
                        return false;
                    };
                    let mut slot = self.control_raw.lock_ok();
                    if !self.alive.load(Relaxed) {
                        return false;
                    }
                    *slot = Some(raw);
                    *ctrl = next;
                    self.dir_cache.lock_ok().clear();
                    return true;
                }
                Err(e) if interrupted(&e) => std::thread::sleep(Duration::from_millis(250)),
                Err(_) => break,
            }
        }
        false
    }

    // Reuse the request ID only on an authenticated replacement of the same
    // session. The peer retains the last mutation receipt until the next RPC.
    fn control_request<T>(
        &self,
        req: &Frame,
        compress: bool,
        timeout: Duration,
        mut receive: impl FnMut(&mut PeerStream) -> Result<T>,
    ) -> Result<T> {
        let mut ctrl = self.control.lock_ok();
        for attempt in 0..=2 {
            ensure!(self.alive.load(Relaxed), "与远程设备的连接已断开");
            ctrl.set_read_timeout(Some(timeout))?;
            let result = write_frame(&mut *ctrl, req, compress).and_then(|_| receive(&mut ctrl));
            let _ = ctrl.set_read_timeout(Some(Duration::from_secs(30)));
            match result {
                Err(e) if attempt < 2 && self.recover_control(&mut ctrl, &e) => continue,
                Err(e) => {
                    if interrupted(&e) {
                        self.mark_dead_locked(&mut ctrl);
                    }
                    return Err(e);
                }
                Ok(v) => return Ok(v),
            }
        }
        unreachable!()
    }

    fn handle_async_control(&self, frame: &Frame) -> Result<bool> {
        match frame.msg_type {
            MsgType::StatusEvent => {
                if let Ok(ev) = frame.decode_json::<StatusEventMsg>() {
                    self.read_only.store(ev.read_only, Relaxed);
                    self.restricted.store(
                        matches!(
                            ev.access_scope,
                            super::identity::AccessScope::RestrictedRoots { .. }
                        ),
                        Relaxed,
                    );
                    self.policy_epoch.fetch_add(1, Relaxed);
                    self.dir_cache.lock_ok().clear();
                }
                Ok(true)
            }
            MsgType::Disconnect => {
                self.alive.store(false, Relaxed);
                self.release_idle();
                bail!("远程设备已主动断开联机");
            }
            _ => Ok(false),
        }
    }

    #[cfg(test)]
    pub fn ping(&self) -> Result<Duration> {
        let sid = self.next_id();
        let start = Instant::now();
        let _ = self.control_rpc(
            &Frame {
                msg_type: MsgType::Ping,
                flags: FLAG_EOS,
                stream_id: sid,
                payload: Vec::new(),
            },
            false,
        )?;
        Ok(start.elapsed())
    }

    pub fn disconnect(&self) {
        if !self.alive.swap(false, Relaxed) {
            return;
        }
        if let Ok(mut ctrl) = self.control.try_lock() {
            let _ = write_frame(
                &mut *ctrl,
                &Frame {
                    msg_type: MsgType::Disconnect,
                    flags: FLAG_EOS,
                    stream_id: 0,
                    payload: Vec::new(),
                },
                false,
            );
            ctrl.shutdown();
        }
        // Always shut down the underlying TCP socket immediately even if an RPC holds `control`.
        if let Some(raw) = self.control_raw.lock_ok().take() {
            let _ = raw.shutdown(std::net::Shutdown::Both);
        }
        self.release_idle();
    }

    // --- Remote Directory Browser RPCs ---

    pub fn get_roots(&self, first: Option<ListDirReq>) -> Result<GetRootsResp> {
        let epoch = self.dir_cache.lock_ok().generation;
        let payload = match &first {
            Some(req) => serde_json::to_vec(req)?,
            _ => Vec::new(),
        };
        let resp = self.control_rpc(
            &Frame {
                msg_type: MsgType::GetRoots,
                flags: FLAG_EOS,
                stream_id: self.next_id(),
                payload,
            },
            false,
        )?;
        let mut roots: GetRootsResp = resp.decode_json()?;
        if let (Some(page), Some(req)) = (roots.first_page.take(), first) {
            let path = if req.path.is_empty() {
                roots.default_path.clone()
            } else {
                req.path
            };
            self.cache_listing(
                epoch,
                (path, req.include_files, req.include_hidden),
                Arc::new(page),
            );
        }
        Ok(roots)
    }

    pub fn list_dir_cached(
        &self,
        path: &str,
        include_files: bool,
        include_hidden: bool,
        bypass_cache: bool,
    ) -> Result<Arc<ListDirResp>> {
        let key = (path.to_owned(), include_files, include_hidden);
        // If a click races a prefetch, re-use its result. Other cached
        // directories still open immediately even during a slow request.
        if !bypass_cache && let Some(hit) = self.cached_listing(&key) {
            return Ok(hit);
        }
        let _gate = self.listing.lock_ok();
        let epoch = self.dir_cache.lock_ok().generation;
        if !bypass_cache && let Some(hit) = self.cached_listing(&key) {
            return Ok(hit);
        }
        let sid = self.next_id();
        let req = ListDirReq {
            path: path.to_owned(),
            include_files,
            include_hidden,
            unlimited: false,
        };
        let resp_frame = self.control_rpc(&Frame::json(MsgType::ListDir, sid, &req)?, false)?;
        let resp = Arc::new(resp_frame.decode_json()?);
        self.cache_listing(epoch, key, Arc::clone(&resp));
        Ok(resp)
    }

    fn cached_listing(&self, key: &DirCacheKey) -> Option<Arc<ListDirResp>> {
        self.dir_cache
            .lock_ok()
            .pages
            .get(key)
            .filter(|(when, _)| when.elapsed() < LISTING_TTL)
            .map(|(_, page)| Arc::clone(page))
    }

    fn cache_listing(&self, epoch: u64, key: DirCacheKey, resp: Arc<ListDirResp>) {
        let mut state = self.dir_cache.lock_ok();
        // Invalidation can race a prefetch after its RPC but before decoding.
        if state.generation != epoch || !self.alive.load(Relaxed) {
            return;
        }
        let cache = &mut state.pages;
        let now = Instant::now();
        cache.retain(|k, (t, page)| {
            now.duration_since(*t) < LISTING_TTL
                && k != &key
                && !(k.1 == key.1 && k.2 == key.2 && page.canonical_path == resp.canonical_path)
        });
        // Include aliases in the budget. A directory alone can have 20,000 entries.
        let canonical = (resp.canonical_path.clone(), key.1, key.2);
        let cost = resp.entries.len() * if canonical == key { 1 } else { 2 };
        let mut used = cache.values().map(|(_, r)| r.entries.len()).sum::<usize>();
        while cache.len() > 62 || used + cost > 50_000 {
            let Some(old) = cache
                .iter()
                .min_by_key(|(_, (t, _))| *t)
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            if let Some((_, removed)) = cache.remove(&old) {
                used -= removed.entries.len();
            }
        }
        if canonical != key {
            cache.insert(canonical, (now, Arc::clone(&resp)));
        }
        cache.insert(key, (now, resp));
    }

    /// Uncapped, uncached directory listing (used in tests; sync engine streams via non-recursive ScanTree).
    #[cfg(test)]
    pub fn list_dir_engine(&self, path: &str) -> Result<ListDirResp> {
        let sid = self.next_id();
        let req = ListDirReq {
            path: path.to_owned(),
            include_files: true,
            include_hidden: true,
            unlimited: true,
        };
        let resp_frame = self.control_rpc_with_timeout(
            &Frame::json(MsgType::ListDir, sid, &req)?,
            false,
            Duration::from_secs(120),
        )?;
        resp_frame.decode_json()
    }

    pub fn invalidate_dir_cache(&self, path: &str) {
        let mut cache = self.dir_cache.lock_ok();
        cache.generation = cache.generation.wrapping_add(1);
        let canonical = cache
            .pages
            .iter()
            .find(|((p, _, _), _)| p == path)
            .map(|(_, (_, page))| page.canonical_path.clone());
        cache.pages.retain(|(p, _, _), (_, page)| {
            p != path
                && page.canonical_path != path
                && canonical.as_ref() != Some(&page.canonical_path)
        });
    }

    pub fn mkdir(&self, parent_path: &str, name: &str) -> Result<MkdirResp> {
        let sid = self.next_id();
        let req = MkdirReq {
            parent_path: parent_path.to_owned(),
            name: name.to_owned(),
        };
        let resp = self.control_rpc(&Frame::json(MsgType::Mkdir, sid, &req)?, false)?;
        self.invalidate_dir_cache(parent_path);
        resp.decode_json()
    }

    // --- Engine Control RPCs ---

    pub fn probe_root(&self, path: &str) -> Result<ProbeRootResp> {
        let sid = self.next_id();
        let resp = self.control_rpc(
            &Frame::json(
                MsgType::ProbeRoot,
                sid,
                &ProbeRootReq {
                    path: path.to_owned(),
                },
            )?,
            false,
        )?;
        resp.decode_json()
    }

    pub fn stat_path(&self, root_path: &str, rel_path: &str) -> Result<StatPathResp> {
        let sid = self.next_id();
        let resp = self.control_rpc(
            &Frame::json(
                MsgType::StatPath,
                sid,
                &StatPathReq {
                    root_path: root_path.to_owned(),
                    rel_path: rel_path.to_owned(),
                },
            )?,
            false,
        )?;
        resp.decode_json()
    }

    fn receive_chunks<T: Default>(
        &self,
        req: Frame,
        kind: MsgType,
        p: &Progress,
        mut consume: impl FnMut(&mut T, &[u8]) -> Result<()>,
    ) -> Result<T> {
        let timeout = Duration::from_secs(180);
        self.control_request(&req, true, timeout, |ctrl| {
            // Never merge a partial listing or hashes with a second attempt.
            let mut out = T::default();
            let mut last = Instant::now();
            loop {
                if p.cancel.load(Relaxed) {
                    self.mark_dead_locked(ctrl);
                    bail!("操作已取消");
                }
                let Some(frame) = read_frame_poll(ctrl, Duration::from_millis(250), timeout)?
                else {
                    if last.elapsed() > timeout {
                        return Err(std::io::Error::from(std::io::ErrorKind::TimedOut).into());
                    }
                    continue;
                };
                last = Instant::now();
                if self.handle_async_control(&frame)? {
                    continue;
                }
                let step = (|| {
                    frame.check_error()?;
                    ensure!(
                        frame.stream_id == req.stream_id && frame.msg_type == kind,
                        "联机数据流收到意外帧"
                    );
                    if !frame.payload.is_empty() {
                        consume(&mut out, &frame.payload)?;
                    }
                    Ok(())
                })();
                if let Err(e) = step {
                    if !frame.is_eos() {
                        self.mark_dead_locked(ctrl);
                    }
                    return Err(e);
                }
                if frame.is_eos() {
                    return Ok(out);
                }
            }
        })
    }

    pub fn scan_tree<T: Default>(
        &self,
        req: &ScanTreeReq,
        progress: &Progress,
        mut on_chunk: impl FnMut(&mut T, Vec<ScanDirBatch>) -> Result<()>,
    ) -> Result<T> {
        self.receive_chunks(
            Frame::json(MsgType::ScanTree, self.next_id(), req)?,
            MsgType::ScanChunk,
            progress,
            |out, bytes| on_chunk(out, decode_scan_chunk(bytes)?),
        )
    }

    pub fn batch_hash(
        &self,
        req: &BatchHashReq,
        progress: &Progress,
    ) -> Result<Vec<HashResultItem>> {
        if req.items.is_empty() {
            return Ok(Vec::new());
        }
        let results = self.receive_chunks(
            Frame::json(MsgType::BatchHash, self.next_id(), req)?,
            MsgType::HashChunk,
            progress,
            |out: &mut Vec<_>, bytes| {
                out.extend(decode_hash_chunk(bytes)?);
                ensure!(out.len() <= req.items.len(), "摘要数量超出请求范围");
                Ok(())
            },
        )?;
        let mut ids: std::collections::HashSet<_> = req.items.iter().map(|i| i.item_id).collect();
        ensure!(
            results.len() == req.items.len()
                && results
                    .iter()
                    .all(|h| ids.remove(&h.item_id)
                        && (!h.ok || !req.dual_hash || h.sha256.is_some())),
            "远程摘要缺失、重复或编号不匹配"
        );
        Ok(results)
    }

    pub fn read_record(
        &self,
        root_path: &str,
        catalog: bool,
        capture: Option<&mut Vec<u8>>,
        p: &Progress,
    ) -> Result<Option<(&'static str, [u8; 16])>> {
        p.check()?;
        let req = ReadRecordReq {
            root_path: root_path.to_owned(),
            catalog,
            capture: capture.is_some(),
        };
        let reservation = if req.capture {
            Some(self.budget.reserve(6, p)?)
        } else {
            None
        };
        let reply = self.control_rpc_with_timeout(
            &Frame::json(MsgType::ReadRecord, self.next_id(), &req)?,
            false,
            Duration::from_secs(180),
        )?;
        drop(reservation);
        reply.check_error()?;
        ensure!(
            reply.msg_type == MsgType::ReadRecordResp,
            "远程历史确认不匹配"
        );
        if reply.payload.is_empty() {
            return Ok(None);
        }
        let mut r = BinReader::new(&reply.payload);
        let path = *req
            .paths()
            .get(r.get_u8()? as usize)
            .context("无效的历史文件名称")?;
        let size = r.get_varu64()?;
        ensure!(size <= req.limit(), "远程历史文件过大");
        let digest = if let Some(bytes) = capture {
            ensure!(bytes.is_empty(), "历史读取缓冲区非空");
            bytes.reserve(size as usize);
            if size <= INLINE_RECORD {
                while bytes.len() < size as usize {
                    let part = r.get_bytes()?;
                    ensure!(
                        !part.is_empty() && part.len() <= size as usize - bytes.len(),
                        "历史文件长度无效"
                    );
                    bytes.extend_from_slice(part);
                }
                self.bytes_recv.fetch_add(size, Relaxed);
                XxHash3_128::oneshot(bytes).to_le_bytes()
            } else {
                self.get_file_to_writer(root_path, path, bytes, DownloadSource::Size(size), 1, p)?
                    .0
            }
        } else {
            r.get_fixed::<16>()?
        };
        if req.capture {
            ensure!(digest == r.get_fixed::<16>()?, "远程历史在读取期间已改变");
        }
        ensure!(r.remaining() == 0, "无效的远程历史确认");
        Ok(Some((path, digest)))
    }

    pub fn acquire_lock(&self, root_path: &str) -> Result<u64> {
        let sid = self.next_id();
        let resp = self.control_rpc(
            &Frame::json(
                MsgType::AcquireLock,
                sid,
                &AcquireLockReq {
                    root_path: root_path.to_owned(),
                },
            )?,
            false,
        )?;
        let out: AcquireLockResp = resp.decode_json()?;
        Ok(out.lock_id)
    }

    pub fn release_lock(&self, lock_id: u64) {
        if !self.alive.load(Relaxed) {
            return;
        }
        let sid = self.next_id();
        if let Ok(f) = Frame::json(MsgType::ReleaseLock, sid, &ReleaseLockReq { lock_id }) {
            let _ = self.control_rpc(&f, false);
        }
    }

    pub fn batch_validate(&self, req: &BatchValidateReq, names: bool) -> Result<BatchValidateResp> {
        if req.items.is_empty() {
            return Ok(BatchValidateResp {
                mismatches: Vec::new(),
            });
        }
        let sid = self.next_id();
        ensure!(req.items.len() <= MAX_VALIDATE_ITEMS, "预检条目过多");
        let frame = Frame {
            msg_type: MsgType::BatchValidate,
            stream_id: sid,
            flags: FLAG_EOS | if names { FLAG_CHECK_NAMES } else { 0 },
            payload: req.encode(),
        };
        let resp = self.control_rpc_with_timeout(&frame, true, Duration::from_secs(180))?;
        ensure!(
            resp.msg_type == MsgType::BatchValidateResp,
            "预检响应类型不匹配"
        );
        let result: BatchValidateResp = resp.decode_json()?;
        ensure!(
            !names || !result.mismatches.is_empty() || resp.flags & FLAG_CHECK_NAMES != 0,
            "远程名称检查未确认"
        );
        Ok(result)
    }

    pub fn check_names(&self, payload: Vec<u8>) -> Result<()> {
        let frame = Frame {
            msg_type: MsgType::CheckNames,
            stream_id: self.next_id(),
            flags: FLAG_EOS,
            payload,
        };
        let resp = self.control_rpc_with_timeout(&frame, true, Duration::from_secs(180))?;
        resp.check_error()?;
        ensure!(
            resp.msg_type == MsgType::CheckNamesResp && resp.is_eos(),
            "远程名称检查未完成"
        );
        Ok(())
    }

    pub fn batch_mkdir(&self, req: &BatchMkdirReq) -> Result<Vec<BatchOpOutcome>> {
        if req.rel_dirs.is_empty() {
            return Ok(Vec::new());
        }
        let sid = self.next_id();
        let resp = self.control_rpc_with_timeout(
            &Frame::json(MsgType::BatchMkdir, sid, req)?,
            true,
            Duration::from_secs(180),
        )?;
        self.dir_cache.lock_ok().clear();
        checked_ack(
            &resp,
            MsgType::BatchMkdirResp,
            req.rel_dirs.iter().map(|i| i.0),
        )
    }

    pub fn batch_move(&self, req: &BatchMoveReq) -> Result<Vec<BatchOpOutcome>> {
        if req.items.is_empty() {
            return Ok(Vec::new());
        }
        let sid = self.next_id();
        let resp = self.control_rpc_with_timeout(
            &Frame::json(MsgType::BatchMove, sid, req)?,
            true,
            Duration::from_secs(180),
        )?;
        self.dir_cache.lock_ok().clear();
        checked_ack(
            &resp,
            MsgType::BatchMoveResp,
            req.items.iter().map(|i| i.op_id),
        )
    }

    pub fn batch_delete(&self, req: &BatchDeleteReq) -> Result<Vec<BatchOpOutcome>> {
        if req.items.is_empty() {
            return Ok(Vec::new());
        }
        let sid = self.next_id();
        let resp = self.control_rpc_with_timeout(
            &Frame::json(MsgType::BatchDelete, sid, req)?,
            true,
            Duration::from_secs(180),
        )?;
        self.dir_cache.lock_ok().clear();
        checked_ack(
            &resp,
            MsgType::BatchDeleteResp,
            req.items.iter().map(|i| i.op_id),
        )
    }

    pub fn flush_volumes(&self, root_paths: Vec<String>) -> Result<()> {
        if root_paths.is_empty() {
            return Ok(());
        }
        let sid = self.next_id();
        let resp = self.control_rpc_with_timeout(
            &Frame::json(MsgType::FlushVolumes, sid, &FlushVolumesReq { root_paths })?,
            false,
            Duration::from_secs(180),
        )?;
        let out: FlushVolumesResp = resp.decode_json()?;
        ensure!(out.ok, "{}", out.error);
        Ok(())
    }

    // --- Data Lane Pool ---

    // Only retry a read with a known offset, or a write whose receipt is
    // retained by this same peer session. Do not retry application errors.
    fn retry_lane<T>(&self, p: &Progress, mut f: impl FnMut() -> Result<T>) -> Result<T> {
        let mut retries = 0;
        loop {
            p.check()?;
            ensure!(self.alive.load(Relaxed), "与远程设备的连接已断开");
            match f() {
                Err(e) if retries < 5 && interrupted(&e) => {
                    let wait = Duration::from_millis(150 << retries);
                    let start = Instant::now();
                    while start.elapsed() < wait && self.alive.load(Relaxed) {
                        p.check()?;
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    retries += 1;
                    p.retries.fetch_add(1, Relaxed);
                }
                result => return result,
            }
        }
    }

    pub(crate) fn lane_limit(&self, preferred: usize) -> usize {
        preferred.clamp(1, 6).min(self.budget.max_lanes())
    }

    pub(crate) fn long_link(&self) -> bool {
        self.rtt >= Duration::from_millis(8)
    }

    /// Overlap authentication with the existing read-only preflight work.
    /// Speculative lanes never send file operations. Failed opens are ignored.
    pub(crate) fn prewarm(self: &Arc<Self>, lanes: usize) {
        if !self.long_link() || !self.alive.load(Relaxed) {
            return;
        }
        let ready = self
            .data_pool
            .lock_ok()
            .iter()
            .filter(|(_, t)| t.elapsed() < Duration::from_secs(20))
            .count();
        for _ in ready..lanes.min(6).min(self.budget.max_lanes()) {
            let session = Arc::clone(self);
            let _ = std::thread::Builder::new()
                .name("peer-warm".into())
                .spawn(move || {
                    if let Ok(stream) = session.open_lane(LaneKind::FileStream) {
                        session.checkin_data_lane(stream);
                    }
                });
        }
    }

    fn checkout_data_lane(&self, kind: LaneKind) -> Result<PeerStream> {
        ensure!(self.alive.load(Relaxed), "与远程设备的连接已断开");
        loop {
            let candidate = {
                let mut pool = self.data_pool.lock_ok();
                pool.pop()
            };
            let Some((mut lane, at)) = candidate else {
                break;
            };
            if at.elapsed() >= LANE_TTL || !lane.is_idle_alive() {
                lane.shutdown();
                continue;
            }
            return Ok(lane);
        }
        self.open_lane(kind)
    }

    pub(super) fn open_lane(&self, kind: LaneKind) -> Result<PeerStream> {
        let resuming = kind == LaneKind::ResumeControl;
        let sock = std::net::TcpStream::connect_timeout(
            &self.remote_addr,
            Duration::from_secs(if resuming { 2 } else { 8 }),
        )
        .with_context(|| format!("建立高速数据通道失败：{}", self.remote_addr))?;
        let mut hs = transport::handshake_client(
            sock,
            &self.local_identity,
            Some(self.pubkey),
            !resuming,
            Duration::from_secs(if resuming { 3 } else { 15 }),
        )?;
        let auth = DataAuthMsg {
            session_token: self.session_token.clone(),
            lane_kind: kind,
        };
        write_frame(
            &mut hs.stream,
            &Frame::json(MsgType::DataAuth, 1, &auth)?,
            false,
        )?;
        let ack_frame = read_frame(&mut hs.stream)?;
        ensure!(
            ack_frame.msg_type == MsgType::DataAuthAck && ack_frame.stream_id == 1,
            "联机通道确认不匹配"
        );
        let ack: DataAuthAckMsg = ack_frame.decode_json()?;
        ensure!(ack.ok, "数据通道鉴权失败：{}", ack.message);
        hs.stream.set_read_timeout(Some(Duration::from_secs(60)))?;
        hs.stream.set_write_timeout(Some(Duration::from_secs(60)))?;
        Ok(hs.stream)
    }

    fn checkin_data_lane(&self, mut lane: PeerStream) {
        let mut pool = self.data_pool.lock_ok();
        if self.alive.load(Relaxed) && pool.len() < 12 {
            pool.push((lane, Instant::now()));
        } else {
            drop(pool);
            lane.shutdown();
        }
    }

    // --- High-Throughput Small-File Streaming Upload (Zero Per-File RTT) ---

    #[allow(clippy::too_many_arguments)]
    pub fn stream_put_small_files(
        &self,
        root_path: &str,
        files: &[UploadFile],
        verify: bool,
        deletion: Deletion,
        version_folder: &str,
        version_style: Style,
        timestamp_tag: &str,
        retain: bool,
        lanes: BatchLanes,
        progress: &Progress,
        on_ack: &(dyn Fn(BatchOpOutcome) + Sync),
    ) -> Result<()> {
        if files.is_empty() {
            return Ok(());
        }
        for_data_lanes(
            files,
            BatchLanes {
                limit: self.lane_limit(lanes.limit),
                ..lanes
            },
            |f| f.source.size,
            |f| f.rel.len(),
            |slice, count| -> Result<()> {
                let mut reservation = self.budget.reserve(count, progress)?;
                // Build deduplicated directory table for this lane
                let mut dir_index: HashMap<String, u32> = HashMap::new();
                let mut dirs: Vec<String> = vec![String::new()];
                dir_index.insert(String::new(), 0);

                let mut mapped = Vec::with_capacity(slice.len());
                let mut expected = HashMap::new();
                for file in slice {
                    if let Some(target) = &file.target {
                        expected.insert(file.op_id, target.clone());
                    }
                    let (dir_str, name) =
                        file.rel.rsplit_once('/').unwrap_or(("", file.rel.as_str()));
                    let dir_id = *dir_index.entry(dir_str.to_owned()).or_insert_with(|| {
                        dirs.push(dir_str.to_owned());
                        (dirs.len() - 1) as u32
                    });
                    mapped.push((file, dir_id, name));
                }

                let sid = self.next_id();
                let mut init = StreamPutInitReq {
                    retry: false,
                    retain,
                    verify,
                    expected,
                    root_path: root_path.to_owned(),
                    deletion,
                    version_folder: version_folder.to_owned(),
                    version_style,
                    timestamp_tag: timestamp_tag.to_owned(),
                    dirs,
                };
                let buffer = stream::Buffer::new(reservation.bytes);
                let ahead = stream::Buffer::new(reservation.bytes);
                let pending = Mutex::new(std::collections::VecDeque::<stream::Pending>::new());
                let mut acknowledged = 0;
                let failure = Mutex::new(None);
                let transfer = stream::pipe(
                    |tx, stopped| {
                        for (file, dir_id, name) in &mapped {
                            progress.check()?;
                            if failure.lock_ok().is_some() {
                                break;
                            }
                            let cost = usize::try_from(file.source.size)? + name.len() + 64;
                            let prefetch = ahead.prefetch(cost, stopped)?;
                            let space = buffer.reserve(cost, stopped)?;
                            let record = (|| -> Result<StreamFile> {
                                let abs = &file.path;
                                let (mut f, meta) =
                                    open_read_with_meta(abs).with_context(|| {
                                        format!("读取本地文件失败：{}", abs.display())
                                    })?;
                                let _meta = file.check_source(Some((&f, meta)))?;
                                let mut data = vec![0; file.source.size as usize];
                                f.read_exact(&mut data)?;
                                ensure!(
                                    f.read(&mut [0])? == 0,
                                    "上传期间文件变大：{}",
                                    abs.display()
                                );
                                let digest = XxHash3_128::oneshot(&data).to_le_bytes();
                                file.source.check_digest(digest)?;
                                file.check_source(None)?;
                                #[cfg(unix)]
                                let mode = {
                                    use std::os::unix::fs::PermissionsExt;
                                    _meta.permissions().mode()
                                };
                                #[cfg(not(unix))]
                                let mode = 0u32;
                                Ok(StreamFile {
                                    op_id: file.op_id,
                                    dir_id: *dir_id,
                                    name: (*name).to_owned(),
                                    mtime_sec: file.source.mtime_sec,
                                    mtime_nsec: file.source.mtime_nsec,
                                    mode,
                                    xxh3_128: digest,
                                    data,
                                })
                            })()?;
                            let frame = Frame {
                                msg_type: MsgType::SmallFile,
                                flags: 0,
                                stream_id: sid,
                                payload: encode_stream_file(&record),
                            };
                            if tx.send((prefetch, (space, Arc::new(frame)))).is_err() {
                                break;
                            }
                        }
                        Ok(())
                    },
                    |rx| {
                        let mut next = 0;
                        self.retry_lane(progress, || {
                            let mut lane = self.checkout_data_lane(LaneKind::FileStream)?;
                            init.retry = next != 0;
                            write_frame(
                                &mut lane,
                                &Frame::json(MsgType::StreamPutInit, sid, &init)?,
                                true,
                            )?;
                            let replay: Vec<_> =
                                pending.lock_ok().iter().map(|(_, f)| f.clone()).collect();
                            stream::duplex(
                                &mut lane,
                                |mut input, _| {
                                    let mut active = None;
                                    let mut last_track = Instant::now();
                                    loop {
                                        if active.is_none()
                                            || last_track.elapsed() >= Duration::from_millis(50)
                                        {
                                            active = slice.get(acknowledged).map(|file| {
                                                progress.track(crate::engine::FileTask::Copy(
                                                    file.path.clone(),
                                                    std::path::Path::new(root_path).join(&file.rel),
                                                ))
                                            });
                                            last_track = Instant::now();
                                        }
                                        let ack = read_frame(&mut input)?;
                                        ack.check_error()?;
                                        ensure!(
                                            ack.stream_id == sid
                                                && ack.msg_type == MsgType::FileAck
                                                && matches!(ack.flags, 0 | FLAG_EOS),
                                            "联机文件确认不匹配"
                                        );
                                        if ack.is_eos() {
                                            ensure!(
                                                ack.payload.is_empty()
                                                    && pending.lock_ok().is_empty(),
                                                "缺少联机文件确认"
                                            );
                                            break;
                                        }
                                        let outcome = decode_file_ack(&ack.payload)?;
                                        let file =
                                            slice.get(acknowledged).context("联机文件确认过多")?;
                                        ensure!(
                                            outcome.op_id == file.op_id && !outcome.skipped,
                                            "联机文件确认编号不匹配"
                                        );
                                        pending
                                            .lock_ok()
                                            .pop_front()
                                            .context("重复的联机文件确认")?;
                                        acknowledged += 1;
                                        if outcome.ok {
                                            progress.bytes.fetch_add(file.source.size, Relaxed);
                                            if verify {
                                                progress
                                                    .verified
                                                    .fetch_add(file.source.size, Relaxed);
                                            }
                                        } else {
                                            failure.lock_ok().get_or_insert_with(|| {
                                                anyhow::anyhow!(
                                                    "远程小文件上传失败：{}",
                                                    outcome.error
                                                )
                                            });
                                        }
                                        on_ack(outcome);
                                    }
                                    Ok(())
                                },
                                |output, stopped| {
                                    let mut output =
                                        std::io::BufWriter::with_capacity(16 * 1024, output);
                                    let send = |output: &mut std::io::BufWriter<&mut dyn Write>,
                                                frame: &Frame,
                                                index: usize|
                                     -> Result<()> {
                                        queue_payload(
                                            output,
                                            MsgType::SmallFile,
                                            0,
                                            sid,
                                            &frame.payload,
                                            !lz4::is_precompressed_name(&slice[index].rel),
                                        )?;
                                        self.bytes_sent
                                            .fetch_add(slice[index].source.size, Relaxed);
                                        Ok(())
                                    };
                                    for (index, frame) in (next - replay.len()..).zip(replay) {
                                        send(&mut output, &frame, index)?;
                                    }
                                    while !stopped.load(Relaxed)
                                        && !progress.stopping()
                                        && failure.lock_ok().is_none()
                                    {
                                        if progress.waiting_for_input() {
                                            output.flush()?;
                                            std::thread::sleep(Duration::from_millis(50));
                                            continue;
                                        }
                                        if rx.is_empty() {
                                            output.flush()?;
                                        }
                                        if let Some(bytes) = reservation.grow() {
                                            buffer.resize(bytes);
                                            ahead.resize(bytes);
                                        }
                                        let item = match rx.recv_timeout(Duration::from_millis(50))
                                        {
                                            Ok((_prefetch, item)) => item,
                                            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                                                continue;
                                            }
                                            Err(
                                                crossbeam_channel::RecvTimeoutError::Disconnected,
                                            ) => break,
                                        };
                                        let frame = item.1.clone();
                                        pending.lock_ok().push_back(item);
                                        next += 1;
                                        send(&mut output, &frame, next - 1)?;
                                    }
                                    if !stopped.load(Relaxed) {
                                        write_payload(
                                            &mut output,
                                            MsgType::SmallFile,
                                            FLAG_EOS,
                                            sid,
                                            &[],
                                            false,
                                        )?;
                                    }
                                    Ok(())
                                },
                            )?;
                            ensure!(acknowledged == next, "缺少联机文件确认");
                            // No additional round trip. A failed release only retires
                            // the lane, and must never replay confirmed operations.
                            if write_payload(&mut lane, MsgType::StreamRelease, 0, sid, &[], false)
                                .is_ok()
                            {
                                self.checkin_data_lane(lane);
                            }
                            progress.check()
                        })
                    },
                );
                self.dir_cache.lock_ok().clear();
                // A producer stopped while waiting for space must not hide the
                // peer's original publication error or the user's cancellation.
                if progress.stopping() {
                    progress.check()?;
                }
                if let Some(e) = failure.into_inner().unwrap_or_else(|e| e.into_inner()) {
                    return Err(e);
                }
                transfer
            },
        )
    }

    // --- High-Throughput Small-File Streaming Download (Zero Per-File RTT) ---

    pub fn stream_get_small_files(
        &self,
        root_path: &str,
        files: &[(u32, String, u64, u64)], // (op_id, rel_path, expected_size, expected_file_id)
        lanes: BatchLanes,
        progress: &Progress,
        on_ready: &(dyn Fn(IncomingFiles) -> Result<()> + Sync),
    ) -> Result<()> {
        if files.is_empty() {
            return Ok(());
        }
        for_data_lanes(
            files,
            BatchLanes {
                limit: self.lane_limit(lanes.limit),
                ..lanes
            },
            |f| f.2,
            |f| f.1.len(),
            |slice, count| -> Result<()> {
                let mut reservation = self.budget.reserve(count, progress)?;
                let mut dir_index: HashMap<String, u32> = HashMap::new();
                let mut dirs: Vec<String> = vec![String::new()];
                dir_index.insert(String::new(), 0);
                let mut items = Vec::with_capacity(slice.len());
                for (op_id, rel, expected_size, expected_file_id) in slice {
                    let (dir_str, name) = match rel.rsplit_once('/') {
                        Some((d, n)) => (d, n),
                        None => ("", rel.as_str()),
                    };
                    let dir_id = if let Some(&id) = dir_index.get(dir_str) {
                        id
                    } else {
                        let id = dirs.len() as u32;
                        dirs.push(dir_str.to_owned());
                        dir_index.insert(dir_str.to_owned(), id);
                        id
                    };
                    items.push(StreamGetItem {
                        op_id: *op_id,
                        dir_id,
                        name: name.to_owned(),
                        expected_size: *expected_size,
                        expected_file_id: *expected_file_id,
                    });
                }

                let buffer = stream::Buffer::new(reservation.bytes);
                stream::pipe(
                    |tx, stopped| {
                        let mut received = 0;
                        let mut lane = None;
                        loop {
                            ensure!(!stopped.load(Relaxed), "联机数据流已停止");
                            let (frame, space) = self.retry_lane(progress, || {
                                ensure!(!stopped.load(Relaxed), "联机数据流已停止");
                                let (mut stream, sid) = if let Some(pair) = lane.take() {
                                    pair
                                } else {
                                    let mut stream =
                                        self.checkout_data_lane(LaneKind::FileStream)?;
                                    let sid = self.next_id();
                                    let init = StreamGetInitReq {
                                        window_bytes: reservation.bytes as u32,
                                        root_path: root_path.to_owned(),
                                        dirs: dirs.clone(),
                                        files: items[received..].to_vec(),
                                    };
                                    write_frame(
                                        &mut stream,
                                        &Frame::json(MsgType::StreamGetInit, sid, &init)?,
                                        true,
                                    )?;
                                    (stream, sid)
                                };
                                let frame = read_frame(&mut stream)?;
                                frame.check_error()?;
                                ensure!(
                                    frame.stream_id == sid
                                        && frame.msg_type == MsgType::SmallFile
                                        && matches!(
                                            frame.flags,
                                            0 | flow::REQUEST_RECEIPT | FLAG_EOS
                                        ),
                                    "小文件下载流收到意外帧"
                                );
                                // Reserve local buffer capacity before granting send credits,
                                // so a slower disk backpressures the peer end to end.
                                let space = if !frame.is_eos() {
                                    let space = buffer.reserve(frame.payload.len(), stopped)?;
                                    let old_size = reservation.bytes;
                                    flow::acknowledge(&mut stream, &frame, Some(&mut reservation))?;
                                    if reservation.bytes != old_size {
                                        buffer.resize(reservation.bytes);
                                    }
                                    Some(space)
                                } else {
                                    None
                                };
                                lane = Some((stream, sid));
                                Ok((frame, space))
                            })?;
                            if frame.is_eos() {
                                ensure!(
                                    frame.payload.is_empty() && received == items.len(),
                                    "下载流缺少文件"
                                );
                                break;
                            }
                            let space = space.context("缺少联机数据缓冲区空间")?;
                            let file = decode_stream_file(&frame.payload)?;
                            let item = items.get(received).context("下载流文件过多")?;
                            ensure!(
                                file.op_id == item.op_id
                                    && file.name == item.name
                                    && file.dir_id == item.dir_id
                                    && file.data.len() as u64 == item.expected_size,
                                "下载文件与请求不符"
                            );
                            received += 1;
                            self.bytes_recv.fetch_add(file.data.len() as u64, Relaxed);
                            tx.send((space, file))
                                .map_err(|_| anyhow::anyhow!("小文件写入队列已关闭"))?;
                        }
                        if let Some((stream, _)) = lane {
                            self.checkin_data_lane(stream);
                        }
                        Ok(())
                    },
                    on_ready,
                )
            },
        )
    }

    // --- Large-File Upload (Adaptive LZ4 + Block-Level Delta Sync + Resume) ---

    #[allow(clippy::too_many_arguments)]
    pub fn put_large_file(
        &self,
        root_path: &str,
        file: &UploadFile,
        deletion: Deletion,
        version_folder: &str,
        version_style: Style,
        timestamp_tag: &str,
        retain: bool,
        lanes: usize,
        transfer_token: &str,
        verify: bool,
        progress: &Progress,
    ) -> Result<(BatchOpOutcome, [u8; 16])> {
        let sid = self.next_id();
        let mut reservation = self.budget.reserve(lanes, progress)?;
        let mut first = true;
        let mut sent_digest = None;
        let mut counted = 0u64;
        let result = self.retry_lane(progress, || {
            let mut position = 0u64;
            let mut report = |n| {
                position += n;
                if position > counted {
                    progress.bytes.fetch_add(position - counted, Relaxed);
                    counted = position;
                }
            };
            let rel_path = file.rel.as_str();
            let src_path = file.path.as_path();
            let replace_existing = file.target.is_some();
            let FileExpectation {
                size,
                mtime_sec,
                mtime_nsec,
                ..
            } = file.source;
            file.check_source(None)?;
            let mut lane = self.checkout_data_lane(LaneKind::LargeFile)?;

            #[cfg(unix)]
            let mode = {
                use std::os::unix::fs::PermissionsExt;
                std::fs::symlink_metadata(src_path)
                    .map(|m| m.permissions().mode())
                    .unwrap_or(0o644)
            };
            #[cfg(not(unix))]
            let mode = 0u32;

            // After a lost finish receipt, ask for the cached result before
            // doing any more work on the (possibly already replaced) target.
            let want_delta = sent_digest.is_none()
                && file
                    .target
                    .as_ref()
                    .is_some_and(|t| t.size >= DELTA_MIN_FILE_SIZE)
                && size >= DELTA_MIN_FILE_SIZE;

            // Fetch delta signatures on the SAME lane BEFORE `PutFileInit` so slow HDD hashing never
            // times out an idle `PutFileInit` or opens a second concurrent lane.
            let prefetched_sig = if want_delta {
                match self.fetch_delta_signatures_on_lane(&mut lane, root_path, rel_path) {
                    Ok(sig) => sig,
                    Err(_) => {
                        lane.shutdown();
                        lane = self.checkout_data_lane(LaneKind::LargeFile)?;
                        None
                    }
                }
            } else {
                None
            };

            let init = PutFileInitReq {
                fresh: std::mem::take(&mut first),
                retain,
                verify,
                expected: file.target.clone(),
                root_path: root_path.to_owned(),
                rel_path: rel_path.to_owned(),
                size,
                mtime_sec,
                mtime_nsec,
                mode,
                replace_existing,
                transfer_token: transfer_token.to_owned(),
                want_delta: prefetched_sig.is_some(),
                deletion,
                version_folder: version_folder.to_owned(),
                version_style,
                timestamp_tag: timestamp_tag.to_owned(),
            };
            write_frame(
                &mut lane,
                &Frame::json(MsgType::PutFileInit, sid, &init)?,
                false,
            )?;
            let resp = if init.fresh {
                PutFileInitResp {
                    resume_offset: 0,
                    resume_tail_hash: None,
                    can_delta: init.want_delta,
                    existing_size: 0,
                }
            } else {
                let resp_frame = read_frame(&mut lane)?;
                ensure!(resp_frame.stream_id == sid, "上传确认编号不匹配");
                if resp_frame.msg_type == MsgType::PutFileFinishResp {
                    let receipt = resp_frame.decode_json()?;
                    self.checkin_data_lane(lane);
                    return Ok(receipt);
                }
                ensure!(
                    resp_frame.msg_type == MsgType::PutFileInitResp,
                    "上传确认类型不匹配"
                );
                resp_frame.decode_json()?
            };

            let delta_sig = if resp.can_delta && resp.resume_offset == 0 {
                prefetched_sig
            } else {
                None
            };

            // The encoded length of a delta is unknown until the last block.
            let upper_bound = if delta_sig.is_some() { u64::MAX } else { size };
            let mut window = SendWindow::new(sid, reservation.bytes as u32, upper_bound)?;
            let (total_size, xxh3_128) = if let Some(sig) = delta_sig {
                let mut use_lz4 = !lz4::is_precompressed_name(rel_path);
                let (total, hash, _matched) =
                    fs_ops::build_delta_ops(src_path, &sig, &progress.cancel, |ops| {
                        let payload = encode_delta_ops(&ops);
                        let wire_len = payload.len() as u64;
                        if let Some(n) = reservation.grow() {
                            window.grow(n)?;
                        }
                        window.send(&mut lane, MsgType::DeltaPatchFrame, 0, &payload, use_lz4)?;
                        self.bytes_sent.fetch_add(wire_len, Relaxed);
                        let logical: u64 = ops
                            .iter()
                            .map(|op| match op {
                                DeltaOp::CopyOld { len, .. } => *len as u64,
                                DeltaOp::Literal(d) => d.len() as u64,
                            })
                            .sum();
                        report(logical);
                        use_lz4 = !lz4::is_precompressed_name(rel_path);
                        Ok(())
                    })?;
                (total, hash)
            } else {
                let (mut src, meta) = open_read_with_meta(src_path)?;
                file.check_source(Some((&src, meta)))?;
                let mut hasher = XxHash3_128::new();
                let mut start_offset = 0u64;
                let mut need_reset_offset = false;

                // Verify resume tail before trusting resume_offset
                if resp.resume_offset > 0 {
                    let mut ok_resume = false;
                    if let Some(expected_tail) = resp.resume_tail_hash
                        && resp.resume_offset < size
                    {
                        let tail_len = resp.resume_offset.min(64 * 1024);
                        let mut tail = vec![0u8; tail_len as usize];
                        src.seek(SeekFrom::Start(resp.resume_offset - tail_len))?;
                        if src.read_exact(&mut tail).is_ok()
                            && XxHash3_128::oneshot(&tail).to_le_bytes() == expected_tail
                        {
                            src.seek(SeekFrom::Start(0))?;
                            let mut buf = vec![0u8; 256 * 1024];
                            let mut rem = resp.resume_offset;
                            while rem > 0 {
                                progress.check()?;
                                let take = (rem as usize).min(buf.len());
                                src.read_exact(&mut buf[..take])?;
                                hasher.write(&buf[..take]);
                                rem -= take as u64;
                            }
                            start_offset = resp.resume_offset;
                            report(start_offset);
                            ok_resume = true;
                        }
                    }
                    if !ok_resume {
                        src.seek(SeekFrom::Start(0))?;
                        need_reset_offset = true;
                    }
                }

                let mut use_lz4 = !lz4::is_precompressed_name(rel_path);
                let mut probed = false;
                let mut remaining = size.saturating_sub(start_offset);
                let mut buf = vec![0u8; size.clamp(1, 1024 * 1024) as usize];
                let mut total = start_offset;

                while remaining > 0 {
                    ensure!(!progress.cancel.load(Relaxed), "操作已取消");
                    let want = (remaining as usize).min(buf.len());
                    let mut filled = 0usize;
                    while filled < want {
                        let n = src.read(&mut buf[filled..want])?;
                        if n == 0 {
                            break;
                        }
                        filled += n;
                    }
                    ensure!(filled > 0, "源文件提前结束：{}", src_path.display());
                    hasher.write(&buf[..filled]);
                    total += filled as u64;
                    remaining -= filled as u64;

                    if use_lz4 && !probed {
                        probed = true;
                        let sample = &buf[..filled.min(64 * 1024)];
                        if lz4::compress_if_smaller(sample).is_none() {
                            use_lz4 = false;
                        }
                    }

                    let flags = if need_reset_offset {
                        need_reset_offset = false;
                        FLAG_RESET_OFFSET
                    } else {
                        0
                    };
                    if let Some(n) = reservation.grow() {
                        window.grow(n)?;
                    }
                    window.send(
                        &mut lane,
                        MsgType::FileDataChunk,
                        flags,
                        &buf[..filled],
                        use_lz4,
                    )?;
                    self.bytes_sent.fetch_add(filled as u64, Relaxed);
                    report(filled as u64);
                }
                (total, hasher.finish_128().to_le_bytes())
            };

            progress.check()?;
            ensure!(total_size == size, "上传期间文件大小改变");
            file.source.check_digest(xxh3_128)?;
            sent_digest = Some(xxh3_128);
            file.check_source(None)?;
            write_frame(
                &mut lane,
                &Frame::json(
                    MsgType::PutFileFinish,
                    sid,
                    &PutFileFinishReq {
                        total_size,
                        xxh3_128,
                    },
                )?,
                false,
            )?;
            window.finish(&mut lane)?;
            // Read-back, hashing an old version and flushing a large stage can
            // take longer than a socket's normal per-chunk timeout.
            let slow_finish =
                verify || retain || file.target.as_ref().is_some_and(|f| f.hash.is_some());
            if slow_finish {
                lane.set_read_timeout(Some(Duration::from_secs(180)))?;
            }
            let fin_frame = read_frame(&mut lane)?;
            fin_frame.check_error()?;
            if slow_finish {
                lane.set_read_timeout(Some(Duration::from_secs(60)))?;
            }
            ensure!(
                fin_frame.msg_type == MsgType::PutFileFinishResp && fin_frame.stream_id == sid,
                "大文件提交确认不匹配"
            );
            let outcome: BatchOpOutcome = fin_frame.decode_json()?;
            self.checkin_data_lane(lane);
            Ok(outcome)
        });
        self.dir_cache.lock_ok().clear();
        if !result.as_ref().is_ok_and(|outcome| outcome.ok) {
            // A desktop retry may restart this file via the staged path.
            progress.bytes.fetch_sub(counted, Relaxed);
        }
        Ok((result?, sent_digest.context("未发送完整文件摘要")?))
    }

    fn fetch_delta_signatures_on_lane(
        &self,
        lane: &mut PeerStream,
        root_path: &str,
        rel_path: &str,
    ) -> Result<Option<DeltaSigResp>> {
        let sid = self.next_id();
        let _ = lane.set_read_timeout(Some(Duration::from_secs(180)));
        let res = (|| -> Result<Option<DeltaSigResp>> {
            write_frame(
                lane,
                &Frame::json(
                    MsgType::DeltaSigReq,
                    sid,
                    &DeltaSigReq {
                        root_path: root_path.to_owned(),
                        rel_path: rel_path.to_owned(),
                        block_size: 0, // Let server auto-scale block size based on existing file length
                    },
                )?,
                false,
            )?;
            let resp = read_frame(lane)?;
            if resp.is_error() {
                // Clean server-side refusal (e.g. file absent or < 16 MiB): lane stays synchronized!
                return Ok(None);
            }
            ensure!(resp.msg_type == MsgType::DeltaSigResp, "差分签名收到意外帧");
            Ok(Some(decode_delta_sig(&resp.payload)?))
        })();
        let _ = lane.set_read_timeout(Some(Duration::from_secs(60)));
        res
    }

    // --- Large-File / Single-File Download ---

    pub fn get_file_to_writer(
        &self,
        root_path: &str,
        rel_path: &str,
        dst: &mut impl Write,
        source: DownloadSource,
        lanes: usize,
        progress: &Progress,
    ) -> Result<([u8; 16], GetFileInitResp)> {
        let expected_size = source.size();
        let mut hasher = XxHash3_128::new();
        let mut total = 0u64;
        let mut reservation = self.budget.reserve(lanes, progress)?;
        let mut original: Option<GetFileInitResp> = None;
        let mut lane = None;
        let mut resumed = false;
        loop {
            // Only socket I/O is retryable. A partial destination write must
            // fail the entire stage rather than append the same bytes twice.
            let frame = self.retry_lane(progress, || {
                let (mut stream, sid) = if let Some(pair) = lane.take() {
                    pair
                } else {
                    let mut stream = self.checkout_data_lane(LaneKind::LargeFile)?;
                    let sid = self.next_id();
                    let init = GetFileInitReq {
                        window_bytes: reservation.bytes as u32,
                        root_path: root_path.to_owned(),
                        rel_path: rel_path.to_owned(),
                        offset: total,
                        source: source.clone(),
                        allow_lz4: true,
                    };
                    write_frame(
                        &mut stream,
                        &Frame::json(MsgType::GetFileInit, sid, &init)?,
                        false,
                    )?;
                    let first = read_frame(&mut stream)?;
                    ensure!(
                        first.stream_id == sid && first.msg_type == MsgType::GetFileInitResp,
                        "下载确认不匹配"
                    );
                    let resp: GetFileInitResp = first.decode_json()?;
                    ensure!(resp.size == expected_size, "远程文件大小与预览不一致");
                    if let DownloadSource::Preview(expected) = &source {
                        ensure!(
                            expected.mtime_sec == resp.mtime_sec
                                && expected.mtime_nsec == resp.mtime_nsec
                                && (expected.file_id == 0 || expected.file_id == resp.file_id),
                            "远程来源文件已改变，请重新比较"
                        );
                    }
                    if let Some(old) = &original {
                        ensure!(
                            old.mtime_sec == resp.mtime_sec
                                && old.mtime_nsec == resp.mtime_nsec
                                && old.file_id == resp.file_id,
                            "续传时远程来源已改变"
                        );
                        resumed |= total > 0;
                    } else {
                        original = Some(resp);
                    }
                    (stream, sid)
                };
                let frame = read_frame(&mut stream)?;
                frame.check_error()?;
                ensure!(
                    frame.stream_id == sid && frame.msg_type == MsgType::FileDataChunk,
                    "下载文件收到意外帧"
                );
                flow::acknowledge(&mut stream, &frame, Some(&mut reservation))?;
                lane = Some((stream, sid));
                Ok(frame)
            })?;
            let len = frame.payload.len() as u64;
            ensure!(len <= expected_size - total, "下载文件超出预览大小");
            if len != 0 {
                dst.write_all(&frame.payload)?;
                hasher.write(&frame.payload);
                total += len;
                self.bytes_recv.fetch_add(len, Relaxed);
                progress.read.fetch_add(len, Relaxed);
            }
            if frame.is_eos() {
                break;
            }
        }
        ensure!(total == expected_size, "下载远程文件不完整");
        if let Some((lane, _)) = lane {
            self.checkin_data_lane(lane);
        }
        let digest = hasher.finish_128().to_le_bytes();
        if let DownloadSource::Preview(expected) = source {
            expected.check_digest(digest)?;
        }
        let meta = original.context("缺少来源文件信息")?;
        if resumed {
            let check = self.batch_hash(
                &BatchHashReq {
                    root_path: root_path.to_owned(),
                    dual_hash: false,
                    items: vec![HashItemReq {
                        expected_file_id: meta.file_id,
                        item_id: 0,
                        rel_path: rel_path.to_owned(),
                        expected_size,
                        expected_mtime_sec: meta.mtime_sec,
                        expected_mtime_nsec: meta.mtime_nsec,
                    }],
                },
                progress,
            )?;
            ensure!(
                check[0].ok && check[0].xxh3_128 == digest,
                "续传文件校验失败"
            );
        }
        Ok((digest, meta))
    }
}
