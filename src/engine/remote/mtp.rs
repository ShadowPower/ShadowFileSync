//! Cross-platform native MTP (Media Transfer Protocol) backend.
//!
//! Zero `libmtp` and zero `libusb` dependencies across all three desktop OSes:
//! - **Linux**: seamless GVFS mount bridge (`gvfs_linux.rs`, avoids `EBUSY` on
//!   GNOME/KDE) with automatic fallback to pure-Rust kernel `usbfs` (`usb_linux.rs`)
//!   + PTP/MTP 1.1 protocol engine (`ptp.rs`).
//! - **Windows**: native Windows Portable Devices (WPD) COM API (`wpd_windows.rs`).
//! - **macOS**: native Apple `IOKit.framework` USB bulk transport (`usb_macos.rs`)
//!   driving the pure-Rust PTP/MTP 1.1 engine (`ptp.rs`).

#[cfg(target_os = "linux")]
mod gvfs_linux;
#[cfg(any(target_os = "linux", target_os = "macos", test))]
mod ptp;
#[cfg(target_os = "linux")]
mod usb_linux;
#[cfg(target_os = "macos")]
mod usb_macos;
#[cfg(windows)]
mod wpd_windows;

use super::*;
use std::io::Read;
#[cfg(any(target_os = "linux", target_os = "macos", test))]
use {
    ptp::{ObjectInfoData, ROOT_HANDLE, Session},
    std::io::{Seek, SeekFrom},
};

/// Serialize raw USB enumeration / device open calls across threads.
#[cfg(any(target_os = "linux", target_os = "macos"))]
static USB_LOCK: LazyLock<Mutex<()>> = LazyLock::new(Default::default);

const MTP_IDLE_TTL: Duration = Duration::from_secs(20);
const MAX_IDLE_NON_EXCLUSIVE: usize = 4;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct MtpKey {
    device: String,
    storage: String,
}

impl MtpKey {
    fn from_addr(addr: &Address) -> Self {
        Self {
            device: addr.host.trim().to_ascii_lowercase(),
            storage: addr.user.trim().to_ascii_lowercase(),
        }
    }
}

struct PooledMtp {
    key: MtpKey,
    client: Mtp,
    idle_since: std::time::Instant,
}

#[derive(Default)]
struct MtpPool {
    idle: Vec<PooledMtp>,
    active: HashSet<MtpKey>,
    refs: HashMap<MtpKey, usize>,
    #[cfg(target_os = "linux")]
    gvfs_mounts: HashMap<MtpKey, PathBuf>,
    active_usb: usize,
    #[cfg(any(not(windows), test))]
    enumerating: bool,
}

impl MtpPool {
    fn take_expired(&mut self) -> Vec<Mtp> {
        let mut evicted = Vec::new();
        let mut i = 0;
        while i < self.idle.len() {
            if self.idle[i].idle_since.elapsed() >= MTP_IDLE_TTL {
                evicted.push(self.idle.swap_remove(i).client);
            } else {
                i += 1;
            }
        }
        evicted
    }

    #[cfg(any(not(windows), test))]
    fn take_idle_usb(&mut self) -> Vec<Mtp> {
        let mut evicted = Vec::new();
        let mut i = 0;
        while i < self.idle.len() {
            if self.idle[i].client.is_exclusive_usb() {
                evicted.push(self.idle.swap_remove(i).client);
            } else {
                i += 1;
            }
        }
        evicted
    }
}

struct ClosingUsbGuard<'a> {
    pool: &'a SharedMtpPool,
    count: usize,
}

impl Drop for ClosingUsbGuard<'_> {
    fn drop(&mut self) {
        if self.count > 0 {
            let mut pool = self.pool.state.lock_ok();
            pool.active_usb = pool.active_usb.saturating_sub(self.count);
            self.pool.ready.notify_all();
        }
    }
}

struct SharedMtpPool {
    state: Mutex<MtpPool>,
    ready: std::sync::Condvar,
}

impl SharedMtpPool {
    fn new() -> Self {
        Self {
            state: Mutex::new(MtpPool::default()),
            ready: std::sync::Condvar::new(),
        }
    }

    fn reserve_closing(pool: &mut MtpPool, handles: &[Mtp]) -> usize {
        let usb_count = handles.iter().filter(|h| h.is_exclusive_usb()).count();
        pool.active_usb += usb_count;
        usb_count
    }

    fn drop_evicted(&self, handles: Vec<Mtp>, usb_count: usize) {
        let _guard = ClosingUsbGuard {
            pool: self,
            count: usb_count,
        };
        drop(handles);
    }

    fn register(&self, key: MtpKey) {
        let mut pool = self.state.lock_ok();
        *pool.refs.entry(key).or_insert(0) += 1;
    }

    fn unregister(&self, key: &MtpKey) {
        let (evicted, usb_count) = {
            let mut pool = self.state.lock_ok();
            let mut drop_idle = false;
            if let Some(count) = pool.refs.get_mut(key) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    pool.refs.remove(key);
                    #[cfg(target_os = "linux")]
                    pool.gvfs_mounts.remove(key);
                    drop_idle = true;
                }
            }
            let mut evicted = pool.take_expired();
            if drop_idle {
                let mut i = 0;
                while i < pool.idle.len() {
                    if pool.idle[i].key == *key {
                        evicted.push(pool.idle.swap_remove(i).client);
                    } else {
                        i += 1;
                    }
                }
            }
            let usb_count = Self::reserve_closing(&mut pool, &evicted);
            (evicted, usb_count)
        };
        self.drop_evicted(evicted, usb_count);
    }

    #[cfg(any(target_os = "linux", target_os = "macos", test))]
    fn begin_enumerate(&self) -> EnumerateGuard<'_> {
        let (evicted, usb_count) = {
            let mut pool = self.state.lock_ok();
            while pool.enumerating || pool.active_usb > 0 {
                pool = self.ready.wait(pool).unwrap_or_else(|e| e.into_inner());
            }
            pool.enumerating = true;
            let mut evicted = pool.take_expired();
            evicted.extend(pool.take_idle_usb());
            let usb_count = Self::reserve_closing(&mut pool, &evicted);
            (evicted, usb_count)
        };
        let guard = EnumerateGuard(self);
        // Synchronously close idle exclusive-USB handles before probing USB.
        self.drop_evicted(evicted, usb_count);
        guard
    }

    #[cfg(any(not(windows), test))]
    fn acquire_with(
        &self,
        key: MtpKey,
        connect: impl FnOnce() -> Result<Mtp>,
    ) -> Result<MtpLease<'_>> {
        let (cached, evicted, usb_count) = loop {
            let mut pool = self.state.lock_ok();
            while pool.active.contains(&key) || pool.enumerating {
                pool = self.ready.wait(pool).unwrap_or_else(|e| e.into_inner());
            }
            let expired = pool.take_expired();
            if !expired.is_empty() {
                let usb_count = Self::reserve_closing(&mut pool, &expired);
                drop(pool);
                self.drop_evicted(expired, usb_count);
                continue;
            }
            if let Some(pos) = pool.idle.iter().position(|e| e.key == key) {
                let client = pool.idle.swap_remove(pos).client;
                let is_usb = client.is_exclusive_usb();
                pool.active.insert(key.clone());
                if is_usb {
                    pool.active_usb += 1;
                }
                break (Some((client, is_usb)), Vec::new(), 0);
            }
            if pool.active_usb > 0 {
                drop(self.ready.wait(pool).unwrap_or_else(|e| e.into_inner()));
                continue;
            }
            // Release any idle exclusive-USB handles before opening a different
            // storage or device alias so we never collide with our own claim.
            let evicted = pool.take_idle_usb();
            pool.active.insert(key.clone());
            pool.active_usb += 1;
            let usb_count = Self::reserve_closing(&mut pool, &evicted);
            break (None, evicted, usb_count);
        };

        if let Some((client, is_usb)) = cached {
            return Ok(MtpLease {
                pool: self,
                key,
                exclusive: true,
                is_usb,
                client: Some(client),
                released: false,
            });
        }

        let mut lease = MtpLease {
            pool: self,
            key,
            exclusive: true,
            is_usb: true,
            client: None,
            released: false,
        };
        self.drop_evicted(evicted, usb_count);
        let client = connect()?;
        if !client.is_exclusive_usb() {
            let mut pool = self.state.lock_ok();
            pool.active_usb = pool.active_usb.saturating_sub(1);
            self.ready.notify_all();
            lease.is_usb = false;
        }
        lease.client = Some(client);
        Ok(lease)
    }

    /// Non-exclusive idle session pool (used by Windows WPD) that reuses open
    /// worker threads and folder caches per `MtpKey` without serializing
    /// concurrent transfers or Lease heartbeats on `active_usb`.
    #[cfg(any(windows, test))]
    fn acquire_non_exclusive_with(
        &self,
        key: MtpKey,
        connect: impl FnOnce() -> Result<Mtp>,
    ) -> Result<MtpLease<'_>> {
        let (cached, expired, usb_count) = {
            let mut pool = self.state.lock_ok();
            let expired = pool.take_expired();
            let cached = pool
                .idle
                .iter()
                .rposition(|e| e.key == key)
                .map(|pos| pool.idle.swap_remove(pos).client);
            let usb_count = Self::reserve_closing(&mut pool, &expired);
            (cached, expired, usb_count)
        };
        self.drop_evicted(expired, usb_count);
        let client = match cached {
            Some(client) => client,
            None => connect()?,
        };
        Ok(MtpLease {
            pool: self,
            key,
            exclusive: false,
            is_usb: false,
            client: Some(client),
            released: false,
        })
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", test))]
struct EnumerateGuard<'a>(&'a SharedMtpPool);

#[cfg(any(target_os = "linux", target_os = "macos", test))]
impl Drop for EnumerateGuard<'_> {
    fn drop(&mut self) {
        let mut pool = self.0.state.lock_ok();
        pool.enumerating = false;
        self.0.ready.notify_all();
    }
}

static MTP_POOL: LazyLock<SharedMtpPool> = LazyLock::new(SharedMtpPool::new);

pub(super) struct MtpLease<'a> {
    pool: &'a SharedMtpPool,
    key: MtpKey,
    exclusive: bool,
    is_usb: bool,
    client: Option<Mtp>,
    released: bool,
}

impl MtpLease<'_> {
    pub(super) fn acquire(addr: &Address) -> Result<MtpLease<'static>> {
        // Linux GVFS mounts are non-exclusive POSIX paths; do not serialize them
        // on MTP_POOL so long transfers (>15s) never starve the Lease heartbeat.
        #[cfg(target_os = "linux")]
        if let Some(gvfs) = gvfs_linux::GvfsMtp::try_connect(addr) {
            return Ok(MtpLease {
                pool: &MTP_POOL,
                key: MtpKey::from_addr(addr),
                exclusive: false,
                is_usb: false,
                client: Some(Mtp(Backend::Gvfs(gvfs))),
                released: true,
            });
        }
        // Windows WPD sessions are non-exclusive COM handles: reuse idle
        // sessions per key so worker threads and `WpdSession.folders` caches
        // stay warm without serializing concurrent transfers or heartbeats.
        #[cfg(windows)]
        {
            return MTP_POOL.acquire_non_exclusive_with(MtpKey::from_addr(addr), || {
                Ok(Mtp(Backend::Wpd(wpd_windows::WpdMtp::connect(addr)?)))
            });
        }
        #[cfg(not(windows))]
        MTP_POOL.acquire_with(MtpKey::from_addr(addr), || Mtp::connect(addr))
    }

    pub(super) fn take(&mut self) -> Mtp {
        self.client.take().expect("MTP lease already taken")
    }

    pub(super) fn checkin(mut self, client: Mtp) {
        if self.released {
            drop(client);
            return;
        }
        let (discarded, usb_count) = {
            let mut pool = self.pool.state.lock_ok();
            if self.exclusive {
                pool.active.remove(&self.key);
                if self.is_usb {
                    pool.active_usb = pool.active_usb.saturating_sub(1);
                }
            }
            let keep = pool.refs.get(&self.key).copied().unwrap_or(0) > 0;
            let mut discarded = pool.take_expired();
            if keep {
                if !self.exclusive {
                    let idle_for_key = pool.idle.iter().filter(|e| e.key == self.key).count();
                    if idle_for_key >= MAX_IDLE_NON_EXCLUSIVE
                        && let Some(oldest) = pool
                            .idle
                            .iter()
                            .enumerate()
                            .filter(|(_, e)| e.key == self.key)
                            .min_by_key(|(_, e)| e.idle_since)
                            .map(|(idx, _)| idx)
                    {
                        discarded.push(pool.idle.swap_remove(oldest).client);
                    }
                }
                pool.idle.push(PooledMtp {
                    key: self.key.clone(),
                    client,
                    idle_since: std::time::Instant::now(),
                });
            } else {
                discarded.push(client);
            }
            let usb_count = SharedMtpPool::reserve_closing(&mut pool, &discarded);
            self.released = true;
            if self.exclusive {
                self.pool.ready.notify_all();
            }
            (discarded, usb_count)
        };
        self.pool.drop_evicted(discarded, usb_count);
    }
}

impl Drop for MtpLease<'_> {
    fn drop(&mut self) {
        struct LeaseRelease<'a, 'b> {
            lease: &'a mut MtpLease<'b>,
        }
        impl Drop for LeaseRelease<'_, '_> {
            fn drop(&mut self) {
                if !self.lease.released {
                    if self.lease.exclusive {
                        let mut pool = self.lease.pool.state.lock_ok();
                        pool.active.remove(&self.lease.key);
                        if self.lease.is_usb {
                            pool.active_usb = pool.active_usb.saturating_sub(1);
                        }
                        self.lease.pool.ready.notify_all();
                    }
                    self.lease.released = true;
                }
            }
        }
        let client = self.client.take();
        let _release = LeaseRelease { lease: self };
        // Close any owned USB/WPD client before waking waiting callers.
        drop(client);
    }
}

pub(super) fn register_remote(addr: &Address) {
    MTP_POOL.register(MtpKey::from_addr(addr));
}

pub(super) fn unregister_remote(addr: &Address) {
    MTP_POOL.unregister(&MtpKey::from_addr(addr));
}

#[derive(Clone, Debug)]
pub struct StorageInfo {
    #[allow(dead_code)]
    pub id: u32,
    pub name: String,
    pub free_bytes: u64,
    pub total_bytes: u64,
}

#[derive(Clone, Debug)]
pub struct DeviceInfo {
    pub name: String,
    pub model: String,
    pub serial: String,
    pub storages: Vec<StorageInfo>,
}

impl DeviceInfo {
    pub(crate) fn selection_name(&self, devices: &[Self]) -> &str {
        let unique = |value: &str| {
            !value.trim().is_empty()
                && !value.contains(['/', '\\', '@', '|'])
                && devices
                    .iter()
                    .filter(|d| {
                        [&d.name, &d.model, &d.serial]
                            .into_iter()
                            .any(|alias| alias.eq_ignore_ascii_case(value))
                    })
                    .count()
                    == 1
        };
        if !unique(&self.name) && unique(&self.serial) {
            &self.serial
        } else {
            &self.name
        }
    }
}

pub fn is_available() -> bool {
    cfg!(any(target_os = "linux", windows, target_os = "macos"))
}

pub fn backend_hint() -> &'static str {
    #[cfg(target_os = "linux")]
    {
        "连接手机并切换为「文件传输」后点击扫描。"
    }
    #[cfg(windows)]
    {
        "连接手机并切换为「文件传输」后点击扫描。"
    }
    #[cfg(target_os = "macos")]
    {
        "连接手机并切换为「文件传输」后扫描；若提示占用请先关闭「图像捕捉」。"
    }
    #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
    {
        "当前系统暂不支持 MTP 连接。"
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn storage_display_name(s: &ptp::StorageInfoData) -> String {
    if !s.description.trim().is_empty() {
        s.description.trim().to_owned()
    } else if !s.volume_label.trim().is_empty() {
        s.volume_label.trim().to_owned()
    } else {
        format!("Storage-{:08x}", s.id)
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn read_storages(session: &mut Session) -> Vec<StorageInfo> {
    let Ok(ids) = session.get_storage_ids() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for id in ids {
        if let Ok(info) = session.get_storage_info(id) {
            out.push(StorageInfo {
                id,
                name: storage_display_name(&info),
                free_bytes: info.free_space,
                total_bytes: info.max_capacity,
            });
        }
    }
    out
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn inspect_usb_session(
    mut session: Session,
    fallback_product: &str,
    fallback_serial: &str,
    vid: u16,
    pid: u16,
) -> DeviceInfo {
    let info = session.get_device_info().unwrap_or_default();
    let friendly = session.get_friendly_name();
    let model = if !info.model.is_empty() {
        info.model
    } else if !fallback_product.is_empty() {
        fallback_product.to_owned()
    } else {
        format!("MTP-{vid:04x}:{pid:04x}")
    };
    let name = friendly.unwrap_or_else(|| model.clone());
    let serial = if !info.serial.is_empty() {
        info.serial
    } else {
        fallback_serial.to_owned()
    };
    let storages = read_storages(&mut session);
    DeviceInfo {
        name,
        model,
        serial,
        storages,
    }
}

#[cfg(target_os = "linux")]
pub fn list_devices() -> Result<Vec<DeviceInfo>> {
    let mut devices = gvfs_linux::list_devices();
    let _enum_guard = MTP_POOL.begin_enumerate();
    let _guard = USB_LOCK.lock_ok();
    let candidates = usb_linux::discover_candidates();
    let mut first_err: Option<anyhow::Error> = None;
    for c in candidates {
        let usb = match usb_linux::LinuxUsb::open(&c) {
            Ok(Some(u)) => u,
            Ok(None) => continue,
            Err(e) => {
                if !c.needs_os_desc_probe && first_err.is_none() {
                    first_err = Some(e);
                }
                continue;
            }
        };
        let Ok(session) = Session::open(Box::new(usb)) else {
            continue;
        };
        let dev = inspect_usb_session(session, &c.product, &c.serial, c.vendor_id, c.product_id);
        let duplicate = devices.iter().any(|existing| {
            !dev.serial.is_empty() && existing.serial.eq_ignore_ascii_case(&dev.serial)
        });
        if !duplicate {
            devices.push(dev);
        }
    }
    if devices.is_empty()
        && let Some(err) = first_err
    {
        return Err(err);
    }
    Ok(devices)
}

#[cfg(windows)]
pub fn list_devices() -> Result<Vec<DeviceInfo>> {
    wpd_windows::list_devices()
}

#[cfg(target_os = "macos")]
pub fn list_devices() -> Result<Vec<DeviceInfo>> {
    let _enum_guard = MTP_POOL.begin_enumerate();
    let _guard = USB_LOCK.lock_ok();
    let candidates = usb_macos::discover_candidates();
    let mut devices = Vec::new();
    let mut first_err: Option<anyhow::Error> = None;
    for c in candidates {
        let usb = match usb_macos::MacUsb::open(&c) {
            Ok(Some(u)) => u,
            Ok(None) => continue,
            Err(e) => {
                if !c.needs_os_desc_probe && first_err.is_none() {
                    first_err = Some(e);
                }
                continue;
            }
        };
        let Ok(session) = Session::open(Box::new(usb)) else {
            continue;
        };
        devices.push(inspect_usb_session(
            session,
            &c.product,
            &c.serial,
            c.vendor_id,
            c.product_id,
        ));
    }
    if devices.is_empty()
        && let Some(err) = first_err
    {
        return Err(err);
    }
    Ok(devices)
}

#[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
pub fn list_devices() -> Result<Vec<DeviceInfo>> {
    bail!("当前平台暂未提供原生 MTP 后端")
}

// An occupied staging path belongs to another writer. Its contents must
// survive both the upload attempt and the caller's error cleanup.
#[derive(Debug)]
pub(super) struct StageOccupied;
impl std::fmt::Display for StageOccupied {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MTP 临时路径已占用")
    }
}
impl std::error::Error for StageOccupied {}

// One fresh directory listing per preflight group. Never use this snapshot
// for a retry, a transfer, or a destructive operation. Both USB backends
// reject ambiguous canonical names before returning the directory.
type Entries = HashMap<String, Stamp>;

#[derive(Default)]
pub(in crate::engine) struct Preview {
    dirs: Mutex<HashMap<(usize, PathBuf), Option<Entries>>>,
}

impl Preview {
    pub(in crate::engine) fn validate(
        &self,
        server: &Remote,
        rel: &Path,
        expected: Option<&Stamp>,
        p: &Progress,
    ) -> Result<()> {
        p.check()?;
        let parent = rel.parent().context("MTP 路径无效")?;
        let Some(matches) =
            self.matches(std::ptr::from_ref(server) as usize, rel, expected, || {
                let path = server.path(parent)?;
                server.with(|client| {
                    let Client::Mtp(device) = client else {
                        bail!("MTP 协议不一致")
                    };
                    device.preview(&path, p)
                })
            })?
        else {
            // GVFS has a direct stat operation and native filename semantics.
            return server.validate(rel, expected, false, p);
        };
        ensure!(matches, "远程文件已改变，请重新比较：{}", rel.display());
        Ok(())
    }

    fn matches(
        &self,
        root: usize,
        rel: &Path,
        expected: Option<&Stamp>,
        read: impl FnOnce() -> Result<Option<Entries>>,
    ) -> Result<Option<bool>> {
        let parent = rel.parent().context("MTP 路径无效")?;
        let leaf = rel
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| valid_name(s))
            .context("MTP 文件名无效")?;
        // The plan owns all servers for this cache's lifetime. Distinguish
        // roots even when both endpoints share a device and relative path.
        let key = (root, parent.to_owned());
        let mut dirs = self.dirs.lock_ok();
        let snapshot = match dirs.entry(key) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => entry.insert(read()?),
        };
        let Some(entries) = snapshot else {
            return Ok(None);
        };
        let actual = entries.get(&names::canonical(leaf));
        Ok(Some(match (actual, expected) {
            (Some(a), Some(b)) => a.same(b) && a.extra().drive_revision == b.extra().drive_revision,
            (None, None) => true,
            _ => false,
        }))
    }
}

pub(super) fn clean_rel(path: &str) -> Vec<&str> {
    path.split(['/', '\\'])
        .filter(|s| !s.is_empty() && *s != ".")
        .collect()
}

pub(super) fn canonical_path_key(parts: &[&str]) -> String {
    let mut key = String::new();
    for part in parts {
        if !key.is_empty() {
            key.push('/');
        }
        key.push_str(&names::canonical(part));
    }
    key
}

#[cfg(any(target_os = "linux", target_os = "macos", test))]
fn stamp_from_object(handle: u32, info: &ObjectInfoData) -> Stamp {
    let dir = info.is_dir();
    let mut s = remote_stamp(dir, if dir { 0 } else { info.size }, info.modified);
    if !dir {
        s.file_id = std::num::NonZeroU64::new(handle as u64);
    }
    s
}

#[cfg(any(target_os = "linux", target_os = "macos", test))]
struct PtpMtp {
    session: Session,
    storage_id: u32,
    folders: HashMap<String, u32>,
}

#[cfg(any(target_os = "linux", target_os = "macos", test))]
impl PtpMtp {
    fn from_session(session: Session, storage_id: u32) -> Self {
        let mut folders = HashMap::new();
        folders.insert(String::new(), ROOT_HANDLE);
        Self {
            session,
            storage_id,
            folders,
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn match_session(
        mut session: Session,
        vid: u16,
        pid: u16,
        fallback_product: &str,
        fallback_serial: &str,
        want_device: &str,
        want_storage: &str,
    ) -> Option<Self> {
        let info = session.get_device_info().unwrap_or_default();
        let friendly = session.get_friendly_name().unwrap_or_default();
        let model = if !info.model.is_empty() {
            info.model
        } else {
            fallback_product.to_owned()
        };
        let serial = if !info.serial.is_empty() {
            info.serial
        } else {
            fallback_serial.to_owned()
        };
        let fallback_name = if !friendly.is_empty() {
            friendly.as_str()
        } else if !model.is_empty() {
            model.as_str()
        } else {
            ""
        };
        let synthesized = if fallback_name.is_empty() {
            Some(format!("MTP-{vid:04x}:{pid:04x}"))
        } else {
            None
        };
        let name_ok = want_device.is_empty()
            || (!friendly.is_empty() && friendly.eq_ignore_ascii_case(want_device))
            || (!model.is_empty() && model.eq_ignore_ascii_case(want_device))
            || (!serial.is_empty() && serial.eq_ignore_ascii_case(want_device))
            || synthesized
                .as_deref()
                .is_some_and(|s| s.eq_ignore_ascii_case(want_device));
        if !name_ok {
            return None;
        }
        let storages = read_storages(&mut session);
        let storage = if want_storage.is_empty() {
            if storages.len() > 1 {
                return None;
            }
            storages.first()
        } else {
            let mut matched = storages
                .iter()
                .filter(|s| s.name.eq_ignore_ascii_case(want_storage));
            let first = matched.next();
            if matched.next().is_some() {
                return None;
            }
            first
        }?;
        Some(Self::from_session(session, storage.id))
    }

    fn children(&mut self, parent_id: u32) -> Result<Vec<(u32, String, Stamp)>> {
        self.read_children(parent_id, None)
    }

    fn read_children(
        &mut self,
        parent_id: u32,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<(u32, String, Stamp)>> {
        let objects = self
            .session
            .list_directory_objects(self.storage_id, parent_id, cancel)?;
        let mut out = Vec::with_capacity(objects.len());
        let mut seen = std::collections::HashSet::with_capacity(objects.len());
        for (handle, info) in objects {
            ensure!(!cancel.is_some_and(|c| c.load(Relaxed)), "操作已取消");
            ensure!(
                info.storage_id == self.storage_id
                    && (info.parent == parent_id || (parent_id == ROOT_HANDLE && info.parent == 0)),
                "MTP 对象所在存储或父目录已改变，请重新比较"
            );
            ensure!(valid_name(&info.filename), "MTP 设备返回了无效的文件名");
            ensure!(
                seen.insert(names::canonical(&info.filename)),
                "MTP 目录存在重名或仅大小写不同的条目：{}",
                info.filename
            );
            let stamp = stamp_from_object(handle, &info);
            out.push((handle, info.filename, stamp));
        }
        Ok(out)
    }

    fn resolve_dir(&mut self, path: &str, allow_cache: bool) -> Result<Option<u32>> {
        let parts = clean_rel(path);
        let mut cur_id = ROOT_HANDLE;
        let mut cur_key = String::new();
        for part in parts {
            let part_key = names::canonical(part);
            if !cur_key.is_empty() {
                cur_key.push('/');
            }
            cur_key.push_str(&part_key);
            if allow_cache && let Some(&cached) = self.folders.get(&cur_key) {
                // Sessions are pooled. A cached handle can become stale if the
                // folder was deleted, renamed, moved, or reassigned; treat any
                // error or mismatch as a cache miss and re-resolve from `cur_id`.
                if let Ok(info) = self.session.get_object_info(cached)
                    && info.is_dir()
                    && info.storage_id == self.storage_id
                    && (info.parent == cur_id || (cur_id == ROOT_HANDLE && info.parent == 0))
                    && names::canonical(&info.filename) == part_key
                {
                    cur_id = cached;
                    continue;
                }
                self.invalidate_key(&cur_key);
            }
            let entries = self.children(cur_id)?;
            let found = entries
                .into_iter()
                .find(|(_, name, st)| st.dir && names::canonical(name) == part_key);
            let Some((id, _, _)) = found else {
                self.invalidate_key(&cur_key);
                return Ok(None);
            };
            if self
                .folders
                .insert(cur_key.clone(), id)
                .is_some_and(|old| old != id)
            {
                self.invalidate_descendants(&cur_key);
            }
            cur_id = id;
        }
        Ok(Some(cur_id))
    }

    fn find_entry(&mut self, path: &str, allow_cache: bool) -> Result<Option<(u32, u32, Stamp)>> {
        let parts = clean_rel(path);
        let Some((leaf, parents)) = parts.split_last() else {
            return Ok(Some((
                ROOT_HANDLE,
                ROOT_HANDLE,
                remote_stamp(true, 0, SystemTime::UNIX_EPOCH),
            )));
        };
        let parent_path = parents.join("/");
        let Some(parent_id) = self.resolve_dir(&parent_path, allow_cache)? else {
            return Ok(None);
        };
        let entries = self.children(parent_id)?;
        let leaf_key = names::canonical(leaf);
        Ok(entries
            .into_iter()
            .find(|(_, name, _)| names::canonical(name) == leaf_key)
            .map(|(id, _, st)| (id, parent_id, st)))
    }

    fn invalidate_key(&mut self, key: &str) {
        if key.is_empty() {
            self.folders.clear();
            self.folders.insert(String::new(), ROOT_HANDLE);
        } else {
            let prefix = format!("{key}/");
            self.folders
                .retain(|k, _| k.is_empty() || (k != key && !k.starts_with(&prefix)));
        }
    }

    fn invalidate_descendants(&mut self, key: &str) {
        if key.is_empty() {
            self.folders.clear();
            self.folders.insert(String::new(), ROOT_HANDLE);
        } else {
            let prefix = format!("{key}/");
            self.folders.retain(|k, _| !k.starts_with(&prefix));
        }
    }

    fn invalidate(&mut self, path: &str) {
        let key = canonical_path_key(&clean_rel(path));
        self.invalidate_key(&key);
    }

    fn list(&mut self, path: &str, p: &Progress) -> Result<Vec<(String, Option<Stamp>)>> {
        p.check()?;
        let Some(dir_id) = self.resolve_dir(path, true)? else {
            bail!("MTP 目录不存在：{path}");
        };
        let entries = self.read_children(dir_id, Some(&p.cancel))?;
        let prefix = canonical_path_key(&clean_rel(path));
        let mut out = Vec::with_capacity(entries.len());
        for (id, name, stamp) in entries {
            if stamp.dir {
                let name_key = names::canonical(&name);
                let child_key = if prefix.is_empty() {
                    name_key
                } else {
                    format!("{prefix}/{name_key}")
                };
                if self
                    .folders
                    .insert(child_key.clone(), id)
                    .is_some_and(|old| old != id)
                {
                    self.invalidate_descendants(&child_key);
                }
            }
            out.push((name, Some(stamp)));
        }
        Ok(out)
    }

    fn stat(&mut self, path: &str) -> Result<Option<Stamp>> {
        Ok(self.find_entry(path, false)?.map(|(_, _, st)| st))
    }

    fn read_into(
        &mut self,
        path: &str,
        dst: &mut dyn Write,
        limit: Option<u64>,
        p: &Progress,
    ) -> Result<()> {
        let Some((id, _, st)) = self.find_entry(path, false)? else {
            bail!("MTP 文件不存在：{path}");
        };
        ensure!(!st.dir, "不能按文件读取 MTP 目录：{path}");
        ensure!(limit.is_none_or(|n| n == st.size), "MTP 文件大小已改变");
        let received = self
            .session
            .get_object_to_writer(id, Some(st.size), dst, &p.cancel)?;
        ensure!(
            received == st.size,
            "MTP 文件下载长度与设备报告不一致：{path}"
        );
        p.check()
    }

    fn open(&mut self, path: &str, p: &Progress) -> Result<File> {
        let mut temp = tempfile::tempfile()?;
        self.read_into(path, &mut temp, None, p)?;
        temp.seek(SeekFrom::Start(0))?;
        Ok(temp)
    }

    fn upload(
        &mut self,
        path: &str,
        src: &mut dyn Read,
        stamp: &Stamp,
        p: &Progress,
        counter: &AtomicU64,
    ) -> Result<(u64, Digest)> {
        let parts = clean_rel(path);
        let Some((leaf, parents)) = parts.split_last() else {
            bail!("MTP 目标路径无效：{path}");
        };
        let parent_id = self
            .resolve_dir(&parents.join("/"), false)?
            .with_context(|| format!("MTP 父目录不存在：{}", parents.join("/")))?;
        let leaf_key = names::canonical(leaf);
        let existing = self
            .read_children(parent_id, Some(&p.cancel))?
            .into_iter()
            .any(|(_, name, _)| names::canonical(&name) == leaf_key);
        ensure!(!existing, StageOccupied);
        let (_, sent, digest) = self.session.send_object(
            self.storage_id,
            parent_id,
            leaf,
            stamp.size,
            stamp.modified,
            src,
            &p.cancel,
            counter,
        )?;
        Ok((sent, digest))
    }

    fn create_dir(&mut self, path: &str) -> Result<()> {
        let parts = clean_rel(path);
        let Some((leaf, parents)) = parts.split_last() else {
            bail!("MTP 目录路径无效：{path}");
        };
        let parent_id = self
            .resolve_dir(&parents.join("/"), false)?
            .with_context(|| format!("MTP 父目录不存在：{}", parents.join("/")))?;
        let leaf_key = names::canonical(leaf);
        if self
            .children(parent_id)?
            .into_iter()
            .any(|(_, name, _)| names::canonical(&name) == leaf_key)
        {
            bail!("MTP 目标已存在：{path}");
        }
        let id = self
            .session
            .create_folder(self.storage_id, parent_id, leaf)?;
        let key = canonical_path_key(&parts);
        if self
            .folders
            .insert(key.clone(), id)
            .is_some_and(|old| old != id)
        {
            self.invalidate_descendants(&key);
        }
        Ok(())
    }

    fn remove_file(&mut self, path: &str) -> Result<()> {
        let Some((id, _, st)) = self.find_entry(path, false)? else {
            bail!("MTP 文件不存在：{path}");
        };
        ensure!(!st.dir, "不能按文件删除 MTP 目录：{path}");
        let res = self.session.delete_object(id);
        if res.is_err() {
            self.invalidate(path);
        }
        res
    }

    fn remove_dir(&mut self, path: &str) -> Result<()> {
        let Some((id, _, st)) = self.find_entry(path, false)? else {
            bail!("MTP 目录不存在：{path}");
        };
        ensure!(id != ROOT_HANDLE, "不能删除 MTP 存储根目录");
        ensure!(st.dir, "路径不是 MTP 目录：{path}");
        ensure!(
            self.children(id)?.is_empty(),
            "MTP 目录非空，拒绝删除：{path}"
        );
        let res = self.session.delete_object(id);
        self.invalidate(path);
        res
    }

    fn rename(&mut self, from: &str, to: &str) -> Result<()> {
        self.invalidate(from);
        self.invalidate(to);
        let Some((id, from_parent, _)) = self.find_entry(from, false)? else {
            bail!("MTP 源路径不存在：{from}");
        };
        ensure!(id != ROOT_HANDLE, "不能移动 MTP 存储根目录");
        let to_parts = clean_rel(to);
        let Some((to_leaf, to_parents)) = to_parts.split_last() else {
            bail!("MTP 目标路径无效：{to}");
        };
        ptp::validate_string(to_leaf)?;
        let to_parent = self
            .resolve_dir(&to_parents.join("/"), false)?
            .with_context(|| format!("MTP 目标父目录不存在：{}", to_parents.join("/")))?;
        let from_parts = clean_rel(from);
        let from_leaf = from_parts.last().copied().unwrap_or("");
        let same_case_folded_leaf = names::canonical(from_leaf) == names::canonical(to_leaf);
        let to_children = self.children(to_parent)?;
        let to_leaf_key = names::canonical(to_leaf);
        if !(from_parent == to_parent && same_case_folded_leaf) {
            ensure!(
                !to_children
                    .iter()
                    .any(|(_, name, _)| names::canonical(name) == to_leaf_key),
                "MTP 目标已存在：{to}"
            );
        }
        if from_parent != to_parent {
            let from_leaf_key = names::canonical(from_leaf);
            let from_leaf_occupied_in_dest = !same_case_folded_leaf
                && to_children
                    .iter()
                    .any(|(_, name, _)| names::canonical(name) == from_leaf_key);
            if from_leaf_occupied_in_dest {
                // Moving with `from_leaf` would silently overwrite an unrelated file in `to_parent`.
                // Rename first in `from_parent` (via a unique temp name if `to_leaf` is occupied there).
                let from_children = self.children(from_parent)?;
                let rename_target = if from_children
                    .iter()
                    .any(|(_, name, _)| names::canonical(name) == to_leaf_key)
                {
                    let mut bytes = [0u8; 8];
                    getrandom::fill(&mut bytes).context("无法生成临时名称")?;
                    let hex = bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
                    Some(format!(".shadow-mv-{hex}.sfs_tmp"))
                } else {
                    None
                };
                let intermediate = rename_target.as_deref().unwrap_or(to_leaf);
                self.session.rename_object(id, intermediate)?;
                if let Err(err) = self.session.move_object(id, self.storage_id, to_parent) {
                    let _ = self.session.rename_object(id, from_leaf);
                    return Err(err);
                }
                if rename_target.is_some()
                    && let Err(err) = self.session.rename_object(id, to_leaf)
                {
                    if self
                        .session
                        .move_object(id, self.storage_id, from_parent)
                        .is_ok()
                    {
                        let _ = self.session.rename_object(id, from_leaf);
                    }
                    return Err(err);
                }
            } else {
                self.session.move_object(id, self.storage_id, to_parent)?;
                if from_leaf != *to_leaf
                    && let Err(err) = self.session.rename_object(id, to_leaf)
                {
                    let _ = self.session.move_object(id, self.storage_id, from_parent);
                    return Err(err);
                }
            }
        } else if from_leaf != *to_leaf {
            self.session.rename_object(id, to_leaf)?;
        }
        self.invalidate(from);
        self.invalidate(to);
        Ok(())
    }
}

enum Backend {
    #[cfg(target_os = "linux")]
    Gvfs(gvfs_linux::GvfsMtp),
    #[cfg(any(target_os = "linux", target_os = "macos", test))]
    Ptp(PtpMtp),
    #[cfg(windows)]
    Wpd(wpd_windows::WpdMtp),
}

// Only direct downloads to local sinks use this writer. A callback that
// may re-enter the same device must still run outside the transport lease.
struct Download<'a> {
    dst: &'a mut dyn Write,
    remaining: u64,
    hash: twox_hash::XxHash3_128,
    progress: &'a Progress,
}

impl Write for Download<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() as u64 > self.remaining {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "传输中文件长度改变",
            ));
        }
        let n = self.dst.write(bytes)?;
        self.hash.write(&bytes[..n]);
        self.remaining -= n as u64;
        self.progress.read.fetch_add(n as u64, Relaxed);
        Ok(n)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.dst.flush()
    }
}

pub(super) struct Mtp(Backend);

impl Mtp {
    #[cfg(target_os = "linux")]
    pub fn connect(addr: &Address) -> Result<Self> {
        // 1. Prefer an active GVFS MTP mount so desktop users never hit EBUSY.
        if let Some(gvfs) = gvfs_linux::GvfsMtp::try_connect(addr) {
            return Ok(Self(Backend::Gvfs(gvfs)));
        }
        // 2. Fall back to direct pure-Rust kernel usbfs + PTP/MTP 1.1.
        let _guard = USB_LOCK.lock_ok();
        let candidates = usb_linux::discover_candidates();
        let want_device = addr.host.trim();
        let want_storage = addr.user.trim();
        let mut first_err: Option<anyhow::Error> = None;
        let mut matched = None;
        for c in candidates {
            let usb = match usb_linux::LinuxUsb::open(&c) {
                Ok(Some(u)) => u,
                Ok(None) => continue,
                Err(e) => {
                    if !c.needs_os_desc_probe && first_err.is_none() {
                        first_err = Some(e);
                    }
                    continue;
                }
            };
            let timeout_ms = addr.timeout.saturating_mul(1000).clamp(1_000, 600_000);
            let Ok(session) = Session::open_with_timeout(Box::new(usb), timeout_ms) else {
                continue;
            };
            if let Some(ptp) = PtpMtp::match_session(
                session,
                c.vendor_id,
                c.product_id,
                &c.product,
                &c.serial,
                want_device,
                want_storage,
            ) {
                ensure!(
                    matched.is_none(),
                    "找到多个匹配的 MTP 设备，请使用设备序列号：{want_device}"
                );
                matched = Some(ptp);
            }
        }
        if let Some(ptp) = matched {
            return Ok(Self(Backend::Ptp(ptp)));
        }
        if let Some(err) = first_err {
            return Err(err);
        }
        bail!(
            "未找到匹配的 MTP 设备或存储位置：{}/{}（请确认手机已解锁并切换为「文件传输 / MTP」）",
            addr.host,
            addr.user
        )
    }

    #[cfg(windows)]
    pub fn connect(addr: &Address) -> Result<Self> {
        Ok(Self(Backend::Wpd(wpd_windows::WpdMtp::connect(addr)?)))
    }

    #[cfg(target_os = "macos")]
    pub fn connect(addr: &Address) -> Result<Self> {
        let _guard = USB_LOCK.lock_ok();
        let candidates = usb_macos::discover_candidates();
        let want_device = addr.host.trim();
        let want_storage = addr.user.trim();
        let mut first_err: Option<anyhow::Error> = None;
        let mut matched = None;
        for c in candidates {
            let usb = match usb_macos::MacUsb::open(&c) {
                Ok(Some(u)) => u,
                Ok(None) => continue,
                Err(e) => {
                    if !c.needs_os_desc_probe && first_err.is_none() {
                        first_err = Some(e);
                    }
                    continue;
                }
            };
            let timeout_ms = addr.timeout.saturating_mul(1000).clamp(1_000, 600_000);
            let Ok(session) = Session::open_with_timeout(Box::new(usb), timeout_ms) else {
                continue;
            };
            if let Some(ptp) = PtpMtp::match_session(
                session,
                c.vendor_id,
                c.product_id,
                &c.product,
                &c.serial,
                want_device,
                want_storage,
            ) {
                ensure!(
                    matched.is_none(),
                    "找到多个匹配的 MTP 设备，请使用设备序列号：{want_device}"
                );
                matched = Some(ptp);
            }
        }
        if let Some(ptp) = matched {
            return Ok(Self(Backend::Ptp(ptp)));
        }
        if let Some(err) = first_err {
            return Err(err);
        }
        bail!(
            "未找到匹配的 MTP 设备或存储位置：{}/{}（请确认手机已解锁并切换为「文件传输 / MTP」；若被系统占用请关闭「图像捕捉」或运行 killall PTPCamera）",
            addr.host,
            addr.user
        )
    }

    #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
    pub fn connect(_addr: &Address) -> Result<Self> {
        bail!("当前平台暂未提供原生 MTP 后端")
    }

    fn is_exclusive_usb(&self) -> bool {
        match &self.0 {
            #[cfg(target_os = "linux")]
            Backend::Gvfs(_) => false,
            #[cfg(any(target_os = "linux", target_os = "macos", test))]
            Backend::Ptp(_) => true,
            #[cfg(windows)]
            Backend::Wpd(_) => false,
        }
    }

    #[cfg(test)]
    fn from_session(session: Session, storage_id: u32) -> Self {
        Self(Backend::Ptp(PtpMtp::from_session(session, storage_id)))
    }

    pub fn list(&mut self, path: &str, p: &Progress) -> Result<Vec<(String, Option<Stamp>)>> {
        match &mut self.0 {
            #[cfg(target_os = "linux")]
            Backend::Gvfs(g) => g.list(path, p),
            #[cfg(any(target_os = "linux", target_os = "macos", test))]
            Backend::Ptp(m) => m.list(path, p),
            #[cfg(windows)]
            Backend::Wpd(w) => w.list(path, p),
        }
    }

    fn preview(&mut self, path: &str, p: &Progress) -> Result<Option<Entries>> {
        match &mut self.0 {
            #[cfg(target_os = "linux")]
            Backend::Gvfs(_) => Ok(None),
            #[cfg(any(target_os = "linux", target_os = "macos", test))]
            Backend::Ptp(m) => {
                let Some(parent) = m.resolve_dir(path, false)? else {
                    return Ok(Some(Entries::new()));
                };
                let entries = m.read_children(parent, Some(&p.cancel))?;
                Ok(Some(
                    entries
                        .into_iter()
                        .map(|(_, name, stamp)| (names::canonical(&name), stamp))
                        .collect(),
                ))
            }
            #[cfg(windows)]
            Backend::Wpd(w) => w.preview(path, p).map(Some),
        }
    }

    pub fn stat(&mut self, path: &str) -> Result<Option<Stamp>> {
        match &mut self.0 {
            #[cfg(target_os = "linux")]
            Backend::Gvfs(g) => g.stat(path),
            #[cfg(any(target_os = "linux", target_os = "macos", test))]
            Backend::Ptp(m) => m.stat(path),
            #[cfg(windows)]
            Backend::Wpd(w) => w.stat(path),
        }
    }

    pub(super) fn download(
        &mut self,
        path: &str,
        dst: &mut impl Write,
        limit: u64,
        p: &Progress,
    ) -> Result<Digest> {
        let mut sink = Download {
            dst,
            remaining: limit,
            hash: twox_hash::XxHash3_128::new(),
            progress: p,
        };
        match &mut self.0 {
            #[cfg(target_os = "linux")]
            Backend::Gvfs(g) => {
                let mut file = g.open(path, p)?;
                let (size, hash) = pump(&mut file, dst, limit, p, &p.read)?;
                ensure!(size == limit, "远程文件大小与预览不一致，请重新比较");
                return Ok(hash);
            }
            #[cfg(any(target_os = "linux", target_os = "macos", test))]
            Backend::Ptp(m) => m.read_into(path, &mut sink, Some(limit), p)?,
            #[cfg(windows)]
            Backend::Wpd(w) => w.download(path, &mut sink, p)?,
        }
        p.check()?;
        ensure!(sink.remaining == 0, "远程文件大小与预览不一致，请重新比较");
        Ok(sink.hash.finish_128().to_le_bytes())
    }

    pub fn open(&mut self, path: &str, p: &Progress) -> Result<File> {
        match &mut self.0 {
            #[cfg(target_os = "linux")]
            Backend::Gvfs(g) => g.open(path, p),
            #[cfg(any(target_os = "linux", target_os = "macos", test))]
            Backend::Ptp(m) => m.open(path, p),
            #[cfg(windows)]
            Backend::Wpd(w) => w.open(path, p),
        }
    }

    pub fn upload(
        &mut self,
        path: &str,
        src: &mut dyn Read,
        stamp: &Stamp,
        p: &Progress,
        counter: &AtomicU64,
    ) -> Result<(u64, Digest)> {
        match &mut self.0 {
            #[cfg(target_os = "linux")]
            Backend::Gvfs(g) => g.upload(path, src, stamp, p, counter),
            #[cfg(any(target_os = "linux", target_os = "macos", test))]
            Backend::Ptp(m) => m.upload(path, src, stamp, p, counter),
            #[cfg(windows)]
            Backend::Wpd(w) => w.upload(path, src, stamp, p, counter),
        }
    }

    pub fn create_dir(&mut self, path: &str) -> Result<()> {
        match &mut self.0 {
            #[cfg(target_os = "linux")]
            Backend::Gvfs(g) => g.create_dir(path),
            #[cfg(any(target_os = "linux", target_os = "macos", test))]
            Backend::Ptp(m) => m.create_dir(path),
            #[cfg(windows)]
            Backend::Wpd(w) => w.create_dir(path),
        }
    }

    pub fn remove_file(&mut self, path: &str) -> Result<()> {
        match &mut self.0 {
            #[cfg(target_os = "linux")]
            Backend::Gvfs(g) => g.remove_file(path),
            #[cfg(any(target_os = "linux", target_os = "macos", test))]
            Backend::Ptp(m) => m.remove_file(path),
            #[cfg(windows)]
            Backend::Wpd(w) => w.remove_file(path),
        }
    }

    pub fn remove_dir(&mut self, path: &str) -> Result<()> {
        match &mut self.0 {
            #[cfg(target_os = "linux")]
            Backend::Gvfs(g) => g.remove_dir(path),
            #[cfg(any(target_os = "linux", target_os = "macos", test))]
            Backend::Ptp(m) => m.remove_dir(path),
            #[cfg(windows)]
            Backend::Wpd(w) => w.remove_dir(path),
        }
    }

    pub fn rename(&mut self, from: &str, to: &str) -> Result<()> {
        match &mut self.0 {
            #[cfg(target_os = "linux")]
            Backend::Gvfs(g) => g.rename(from, to),
            #[cfg(any(target_os = "linux", target_os = "macos", test))]
            Backend::Ptp(m) => m.rename(from, to),
            #[cfg(windows)]
            Backend::Wpd(w) => w.rename(from, to),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identical_device_names_select_distinct_serials() {
        let devices = ["AB12", "AB123"].map(|serial| DeviceInfo {
            name: "Phone".into(),
            model: "Phone".into(),
            serial: serial.into(),
            storages: Vec::new(),
        });
        assert_eq!(devices[0].selection_name(&devices), "AB12");
        assert_eq!(devices[1].selection_name(&devices), "AB123");
        assert_eq!(devices[0].selection_name(&devices[..1]), "Phone");
    }

    #[test]
    fn native_mtp_is_available_without_libmtp() {
        assert!(is_available());
        assert!(!backend_hint().is_empty());
        #[cfg(target_os = "linux")]
        {
            let _ = list_devices();
        }
        let _ = Mtp::from_session;
    }

    #[test]
    fn shared_mtp_pool_reuses_and_serializes_exclusive_usb_sessions() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        struct DummyUsb {
            live: Arc<AtomicUsize>,
        }
        impl DummyUsb {
            fn open(live: Arc<AtomicUsize>, max_live: &AtomicUsize) -> Result<Self> {
                let cur = live.fetch_add(1, Ordering::SeqCst) + 1;
                max_live.fetch_max(cur, Ordering::SeqCst);
                ensure!(cur == 1, "simulated USB EBUSY: concurrent claims ({cur})");
                Ok(Self { live })
            }
        }
        impl Drop for DummyUsb {
            fn drop(&mut self) {
                self.live.fetch_sub(1, Ordering::SeqCst);
            }
        }
        impl ptp::UsbBulk for DummyUsb {
            fn bulk_write(&mut self, data: &[u8], _timeout_ms: u32) -> Result<usize> {
                Ok(data.len())
            }
            fn bulk_read(&mut self, _buf: &mut [u8], _timeout_ms: u32) -> Result<usize> {
                Ok(0)
            }
            fn max_packet_size(&self) -> usize {
                512
            }
            fn clear_halt(&mut self) {}
        }

        let live = Arc::new(AtomicUsize::new(0));
        let max_live = Arc::new(AtomicUsize::new(0));
        let connects = Arc::new(AtomicUsize::new(0));
        let pool = Arc::new(SharedMtpPool::new());

        let key_a = MtpKey {
            device: "pixel 8".into(),
            storage: "internal".into(),
        };
        let key_b = MtpKey {
            device: "pixel 8".into(),
            storage: "sd card".into(),
        };
        pool.register(key_a.clone());
        pool.register(key_a.clone()); // simulate two Remote instances on same (device, storage)

        let open_dummy = |live: &Arc<AtomicUsize>,
                          max_live: &Arc<AtomicUsize>,
                          connects: &Arc<AtomicUsize>|
         -> Result<Mtp> {
            connects.fetch_add(1, Ordering::SeqCst);
            let usb = DummyUsb::open(live.clone(), max_live)?;
            Ok(Mtp(Backend::Ptp(PtpMtp::from_session(
                Session::from_usb_for_test(Box::new(usb)),
                1,
            ))))
        };

        // 1. First checkout connects once and returns to idle pool.
        let mut l1 = pool
            .acquire_with(key_a.clone(), || open_dummy(&live, &max_live, &connects))
            .unwrap();
        let m1 = l1.take();
        l1.checkin(m1);
        assert_eq!(connects.load(Ordering::SeqCst), 1);
        assert_eq!(live.load(Ordering::SeqCst), 1);

        // 2. Second checkout on same key reuses the pooled session without reconnecting.
        let mut l2 = pool
            .acquire_with(key_a.clone(), || open_dummy(&live, &max_live, &connects))
            .unwrap();
        let m2 = l2.take();
        l2.checkin(m2);
        assert_eq!(connects.load(Ordering::SeqCst), 1);

        // 3. Checkout on a different storage of the same physical USB device evicts idle
        //    handle first so live claims never exceed 1 (no EBUSY).
        pool.register(key_b.clone());
        let mut l3 = pool
            .acquire_with(key_b.clone(), || open_dummy(&live, &max_live, &connects))
            .unwrap();
        assert_eq!(connects.load(Ordering::SeqCst), 2);
        assert_eq!(max_live.load(Ordering::SeqCst), 1);
        let m3 = l3.take();
        l3.checkin(m3);

        // 4. Unregistering all remotes for key_b immediately releases the idle USB handle.
        pool.unregister(&key_b);
        pool.unregister(&key_a);
        pool.unregister(&key_a);
        assert_eq!(live.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn shared_mtp_pool_waits_for_slow_usb_close_before_reopening_or_enumerating() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
            mpsc,
        };

        struct SlowCloseUsb {
            live: Arc<AtomicUsize>,
            drop_started: Option<mpsc::Sender<()>>,
            allow_finish: Option<mpsc::Receiver<()>>,
        }
        impl SlowCloseUsb {
            fn open(
                live: Arc<AtomicUsize>,
                max_live: &AtomicUsize,
                drop_started: Option<mpsc::Sender<()>>,
                allow_finish: Option<mpsc::Receiver<()>>,
            ) -> Result<Self> {
                let cur = live.fetch_add(1, Ordering::SeqCst) + 1;
                max_live.fetch_max(cur, Ordering::SeqCst);
                ensure!(cur == 1, "simulated USB EBUSY: concurrent claims ({cur})");
                Ok(Self {
                    live,
                    drop_started,
                    allow_finish,
                })
            }
        }
        impl Drop for SlowCloseUsb {
            fn drop(&mut self) {
                if let Some(tx) = self.drop_started.take() {
                    let _ = tx.send(());
                }
                if let Some(rx) = self.allow_finish.take() {
                    let _ = rx.recv();
                }
                self.live.fetch_sub(1, Ordering::SeqCst);
            }
        }
        impl ptp::UsbBulk for SlowCloseUsb {
            fn bulk_write(&mut self, data: &[u8], _timeout_ms: u32) -> Result<usize> {
                Ok(data.len())
            }
            fn bulk_read(&mut self, _buf: &mut [u8], _timeout_ms: u32) -> Result<usize> {
                Ok(0)
            }
            fn max_packet_size(&self) -> usize {
                512
            }
            fn clear_halt(&mut self) {}
        }

        let pool = Arc::new(SharedMtpPool::new());
        let live = Arc::new(AtomicUsize::new(0));
        let max_live = Arc::new(AtomicUsize::new(0));
        let key_a = MtpKey {
            device: "pixel 8".into(),
            storage: "internal".into(),
        };
        let key_b = MtpKey {
            device: "pixel 8".into(),
            storage: "sd".into(),
        };

        // Case 1: unregister() evicting an idle exclusive-USB handle blocks begin_enumerate()
        // until the evicted handle's Drop actually completes.
        pool.register(key_a.clone());
        let (started_tx, started_rx) = mpsc::channel();
        let (finish_tx, finish_rx) = mpsc::channel();
        let mut lease = pool
            .acquire_with(key_a.clone(), || {
                let usb =
                    SlowCloseUsb::open(live.clone(), &max_live, Some(started_tx), Some(finish_rx))?;
                Ok(Mtp(Backend::Ptp(PtpMtp::from_session(
                    Session::from_usb_for_test(Box::new(usb)),
                    1,
                ))))
            })
            .unwrap();
        let client = lease.take();
        lease.checkin(client);
        assert_eq!(live.load(Ordering::SeqCst), 1);

        let pool_unreg = pool.clone();
        let key_a_unreg = key_a.clone();
        let unreg_thread = std::thread::spawn(move || {
            pool_unreg.unregister(&key_a_unreg);
        });
        started_rx.recv_timeout(Duration::from_secs(3)).unwrap();

        let (enum_entered_tx, enum_entered_rx) = mpsc::channel();
        let pool_enum = pool.clone();
        let live_enum = live.clone();
        let enum_thread = std::thread::spawn(move || {
            let _guard = pool_enum.begin_enumerate();
            let observed_live = live_enum.load(Ordering::SeqCst);
            enum_entered_tx.send(observed_live).unwrap();
        });
        assert!(
            enum_entered_rx
                .recv_timeout(Duration::from_millis(80))
                .is_err()
        );

        finish_tx.send(()).unwrap();
        assert_eq!(
            enum_entered_rx
                .recv_timeout(Duration::from_secs(3))
                .unwrap(),
            0
        );
        unreg_thread.join().unwrap();
        enum_thread.join().unwrap();

        // Case 2: MtpLease::checkin() discarding a non-kept exclusive-USB handle blocks
        // acquire_with() until Drop finishes, preventing concurrent USB claims (EBUSY).
        pool.register(key_a.clone());
        pool.register(key_b.clone());
        let (started_tx2, started_rx2) = mpsc::channel();
        let (finish_tx2, finish_rx2) = mpsc::channel();
        let mut lease2 = pool
            .acquire_with(key_a.clone(), || {
                let usb = SlowCloseUsb::open(
                    live.clone(),
                    &max_live,
                    Some(started_tx2),
                    Some(finish_rx2),
                )?;
                Ok(Mtp(Backend::Ptp(PtpMtp::from_session(
                    Session::from_usb_for_test(Box::new(usb)),
                    1,
                ))))
            })
            .unwrap();
        let client2 = lease2.take();
        // Unregister key_a while checked out so checkin() discards it instead of pooling.
        pool.unregister(&key_a);

        std::thread::scope(|scope| {
            let checkin_thread = scope.spawn(move || {
                lease2.checkin(client2);
            });
            started_rx2.recv_timeout(Duration::from_secs(3)).unwrap();

            let (acq_tx, acq_rx) = mpsc::channel();
            let pool_acq = pool.clone();
            let live_acq = live.clone();
            let max_live_acq = max_live.clone();
            let key_b_acq = key_b.clone();
            let acq_thread = scope.spawn(move || {
                let mut l = pool_acq
                    .acquire_with(key_b_acq, || {
                        let usb = SlowCloseUsb::open(live_acq.clone(), &max_live_acq, None, None)?;
                        Ok(Mtp(Backend::Ptp(PtpMtp::from_session(
                            Session::from_usb_for_test(Box::new(usb)),
                            2,
                        ))))
                    })
                    .unwrap();
                acq_tx.send(()).unwrap();
                let c = l.take();
                l.checkin(c);
            });
            assert!(acq_rx.recv_timeout(Duration::from_millis(80)).is_err());

            finish_tx2.send(()).unwrap();
            acq_rx.recv_timeout(Duration::from_secs(3)).unwrap();
            checkin_thread.join().unwrap();
            acq_thread.join().unwrap();
        });
        pool.unregister(&key_b);
        assert_eq!(live.load(Ordering::SeqCst), 0);
        assert_eq!(max_live.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn canonical_path_key_normalizes_each_segment_consistently() {
        assert_eq!(canonical_path_key(&clean_rel("Dir/ Sub")), "DIR/SUB");
        assert_eq!(canonical_path_key(&clean_rel("/Dir / Sub /")), "DIR/SUB");
        assert_eq!(canonical_path_key(&clean_rel("")), "");
    }

    #[test]
    fn non_exclusive_pool_allows_concurrency_reuses_idle_and_cleans_on_unregister() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        struct CountingUsb(Arc<AtomicUsize>);
        impl Drop for CountingUsb {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::SeqCst);
            }
        }
        impl ptp::UsbBulk for CountingUsb {
            fn bulk_write(&mut self, data: &[u8], _timeout_ms: u32) -> Result<usize> {
                Ok(data.len())
            }
            fn bulk_read(&mut self, _buf: &mut [u8], _timeout_ms: u32) -> Result<usize> {
                Ok(0)
            }
            fn max_packet_size(&self) -> usize {
                512
            }
            fn clear_halt(&mut self) {}
        }

        let pool = SharedMtpPool::new();
        let key = MtpKey {
            device: "pixel 9".into(),
            storage: "internal".into(),
        };
        let live = Arc::new(AtomicUsize::new(0));
        let connects = AtomicUsize::new(0);
        let open = || {
            connects.fetch_add(1, Ordering::SeqCst);
            live.fetch_add(1, Ordering::SeqCst);
            Ok(Mtp(Backend::Ptp(PtpMtp::from_session(
                Session::from_usb_for_test(Box::new(CountingUsb(live.clone()))),
                1,
            ))))
        };

        pool.register(key.clone());
        // Two concurrent leases for the same key must NOT block each other.
        let mut l1 = pool.acquire_non_exclusive_with(key.clone(), open).unwrap();
        let l2 = pool.acquire_non_exclusive_with(key.clone(), open).unwrap();
        assert_eq!(connects.load(Ordering::SeqCst), 2);
        assert_eq!(live.load(Ordering::SeqCst), 2);

        // Returning one lease makes it reusable without calling `connect` again.
        let c1 = l1.take();
        l1.checkin(c1);
        let mut l3 = pool.acquire_non_exclusive_with(key.clone(), open).unwrap();
        assert_eq!(connects.load(Ordering::SeqCst), 2);
        assert_eq!(live.load(Ordering::SeqCst), 2);

        // Dropping a lease without checkin closes the broken client instead of pooling it.
        drop(l2);
        assert_eq!(live.load(Ordering::SeqCst), 1);

        // Checking in l3 keeps it pooled until unregister evicts it.
        let c3 = l3.take();
        l3.checkin(c3);
        assert_eq!(live.load(Ordering::SeqCst), 1);

        pool.unregister(&key);
        assert_eq!(live.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn resolve_dir_recovers_from_stale_folder_cache_entries() {
        use std::collections::{BTreeMap, VecDeque};
        use std::sync::{Arc, Mutex};

        const CONTAINER_DATA: u16 = 2;
        const CONTAINER_RESPONSE: u16 = 3;
        const OP_GET_OBJECT_HANDLES: u16 = 0x1007;
        const OP_GET_OBJECT_INFO: u16 = 0x1008;
        const RESP_OK: u16 = 0x2001;
        const RESP_INVALID_OBJECT_HANDLE: u16 = 0x2009;
        const FORMAT_ASSOCIATION: u16 = 0x3001;
        const FORMAT_FILE: u16 = 0x3000;
        const STORAGE_ID: u32 = 0x0001_0001;

        #[derive(Clone)]
        struct MockObj {
            parent: u32,
            format: u16,
            name: String,
        }

        fn make_container(ctype: u16, code: u16, tx: u32, payload: &[u8]) -> Vec<u8> {
            let total = (12 + payload.len()) as u32;
            let mut out = Vec::with_capacity(total as usize);
            out.extend_from_slice(&total.to_le_bytes());
            out.extend_from_slice(&ctype.to_le_bytes());
            out.extend_from_slice(&code.to_le_bytes());
            out.extend_from_slice(&tx.to_le_bytes());
            out.extend_from_slice(payload);
            out
        }

        fn encode_info(obj: &MockObj) -> Vec<u8> {
            let mut out = Vec::new();
            out.extend_from_slice(&STORAGE_ID.to_le_bytes());
            out.extend_from_slice(&obj.format.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes()); // protection
            out.extend_from_slice(&0u32.to_le_bytes()); // compressed_size
            out.extend_from_slice(&0u16.to_le_bytes()); // thumb_format
            out.extend_from_slice(&0u32.to_le_bytes()); // thumb_compressed
            out.extend_from_slice(&0u32.to_le_bytes()); // thumb_w
            out.extend_from_slice(&0u32.to_le_bytes()); // thumb_h
            out.extend_from_slice(&0u32.to_le_bytes()); // img_w
            out.extend_from_slice(&0u32.to_le_bytes()); // img_h
            out.extend_from_slice(&0u32.to_le_bytes()); // img_depth
            out.extend_from_slice(&obj.parent.to_le_bytes());
            let assoc: u16 = if obj.format == FORMAT_ASSOCIATION {
                1
            } else {
                0
            };
            out.extend_from_slice(&assoc.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes()); // assoc_desc
            out.extend_from_slice(&0u32.to_le_bytes()); // seq
            // PTP string: filename (UTF-16LE + NUL)
            let units: Vec<u16> = obj.name.encode_utf16().chain(std::iter::once(0)).collect();
            out.push(units.len() as u8);
            for u in units {
                out.extend_from_slice(&u.to_le_bytes());
            }
            out.push(0); // created
            out.push(0); // modified
            out
        }

        struct MockUsb {
            objects: Arc<Mutex<BTreeMap<u32, MockObj>>>,
            rx: VecDeque<Vec<u8>>,
        }

        impl ptp::UsbBulk for MockUsb {
            fn bulk_write(&mut self, data: &[u8], _timeout_ms: u32) -> Result<usize> {
                let op = u16::from_le_bytes([data[6], data[7]]);
                let tx = u32::from_le_bytes([data[8], data[9], data[10], data[11]]);
                let mut params = Vec::new();
                for &chunk in data[12..].as_chunks::<4>().0 {
                    params.push(u32::from_le_bytes(chunk));
                }
                let objs = self.objects.lock().unwrap();
                match op {
                    OP_GET_OBJECT_HANDLES => {
                        let parent = params[2];
                        let ids: Vec<u32> = objs
                            .iter()
                            .filter(|(_, o)| {
                                o.parent == parent || (parent == ROOT_HANDLE && o.parent == 0)
                            })
                            .map(|(&id, _)| id)
                            .collect();
                        let mut body = Vec::new();
                        body.extend_from_slice(&(ids.len() as u32).to_le_bytes());
                        for id in ids {
                            body.extend_from_slice(&id.to_le_bytes());
                        }
                        self.rx
                            .push_back(make_container(CONTAINER_DATA, op, tx, &body));
                        self.rx
                            .push_back(make_container(CONTAINER_RESPONSE, RESP_OK, tx, &[]));
                    }
                    OP_GET_OBJECT_INFO => {
                        let id = params[0];
                        if let Some(o) = objs.get(&id) {
                            self.rx.push_back(make_container(
                                CONTAINER_DATA,
                                op,
                                tx,
                                &encode_info(o),
                            ));
                            self.rx
                                .push_back(make_container(CONTAINER_RESPONSE, RESP_OK, tx, &[]));
                        } else {
                            self.rx.push_back(make_container(
                                CONTAINER_RESPONSE,
                                RESP_INVALID_OBJECT_HANDLE,
                                tx,
                                &[],
                            ));
                        }
                    }
                    other => bail!("unexpected PTP op 0x{other:04x}"),
                }
                Ok(data.len())
            }

            fn bulk_read(&mut self, buf: &mut [u8], _timeout_ms: u32) -> Result<usize> {
                let pkt = self.rx.pop_front().context("unexpected bulk_read")?;
                let n = pkt.len().min(buf.len());
                buf[..n].copy_from_slice(&pkt[..n]);
                Ok(n)
            }

            fn max_packet_size(&self) -> usize {
                512
            }

            fn clear_halt(&mut self) {}
        }

        let objects = Arc::new(Mutex::new(BTreeMap::from([
            (
                10,
                MockObj {
                    parent: ROOT_HANDLE,
                    format: FORMAT_ASSOCIATION,
                    name: "Photos".into(),
                },
            ),
            (
                20,
                MockObj {
                    parent: 10,
                    format: FORMAT_ASSOCIATION,
                    name: "Trips".into(),
                },
            ),
        ])));
        let mut mtp = PtpMtp::from_session(
            Session::from_usb_for_test(Box::new(MockUsb {
                objects: Arc::clone(&objects),
                rx: VecDeque::new(),
            })),
            STORAGE_ID,
        );

        // 1. Prime cache with Photos (10) -> Trips (20).
        assert_eq!(mtp.resolve_dir("Photos/Trips", true).unwrap(), Some(20));
        assert_eq!(mtp.folders.get("PHOTOS"), Some(&10));
        assert_eq!(mtp.folders.get("PHOTOS/TRIPS"), Some(&20));

        // 2. Deleted & recreated handles: get_object_info(10) returns InvalidObjectHandle.
        //    Must recover cleanly via fresh lookup instead of aborting.
        {
            let mut objs = objects.lock().unwrap();
            objs.clear();
            objs.insert(
                11,
                MockObj {
                    parent: ROOT_HANDLE,
                    format: FORMAT_ASSOCIATION,
                    name: "Photos".into(),
                },
            );
            objs.insert(
                21,
                MockObj {
                    parent: 11,
                    format: FORMAT_ASSOCIATION,
                    name: "Trips".into(),
                },
            );
        }
        assert_eq!(mtp.resolve_dir("Photos/Trips", true).unwrap(), Some(21));
        assert_eq!(mtp.folders.get("PHOTOS"), Some(&11));
        assert_eq!(mtp.folders.get("PHOTOS/TRIPS"), Some(&21));

        // 3. Cached folder renamed & replaced by a new folder of the same name.
        {
            let mut objs = objects.lock().unwrap();
            objs.get_mut(&11).unwrap().name = "PhotosOld".into();
            objs.insert(
                12,
                MockObj {
                    parent: ROOT_HANDLE,
                    format: FORMAT_ASSOCIATION,
                    name: "Photos".into(),
                },
            );
            objs.insert(
                22,
                MockObj {
                    parent: 12,
                    format: FORMAT_ASSOCIATION,
                    name: "Trips".into(),
                },
            );
        }
        assert_eq!(mtp.resolve_dir("Photos/Trips", true).unwrap(), Some(22));
        assert_eq!(mtp.folders.get("PHOTOS"), Some(&12));
        assert_eq!(mtp.folders.get("PHOTOS/TRIPS"), Some(&22));

        // 4. Cached folder replaced by a regular file -> Ok(None) and cache evicted.
        {
            let mut objs = objects.lock().unwrap();
            objs.get_mut(&22).unwrap().format = FORMAT_FILE;
        }
        assert_eq!(mtp.resolve_dir("Photos/Trips", true).unwrap(), None);
        assert!(!mtp.folders.contains_key("PHOTOS/TRIPS"));

        // 5. Cached folder deleted permanently -> Ok(None) and cache evicted.
        {
            let mut objs = objects.lock().unwrap();
            objs.remove(&12);
        }
        assert_eq!(mtp.resolve_dir("Photos", true).unwrap(), None);
        assert!(!mtp.folders.contains_key("PHOTOS"));
    }
}
