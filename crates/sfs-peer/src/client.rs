//! Controller-side `PeerSession` client for ShadowFileSync v2 (`SFS2`):
//! - mTLS 1.3 control channel + TLS 1.3 session-resumed 0-RTT pipelined Data Lanes
//! - Mutual memory-budget & lane-count negotiation (protects mobile peers from OOM)
//! - Full-duplex pipelined uploads (`TransferOpen`) for small files, large files, and mixed
//!   multi-file sequences with ZERO inter-file commit/verify bubbles
//! - Zero-re-read large-file resume using 8 MiB `XxHash3_128` checkpoints
//! - Full-duplex overlapped downloads (`FetchOpen`) where network recv and disk write run
//!   concurrently with asynchronous `CreditGrant` flow control.
use crate::flow::{self, Budget, CreditPool};
use crate::fs_ops::{
    self, DELTA_MIN_FILE_SIZE, check_expectation_digest, check_expectation_metadata,
};
use crate::host::{DefaultPeerHost, PeerHost, TransferProgress};
use crate::platform::{MutexExt, open_read_with_meta};
use crate::stream;
use crate::transport::{self, PeerStream, read_frame_poll};
use anyhow::{Context, Result, bail, ensure};
use sfs_protocol::identity::{DeviceForm, LocalIdentity, PeerOs, SasCode};
use sfs_protocol::lz4;
use sfs_protocol::types::{Deletion, Style};
use sfs_protocol::wire::*;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use twox_hash::XxHash3_128;

pub const ITEM_COST_BYTES: u64 = 128 * 1024;
const CHECKPOINT_STRIDE: u64 = 8 * 1024 * 1024; // 8 MiB resume hash checkpoint interval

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

fn for_data_lanes<T: Sync>(
    files: &[T],
    lanes: BatchLanes,
    progress: &dyn TransferProgress,
    size: impl Fn(&T) -> u64,
    path_len: impl Fn(&T) -> usize + Sync,
    send: impl Fn(&[T], usize, &dyn TransferProgress) -> Result<()> + Sync,
) -> Result<()> {
    let weight = |f: &T| size(f).saturating_add(ITEM_COST_BYTES);
    let mut remaining = files.iter().map(&weight).fold(0u64, u64::saturating_add);
    let count = lanes
        .limit
        .clamp(1, 6)
        .min(files.len())
        .min(remaining.div_ceil(1536 * 1024) as usize)
        .max(1);
    let group_failed = AtomicBool::new(false);
    let root_err: Mutex<Option<anyhow::Error>> = Mutex::new(None);
    let res = std::thread::scope(|scope| {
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
            let failed = &group_failed;
            let first_err = &root_err;
            jobs.push(
                std::thread::Builder::new()
                    .name("peer-stream".into())
                    .spawn_scoped(scope, move || {
                        let gp = crate::host::GroupAbortProgress::new(progress, failed);
                        while !lane.is_empty() {
                            gp.check()?;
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
                            if let Err(e) = send(items, count + lanes.other, &gp) {
                                if !failed.swap(true, std::sync::atomic::Ordering::AcqRel) {
                                    *first_err.lock_ok() = Some(e);
                                }
                                return Err(anyhow::anyhow!("并行数据通道中止"));
                            }
                            lane = rest;
                        }
                        Ok::<_, anyhow::Error>(())
                    })?,
            );
        }
        let mut first_join = Ok(());
        for job in jobs {
            let j = job
                .join()
                .map_err(|_| anyhow::anyhow!("文件传输线程中断"))
                .and_then(|r| r);
            if first_join.is_ok() && j.is_err() {
                first_join = j;
            }
        }
        first_join
    });
    if let Some(err) = root_err.into_inner().unwrap_or_else(|e| e.into_inner()) {
        return Err(err);
    }
    res
}

#[derive(Clone, Copy)]
enum CreditSignal {
    Add(usize),
    Eos,
    Abort,
}

struct CreditWriterGuard {
    tx: crossbeam_channel::Sender<CreditSignal>,
    armed: bool,
}

impl Drop for CreditWriterGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.tx.send(CreditSignal::Abort);
        }
    }
}

/// Space lease that automatically grants credit back to the remote peer when dropped
/// after the consumer finishes writing to disk.
pub struct CreditSpace {
    _space: stream::Space,
    bytes: usize,
    credit_tx: Option<crossbeam_channel::Sender<CreditSignal>>,
}

impl CreditSpace {
    /// Creates a space lease without remote credit feedback (useful for local staging tests).
    pub fn untracked(space: stream::Space) -> Self {
        Self {
            _space: space,
            bytes: 0,
            credit_tx: None,
        }
    }
}

impl Drop for CreditSpace {
    fn drop(&mut self) {
        if let Some(tx) = &self.credit_tx {
            let _ = tx.send(CreditSignal::Add(self.bytes));
        }
    }
}

pub type IncomingFiles = crossbeam_channel::Receiver<(CreditSpace, StreamFile)>;

pub struct UploadFile {
    pub op_id: u32,
    pub rel: String,
    pub path: PathBuf,
    pub source: FileExpectation,
    pub target: Option<FileExpectation>,
    pub staged: bool,
}

impl UploadFile {
    fn check_source(
        &self,
        opened: Option<(&std::fs::File, std::fs::Metadata)>,
        host: &dyn PeerHost,
    ) -> Result<std::fs::Metadata> {
        let (handle, meta) = match opened {
            Some((file, meta)) => (Some(file), meta),
            None => (None, std::fs::symlink_metadata(&self.path)?),
        };
        if self.staged {
            return Ok(meta);
        }
        #[cfg(windows)]
        if self.source.file_id != 0 {
            ensure!(
                host.verify_source_file_id(&self.path, handle, self.source.file_id)?,
                "源文件已被替换，请重新比较：{}",
                self.path.display()
            );
            let no_id = FileExpectation {
                file_id: 0,
                ..self.source.clone()
            };
            check_expectation_metadata(&no_id, &meta)?;
            return Ok(meta);
        }
        let _ = (handle, host);
        check_expectation_metadata(&self.source, &meta)?;
        Ok(meta)
    }
}

/// Metadata returned when downloading a single large file.
#[derive(Clone, Debug)]
pub struct DownloadedFileMeta {
    pub file_id: u64,
    pub size: u64,
    pub mtime_sec: i64,
    pub mtime_nsec: u32,
    pub mode: u32,
}

/// An authorized, live mTLS 1.3 v2 connection to a remote ShadowFileSync Peer (PC or Mobile).
pub struct PeerSession {
    pub device_id: String,
    pub pubkey: [u8; 32],
    pub device_name: String,
    pub os: PeerOs,
    pub form: DeviceForm,
    pub capabilities: u64,
    pub remote_addr: SocketAddr,
    pub rtt: Duration,
    pub read_only: AtomicBool,
    pub restricted: AtomicBool,
    pub alive: AtomicBool,
    pub reconnecting: AtomicBool,
    pub policy_epoch: AtomicU64,
    pub bytes_sent: AtomicU64,
    pub bytes_recv: AtomicU64,

    peer_max_buffer_bytes: usize,
    peer_max_lanes: usize,
    local_identity: LocalIdentity,
    tls_client_cfg: Arc<rustls::ClientConfig>,
    host: Arc<dyn PeerHost>,
    session_token: String,
    control: Mutex<PeerStream>,
    control_raw: Mutex<Option<std::net::TcpStream>>,
    data_pool: Mutex<Vec<(PeerStream, Instant)>>,
    in_flight_warm: AtomicUsize,
    pub budget: Arc<Budget>,
    budget_scope: u64,
    next_stream_id: AtomicU32,
    dir_cache: Mutex<DirCache>,
    listing: Mutex<()>,
}

static NEXT_BUDGET_SCOPE: AtomicU64 = AtomicU64::new(1);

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

#[derive(Clone, Debug)]
pub struct OutgoingPairState {
    pub peer_device_id: String,
    pub peer_name: String,
    pub peer_os: PeerOs,
    pub peer_form: DeviceForm,
    pub remote_addr: SocketAddr,
    pub sas: SasCode,
    /// `true` when we previously trusted this peer (or expected a pinned key), but the peer
    /// removed our trust or reset its identity and we automatically initiated fresh SAS re-pairing.
    pub re_pair: bool,
}

fn local_max_lanes() -> u8 {
    if cfg!(any(target_os = "android", target_os = "ios")) {
        4
    } else {
        6
    }
}

impl PeerSession {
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
            move |_, pk| expected_pubkey == Some(*pk),
            None,
            None,
            Arc::new(Budget::new(flow::DEFAULT_MIB)),
            Arc::new(DefaultPeerHost),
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
        host: Arc<dyn PeerHost>,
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
        // Always build a pinnable ClientConfig so even manual/first-pair connects reuse the
        // control handshake's TLS 1.3 session tickets across all parallel data lanes!
        let (tls_client_cfg, pubkey_pin) =
            transport::build_pinnable_client_config(&local_identity, expected_pubkey)?;
        let mut hs = transport::handshake_client_with_config(
            sock,
            &local_identity,
            tls_client_cfg.clone(),
            false,
            Duration::from_secs(15),
        )
        .map_err(|err| {
            if expected_pubkey.is_some()
                && format!("{err:#}").contains("对端设备公钥与已信任记录不匹配")
            {
                // Never silently downgrade a pinned trusted peer to an unverified connection;
                // instruct the user to remove the stale record and explicitly re-pair.
                anyhow::anyhow!("对方设备身份已重置或发生变化，请在设备列表中移除旧记录后重新配对")
            } else {
                err
            }
        })?;
        let _ = pubkey_pin.set(hs.peer_pubkey);

        let client_trusts_peer = is_locally_trusted(&hs.peer_device_id, &hs.peer_pubkey);

        let hello = HelloMsg {
            protocol_version: PROTOCOL_VERSION,
            capabilities: local_capabilities(),
            device_id: local_identity.device_id.clone(),
            device_name: local_device_name.clone(),
            os: PeerOs::current(),
            form: DeviceForm::current(),
            app_version: env!("CARGO_PKG_VERSION").to_owned(),
            listen_port,
            client_trusts_peer,
            max_buffer_bytes: budget.limit_bytes().min(u32::MAX as usize) as u32,
            max_lanes: local_max_lanes(),
        };
        let hello_start = Instant::now();
        write_frame(
            &mut hs.stream,
            &Frame::json(MsgType::Hello, 1, &hello)?,
            false,
        )?;

        let ack_frame =
            hs.stream
                .read_frame_capped_deadline(64 * 1024, 64 * 1024, Duration::from_secs(15))?;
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
                peer_form: ack.form,
                remote_addr,
                sas: hs.sas.clone(),
                re_pair: client_trusts_peer,
            });
            let pair_req = PairRequestMsg {
                device_name: local_device_name,
                os: PeerOs::current(),
                form: DeviceForm::current(),
            };
            write_frame(
                &mut hs.stream,
                &Frame::json(MsgType::PairRequest, 2, &pair_req)?,
                false,
            )?;
            let dec_frame = hs
                .stream
                .read_frame_capped_deadline(64 * 1024, 64 * 1024, Duration::from_secs(65))
                .map_err(|e| {
                    if cancel_flag.as_ref().is_some_and(|c| c.load(Relaxed)) {
                        anyhow::anyhow!("已取消配对请求")
                    } else {
                        e
                    }
                })?;
            ensure!(
                dec_frame.msg_type == MsgType::PairDecision && dec_frame.stream_id == 2,
                "联机配对响应不匹配"
            );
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

        let peer_max_buffer_bytes = if ack.max_buffer_bytes as usize >= flow::MIN_WINDOW {
            ack.max_buffer_bytes as usize
        } else {
            usize::MAX
        };
        let peer_max_lanes = if ack.max_lanes > 0 {
            (ack.max_lanes as usize).clamp(1, 6)
        } else if ack.os.is_mobile() {
            4
        } else {
            6
        };

        if cancel_flag.as_ref().is_some_and(|c| c.load(Relaxed)) {
            let _ = write_frame(
                &mut hs.stream,
                &Frame {
                    msg_type: MsgType::Disconnect,
                    flags: FLAG_EOS,
                    stream_id: 0,
                    payload: Vec::new(),
                },
                false,
            );
            hs.stream.shutdown();
            bail!("已取消联机请求");
        }

        let session = Arc::new(Self {
            device_id: hs.peer_device_id,
            pubkey: hs.peer_pubkey,
            device_name: ack.device_name,
            os: ack.os,
            form: ack.form,
            capabilities: ack.capabilities,
            remote_addr,
            rtt,
            read_only: AtomicBool::new(read_only),
            restricted: AtomicBool::new(restricted),
            alive: AtomicBool::new(true),
            reconnecting: AtomicBool::new(false),
            policy_epoch: AtomicU64::new(0),
            bytes_sent: AtomicU64::new(0),
            bytes_recv: AtomicU64::new(0),
            peer_max_buffer_bytes,
            peer_max_lanes,
            local_identity,
            tls_client_cfg,
            host,
            session_token,
            control: Mutex::new(hs.stream),
            control_raw: Mutex::new(control_raw),
            data_pool: Mutex::new(Vec::new()),
            in_flight_warm: AtomicUsize::new(0),
            budget,
            budget_scope: NEXT_BUDGET_SCOPE.fetch_add(1, Relaxed),
            next_stream_id: AtomicU32::new(10),
            dir_cache: Mutex::default(),
            listing: Mutex::new(()),
        });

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
                    std::thread::sleep(Duration::from_millis(500));
                }
            });

        Ok(session)
    }

    pub fn expire_idle(&self, now: Instant) {
        self.dir_cache
            .lock_ok()
            .pages
            .retain(|_, (at, _)| now.duration_since(*at) < LISTING_TTL);
        let expired: Vec<PeerStream> = {
            let mut pool = self.data_pool.lock_ok();
            let mut stale = Vec::new();
            let mut i = 0;
            while i < pool.len() {
                if now.duration_since(pool[i].1) >= LANE_TTL {
                    stale.push(pool.swap_remove(i).0);
                } else {
                    i += 1;
                }
            }
            stale
        };
        for mut lane in expired {
            lane.shutdown();
        }
    }

    fn release_idle(&self) {
        self.dir_cache.lock_ok().clear();
        let lanes = std::mem::take(&mut *self.data_pool.lock_ok());
        for (mut lane, _) in lanes {
            lane.shutdown();
        }
    }

    pub fn stream_counter(&self) -> u32 {
        self.next_stream_id.load(Relaxed)
    }

    fn next_id(&self) -> u32 {
        self.next_stream_id.fetch_add(1, Relaxed)
    }

    fn mark_dead_locked(&self, ctrl: &mut PeerStream) {
        self.alive.store(false, Relaxed);
        ctrl.shutdown();
        if let Some(raw) = self.control_raw.lock_ok().take() {
            let _ = raw.shutdown(std::net::Shutdown::Both);
        }
        self.release_idle();
    }

    fn control_rpc(&self, req: &Frame, allow_lz4: bool) -> Result<Frame> {
        self.control_rpc_with_timeout(req, allow_lz4, Duration::from_secs(30))
    }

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
            match self.open_lane(LaneKind::ResumeControl, true) {
                Ok(mut next) => {
                    let Ok(raw) = next.try_clone_socket() else {
                        next.shutdown();
                        return false;
                    };
                    let mut slot = self.control_raw.lock_ok();
                    if !self.alive.load(Relaxed) {
                        next.shutdown();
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
                            sfs_protocol::identity::AccessScope::RestrictedRoots { .. }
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
        // Briefly spin up to 15ms so `peer-ctrl-watch`'s 2ms poll releases `self.control`,
        // ensuring `MsgType::Disconnect` is reliably delivered instead of triggering a 12s
        // server-side `accept_control_replacement` wait during re-pairing or clean disconnects.
        let deadline = Instant::now() + Duration::from_millis(15);
        loop {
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
                break;
            }
            if Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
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
        p: &dyn TransferProgress,
        mut consume: impl FnMut(&mut T, &[u8]) -> Result<()>,
    ) -> Result<T> {
        let timeout = Duration::from_secs(180);
        self.control_request(&req, true, timeout, |ctrl| {
            let mut out = T::default();
            let mut last = Instant::now();
            loop {
                if p.soft_stopping() {
                    // Recover control stream cleanly via ResumeControl instead of killing the entire session!
                    if !self.replace_control(ctrl) {
                        self.mark_dead_locked(ctrl);
                    }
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
                if let Err(e) = frame.check_error() {
                    if !frame.is_eos() {
                        self.mark_dead_locked(ctrl);
                    }
                    return Err(e);
                }
                if frame.stream_id != req.stream_id || frame.msg_type != kind {
                    if !frame.is_eos() {
                        self.mark_dead_locked(ctrl);
                    }
                    bail!("联机数据流收到意外帧");
                }
                if !frame.payload.is_empty()
                    && let Err(e) = consume(&mut out, &frame.payload)
                {
                    // Consumer error (e.g. case collision or unreadable root): recover the control
                    // stream via ResumeControl instead of permanently killing the live session!
                    if !frame.is_eos() && !self.replace_control(ctrl) {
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
        progress: &dyn TransferProgress,
        mut on_chunk: impl FnMut(&mut T, Vec<ScanDirBatch>) -> Result<()>,
    ) -> Result<T> {
        let (out, listed) = self.receive_chunks(
            Frame::json(MsgType::ScanTree, self.next_id(), req)?,
            MsgType::ScanChunk,
            progress,
            |(out, listed): &mut (T, bool), bytes| {
                let batches = decode_scan_chunk(bytes)?;
                for batch in &batches {
                    if batch.rel_path == req.sub_path {
                        *listed = true;
                    } else {
                        ensure!(!req.non_recursive, "联机目录清单路径不匹配");
                    }
                }
                on_chunk(out, batches)
            },
        )?;
        ensure!(listed, "未收到请求的联机目录清单");
        Ok(out)
    }

    pub fn batch_hash(
        &self,
        req: &BatchHashReq,
        progress: &dyn TransferProgress,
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
        let mut ids: HashSet<_> = req.items.iter().map(|i| i.item_id).collect();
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
        p: &dyn TransferProgress,
    ) -> Result<Option<(&'static str, [u8; 16])>> {
        p.check()?;
        let req = ReadRecordReq {
            root_path: root_path.to_owned(),
            catalog,
            capture: capture.is_some(),
        };
        let reservation = if req.capture {
            Some(
                self.budget
                    .reserve_scoped(self.budget_scope, 6, self.peer_max_buffer_bytes, p)?,
            )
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

    // --- v2 Data Lane Pool (TLS 1.3 Session Resumption + 0-RTT Pipelined Auth) ---

    fn retry_lane<T>(
        &self,
        p: &dyn TransferProgress,
        mut f: impl FnMut() -> Result<T>,
    ) -> Result<T> {
        let mut retries = 0;
        let mut waited_reconnect = false;
        loop {
            p.check()?;
            ensure!(self.alive.load(Relaxed), "与远程设备的连接已断开");
            match f() {
                Err(e)
                    if interrupted(&e) && self.reconnecting.load(Relaxed) && !waited_reconnect =>
                {
                    // Control plane is actively recovering (up to 10s); wait without burning retry slots!
                    waited_reconnect = true;
                    let deadline = Instant::now() + Duration::from_secs(12);
                    while self.reconnecting.load(Relaxed)
                        && self.alive.load(Relaxed)
                        && Instant::now() < deadline
                    {
                        p.check()?;
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    p.add_retry();
                }
                Err(e) if retries < 5 && interrupted(&e) => {
                    let wait = Duration::from_millis(150 << retries);
                    let start = Instant::now();
                    while start.elapsed() < wait && self.alive.load(Relaxed) {
                        p.check()?;
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    retries += 1;
                    p.add_retry();
                }
                result => return result,
            }
        }
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(Relaxed)
    }

    pub fn lane_limit(&self, preferred: usize) -> usize {
        preferred
            .clamp(1, 6)
            .min(self.peer_max_lanes)
            .min(local_max_lanes() as usize)
            .min(self.budget.max_lanes())
            .min((self.peer_max_buffer_bytes / flow::MIN_WINDOW).max(1))
            .max(1)
    }

    pub fn long_link(&self) -> bool {
        self.rtt >= Duration::from_millis(8)
    }

    pub fn prewarm(self: &Arc<Self>, lanes: usize) {
        if !self.long_link() || !self.alive.load(Relaxed) {
            return;
        }
        let target = self.lane_limit(lanes);
        let ready = self
            .data_pool
            .lock_ok()
            .iter()
            .filter(|(_, t)| t.elapsed() < Duration::from_secs(20))
            .count();
        let in_flight = self.in_flight_warm.load(Relaxed);
        let needed = target.saturating_sub(ready.saturating_add(in_flight));
        for _ in 0..needed {
            let prev = self.in_flight_warm.fetch_add(1, Relaxed);
            if ready + prev >= target {
                self.in_flight_warm.fetch_sub(1, Relaxed);
                break;
            }
            let session = Arc::clone(self);
            let spawned = std::thread::Builder::new()
                .name("peer-warm".into())
                .spawn(move || {
                    struct WarmGuard(Arc<PeerSession>);
                    impl Drop for WarmGuard {
                        fn drop(&mut self) {
                            self.0.in_flight_warm.fetch_sub(1, Relaxed);
                        }
                    }
                    let _g = WarmGuard(Arc::clone(&session));
                    if let Ok(stream) = session.open_lane(LaneKind::Transfer, true) {
                        session.checkin_data_lane(stream);
                    }
                });
            if spawned.is_err() {
                self.in_flight_warm.fetch_sub(1, Relaxed);
                break;
            }
        }
    }

    fn checkout_data_lane(&self) -> Result<PeerStream> {
        ensure!(self.alive.load(Relaxed), "与远程设备的连接已断开");
        loop {
            let candidate = self.data_pool.lock_ok().pop();
            let Some((mut lane, at)) = candidate else {
                break;
            };
            if at.elapsed() >= LANE_TTL || !lane.is_idle_alive() {
                lane.shutdown();
                continue;
            }
            return Ok(lane);
        }
        // 0-RTT pipelined DataAuth: no waiting for DataAuthAck!
        self.open_lane(LaneKind::Transfer, false)
    }

    pub fn open_lane(&self, kind: LaneKind, expect_ack: bool) -> Result<PeerStream> {
        let resuming = kind == LaneKind::ResumeControl;
        let sock = std::net::TcpStream::connect_timeout(
            &self.remote_addr,
            Duration::from_secs(if resuming { 2 } else { 8 }),
        )
        .with_context(|| format!("建立高速数据通道失败：{}", self.remote_addr))?;
        let mut hs = transport::handshake_client_with_config(
            sock,
            &self.local_identity,
            self.tls_client_cfg.clone(),
            !resuming,
            Duration::from_secs(if resuming { 3 } else { 15 }),
        )?;
        let auth = DataAuthMsg {
            session_token: self.session_token.clone(),
            lane_kind: kind,
            expect_ack,
        };
        write_frame(
            &mut hs.stream,
            &Frame::json(MsgType::DataAuth, 1, &auth)?,
            false,
        )?;
        if expect_ack {
            let ack_frame = read_frame(&mut hs.stream)?;
            ensure!(
                ack_frame.msg_type == MsgType::DataAuthAck && ack_frame.stream_id == 1,
                "联机通道确认不匹配"
            );
            let ack: DataAuthAckMsg = ack_frame.decode_json()?;
            ensure!(ack.ok, "数据通道鉴权失败：{}", ack.message);
        }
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

    // --- v2 High-Throughput Small-File Streaming Upload (Full-Duplex, Zero Per-File RTT) ---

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
        progress: &dyn TransferProgress,
        on_ack: &(dyn Fn(BatchOpOutcome) + Sync),
    ) -> Result<()> {
        self.stream_put_small_files_inner(
            root_path,
            files,
            verify,
            deletion,
            version_folder,
            version_style,
            timestamp_tag,
            retain,
            lanes,
            false,
            progress,
            on_ack,
        )
    }

    /// Resilient variant of `stream_put_small_files`: per-file local read errors and remote
    /// publish errors are reported via `on_ack(BatchOpOutcome { ok: false, .. })` without
    /// aborting sibling files on the lane.
    #[allow(clippy::too_many_arguments)]
    pub fn stream_put_small_files_resilient(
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
        progress: &dyn TransferProgress,
        on_ack: &(dyn Fn(BatchOpOutcome) + Sync),
    ) -> Result<()> {
        self.stream_put_small_files_inner(
            root_path,
            files,
            verify,
            deletion,
            version_folder,
            version_style,
            timestamp_tag,
            retain,
            lanes,
            true,
            progress,
            on_ack,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn stream_put_small_files_inner(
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
        continue_on_error: bool,
        progress: &dyn TransferProgress,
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
            progress,
            |f| f.source.size,
            |f| f.rel.len(),
            |slice, count, progress| -> Result<()> {
                let mut reservation = self.budget.reserve_scoped(
                    self.budget_scope,
                    count,
                    self.peer_max_buffer_bytes,
                    progress,
                )?;
                let mut dir_index = HashMap::new();
                let mut dirs: Vec<String> = vec![String::new()];
                dir_index.insert("", 0);

                let mut mapped = Vec::with_capacity(slice.len());
                let mut expected = HashMap::new();
                for file in slice {
                    if let Some(target) = &file.target {
                        expected.insert(file.op_id, target.clone());
                    }
                    let (dir_str, name) =
                        file.rel.rsplit_once('/').unwrap_or(("", file.rel.as_str()));
                    let dir_id = *dir_index.entry(dir_str).or_insert_with(|| {
                        dirs.push(dir_str.to_owned());
                        (dirs.len() - 1) as u32
                    });
                    mapped.push((file, dir_id, name));
                }

                let sid = self.next_id();
                let mut init = TransferOpenReq {
                    retry: false,
                    retain,
                    verify,
                    continue_on_error,
                    expected,
                    root_path: root_path.to_owned(),
                    deletion,
                    version_folder: version_folder.to_owned(),
                    version_style,
                    timestamp_tag: timestamp_tag.to_owned(),
                    dirs,
                    initial_window_bytes: reservation.bytes as u32,
                };
                struct SmallWireFrame {
                    slice_idx: usize,
                    data: Vec<u8>,
                    preframed: bool,
                    credit_cost: usize,
                }

                let buffer = stream::Buffer::new(reservation.bytes);
                let ahead = stream::Buffer::new(reservation.bytes);
                let pending = Mutex::new(VecDeque::<(stream::Space, Arc<SmallWireFrame>)>::new());
                let mut acknowledged = 0usize;
                let failure = Mutex::new(None);

                let transfer = stream::pipe(
                    |tx, stopped| {
                        for (slice_idx, (file, dir_id, name)) in mapped.iter().enumerate() {
                            if progress.soft_stopping() && !progress.stopping() {
                                break;
                            }
                            progress.check()?;
                            if failure.lock_ok().is_some() {
                                break;
                            }
                            let cost = usize::try_from(file.source.size)? + name.len() + 64;
                            let prefetch =
                                ahead.prefetch_until(cost, stopped, || progress.stopping())?;
                            let space =
                                buffer.reserve_until(cost, stopped, || progress.stopping())?;
                            let abs = &file.path;
                            let read_res: Result<SmallWireFrame> = (|| {
                                let (mut f, meta) =
                                    open_read_with_meta(abs).with_context(|| {
                                        format!("读取本地文件失败：{}", abs.display())
                                    })?;
                                let _meta =
                                    file.check_source(Some((&f, meta)), self.host.as_ref())?;
                                #[cfg(unix)]
                                let mode = {
                                    use std::os::unix::fs::PermissionsExt;
                                    _meta.permissions().mode()
                                };
                                #[cfg(not(unix))]
                                let mode = 0u32;
                                let (payload, digest) = encode_stream_file(
                                    &mut f,
                                    file.op_id,
                                    *dir_id,
                                    name,
                                    (file.source.mtime_sec, file.source.mtime_nsec),
                                    mode,
                                    file.source.size,
                                )
                                .map_err(|e| {
                                    anyhow::anyhow!("读取本地文件失败 {}：{e:#}", abs.display())
                                })?;
                                check_expectation_digest(&file.source, digest)?;
                                file.check_source(None, self.host.as_ref())?;
                                drop(f);
                                // Pre-frame LZ4 on Producer thread so Writer never stalls TLS/TCP I/O
                                // AND reconnect replay never re-compresses!
                                let credit_cost = payload.len();
                                let (data, preframed) = if !lz4::is_precompressed_name(&file.rel) {
                                    match try_build_lz4_frame(
                                        MsgType::FileInline,
                                        0,
                                        sid,
                                        &payload,
                                    )? {
                                        Some(wire) => (wire, true),
                                        None => (payload, false),
                                    }
                                } else {
                                    (payload, false)
                                };
                                Ok(SmallWireFrame {
                                    slice_idx,
                                    data,
                                    preframed,
                                    credit_cost,
                                })
                            })();
                            let wire_frame = match read_res {
                                Ok(f) => f,
                                Err(e) if continue_on_error && !progress.stopping() => {
                                    drop(space);
                                    drop(prefetch);
                                    on_ack(BatchOpOutcome {
                                        archive: None,
                                        op_id: file.op_id,
                                        ok: false,
                                        skipped: true,
                                        error: format!("{e:#}"),
                                        published_mtime_sec: 0,
                                        published_mtime_nsec: 0,
                                        published_file_id: 0,
                                    });
                                    continue;
                                }
                                Err(e) => return Err(e),
                            };
                            if tx.send((prefetch, (space, Arc::new(wire_frame)))).is_err() {
                                break;
                            }
                        }
                        Ok(())
                    },
                    |rx| {
                        let mut next = 0usize;
                        self.retry_lane(progress, || {
                            if failure.lock_ok().is_some() && pending.lock_ok().is_empty() {
                                return Ok(());
                            }
                            let mut lane = self.checkout_data_lane()?;
                            init.retry = next != 0;
                            init.initial_window_bytes = reservation.bytes as u32;
                            let credits = Arc::new(CreditPool::new(reservation.bytes)?);
                            let credits_rx = credits.clone();
                            let credits_tx = credits.clone();
                            let replay: Vec<_> =
                                pending.lock_ok().iter().map(|(_, f)| f.clone()).collect();
                            let (rx_done_tx, rx_done_rx) = crossbeam_channel::bounded::<()>(1);
                            let res = stream::duplex(
                                &mut lane,
                                |mut input, _| {
                                    let _rx_done = rx_done_tx;
                                    let mut active = None;
                                    let mut last_track = Instant::now();
                                    loop {
                                        if active.is_none()
                                            || last_track.elapsed() >= Duration::from_millis(50)
                                        {
                                            let track_idx = pending
                                                .lock_ok()
                                                .front()
                                                .map(|(_, f)| f.slice_idx);
                                            active = track_idx
                                                .and_then(|idx| slice.get(idx))
                                                .map(|file| {
                                                    progress.track_copy(
                                                        file.path.clone(),
                                                        std::path::Path::new(root_path)
                                                            .join(&file.rel),
                                                    )
                                                });
                                            last_track = Instant::now();
                                        }
                                        let frame = read_frame(&mut input)?;
                                        frame.check_error()?;
                                        ensure!(frame.stream_id == sid, "联机文件确认编号不匹配");
                                        match frame.msg_type {
                                            MsgType::CreditGrant => {
                                                let g = decode_credit_grant(&frame.payload)?;
                                                credits_rx.grant(
                                                    g.bytes_delta as usize,
                                                    g.window_ceiling as usize,
                                                )?;
                                            }
                                            MsgType::FileReceipt => {
                                                if frame.is_eos() {
                                                    ensure!(
                                                        frame.payload.is_empty()
                                                            && pending.lock_ok().is_empty(),
                                                        "缺少联机文件确认"
                                                    );
                                                    credits_rx.close();
                                                    break;
                                                }
                                                let outcome = decode_file_ack(&frame.payload)?;
                                                let (_, wire_frame) = pending
                                                    .lock_ok()
                                                    .pop_front()
                                                    .context("重复的联机文件确认")?;
                                                let file = slice
                                                    .get(wire_frame.slice_idx)
                                                    .context("联机文件确认过多")?;
                                                ensure!(
                                                    outcome.op_id == file.op_id && !outcome.skipped,
                                                    "联机文件确认编号不匹配"
                                                );
                                                acknowledged += 1;
                                                if outcome.ok {
                                                    progress.add_bytes(file.source.size);
                                                    if verify {
                                                        progress.add_verified(file.source.size);
                                                    }
                                                } else if !continue_on_error
                                                    || crate::platform::fatal_error_prefix(
                                                        &outcome.error,
                                                    )
                                                    .is_some()
                                                {
                                                    failure.lock_ok().get_or_insert_with(|| {
                                                        anyhow::anyhow!(
                                                            "远程小文件上传失败：{}",
                                                            outcome.error
                                                        )
                                                    });
                                                }
                                                on_ack(outcome);
                                            }
                                            other => bail!("联机上传流收到意外响应：{other:?}"),
                                        }
                                    }
                                    Ok(())
                                },
                                |output, stopped| {
                                    let mut output = BufWriter::with_capacity(256 * 1024, output);
                                    // Pipeline TransferOpen right behind 0-RTT DataAuth!
                                    let open_frame = Frame::json(MsgType::TransferOpen, sid, &init)?;
                                    queue_payload(
                                        &mut output,
                                        open_frame.msg_type,
                                        open_frame.flags,
                                        sid,
                                        &open_frame.payload,
                                        true,
                                    )?;
                                    let mut last_tx = Instant::now();
                                    let maybe_hb = |output: &mut BufWriter<&mut dyn Write>,
                                                    last_tx: &mut Instant|
                                     -> Result<()> {
                                        if last_tx.elapsed() >= Duration::from_secs(12) {
                                            let hb = encode_credit_grant(CreditGrantRecord {
                                                bytes_delta: 0,
                                                window_ceiling: 0,
                                            });
                                            write_payload(
                                                output,
                                                MsgType::CreditGrant,
                                                0,
                                                sid,
                                                &hb,
                                                false,
                                            )?;
                                            *last_tx = Instant::now();
                                        }
                                        Ok(())
                                    };
                                    let send = |output: &mut BufWriter<&mut dyn Write>,
                                                last_tx: &mut Instant,
                                                frame: &SmallWireFrame|
                                     -> Result<()> {
                                        while !credits_tx.try_acquire(frame.credit_cost) {
                                            output.flush()?;
                                            if credits_tx.acquire_timeout(
                                                frame.credit_cost,
                                                Duration::from_secs(12),
                                                stopped,
                                                || progress.stopping(),
                                            )? {
                                                break;
                                            }
                                            maybe_hb(output, last_tx)?;
                                        }
                                        if frame.preframed {
                                            queue_preframed(
                                                output,
                                                MsgType::FileInline,
                                                &frame.data,
                                            )?;
                                        } else {
                                            queue_payload(
                                                output,
                                                MsgType::FileInline,
                                                0,
                                                sid,
                                                &frame.data,
                                                false,
                                            )?;
                                        }
                                        *last_tx = Instant::now();
                                        self.bytes_sent.fetch_add(
                                            slice[frame.slice_idx].source.size,
                                            Relaxed,
                                        );
                                        Ok(())
                                    };
                                    for frame in &replay {
                                        if progress.stopping() {
                                            bail!("操作已取消");
                                        }
                                        send(&mut output, &mut last_tx, frame)?;
                                    }
                                    while !stopped.load(Relaxed)
                                        && failure.lock_ok().is_none()
                                    {
                                        if progress.stopping() {
                                            bail!("操作已取消");
                                        }
                                        if progress.soft_stopping() {
                                            break;
                                        }
                                        if progress.waiting_for_input() {
                                            if !output.buffer().is_empty() {
                                                output.flush()?;
                                            }
                                            maybe_hb(&mut output, &mut last_tx)?;
                                            std::thread::sleep(Duration::from_millis(50));
                                            continue;
                                        }
                                        if let Some(bytes) = reservation.grow() {
                                            buffer.resize(bytes);
                                            ahead.resize(bytes);
                                            credits_tx.grow_local(bytes);
                                        }
                                        let wait = if !output.buffer().is_empty() {
                                            Duration::from_millis(1)
                                        } else {
                                            Duration::from_millis(50)
                                        };
                                        let item = match rx.recv_timeout(wait) {
                                            Ok((_prefetch, item)) => item,
                                            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                                                if !output.buffer().is_empty() {
                                                    output.flush()?;
                                                }
                                                maybe_hb(&mut output, &mut last_tx)?;
                                                continue;
                                            }
                                            Err(
                                                crossbeam_channel::RecvTimeoutError::Disconnected,
                                            ) => break,
                                        };
                                        let frame = item.1.clone();
                                        pending.lock_ok().push_back(item);
                                        next += 1;
                                        send(&mut output, &mut last_tx, &frame)?;
                                    }
                                    if progress.stopping() {
                                        bail!("操作已取消");
                                    }
                                    if !stopped.load(Relaxed) {
                                        write_payload(
                                            &mut output,
                                            MsgType::FileInline,
                                            FLAG_EOS,
                                            sid,
                                            &[],
                                            false,
                                        )?;
                                        loop {
                                            if stopped.load(Relaxed) {
                                                break;
                                            }
                                            if progress.stopping() {
                                                bail!("操作已取消");
                                            }
                                            match rx_done_rx.recv_timeout(Duration::from_millis(50))
                                            {
                                                Ok(())
                                                | Err(
                                                    crossbeam_channel::RecvTimeoutError::Disconnected,
                                                ) => break,
                                                Err(
                                                    crossbeam_channel::RecvTimeoutError::Timeout,
                                                ) => continue,
                                            }
                                        }
                                    }
                                    Ok(())
                                },
                            );
                            credits.close();
                            res?;
                            ensure!(acknowledged == next, "缺少联机文件确认");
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

    // --- v2 High-Throughput Large-File Upload (Full-Duplex Pipelined + Zero-Re-Read Resume + Delta) ---

    /// Upload a sequence of large files on ONE full-duplex lane with ZERO inter-file commit/verify
    /// bubbles! Right after sending `FileCommit(A)`, the sender immediately pipelines `FileBegin(B)`
    /// + `FileChunk(B)` while the receiver flushes, optionally read-back verifies, and publishes A.
    #[allow(clippy::too_many_arguments)]
    pub fn put_large_files_pipelined(
        &self,
        root_path: &str,
        files: &[(&UploadFile, String)], // (file, unique transfer_token)
        deletion: Deletion,
        version_folder: &str,
        version_style: Style,
        timestamp_tag: &str,
        retain: bool,
        lanes: usize,
        verify: bool,
        progress: &dyn TransferProgress,
        on_done: &mut impl FnMut(usize, BatchOpOutcome, [u8; 16]),
    ) -> Result<()> {
        self.put_large_files_pipelined_inner(
            root_path,
            files,
            deletion,
            version_folder,
            version_style,
            timestamp_tag,
            retain,
            lanes,
            verify,
            false,
            progress,
            on_done,
        )
    }

    /// Resilient variant of `put_large_files_pipelined`: skips locally unreadable or remotely
    /// rejected files and keeps pipelining all remaining large files at full speed.
    #[allow(clippy::too_many_arguments)]
    pub fn put_large_files_pipelined_resilient(
        &self,
        root_path: &str,
        files: &[(&UploadFile, String)],
        deletion: Deletion,
        version_folder: &str,
        version_style: Style,
        timestamp_tag: &str,
        retain: bool,
        lanes: usize,
        verify: bool,
        progress: &dyn TransferProgress,
        on_done: &mut impl FnMut(usize, BatchOpOutcome, [u8; 16]),
    ) -> Result<()> {
        self.put_large_files_pipelined_inner(
            root_path,
            files,
            deletion,
            version_folder,
            version_style,
            timestamp_tag,
            retain,
            lanes,
            verify,
            true,
            progress,
            on_done,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn put_large_files_pipelined_inner(
        &self,
        root_path: &str,
        files: &[(&UploadFile, String)],
        deletion: Deletion,
        version_folder: &str,
        version_style: Style,
        timestamp_tag: &str,
        retain: bool,
        lanes: usize,
        verify: bool,
        continue_on_error: bool,
        progress: &dyn TransferProgress,
        on_done: &mut impl FnMut(usize, BatchOpOutcome, [u8; 16]),
    ) -> Result<()> {
        if files.is_empty() {
            return Ok(());
        }
        // Automatically chunk large-file sequences under server metadata & receipt limits
        const MAX_FILES_PER_STREAM: usize = 512;
        let mut offset = 0usize;
        while offset < files.len() {
            let mut meta_bytes = 0usize;
            let mut take = 0usize;
            while offset + take < files.len() && take < MAX_FILES_PER_STREAM {
                let cost = 128 + files[offset + take].0.rel.len();
                if take > 0 && meta_bytes + cost > MAX_STREAM_METADATA / 2 {
                    break;
                }
                meta_bytes += cost;
                take += 1;
            }
            let chunk = &files[offset..offset + take];
            let base = offset;
            let mut chunk_failed = false;
            let mut chunk_fatal = false;
            self.put_large_files_pipelined_chunk(
                root_path,
                chunk,
                deletion,
                version_folder,
                version_style,
                timestamp_tag,
                retain,
                lanes,
                verify,
                continue_on_error,
                progress,
                &mut |local_idx, outcome, digest| {
                    if !outcome.ok {
                        chunk_failed = true;
                        if crate::platform::fatal_error_prefix(&outcome.error).is_some() {
                            chunk_fatal = true;
                        }
                    }
                    on_done(base + local_idx, outcome, digest);
                },
            )?;
            if chunk_fatal || (chunk_failed && !continue_on_error) {
                break;
            }
            offset += take;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn put_large_files_pipelined_chunk(
        &self,
        root_path: &str,
        files: &[(&UploadFile, String)],
        deletion: Deletion,
        version_folder: &str,
        version_style: Style,
        timestamp_tag: &str,
        retain: bool,
        lanes: usize,
        verify: bool,
        continue_on_error: bool,
        progress: &dyn TransferProgress,
        on_done: &mut impl FnMut(usize, BatchOpOutcome, [u8; 16]),
    ) -> Result<()> {
        let mut reservation = self.budget.reserve_scoped(
            self.budget_scope,
            lanes,
            self.peer_max_buffer_bytes,
            progress,
        )?;

        // Per-file state preserved across lane retries (enables 0-re-read resume via 8 MiB checkpoints)
        struct LargeState {
            done: bool,
            digest: Option<[u8; 16]>,
            checkpoints: Vec<(u64, XxHash3_128)>,
            counted: u64,
        }
        let mut states: Vec<LargeState> = (0..files.len())
            .map(|_| LargeState {
                done: false,
                digest: None,
                checkpoints: Vec::new(),
                counted: 0,
            })
            .collect();

        // Build deduplicated directory table once
        let mut dir_index = HashMap::new();
        let mut dirs: Vec<String> = vec![String::new()];
        dir_index.insert("", 0u32);
        let mut mapped: Vec<(u32, &str)> = Vec::with_capacity(files.len());
        let mut expected = HashMap::new();
        for (file, _) in files {
            if let Some(t) = &file.target {
                expected.insert(file.op_id, t.clone());
            }
            let (dir_str, name) = file.rel.rsplit_once('/').unwrap_or(("", file.rel.as_str()));
            let dir_id = *dir_index.entry(dir_str).or_insert_with(|| {
                dirs.push(dir_str.to_owned());
                (dirs.len() - 1) as u32
            });
            mapped.push((dir_id, name));
        }

        let mut sid = self.next_id();
        let mut is_retry = false;
        let mut force_reset_resume = false;
        let mut resume_reset_attempts = 0u8;
        let run_res: Result<()> = (|| {
            loop {
                let mut continue_next_round = false;
                self.retry_lane(progress, || {
            let mut lane = self.checkout_data_lane()?;
            let remaining_indices: Vec<usize> = (0..files.len())
                .filter(|&i| !states[i].done)
                .collect();
            if remaining_indices.is_empty() {
                if write_payload(&mut lane, MsgType::StreamRelease, 0, sid, &[], false).is_ok() {
                    self.checkin_data_lane(lane);
                }
                return Ok(());
            }

            // On retry ONLY, query zero-re-read resume info for unfinished files
            let attempt_retry = is_retry;
            let mut resume_map: HashMap<usize, (u64, Option<[u8; 16]>)> = HashMap::new();
            let mut resume_saw_err = false;
            let skip_resume = std::mem::take(&mut force_reset_resume);
            if attempt_retry {
                for &idx in &remaining_indices {
                    progress.check()?;
                    if resume_saw_err && states[idx].digest.is_none() {
                        break;
                    }
                    let (file, token) = &files[idx];
                    let qsid = self.next_id();
                    write_frame(
                        &mut lane,
                        &Frame::json(
                            MsgType::ResumeQuery,
                            qsid,
                            &ResumeQueryReq {
                                stream_id: sid,
                                root_path: root_path.to_owned(),
                                rel_path: file.rel.clone(),
                                transfer_token: token.clone(),
                                expected_size: file.source.size,
                            },
                        )?,
                        false,
                    )?;
                    let rframe = read_frame(&mut lane)?;
                    rframe.check_error()?;
                    ensure!(
                        rframe.msg_type == MsgType::ResumeInfo && rframe.stream_id == qsid,
                        "续传查询响应不匹配"
                    );
                    let info: ResumeInfoResp = rframe.decode_json()?;
                    if let Some(done_outcome) = info.completed {
                        states[idx].done = true;
                        states[idx].checkpoints.clear();
                        let failed = !done_outcome.ok;
                        let fatal = failed
                            && crate::platform::fatal_error_prefix(&done_outcome.error).is_some();
                        if done_outcome.ok {
                            if states[idx].counted < file.source.size {
                                let rem = file.source.size - states[idx].counted;
                                progress.add_bytes(rem);
                                states[idx].counted = file.source.size;
                            }
                        } else if states[idx].counted > 0 {
                            progress.sub_bytes(states[idx].counted);
                            states[idx].counted = 0;
                        }
                        let digest = states[idx].digest.unwrap_or([0; 16]);
                        on_done(idx, done_outcome, digest);
                        if fatal || (failed && !continue_on_error) {
                            // Fail-fast on first fatal or strict remote FileReceipt error,
                            // while still draining ResumeQuery receipts for subsequent files
                            // that already sent FileCommit (`states[idx].digest.is_some()`).
                            resume_saw_err = true;
                        }
                    } else if resume_saw_err {
                        break;
                    } else if !skip_resume && info.resume_offset > 0 {
                        resume_map.insert(idx, (info.resume_offset, info.resume_tail_hash));
                        break; // Only the interrupted in-flight file has a partial stage
                    } else {
                        break;
                    }
                }
            }
            is_retry = true;

            let active_indices: Vec<usize> = (0..files.len())
                .filter(|&i| !states[i].done)
                .collect();
            if resume_saw_err || active_indices.is_empty() {
                if write_payload(&mut lane, MsgType::StreamRelease, 0, sid, &[], false).is_ok() {
                    self.checkin_data_lane(lane);
                }
                return Ok(());
            }

            // Prefetch delta signatures before TransferOpen for up to 2 eligible overwritten files
            // (capped to avoid long sequential server hashing stalls before byte 1).
            let mut delta_sigs: HashMap<usize, DeltaSigResp> = HashMap::new();
            let mut delta_budget_used = 0usize;
            let mut delta_target_bytes = 0u64;
            let delta_budget_cap = (reservation.bytes / 2).clamp(2 * 1024 * 1024, 16 * 1024 * 1024);
            for &idx in &active_indices {
                progress.check()?;
                if delta_sigs.len() >= 2
                    || delta_budget_used >= delta_budget_cap
                    || delta_target_bytes >= 256 * 1024 * 1024
                {
                    break;
                }
                let (file, _) = &files[idx];
                let want_delta = !resume_map.contains_key(&idx)
                    && states[idx].digest.is_none()
                    && file
                        .target
                        .as_ref()
                        .is_some_and(|t| t.size >= DELTA_MIN_FILE_SIZE)
                    && file.source.size >= DELTA_MIN_FILE_SIZE;
                if want_delta
                    && let Some(sig) = self.fetch_delta_signatures_on_lane(
                        &mut lane,
                        root_path,
                        &file.rel,
                        progress,
                    )?
                {
                    delta_target_bytes = delta_target_bytes.saturating_add(sig.file_size);
                    delta_budget_used = delta_budget_used
                        .saturating_add(sig.block_hashes.len().saturating_mul(16) + 64);
                    delta_sigs.insert(idx, sig);
                }
            }

            let open_req = TransferOpenReq {
                retry: attempt_retry,
                retain,
                verify,
                continue_on_error,
                expected: expected.clone(),
                root_path: root_path.to_owned(),
                deletion,
                version_folder: version_folder.to_owned(),
                version_style,
                timestamp_tag: timestamp_tag.to_owned(),
                dirs: dirs.clone(),
                initial_window_bytes: reservation.bytes as u32,
            };

            let credits = Arc::new(CreditPool::new(reservation.bytes)?);
            let credits_rx = credits.clone();
            let credits_tx = credits.clone();

            // Shared maps updated incrementally by producer/writer so early disconnects never lose state
            let computed_digests: Mutex<HashMap<usize, [u8; 16]>> = Mutex::default();
            let live_checkpoints: Mutex<HashMap<usize, Vec<(u64, XxHash3_128)>>> = Mutex::default();
            let received_outcomes: Mutex<Vec<(usize, BatchOpOutcome)>> = Mutex::default();
            let live_counted: Vec<AtomicU64> =
                states.iter().map(|s| AtomicU64::new(s.counted)).collect();

            enum LargeTxItem {
                Begin(usize, Vec<u8>, bool),
                Chunk {
                    _space: stream::Space,
                    data: Vec<u8>,
                    preframed: bool,
                    credit_cost: usize,
                    flags: u16,
                    idx: usize,
                    n: u64,
                },
                Delta(stream::Space, Vec<u8>, bool, usize, u64),
                Commit(Vec<u8>),
            }

            let read_buf_pool = stream::Buffer::new(reservation.bytes);
            let (chunk_pool_tx, chunk_pool_rx) = crossbeam_channel::bounded::<Vec<u8>>(16);
            let chunk_pool_tx_prod = chunk_pool_tx.clone();
            let lane_chunk_cap = (reservation.bytes / 8).clamp(256 * 1024, 1024 * 1024);
            let ckpt_keep_window = (reservation.bytes as u64).saturating_add(16 * 1024 * 1024);
            let remote_failed = Arc::new(AtomicBool::new(false));
            let remote_failed_prod = remote_failed.clone();
            let remote_failed_rx = remote_failed.clone();
            let remote_failed_tx = remote_failed.clone();
            let committed_count = Arc::new(AtomicUsize::new(0));
            let committed_count_rx = committed_count.clone();
            let committed_count_tx = committed_count.clone();
            let producer_failed = Arc::new(AtomicBool::new(false));
            let producer_failed_rx = producer_failed.clone();
            let producer_err: Mutex<Option<anyhow::Error>> = Mutex::new(None);
            let local_skipped: Mutex<Vec<(usize, String)>> = Mutex::new(Vec::new());
            let local_mid_err: Mutex<Option<(usize, String)>> = Mutex::new(None);
            let states_ckpts: Vec<Vec<(u64, XxHash3_128)>> =
                states.iter().map(|s| s.checkpoints.clone()).collect();
            let op_to_idx: HashMap<u32, usize> = active_indices
                .iter()
                .map(|&i| (files[i].0.op_id, i))
                .collect();

            // Server sends 12s CreditGrant(0, 0) keepalives during slow verify/archive commits,
            // so keep a tight 60s read timeout to detect half-open stalls promptly!
            let _ = lane.set_read_timeout(Some(Duration::from_secs(60)));

            let pipe_res = stream::pipe(
                |tx, stopped| {
                    let prod_res: Result<()> = (|| {
                        for &idx in &active_indices {
                            if remote_failed_prod.load(Relaxed)
                                || (progress.soft_stopping() && !progress.stopping())
                            {
                                break;
                            }
                            progress.check()?;
                            let (file, token) = &files[idx];
                            let (dir_id, name) = mapped[idx];
                            let size = file.source.size;

                            // Pre-open & validate before sending `FileBegin` so unreadable local
                            // files can be skipped cleanly in-stream without touching the wire!
                            type PreparedLarge = (
                                std::fs::File,
                                u32,
                                u64,
                                bool,
                                XxHash3_128,
                                Vec<(u64, XxHash3_128)>,
                            );
                            let prepared = (|| -> Result<PreparedLarge> {
                                let _initial = file.check_source(None, self.host.as_ref())?;
                                #[cfg(unix)]
                                let mode = {
                                    use std::os::unix::fs::PermissionsExt;
                                    _initial.permissions().mode()
                                };
                                #[cfg(not(unix))]
                                let mode = 0u32;

                                let (mut src, meta) =
                                    open_read_with_meta(&file.path).map_err(|e| {
                                        anyhow::anyhow!(
                                            "读取本地文件失败 {}：{e:#}",
                                            file.path.display()
                                        )
                                    })?;
                                file.check_source(Some((&src, meta)), self.host.as_ref())?;
                                crate::platform::prepare_nocache_before_io(&src);

                                let mut start_offset = 0u64;
                                let mut need_reset = skip_resume;
                                let mut hasher = XxHash3_128::new();
                                let mut checkpoints = states_ckpts[idx].clone();

                                if let Some(&(resume_off, tail_hash)) = resume_map.get(&idx)
                                    && resume_off > 0
                                    && resume_off < size
                                {
                                    let mut ok_resume = false;
                                    if let Some(expected_tail) = tail_hash {
                                        let tail_len = resume_off.min(64 * 1024);
                                        let mut tail = vec![0u8; tail_len as usize];
                                        src.seek(SeekFrom::Start(resume_off - tail_len))
                                            .map_err(|e| {
                                                anyhow::anyhow!("定位本地文件失败：{e}")
                                            })?;
                                        if src.read_exact(&mut tail).is_ok()
                                            && XxHash3_128::oneshot(&tail).to_le_bytes()
                                                == expected_tail
                                        {
                                            // Restore from nearest <= resume_off 8 MiB checkpoint (zero full re-read!)
                                            let (ckpt_off, ckpt_hasher) = checkpoints
                                                .iter()
                                                .rev()
                                                .find(|(off, _)| *off <= resume_off)
                                                .cloned()
                                                .unwrap_or((0, XxHash3_128::new()));
                                            checkpoints.retain(|(off, _)| *off <= ckpt_off);
                                            hasher = ckpt_hasher;
                                            src.seek(SeekFrom::Start(ckpt_off))
                                                .map_err(|e| {
                                                    anyhow::anyhow!("定位本地文件失败：{e}")
                                                })?;
                                            let mut rem = resume_off - ckpt_off;
                                            let mut tmp_buf = vec![0u8; 256 * 1024];
                                            while rem > 0 {
                                                progress.check()?;
                                                let take = rem.min(tmp_buf.len() as u64) as usize;
                                                src.read_exact(&mut tmp_buf[..take]).map_err(
                                                    |e| {
                                                        anyhow::anyhow!(
                                                            "重算断点校验读取本地文件失败：{e}"
                                                        )
                                                    },
                                                )?;
                                                hasher.write(&tmp_buf[..take]);
                                                rem -= take as u64;
                                            }
                                            start_offset = resume_off;
                                            ok_resume = true;
                                        }
                                    }
                                    if !ok_resume {
                                        src.seek(SeekFrom::Start(0)).map_err(|e| {
                                            anyhow::anyhow!("重置本地文件偏移失败：{e}")
                                        })?;
                                        checkpoints.clear();
                                        need_reset = true;
                                    }
                                } else {
                                    checkpoints.clear();
                                }
                                Ok((src, mode, start_offset, need_reset, hasher, checkpoints))
                            })();
                            let (mut src, mode, start_offset, mut need_reset, mut hasher, checkpoints) =
                                match prepared {
                                    Ok(v) => v,
                                    Err(_)
                                        if stopped.load(std::sync::atomic::Ordering::Acquire)
                                            || (progress.soft_stopping()
                                                && !progress.stopping()) =>
                                    {
                                        return Ok(());
                                    }
                                    Err(e)
                                        if continue_on_error && !progress.soft_stopping() =>
                                    {
                                        local_skipped.lock_ok().push((idx, format!("{e:#}")));
                                        continue;
                                    }
                                    Err(e) => return Err(e),
                                };
                            live_checkpoints.lock_ok().insert(idx, checkpoints);

                            let delta_sig = if start_offset == 0 {
                                delta_sigs.remove(&idx)
                            } else {
                                delta_sigs.remove(&idx);
                                None
                            };
                            let mut bflags = 0u8;
                            if file.target.is_some() {
                                bflags |= BEGIN_FLAG_REPLACE;
                            }
                            if delta_sig.is_some() {
                                bflags |= BEGIN_FLAG_DELTA;
                            }
                            if need_reset {
                                bflags |= BEGIN_FLAG_RESET_OFFSET;
                            }

                            let begin_payload = encode_file_begin(&FileBeginRecord {
                                op_id: file.op_id,
                                dir_id,
                                name: name.to_owned(),
                                size,
                                mtime_sec: file.source.mtime_sec,
                                mtime_nsec: file.source.mtime_nsec,
                                mode,
                                file_id: file.source.file_id,
                                flags: bflags,
                                resume_offset: start_offset,
                                transfer_token: token.clone(),
                            });
                            if tx
                                .send(LargeTxItem::Begin(idx, begin_payload, need_reset))
                                .is_err()
                            {
                                break;
                            }

                            let body_res: Result<Option<(u64, [u8; 16])>> = (|| {

                            let (total_size, xxh3_128) = if let Some(sig) = delta_sig {
                                let use_lz4 = !lz4::is_precompressed_name(&file.rel);
                                let (total, hash, _) = fs_ops::build_delta_ops_with_checkpoints(
                                    &mut src,
                                    size,
                                    &sig,
                                    progress.cancel_flag(),
                                    CHECKPOINT_STRIDE,
                                    |off, h| {
                                        let snap = (off, h.clone());
                                        let mut guard = live_checkpoints.lock_ok();
                                        let list = guard.entry(idx).or_default();
                                        list.push(snap);
                                        let cutoff = off.saturating_sub(ckpt_keep_window);
                                        if list.len() > 8 && cutoff > 0 {
                                            list.retain(|(o, _)| *o >= cutoff);
                                        }
                                    },
                                    |ops| {
                                        if stopped.load(std::sync::atomic::Ordering::Acquire)
                                            || remote_failed_prod.load(Relaxed)
                                            || (progress.soft_stopping() && !progress.stopping())
                                        {
                                            bail!("联机数据流已停止");
                                        }
                                        let encoded = encode_delta_ops(&ops);
                                        let space = read_buf_pool.prefetch_until(
                                            encoded.len() + 4,
                                            stopped,
                                            || progress.stopping(),
                                        )?;
                                        let mut payload = Vec::with_capacity(4 + encoded.len());
                                        payload.extend_from_slice(&file.op_id.to_le_bytes());
                                        payload.extend_from_slice(&encoded);
                                        let logical: u64 = ops
                                            .iter()
                                            .map(|op| match op {
                                                DeltaOp::CopyOld { len, .. } => *len as u64,
                                                DeltaOp::Literal(d) => d.len() as u64,
                                            })
                                            .sum();
                                        tx.send(LargeTxItem::Delta(
                                            space, payload, use_lz4, idx, logical,
                                        ))
                                        .map_err(|_| anyhow::anyhow!("差分发送通道已关闭"))?;
                                        Ok(())
                                    },
                                )
                                .map_err(|e| anyhow::anyhow!("生成本地差分补丁失败：{e:#}"))?;
                                (total, hash)
                            } else {
                                let allow_lz4 = !lz4::is_precompressed_name(&file.rel);
                                let mut lz4_skip_left = 0u32;
                                let mut lz4_miss_streak = 0u32;
                                let mut remaining = size.saturating_sub(start_offset);
                                let mut total = start_offset;
                                let chunk_cap = size.clamp(1, lane_chunk_cap as u64) as usize;
                                let mut next_ckpt =
                                    ((start_offset / CHECKPOINT_STRIDE) + 1) * CHECKPOINT_STRIDE;

                                while remaining > 0 {
                                    if stopped.load(std::sync::atomic::Ordering::Acquire)
                                        || remote_failed_prod.load(Relaxed)
                                        || (progress.soft_stopping() && !progress.stopping())
                                    {
                                        return Ok(None);
                                    }
                                    progress.check()?;
                                    let want = remaining.min(chunk_cap as u64) as usize;
                                    let space = match read_buf_pool.prefetch_until(
                                        want + FILE_CHUNK_HDR_LEN,
                                        stopped,
                                        || progress.stopping(),
                                    ) {
                                        Ok(sp) => sp,
                                        Err(_)
                                            if stopped.load(
                                                std::sync::atomic::Ordering::Acquire,
                                            ) =>
                                        {
                                            return Ok(None);
                                        }
                                        Err(e) => return Err(e),
                                    };
                                    let need_len = FILE_CHUNK_HDR_LEN + want;
                                    let mut payload = chunk_pool_rx.try_recv().unwrap_or_default();
                                    if payload.len() < need_len {
                                        payload.resize(need_len, 0);
                                    } else {
                                        payload.truncate(need_len);
                                    }
                                    payload[0..4].copy_from_slice(&file.op_id.to_le_bytes());
                                    payload[4..12].copy_from_slice(&total.to_le_bytes());
                                    let start = FILE_CHUNK_HDR_LEN;
                                    let mut filled = 0usize;
                                    while filled < want {
                                        let n = src
                                            .read(&mut payload[start + filled..start + want])
                                            .map_err(|e| anyhow::anyhow!("读取本地文件失败：{e}"))?;
                                        if n == 0 {
                                            break;
                                        }
                                        filled += n;
                                    }
                                    ensure!(filled > 0, "源文件提前结束：{}", file.path.display());
                                    payload.truncate(start + filled);
                                    let data_slice = &payload[start..];
                                    hasher.write(data_slice);
                                    total += filled as u64;
                                    remaining -= filled as u64;

                                    if total >= next_ckpt {
                                        let snap = (total, hasher.clone());
                                        let mut guard = live_checkpoints.lock_ok();
                                        let list = guard.entry(idx).or_default();
                                        list.push(snap);
                                        let cutoff = total.saturating_sub(ckpt_keep_window);
                                        if list.len() > 8 && cutoff > 0 {
                                            list.retain(|(off, _)| *off >= cutoff);
                                        }
                                        next_ckpt = ((total / CHECKPOINT_STRIDE) + 1) * CHECKPOINT_STRIDE;
                                    }

                                    let cflags = if need_reset {
                                        need_reset = false;
                                        FLAG_RESET_OFFSET
                                    } else {
                                        0
                                    };
                                    let credit_cost = payload.len();
                                    // Compress ONCE on the producer thread (in parallel with TLS AES-GCM!)
                                    // instead of sampling 64 KiB + re-compressing on the writer thread.
                                    let (data, preframed) = if !allow_lz4 {
                                        (payload, false)
                                    } else if lz4_skip_left > 0 {
                                        lz4_skip_left -= 1;
                                        (payload, false)
                                    } else if let Some(wire) = try_build_lz4_frame(
                                        MsgType::FileChunk,
                                        cflags,
                                        sid,
                                        &payload,
                                    )? {
                                        lz4_miss_streak = 0;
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
                                    if tx
                                        .send(LargeTxItem::Chunk {
                                            _space: space,
                                            data,
                                            preframed,
                                            credit_cost,
                                            flags: cflags,
                                            idx,
                                            n: filled as u64,
                                        })
                                        .is_err()
                                    {
                                        return Ok(None);
                                    }
                                }
                                (total, hasher.finish_128().to_le_bytes())
                            };

                            crate::platform::drop_page_cache(&src);
                            drop(src);
                            if progress.soft_stopping() && !progress.stopping() {
                                return Ok(None);
                            }
                            progress.check()?;
                            ensure!(total_size == size, "上传期间文件大小改变");
                            check_expectation_digest(&file.source, xxh3_128)?;
                            file.check_source(None, self.host.as_ref())?;
                            Ok(Some((total_size, xxh3_128)))
                            })();
                            let (total_size, xxh3_128) = match body_res {
                                Ok(Some(v)) => v,
                                Ok(None) => return Ok(()),
                                Err(_)
                                    if stopped.load(std::sync::atomic::Ordering::Acquire)
                                        || remote_failed_prod.load(Relaxed)
                                        || (progress.soft_stopping() && !progress.stopping()) =>
                                {
                                    return Ok(());
                                }
                                Err(e) if continue_on_error && !progress.soft_stopping() => {
                                    *local_mid_err.lock_ok() = Some((idx, format!("{e:#}")));
                                    return Ok(());
                                }
                                Err(e) => return Err(e),
                            };
                            computed_digests.lock_ok().insert(idx, xxh3_128);

                            let commit_payload = encode_file_commit(&FileCommitRecord {
                                op_id: file.op_id,
                                total_size,
                                xxh3_128,
                            });
                            if tx.send(LargeTxItem::Commit(commit_payload)).is_err() {
                                break;
                            }
                            // Zero wait! Immediately loop to start reading & sending the NEXT large file!
                        }
                        Ok(())
                    })();
                    if let Err(e) = prod_res {
                        if stopped.load(std::sync::atomic::Ordering::Acquire)
                            || (progress.soft_stopping() && !progress.stopping())
                        {
                            return Ok(());
                        }
                        *producer_err.lock_ok() = Some(e);
                        producer_failed.store(true, std::sync::atomic::Ordering::Release);
                        // Return Ok(()) so TX emits clean FileInline(FLAG_EOS) and drains
                        // FileReceipts for all already-committed files before surfacing `producer_err`!
                        return Ok(());
                    }
                    Ok(())
                },
                |rx| {
                    let (rx_done_tx, rx_done_rx) = crossbeam_channel::bounded::<()>(1);
                    stream::duplex(
                        &mut lane,
                        |mut input, _| {
                            let _rx_done = rx_done_tx;
                            let mut received_count = 0usize;
                            loop {
                                let frame = read_frame(&mut input)?;
                                frame.check_error()?;
                                ensure!(frame.stream_id == sid, "大文件传输确认编号不匹配");
                                match frame.msg_type {
                                    MsgType::CreditGrant => {
                                        let g = decode_credit_grant(&frame.payload)?;
                                        credits_rx.grant(
                                            g.bytes_delta as usize,
                                            g.window_ceiling as usize,
                                        )?;
                                    }
                                    MsgType::FileReceipt => {
                                        if frame.is_eos() {
                                            let expected_commits = committed_count_rx
                                                .load(std::sync::atomic::Ordering::Acquire);
                                            ensure!(
                                                frame.payload.is_empty()
                                                    && (received_count == active_indices.len()
                                                        || ((continue_on_error
                                                            || progress.soft_stopping()
                                                            || remote_failed_rx.load(Relaxed)
                                                            || producer_failed_rx.load(
                                                                std::sync::atomic::Ordering::Acquire,
                                                            ))
                                                            && received_count == expected_commits)),
                                                "大文件流缺少提交确认"
                                            );
                                            credits_rx.close();
                                            break;
                                        }
                                        let outcome = decode_file_ack(&frame.payload)?;
                                        let &idx = op_to_idx
                                            .get(&outcome.op_id)
                                            .context("未知的大文件确认编号")?;
                                        if !outcome.ok
                                            && (!continue_on_error
                                                || crate::platform::fatal_error_prefix(
                                                    &outcome.error,
                                                )
                                                .is_some())
                                        {
                                            remote_failed_rx.store(true, Relaxed);
                                        }
                                        received_count += 1;
                                        received_outcomes.lock_ok().push((idx, outcome));
                                    }
                                    other => bail!("大文件上传流收到意外响应：{other:?}"),
                                }
                            }
                            Ok(())
                        },
                        |output, stopped| {
                            let mut output = BufWriter::with_capacity(256 * 1024, output);
                            let open_frame = Frame::json(MsgType::TransferOpen, sid, &open_req)?;
                            queue_payload(
                                &mut output,
                                open_frame.msg_type,
                                open_frame.flags,
                                sid,
                                &open_frame.payload,
                                true,
                            )?;
                            let mut positions: HashMap<usize, u64> = active_indices
                                .iter()
                                .map(|&i| {
                                    let start = resume_map.get(&i).map_or(0, |r| r.0);
                                    (i, start)
                                })
                                .collect();

                            let mut report_progress = |idx: usize, delta: u64, reset: bool| {
                                let pos = positions.entry(idx).or_insert(0);
                                if reset {
                                    *pos = 0;
                                    return;
                                }
                                *pos += delta;
                                let prev = live_counted[idx].load(Relaxed);
                                if *pos > prev {
                                    let add = *pos - prev;
                                    progress.add_bytes(add);
                                    live_counted[idx].store(*pos, Relaxed);
                                }
                            };

                            let mut active_track = None;
                            let mut last_tx = Instant::now();
                            let maybe_hb = |output: &mut BufWriter<&mut dyn Write>,
                                            last_tx: &mut Instant|
                             -> Result<()> {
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
                                if stopped.load(Relaxed) {
                                    break;
                                }
                                if progress.stopping() {
                                    bail!("操作已取消");
                                }
                                if progress.soft_stopping() || remote_failed_tx.load(Relaxed) {
                                    break;
                                }
                                let wait = if !output.buffer().is_empty() {
                                    Duration::from_millis(1)
                                } else {
                                    Duration::from_millis(50)
                                };
                                let item = match rx.recv_timeout(wait) {
                                    Ok(item) => item,
                                    Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                                        if !output.buffer().is_empty() {
                                            output.flush()?;
                                        }
                                        maybe_hb(&mut output, &mut last_tx)?;
                                        continue;
                                    }
                                    Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
                                };
                                if let Some(bytes) = reservation.grow() {
                                    read_buf_pool.resize(bytes);
                                    credits_tx.grow_local(bytes);
                                }
                                match item {
                                    LargeTxItem::Begin(idx, payload, reset_pos) => {
                                        if reset_pos {
                                            report_progress(idx, 0, true);
                                        }
                                        let f = files[idx].0;
                                        active_track = Some(progress.track_copy(
                                            f.path.clone(),
                                            std::path::Path::new(root_path).join(&f.rel),
                                        ));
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
                                    LargeTxItem::Chunk {
                                        _space,
                                        data,
                                        preframed,
                                        credit_cost,
                                        flags,
                                        idx,
                                        n,
                                    } => {
                                        while !credits_tx.try_acquire(credit_cost) {
                                            output.flush()?;
                                            if credits_tx.acquire_timeout(
                                                credit_cost,
                                                Duration::from_secs(12),
                                                stopped,
                                                || progress.stopping(),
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
                                                flags,
                                                sid,
                                                &data,
                                                false,
                                            )?;
                                            if data.capacity() >= 256 * 1024
                                                && data.len() >= 256 * 1024
                                            {
                                                let _ = chunk_pool_tx.try_send(data);
                                            }
                                        }
                                        last_tx = Instant::now();
                                        self.bytes_sent.fetch_add(n, Relaxed);
                                        report_progress(idx, n, false);
                                    }
                                    LargeTxItem::Delta(_space, payload, compress, idx, logical) => {
                                        while !credits_tx.try_acquire(payload.len()) {
                                            output.flush()?;
                                            if credits_tx.acquire_timeout(
                                                payload.len(),
                                                Duration::from_secs(12),
                                                stopped,
                                                || progress.stopping(),
                                            )? {
                                                break;
                                            }
                                            maybe_hb(&mut output, &mut last_tx)?;
                                        }
                                        let wire_len = payload.len().saturating_sub(4) as u64;
                                        queue_payload(
                                            &mut output,
                                            MsgType::DeltaPatchFrame,
                                            0,
                                            sid,
                                            &payload,
                                            compress,
                                        )?;
                                        last_tx = Instant::now();
                                        self.bytes_sent.fetch_add(wire_len, Relaxed);
                                        report_progress(idx, logical, false);
                                    }
                                    LargeTxItem::Commit(payload) => {
                                        committed_count_tx
                                            .fetch_add(1, std::sync::atomic::Ordering::Release);
                                        queue_payload(
                                            &mut output,
                                            MsgType::FileCommit,
                                            0,
                                            sid,
                                            &payload,
                                            false,
                                        )?;
                                        output.flush()?;
                                        last_tx = Instant::now();
                                    }
                                }
                            }
                            drop(active_track);
                            if progress.stopping() {
                                bail!("操作已取消");
                            }
                            if !stopped.load(Relaxed) {
                                write_payload(
                                    &mut output,
                                    MsgType::FileInline,
                                    FLAG_EOS,
                                    sid,
                                    &[],
                                    false,
                                )?;
                                loop {
                                    if stopped.load(Relaxed) {
                                        break;
                                    }
                                    if progress.stopping() {
                                        bail!("操作已取消");
                                    }
                                    match rx_done_rx.recv_timeout(Duration::from_millis(50)) {
                                        Ok(())
                                        | Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                                            break;
                                        }
                                        Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                                            continue;
                                        }
                                    }
                                }
                            }
                            Ok(())
                        },
                    )
                },
            );

            credits.close();

            // Persist checkpoints, digests, and confirmed progress even on partial failure
            for (idx, cnt) in live_counted.iter().enumerate() {
                states[idx].counted = cnt.load(Relaxed);
            }
            for (idx, digest) in computed_digests
                .into_inner()
                .unwrap_or_else(|e| e.into_inner())
            {
                states[idx].digest = Some(digest);
            }
            for (idx, ckpts) in live_checkpoints
                .into_inner()
                .unwrap_or_else(|e| e.into_inner())
            {
                states[idx].checkpoints = ckpts;
            }
            let mut saw_remote_err = false;
            let mut saw_fatal_remote_err = false;
            for (idx, outcome) in received_outcomes
                .into_inner()
                .unwrap_or_else(|e| e.into_inner())
            {
                states[idx].done = true;
                states[idx].checkpoints.clear();
                if !outcome.ok {
                    saw_remote_err = true;
                    if crate::platform::fatal_error_prefix(&outcome.error).is_some() {
                        saw_fatal_remote_err = true;
                    }
                    if states[idx].counted > 0 {
                        progress.sub_bytes(states[idx].counted);
                        states[idx].counted = 0;
                    }
                }
                let digest = states[idx].digest.unwrap_or([0; 16]);
                on_done(idx, outcome, digest);
            }
            for (idx, err) in local_skipped
                .into_inner()
                .unwrap_or_else(|e| e.into_inner())
            {
                if !states[idx].done {
                    states[idx].done = true;
                    states[idx].checkpoints.clear();
                    if states[idx].counted > 0 {
                        progress.sub_bytes(states[idx].counted);
                        states[idx].counted = 0;
                    }
                    on_done(
                        idx,
                        BatchOpOutcome {
                            archive: None,
                            op_id: files[idx].0.op_id,
                            ok: false,
                            skipped: true,
                            error: err,
                            published_mtime_sec: 0,
                            published_mtime_nsec: 0,
                            published_file_id: 0,
                        },
                        [0; 16],
                    );
                }
            }
            if let Some((idx, err)) = local_mid_err
                .into_inner()
                .unwrap_or_else(|e| e.into_inner())
            {
                if !states[idx].done {
                    states[idx].done = true;
                    states[idx].checkpoints.clear();
                    if states[idx].counted > 0 {
                        progress.sub_bytes(states[idx].counted);
                        states[idx].counted = 0;
                    }
                    on_done(
                        idx,
                        BatchOpOutcome {
                            archive: None,
                            op_id: files[idx].0.op_id,
                            ok: false,
                            skipped: true,
                            error: err,
                            published_mtime_sec: 0,
                            published_mtime_nsec: 0,
                            published_file_id: 0,
                        },
                        [0; 16],
                    );
                }
                continue_next_round = states.iter().any(|s| !s.done);
            }

            if let Some(local_err) = producer_err
                .into_inner()
                .unwrap_or_else(|e| e.into_inner())
            {
                if let Some(io_err) = local_err.downcast_ref::<std::io::Error>() {
                    return Err(anyhow::Error::new(crate::platform::LocalIoError::new(
                        "读取本地源文件失败",
                        crate::platform::clone_io_error(io_err),
                    )));
                }
                return Err(local_err);
            }
            if let Err(err) = pipe_res {
                let msg = format!("{err:#}");
                if msg.contains("ERR_RESUME_EXPIRED") && resume_reset_attempts < 2 {
                    resume_reset_attempts += 1;
                    force_reset_resume = true;
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::ConnectionReset,
                        msg,
                    )
                    .into());
                }
                return Err(err);
            }
            if write_payload(&mut lane, MsgType::StreamRelease, 0, sid, &[], false).is_ok() {
                self.checkin_data_lane(lane);
            }
            if saw_fatal_remote_err || (saw_remote_err && !continue_on_error) {
                continue_next_round = false;
                return Ok(());
            }
            progress.check()
        })?;
                if continue_next_round && !progress.soft_stopping() {
                    sid = self.next_id();
                    is_retry = false;
                    continue;
                }
                break;
            }
            Ok(())
        })();

        self.dir_cache.lock_ok().clear();
        // Revert counted progress bytes for any file that did not complete, whether due to a
        // transport/local error OR an early mid-pipeline abort after a remote FileReceipt error.
        for st in &states {
            if !st.done && st.counted > 0 {
                progress.sub_bytes(st.counted);
            }
        }
        run_res
    }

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
        progress: &dyn TransferProgress,
    ) -> Result<(BatchOpOutcome, [u8; 16])> {
        let mut out = None;
        let single = [(file, transfer_token.to_owned())];
        let res = self.put_large_files_pipelined(
            root_path,
            &single,
            deletion,
            version_folder,
            version_style,
            timestamp_tag,
            retain,
            lanes,
            verify,
            progress,
            &mut |_, outcome, digest| {
                out = Some((outcome, digest));
            },
        );
        let (outcome, digest) = match (res, out) {
            (Ok(()), Some(v)) => v,
            (Err(e), _) => return Err(e),
            (Ok(()), None) => bail!("未收到大文件提交确认"),
        };
        Ok((outcome, digest))
    }

    fn fetch_delta_signatures_on_lane(
        &self,
        lane: &mut PeerStream,
        root_path: &str,
        rel_path: &str,
        progress: &dyn TransferProgress,
    ) -> Result<Option<DeltaSigResp>> {
        progress.check()?;
        let sid = self.next_id();
        let timeout = Duration::from_secs(180);
        let res = (|| -> Result<Option<DeltaSigResp>> {
            write_frame(
                lane,
                &Frame::json(
                    MsgType::DeltaSigReq,
                    sid,
                    &DeltaSigReq {
                        root_path: root_path.to_owned(),
                        rel_path: rel_path.to_owned(),
                        block_size: 0,
                    },
                )?,
                false,
            )?;
            let started = Instant::now();
            let resp = loop {
                progress.check()?;
                if let Some(frame) = read_frame_poll(lane, Duration::from_millis(100), timeout)? {
                    break frame;
                }
                if started.elapsed() >= timeout {
                    return Err(std::io::Error::from(std::io::ErrorKind::TimedOut).into());
                }
            };
            if resp.is_error() {
                if resp.msg_type == MsgType::DataAuthAck {
                    resp.check_error()?;
                }
                return Ok(None);
            }
            ensure!(
                resp.msg_type == MsgType::DeltaSigResp && resp.stream_id == sid,
                "差分签名收到意外帧"
            );
            Ok(Some(decode_delta_sig(&resp.payload)?))
        })();
        let _ = lane.set_read_timeout(Some(Duration::from_secs(60)));
        res
    }

    // --- v2 High-Throughput Small-File Streaming Download (Full-Duplex + Async Credits) ---

    pub fn stream_get_small_files(
        &self,
        root_path: &str,
        files: &[(u32, String, u64, u64)],
        lanes: BatchLanes,
        progress: &dyn TransferProgress,
        on_ready: &(dyn Fn(IncomingFiles) -> Result<()> + Sync),
    ) -> Result<()> {
        self.stream_get_small_files_inner(root_path, files, lanes, progress, None, on_ready)
    }

    /// Resilient variant of `stream_get_small_files`: remote per-file read errors are delivered to
    /// `on_item_error(op_id, error)` without aborting remaining files on the lane.
    pub fn stream_get_small_files_resilient(
        &self,
        root_path: &str,
        files: &[(u32, String, u64, u64)],
        lanes: BatchLanes,
        progress: &dyn TransferProgress,
        on_item_error: &(dyn Fn(u32, String) + Sync),
        on_ready: &(dyn Fn(IncomingFiles) -> Result<()> + Sync),
    ) -> Result<()> {
        self.stream_get_small_files_inner(
            root_path,
            files,
            lanes,
            progress,
            Some(on_item_error),
            on_ready,
        )
    }

    fn stream_get_small_files_inner(
        &self,
        root_path: &str,
        files: &[(u32, String, u64, u64)],
        lanes: BatchLanes,
        progress: &dyn TransferProgress,
        on_item_error: Option<&(dyn Fn(u32, String) + Sync)>,
        on_ready: &(dyn Fn(IncomingFiles) -> Result<()> + Sync),
    ) -> Result<()> {
        let continue_on_error = on_item_error.is_some();
        if files.is_empty() {
            return Ok(());
        }
        for_data_lanes(
            files,
            BatchLanes {
                limit: self.lane_limit(lanes.limit),
                ..lanes
            },
            progress,
            |f| f.2,
            |f| f.1.len(),
            |slice, count, progress| -> Result<()> {
                let mut reservation = self.budget.reserve_scoped(
                    self.budget_scope,
                    count,
                    self.peer_max_buffer_bytes,
                    progress,
                )?;
                let mut dir_index = HashMap::new();
                let mut dirs: Vec<String> = vec![String::new()];
                dir_index.insert("", 0u32);
                let mut items = Vec::with_capacity(slice.len());
                for (op_id, rel, expected_size, expected_file_id) in slice {
                    let (dir_str, name) = rel.rsplit_once('/').unwrap_or(("", rel.as_str()));
                    let dir_id = *dir_index.entry(dir_str).or_insert_with(|| {
                        dirs.push(dir_str.to_owned());
                        (dirs.len() - 1) as u32
                    });
                    items.push(FetchItem {
                        op_id: *op_id,
                        dir_id,
                        name: name.to_owned(),
                        offset: 0,
                        expected_file_id: *expected_file_id,
                        source: DownloadSource::Size(*expected_size),
                    });
                }

                let buffer = stream::Buffer::new(reservation.bytes);
                stream::pipe(
                    |tx, stopped| {
                        let mut received = 0usize;
                        self.retry_lane(progress, || {
                            ensure!(!stopped.load(Relaxed), "联机数据流已停止");
                            if received == items.len() {
                                return Ok(());
                            }
                            let mut lane = self.checkout_data_lane()?;
                            let sid = self.next_id();
                            let init = FetchOpenReq {
                                window_bytes: reservation.bytes as u32,
                                root_path: root_path.to_owned(),
                                dirs: dirs.clone(),
                                files: items[received..].to_vec(),
                                allow_lz4: true,
                                continue_on_error,
                            };
                            let (credit_tx, credit_rx) =
                                crossbeam_channel::unbounded::<CreditSignal>();
                            let res = stream::duplex(
                                &mut lane,
                                |mut input, rx_stop| {
                                    let mut guard = CreditWriterGuard {
                                        tx: credit_tx,
                                        armed: true,
                                    };
                                    loop {
                                        ensure!(!stopped.load(Relaxed), "联机数据流已停止");
                                        let frame = read_frame(&mut input)?;
                                        frame.check_error()?;
                                        ensure!(frame.stream_id == sid, "小文件下载流编号不匹配");
                                        if frame.msg_type == MsgType::CreditGrant {
                                            continue; // Server-to-client keepalive heartbeat
                                        }
                                        if frame.msg_type == MsgType::FileReceipt
                                            && continue_on_error
                                        {
                                            let outcome = decode_file_ack(&frame.payload)?;
                                            let item =
                                                items.get(received).context("下载流文件过多")?;
                                            ensure!(
                                                outcome.op_id == item.op_id,
                                                "下载错误确认编号不匹配"
                                            );
                                            received += 1;
                                            let is_fatal =
                                                crate::platform::fatal_error_prefix(&outcome.error)
                                                    .is_some();
                                            if let Some(cb) = on_item_error {
                                                cb(outcome.op_id, outcome.error.clone());
                                            }
                                            if is_fatal {
                                                bail!("远程小文件下载失败：{}", outcome.error);
                                            }
                                            continue;
                                        }
                                        ensure!(
                                            frame.msg_type == MsgType::FileInline,
                                            "小文件下载流收到意外帧"
                                        );
                                        if frame.is_eos() {
                                            ensure!(
                                                frame.payload.is_empty() && received == items.len(),
                                                "下载流缺少文件"
                                            );
                                            // Signal writer to send CreditGrant(FLAG_EOS) and exit
                                            guard.armed = false;
                                            let _ = guard.tx.send(CreditSignal::Eos);
                                            break;
                                        }
                                        let payload_len = frame.payload.len();
                                        let space =
                                            buffer.reserve_until(payload_len, rx_stop, || {
                                                progress.soft_stopping() || stopped.load(Relaxed)
                                            })?;
                                        let file = decode_stream_file(frame.payload)?;
                                        let item = items.get(received).context("下载流文件过多")?;
                                        ensure!(
                                            file.op_id == item.op_id
                                                && file.name == item.name
                                                && file.dir_id == item.dir_id
                                                && file.data().len() as u64 == item.source.size(),
                                            "下载文件与请求不符"
                                        );
                                        received += 1;
                                        self.bytes_recv
                                            .fetch_add(file.data().len() as u64, Relaxed);
                                        let cspace = CreditSpace {
                                            _space: space,
                                            bytes: payload_len,
                                            credit_tx: Some(guard.tx.clone()),
                                        };
                                        tx.send((cspace, file))
                                            .map_err(|_| anyhow::anyhow!("小文件写入队列已关闭"))?;
                                    }
                                    Ok(())
                                },
                                |output, tx_stop| {
                                    let mut output = BufWriter::with_capacity(16 * 1024, output);
                                    let open = Frame::json(MsgType::FetchOpen, sid, &init)?;
                                    write_frame(&mut output, &open, true)?;
                                    let mut pending_credit = 0usize;
                                    let mut last_tx = Instant::now();
                                    let credit_coalesce =
                                        (reservation.bytes / 8).clamp(256 * 1024, 4 * 1024 * 1024);
                                    loop {
                                        if tx_stop.load(Relaxed) {
                                            break;
                                        }
                                        if stopped.load(Relaxed) {
                                            bail!("联机数据流已停止");
                                        }
                                        if progress.soft_stopping() {
                                            bail!("操作已取消");
                                        }
                                        let wait = Duration::from_millis(if pending_credit > 0 {
                                            15
                                        } else {
                                            50
                                        });
                                        let sig = match credit_rx.recv_timeout(wait) {
                                            Ok(sig) => sig,
                                            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                                                if pending_credit > 0
                                                    || last_tx.elapsed() >= Duration::from_secs(12)
                                                {
                                                    let grant =
                                                        encode_credit_grant(CreditGrantRecord {
                                                            bytes_delta: pending_credit
                                                                .min(u32::MAX as usize)
                                                                as u32,
                                                            window_ceiling: 0,
                                                        });
                                                    pending_credit = 0;
                                                    write_payload(
                                                        &mut output,
                                                        MsgType::CreditGrant,
                                                        0,
                                                        sid,
                                                        &grant,
                                                        false,
                                                    )?;
                                                    last_tx = Instant::now();
                                                }
                                                continue;
                                            }
                                            Err(
                                                crossbeam_channel::RecvTimeoutError::Disconnected,
                                            ) => break,
                                        };
                                        match sig {
                                            CreditSignal::Abort => break,
                                            CreditSignal::Eos => {
                                                write_payload(
                                                    &mut output,
                                                    MsgType::CreditGrant,
                                                    FLAG_EOS,
                                                    sid,
                                                    &[],
                                                    false,
                                                )?;
                                                return Ok(());
                                            }
                                            CreditSignal::Add(delta) => {
                                                pending_credit =
                                                    pending_credit.saturating_add(delta);
                                                let new_ceiling = reservation.grow().unwrap_or(0);
                                                if new_ceiling != 0 {
                                                    buffer.resize(new_ceiling);
                                                }
                                                if pending_credit >= credit_coalesce
                                                    || new_ceiling != 0
                                                {
                                                    let grant =
                                                        encode_credit_grant(CreditGrantRecord {
                                                            bytes_delta: pending_credit
                                                                .min(u32::MAX as usize)
                                                                as u32,
                                                            window_ceiling: new_ceiling as u32,
                                                        });
                                                    pending_credit = 0;
                                                    write_payload(
                                                        &mut output,
                                                        MsgType::CreditGrant,
                                                        0,
                                                        sid,
                                                        &grant,
                                                        false,
                                                    )?;
                                                    last_tx = Instant::now();
                                                }
                                            }
                                        }
                                    }
                                    Ok(())
                                },
                            );
                            res?;
                            self.checkin_data_lane(lane);
                            Ok(())
                        })
                    },
                    on_ready,
                )
            },
        )
    }

    // --- v2 High-Throughput Large-File Download (Full-Duplex Overlapped Recv + Disk Write) ---

    pub fn get_file_to_writer(
        &self,
        root_path: &str,
        rel_path: &str,
        dst: &mut impl Write,
        source: DownloadSource,
        lanes: usize,
        progress: &dyn TransferProgress,
    ) -> Result<([u8; 16], DownloadedFileMeta)> {
        let expected_size = source.size();
        let (dir_str, name) = rel_path.rsplit_once('/').unwrap_or(("", rel_path));
        let dirs = if dir_str.is_empty() {
            vec![String::new()]
        } else {
            vec![String::new(), dir_str.to_owned()]
        };
        let dir_id = if dir_str.is_empty() { 0 } else { 1 };

        let mut hasher = XxHash3_128::new();
        let mut total = 0u64;
        let run_dl = (|| -> Result<([u8; 16], DownloadedFileMeta)> {
            let mut reservation = self.budget.reserve_scoped(
                self.budget_scope,
                lanes,
                self.peer_max_buffer_bytes,
                progress,
            )?;
            let buffer = stream::Buffer::new(reservation.bytes);
            let mut original: Option<DownloadedFileMeta> = None;
            let mut server_digest: Option<[u8; 16]> = None;
            let mut resumed = false;

            while total < expected_size || original.is_none() {
                enum RecvPiece {
                    Meta(DownloadedFileMeta),
                    Data(CreditSpace, Vec<u8>, usize),
                    Commit([u8; 16]),
                }

                let before_total = total;
                let had_meta = original.is_some();
                let mut attempt_lane_ok = false;
                let mut completed_stream = false;

                let attempt_res = self.retry_lane(progress, || {
                    let mut lane = self.checkout_data_lane()?;
                    let sid = self.next_id();
                    let init = FetchOpenReq {
                        window_bytes: reservation.bytes as u32,
                        root_path: root_path.to_owned(),
                        dirs: dirs.clone(),
                        files: vec![FetchItem {
                            op_id: 0,
                            dir_id,
                            name: name.to_owned(),
                            offset: total,
                            expected_file_id: 0,
                            source: source.clone(),
                        }],
                        allow_lz4: true,
                        continue_on_error: false,
                    };
                    let (credit_tx, credit_rx) = crossbeam_channel::unbounded::<CreditSignal>();
                    let (piece_tx, piece_rx) = crossbeam_channel::unbounded::<RecvPiece>();
                    let (chunk_pool_tx, chunk_pool_rx) = crossbeam_channel::bounded::<Vec<u8>>(16);
                    let cancel_sock = lane.try_clone_socket().ok();
                    let start_offset = total;

                    let net_and_write = std::thread::scope(|scope| {
                        // Concurrent Network Duplex Thread: receives chunks & grants credits asynchronously
                        let net_handle = std::thread::Builder::new()
                            .name("peer-v2-get-net".into())
                            .spawn_scoped(scope, || -> Result<()> {
                                stream::duplex(
                                    &mut lane,
                                    |mut input, rx_stop| {
                                        let mut guard = CreditWriterGuard {
                                            tx: credit_tx,
                                            armed: true,
                                        };
                                        let piece_tx = piece_tx;
                                        let mut expected_chunk_off = start_offset;
                                        loop {
                                            let frame = read_frame_with_pool(&mut input, |len| {
                                                (len >= 64 * 1024)
                                                    .then(|| chunk_pool_rx.try_recv().ok())
                                                    .flatten()
                                            })?;
                                            frame.check_error()?;
                                            ensure!(frame.stream_id == sid, "下载文件流编号不匹配");
                                            match frame.msg_type {
                                                MsgType::CreditGrant => continue, // Server-to-client keepalive heartbeat
                                                MsgType::FileInline => {
                                                    if frame.is_eos() {
                                                        ensure!(
                                                            frame.payload.is_empty()
                                                                && expected_chunk_off
                                                                    == expected_size,
                                                            "下载文件流提前结束"
                                                        );
                                                        guard.armed = false;
                                                        let _ = guard.tx.send(CreditSignal::Eos);
                                                        break;
                                                    }
                                                    let len = frame.payload.len();
                                                    let space = buffer.reserve_until(
                                                        len,
                                                        rx_stop,
                                                        || progress.soft_stopping(),
                                                    )?;
                                                    let f = decode_stream_file(frame.payload)?;
                                                    let f_len = f.data().len() as u64;
                                                    ensure!(
                                                        start_offset == 0
                                                            && expected_chunk_off == 0
                                                            && f_len == expected_size,
                                                        "内联下载文件大小与预览不一致"
                                                    );
                                                    expected_chunk_off = f_len;
                                                    let meta = DownloadedFileMeta {
                                                        file_id: 0,
                                                        size: f_len,
                                                        mtime_sec: f.mtime_sec,
                                                        mtime_nsec: f.mtime_nsec,
                                                        mode: f.mode,
                                                    };
                                                    let digest = f.xxh3_128;
                                                    let (data, data_start) = f.into_parts();
                                                    let cspace = CreditSpace {
                                                        _space: space,
                                                        bytes: len,
                                                        credit_tx: Some(guard.tx.clone()),
                                                    };
                                                    if piece_tx.send(RecvPiece::Meta(meta)).is_err()
                                                        || piece_tx
                                                            .send(RecvPiece::Data(
                                                                cspace, data, data_start,
                                                            ))
                                                            .is_err()
                                                        || piece_tx
                                                            .send(RecvPiece::Commit(digest))
                                                            .is_err()
                                                    {
                                                        bail!("本地下载写入已停止");
                                                    }
                                                }
                                                MsgType::FileBegin => {
                                                    let b = decode_file_begin(&frame.payload)?;
                                                    ensure!(
                                                        b.size == expected_size,
                                                        "远程文件大小与预览不一致"
                                                    );
                                                    let meta = DownloadedFileMeta {
                                                        file_id: b.file_id,
                                                        size: b.size,
                                                        mtime_sec: b.mtime_sec,
                                                        mtime_nsec: b.mtime_nsec,
                                                        mode: b.mode,
                                                    };
                                                    if piece_tx.send(RecvPiece::Meta(meta)).is_err()
                                                    {
                                                        bail!("本地下载写入已停止");
                                                    }
                                                }
                                                MsgType::FileChunk => {
                                                    let len = frame.payload.len();
                                                    let space = buffer.reserve_until(
                                                        len,
                                                        rx_stop,
                                                        || progress.soft_stopping(),
                                                    )?;
                                                    let (chunk_op_id, chunk_off, chunk_data) =
                                                        decode_file_chunk(&frame.payload)?;
                                                    ensure!(
                                                        chunk_op_id == 0
                                                            && chunk_off == expected_chunk_off,
                                                        "下载块偏移或编号不连续"
                                                    );
                                                    expected_chunk_off = expected_chunk_off
                                                        .saturating_add(chunk_data.len() as u64);
                                                    let cspace = CreditSpace {
                                                        _space: space,
                                                        bytes: len,
                                                        credit_tx: Some(guard.tx.clone()),
                                                    };
                                                    if piece_tx
                                                        .send(RecvPiece::Data(
                                                            cspace,
                                                            frame.payload,
                                                            FILE_CHUNK_HDR_LEN,
                                                        ))
                                                        .is_err()
                                                    {
                                                        bail!("本地下载写入已停止");
                                                    }
                                                }
                                                MsgType::FileCommit => {
                                                    let c = decode_file_commit(&frame.payload)?;
                                                    ensure!(
                                                        c.total_size == expected_size,
                                                        "远程文件提交大小不匹配"
                                                    );
                                                    if piece_tx
                                                        .send(RecvPiece::Commit(c.xxh3_128))
                                                        .is_err()
                                                    {
                                                        bail!("本地下载写入已停止");
                                                    }
                                                }
                                                other => bail!("大文件下载收到意外帧：{other:?}"),
                                            }
                                        }
                                        drop(piece_tx);
                                        Ok(())
                                    },
                                    |output, tx_stop| {
                                        let mut output =
                                            BufWriter::with_capacity(16 * 1024, output);
                                        let open = Frame::json(MsgType::FetchOpen, sid, &init)?;
                                        write_frame(&mut output, &open, true)?;
                                        let mut pending_credit = 0usize;
                                        let mut last_tx = Instant::now();
                                        let credit_coalesce = (reservation.bytes / 8)
                                            .clamp(256 * 1024, 4 * 1024 * 1024);
                                        loop {
                                            if tx_stop.load(Relaxed) {
                                                break;
                                            }
                                            if progress.soft_stopping() {
                                                bail!("操作已取消");
                                            }
                                            let wait =
                                                Duration::from_millis(if pending_credit > 0 {
                                                    15
                                                } else {
                                                    50
                                                });
                                            let sig = match credit_rx.recv_timeout(wait) {
                                            Ok(sig) => sig,
                                            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                                                if pending_credit > 0
                                                    || last_tx.elapsed() >= Duration::from_secs(12)
                                                {
                                                    let grant =
                                                        encode_credit_grant(CreditGrantRecord {
                                                            bytes_delta: pending_credit
                                                                .min(u32::MAX as usize)
                                                                as u32,
                                                            window_ceiling: 0,
                                                        });
                                                    pending_credit = 0;
                                                    write_payload(
                                                        &mut output,
                                                        MsgType::CreditGrant,
                                                        0,
                                                        sid,
                                                        &grant,
                                                        false,
                                                    )?;
                                                    last_tx = Instant::now();
                                                }
                                                continue;
                                            }
                                            Err(
                                                crossbeam_channel::RecvTimeoutError::Disconnected,
                                            ) => break,
                                        };
                                            match sig {
                                                CreditSignal::Abort => break,
                                                CreditSignal::Eos => {
                                                    write_payload(
                                                        &mut output,
                                                        MsgType::CreditGrant,
                                                        FLAG_EOS,
                                                        sid,
                                                        &[],
                                                        false,
                                                    )?;
                                                    return Ok(());
                                                }
                                                CreditSignal::Add(delta) => {
                                                    pending_credit =
                                                        pending_credit.saturating_add(delta);
                                                    let new_ceiling =
                                                        reservation.grow().unwrap_or(0);
                                                    if new_ceiling != 0 {
                                                        buffer.resize(new_ceiling);
                                                    }
                                                    if pending_credit >= credit_coalesce
                                                        || new_ceiling != 0
                                                    {
                                                        let grant = encode_credit_grant(
                                                            CreditGrantRecord {
                                                                bytes_delta: pending_credit
                                                                    .min(u32::MAX as usize)
                                                                    as u32,
                                                                window_ceiling: new_ceiling as u32,
                                                            },
                                                        );
                                                        pending_credit = 0;
                                                        write_payload(
                                                            &mut output,
                                                            MsgType::CreditGrant,
                                                            0,
                                                            sid,
                                                            &grant,
                                                            false,
                                                        )?;
                                                        last_tx = Instant::now();
                                                    }
                                                }
                                            }
                                        }
                                        Ok(())
                                    },
                                )
                            })?;

                        // Overlapped Disk Write + Streaming XxHash3_128 on calling thread!
                        let write_res: Result<()> = (|| {
                            for piece in &piece_rx {
                                progress.check()?;
                                match piece {
                                    RecvPiece::Meta(meta) => {
                                        if let DownloadSource::Preview(expected) = &source {
                                            ensure!(
                                                expected.mtime_sec == meta.mtime_sec
                                                    && expected.mtime_nsec == meta.mtime_nsec
                                                    && (expected.file_id == 0
                                                        || meta.file_id == 0
                                                        || expected.file_id == meta.file_id),
                                                "远程来源文件已改变，请重新比较"
                                            );
                                        }
                                        if let Some(old) = &original {
                                            ensure!(
                                                old.mtime_sec == meta.mtime_sec
                                                    && old.mtime_nsec == meta.mtime_nsec
                                                    && (old.file_id == 0
                                                        || meta.file_id == 0
                                                        || old.file_id == meta.file_id),
                                                "续传时远程来源已改变"
                                            );
                                            resumed |= total > 0;
                                        } else {
                                            original = Some(meta);
                                        }
                                    }
                                    RecvPiece::Data(cspace, buf, start) => {
                                        let data = &buf[start..];
                                        let len = data.len() as u64;
                                        ensure!(
                                            len <= expected_size - total,
                                            "下载文件超出预览大小"
                                        );
                                        if len != 0 {
                                            dst.write_all(data).map_err(|e| {
                                                anyhow::Error::new(
                                                    crate::platform::LocalIoError::new(
                                                        "写入本地文件失败",
                                                        e,
                                                    ),
                                                )
                                            })?;
                                            hasher.write(data);
                                            total += len;
                                            self.bytes_recv.fetch_add(len, Relaxed);
                                            progress.add_read(len);
                                        }
                                        // Dropping cspace IMMEDIATELY grants credit back to server,
                                        // and recycling `buf` avoids 1 MiB memset(0) on the next chunk!
                                        drop(cspace);
                                        if buf.capacity() >= 64 * 1024 {
                                            let _ = chunk_pool_tx.try_send(buf);
                                        }
                                    }
                                    RecvPiece::Commit(digest) => {
                                        if !resumed && digest != [0; 16] {
                                            server_digest = Some(digest);
                                        }
                                        completed_stream = true;
                                    }
                                }
                            }
                            Ok(())
                        })();
                        drop(piece_rx);
                        if write_res.is_err()
                            && let Some(sock) = &cancel_sock
                        {
                            let _ = sock.shutdown(std::net::Shutdown::Both);
                        }

                        let net_res = net_handle
                            .join()
                            .map_err(|_| anyhow::anyhow!("下载网络线程中断"))?;
                        write_res.and(net_res)
                    });

                    net_and_write?;
                    attempt_lane_ok = true;
                    self.checkin_data_lane(lane);
                    Ok(())
                });

                attempt_res?;
                if completed_stream || (attempt_lane_ok && total == expected_size) {
                    break;
                }
                ensure!(
                    total > before_total || (!had_meta && original.is_some()),
                    "下载远程文件未取得进展，连接提前结束"
                );
            }

            ensure!(total == expected_size, "下载远程文件不完整");
            let digest = hasher.finish_128().to_le_bytes();
            if let Some(expected_wire_digest) = server_digest {
                ensure!(
                    digest == expected_wire_digest,
                    "下载文件传输后端到端摘要校验不匹配"
                );
            }
            if let DownloadSource::Preview(expected) = source {
                check_expectation_digest(&expected, digest)?;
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
        })();
        if run_dl.is_err() && total > 0 {
            progress.sub_read(total);
        }
        run_dl
    }

    /// Download a sequence of large files on ONE full-duplex lane in a single `FetchOpen` RPC
    /// with ZERO inter-file RTT bubbles, automatic mid-file resume on disconnect, and an async
    /// flush/publish worker thread overlapped with receiving the next file!
    pub fn get_large_files_pipelined<W: Write + Send>(
        &self,
        root_path: &str,
        files: &[PipelinedDownloadSpec],
        lanes: usize,
        progress: &dyn TransferProgress,
        open_writer: impl Fn(usize) -> Result<W> + Sync,
        on_file_ready: impl Fn(usize, W, [u8; 16], DownloadedFileMeta) -> Result<()> + Send + Sync,
    ) -> Result<()> {
        self.get_large_files_pipelined_inner(
            root_path,
            files,
            lanes,
            progress,
            open_writer,
            on_file_ready,
            None::<&fn(usize, String)>,
        )
    }

    /// Resilient variant of `get_large_files_pipelined`: remote read errors and local non-fatal
    /// per-file open/write/publish errors are reported to `on_file_error(idx, err)` without
    /// aborting remaining files on the lane.
    #[allow(clippy::too_many_arguments)]
    pub fn get_large_files_pipelined_resilient<W: Write + Send>(
        &self,
        root_path: &str,
        files: &[PipelinedDownloadSpec],
        lanes: usize,
        progress: &dyn TransferProgress,
        open_writer: impl Fn(usize) -> Result<W> + Sync,
        on_file_ready: impl Fn(usize, W, [u8; 16], DownloadedFileMeta) -> Result<()> + Send + Sync,
        on_file_error: impl Fn(usize, String) + Send + Sync,
    ) -> Result<()> {
        self.get_large_files_pipelined_inner(
            root_path,
            files,
            lanes,
            progress,
            open_writer,
            on_file_ready,
            Some(&on_file_error),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn get_large_files_pipelined_inner<W: Write + Send>(
        &self,
        root_path: &str,
        files: &[PipelinedDownloadSpec],
        lanes: usize,
        progress: &dyn TransferProgress,
        open_writer: impl Fn(usize) -> Result<W> + Sync,
        on_file_ready: impl Fn(usize, W, [u8; 16], DownloadedFileMeta) -> Result<()> + Send + Sync,
        on_file_error: Option<&(impl Fn(usize, String) + Send + Sync)>,
    ) -> Result<()> {
        if files.is_empty() {
            return Ok(());
        }
        const MAX_FILES_PER_FETCH: usize = 256;
        let mut base = 0usize;
        while base < files.len() {
            let end = (base + MAX_FILES_PER_FETCH).min(files.len());
            let err_cb = on_file_error.map(|cb| move |i: usize, msg: String| cb(base + i, msg));
            self.get_large_files_pipelined_chunk(
                root_path,
                &files[base..end],
                lanes,
                progress,
                |i| open_writer(base + i),
                |i, w, d, m| on_file_ready(base + i, w, d, m),
                err_cb.as_ref(),
            )?;
            base = end;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn get_large_files_pipelined_chunk<W: Write + Send>(
        &self,
        root_path: &str,
        files: &[PipelinedDownloadSpec],
        lanes: usize,
        progress: &dyn TransferProgress,
        open_writer: impl Fn(usize) -> Result<W> + Sync,
        on_file_ready: impl Fn(usize, W, [u8; 16], DownloadedFileMeta) -> Result<()> + Send + Sync,
        on_file_error: Option<&(impl Fn(usize, String) + Send + Sync)>,
    ) -> Result<()> {
        let continue_on_error = on_file_error.is_some();
        let mut reservation = self.budget.reserve_scoped(
            self.budget_scope,
            lanes,
            self.peer_max_buffer_bytes,
            progress,
        )?;
        let buffer = stream::Buffer::new(reservation.bytes);

        let mut next_idx = 0usize;
        let mut cur_writer: Option<W> = None;
        let mut cur_meta: Option<DownloadedFileMeta> = None;
        let mut cur_written = 0u64;
        let mut cur_hasher = XxHash3_128::new();
        let mut cur_resumed = false;
        let mut cur_skip = false;

        let run_res: Result<()> = (|| {
            while next_idx < files.len() {
                progress.check()?;
                let before_idx = next_idx;
                let before_written = cur_written;
                let had_meta = cur_meta.is_some();
                let mut completed_stream = false;

                let attempt_res = self.retry_lane(progress, || {
                    if cur_skip {
                        next_idx += 1;
                        cur_skip = false;
                        cur_writer = None;
                        cur_meta = None;
                        cur_written = 0;
                        cur_hasher = XxHash3_128::new();
                        cur_resumed = false;
                    }
                    if next_idx >= files.len() {
                        completed_stream = true;
                        return Ok(());
                    }
                    // Build directory table & FetchItem list inside retry_lane so every reconnect
                    // retry resumes from the exact updated `next_idx` & `cur_written` offset!
                    let mut dirs: Vec<String> = Vec::new();
                    let mut dir_index: HashMap<&str, u32> = HashMap::new();
                    let mut fetch_items: Vec<FetchItem> =
                        Vec::with_capacity(files.len() - next_idx);
                    for (i, spec) in files.iter().enumerate().skip(next_idx) {
                        let (dir, name) = spec
                            .rel_path
                            .rsplit_once('/')
                            .unwrap_or(("", spec.rel_path.as_str()));
                        let dir_id = *dir_index.entry(dir).or_insert_with(|| {
                            let id = dirs.len() as u32;
                            dirs.push(dir.to_owned());
                            id
                        });
                        let offset = if i == next_idx { cur_written } else { 0 };
                        fetch_items.push(FetchItem {
                            op_id: i as u32,
                            dir_id,
                            name: name.to_owned(),
                            source: spec.source.clone(),
                            expected_file_id: spec.expected_file_id,
                            offset,
                        });
                    }
                    if cur_written > 0 {
                        cur_resumed = true;
                    }

                    let mut lane = self.checkout_data_lane()?;
                    let sid = self.next_id();
                    let _ = lane.set_read_timeout(Some(Duration::from_secs(60)));
                    let init = FetchOpenReq {
                        root_path: root_path.to_owned(),
                        dirs,
                        files: fetch_items,
                        window_bytes: reservation.bytes as u32,
                        allow_lz4: true,
                        continue_on_error,
                    };

                    enum PipePiece {
                        Begin(usize, DownloadedFileMeta),
                        Data(usize, CreditSpace, Vec<u8>, usize),
                        Commit(usize, [u8; 16]),
                        ItemError(usize, String),
                    }
                    struct ReadyFile<'a, W> {
                        idx: usize,
                        writer: Option<W>,
                        digest: [u8; 16],
                        meta: Option<DownloadedFileMeta>,
                        resumed: bool,
                        uncommitted_bytes: u64,
                        progress: &'a dyn TransferProgress,
                    }
                    impl<W> Drop for ReadyFile<'_, W> {
                        fn drop(&mut self) {
                            if self.uncommitted_bytes > 0 {
                                self.progress.sub_read(self.uncommitted_bytes);
                            }
                        }
                    }

                    let (piece_tx, piece_rx) = crossbeam_channel::unbounded::<PipePiece>();
                    let (chunk_pool_tx, chunk_pool_rx) = crossbeam_channel::bounded::<Vec<u8>>(16);
                    let (pub_tx, pub_rx) = crossbeam_channel::bounded::<ReadyFile<'_, W>>(4);
                    let (credit_tx, credit_rx) = crossbeam_channel::unbounded::<CreditSignal>();
                    let cancel_sock = lane.try_clone_socket().ok();
                    let pub_failed = AtomicBool::new(false);

                    let start_idx = next_idx;
                    let start_off = cur_written;

                    let scope_res = std::thread::scope(|scope| -> Result<()> {
                        // Stage 3: Async flush/verify/persist thread (overlaps disk fsync with next file!)
                        let pub_failed_ref = &pub_failed;
                        let cancel_sock_pub = cancel_sock.as_ref();
                        let on_ready_ref = &on_file_ready;
                        let pub_handle = std::thread::Builder::new()
                            .name("peer-v2-dl-pub".into())
                            .spawn_scoped(scope, move || -> Result<()> {
                                for mut ready in pub_rx {
                                    let idx = ready.idx;
                                    let mut rpc_fatal = false;
                                    let step: Result<()> = (|| {
                                        progress.check()?;
                                        let meta = ready.meta.take().context("缺少来源文件元数据")?;
                                        if ready.resumed {
                                            let check = match self.batch_hash(
                                                &BatchHashReq {
                                                    root_path: root_path.to_owned(),
                                                    dual_hash: false,
                                                    items: vec![HashItemReq {
                                                        expected_file_id: meta.file_id,
                                                        item_id: 0,
                                                        rel_path: files[idx].rel_path.clone(),
                                                        expected_size: meta.size,
                                                        expected_mtime_sec: meta.mtime_sec,
                                                        expected_mtime_nsec: meta.mtime_nsec,
                                                    }],
                                                },
                                                progress,
                                            ) {
                                                Ok(v) => v,
                                                Err(e) => {
                                                    rpc_fatal = true;
                                                    return Err(e);
                                                }
                                            };
                                            ensure!(
                                                check[0].ok && check[0].xxh3_128 == ready.digest,
                                                "续传文件校验失败"
                                            );
                                        }
                                        let writer =
                                            ready.writer.take().context("缺少下载文件写入句柄")?;
                                        on_ready_ref(idx, writer, ready.digest, meta)
                                    })();
                                    match step {
                                        Ok(()) => {
                                            ready.uncommitted_bytes = 0;
                                        }
                                        Err(e) => {
                                            // Drop `ready` immediately so RAII rolls back `progress.read`!
                                            drop(ready);
                                            let msg = format!("{e:#}");
                                            if let Some(cb) = on_file_error
                                                && !rpc_fatal
                                                && !progress.soft_stopping()
                                                && !crate::platform::is_disk_full_error(&e)
                                                && crate::platform::fatal_error_prefix(&msg)
                                                    .is_none()
                                                && self.is_alive()
                                            {
                                                cb(idx, msg);
                                                continue;
                                            }
                                            pub_failed_ref.store(true, Relaxed);
                                            if let Some(sock) = cancel_sock_pub {
                                                let _ = sock.shutdown(std::net::Shutdown::Both);
                                            }
                                            return Err(e);
                                        }
                                    }
                                }
                                Ok(())
                            })?;

                        // Stage 1: Network duplex thread
                        let net_handle = std::thread::Builder::new()
                            .name("peer-v2-get-pipe".into())
                            .spawn_scoped(scope, || -> Result<bool> {
                                let mut got_eos = false;
                                let duplex_res = stream::duplex(
                                    &mut lane,
                                    |mut input, rx_stop| {
                                        let mut guard = CreditWriterGuard {
                                            tx: credit_tx,
                                            armed: true,
                                        };
                                        let mut expected_idx = start_idx;
                                        let mut expected_off = start_off;
                                        loop {
                                            let frame =
                                                read_frame_with_pool(&mut input, |len| {
                                                    (len >= 64 * 1024)
                                                        .then(|| chunk_pool_rx.try_recv().ok())
                                                        .flatten()
                                                })?;
                                            frame.check_error()?;
                                            ensure!(frame.stream_id == sid, "下载流编号不匹配");
                                            match frame.msg_type {
                                                MsgType::CreditGrant => continue,
                                                MsgType::FileReceipt if continue_on_error => {
                                                    let outcome = decode_file_ack(&frame.payload)?;
                                                    let idx = expected_idx;
                                                    ensure!(
                                                        outcome.op_id == idx as u32
                                                            && idx < files.len(),
                                                        "大文件下载错误编号不匹配"
                                                    );
                                                    if piece_tx
                                                        .send(PipePiece::ItemError(
                                                            idx,
                                                            outcome.error,
                                                        ))
                                                        .is_err()
                                                    {
                                                        bail!("本地下载写入已停止");
                                                    }
                                                    expected_idx += 1;
                                                    expected_off = 0;
                                                }
                                                MsgType::FileInline => {
                                                    if frame.is_eos() {
                                                        ensure!(
                                                            frame.payload.is_empty()
                                                                && expected_idx == files.len(),
                                                            "下载流提前结束"
                                                        );
                                                        got_eos = true;
                                                        guard.armed = false;
                                                        let _ = guard.tx.send(CreditSignal::Eos);
                                                        break;
                                                    }
                                                    let len = frame.payload.len();
                                                    let space = buffer.reserve_until(
                                                        len,
                                                        rx_stop,
                                                        || {
                                                            progress.soft_stopping()
                                                                || pub_failed_ref.load(Relaxed)
                                                        },
                                                    )?;
                                                    let f = decode_stream_file(frame.payload)?;
                                                    let idx = expected_idx;
                                                    let spec = files
                                                        .get(idx)
                                                        .context("下载流文件过多")?;
                                                    let f_len = f.data().len() as u64;
                                                    ensure!(
                                                        f.op_id == idx as u32
                                                            && expected_off == 0
                                                            && f_len == spec.source.size(),
                                                        "内联下载文件大小或编号不匹配"
                                                    );
                                                    let meta = DownloadedFileMeta {
                                                        file_id: spec.expected_file_id,
                                                        size: f_len,
                                                        mtime_sec: f.mtime_sec,
                                                        mtime_nsec: f.mtime_nsec,
                                                        mode: f.mode,
                                                    };
                                                    let digest = f.xxh3_128;
                                                    let (data, data_start) = f.into_parts();
                                                    let cspace = CreditSpace {
                                                        _space: space,
                                                        bytes: len,
                                                        credit_tx: Some(guard.tx.clone()),
                                                    };
                                                    if piece_tx.send(PipePiece::Begin(idx, meta)).is_err()
                                                        || piece_tx
                                                            .send(PipePiece::Data(
                                                                idx, cspace, data, data_start,
                                                            ))
                                                            .is_err()
                                                        || piece_tx
                                                            .send(PipePiece::Commit(idx, digest))
                                                            .is_err()
                                                    {
                                                        bail!("本地下载写入已停止");
                                                    }
                                                    expected_idx += 1;
                                                    expected_off = 0;
                                                }
                                                MsgType::FileBegin => {
                                                    let b = decode_file_begin(&frame.payload)?;
                                                    let idx = expected_idx;
                                                    let spec = files
                                                        .get(idx)
                                                        .context("下载流文件过多")?;
                                                    ensure!(
                                                        b.op_id == idx as u32
                                                            && b.size == spec.source.size(),
                                                        "远程文件大小或编号与预览不一致"
                                                    );
                                                    let meta = DownloadedFileMeta {
                                                        file_id: b.file_id,
                                                        size: b.size,
                                                        mtime_sec: b.mtime_sec,
                                                        mtime_nsec: b.mtime_nsec,
                                                        mode: b.mode,
                                                    };
                                                    if piece_tx.send(PipePiece::Begin(idx, meta)).is_err() {
                                                        bail!("本地下载写入已停止");
                                                    }
                                                }
                                                MsgType::FileChunk => {
                                                    let len = frame.payload.len();
                                                    let space = buffer.reserve_until(
                                                        len,
                                                        rx_stop,
                                                        || {
                                                            progress.soft_stopping()
                                                                || pub_failed_ref.load(Relaxed)
                                                        },
                                                    )?;
                                                    let (chunk_op_id, chunk_off, chunk_data) =
                                                        decode_file_chunk(&frame.payload)?;
                                                    ensure!(
                                                        chunk_op_id == expected_idx as u32
                                                            && chunk_off == expected_off,
                                                        "下载块偏移或编号不连续"
                                                    );
                                                    expected_off = expected_off
                                                        .saturating_add(chunk_data.len() as u64);
                                                    let cspace = CreditSpace {
                                                        _space: space,
                                                        bytes: len,
                                                        credit_tx: Some(guard.tx.clone()),
                                                    };
                                                    if piece_tx
                                                        .send(PipePiece::Data(
                                                            expected_idx,
                                                            cspace,
                                                            frame.payload,
                                                            FILE_CHUNK_HDR_LEN,
                                                        ))
                                                        .is_err()
                                                    {
                                                        bail!("本地下载写入已停止");
                                                    }
                                                }
                                                MsgType::FileCommit => {
                                                    let c = decode_file_commit(&frame.payload)?;
                                                    let idx = expected_idx;
                                                    let spec = files
                                                        .get(idx)
                                                        .context("下载提交编号无效")?;
                                                    ensure!(
                                                        c.op_id == idx as u32
                                                            && c.total_size == spec.source.size()
                                                            && expected_off == spec.source.size(),
                                                        "远程文件提交大小不匹配"
                                                    );
                                                    if piece_tx
                                                        .send(PipePiece::Commit(idx, c.xxh3_128))
                                                        .is_err()
                                                    {
                                                        bail!("本地下载写入已停止");
                                                    }
                                                    expected_idx += 1;
                                                    expected_off = 0;
                                                }
                                                other => {
                                                    bail!("流水线下载收到意外帧：{other:?}");
                                                }
                                            }
                                        }
                                        drop(piece_tx);
                                        Ok(())
                                    },
                                    |output, tx_stop| {
                                        let mut output = BufWriter::with_capacity(16 * 1024, output);
                                        let open = Frame::json(MsgType::FetchOpen, sid, &init)?;
                                        write_frame(&mut output, &open, true)?;
                                        let mut pending_credit = 0usize;
                                        let mut last_tx = Instant::now();
                                        let credit_coalesce = (reservation.bytes / 8)
                                            .clamp(256 * 1024, 4 * 1024 * 1024);
                                        loop {
                                            if tx_stop.load(Relaxed) {
                                                break;
                                            }
                                            if progress.soft_stopping()
                                                || pub_failed_ref.load(Relaxed)
                                            {
                                                bail!("操作已取消");
                                            }
                                            let wait = Duration::from_millis(if pending_credit > 0 {
                                                15
                                            } else {
                                                50
                                            });
                                            let sig = match credit_rx.recv_timeout(wait) {
                                                Ok(sig) => sig,
                                                Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                                                    if pending_credit > 0
                                                        || last_tx.elapsed()
                                                            >= Duration::from_secs(12)
                                                    {
                                                        let grant = encode_credit_grant(
                                                            CreditGrantRecord {
                                                                bytes_delta: pending_credit
                                                                    .min(u32::MAX as usize)
                                                                    as u32,
                                                                window_ceiling: 0,
                                                            },
                                                        );
                                                        pending_credit = 0;
                                                        write_payload(
                                                            &mut output,
                                                            MsgType::CreditGrant,
                                                            0,
                                                            sid,
                                                            &grant,
                                                            false,
                                                        )?;
                                                        last_tx = Instant::now();
                                                    }
                                                    continue;
                                                }
                                                Err(
                                                    crossbeam_channel::RecvTimeoutError::Disconnected,
                                                ) => break,
                                            };
                                            match sig {
                                                CreditSignal::Add(n) => {
                                                    pending_credit =
                                                        pending_credit.saturating_add(n);
                                                    let ceiling =
                                                        reservation.grow().map(|b| {
                                                            buffer.resize(b);
                                                            b.min(u32::MAX as usize) as u32
                                                        });
                                                    if pending_credit >= credit_coalesce
                                                        || ceiling.is_some()
                                                    {
                                                        let grant = encode_credit_grant(
                                                            CreditGrantRecord {
                                                                bytes_delta: pending_credit
                                                                    .min(u32::MAX as usize)
                                                                    as u32,
                                                                window_ceiling: ceiling
                                                                    .unwrap_or(0),
                                                            },
                                                        );
                                                        pending_credit = 0;
                                                        write_payload(
                                                            &mut output,
                                                            MsgType::CreditGrant,
                                                            0,
                                                            sid,
                                                            &grant,
                                                            false,
                                                        )?;
                                                        last_tx = Instant::now();
                                                    }
                                                }
                                                CreditSignal::Eos => {
                                                    write_payload(
                                                        &mut output,
                                                        MsgType::CreditGrant,
                                                        FLAG_EOS,
                                                        sid,
                                                        &[],
                                                        false,
                                                    )?;
                                                    break;
                                                }
                                                CreditSignal::Abort => break,
                                            }
                                        }
                                        Ok(())
                                    },
                                );
                                duplex_res.map(|()| got_eos)
                            })?;

                        // Stage 2: Disk writer + streaming XxHash3_128
                        let write_res: Result<()> = (|| {
                            for piece in &piece_rx {
                                progress.check()?;
                                if pub_failed_ref.load(Relaxed) {
                                    break;
                                }
                                match piece {
                                    PipePiece::ItemError(idx, err) => {
                                        ensure!(idx == next_idx, "下载错误文件顺序不匹配");
                                        if cur_written > 0 {
                                            progress.sub_read(cur_written);
                                        }
                                        let was_skipped = std::mem::take(&mut cur_skip);
                                        cur_writer = None;
                                        cur_meta = None;
                                        cur_written = 0;
                                        cur_hasher = XxHash3_128::new();
                                        cur_resumed = false;
                                        next_idx += 1;
                                        if crate::platform::fatal_error_prefix(&err).is_some() {
                                            bail!("远程大文件下载失败：{err}");
                                        }
                                        if !was_skipped && let Some(cb) = on_file_error {
                                            cb(idx, err);
                                        }
                                    }
                                    PipePiece::Begin(idx, meta) => {
                                        ensure!(idx == next_idx, "下载文件顺序不匹配");
                                        let _ = progress.track_copy(
                                            std::path::Path::new(root_path).join(&files[idx].rel_path),
                                            std::path::PathBuf::from(&files[idx].rel_path),
                                        );
                                        let init_file = (|| -> Result<()> {
                                            if let DownloadSource::Preview(expected) =
                                                &files[idx].source
                                            {
                                                ensure!(
                                                    expected.size == meta.size
                                                        && expected.mtime_sec == meta.mtime_sec
                                                        && expected.mtime_nsec == meta.mtime_nsec
                                                        && (expected.file_id == 0
                                                            || meta.file_id == 0
                                                            || expected.file_id == meta.file_id),
                                                    "远程来源文件已改变，请重新比较"
                                                );
                                            }
                                            if let Some(prev) = &cur_meta {
                                                ensure!(
                                                    prev.size == meta.size
                                                        && prev.mtime_sec == meta.mtime_sec
                                                        && prev.mtime_nsec == meta.mtime_nsec
                                                        && (prev.file_id == 0
                                                            || meta.file_id == 0
                                                            || prev.file_id == meta.file_id),
                                                    "续传期间远程文件已改变，请重新比较"
                                                );
                                            } else {
                                                let w = open_writer(idx)?;
                                                cur_writer = Some(w);
                                                cur_meta = Some(meta);
                                            }
                                            Ok(())
                                        })();
                                        if let Err(e) = init_file {
                                            if let Some(cb) = on_file_error
                                                && !progress.soft_stopping()
                                                && !crate::platform::is_disk_full_error(&e)
                                            {
                                                if cur_written > 0 {
                                                    progress.sub_read(cur_written);
                                                    cur_written = 0;
                                                }
                                                cur_writer = None;
                                                cur_meta = None;
                                                cur_skip = true;
                                                cb(idx, format!("{e:#}"));
                                            } else {
                                                if let Some(io_err) =
                                                    e.downcast_ref::<std::io::Error>()
                                                {
                                                    return Err(anyhow::Error::new(
                                                        crate::platform::LocalIoError::new(
                                                            "创建本地下载暂存文件失败",
                                                            crate::platform::clone_io_error(io_err),
                                                        ),
                                                    ));
                                                }
                                                return Err(e.context("创建本地下载暂存文件失败"));
                                            }
                                        }
                                    }
                                    PipePiece::Data(idx, space, payload, data_start) => {
                                        ensure!(idx == next_idx, "下载块文件编号不匹配");
                                        if cur_skip {
                                            drop(space);
                                            if payload.capacity() >= 256 * 1024
                                                && payload.len() >= 256 * 1024
                                            {
                                                let _ = chunk_pool_tx.try_send(payload);
                                            }
                                            continue;
                                        }
                                        let w = cur_writer
                                            .as_mut()
                                            .context("收到下载数据前缺少文件头")?;
                                        let chunk = &payload[data_start..];
                                        let n = chunk.len() as u64;
                                        ensure!(
                                            n <= files[idx]
                                                .source
                                                .size()
                                                .saturating_sub(cur_written),
                                            "下载文件超出预览大小"
                                        );
                                        if let Err(e) = w.write_all(chunk) {
                                            let err = anyhow::Error::new(
                                                crate::platform::LocalIoError::new(
                                                    "写入本地下载文件失败",
                                                    e,
                                                ),
                                            );
                                            if let Some(cb) = on_file_error
                                                && !progress.soft_stopping()
                                                && !crate::platform::is_disk_full_error(&err)
                                            {
                                                if cur_written > 0 {
                                                    progress.sub_read(cur_written);
                                                    cur_written = 0;
                                                }
                                                cur_writer = None;
                                                cur_meta = None;
                                                cur_skip = true;
                                                cb(idx, format!("{err:#}"));
                                                drop(space);
                                                if payload.capacity() >= 256 * 1024
                                                    && payload.len() >= 256 * 1024
                                                {
                                                    let _ = chunk_pool_tx.try_send(payload);
                                                }
                                                continue;
                                            }
                                            return Err(err);
                                        }
                                        cur_hasher.write(chunk);
                                        cur_written += n;
                                        self.bytes_recv.fetch_add(n, Relaxed);
                                        progress.add_read(n);
                                        drop(space);
                                        if payload.capacity() >= 256 * 1024
                                            && payload.len() >= 256 * 1024
                                        {
                                            let _ = chunk_pool_tx.try_send(payload);
                                        }
                                    }
                                    PipePiece::Commit(idx, wire_digest) => {
                                        ensure!(idx == next_idx, "下载提交文件编号不匹配");
                                        if cur_skip {
                                            cur_skip = false;
                                            cur_writer = None;
                                            cur_meta = None;
                                            cur_written = 0;
                                            cur_hasher = XxHash3_128::new();
                                            cur_resumed = false;
                                            next_idx += 1;
                                            continue;
                                        }
                                        let spec = &files[idx];
                                        let digest = cur_hasher.finish_128().to_le_bytes();
                                        let check_res = (|| -> Result<()> {
                                            ensure!(
                                                cur_written == spec.source.size(),
                                                "下载文件长度不匹配"
                                            );
                                            if !cur_resumed {
                                                ensure!(
                                                    digest == wire_digest,
                                                    "下载文件传输后端到端摘要校验不匹配"
                                                );
                                            }
                                            if let DownloadSource::Preview(ref expected) =
                                                spec.source
                                            {
                                                check_expectation_digest(expected, digest)?;
                                            }
                                            Ok(())
                                        })();
                                        if let Err(e) = check_res {
                                            if let Some(cb) = on_file_error
                                                && !progress.soft_stopping()
                                            {
                                                if cur_written > 0 {
                                                    progress.sub_read(cur_written);
                                                }
                                                cur_writer = None;
                                                cur_meta = None;
                                                cur_written = 0;
                                                cur_hasher = XxHash3_128::new();
                                                cur_resumed = false;
                                                next_idx += 1;
                                                cb(idx, format!("{e:#}"));
                                                continue;
                                            }
                                            return Err(e);
                                        }
                                        let writer =
                                            cur_writer.take().context("缺少下载文件写入句柄")?;
                                        let meta =
                                            cur_meta.take().context("缺少来源文件元数据")?;
                                        let was_resumed = cur_resumed;
                                        let written_bytes = cur_written;
                                        // Advance state BEFORE sending to pub_tx so disconnect
                                        // during later files never retries this completed file!
                                        next_idx += 1;
                                        cur_written = 0;
                                        cur_hasher = XxHash3_128::new();
                                        cur_resumed = false;
                                        pub_tx
                                            .send(ReadyFile {
                                                idx,
                                                writer: Some(writer),
                                                digest,
                                                meta: Some(meta),
                                                resumed: was_resumed,
                                                uncommitted_bytes: written_bytes,
                                                progress,
                                            })
                                            .map_err(|_| anyhow::anyhow!("下载发布线程已停止"))?;
                                    }
                                }
                            }
                            Ok(())
                        })();
                        drop(pub_tx);
                        drop(piece_rx);
                        if write_res.is_err()
                            && let Some(sock) = &cancel_sock
                        {
                            let _ = sock.shutdown(std::net::Shutdown::Both);
                        }
                        let net_res = net_handle
                            .join()
                            .map_err(|_| anyhow::anyhow!("流水线下载网络线程中断"))?;
                        let pub_res = pub_handle
                            .join()
                            .map_err(|_| anyhow::anyhow!("流水线下载发布线程中断"))?;
                        // Surface publish error first (and wrap as non-IO error so retry_lane
                        // never treats a Stage 3 failure as a network retry and skips an
                        // already-advanced `next_idx`!).
                        if let Err(e) = pub_res {
                            progress.check()?;
                            if let Some(io_err) = e.downcast_ref::<std::io::Error>() {
                                return Err(anyhow::Error::new(
                                    crate::platform::LocalIoError::new(
                                        "发布下载文件失败",
                                        crate::platform::clone_io_error(io_err),
                                    ),
                                ));
                            }
                            return Err(e.context("发布下载文件失败"));
                        }
                        write_res?;
                        completed_stream = net_res?;
                        Ok(())
                    });

                    scope_res?;
                    self.checkin_data_lane(lane);
                    Ok(())
                });

                attempt_res?;
                if completed_stream || next_idx >= files.len() {
                    break;
                }
                ensure!(
                    next_idx > before_idx
                        || cur_written > before_written
                        || (!had_meta && cur_meta.is_some()),
                    "流水线下载远程文件未取得进展，连接提前结束"
                );
            }
            Ok(())
        })();

        if run_res.is_err() && cur_written > 0 {
            progress.sub_read(cur_written);
        }
        run_res
    }
}

/// Specification for one file inside a multi-file pipelined `FetchOpen` download bucket.
#[derive(Clone, Debug)]
pub struct PipelinedDownloadSpec {
    pub rel_path: String,
    pub source: DownloadSource,
    pub expected_file_id: u64,
}

impl Drop for PeerSession {
    fn drop(&mut self) {
        self.disconnect();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_io_error_wrapper_preserves_disk_full_without_triggering_network_retry() {
        let raw_eof = std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "truncated");
        let wrapped_eof = anyhow::Error::new(crate::platform::LocalIoError::new(
            "发布下载文件失败",
            crate::platform::clone_io_error(&raw_eof),
        ));
        assert!(!interrupted(&wrapped_eof));

        let raw_full = std::io::Error::new(std::io::ErrorKind::StorageFull, "no space");
        let wrapped_full = anyhow::Error::new(crate::platform::LocalIoError::new(
            "发布下载文件失败",
            crate::platform::clone_io_error(&raw_full),
        ));
        assert!(!interrupted(&wrapped_full));
        assert!(crate::platform::is_disk_full_error(&wrapped_full));
    }
}
