//! Thread-safe JNI bridge exposing `sfs-peer` v2 core to the Android Kotlin + Jetpack Compose app.
//!
//! All heavy networking, mTLS 1.3 encryption, full-duplex transfer pipelining, and disk I/O
//! run natively in Rust threads. Kotlin interacts via lightweight JSON snapshots & commands.
use anyhow::{Context, Result, anyhow};
use jni::JNIEnv;
use jni::objects::{GlobalRef, JClass, JObject, JString, JValue};
use jni::sys::{jboolean, jint, jlong, jstring};
use serde::{Deserialize, Serialize};
use sfs_peer::discovery::{self, primary_lan_ip};
use sfs_peer::fs_ops::{self, SecurityPolicy};
use sfs_peer::host::{PeerHost, SimpleProgress};
use sfs_peer::platform::MutexExt;
use sfs_peer::server::UserPairReply;
use sfs_peer::sync_config::SyncOptions;
use sfs_peer::transfer::{
    SyncActionKind, SyncDirectionMode, SyncPreview, TransferSummary, apply_preview_overrides,
    execute_dir_sync, execute_dir_sync_with_options, execute_local_dir_sync,
    execute_local_dir_sync_with_options, preview_dir_sync, preview_dir_sync_with_options,
    preview_local_dir_sync, preview_local_dir_sync_with_options, receive_remote_paths,
    send_local_paths,
};
use sfs_peer::{PeerManager, get_active_session, list_active_sessions};
use sfs_protocol::identity::{AccessScope, DeviceForm, PeerOs, short_id};
use sfs_protocol::wire::{ListDirReq, MkdirReq};
use std::collections::VecDeque;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{
    AtomicU8, AtomicU64,
    Ordering::{self, Relaxed},
};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

const JOB_RUNNING: u8 = 0;
const JOB_COMPLETED: u8 = 1;
const JOB_FAILED: u8 = 2;

struct ActiveJobState {
    job_id: u64,
    kind: String,
    state: AtomicU8,
    error: Mutex<String>,
    summary: Mutex<Option<TransferSummary>>,
    progress: Arc<SimpleProgress>,
    rate_samples: Mutex<VecDeque<(Instant, u64)>>,
    started_at: Instant,
    finished_at: Mutex<Option<Instant>>,
}

impl ActiveJobState {
    fn new(job_id: u64, kind: impl Into<String>) -> Arc<Self> {
        Arc::new(Self {
            job_id,
            kind: kind.into(),
            state: AtomicU8::new(JOB_RUNNING),
            error: Mutex::new(String::new()),
            summary: Mutex::new(None),
            progress: SimpleProgress::new(),
            rate_samples: Mutex::new(VecDeque::new()),
            started_at: Instant::now(),
            finished_at: Mutex::new(None),
        })
    }

    fn is_running(&self) -> bool {
        self.state.load(Ordering::Acquire) == JOB_RUNNING
    }

    fn elapsed(&self, now: Instant) -> Duration {
        let end = self.finished_at.lock_ok().unwrap_or(now);
        end.saturating_duration_since(self.started_at)
    }

    fn speed_bps(&self, now: Instant, bytes_done: u64) -> u64 {
        let mut q = self.rate_samples.lock_ok();
        if let Some(&(at, prev)) = q.back() {
            let age = now.saturating_duration_since(at);
            if bytes_done < prev || age > Duration::from_secs(3) {
                q.clear();
            } else if age >= Duration::from_millis(200) {
                q.push_back((now, bytes_done));
            }
        } else {
            q.push_back((now, bytes_done));
        }
        while q.len() > 2 && now.saturating_duration_since(q[1].0) >= Duration::from_secs(2) {
            q.pop_front();
        }
        if q.len() >= 2 {
            let (t0, b0) = q[0];
            let dt = now.saturating_duration_since(t0).as_secs_f64();
            if dt > 0.05 {
                return ((bytes_done.saturating_sub(b0)) as f64 / dt) as u64;
            }
        }
        let dt = now.saturating_duration_since(self.started_at).as_secs_f64();
        if dt > 0.1 && bytes_done > 0 {
            (bytes_done as f64 / dt) as u64
        } else {
            0
        }
    }
}

/// Android host implementation pushing published file paths asynchronously to MediaStore.
pub struct AndroidPeerHost {
    media_tx: crossbeam_channel::Sender<String>,
}

impl AndroidPeerHost {
    pub fn new(media_tx: crossbeam_channel::Sender<String>) -> Self {
        Self { media_tx }
    }
}

impl PeerHost for AndroidPeerHost {
    fn on_file_published(&self, path: &Path) {
        if let Some(s) = path.to_str() {
            // Only notify Android MediaStore for non-hidden files inside shared storage;
            // skip private app dirs, dotfiles, and temp artifacts to avoid MediaProvider churn.
            let under_shared = s.starts_with("/storage/") || s.starts_with("/sdcard/");
            let hidden = path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with('.'));
            if under_shared && !hidden {
                let _ = self.media_tx.try_send(s.to_owned());
            }
        }
    }
}

struct ServingRateTracker {
    samples: VecDeque<(Instant, u64, u64)>,
    send_bps: u64,
    recv_bps: u64,
}

impl ServingRateTracker {
    fn new() -> Self {
        Self {
            samples: VecDeque::new(),
            send_bps: 0,
            recv_bps: 0,
        }
    }

    fn update(&mut self, now: Instant, sent: u64, recv: u64) -> (u64, u64) {
        let window = Duration::from_secs(2);
        if let Some(&(at, s, r)) = self.samples.back() {
            let age = now.saturating_duration_since(at);
            if sent < s || recv < r || age > window {
                self.samples.clear();
                self.send_bps = 0;
                self.recv_bps = 0;
            } else if age < Duration::from_millis(200) {
                return (self.send_bps, self.recv_bps);
            }
        }
        self.samples.push_back((now, sent, recv));
        while self.samples.len() > 2 && now.saturating_duration_since(self.samples[1].0) >= window {
            self.samples.pop_front();
        }
        let (t0, s0, r0) = self.samples[0];
        let dt = now.saturating_duration_since(t0).as_secs_f64();
        if dt > 0.05 {
            self.send_bps = ((sent - s0) as f64 / dt) as u64;
            self.recv_bps = ((recv - r0) as f64 / dt) as u64;
        }
        (self.send_bps, self.recv_bps)
    }

    fn reset(&mut self) {
        self.samples.clear();
        self.send_bps = 0;
        self.recv_bps = 0;
    }
}

struct AndroidCore {
    manager: Mutex<PeerManager>,
    host: Arc<dyn PeerHost>,
    data_dir: PathBuf,
    next_job_id: AtomicU64,
    active_job: Mutex<Option<Arc<ActiveJobState>>>,
    active_preview: Mutex<Option<(Arc<SimpleProgress>, Instant)>>,
    next_preview_id: AtomicU64,
    cached_preview: Mutex<Option<(u64, String, Arc<SyncPreview>)>>,
    cached_lan_ip: Mutex<(Option<Instant>, String)>,
    serving_rates: Mutex<ServingRateTracker>,
}

static CORE: OnceLock<Arc<AndroidCore>> = OnceLock::new();
static MEDIA_CALLBACK: Mutex<Option<Arc<(jni::JavaVM, GlobalRef)>>> = Mutex::new(None);

fn init_core(data_dir: PathBuf, initial_name: Option<String>) -> Arc<AndroidCore> {
    CORE.get_or_init(|| {
        // Bounded queue so stalled MediaProvider can never OOM native RAM during 100k-file syncs.
        let (media_tx, media_rx) = crossbeam_channel::bounded::<String>(8192);
        // Background debounced MediaStore notifier (large batch & 1.5s debounce avoids
        // hammering Android's MediaProvider FUSE daemon mid-transfer!)
        let _ = std::thread::Builder::new()
            .name("sfs-media-scan".into())
            .spawn(move || {
                let mut batch = Vec::with_capacity(256);
                while let Ok(first) = media_rx.recv() {
                    batch.clear();
                    batch.push(first);
                    let deadline = Instant::now() + Duration::from_millis(1500);
                    while batch.len() < 256 {
                        let rem = deadline.saturating_duration_since(Instant::now());
                        if rem.is_zero() {
                            break;
                        }
                        match media_rx.recv_timeout(rem) {
                            Ok(p) => batch.push(p),
                            Err(_) => break,
                        }
                    }
                    notify_kotlin_media_scan(&batch);
                }
            });

        let host: Arc<dyn PeerHost> = Arc::new(AndroidPeerHost::new(media_tx));
        let mut mgr = PeerManager::with_host(data_dir.clone(), host.clone());
        mgr.keep_listening_while_connected = true;
        if let Some(name) = initial_name {
            let trimmed = name.trim();
            if !trimmed.is_empty() {
                let cur = mgr.store_snapshot().device_name;
                if cur == "Android 设备" || cur == "ShadowFileSync" || cur == "localhost" {
                    mgr.set_device_name(trimmed.to_owned());
                }
            }
        }
        Arc::new(AndroidCore {
            manager: Mutex::new(mgr),
            host,
            data_dir,
            next_job_id: AtomicU64::new(1),
            active_job: Mutex::new(None),
            active_preview: Mutex::new(None),
            next_preview_id: AtomicU64::new(1),
            cached_preview: Mutex::new(None),
            cached_lan_ip: Mutex::new((None, String::new())),
            serving_rates: Mutex::new(ServingRateTracker::new()),
        })
    })
    .clone()
}

fn core() -> Result<Arc<AndroidCore>> {
    CORE.get()
        .cloned()
        .ok_or_else(|| anyhow!("正在启动中，请稍后再试"))
}

fn notify_kotlin_media_scan(paths: &[String]) {
    let cb = MEDIA_CALLBACK.lock_ok().clone();
    let Some(cb) = cb else {
        return;
    };
    let (ref vm, ref class_ref) = *cb;
    // Attach the long-lived `sfs-media-scan` thread once as a JVM daemon (subsequent calls
    // hit the fast `GetEnv` path with zero attach/detach churn) and pop local refs via frame.
    let Ok(mut env) = vm.attach_current_thread_as_daemon() else {
        return;
    };
    let Ok(json) = serde_json::to_string(paths) else {
        return;
    };
    let _ = env.with_local_frame(16, |env| -> jni::errors::Result<()> {
        if let Ok(jjson) = env.new_string(&json) {
            let class = <&JClass>::from(class_ref.as_obj());
            let _ = env.call_static_method(
                class,
                "onFilesPublished",
                "(Ljava/lang/String;)V",
                &[JValue::Object(&JObject::from(jjson))],
            );
        }
        clear_pending_exception(env);
        Ok(())
    });
}

// --- JSON DTOs for Kotlin Compose UI ---

#[derive(Serialize)]
struct ApiResponse<T: Serialize> {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<T>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

fn ok_json<T: Serialize>(data: T) -> String {
    serde_json::to_string(&ApiResponse {
        ok: true,
        data: Some(data),
        error: None,
    })
    .unwrap_or_else(|e| format!(r#"{{"ok":false,"error":"{e}"}}"#))
}

fn err_json(err: impl std::fmt::Display) -> String {
    serde_json::to_string(&ApiResponse::<()> {
        ok: false,
        data: None,
        error: Some(format!("{err:#}")),
    })
    .unwrap_or_else(|_| r#"{"ok":false,"error":"serialization error"}"#.to_owned())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SnapshotDto {
    device_id: String,
    short_id: String,
    device_name: String,
    lan_ip: String,
    listen_port: u16,
    is_discovering: bool,
    is_serving: bool,
    keep_screen_on: bool,
    read_only: bool,
    auto_accept_trusted: bool,
    buffer_mib: u32,
    restricted: bool,
    restricted_roots: Vec<String>,
    serving: Option<ServingDto>,
    pending_incoming: Option<IncomingPairDto>,
    outgoing_connect: Option<OutgoingConnectDto>,
    active_sessions: Vec<ActiveSessionDto>,
    discovered_peers: Vec<DiscoveredPeerDto>,
    trusted_peers: Vec<TrustedPeerDto>,
    active_job: Option<ActiveJobDto>,
    preview_status: Option<PreviewStatusDto>,
    last_error: String,
    last_notice: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PreviewStatusDto {
    stage: String,
    local_scanned: u64,
    remote_scanned: u64,
    current_path: String,
    elapsed_ms: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ServingDto {
    controller_device_id: String,
    controller_name: String,
    controller_os: String,
    controller_form: String,
    controller_addr: String,
    current_activity: String,
    items_processed: u64,
    bytes_sent: u64,
    bytes_recv: u64,
    send_bps: u64,
    recv_bps: u64,
    active_lanes: u32,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct IncomingPairDto {
    peer_device_id: String,
    peer_name: String,
    peer_os: String,
    peer_form: String,
    remote_addr: String,
    sas_digits: String,
    sas_colors: [u8; 3],
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct OutgoingConnectDto {
    target_label: String,
    peer_name: Option<String>,
    peer_os: Option<String>,
    peer_form: Option<String>,
    sas_digits: Option<String>,
    sas_colors: Option<[u8; 3]>,
    re_pair: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ActiveSessionDto {
    device_id: String,
    short_id: String,
    device_name: String,
    os: String,
    form: String,
    remote_addr: String,
    remote_endpoint: String,
    rtt_ms: f64,
    read_only: bool,
    restricted: bool,
    reconnecting: bool,
    bytes_sent: u64,
    bytes_recv: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DiscoveredPeerDto {
    device_id: String,
    short_id: String,
    device_name: String,
    os: String,
    form: String,
    addr: String,
    trusted: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TrustedPeerDto {
    device_id: String,
    short_id: String,
    name: String,
    os: String,
    form: String,
    last_addr: String,
    online: bool,
    connected: bool,
    pinned_dirs: Vec<String>,
    recent_dirs: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ActiveJobDto {
    job_id: u64,
    kind: String,
    running: bool,
    completed: bool,
    failed: bool,
    error: String,
    current_file: String,
    items_done: u64,
    items_total: u64,
    bytes_done: u64,
    bytes_total: u64,
    speed_bps: u64,
    avg_speed_bps: u64,
    files_per_sec: f64,
    elapsed_ms: u64,
    summary: Option<TransferSummary>,
}

/// Build the full state snapshot for Kotlin Compose (pure Rust, unit-testable on host!).
pub fn build_snapshot_json() -> Result<String> {
    let c = core()?;
    let mut mgr = c.manager.lock_ok();
    let _ = mgr.poll();

    let snap = mgr.store_snapshot();
    let dev_id = mgr.device_id();
    let lan_ip = {
        let mut cache = c.cached_lan_ip.lock_ok();
        let now = Instant::now();
        let fresh = cache
            .0
            .is_some_and(|at| now.saturating_duration_since(at) < Duration::from_secs(5));
        if fresh {
            cache.1.clone()
        } else {
            let ip = primary_lan_ip()
                .map(|ip| ip.to_string())
                .unwrap_or_default();
            *cache = (Some(now), ip.clone());
            ip
        }
    };
    let listen_port = mgr.listen_port().unwrap_or(0);
    let is_discovering = mgr.is_discovering();
    let serving_raw = mgr.serving_status();
    let is_serving = serving_raw.is_some();

    let serving = if let Some(st) = serving_raw {
        let (send_bps, recv_bps) =
            c.serving_rates
                .lock_ok()
                .update(Instant::now(), st.bytes_sent, st.bytes_recv);
        Some(ServingDto {
            controller_device_id: st.controller_device_id,
            controller_name: st.controller_name,
            controller_os: st.controller_os.label().to_owned(),
            controller_form: st.controller_form.wire_str().to_owned(),
            controller_addr: st.controller_addr,
            current_activity: st.current_activity,
            items_processed: st.items_processed,
            bytes_sent: st.bytes_sent,
            bytes_recv: st.bytes_recv,
            send_bps,
            recv_bps,
            active_lanes: st.active_lanes,
        })
    } else {
        c.serving_rates.lock_ok().reset();
        None
    };

    let pending_incoming = mgr.pending_incoming.as_ref().map(|p| IncomingPairDto {
        peer_device_id: p.peer_device_id.clone(),
        peer_name: p.peer_name.clone(),
        peer_os: p.peer_os.label().to_owned(),
        peer_form: p.peer_form.wire_str().to_owned(),
        remote_addr: p.remote_addr.ip().to_string(),
        sas_digits: p.sas.digits.clone(),
        sas_colors: p.sas.colors,
    });

    let outgoing_connect = mgr.outgoing_connect.as_ref().map(|job| {
        let ps = job.pair_state.lock_ok().clone();
        OutgoingConnectDto {
            target_label: job.target_label.clone(),
            peer_name: ps.as_ref().map(|s| s.peer_name.clone()),
            peer_os: ps.as_ref().map(|s| s.peer_os.label().to_owned()),
            peer_form: ps.as_ref().map(|s| s.peer_form.wire_str().to_owned()),
            sas_digits: ps.as_ref().map(|s| s.sas.digits.clone()),
            sas_colors: ps.as_ref().map(|s| s.sas.colors),
            re_pair: ps.as_ref().is_some_and(|s| s.re_pair),
        }
    });

    let sessions = list_active_sessions();
    let active_sessions: Vec<ActiveSessionDto> = sessions
        .iter()
        .map(|s| ActiveSessionDto {
            device_id: s.device_id.clone(),
            short_id: short_id(&s.device_id),
            device_name: s.device_name.clone(),
            os: s.os.label().to_owned(),
            form: s.form.wire_str().to_owned(),
            remote_addr: s.remote_addr.ip().to_string(),
            remote_endpoint: s.remote_addr.to_string(),
            rtt_ms: (s.rtt.as_secs_f64() * 1000.0).max(0.1),
            read_only: s.read_only.load(Relaxed),
            restricted: s.restricted.load(Relaxed),
            reconnecting: s.reconnecting.load(Relaxed),
            bytes_sent: s.bytes_sent.load(Relaxed),
            bytes_recv: s.bytes_recv.load(Relaxed),
        })
        .collect();

    let raw_discovered = mgr.discovered_peers();
    let discovered_peers: Vec<DiscoveredPeerDto> = raw_discovered
        .iter()
        .filter(|p| get_active_session(&p.device_id).is_none())
        .map(|p| DiscoveredPeerDto {
            device_id: p.device_id.clone(),
            short_id: short_id(&p.device_id),
            device_name: p.device_name.clone(),
            os: p.os.label().to_owned(),
            form: p.form.wire_str().to_owned(),
            addr: p
                .addrs
                .first()
                .map(|a| a.ip().to_string())
                .unwrap_or_default(),
            trusted: snap.trusted.contains_key(&p.device_id),
        })
        .collect();

    let mut trusted_list: Vec<_> = snap.trusted.values().cloned().collect();
    trusted_list.sort_by_key(|a| a.name.to_lowercase());
    let trusted_peers: Vec<TrustedPeerDto> = trusted_list
        .into_iter()
        .map(|tp| {
            let connected = get_active_session(&tp.device_id).is_some();
            let online = connected || raw_discovered.iter().any(|d| d.device_id == tp.device_id);
            TrustedPeerDto {
                short_id: short_id(&tp.device_id),
                device_id: tp.device_id,
                name: tp.name,
                os: tp.os.label().to_owned(),
                form: tp.form.wire_str().to_owned(),
                last_addr: tp.last_addrs.first().cloned().unwrap_or_default(),
                online,
                connected,
                pinned_dirs: tp.pinned_dirs,
                recent_dirs: tp.recent_dirs,
            }
        })
        .collect();

    let (restricted, restricted_roots) = match &snap.access_scope {
        AccessScope::FullAccess => (false, Vec::new()),
        AccessScope::RestrictedRoots { roots } => (
            true,
            roots
                .iter()
                .map(|p| SecurityPolicy::to_wire_path(p))
                .collect(),
        ),
    };

    let active_job = c.active_job.lock_ok().as_ref().map(|j| {
        let st = j.state.load(Ordering::Acquire);
        let running = st == JOB_RUNNING;
        let completed = st == JOB_COMPLETED;
        let failed = st == JOB_FAILED;
        let now = Instant::now();
        let elapsed = j.elapsed(now);
        let elapsed_secs = elapsed.as_secs_f64();
        let elapsed_ms = elapsed.as_millis() as u64;
        let bytes_done = j
            .progress
            .bytes
            .load(Ordering::Relaxed)
            .saturating_add(j.progress.read.load(Ordering::Relaxed));
        let items_done = j.progress.items_done.load(Ordering::Relaxed);
        let summary = j.summary.lock_ok().clone();
        let speed_bps = if running {
            j.speed_bps(now, bytes_done)
        } else {
            0
        };
        let total_logical_bytes = summary
            .as_ref()
            .map(|s| s.bytes_transferred)
            .unwrap_or(bytes_done);
        let avg_speed_bps = if elapsed_secs > 0.05 && total_logical_bytes > 0 {
            (total_logical_bytes as f64 / elapsed_secs) as u64
        } else {
            speed_bps
        };
        let total_files = summary
            .as_ref()
            .map(|s| s.files_transferred)
            .unwrap_or(items_done);
        let files_per_sec = if elapsed_secs > 0.05 && total_files > 0 {
            total_files as f64 / elapsed_secs
        } else {
            0.0
        };
        ActiveJobDto {
            job_id: j.job_id,
            kind: j.kind.clone(),
            running,
            completed,
            failed,
            error: j.error.lock_ok().clone(),
            current_file: j.progress.current(),
            items_done,
            items_total: j.progress.items_total.load(Ordering::Relaxed),
            bytes_done,
            bytes_total: j.progress.bytes_total.load(Ordering::Relaxed),
            speed_bps,
            avg_speed_bps,
            files_per_sec,
            elapsed_ms,
            summary,
        }
    });

    let preview_status = c
        .active_preview
        .lock_ok()
        .as_ref()
        .map(|(p, started)| PreviewStatusDto {
            stage: p.stage(),
            local_scanned: p.local_scanned.load(Ordering::Relaxed),
            remote_scanned: p.remote_scanned.load(Ordering::Relaxed),
            current_path: p.current(),
            elapsed_ms: started.elapsed().as_millis() as u64,
        });

    // Keep Android screen awake whenever actively transferring, scanning/comparing, serving,
    // or completing an accepted pairing handoff!
    let job_running = active_job.as_ref().is_some_and(|j| j.running);
    let preview_running = preview_status.is_some();
    let keep_screen_on = mgr.is_serving_or_accepting() || job_running || preview_running;

    let dto = SnapshotDto {
        short_id: short_id(&dev_id),
        device_id: dev_id,
        device_name: snap.device_name,
        lan_ip,
        listen_port,
        is_discovering,
        is_serving,
        keep_screen_on,
        read_only: snap.read_only,
        auto_accept_trusted: snap.auto_accept_trusted,
        buffer_mib: snap.buffer_mib,
        restricted,
        restricted_roots,
        serving,
        pending_incoming,
        outgoing_connect,
        active_sessions,
        discovered_peers,
        trusted_peers,
        active_job,
        preview_status,
        last_error: mgr.last_error.clone(),
        last_notice: mgr.last_notice.clone(),
    };
    Ok(ok_json(dto))
}

fn spawn_transfer_job(
    c: &Arc<AndroidCore>,
    kind: &str,
    work: impl FnOnce(Arc<SimpleProgress>) -> Result<TransferSummary> + Send + 'static,
) -> Result<u64> {
    let mut slot = c.active_job.lock_ok();
    if let Some(prev) = slot.as_ref()
        && prev.is_running()
    {
        anyhow::bail!("当前已有正在进行的传输任务，请等待完成或先取消");
    }
    let job_id = c.next_job_id.fetch_add(1, Ordering::Relaxed);
    let job = ActiveJobState::new(job_id, kind);
    *slot = Some(job.clone());
    drop(slot);

    if let Err(e) = std::thread::Builder::new()
        .name(format!("sfs-job-{job_id}"))
        .spawn(move || {
            struct RunningGuard(Arc<ActiveJobState>);
            impl Drop for RunningGuard {
                fn drop(&mut self) {
                    let _ = self.0.state.compare_exchange(
                        JOB_RUNNING,
                        JOB_FAILED,
                        Ordering::Release,
                        Ordering::Relaxed,
                    );
                }
            }
            let _guard = RunningGuard(job.clone());
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                work(job.progress.clone())
            }));
            match res {
                Ok(Ok(summary)) => {
                    *job.finished_at.lock_ok() = Some(Instant::now());
                    *job.summary.lock_ok() = Some(summary);
                    job.state.store(JOB_COMPLETED, Ordering::Release);
                }
                Ok(Err(e)) => {
                    *job.finished_at.lock_ok() = Some(Instant::now());
                    *job.error.lock_ok() = format!("{e:#}");
                    job.state.store(JOB_FAILED, Ordering::Release);
                }
                Err(_) => {
                    *job.finished_at.lock_ok() = Some(Instant::now());
                    *job.error.lock_ok() = "传输后台任务发生内部异常，已安全中止".into();
                    job.state.store(JOB_FAILED, Ordering::Release);
                }
            }
        })
    {
        let mut slot = c.active_job.lock_ok();
        if slot.as_ref().is_some_and(|cur| cur.job_id == job_id) {
            *slot = None;
        }
        return Err(e).context("启动传输后台线程失败");
    }
    Ok(job_id)
}

// --- JNI Helpers ---

fn clear_pending_exception(env: &mut JNIEnv<'_>) {
    if env.exception_check().unwrap_or(false) {
        let _ = env.exception_clear();
    }
}

fn get_string(env: &mut JNIEnv<'_>, s: &JString<'_>) -> Result<String> {
    match env.get_string(s) {
        Ok(js) => Ok(js.into()),
        Err(e) => {
            clear_pending_exception(env);
            Err(e.into())
        }
    }
}

fn to_jstring(env: &mut JNIEnv<'_>, s: &str) -> jstring {
    clear_pending_exception(env);
    match env.new_string(s) {
        Ok(js) => js.into_raw(),
        Err(_) => {
            clear_pending_exception(env);
            env.new_string(r#"{"ok":false,"error":"native string error"}"#)
                .map(|js| js.into_raw())
                .unwrap_or_else(|_| {
                    clear_pending_exception(env);
                    std::ptr::null_mut()
                })
        }
    }
}

/// Panic-safe FFI guard for JNI functions returning JSON strings.
fn jni_str(env: &mut JNIEnv<'_>, f: impl FnOnce(&mut JNIEnv<'_>) -> Result<String>) -> jstring {
    let json = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(env))) {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => err_json(e),
        Err(_) => err_json("本地核心发生内部异常"),
    };
    clear_pending_exception(env);
    to_jstring(env, &json)
}

/// Panic-safe FFI guard for void JNI functions that do not use `JNIEnv`.
fn jni_void(f: impl FnOnce()) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
}

/// Panic- and exception-safe FFI guard for void JNI functions that inspect `JNIEnv`.
fn jni_void_env(env: &mut JNIEnv<'_>, f: impl FnOnce(&mut JNIEnv<'_>)) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(env)));
    clear_pending_exception(env);
}

// --- Exported JNI Entry Points (`io.shadowfilesync.android.nativebridge.SfsNative`) ---

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_shadowfilesync_android_nativebridge_SfsNative_nativeInit(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    data_dir: JString<'_>,
    device_name: JString<'_>,
) -> jstring {
    jni_str(&mut env, |env| {
        // Resolve the real `java.lang.Class` via `find_class` so `MEDIA_CALLBACK` always holds
        // a valid `jclass` GlobalRef even if invoked via non-static dispatch.
        if let Ok(vm) = env.get_java_vm() {
            match env
                .find_class("io/shadowfilesync/android/nativebridge/SfsNative")
                .and_then(|cls| env.new_global_ref(cls))
            {
                Ok(gref) => *MEDIA_CALLBACK.lock_ok() = Some(Arc::new((vm, gref))),
                Err(_) => clear_pending_exception(env),
            }
        }
        let dir = get_string(env, &data_dir)?;
        let name = get_string(env, &device_name).ok();
        let _ = init_core(PathBuf::from(dir), name);
        Ok(ok_json(true))
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_shadowfilesync_android_nativebridge_SfsNative_nativeSetNetworkInterfaces(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    ifaces_json: JString<'_>,
) {
    jni_void_env(&mut env, |env| {
        if let Ok(raw) = get_string(env, &ifaces_json)
            && let Ok(pairs) = serde_json::from_str::<Vec<(String, String)>>(&raw)
        {
            let parsed: Vec<(Ipv4Addr, Ipv4Addr)> = pairs
                .into_iter()
                .filter_map(|(ip, bcast)| Some((ip.parse().ok()?, bcast.parse().ok()?)))
                .collect();
            discovery::set_external_ipv4_interfaces(parsed);
            if let Ok(c) = core() {
                c.cached_lan_ip.lock_ok().0 = None;
            }
        }
    });
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_shadowfilesync_android_nativebridge_SfsNative_nativeEnterPeerView(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
) {
    jni_void(|| {
        if let Ok(c) = core() {
            c.manager.lock_ok().enter_peer_view();
        }
    });
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_shadowfilesync_android_nativebridge_SfsNative_nativeLeavePeerView(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
) {
    jni_void(|| {
        if let Ok(c) = core() {
            c.manager.lock_ok().leave_peer_view();
        }
    });
}

fn should_shutdown_if_idle(mgr: &PeerManager, job_running: bool, preview_running: bool) -> bool {
    !mgr.in_peer_view && !job_running && !preview_running && !mgr.is_serving_or_accepting()
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_shadowfilesync_android_nativebridge_SfsNative_nativeShutdownIfIdle(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
) {
    jni_void(|| {
        if let Ok(c) = core() {
            // Lock manager BEFORE active_job (consistent with build_snapshot_json lock order)
            // and never tear down sessions while UI is back in foreground (`in_peer_view == true`)
            // or while serving / within the post-accept handoff window (`is_serving_or_accepting()`).
            let mut mgr = c.manager.lock_ok();
            let job_running = c
                .active_job
                .lock_ok()
                .as_ref()
                .is_some_and(|j| j.is_running());
            let preview_running = c.active_preview.lock_ok().is_some();
            if should_shutdown_if_idle(&mgr, job_running, preview_running) {
                *c.cached_preview.lock_ok() = None;
                mgr.disconnect_all();
            }
        }
    });
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_shadowfilesync_android_nativebridge_SfsNative_nativePollSnapshot(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
) -> jstring {
    jni_str(&mut env, |_| build_snapshot_json())
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_shadowfilesync_android_nativebridge_SfsNative_nativeSetDeviceName(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    name: JString<'_>,
) {
    jni_void_env(&mut env, |env| {
        if let (Ok(c), Ok(n)) = (core(), get_string(env, &name)) {
            c.manager.lock_ok().set_device_name(n);
        }
    });
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_shadowfilesync_android_nativebridge_SfsNative_nativeSetReadOnly(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    read_only: jboolean,
) {
    jni_void(|| {
        if let Ok(c) = core() {
            c.manager.lock_ok().set_read_only(read_only != 0);
        }
    });
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_shadowfilesync_android_nativebridge_SfsNative_nativeSetAutoAcceptTrusted(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    auto_accept: jboolean,
) {
    jni_void(|| {
        if let Ok(c) = core() {
            c.manager
                .lock_ok()
                .set_auto_accept_trusted(auto_accept != 0);
        }
    });
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_shadowfilesync_android_nativebridge_SfsNative_nativeSetBufferMib(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    mib: jint,
) {
    jni_void(|| {
        if let Ok(c) = core() {
            let _ = c.manager.lock_ok().set_buffer_mib(mib.max(4) as u32);
        }
    });
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_shadowfilesync_android_nativebridge_SfsNative_nativeSetAccessScope(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    restricted: jboolean,
    roots_json: JString<'_>,
) {
    jni_void_env(&mut env, |env| {
        if let Ok(c) = core() {
            let scope = if restricted != 0 {
                let roots: Vec<PathBuf> = get_string(env, &roots_json)
                    .ok()
                    .and_then(|s| serde_json::from_str::<Vec<String>>(&s).ok())
                    .unwrap_or_default()
                    .into_iter()
                    .map(PathBuf::from)
                    .collect();
                AccessScope::RestrictedRoots { roots }
            } else {
                AccessScope::FullAccess
            };
            c.manager.lock_ok().set_access_scope(scope);
        }
    });
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_shadowfilesync_android_nativebridge_SfsNative_nativeForgetTrusted(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    device_id: JString<'_>,
) {
    jni_void_env(&mut env, |env| {
        if let (Ok(c), Ok(id)) = (core(), get_string(env, &device_id)) {
            c.manager.lock_ok().forget_trusted(&id);
        }
    });
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_shadowfilesync_android_nativebridge_SfsNative_nativeConnectDiscovered(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    device_id: JString<'_>,
) -> jstring {
    jni_str(&mut env, |env| {
        let c = core()?;
        let id = get_string(env, &device_id)?;
        let mut mgr = c.manager.lock_ok();
        let peer = mgr
            .discovered_peers()
            .into_iter()
            .find(|p| p.device_id == id)
            .context("该设备已离线，请刷新附近设备")?;
        mgr.connect_discovered(&peer);
        Ok(ok_json(true))
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_shadowfilesync_android_nativebridge_SfsNative_nativeConnectTrusted(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    device_id: JString<'_>,
) -> jstring {
    jni_str(&mut env, |env| {
        let c = core()?;
        let id = get_string(env, &device_id)?;
        c.manager.lock_ok().connect_trusted(&id)?;
        Ok(ok_json(true))
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_shadowfilesync_android_nativebridge_SfsNative_nativeConnectManual(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    addr: JString<'_>,
) -> jstring {
    jni_str(&mut env, |env| {
        let c = core()?;
        let raw = get_string(env, &addr)?;
        c.manager.lock_ok().connect_manual(&raw)?;
        Ok(ok_json(true))
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_shadowfilesync_android_nativebridge_SfsNative_nativeCancelOutgoing(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
) {
    jni_void(|| {
        if let Ok(c) = core() {
            c.manager.lock_ok().cancel_outgoing_connect();
        }
    });
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_shadowfilesync_android_nativebridge_SfsNative_nativeAnswerIncoming(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    accepted: jboolean,
    remember_trust: jboolean,
    read_only: jboolean,
) {
    jni_void(|| {
        if let Ok(c) = core() {
            let mut mgr = c.manager.lock_ok();
            let scope = mgr.store_snapshot().access_scope;
            mgr.answer_incoming(UserPairReply {
                accepted: accepted != 0,
                remember_trust: remember_trust != 0,
                read_only: read_only != 0,
                access_scope: scope,
            });
        }
    });
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_shadowfilesync_android_nativebridge_SfsNative_nativeDisconnectServing(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
) {
    jni_void(|| {
        if let Ok(c) = core() {
            c.manager.lock_ok().disconnect_serving();
        }
    });
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_shadowfilesync_android_nativebridge_SfsNative_nativeDisconnectController(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    device_id: JString<'_>,
) {
    jni_void_env(&mut env, |env| {
        if let (Ok(c), Ok(id)) = (core(), get_string(env, &device_id)) {
            {
                let mut slot = c.cached_preview.lock_ok();
                if slot.as_ref().is_some_and(|(_, dev_id, _)| *dev_id == id) {
                    *slot = None;
                }
            }
            c.manager.lock_ok().disconnect_controller(&id);
        }
    });
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_shadowfilesync_android_nativebridge_SfsNative_nativeClearError(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
) {
    jni_void(|| {
        if let Ok(c) = core() {
            let mut mgr = c.manager.lock_ok();
            mgr.last_error.clear();
            mgr.last_notice.clear();
        }
    });
}

fn parse_nsd_ipv4(ip: &str) -> Option<Ipv4Addr> {
    let addr: Ipv4Addr = ip.trim().parse().ok()?;
    if addr.is_loopback()
        || addr.is_unspecified()
        || addr.is_link_local()
        || addr.is_multicast()
        || addr.is_broadcast()
    {
        return None;
    }
    Some(addr)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_shadowfilesync_android_nativebridge_SfsNative_nativeInjectNsdPeer(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    device_id: JString<'_>,
    name: JString<'_>,
    os_str: JString<'_>,
    form_str: JString<'_>,
    ip_str: JString<'_>,
    port: jint,
) {
    jni_void_env(&mut env, |env| {
        if let (Ok(c), Ok(id), Ok(n), Ok(os), Ok(form), Ok(ip)) = (
            core(),
            get_string(env, &device_id),
            get_string(env, &name),
            get_string(env, &os_str),
            get_string(env, &form_str),
            get_string(env, &ip_str),
        ) && let Some(parsed_ip) = parse_nsd_ipv4(&ip)
            && (1..=65535).contains(&port)
        {
            c.manager.lock_ok().inject_discovered_peer(
                id,
                n,
                PeerOs::from_wire_str(&os),
                DeviceForm::from_wire_str(&form),
                port as u16,
                vec![SocketAddr::new(IpAddr::V4(parsed_ip), port as u16)],
            );
        }
    });
}

// --- Remote & Local Directory Browser JNI Calls ---

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_shadowfilesync_android_nativebridge_SfsNative_nativeGetRemoteRoots(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    device_id: JString<'_>,
) -> jstring {
    jni_str(&mut env, |env| {
        let id = get_string(env, &device_id)?;
        let sess = get_active_session(&id).context("设备未连接或已断开")?;
        let roots = sess.get_roots(None)?;
        Ok(ok_json(roots))
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_shadowfilesync_android_nativebridge_SfsNative_nativeListRemoteDir(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    device_id: JString<'_>,
    path: JString<'_>,
    include_files: jboolean,
    include_hidden: jboolean,
    bypass_cache: jboolean,
) -> jstring {
    jni_str(&mut env, |env| {
        let id = get_string(env, &device_id)?;
        let path = get_string(env, &path)?;
        let sess = get_active_session(&id).context("设备未连接或已断开")?;
        let page = sess.list_dir_cached(
            &path,
            include_files != 0,
            include_hidden != 0,
            bypass_cache != 0,
        )?;
        Ok(ok_json(&*page))
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_shadowfilesync_android_nativebridge_SfsNative_nativeRemoteMkdir(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    device_id: JString<'_>,
    parent_path: JString<'_>,
    name: JString<'_>,
) -> jstring {
    jni_str(&mut env, |env| {
        let id = get_string(env, &device_id)?;
        let parent = get_string(env, &parent_path)?;
        let name = get_string(env, &name)?;
        let sess = get_active_session(&id).context("设备未连接或已断开")?;
        let resp = sess.mkdir(&parent, &name)?;
        Ok(ok_json(resp))
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_shadowfilesync_android_nativebridge_SfsNative_nativeGetLocalRoots(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
) -> jstring {
    jni_str(&mut env, |_| {
        let c = core()?;
        let policy = SecurityPolicy::new(c.data_dir.clone(), AccessScope::FullAccess, false);
        let name = c.manager.lock_ok().store_snapshot().device_name;
        let roots = fs_ops::collect_roots(&policy, &name, c.host.as_ref());
        Ok(ok_json(roots))
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_shadowfilesync_android_nativebridge_SfsNative_nativeListLocalDir(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    path: JString<'_>,
    include_files: jboolean,
    include_hidden: jboolean,
) -> jstring {
    jni_str(&mut env, |env| {
        let c = core()?;
        let path = get_string(env, &path)?;
        let policy = SecurityPolicy::new(c.data_dir.clone(), AccessScope::FullAccess, false);
        let page = fs_ops::list_directory(
            &policy,
            &ListDirReq {
                path,
                include_files: include_files != 0,
                include_hidden: include_hidden != 0,
                unlimited: false,
            },
        )?;
        Ok(ok_json(page))
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_shadowfilesync_android_nativebridge_SfsNative_nativeLocalMkdir(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    parent_path: JString<'_>,
    name: JString<'_>,
) -> jstring {
    jni_str(&mut env, |env| {
        let c = core()?;
        let parent = get_string(env, &parent_path)?;
        let name = get_string(env, &name)?;
        let policy = SecurityPolicy::new(c.data_dir.clone(), AccessScope::FullAccess, false);
        let resp = fs_ops::create_directory(
            &policy,
            &MkdirReq {
                parent_path: parent,
                name,
            },
        )?;
        Ok(ok_json(resp))
    })
}

// --- High-Throughput v2 Transfer & Directory Sync Jobs ---

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_shadowfilesync_android_nativebridge_SfsNative_nativeStartSendPaths(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    device_id: JString<'_>,
    local_paths_json: JString<'_>,
    remote_dir: JString<'_>,
    overwrite: jboolean,
) -> jstring {
    jni_str(&mut env, |env| {
        let c = core()?;
        let id = get_string(env, &device_id)?;
        let paths_raw = get_string(env, &local_paths_json)?;
        let remote_dir = get_string(env, &remote_dir)?;
        let local_paths: Vec<PathBuf> = serde_json::from_str::<Vec<String>>(&paths_raw)?
            .into_iter()
            .map(PathBuf::from)
            .collect();
        let sess = get_active_session(&id).context("设备未连接或已断开")?;
        let overwrite = overwrite != 0;
        let job_id = spawn_transfer_job(&c, "send", move |progress| {
            send_local_paths(&sess, &local_paths, &remote_dir, overwrite, &progress)
        })?;
        Ok(ok_json(job_id))
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_shadowfilesync_android_nativebridge_SfsNative_nativeStartReceivePaths(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    device_id: JString<'_>,
    remote_root: JString<'_>,
    remote_rels_json: JString<'_>,
    local_dir: JString<'_>,
) -> jstring {
    jni_str(&mut env, |env| {
        let c = core()?;
        let id = get_string(env, &device_id)?;
        let remote_root = get_string(env, &remote_root)?;
        let rels_raw = get_string(env, &remote_rels_json)?;
        let local_dir = PathBuf::from(get_string(env, &local_dir)?);
        let rels: Vec<String> = serde_json::from_str(&rels_raw)?;
        let sess = get_active_session(&id).context("设备未连接或已断开")?;
        let host = c.host.clone();
        let job_id = spawn_transfer_job(&c, "receive", move |progress| {
            receive_remote_paths(
                &sess,
                &remote_root,
                &rels,
                &local_dir,
                host.as_ref(),
                &progress,
            )
        })?;
        Ok(ok_json(job_id))
    })
}

#[derive(Serialize)]
struct SyncPreviewUiItemDto {
    rel_path: String,
    action: String,
    is_dir: bool,
    size: u64,
    local_exists: bool,
    remote_exists: bool,
    local_size: u64,
    remote_size: u64,
    conflict_reason: Option<String>,
}

#[derive(Serialize)]
struct SyncPreviewUiDto {
    preview_id: u64,
    local_root: String,
    remote_root: String,
    mode: SyncDirectionMode,
    upload_count: usize,
    download_count: usize,
    delete_count: usize,
    local_delete_count: usize,
    remote_write_count: usize,
    conflict_count: usize,
    manual_skipped_count: usize,
    actionable_count: usize,
    equal_count: usize,
    total_bytes: u64,
    total_items: usize,
    truncated: bool,
    skipped_count: usize,
    warnings: Vec<String>,
    items: Vec<SyncPreviewUiItemDto>,
}

#[derive(Serialize)]
struct PreviewPageDto {
    total_matched: usize,
    offset: usize,
    has_more: bool,
    items: Vec<SyncPreviewUiItemDto>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct SavedSyncTask {
    #[serde(default)]
    id: String,
    name: String,
    is_local: bool,
    #[serde(default)]
    peer_device_id: String,
    #[serde(default)]
    peer_device_name: String,
    left_dir: String,
    right_dir: String,
    #[serde(default)]
    options: SyncOptions,
    #[serde(default)]
    last_sync_ts: i64,
}

fn sync_tasks_path(data_dir: &Path) -> PathBuf {
    data_dir.join("sync_tasks.json")
}

fn sync_history_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("sync_history")
}

fn load_sync_tasks(data_dir: &Path) -> Vec<SavedSyncTask> {
    let path = sync_tasks_path(data_dir);
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

fn save_sync_tasks(data_dir: &Path, tasks: &[SavedSyncTask]) -> Result<()> {
    std::fs::create_dir_all(data_dir)?;
    let tmp_path = data_dir.join("sync_tasks.json.tmp");
    let mut f = std::fs::File::create(&tmp_path)?;
    serde_json::to_writer_pretty(&mut f, tasks)?;
    let _ = f.sync_all();
    drop(f);
    std::fs::rename(&tmp_path, sync_tasks_path(data_dir)).context("保存同步任务失败")?;
    Ok(())
}

static TASK_STORE_LOCK: Mutex<()> = Mutex::new(());
static TASK_ID_SEQ: AtomicU64 = AtomicU64::new(1);

fn now_unix_sec() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn touch_task_last_sync(data_dir: &Path, task_id: &str) {
    if task_id.trim().is_empty() {
        return;
    }
    let _g = TASK_STORE_LOCK.lock_ok();
    let mut tasks = load_sync_tasks(data_dir);
    if let Some(t) = tasks.iter_mut().find(|t| t.id == task_id) {
        t.last_sync_ts = now_unix_sec();
        let _ = save_sync_tasks(data_dir, &tasks);
    }
}

const LOCAL_SYNC_PREVIEW_SCOPE: &str = "__local__";

fn preview_item_priority(action: SyncActionKind) -> u8 {
    match action {
        SyncActionKind::Conflict => 0,
        SyncActionKind::DeleteLocal | SyncActionKind::DeleteRemote => 1,
        SyncActionKind::Upload => 2,
        SyncActionKind::Download => 3,
        SyncActionKind::MkdirLocal | SyncActionKind::MkdirRemote => 4,
        SyncActionKind::Skip => 5,
    }
}

fn action_wire_name(action: SyncActionKind) -> &'static str {
    match action {
        SyncActionKind::Upload => "upload",
        SyncActionKind::Download => "download",
        SyncActionKind::DeleteLocal => "delete-local",
        SyncActionKind::DeleteRemote => "delete-remote",
        SyncActionKind::MkdirLocal => "mkdir-local",
        SyncActionKind::MkdirRemote => "mkdir-remote",
        SyncActionKind::Conflict => "conflict",
        SyncActionKind::Skip => "skip",
    }
}

fn to_ui_item_dto(it: &sfs_peer::transfer::SyncActionItem) -> SyncPreviewUiItemDto {
    SyncPreviewUiItemDto {
        rel_path: it.rel_path.clone(),
        action: action_wire_name(it.action).to_owned(),
        is_dir: it.is_dir,
        size: it.size,
        local_exists: it.local_exists,
        remote_exists: it.remote_exists,
        local_size: it.local_size,
        remote_size: it.remote_size,
        conflict_reason: it.conflict_reason.clone(),
    }
}

fn equal_entry_to_dto(
    rel: &str,
    entry: &sfs_peer::sync_config::HistoryPairEntry,
) -> SyncPreviewUiItemDto {
    SyncPreviewUiItemDto {
        rel_path: rel.to_owned(),
        action: "same".to_owned(),
        is_dir: entry.left.is_dir,
        size: entry.left.size,
        local_exists: true,
        remote_exists: true,
        local_size: entry.left.size,
        remote_size: entry.right.size,
        conflict_reason: None,
    }
}

fn query_preview_page_inner(
    preview: &SyncPreview,
    filter: &str,
    query: &str,
    offset: usize,
    limit: usize,
) -> PreviewPageDto {
    let q_lower = query.trim().to_lowercase();
    let lim = limit.clamp(1, 500);

    if filter == "same" {
        let mut matched: Vec<usize> = Vec::new();
        for (i, (rel, _)) in preview.equal_entries.iter().enumerate() {
            if !q_lower.is_empty() && !rel.to_lowercase().contains(&q_lower) {
                continue;
            }
            matched.push(i);
        }
        let total_matched = matched.len();
        let items: Vec<SyncPreviewUiItemDto> = matched
            .into_iter()
            .skip(offset)
            .take(lim)
            .map(|i| {
                let (rel, entry) = &preview.equal_entries[i];
                equal_entry_to_dto(rel, entry)
            })
            .collect();
        let has_more = offset.saturating_add(items.len()) < total_matched;
        return PreviewPageDto {
            total_matched,
            offset,
            has_more,
            items,
        };
    }

    // Bucket indices in priority order (O(N), zero sorting overhead!)
    let mut buckets: [Vec<usize>; 6] = Default::default();
    for (i, it) in preview.items.iter().enumerate() {
        let cat_ok = match filter {
            "copy" => matches!(
                it.action,
                SyncActionKind::Upload
                    | SyncActionKind::Download
                    | SyncActionKind::MkdirLocal
                    | SyncActionKind::MkdirRemote
            ),
            "delete" => matches!(
                it.action,
                SyncActionKind::DeleteLocal | SyncActionKind::DeleteRemote
            ),
            "conflict" => it.action == SyncActionKind::Conflict,
            "skip" => it.action == SyncActionKind::Skip,
            // "diff" (default) and "all" include all diff items first
            _ => true,
        };
        if !cat_ok {
            continue;
        }
        if !q_lower.is_empty() && !it.rel_path.to_lowercase().contains(&q_lower) {
            continue;
        }
        buckets[preview_item_priority(it.action) as usize].push(i);
    }
    let diff_matched: usize = buckets.iter().map(Vec::len).sum();

    if filter == "all" {
        let mut same_matched_idx: Vec<usize> = Vec::new();
        for (i, (rel, _)) in preview.equal_entries.iter().enumerate() {
            if !q_lower.is_empty() && !rel.to_lowercase().contains(&q_lower) {
                continue;
            }
            same_matched_idx.push(i);
        }
        let total_matched = diff_matched.saturating_add(same_matched_idx.len());
        let mut items: Vec<SyncPreviewUiItemDto> = buckets
            .into_iter()
            .flatten()
            .skip(offset)
            .take(lim)
            .map(|i| to_ui_item_dto(&preview.items[i]))
            .collect();
        if items.len() < lim {
            let need = lim - items.len();
            let same_offset = offset.saturating_sub(diff_matched);
            items.extend(
                same_matched_idx
                    .into_iter()
                    .skip(same_offset)
                    .take(need)
                    .map(|i| {
                        let (rel, entry) = &preview.equal_entries[i];
                        equal_entry_to_dto(rel, entry)
                    }),
            );
        }
        let has_more = offset.saturating_add(items.len()) < total_matched;
        return PreviewPageDto {
            total_matched,
            offset,
            has_more,
            items,
        };
    }

    let items: Vec<SyncPreviewUiItemDto> = buckets
        .into_iter()
        .flatten()
        .skip(offset)
        .take(lim)
        .map(|i| to_ui_item_dto(&preview.items[i]))
        .collect();
    let has_more = offset.saturating_add(items.len()) < diff_matched;
    PreviewPageDto {
        total_matched: diff_matched,
        offset,
        has_more,
        items,
    }
}

fn build_sync_preview_ui_dto(preview_id: u64, preview: &SyncPreview) -> SyncPreviewUiDto {
    // Ship initial fast page (150 items) immediately; UI loads further pages seamlessly via
    // `nativeQueryPreviewPage` as the user scrolls so even 100k+ file lists feel 100% loaded.
    const INITIAL_PAGE_SIZE: usize = 150;
    let total_items = preview.items.len();
    let page = query_preview_page_inner(preview, "diff", "", 0, INITIAL_PAGE_SIZE);
    let mut local_delete_count = 0usize;
    let mut remote_write_count = 0usize;
    let mut manual_skipped_count = 0usize;
    let mut actionable_count = 0usize;
    for it in &preview.items {
        if is_remote_write_action(it.action) {
            remote_write_count += 1;
        }
        match it.action {
            SyncActionKind::DeleteLocal => {
                local_delete_count += 1;
                actionable_count += 1;
            }
            SyncActionKind::Upload
            | SyncActionKind::Download
            | SyncActionKind::DeleteRemote
            | SyncActionKind::MkdirLocal
            | SyncActionKind::MkdirRemote => {
                actionable_count += 1;
            }
            SyncActionKind::Skip => {
                manual_skipped_count += 1;
            }
            SyncActionKind::Conflict => {}
        }
    }

    SyncPreviewUiDto {
        preview_id,
        local_root: preview.local_root.clone(),
        remote_root: preview.remote_root.clone(),
        mode: preview.mode,
        upload_count: preview.upload_count,
        download_count: preview.download_count,
        delete_count: preview.delete_count,
        local_delete_count,
        remote_write_count,
        conflict_count: preview.conflict_count,
        manual_skipped_count,
        actionable_count,
        equal_count: preview.equal_entries.len(),
        total_bytes: preview.total_bytes,
        total_items,
        truncated: page.has_more,
        skipped_count: preview.skipped_count,
        warnings: preview.warnings.clone(),
        items: page.items,
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_shadowfilesync_android_nativebridge_SfsNative_nativePreviewDirSync(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    device_id: JString<'_>,
    local_dir: JString<'_>,
    remote_dir: JString<'_>,
    mode_str: JString<'_>,
) -> jstring {
    jni_str(&mut env, |env| {
        let c = core()?;
        let id = get_string(env, &device_id)?;
        let local_dir = PathBuf::from(get_string(env, &local_dir)?);
        let remote_dir = get_string(env, &remote_dir)?;
        let mode_raw = get_string(env, &mode_str)?;
        let mode: SyncDirectionMode =
            serde_json::from_str(&format!("\"{mode_raw}\"")).unwrap_or(SyncDirectionMode::TwoWay);
        let sess = get_active_session(&id).context("设备未连接或已断开")?;
        let p = SimpleProgress::new();
        // Cancel any previous preview and register this one with an RAII guard so even a panic
        // can never leave `active_preview` stuck (which would pin `keep_screen_on = true` forever).
        struct PreviewGuard<'a> {
            slot: &'a Mutex<Option<(Arc<SimpleProgress>, Instant)>>,
            prog: Arc<SimpleProgress>,
        }
        impl Drop for PreviewGuard<'_> {
            fn drop(&mut self) {
                let mut guard = self.slot.lock_ok();
                if guard
                    .as_ref()
                    .is_some_and(|(cur, _)| Arc::ptr_eq(cur, &self.prog))
                {
                    *guard = None;
                }
            }
        }
        if let Some((prev, _)) = c
            .active_preview
            .lock_ok()
            .replace((p.clone(), Instant::now()))
        {
            prev.cancel.store(true, Ordering::Release);
        }
        let _preview_guard = PreviewGuard {
            slot: &c.active_preview,
            prog: p.clone(),
        };
        let preview = preview_dir_sync(&sess, &local_dir, &remote_dir, mode, &p)?;
        if p.cancel.load(Ordering::Acquire) {
            anyhow::bail!("操作已取消");
        }
        let preview_id = c.next_preview_id.fetch_add(1, Ordering::Relaxed);
        let ui_dto = build_sync_preview_ui_dto(preview_id, &preview);
        {
            let mut slot = c.cached_preview.lock_ok();
            if p.cancel.load(Ordering::Acquire) || get_active_session(&id).is_none() {
                anyhow::bail!("操作已取消");
            }
            *slot = Some((preview_id, id, Arc::new(preview)));
        }
        drop(_preview_guard);
        Ok(ok_json(ui_dto))
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_shadowfilesync_android_nativebridge_SfsNative_nativeStartExecuteDirSync(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    device_id: JString<'_>,
    preview_id: jlong,
) -> jstring {
    jni_str(&mut env, |env| {
        let c = core()?;
        let id = get_string(env, &device_id)?;
        let want_id = u64::try_from(preview_id).context("无效的同步预览编号")?;
        let sess = get_active_session(&id).context("设备未连接或已断开")?;
        let preview = {
            let slot = c.cached_preview.lock_ok();
            match slot.as_ref() {
                Some((cached_id, cached_dev, prev))
                    if *cached_id == want_id && *cached_dev == id =>
                {
                    Arc::clone(prev)
                }
                Some(_) => anyhow::bail!("同步预览已过期，请重新对比"),
                None => anyhow::bail!("同步预览已失效，请重新对比"),
            }
        };
        let host = c.host.clone();
        validate_remote_preview_for_read_only(sess.read_only.load(Relaxed), &preview)?;
        let job_id = spawn_transfer_job(&c, "sync", move |progress| {
            execute_dir_sync(&sess, &preview, host.as_ref(), &progress)
        })?;
        // Consume the cached preview only AFTER the transfer job has been successfully spawned
        // so transient errors (disconnected peer / busy job) never lose the user's preview.
        let mut slot = c.cached_preview.lock_ok();
        if slot.as_ref().is_some_and(|(cid, _, _)| *cid == want_id) {
            *slot = None;
        }
        Ok(ok_json(job_id))
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_shadowfilesync_android_nativebridge_SfsNative_nativePreviewLocalDirSync(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    left_dir: JString<'_>,
    right_dir: JString<'_>,
    mode_str: JString<'_>,
) -> jstring {
    jni_str(&mut env, |env| {
        let c = core()?;
        let left_dir = PathBuf::from(get_string(env, &left_dir)?);
        let right_dir = PathBuf::from(get_string(env, &right_dir)?);
        let mode_raw = get_string(env, &mode_str)?;
        let mode: SyncDirectionMode =
            serde_json::from_str(&format!("\"{mode_raw}\"")).unwrap_or(SyncDirectionMode::TwoWay);
        let p = SimpleProgress::new();
        struct PreviewGuard<'a> {
            slot: &'a Mutex<Option<(Arc<SimpleProgress>, Instant)>>,
            prog: Arc<SimpleProgress>,
        }
        impl Drop for PreviewGuard<'_> {
            fn drop(&mut self) {
                let mut guard = self.slot.lock_ok();
                if guard
                    .as_ref()
                    .is_some_and(|(cur, _)| Arc::ptr_eq(cur, &self.prog))
                {
                    *guard = None;
                }
            }
        }
        if let Some((prev, _)) = c
            .active_preview
            .lock_ok()
            .replace((p.clone(), Instant::now()))
        {
            prev.cancel.store(true, Ordering::Release);
        }
        let _preview_guard = PreviewGuard {
            slot: &c.active_preview,
            prog: p.clone(),
        };
        let preview = preview_local_dir_sync(&left_dir, &right_dir, mode, &p)?;
        if p.cancel.load(Ordering::Acquire) {
            anyhow::bail!("操作已取消");
        }
        let preview_id = c.next_preview_id.fetch_add(1, Ordering::Relaxed);
        let ui_dto = build_sync_preview_ui_dto(preview_id, &preview);
        {
            let mut slot = c.cached_preview.lock_ok();
            if p.cancel.load(Ordering::Acquire) {
                anyhow::bail!("操作已取消");
            }
            *slot = Some((
                preview_id,
                LOCAL_SYNC_PREVIEW_SCOPE.to_owned(),
                Arc::new(preview),
            ));
        }
        drop(_preview_guard);
        Ok(ok_json(ui_dto))
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_shadowfilesync_android_nativebridge_SfsNative_nativeStartExecuteLocalDirSync(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    preview_id: jlong,
) -> jstring {
    jni_str(&mut env, |_env| {
        let c = core()?;
        let want_id = u64::try_from(preview_id).context("无效的同步预览编号")?;
        let preview = {
            let slot = c.cached_preview.lock_ok();
            match slot.as_ref() {
                Some((cached_id, cached_scope, prev))
                    if *cached_id == want_id && cached_scope == LOCAL_SYNC_PREVIEW_SCOPE =>
                {
                    Arc::clone(prev)
                }
                Some(_) => anyhow::bail!("同步预览已过期，请重新对比"),
                None => anyhow::bail!("同步预览已失效，请重新对比"),
            }
        };
        let host = c.host.clone();
        let job_id = spawn_transfer_job(&c, "local-sync", move |progress| {
            execute_local_dir_sync(&preview, host.as_ref(), &progress)
        })?;
        let mut slot = c.cached_preview.lock_ok();
        if slot.as_ref().is_some_and(|(cid, _, _)| *cid == want_id) {
            *slot = None;
        }
        Ok(ok_json(job_id))
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_shadowfilesync_android_nativebridge_SfsNative_nativeListSyncTasks(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
) -> jstring {
    jni_str(&mut env, |_env| {
        let c = core()?;
        let _g = TASK_STORE_LOCK.lock_ok();
        let tasks = load_sync_tasks(&c.data_dir);
        Ok(ok_json(tasks))
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_shadowfilesync_android_nativebridge_SfsNative_nativeSaveSyncTask(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    task_json: JString<'_>,
) -> jstring {
    jni_str(&mut env, |env| {
        let c = core()?;
        let raw = get_string(env, &task_json)?;
        let mut task: SavedSyncTask = serde_json::from_str(&raw).context("同步任务格式无效")?;
        task.name = task.name.trim().to_owned();
        if task.name.is_empty() {
            anyhow::bail!("请输入任务名称");
        }
        if task.left_dir.trim().is_empty() || task.right_dir.trim().is_empty() {
            anyhow::bail!("请先选择左右两侧文件夹");
        }
        if task.id.trim().is_empty() {
            let seq = TASK_ID_SEQ.fetch_add(1, Ordering::Relaxed);
            let ts = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(0);
            task.id = format!("task-{ts:x}-{seq:x}");
        }
        let _g = TASK_STORE_LOCK.lock_ok();
        let mut tasks = load_sync_tasks(&c.data_dir);
        if let Some(existing) = tasks.iter_mut().find(|t| t.id == task.id) {
            if task.last_sync_ts == 0 {
                task.last_sync_ts = existing.last_sync_ts;
            }
            *existing = task.clone();
        } else {
            tasks.insert(0, task.clone());
        }
        save_sync_tasks(&c.data_dir, &tasks)?;
        Ok(ok_json(task))
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_shadowfilesync_android_nativebridge_SfsNative_nativeDeleteSyncTask(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    task_id: JString<'_>,
) -> jstring {
    jni_str(&mut env, |env| {
        let c = core()?;
        let id = get_string(env, &task_id)?;
        let _g = TASK_STORE_LOCK.lock_ok();
        let mut tasks = load_sync_tasks(&c.data_dir);
        tasks.retain(|t| t.id != id);
        save_sync_tasks(&c.data_dir, &tasks)?;
        Ok(ok_json(true))
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_shadowfilesync_android_nativebridge_SfsNative_nativePreviewSyncWithOptions(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    device_id: JString<'_>,
    left_dir: JString<'_>,
    right_dir: JString<'_>,
    options_json: JString<'_>,
) -> jstring {
    jni_str(&mut env, |env| {
        let c = core()?;
        let dev_id = get_string(env, &device_id)?;
        let left_path = PathBuf::from(get_string(env, &left_dir)?);
        let right_raw = get_string(env, &right_dir)?;
        let opts_raw = get_string(env, &options_json)?;
        let options: SyncOptions = serde_json::from_str(&opts_raw).context("同步规则配置无效")?;
        let history_dir = sync_history_dir(&c.data_dir);

        let p = SimpleProgress::new();
        struct PreviewGuard<'a> {
            slot: &'a Mutex<Option<(Arc<SimpleProgress>, Instant)>>,
            prog: Arc<SimpleProgress>,
        }
        impl Drop for PreviewGuard<'_> {
            fn drop(&mut self) {
                let mut guard = self.slot.lock_ok();
                if guard
                    .as_ref()
                    .is_some_and(|(cur, _)| Arc::ptr_eq(cur, &self.prog))
                {
                    *guard = None;
                }
            }
        }
        if let Some((prev, _)) = c
            .active_preview
            .lock_ok()
            .replace((p.clone(), Instant::now()))
        {
            prev.cancel.store(true, Ordering::Release);
        }
        let _preview_guard = PreviewGuard {
            slot: &c.active_preview,
            prog: p.clone(),
        };

        let is_local = dev_id.trim().is_empty();
        let preview = if is_local {
            preview_local_dir_sync_with_options(
                &left_path,
                Path::new(&right_raw),
                options,
                Some(&history_dir),
                &p,
            )?
        } else {
            let sess = get_active_session(&dev_id).context("设备未连接或已断开")?;
            preview_dir_sync_with_options(
                &sess,
                &left_path,
                &right_raw,
                options,
                Some(&history_dir),
                &p,
            )?
        };
        if p.cancel.load(Ordering::Acquire) {
            anyhow::bail!("操作已取消");
        }
        let preview_id = c.next_preview_id.fetch_add(1, Ordering::Relaxed);
        let ui_dto = build_sync_preview_ui_dto(preview_id, &preview);
        let scope_key = if is_local {
            LOCAL_SYNC_PREVIEW_SCOPE.to_owned()
        } else {
            dev_id.clone()
        };
        {
            let mut slot = c.cached_preview.lock_ok();
            if p.cancel.load(Ordering::Acquire)
                || (!is_local && get_active_session(&dev_id).is_none())
            {
                anyhow::bail!("操作已取消");
            }
            *slot = Some((preview_id, scope_key, Arc::new(preview)));
        }
        drop(_preview_guard);
        Ok(ok_json(ui_dto))
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_shadowfilesync_android_nativebridge_SfsNative_nativeQueryPreviewPage(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    preview_id: jlong,
    filter: JString<'_>,
    query: JString<'_>,
    offset: jint,
    limit: jint,
) -> jstring {
    jni_str(&mut env, |env| {
        let c = core()?;
        let want_id = u64::try_from(preview_id).context("无效的同步预览编号")?;
        let filter_s = get_string(env, &filter)?;
        let query_s = get_string(env, &query)?;
        let off = offset.max(0) as usize;
        let lim = limit.clamp(1, 500) as usize;
        let preview = {
            let slot = c.cached_preview.lock_ok();
            match slot.as_ref() {
                Some((cached_id, _, prev)) if *cached_id == want_id => Arc::clone(prev),
                _ => anyhow::bail!("同步预览已过期，请重新对比"),
            }
        };
        let page = query_preview_page_inner(&preview, &filter_s, &query_s, off, lim);
        Ok(ok_json(page))
    })
}

fn is_remote_write_action(action: SyncActionKind) -> bool {
    matches!(
        action,
        SyncActionKind::Upload | SyncActionKind::MkdirRemote | SyncActionKind::DeleteRemote
    )
}

fn validate_remote_overrides_for_read_only(
    is_read_only: bool,
    overrides: &std::collections::HashMap<String, SyncActionKind>,
) -> Result<()> {
    if is_read_only && overrides.values().copied().any(is_remote_write_action) {
        anyhow::bail!("对方已开启只读模式，无法修改或删除对方文件");
    }
    Ok(())
}

fn validate_remote_preview_for_read_only(is_read_only: bool, preview: &SyncPreview) -> Result<()> {
    if is_read_only
        && preview
            .items
            .iter()
            .any(|it| is_remote_write_action(it.action))
    {
        anyhow::bail!(
            "对方已开启只读模式，同步清单中包含写入或删除对方文件的操作，请先修改或重新对比"
        );
    }
    Ok(())
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_shadowfilesync_android_nativebridge_SfsNative_nativeUpdatePreviewOverrides(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    preview_id: jlong,
    overrides_json: JString<'_>,
) -> jstring {
    jni_str(&mut env, |env| {
        let c = core()?;
        let want_id = u64::try_from(preview_id).context("无效的同步预览编号")?;
        let raw = get_string(env, &overrides_json)?;
        let overrides: std::collections::HashMap<String, SyncActionKind> =
            serde_json::from_str(&raw).context("单项修改格式无效")?;
        let mut slot = c.cached_preview.lock_ok();
        let Some((cached_id, cached_scope, prev_arc)) = slot.as_mut() else {
            anyhow::bail!("同步预览已失效，请重新对比");
        };
        if *cached_id != want_id {
            anyhow::bail!("同步预览已过期，请重新对比");
        }
        if cached_scope.as_str() != LOCAL_SYNC_PREVIEW_SCOPE {
            let sess = get_active_session(cached_scope.as_str()).context("设备未连接或已断开")?;
            validate_remote_overrides_for_read_only(sess.read_only.load(Relaxed), &overrides)?;
        }
        let preview_mut = Arc::make_mut(prev_arc);
        apply_preview_overrides(preview_mut, &overrides);
        let ui_dto = build_sync_preview_ui_dto(want_id, preview_mut);
        Ok(ok_json(ui_dto))
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_shadowfilesync_android_nativebridge_SfsNative_nativeStartExecuteSync(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    preview_id: jlong,
    task_id: JString<'_>,
) -> jstring {
    jni_str(&mut env, |env| {
        let c = core()?;
        let want_id = u64::try_from(preview_id).context("无效的同步预览编号")?;
        let tid = get_string(env, &task_id).unwrap_or_default();
        let (scope_key, preview) = {
            let slot = c.cached_preview.lock_ok();
            match slot.as_ref() {
                Some((cached_id, cached_scope, prev)) if *cached_id == want_id => {
                    (cached_scope.clone(), Arc::clone(prev))
                }
                Some(_) => anyhow::bail!("同步预览已过期，请重新对比"),
                None => anyhow::bail!("同步预览已失效，请重新对比"),
            }
        };
        let host = c.host.clone();
        let data_dir = c.data_dir.clone();
        let history_dir = sync_history_dir(&data_dir);
        let job_id = if scope_key == LOCAL_SYNC_PREVIEW_SCOPE {
            spawn_transfer_job(&c, "local-sync", move |progress| {
                let sum = execute_local_dir_sync_with_options(
                    &preview,
                    host.as_ref(),
                    Some(&history_dir),
                    &progress,
                )?;
                touch_task_last_sync(&data_dir, &tid);
                Ok(sum)
            })?
        } else {
            let sess = get_active_session(&scope_key).context("设备未连接或已断开")?;
            validate_remote_preview_for_read_only(sess.read_only.load(Relaxed), &preview)?;
            spawn_transfer_job(&c, "sync", move |progress| {
                let sum = execute_dir_sync_with_options(
                    &sess,
                    &preview,
                    host.as_ref(),
                    Some(&history_dir),
                    &progress,
                )?;
                touch_task_last_sync(&data_dir, &tid);
                Ok(sum)
            })?
        };
        let mut slot = c.cached_preview.lock_ok();
        if slot.as_ref().is_some_and(|(cid, _, _)| *cid == want_id) {
            *slot = None;
        }
        Ok(ok_json(job_id))
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_shadowfilesync_android_nativebridge_SfsNative_nativeCancelActiveJob(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
) {
    jni_void(|| {
        if let Ok(c) = core() {
            if let Some(job) = c.active_job.lock_ok().as_ref() {
                job.progress.cancel.store(true, Ordering::Release);
            }
            if let Some((prev, _)) = c.active_preview.lock_ok().as_ref() {
                prev.cancel.store(true, Ordering::Release);
            }
        }
    });
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_shadowfilesync_android_nativebridge_SfsNative_nativeCancelPreview(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
) {
    jni_void(|| {
        if let Ok(c) = core() {
            if let Some((prev, _)) = c.active_preview.lock_ok().as_ref() {
                prev.cancel.store(true, Ordering::Release);
            }
            *c.cached_preview.lock_ok() = None;
        }
    });
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_shadowfilesync_android_nativebridge_SfsNative_nativeClearCachedPreview(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
) {
    jni_void(|| {
        if let Ok(c) = core() {
            *c.cached_preview.lock_ok() = None;
        }
    });
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_shadowfilesync_android_nativebridge_SfsNative_nativeClearFinishedJob(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
) {
    jni_void(|| {
        if let Ok(c) = core() {
            let mut slot = c.active_job.lock_ok();
            if slot.as_ref().is_some_and(|j| !j.is_running()) {
                *slot = None;
            }
        }
    });
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_shadowfilesync_android_nativebridge_SfsNative_nativeGetActiveJobId(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
) -> jlong {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        core()
            .ok()
            .and_then(|c| c.active_job.lock_ok().as_ref().map(|j| j.job_id as jlong))
            .unwrap_or(0)
    }))
    .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn android_core_snapshot_initializes_and_serializes_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let _ = init_core(dir.path().to_path_buf(), Some("Pixel-Test".into()));
        let json = build_snapshot_json().unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["ok"], true);
        assert!(
            parsed["data"]["deviceId"]
                .as_str()
                .is_some_and(|s| s.len() == 32)
        );
        assert_eq!(parsed["data"]["keepScreenOn"], false);
    }

    #[test]
    fn read_only_remote_overrides_reject_writes_and_allow_local_actions() {
        for forbidden in [
            SyncActionKind::Upload,
            SyncActionKind::MkdirRemote,
            SyncActionKind::DeleteRemote,
        ] {
            let mut m = HashMap::new();
            m.insert("a.txt".to_owned(), forbidden);
            assert!(
                validate_remote_overrides_for_read_only(true, &m).is_err(),
                "expected {:?} to be rejected on read-only remote",
                forbidden
            );
            assert!(validate_remote_overrides_for_read_only(false, &m).is_ok());
        }

        for allowed in [
            SyncActionKind::Download,
            SyncActionKind::MkdirLocal,
            SyncActionKind::DeleteLocal,
            SyncActionKind::Skip,
        ] {
            let mut m = HashMap::new();
            m.insert("a.txt".to_owned(), allowed);
            assert!(
                validate_remote_overrides_for_read_only(true, &m).is_ok(),
                "expected {:?} to be allowed on read-only remote",
                allowed
            );
        }
    }

    #[test]
    fn nsd_ipv4_filter_rejects_ipv6_and_non_routable_ipv4() {
        assert_eq!(
            parse_nsd_ipv4("192.168.1.42"),
            Some(Ipv4Addr::new(192, 168, 1, 42))
        );
        assert_eq!(
            parse_nsd_ipv4(" 10.0.0.5 "),
            Some(Ipv4Addr::new(10, 0, 0, 5))
        );
        assert_eq!(
            parse_nsd_ipv4("172.16.8.9"),
            Some(Ipv4Addr::new(172, 16, 8, 9))
        );

        // Reject IPv6, loopback, unspecified, link-local (169.254/16), multicast, broadcast, invalid
        for rejected in [
            "::1",
            "fe80::1",
            "fe80::1%wlan0",
            "2001:db8::1",
            "::ffff:192.168.1.42",
            "127.0.0.1",
            "127.0.1.1",
            "0.0.0.0",
            "169.254.0.1",
            "169.254.255.254",
            "224.0.0.251",
            "255.255.255.255",
            "",
            "not-an-ip",
        ] {
            assert_eq!(
                parse_nsd_ipv4(rejected),
                None,
                "expected {rejected:?} to be rejected"
            );
        }
    }

    #[test]
    fn preview_ui_dto_counts_remote_writes_including_mkdir_remote() {
        let mk_item = |rel: &str, action: SyncActionKind| sfs_peer::transfer::SyncActionItem {
            rel_path: rel.to_owned(),
            remote_rel_path: None,
            action,
            is_dir: matches!(
                action,
                SyncActionKind::MkdirLocal | SyncActionKind::MkdirRemote
            ),
            size: 0,
            local_size: 0,
            local_mtime_sec: 0,
            local_mtime_nsec: 0,
            local_file_id: 0,
            local_exists: true,
            remote_size: 0,
            remote_mtime_sec: 0,
            remote_mtime_nsec: 0,
            remote_file_id: 0,
            remote_exists: true,
            conflict_reason: None,
        };
        let mut preview = SyncPreview {
            local_root: "/l".into(),
            remote_root: "/r".into(),
            mode: SyncDirectionMode::TwoWay,
            upload_count: 0,
            download_count: 1,
            delete_count: 1,
            conflict_count: 0,
            total_bytes: 0,
            skipped_count: 0,
            warnings: vec![],
            options: SyncOptions::default(),
            items: vec![
                mk_item("dl.txt", SyncActionKind::Download),
                mk_item("rm_local.txt", SyncActionKind::DeleteLocal),
                mk_item("dir_local", SyncActionKind::MkdirLocal),
            ],
            equal_entries: vec![],
            history_scope: String::new(),
            case_insensitive: false,
        };
        let dto = build_sync_preview_ui_dto(1, &preview);
        assert_eq!(dto.remote_write_count, 0);
        assert_eq!(dto.local_delete_count, 1);

        preview
            .items
            .push(mk_item("empty_remote_dir", SyncActionKind::MkdirRemote));
        let dto2 = build_sync_preview_ui_dto(2, &preview);
        assert_eq!(dto2.remote_write_count, 1);
    }

    #[test]
    fn idle_shutdown_respects_accepting_handoff_window() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr = PeerManager::new(dir.path().to_path_buf());
        mgr.in_peer_view = false;
        assert!(should_shutdown_if_idle(&mgr, false, false));
        assert!(!should_shutdown_if_idle(&mgr, true, false));
        assert!(!should_shutdown_if_idle(&mgr, false, true));

        let (tx, _rx) = crossbeam_channel::bounded(1);
        mgr.pending_incoming = Some(sfs_peer::server::IncomingPairPrompt {
            peer_device_id: "peer-1".into(),
            peer_pubkey: [0u8; 32],
            peer_name: "Peer".into(),
            peer_os: PeerOs::Linux,
            peer_form: DeviceForm::Desktop,
            remote_addr: SocketAddr::from(([192, 168, 1, 10], 12345)),
            sas: sfs_protocol::identity::SasCode {
                digits: "123 456".into(),
                colors: [0, 1, 2],
            },
            created: Instant::now(),
            expired: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            respond: tx,
        });
        mgr.answer_incoming(UserPairReply {
            accepted: true,
            remember_trust: false,
            read_only: false,
            access_scope: AccessScope::FullAccess,
        });

        assert!(!mgr.is_serving());
        assert!(mgr.is_serving_or_accepting());
        assert!(!should_shutdown_if_idle(&mgr, false, false));
    }
}
