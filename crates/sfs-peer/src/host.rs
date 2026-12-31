//! Host platform hooks & transfer progress traits decoupling `sfs-peer` from desktop UI / OS crates.
use anyhow::{Result, bail};
use sfs_protocol::types::{Filters, Medium};
use sfs_protocol::wire::RootCapabilities;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

/// Optional scan-time filter injected by the host (desktop injects full `.gitignore`/mask rules;
/// mobile uses a lightweight built-in filter or pass-through).
pub trait ScanFilter: Send + Sync {
    fn clone_box(&self) -> Box<dyn ScanFilter>;
    fn read_limit(&self, name: &str, size: u64) -> Option<usize>;
    fn add(&mut self, base: &Path, name: &str, bytes: &[u8]);
    fn prune(&self, rel: &Path) -> bool;
}

/// Default portable no-op scan filter (keeps all entries visible so controller applies its full rules).
#[derive(Clone, Default)]
pub struct PassthroughScanFilter;

impl ScanFilter for PassthroughScanFilter {
    fn clone_box(&self) -> Box<dyn ScanFilter> {
        Box::new(self.clone())
    }
    fn read_limit(&self, _name: &str, _size: u64) -> Option<usize> {
        None
    }
    fn add(&mut self, _base: &Path, _name: &str, _bytes: &[u8]) {}
    fn prune(&self, _rel: &Path) -> bool {
        false
    }
}

/// Platform hooks supplied by Desktop or Android/iOS host.
pub trait PeerHost: Send + Sync + 'static {
    /// Detect storage medium for adaptive scan/transfer thread scaling.
    fn probe_medium(&self, path: &Path) -> Medium {
        let _ = path;
        #[cfg(any(target_os = "android", target_os = "ios"))]
        {
            Medium::Ssd
        }
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        {
            Medium::Auto
        }
    }

    /// Whether this host OS supports moving deleted/overwritten files to a system Recycle Bin.
    fn supports_recycle_bin(&self) -> bool {
        false
    }

    /// Move a file to OS Recycle Bin (desktop) or fail cleanly when unsupported (Android/iOS).
    fn recycle_file(&self, path: &Path) -> Result<()> {
        bail!("当前设备不支持系统回收站：{}", path.display())
    }

    /// Optional Linux freedesktop-trash atomic replace fast path. Returns `Ok(Some(true))` if handled,
    /// `Ok(None)` to use the standard move-and-commit fallback.
    fn try_atomic_recycle_replace(
        &self,
        _target: &Path,
        _commit: &mut dyn FnMut(&Path) -> Result<()>,
    ) -> Result<bool> {
        Ok(false)
    }

    /// Check external directory locks before acquiring peer writer lock.
    fn check_external_lock(&self, root: &Path) -> Result<()> {
        crate::platform::check_ffs_lock(root)
    }

    /// Build a per-scan directory filter from `ScanTreeReq.filters`.
    fn build_scan_filter(&self, filters: &Filters) -> Result<Box<dyn ScanFilter>> {
        let inactive = !filters.cache_tag
            && !filters.groups.iter().any(|&g| g)
            && !filters.ignores.iter().any(|&i| i)
            && filters.exclude.trim().is_empty()
            && filters.include.trim().is_empty()
            && filters.min_kb == 0
            && filters.max_kb == 0
            && filters.days == 0;
        if inactive {
            Ok(Box::new(PassthroughScanFilter))
        } else {
            Ok(Box::new(crate::ignore_engine::PortableScanFilter::new(
                filters,
            )))
        }
    }

    /// Optional Windows source file-ID handle verifier for desktop local uploads.
    fn verify_source_file_id(
        &self,
        _path: &Path,
        _file: Option<&std::fs::File>,
        _expected_id: u64,
    ) -> Result<bool> {
        Ok(true)
    }

    /// Probe platform-specific root capabilities (overrides default detection when needed).
    fn root_capabilities(&self, dir: &Path) -> RootCapabilities {
        crate::fs_ops::detect_root_capabilities(dir)
    }

    /// Invoked asynchronously after a file is atomically published on disk.
    /// Android hooks this to batch-notify `MediaScannerConnection`.
    fn on_file_published(&self, _path: &Path) {}
}

/// Default portable host implementation used by Android and standalone tests.
#[derive(Default)]
pub struct DefaultPeerHost;

impl PeerHost for DefaultPeerHost {}

/// RAII guard for tracking an active copy operation in host UI progress bars.
pub struct TrackGuard<'a>(Option<Box<dyn FnOnce() + Send + 'a>>);

impl<'a> TrackGuard<'a> {
    pub fn empty() -> Self {
        Self(None)
    }
    pub fn new(on_drop: impl FnOnce() + Send + 'a) -> Self {
        Self(Some(Box::new(on_drop)))
    }
}

impl Drop for TrackGuard<'_> {
    fn drop(&mut self) {
        if let Some(f) = self.0.take() {
            f();
        }
    }
}

/// Progress, cancellation, and pause interface implemented by desktop `engine::Progress`
/// and mobile `SimpleProgress`.
pub trait TransferProgress: Send + Sync {
    fn cancel_flag(&self) -> &AtomicBool;
    fn check(&self) -> Result<()>;
    fn stopping(&self) -> bool {
        self.cancel_flag().load(Relaxed)
    }
    /// Soft group-level stop: stop scheduling/reading new files so upload lanes can emit EOS
    /// and gracefully drain every pending `FileReceipt` / `ArchiveReceipt` without severing sockets.
    fn soft_stopping(&self) -> bool {
        self.stopping()
    }
    fn waiting_for_input(&self) -> bool {
        false
    }
    fn add_bytes(&self, n: u64);
    fn sub_bytes(&self, n: u64);
    fn add_read(&self, n: u64);
    fn sub_read(&self, _n: u64) {}
    fn add_verified(&self, n: u64);
    fn add_retry(&self);
    fn track_copy(&self, _from: PathBuf, _to: PathBuf) -> TrackGuard<'_> {
        TrackGuard::empty()
    }
}

/// Standalone thread-safe progress tracker for Android, CLI helpers, and tests.
#[derive(Default)]
pub struct SimpleProgress {
    pub cancel: AtomicBool,
    pub bytes: AtomicU64,
    pub read: AtomicU64,
    pub verified: AtomicU64,
    pub retries: AtomicU64,
    pub items_done: AtomicU64,
    pub items_total: AtomicU64,
    pub bytes_total: AtomicU64,
    pub local_scanned: AtomicU64,
    pub remote_scanned: AtomicU64,
    pub current_file: std::sync::Mutex<String>,
    pub stage: std::sync::Mutex<String>,
}

impl SimpleProgress {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn set_current(&self, label: impl Into<String>) {
        *self
            .current_file
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = label.into();
    }

    pub fn current(&self) -> String {
        self.current_file
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn set_stage(&self, stage: impl Into<String>) {
        *self.stage.lock().unwrap_or_else(|e| e.into_inner()) = stage.into();
    }

    pub fn stage(&self) -> String {
        self.stage
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

impl TransferProgress for SimpleProgress {
    fn cancel_flag(&self) -> &AtomicBool {
        &self.cancel
    }
    fn check(&self) -> Result<()> {
        if self.cancel.load(Relaxed) {
            bail!("操作已取消");
        }
        Ok(())
    }
    fn add_bytes(&self, n: u64) {
        self.bytes.fetch_add(n, Relaxed);
    }
    fn sub_bytes(&self, n: u64) {
        self.bytes.fetch_sub(n, Relaxed);
    }
    fn add_read(&self, n: u64) {
        self.read.fetch_add(n, Relaxed);
    }
    fn sub_read(&self, n: u64) {
        self.read.fetch_sub(n, Relaxed);
    }
    fn add_verified(&self, n: u64) {
        self.verified.fetch_add(n, Relaxed);
    }
    fn add_retry(&self) {
        self.retries.fetch_add(1, Relaxed);
    }
    fn track_copy(&self, from: PathBuf, to: PathBuf) -> TrackGuard<'_> {
        let label = if to.is_relative() {
            to.to_string_lossy().into_owned()
        } else {
            to.file_name()
                .or_else(|| from.file_name())
                .and_then(|s| s.to_str())
                .unwrap_or_default()
                .to_owned()
        };
        if !label.is_empty() {
            self.set_current(label);
        }
        TrackGuard::empty()
    }
}

/// Progress wrapper that shares a group-level failure flag so sibling parallel lanes abort
/// promptly once any lane in the group encounters a fatal error.
pub struct GroupAbortProgress<'a> {
    inner: &'a dyn TransferProgress,
    failed: &'a AtomicBool,
}

impl<'a> GroupAbortProgress<'a> {
    pub fn new(inner: &'a dyn TransferProgress, failed: &'a AtomicBool) -> Self {
        Self { inner, failed }
    }
}

impl TransferProgress for GroupAbortProgress<'_> {
    fn cancel_flag(&self) -> &AtomicBool {
        self.inner.cancel_flag()
    }
    fn check(&self) -> Result<()> {
        self.inner.check()?;
        if self.failed.load(Relaxed) {
            bail!("同组其他传输通道已失败");
        }
        Ok(())
    }
    fn stopping(&self) -> bool {
        // Hard stop follows only the user cancel / lost-lock flag so sibling upload lanes
        // gracefully drain in-flight FileReceipts rather than shutting down sockets mid-receipt.
        self.inner.stopping()
    }
    fn soft_stopping(&self) -> bool {
        self.inner.soft_stopping() || self.failed.load(Relaxed)
    }
    fn waiting_for_input(&self) -> bool {
        self.inner.waiting_for_input()
    }
    fn add_bytes(&self, n: u64) {
        self.inner.add_bytes(n);
    }
    fn sub_bytes(&self, n: u64) {
        self.inner.sub_bytes(n);
    }
    fn add_read(&self, n: u64) {
        self.inner.add_read(n);
    }
    fn sub_read(&self, n: u64) {
        self.inner.sub_read(n);
    }
    fn add_verified(&self, n: u64) {
        self.inner.add_verified(n);
    }
    fn add_retry(&self) {
        self.inner.add_retry();
    }
    fn track_copy(&self, from: PathBuf, to: PathBuf) -> TrackGuard<'_> {
        self.inner.track_copy(from, to)
    }
}
