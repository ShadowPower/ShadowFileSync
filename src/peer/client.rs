//! Controller-side PeerSession client: manages mTLS control stream + parallel Data TCP lanes,
//! directory browser cache/prefetch, streaming tree scan, remote batch hashing, zero-RTT
//! small-file PackFrame pipelines, and large-file adaptive/delta transfers.
use super::fs_ops::{self, DELTA_MIN_FILE_SIZE};
use super::identity::{LocalIdentity, PeerOs, SasCode};
use super::lz4;
use super::protocol::*;
use super::transport::{self, PeerStream};
use crate::engine::Progress;
use crate::model::{Deletion, Style};
use crate::safety::{MutexExt, open_read_nofollow};
use anyhow::{Context, Result, bail, ensure};
use rayon::prelude::*;
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use twox_hash::XxHash3_128;

/// An authorized, live mTLS 1.3 connection to a remote ShadowFileSync Peer.
pub struct PeerSession {
    pub device_id: String,
    pub pubkey: [u8; 32],
    pub device_name: String,
    pub os: PeerOs,
    pub remote_addr: SocketAddr,
    pub rtt: Duration,
    pub capabilities: u32,
    pub read_only: AtomicBool,
    pub restricted: AtomicBool,
    pub alive: AtomicBool,
    /// Incremented whenever the remote peer pushes a `StatusEvent` (ReadOnly / AccessScope change).
    pub policy_epoch: AtomicU64,
    pub bytes_sent: AtomicU64,
    pub bytes_recv: AtomicU64,

    local_identity: LocalIdentity,
    session_token: String,
    control: Mutex<PeerStream>,
    control_raw: Mutex<Option<std::net::TcpStream>>,
    data_pool: Mutex<Vec<(PeerStream, Instant)>>,
    next_stream_id: AtomicU32,
    /// Short-term directory browse cache (10s TTL) for instant Back/Forward & Prefetch.
    dir_cache: DirCache,
}

type DirCacheKey = (String, bool, bool);
type DirCache = Mutex<HashMap<DirCacheKey, (Instant, ListDirResp)>>;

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
            expected_pubkey,
            |_, _| false,
            None,
            None,
            on_pair_prompt,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn connect_cancellable(
        addrs: &[SocketAddr],
        local_identity: LocalIdentity,
        local_device_name: String,
        expected_pubkey: Option<[u8; 32]>,
        is_locally_trusted: impl Fn(&str, &[u8; 32]) -> bool,
        cancel_flag: Option<Arc<AtomicBool>>,
        cancel_sock: Option<Arc<Mutex<Option<std::net::TcpStream>>>>,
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
            listen_port: super::discovery::DEFAULT_TCP_PORT,
            client_trusts_peer,
        };
        write_frame(
            &mut hs.stream,
            &Frame::json(MsgType::Hello, 1, &hello)?,
            false,
        )?;

        let ack_frame = read_frame(&mut hs.stream)?;
        let ack: HelloAckMsg = ack_frame.decode_json()?;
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
            capabilities: ack.capabilities,
            read_only: AtomicBool::new(read_only),
            restricted: AtomicBool::new(restricted),
            alive: AtomicBool::new(true),
            policy_epoch: AtomicU64::new(0),
            bytes_sent: AtomicU64::new(0),
            bytes_recv: AtomicU64::new(0),
            local_identity,
            session_token,
            control: Mutex::new(hs.stream),
            control_raw: Mutex::new(control_raw),
            data_pool: Mutex::new(Vec::new()),
            next_stream_id: AtomicU32::new(10),
            dir_cache: Mutex::new(HashMap::new()),
        });

        // Background control watcher: drains async `StatusEvent` (ReadOnly / AccessScope toggle)
        // and `Disconnect`/EOF while idle so the Controller UI & Remote Browser update immediately.
        let weak = Arc::downgrade(&session);
        let _ = std::thread::Builder::new()
            .name("peer-ctrl-watch".into())
            .spawn(move || {
                while let Some(sess) = weak.upgrade() {
                    if !sess.alive.load(Relaxed) {
                        break;
                    }
                    if let Ok(mut ctrl) = sess.control.try_lock() {
                        if !sess.alive.load(Relaxed) {
                            break;
                        }
                        match read_frame_poll(
                            &mut ctrl,
                            Duration::from_millis(40),
                            Duration::from_secs(10),
                        ) {
                            Ok(Some(frame)) => {
                                if sess.handle_async_control(&frame).is_err() {
                                    break;
                                }
                            }
                            Ok(None) => {}
                            Err(_) => {
                                sess.mark_dead_locked(&mut ctrl);
                                break;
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
        let mut pool = self.data_pool.lock_ok();
        for (mut lane, _) in pool.drain(..) {
            lane.shutdown();
        }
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
        ensure!(self.alive.load(Relaxed), "与远程设备的连接已断开");
        let mut ctrl = self.control.lock_ok();
        let _ = ctrl.set_read_timeout(Some(read_timeout));
        let res = (|| -> Result<Frame> {
            if let Err(e) = write_frame(&mut *ctrl, req, allow_lz4) {
                self.mark_dead_locked(&mut ctrl);
                return Err(e).context("发送联机请求失败");
            }
            loop {
                let resp = match read_frame(&mut *ctrl) {
                    Ok(f) => f,
                    Err(e) => {
                        self.mark_dead_locked(&mut ctrl);
                        return Err(e).context("读取联机响应失败");
                    }
                };
                if self.handle_async_control(&resp)? {
                    continue;
                }
                if resp.stream_id == req.stream_id {
                    return Ok(resp);
                }
            }
        })();
        let _ = ctrl.set_read_timeout(Some(Duration::from_secs(30)));
        res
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
                    self.dir_cache.lock_ok().clear();
                    self.policy_epoch.fetch_add(1, Relaxed);
                }
                Ok(true)
            }
            MsgType::Disconnect => {
                self.alive.store(false, Relaxed);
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
        let mut pool = self.data_pool.lock_ok();
        for (mut lane, _) in pool.drain(..) {
            lane.shutdown();
        }
    }

    // --- Remote Directory Browser RPCs ---

    pub fn get_roots(&self) -> Result<GetRootsResp> {
        let sid = self.next_id();
        let resp = self.control_rpc(
            &Frame {
                msg_type: MsgType::GetRoots,
                flags: FLAG_EOS,
                stream_id: sid,
                payload: Vec::new(),
            },
            false,
        )?;
        resp.decode_json()
    }

    pub fn list_dir_cached(
        &self,
        path: &str,
        include_files: bool,
        include_hidden: bool,
        bypass_cache: bool,
    ) -> Result<ListDirResp> {
        let key = (path.to_owned(), include_files, include_hidden);
        if !bypass_cache {
            let cache = self.dir_cache.lock_ok();
            if let Some((at, resp)) = cache.get(&key)
                && at.elapsed() < Duration::from_secs(10)
            {
                return Ok(resp.clone());
            }
        }
        let sid = self.next_id();
        let req = ListDirReq {
            path: path.to_owned(),
            include_files,
            include_hidden,
            unlimited: false,
        };
        let resp_frame = self.control_rpc(&Frame::json(MsgType::ListDir, sid, &req)?, false)?;
        let resp: ListDirResp = resp_frame.decode_json()?;
        {
            let mut cache = self.dir_cache.lock_ok();
            if cache.len() > 64 {
                cache.retain(|_, (t, _)| t.elapsed() < Duration::from_secs(10));
            }
            cache.insert(key, (Instant::now(), resp.clone()));
            cache.insert(
                (resp.canonical_path.clone(), include_files, include_hidden),
                (Instant::now(), resp.clone()),
            );
        }
        Ok(resp)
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
        cache.retain(|(p, _, _), (_, resp)| p != path && resp.canonical_path != path);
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

    pub fn scan_tree(
        &self,
        req: &ScanTreeReq,
        progress: &Progress,
        mut on_chunk: impl FnMut(Vec<ScanDirBatch>) -> Result<()>,
    ) -> Result<()> {
        ensure!(self.alive.load(Relaxed), "与远程设备的连接已断开");
        let sid = self.next_id();
        let mut ctrl = self.control.lock_ok();
        let res = (|| -> Result<()> {
            if let Err(e) =
                write_frame(&mut *ctrl, &Frame::json(MsgType::ScanTree, sid, req)?, true)
            {
                self.mark_dead_locked(&mut ctrl);
                return Err(e).context("发送远程目录扫描请求失败");
            }
            let mut last_activity = Instant::now();
            loop {
                if progress.cancel.load(Relaxed) {
                    let _ = write_frame(
                        &mut *ctrl,
                        &Frame {
                            msg_type: MsgType::Cancel,
                            flags: FLAG_EOS,
                            stream_id: sid,
                            payload: Vec::new(),
                        },
                        false,
                    );
                    // Close desynchronized stream so unread trailing ScanChunks never corrupt later RPCs
                    self.mark_dead_locked(&mut ctrl);
                    bail!("操作已取消");
                }
                let frame = match read_frame_poll(
                    &mut ctrl,
                    Duration::from_millis(250),
                    Duration::from_secs(180),
                ) {
                    Ok(Some(f)) => {
                        last_activity = Instant::now();
                        f
                    }
                    Ok(None) => {
                        if last_activity.elapsed() > Duration::from_secs(180) {
                            self.mark_dead_locked(&mut ctrl);
                            bail!("接收远程目录扫描流超时");
                        }
                        continue;
                    }
                    Err(e) => {
                        self.mark_dead_locked(&mut ctrl);
                        return Err(e).context("接收远程目录扫描流失败");
                    }
                };
                if self.handle_async_control(&frame)? {
                    continue;
                }
                if frame.stream_id != sid {
                    continue;
                }
                let eos = frame.is_eos();
                let step_res = (|| -> Result<()> {
                    frame.check_error()?;
                    ensure!(frame.msg_type == MsgType::ScanChunk, "扫描流收到意外帧");
                    if !frame.payload.is_empty() {
                        let batches = decode_scan_chunk(&frame.payload)?;
                        on_chunk(batches)?;
                    }
                    Ok(())
                })();
                if let Err(e) = step_res {
                    if !eos {
                        self.mark_dead_locked(&mut ctrl);
                    }
                    return Err(e);
                }
                if eos {
                    return Ok(());
                }
            }
        })();
        let _ = ctrl.set_read_timeout(Some(Duration::from_secs(30)));
        res
    }

    pub fn batch_hash(
        &self,
        req: &BatchHashReq,
        progress: &Progress,
    ) -> Result<Vec<HashResultItem>> {
        if req.items.is_empty() {
            return Ok(Vec::new());
        }
        ensure!(self.alive.load(Relaxed), "与远程设备的连接已断开");
        let sid = self.next_id();
        let mut ctrl = self.control.lock_ok();
        let res = (|| -> Result<Vec<HashResultItem>> {
            if let Err(e) = write_frame(
                &mut *ctrl,
                &Frame::json(MsgType::BatchHash, sid, req)?,
                true,
            ) {
                self.mark_dead_locked(&mut ctrl);
                return Err(e).context("发送远程内容摘要请求失败");
            }
            let mut results = Vec::with_capacity(req.items.len());
            let mut last_activity = Instant::now();
            loop {
                if progress.cancel.load(Relaxed) {
                    self.mark_dead_locked(&mut ctrl);
                    bail!("操作已取消");
                }
                let frame = match read_frame_poll(
                    &mut ctrl,
                    Duration::from_millis(250),
                    Duration::from_secs(180),
                ) {
                    Ok(Some(f)) => {
                        last_activity = Instant::now();
                        f
                    }
                    Ok(None) => {
                        if last_activity.elapsed() > Duration::from_secs(180) {
                            self.mark_dead_locked(&mut ctrl);
                            bail!("接收远程内容摘要流超时");
                        }
                        continue;
                    }
                    Err(e) => {
                        self.mark_dead_locked(&mut ctrl);
                        return Err(e).context("接收远程内容摘要流失败");
                    }
                };
                if self.handle_async_control(&frame)? {
                    continue;
                }
                if frame.stream_id != sid {
                    continue;
                }
                let eos = frame.is_eos();
                let step_res = (|| -> Result<()> {
                    frame.check_error()?;
                    ensure!(frame.msg_type == MsgType::HashChunk, "摘要流收到意外帧");
                    if !frame.payload.is_empty() {
                        results.extend(decode_hash_chunk(&frame.payload)?);
                    }
                    Ok(())
                })();
                if let Err(e) = step_res {
                    if !eos {
                        self.mark_dead_locked(&mut ctrl);
                    }
                    return Err(e);
                }
                if eos {
                    return Ok(results);
                }
            }
        })();
        let _ = ctrl.set_read_timeout(Some(Duration::from_secs(30)));
        res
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

    pub fn batch_validate(&self, req: &BatchValidateReq) -> Result<BatchValidateResp> {
        if req.items.is_empty() {
            return Ok(BatchValidateResp {
                mismatches: Vec::new(),
            });
        }
        let sid = self.next_id();
        let resp = self.control_rpc_with_timeout(
            &Frame::json(MsgType::BatchValidate, sid, req)?,
            true,
            Duration::from_secs(180),
        )?;
        resp.decode_json()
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
        resp.check_error()?;
        decode_batch_ack(&resp.payload)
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
        resp.check_error()?;
        decode_batch_ack(&resp.payload)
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
        resp.check_error()?;
        decode_batch_ack(&resp.payload)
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
            if at.elapsed() >= Duration::from_secs(25) {
                lane.shutdown();
                continue;
            }
            // Probe idle pooled sockets older than 2s so NAT/peer-closed sockets never fail a transfer
            if at.elapsed() >= Duration::from_secs(2) {
                let ping = Frame {
                    msg_type: MsgType::Ping,
                    flags: FLAG_EOS,
                    stream_id: 0,
                    payload: Vec::new(),
                };
                if write_frame(&mut lane, &ping, false).is_err() || read_frame(&mut lane).is_err() {
                    lane.shutdown();
                    continue;
                }
            }
            return Ok(lane);
        }
        let sock = std::net::TcpStream::connect_timeout(&self.remote_addr, Duration::from_secs(8))
            .with_context(|| format!("建立高速数据通道失败：{}", self.remote_addr))?;
        let mut hs = transport::handshake_client(
            sock,
            &self.local_identity,
            Some(self.pubkey),
            true,
            Duration::from_secs(15),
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
        let ack: DataAuthAckMsg = ack_frame.decode_json()?;
        ensure!(ack.ok, "数据通道鉴权失败：{}", ack.message);
        hs.stream.set_read_timeout(Some(Duration::from_secs(60)))?;
        hs.stream.set_write_timeout(Some(Duration::from_secs(60)))?;
        Ok(hs.stream)
    }

    fn checkin_data_lane(&self, mut lane: PeerStream) {
        if !self.alive.load(Relaxed) {
            lane.shutdown();
            return;
        }
        let mut pool = self.data_pool.lock_ok();
        if pool.len() < 12 {
            pool.push((lane, Instant::now()));
        } else {
            lane.shutdown();
        }
    }

    // --- High-Throughput Small-File Packed Upload (Zero Per-File RTT) ---

    #[allow(clippy::too_many_arguments)]
    pub fn stream_put_small_files(
        &self,
        root_path: &str,
        files: &[(u32, String, std::path::PathBuf, u64, i64, u32)], // (op_id, rel_path, local_abs, size, mtime_sec, mtime_nsec)
        replace_existing: bool,
        deletion: Deletion,
        version_folder: &str,
        version_style: Style,
        timestamp_tag: &str,
        lanes: usize,
        progress: &Progress,
        on_ack: &(dyn Fn(Vec<BatchOpOutcome>) + Sync),
    ) -> Result<()> {
        if files.is_empty() {
            return Ok(());
        }
        let lane_count = lanes.clamp(1, 6).min(files.len().div_ceil(32).max(1));
        let chunk_size = files.len().div_ceil(lane_count);

        files
            .par_chunks(chunk_size)
            .try_for_each(|slice| -> Result<()> {
                // Build deduplicated directory table for this lane
                let mut dir_index: HashMap<String, u32> = HashMap::new();
                let mut dirs: Vec<String> = vec![String::new()];
                dir_index.insert(String::new(), 0);

                let mut mapped: Vec<(u32, u32, String, &Path, u64, i64, u32)> =
                    Vec::with_capacity(slice.len());
                for (op_id, rel, abs, size, sec, nsec) in slice {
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
                    mapped.push((
                        *op_id,
                        dir_id,
                        name.to_owned(),
                        abs.as_path(),
                        *size,
                        *sec,
                        *nsec,
                    ));
                }

                let mut lane = self.checkout_data_lane(LaneKind::SmallBatch)?;
                let sid = self.next_id();
                let init = StreamPutInitReq {
                    root_path: root_path.to_owned(),
                    replace_existing,
                    deletion,
                    version_folder: version_folder.to_owned(),
                    version_style,
                    timestamp_tag: timestamp_tag.to_owned(),
                    dirs,
                };
                write_frame(
                    &mut lane,
                    &Frame::json(MsgType::StreamPutInit, sid, &init)?,
                    true,
                )?;

                const TARGET_PACK_BYTES: usize = 1536 * 1024;
                const MAX_PACK_FILES: usize = 128;

                // Read and pack in windows, sending PackFrames and reading BatchAcks
                let mut idx = 0usize;
                while idx < mapped.len() {
                    ensure!(!progress.cancel.load(Relaxed), "操作已取消");
                    let mut pack_end = idx;
                    let mut acc_bytes = 0usize;
                    while pack_end < mapped.len()
                        && (pack_end - idx) < MAX_PACK_FILES
                        && (acc_bytes == 0
                            || acc_bytes + mapped[pack_end].4 as usize <= TARGET_PACK_BYTES)
                    {
                        acc_bytes += mapped[pack_end].4 as usize;
                        pack_end += 1;
                    }
                    let window = &mapped[idx..pack_end];
                    idx = pack_end;
                    let is_last = idx >= mapped.len();

                    // Parallel disk read + hash within this pack window
                    let packed: Result<Vec<PackedFile>> = window
                        .par_iter()
                        .map(
                            |(op_id, dir_id, name, abs, expected_size, mtime_sec, mtime_nsec)| {
                                let f = open_read_nofollow(abs).with_context(|| {
                                    format!("读取本地文件失败：{}", abs.display())
                                })?;
                                let meta = f.metadata()?;
                                ensure!(
                                    meta.len() == *expected_size,
                                    "本地文件大小在读取期间改变：{}",
                                    abs.display()
                                );
                                let mut data = Vec::with_capacity(*expected_size as usize);
                                f.take(*expected_size + 1).read_to_end(&mut data)?;
                                ensure!(
                                    data.len() as u64 == *expected_size,
                                    "本地文件大小在读取期间改变：{}",
                                    abs.display()
                                );
                                let digest = XxHash3_128::oneshot(&data).to_le_bytes();
                                #[cfg(unix)]
                                let mode = {
                                    use std::os::unix::fs::PermissionsExt;
                                    meta.permissions().mode()
                                };
                                #[cfg(not(unix))]
                                let mode = 0u32;
                                Ok(PackedFile {
                                    op_id: *op_id,
                                    dir_id: *dir_id,
                                    name: name.clone(),
                                    mtime_sec: *mtime_sec,
                                    mtime_nsec: *mtime_nsec,
                                    mode,
                                    xxh3_128: digest,
                                    data,
                                })
                            },
                        )
                        .collect();
                    let packed = packed?;
                    let batch_bytes: u64 = packed.iter().map(|p| p.data.len() as u64).sum();
                    let payload = encode_pack_frame(&packed);
                    write_frame(
                        &mut lane,
                        &Frame {
                            msg_type: MsgType::PackFrame,
                            flags: if is_last { FLAG_EOS } else { 0 },
                            stream_id: sid,
                            payload,
                        },
                        true,
                    )?;
                    self.bytes_sent.fetch_add(batch_bytes, Relaxed);
                    progress.bytes.fetch_add(batch_bytes, Relaxed);

                    let ack_frame = read_frame(&mut lane)?;
                    ack_frame.check_error()?;
                    ensure!(
                        ack_frame.msg_type == MsgType::BatchAck,
                        "小文件批量确认消息类型不匹配"
                    );
                    let outcomes = decode_batch_ack(&ack_frame.payload)?;
                    on_ack(outcomes);
                }

                self.checkin_data_lane(lane);
                Ok(())
            })
    }

    // --- High-Throughput Small-File Packed Download (Zero Per-File RTT) ---

    pub fn stream_get_small_files(
        &self,
        root_path: &str,
        files: &[(u32, String, u64)], // (op_id, rel_path, expected_size)
        lanes: usize,
        progress: &Progress,
        on_file: &(dyn Fn(PackedFile) -> Result<()> + Sync),
    ) -> Result<()> {
        if files.is_empty() {
            return Ok(());
        }
        let lane_count = lanes.clamp(1, 6).min(files.len().div_ceil(32).max(1));
        let chunk_size = files.len().div_ceil(lane_count);

        files
            .par_chunks(chunk_size)
            .try_for_each(|slice| -> Result<()> {
                let mut dir_index: HashMap<String, u32> = HashMap::new();
                let mut dirs: Vec<String> = vec![String::new()];
                dir_index.insert(String::new(), 0);
                let mut items = Vec::with_capacity(slice.len());
                for (op_id, rel, expected_size) in slice {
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
                    });
                }

                let mut lane = self.checkout_data_lane(LaneKind::SmallBatch)?;
                let sid = self.next_id();
                let init = StreamGetInitReq {
                    root_path: root_path.to_owned(),
                    dirs,
                    files: items,
                };
                write_frame(
                    &mut lane,
                    &Frame::json(MsgType::StreamGetInit, sid, &init)?,
                    true,
                )?;

                loop {
                    ensure!(!progress.cancel.load(Relaxed), "操作已取消");
                    let frame = read_frame(&mut lane)?;
                    frame.check_error()?;
                    ensure!(
                        frame.msg_type == MsgType::PackFrame,
                        "小文件下载流收到意外帧"
                    );
                    if !frame.payload.is_empty() {
                        let packed = decode_pack_frame(&frame.payload)?;
                        let bytes: u64 = packed.iter().map(|p| p.data.len() as u64).sum();
                        self.bytes_recv.fetch_add(bytes, Relaxed);
                        packed.into_par_iter().try_for_each(|pf| {
                            let actual = XxHash3_128::oneshot(&pf.data).to_le_bytes();
                            ensure!(actual == pf.xxh3_128, "下载小文件摘要不匹配：{}", pf.name);
                            on_file(pf)
                        })?;
                    }
                    if frame.is_eos() {
                        break;
                    }
                }
                self.checkin_data_lane(lane);
                Ok(())
            })
    }

    // --- Large-File Upload (Adaptive LZ4 + Block-Level Delta Sync + Resume) ---

    #[allow(clippy::too_many_arguments)]
    pub fn put_large_file(
        &self,
        root_path: &str,
        rel_path: &str,
        src_path: &Path,
        size: u64,
        mtime_sec: i64,
        mtime_nsec: u32,
        replace_existing: bool,
        deletion: Deletion,
        version_folder: &str,
        version_style: Style,
        timestamp_tag: &str,
        transfer_token: &str,
        progress: &Progress,
    ) -> Result<BatchOpOutcome> {
        let mut lane = self.checkout_data_lane(LaneKind::LargeFile)?;
        let sid = self.next_id();
        #[cfg(unix)]
        let mode = {
            use std::os::unix::fs::PermissionsExt;
            std::fs::symlink_metadata(src_path)
                .map(|m| m.permissions().mode())
                .unwrap_or(0o644)
        };
        #[cfg(not(unix))]
        let mode = 0u32;

        let want_delta = replace_existing
            && size >= DELTA_MIN_FILE_SIZE
            && (self.capabilities & CAP_DELTA_SYNC != 0);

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
        let resp_frame = read_frame(&mut lane)?;
        let resp: PutFileInitResp = resp_frame.decode_json()?;

        let delta_sig = if resp.can_delta && resp.resume_offset == 0 {
            prefetched_sig
        } else {
            None
        };

        let (total_size, xxh3_128) = if let Some(sig) = delta_sig {
            let mut use_lz4 = !lz4::is_precompressed_name(rel_path);
            let (total, hash, _matched) =
                fs_ops::build_delta_ops(src_path, &sig, &progress.cancel, |ops| {
                    let payload = encode_delta_ops(&ops);
                    let wire_len = payload.len() as u64;
                    write_frame(
                        &mut lane,
                        &Frame {
                            msg_type: MsgType::DeltaPatchFrame,
                            flags: 0,
                            stream_id: sid,
                            payload,
                        },
                        use_lz4,
                    )?;
                    self.bytes_sent.fetch_add(wire_len, Relaxed);
                    let logical: u64 = ops
                        .iter()
                        .map(|op| match op {
                            DeltaOp::CopyOld { len, .. } => *len as u64,
                            DeltaOp::Literal(d) => d.len() as u64,
                        })
                        .sum();
                    progress.bytes.fetch_add(logical, Relaxed);
                    use_lz4 = !lz4::is_precompressed_name(rel_path);
                    Ok(())
                })?;
            (total, hash)
        } else {
            let mut src = open_read_nofollow(src_path)?;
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
                            let take = (rem as usize).min(buf.len());
                            src.read_exact(&mut buf[..take])?;
                            hasher.write(&buf[..take]);
                            rem -= take as u64;
                        }
                        start_offset = resp.resume_offset;
                        progress.bytes.fetch_add(start_offset, Relaxed);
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
            let mut buf = vec![0u8; 1024 * 1024];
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
                write_frame(
                    &mut lane,
                    &Frame {
                        msg_type: MsgType::FileDataChunk,
                        flags,
                        stream_id: sid,
                        payload: buf[..filled].to_vec(),
                    },
                    use_lz4,
                )?;
                self.bytes_sent.fetch_add(filled as u64, Relaxed);
                progress.bytes.fetch_add(filled as u64, Relaxed);
            }
            (total, hasher.finish_128().to_le_bytes())
        };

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
        let fin_frame = read_frame(&mut lane)?;
        let outcome: BatchOpOutcome = fin_frame.decode_json()?;
        self.checkin_data_lane(lane);
        Ok(outcome)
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
        expected_size: u64,
        progress: &Progress,
    ) -> Result<[u8; 16]> {
        let mut lane = self.checkout_data_lane(LaneKind::LargeFile)?;
        let sid = self.next_id();
        let init = GetFileInitReq {
            root_path: root_path.to_owned(),
            rel_path: rel_path.to_owned(),
            offset: 0,
            expected_size,
            allow_lz4: true,
        };
        write_frame(
            &mut lane,
            &Frame::json(MsgType::GetFileInit, sid, &init)?,
            false,
        )?;
        let resp_frame = read_frame(&mut lane)?;
        let resp: GetFileInitResp = resp_frame.decode_json()?;
        ensure!(
            resp.size == expected_size,
            "远程文件大小与预览不一致（预期 {}，实际 {}）",
            expected_size,
            resp.size
        );

        let mut hasher = XxHash3_128::new();
        let mut total = 0u64;
        loop {
            ensure!(!progress.cancel.load(Relaxed), "操作已取消");
            let frame = read_frame(&mut lane)?;
            frame.check_error()?;
            ensure!(
                frame.msg_type == MsgType::FileDataChunk,
                "下载文件收到意外帧"
            );
            if !frame.payload.is_empty() {
                dst.write_all(&frame.payload)?;
                hasher.write(&frame.payload);
                total += frame.payload.len() as u64;
                self.bytes_recv
                    .fetch_add(frame.payload.len() as u64, Relaxed);
                progress.read.fetch_add(frame.payload.len() as u64, Relaxed);
            }
            if frame.is_eos() {
                break;
            }
        }
        ensure!(total == expected_size, "下载远程文件不完整");
        self.checkin_data_lane(lane);
        Ok(hasher.finish_128().to_le_bytes())
    }
}
