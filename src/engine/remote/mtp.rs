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
    std::{
        collections::HashMap,
        io::{Seek, SeekFrom},
    },
};

/// Serialize raw USB enumeration / device open calls across threads.
#[cfg(any(target_os = "linux", target_os = "macos"))]
static USB_LOCK: LazyLock<Mutex<()>> = LazyLock::new(Default::default);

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
            existing.name.eq_ignore_ascii_case(&dev.name)
                || (!dev.serial.is_empty() && existing.serial.contains(&dev.serial))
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

pub(super) fn clean_rel(path: &str) -> Vec<&str> {
    path.split(['/', '\\'])
        .filter(|s| !s.is_empty() && *s != ".")
        .collect()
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
        let name_ok = want_device.is_empty()
            || (!friendly.is_empty() && friendly.eq_ignore_ascii_case(want_device))
            || (!model.is_empty() && model.eq_ignore_ascii_case(want_device))
            || (!serial.is_empty() && serial.eq_ignore_ascii_case(want_device));
        if !name_ok {
            return None;
        }
        let storages = read_storages(&mut session);
        let storage = if want_storage.is_empty() {
            storages.first()
        } else {
            storages
                .iter()
                .find(|s| s.name.eq_ignore_ascii_case(want_storage))
        }?;
        Some(Self::from_session(session, storage.id))
    }

    fn children(&mut self, parent_id: u32) -> Result<Vec<(u32, String, Stamp)>> {
        let handles = self
            .session
            .get_object_handles(self.storage_id, parent_id)?;
        let mut out = Vec::with_capacity(handles.len());
        for handle in handles {
            let info = self.session.get_object_info(handle)?;
            ensure!(valid_name(&info.filename), "MTP 设备返回了无效的文件名");
            let stamp = stamp_from_object(handle, &info);
            out.push((handle, info.filename, stamp));
        }
        Ok(out)
    }

    fn resolve_dir(&mut self, path: &str) -> Result<Option<u32>> {
        let parts = clean_rel(path);
        let key = parts.join("/");
        if let Some(&id) = self.folders.get(&key) {
            return Ok(Some(id));
        }
        let mut cur_id = ROOT_HANDLE;
        let mut cur_key = String::new();
        for part in parts {
            if !cur_key.is_empty() {
                cur_key.push('/');
            }
            cur_key.push_str(part);
            if let Some(&cached) = self.folders.get(&cur_key) {
                cur_id = cached;
                continue;
            }
            let entries = self.children(cur_id)?;
            let found = entries
                .into_iter()
                .find(|(_, name, st)| st.dir && name == part);
            let Some((id, _, _)) = found else {
                return Ok(None);
            };
            self.folders.insert(cur_key.clone(), id);
            cur_id = id;
        }
        Ok(Some(cur_id))
    }

    fn find_entry(&mut self, path: &str) -> Result<Option<(u32, u32, Stamp)>> {
        let parts = clean_rel(path);
        let Some((leaf, parents)) = parts.split_last() else {
            return Ok(Some((
                ROOT_HANDLE,
                ROOT_HANDLE,
                remote_stamp(true, 0, SystemTime::UNIX_EPOCH),
            )));
        };
        let parent_path = parents.join("/");
        let Some(parent_id) = self.resolve_dir(&parent_path)? else {
            return Ok(None);
        };
        let entries = self.children(parent_id)?;
        Ok(entries
            .into_iter()
            .find(|(_, name, _)| name == leaf)
            .map(|(id, _, st)| (id, parent_id, st)))
    }

    fn invalidate(&mut self, path: &str) {
        let key = clean_rel(path).join("/");
        if key.is_empty() {
            self.folders.clear();
            self.folders.insert(String::new(), ROOT_HANDLE);
        } else {
            self.folders
                .retain(|k, _| k.is_empty() || (k != &key && !k.starts_with(&format!("{key}/"))));
        }
    }

    fn list(&mut self, path: &str, p: &Progress) -> Result<Vec<(String, Option<Stamp>)>> {
        p.check()?;
        let Some(dir_id) = self.resolve_dir(path)? else {
            bail!("MTP 目录不存在：{path}");
        };
        let entries = self.children(dir_id)?;
        let prefix = clean_rel(path).join("/");
        let mut out = Vec::with_capacity(entries.len());
        for (id, name, stamp) in entries {
            if stamp.dir {
                let child_key = if prefix.is_empty() {
                    name.clone()
                } else {
                    format!("{prefix}/{name}")
                };
                self.folders.insert(child_key, id);
            }
            out.push((name, Some(stamp)));
        }
        Ok(out)
    }

    fn stat(&mut self, path: &str) -> Result<Option<Stamp>> {
        Ok(self.find_entry(path)?.map(|(_, _, st)| st))
    }

    fn open(&mut self, path: &str, p: &Progress) -> Result<File> {
        let Some((id, _, st)) = self.find_entry(path)? else {
            bail!("MTP 文件不存在：{path}");
        };
        ensure!(!st.dir, "不能按文件读取 MTP 目录：{path}");
        let mut temp = tempfile::tempfile()?;
        let received = self
            .session
            .get_object_to_writer(id, &mut temp, &p.cancel)?;
        ensure!(
            received == st.size,
            "MTP 文件下载长度与设备报告不一致：{path}"
        );
        p.check()?;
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
            .resolve_dir(&parents.join("/"))?
            .with_context(|| format!("MTP 父目录不存在：{}", parents.join("/")))?;
        ensure!(self.find_entry(path)?.is_none(), StageOccupied);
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
        if self.find_entry(path)?.is_some() {
            bail!("MTP 目标已存在：{path}");
        }
        let parent_id = self
            .resolve_dir(&parents.join("/"))?
            .with_context(|| format!("MTP 父目录不存在：{}", parents.join("/")))?;
        let id = self
            .session
            .create_folder(self.storage_id, parent_id, leaf)?;
        self.folders.insert(parts.join("/"), id);
        Ok(())
    }

    fn remove_file(&mut self, path: &str) -> Result<()> {
        let Some((id, _, st)) = self.find_entry(path)? else {
            bail!("MTP 文件不存在：{path}");
        };
        ensure!(!st.dir, "不能按文件删除 MTP 目录：{path}");
        self.session.delete_object(id)
    }

    fn remove_dir(&mut self, path: &str) -> Result<()> {
        let Some((id, _, st)) = self.find_entry(path)? else {
            bail!("MTP 目录不存在：{path}");
        };
        ensure!(st.dir, "路径不是 MTP 目录：{path}");
        ensure!(
            self.children(id)?.is_empty(),
            "MTP 目录非空，拒绝删除：{path}"
        );
        self.session.delete_object(id)?;
        self.invalidate(path);
        Ok(())
    }

    fn rename(&mut self, from: &str, to: &str) -> Result<()> {
        let Some((id, from_parent, _)) = self.find_entry(from)? else {
            bail!("MTP 源路径不存在：{from}");
        };
        let to_parts = clean_rel(to);
        let Some((to_leaf, to_parents)) = to_parts.split_last() else {
            bail!("MTP 目标路径无效：{to}");
        };
        ptp::validate_string(to_leaf)?;
        let to_parent = self
            .resolve_dir(&to_parents.join("/"))?
            .with_context(|| format!("MTP 目标父目录不存在：{}", to_parents.join("/")))?;
        if from_parent != to_parent {
            self.session.move_object(id, self.storage_id, to_parent)?;
        }
        let from_parts = clean_rel(from);
        let from_leaf = from_parts.last().copied().unwrap_or("");
        if from_leaf != *to_leaf {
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
            if let Some(ptp) =
                PtpMtp::match_session(session, &c.product, &c.serial, want_device, want_storage)
            {
                return Ok(Self(Backend::Ptp(ptp)));
            }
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
            if let Some(ptp) =
                PtpMtp::match_session(session, &c.product, &c.serial, want_device, want_storage)
            {
                return Ok(Self(Backend::Ptp(ptp)));
            }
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
    fn native_mtp_is_available_without_libmtp() {
        assert!(is_available());
        assert!(!backend_hint().is_empty());
        #[cfg(target_os = "linux")]
        {
            let _ = list_devices();
        }
        let _ = Mtp::from_session;
    }
}
