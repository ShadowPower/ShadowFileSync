//! Desktop adapter over the shared cross-platform `sfs-peer` v2 engine.
//!
//! Injects desktop-specific OS capabilities (Recycle Bin, native volume medium probing,
//! full `.gitignore`/mask scan filters, and Windows file-ID checks) while sharing 100%
//! of the v2 protocol, mTLS 1.3 transport, discovery, and full-duplex transfer pipeline
//! with the Android build.
pub use sfs_peer::client;
pub use sfs_peer::discovery;
pub use sfs_peer::flow;
pub use sfs_peer::fs_ops;
pub use sfs_peer::identity;
pub use sfs_peer::protocol;
pub use sfs_peer::server;
#[cfg(test)]
pub use sfs_peer::{stream, transport};

pub use sfs_peer::{
    format_peer_uri, get_active_session, list_active_sessions, parse_peer_uri,
};
#[cfg(test)]
pub use sfs_peer::{parse_manual_socket_addrs, register_session, unregister_session};

#[cfg(test)]
mod tests;

use anyhow::Result;
use sfs_peer::host::{PeerHost, ScanFilter, TrackGuard, TransferProgress};
use sfs_protocol::types::{Filters, Medium};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

struct DesktopScanFilter(crate::engine::PeerFilter);

impl ScanFilter for DesktopScanFilter {
    fn clone_box(&self) -> Box<dyn ScanFilter> {
        Box::new(Self(self.0.clone()))
    }
    fn read_limit(&self, name: &str, size: u64) -> Option<usize> {
        self.0.read_limit(name, size)
    }
    fn add(&mut self, base: &Path, name: &str, bytes: &[u8]) {
        self.0.add(base, name, bytes);
    }
    fn prune(&self, rel: &Path) -> bool {
        self.0.prune(rel)
    }
}

/// Desktop platform hooks plugged into `sfs-peer`.
pub struct DesktopPeerHost;

impl PeerHost for DesktopPeerHost {
    fn probe_medium(&self, path: &Path) -> Medium {
        crate::storage::probe_medium(path)
    }

    fn supports_recycle_bin(&self) -> bool {
        true
    }

    fn recycle_file(&self, path: &Path) -> Result<()> {
        crate::engine::recycle::file(path)
    }

    fn try_atomic_recycle_replace(
        &self,
        target: &Path,
        commit: &mut dyn FnMut(&Path) -> Result<()>,
    ) -> Result<bool> {
        #[cfg(target_os = "linux")]
        {
            use anyhow::Context;
            if let Some(old) = crate::engine::recycle::home::put(target)? {
                if let Err(error) = commit(target) {
                    old.rollback(target)
                        .with_context(|| format!("提交失败，回滚原件失败：{error:#}"))?;
                    return Err(error);
                }
                return Ok(true);
            }
        }
        let _ = (target, commit);
        Ok(false)
    }

    fn check_external_lock(&self, root: &Path) -> Result<()> {
        crate::engine::check_ffs_lock(root)
    }

    fn build_scan_filter(&self, filters: &Filters) -> Result<Box<dyn ScanFilter>> {
        Ok(Box::new(DesktopScanFilter(crate::engine::PeerFilter::new(
            filters,
        )?)))
    }

    fn verify_source_file_id(
        &self,
        path: &Path,
        file: Option<&std::fs::File>,
        expected_id: u64,
    ) -> Result<bool> {
        #[cfg(windows)]
        {
            Ok(crate::engine::source_file_id(path, file).map(|v| v.get()) == Some(expected_id))
        }
        #[cfg(not(windows))]
        {
            let _ = (path, file, expected_id);
            Ok(true)
        }
    }
}

pub fn desktop_host() -> Arc<dyn PeerHost> {
    Arc::new(DesktopPeerHost)
}

/// Thin desktop wrapper around `sfs_peer::PeerManager` that injects `DesktopPeerHost`.
pub struct PeerManager(sfs_peer::PeerManager);

impl PeerManager {
    pub fn new(data_dir: PathBuf) -> Self {
        Self(sfs_peer::PeerManager::with_host(data_dir, desktop_host()))
    }
}

impl std::ops::Deref for PeerManager {
    type Target = sfs_peer::PeerManager;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for PeerManager {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl TransferProgress for crate::engine::Progress {
    fn cancel_flag(&self) -> &AtomicBool {
        &self.cancel
    }

    fn check(&self) -> Result<()> {
        self.check()
    }

    fn stopping(&self) -> bool {
        self.stopping()
    }

    fn waiting_for_input(&self) -> bool {
        self.waiting_for_input()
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
        let guard = self.track(crate::engine::FileTask::Copy(from, to));
        TrackGuard::new(move || drop(guard))
    }
}
