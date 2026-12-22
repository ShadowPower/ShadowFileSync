//! Linux GVFS MTP mount bridge (`/run/user/$UID/gvfs/mtp:host=*`).
//!
//! On GNOME, KDE, XFCE, and other modern Linux desktops, `gvfsd-mtp` claims
//! MTP phones automatically as soon as they are plugged in. Reading and
//! writing directly through the GVFS mount avoids `EBUSY` interface conflicts
//! and lets users sync without unmounting their phone from the file manager.
//! When no GVFS mount is present (e.g. minimal WMs or headless Linux), the
//! caller transparently falls back to the pure-Rust kernel `usbfs` backend.

use super::{DeviceInfo, Digest, MTP_POOL, MtpKey, SharedMtpPool, StorageInfo};
use crate::engine::remote::{Address, Progress, Stamp, remote_stamp};
use crate::safety::MutexExt;
use anyhow::{Context, Result, bail, ensure};
use std::{
    ffi::CString,
    fs::{self, File},
    io::{ErrorKind, Read, Write},
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
    sync::atomic::AtomicU64,
    time::SystemTime,
};

const MTP_PREFIX: &str = "mtp:host=";

fn gvfs_root() -> Option<PathBuf> {
    if let Ok(runtime) = std::env::var("XDG_RUNTIME_DIR")
        && !runtime.is_empty()
    {
        let p = PathBuf::from(runtime).join("gvfs");
        if p.is_dir() {
            return Some(p);
        }
    }
    let uid = unsafe { libc::getuid() };
    let fallback = PathBuf::from(format!("/run/user/{uid}/gvfs"));
    fallback.is_dir().then_some(fallback)
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn parse_gvfs_device_name(dir_name: &str) -> Option<(String, String, String)> {
    let raw_host = dir_name.strip_prefix(MTP_PREFIX)?;
    if raw_host.is_empty() {
        return None;
    }
    let decoded = percent_decode(raw_host);
    // GVFS names look like `Google_Pixel_8_ABC123` or `[usb:001,005]`.
    if decoded.starts_with('[') && decoded.ends_with(']') {
        let label = format!("MTP {decoded}");
        return Some((label.clone(), label, decoded));
    }
    let friendly = decoded.replace('_', " ").trim().to_owned();
    let display = if friendly.is_empty() {
        decoded.clone()
    } else {
        friendly
    };
    Some((display.clone(), display, decoded))
}

fn statvfs_space(path: &Path) -> (u64, u64) {
    let Ok(cpath) = CString::new(path.as_os_str().as_bytes()) else {
        return (0, 0);
    };
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(cpath.as_ptr(), &mut st) };
    if rc != 0 {
        return (0, 0);
    }
    let frsize = if st.f_frsize > 0 {
        st.f_frsize as u64
    } else {
        st.f_bsize as u64
    };
    let total = (st.f_blocks as u64).saturating_mul(frsize);
    let free = (st.f_bavail as u64).saturating_mul(frsize);
    (free, total)
}

#[derive(Clone, Debug)]
struct GvfsMount {
    info: DeviceInfo,
    dir: PathBuf,
    raw_dir_name: String,
    storage_paths: Vec<(String, PathBuf)>,
}

fn discover_mounts_in(root: &Path, query_space: bool) -> Vec<GvfsMount> {
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut mounts = Vec::new();
    for entry in entries.flatten() {
        let dir_name = entry.file_name().to_string_lossy().into_owned();
        let Some((name, model, serial)) = parse_gvfs_device_name(&dir_name) else {
            continue;
        };
        let path = entry.path();
        if !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let Ok(children) = fs::read_dir(&path) else {
            continue;
        };
        let mut storages = Vec::new();
        let mut storage_paths = Vec::new();
        for (idx, child) in children.flatten().enumerate() {
            let child_path = child.path();
            if !child.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            let sname = child.file_name().to_string_lossy().into_owned();
            if sname.is_empty() {
                continue;
            }
            let (free_bytes, total_bytes) = if query_space {
                statvfs_space(&child_path)
            } else {
                (0, 0)
            };
            storages.push(StorageInfo {
                id: (idx as u32).saturating_add(1),
                name: sname.clone(),
                free_bytes,
                total_bytes,
            });
            storage_paths.push((sname, child_path));
        }
        if storages.is_empty() {
            continue;
        }
        storages.sort_by(|a, b| a.name.cmp(&b.name));
        storage_paths.sort_by(|a, b| a.0.cmp(&b.0));
        mounts.push(GvfsMount {
            info: DeviceInfo {
                name,
                model,
                serial,
                storages,
            },
            dir: path,
            raw_dir_name: dir_name,
            storage_paths,
        });
    }
    mounts.sort_by(|a, b| a.info.name.cmp(&b.info.name));
    mounts
}

pub(super) fn list_devices() -> Vec<DeviceInfo> {
    let Some(root) = gvfs_root() else {
        return Vec::new();
    };
    discover_mounts_in(&root, true)
        .into_iter()
        .map(|m| m.info)
        .collect()
}

pub(super) struct GvfsMtp {
    root: PathBuf,
}

impl GvfsMtp {
    pub(super) fn try_connect(addr: &Address) -> Option<Self> {
        Self::connect_cached(&MTP_POOL, &gvfs_root()?, addr)
    }

    fn connect_cached(pool: &SharedMtpPool, root: &Path, addr: &Address) -> Option<Self> {
        let key = MtpKey::from_addr(addr);
        // Do not hold the pool mutex during potentially slow GVFS I/O.
        let cached = pool.state.lock_ok().gvfs_mounts.get(&key).cloned();
        if let Some(cached) = cached
            && cached.starts_with(root)
            && fs::symlink_metadata(&cached).is_ok_and(|m| m.is_dir())
        {
            return Some(Self { root: cached });
        }
        let found = Self::try_connect_in(root, addr);
        let mut state = pool.state.lock_ok();
        if let Some(mount) = &found {
            if state.refs.contains_key(&key) {
                state.gvfs_mounts.insert(key, mount.root.clone());
            }
        } else {
            state.gvfs_mounts.remove(&key);
        }
        found
    }

    fn try_connect_in(gvfs_dir: &Path, addr: &Address) -> Option<Self> {
        let want_device = addr.host.trim();
        let want_storage = addr.user.trim();
        let mut matched: Option<PathBuf> = None;
        for m in discover_mounts_in(gvfs_dir, false) {
            let name_ok = want_device.is_empty()
                || m.info.name.eq_ignore_ascii_case(want_device)
                || m.info.model.eq_ignore_ascii_case(want_device)
                || m.info.serial.eq_ignore_ascii_case(want_device)
                || m.raw_dir_name.eq_ignore_ascii_case(want_device);
            if !name_ok {
                continue;
            }
            let storage = if want_storage.is_empty() {
                if m.storage_paths.len() > 1 {
                    return None;
                }
                m.storage_paths.first()
            } else {
                let mut found = m
                    .storage_paths
                    .iter()
                    .filter(|(s, _)| s.eq_ignore_ascii_case(want_storage));
                let first = found.next();
                if found.next().is_some() {
                    return None;
                }
                first
            };
            if let Some((_, storage_path)) = storage {
                let _ = &m.dir;
                if matched.is_some() {
                    // Reject ambiguous device matches instead of picking arbitrarily.
                    return None;
                }
                matched = Some(storage_path.clone());
            }
        }
        matched.map(|root| Self { root })
    }

    fn resolve(&self, path: &str) -> Result<PathBuf> {
        let mut out = self.root.clone();
        // Reject substituted mount, storage and intermediate directories.
        for dir in self.root.ancestors().take(2) {
            ensure!(
                fs::symlink_metadata(dir)?.is_dir(),
                "GVFS MTP 存储目录已改变"
            );
        }
        for seg in path.split(['/', '\\']) {
            if seg.is_empty() || seg == "." {
                continue;
            }
            ensure!(super::valid_name(seg), "MTP 路径无效：{path}");
            if out != self.root
                && let Some(meta) = crate::engine::apply::metadata(&out)?
            {
                ensure!(meta.is_dir(), "MTP 父路径不是目录：{path}");
            }
            out.push(seg);
        }
        Ok(out)
    }

    fn stamp_from_meta(meta: &fs::Metadata) -> Stamp {
        let dir = meta.is_dir();
        let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        let mut s = remote_stamp(dir, if dir { 0 } else { meta.len() }, modified);
        if !dir {
            s.file_id = std::num::NonZeroU64::new(meta.ino());
        }
        s
    }

    pub(super) fn list(
        &mut self,
        path: &str,
        p: &Progress,
    ) -> Result<Vec<(String, Option<Stamp>)>> {
        p.check()?;
        let dir = self.resolve(path)?;
        ensure!(fs::symlink_metadata(&dir)?.is_dir(), "MTP 目录无效：{path}");
        let entries =
            fs::read_dir(&dir).with_context(|| format!("读取 GVFS MTP 目录失败：{path}"))?;
        let mut out = Vec::new();
        for entry in entries {
            p.check()?;
            let entry = entry.with_context(|| format!("遍历 GVFS MTP 目录失败：{path}"))?;
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| anyhow::anyhow!("GVFS MTP 文件名不是 UTF-8"))?;
            ensure!(super::valid_name(&name), "GVFS MTP 文件名无效");
            let meta = entry.metadata()?;
            ensure!(
                meta.is_file() || meta.is_dir(),
                "不支持的 MTP 文件类型：{name}"
            );
            let stamp = Self::stamp_from_meta(&meta);
            out.push((name, Some(stamp)));
        }
        Ok(out)
    }

    pub(super) fn stat(&mut self, path: &str) -> Result<Option<Stamp>> {
        let full = self.resolve(path)?;
        Ok(crate::engine::apply::metadata(&full)?
            .as_ref()
            .map(Self::stamp_from_meta))
    }

    pub(super) fn open(&mut self, path: &str, p: &Progress) -> Result<File> {
        p.check()?;
        crate::safety::open_read_nofollow(&self.resolve(path)?)
            .with_context(|| format!("打开 GVFS MTP 文件失败：{path}"))
    }

    pub(super) fn upload(
        &mut self,
        path: &str,
        src: &mut dyn Read,
        stamp: &Stamp,
        p: &Progress,
        counter: &AtomicU64,
    ) -> Result<(u64, Digest)> {
        let full = self.resolve(path)?;
        let mut dst = match File::create_new(&full) {
            Err(e) if e.kind() == ErrorKind::AlreadyExists => bail!(super::StageOccupied),
            result => result.with_context(|| format!("创建 GVFS MTP 目标文件失败：{path}"))?,
        };
        let result = (|| {
            let sent = super::pump(src, &mut dst, stamp.size, p, counter)?;
            ensure!(sent.0 == stamp.size, "MTP 上传时源文件长度改变");
            dst.flush()?;
            if stamp.modified != SystemTime::UNIX_EPOCH {
                let _ = dst.set_modified(stamp.modified);
            }
            Ok(sent)
        })();
        if result.is_err() {
            drop(dst);
            let _ = fs::remove_file(&full);
        }
        result
    }

    pub(super) fn create_dir(&mut self, path: &str) -> Result<()> {
        let full = self.resolve(path)?;
        fs::create_dir(&full).with_context(|| format!("创建 GVFS MTP 目录失败：{path}"))
    }

    pub(super) fn remove_file(&mut self, path: &str) -> Result<()> {
        let full = self.resolve(path)?;
        let meta =
            fs::symlink_metadata(&full).with_context(|| format!("MTP 文件不存在：{path}"))?;
        ensure!(meta.is_file(), "目标不是 MTP 普通文件：{path}");
        fs::remove_file(&full).with_context(|| format!("删除 GVFS MTP 文件失败：{path}"))
    }

    pub(super) fn remove_dir(&mut self, path: &str) -> Result<()> {
        let full = self.resolve(path)?;
        let meta =
            fs::symlink_metadata(&full).with_context(|| format!("MTP 目录不存在：{path}"))?;
        ensure!(meta.is_dir(), "路径不是 MTP 目录：{path}");
        ensure!(full != self.root, "不能删除 MTP 存储根目录");
        fs::remove_dir(&full).with_context(|| format!("删除 GVFS MTP 目录失败：{path}"))
    }

    pub(super) fn rename(&mut self, from: &str, to: &str) -> Result<()> {
        let src = self.resolve(from)?;
        let dst = self.resolve(to)?;
        ensure!(
            src != self.root && dst != self.root,
            "不能移动 MTP 存储根目录"
        );
        ensure!(
            crate::engine::apply::metadata(&src)?.is_some(),
            "MTP 源路径不存在：{from}"
        );
        crate::engine::moves::rename(&src, &dst)
            .with_context(|| format!("重命名/移动 GVFS MTP 对象失败：{from} -> {to}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::remote::Protocol;
    use std::{io::Cursor, sync::atomic::Ordering};

    #[test]
    fn parse_gvfs_host_names() {
        let (name, model, serial) =
            parse_gvfs_device_name("mtp:host=Google_Pixel_9_ABC123").unwrap();
        assert_eq!(name, "Google Pixel 9 ABC123");
        assert_eq!(model, "Google Pixel 9 ABC123");
        assert_eq!(serial, "Google_Pixel_9_ABC123");

        let (usb_name, _, usb_serial) =
            parse_gvfs_device_name("mtp:host=%5Busb%3A001%2C007%5D").unwrap();
        assert_eq!(usb_name, "MTP [usb:001,007]");
        assert_eq!(usb_serial, "[usb:001,007]");

        assert!(parse_gvfs_device_name("sftp:host=example.com").is_none());
    }

    #[test]
    fn gvfs_preserves_occupied_targets_and_rejects_links_and_changed_uploads() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("storage");
        fs::create_dir(&root).unwrap();
        let mut gvfs = GvfsMtp { root: root.clone() };
        let progress = Progress::default();
        fs::write(root.join("a"), "a").unwrap();
        fs::write(root.join("b"), "b").unwrap();
        assert!(gvfs.rename("a", "b").is_err());
        assert_eq!(fs::read(root.join("a")).unwrap(), b"a");
        assert_eq!(fs::read(root.join("b")).unwrap(), b"b");
        std::os::unix::fs::symlink(tmp.path(), root.join("linked")).unwrap();
        assert!(gvfs.create_dir("linked/outside").is_err());
        assert!(!tmp.path().join("outside").exists());
        assert!(gvfs.list("", &progress).is_err());
        assert!(gvfs.stat("linked").is_err());
        for size in [0, 2] {
            let stamp = remote_stamp(false, size, SystemTime::UNIX_EPOCH);
            assert!(
                gvfs.upload(
                    "stage",
                    &mut Cursor::new(b"x"),
                    &stamp,
                    &progress,
                    &AtomicU64::new(0)
                )
                .is_err()
            );
            assert!(!root.join("stage").exists());
        }
    }

    #[test]
    fn mount_cache_is_released_with_the_last_remote() {
        let tmp = tempfile::tempdir().unwrap();
        let storage = tmp.path().join("mtp:host=Phone_ABCD/Internal");
        fs::create_dir_all(&storage).unwrap();
        let addr = Address {
            protocol: Protocol::Mtp,
            host: "Phone_ABCD".into(),
            user: "Internal".into(),
            ..Address::default()
        };
        let pool = SharedMtpPool::new();
        let key = MtpKey::from_addr(&addr);
        let connect = || GvfsMtp::connect_cached(&pool, tmp.path(), &addr);
        assert!(connect().is_some());
        assert!(pool.state.lock_ok().gvfs_mounts.is_empty());
        pool.register(key.clone());
        pool.register(key.clone());
        assert!(connect().is_some());
        pool.unregister(&key);
        assert_eq!(pool.state.lock_ok().gvfs_mounts[&key], storage);
        pool.unregister(&key);
        assert!(pool.state.lock_ok().gvfs_mounts.is_empty());
    }

    #[test]
    fn gvfs_bridge_full_crud_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let storage = tmp
            .path()
            .join("mtp:host=Google_Pixel_9_XYZ")
            .join("Internal shared storage");
        fs::create_dir_all(&storage).unwrap();

        let mounts = discover_mounts_in(tmp.path(), true);
        assert_eq!(mounts.len(), 1);
        assert_eq!(mounts[0].info.name, "Google Pixel 9 XYZ");
        assert_eq!(mounts[0].info.storages.len(), 1);
        assert_eq!(mounts[0].info.storages[0].name, "Internal shared storage");

        let addr = Address {
            protocol: Protocol::Mtp,
            host: "Google Pixel 9 XYZ".into(),
            user: "Internal shared storage".into(),
            ..Address::default()
        };
        let mut gvfs = GvfsMtp::try_connect_in(tmp.path(), &addr).expect("connect gvfs");
        let progress = Progress::default();
        let counter = AtomicU64::new(0);

        gvfs.create_dir("DCIM").unwrap();
        gvfs.create_dir("DCIM/Camera").unwrap();

        let payload = b"hello from gvfs mtp bridge";
        let stamp = remote_stamp(false, payload.len() as u64, SystemTime::UNIX_EPOCH);
        let (sent, _digest) = gvfs
            .upload(
                "DCIM/Camera/photo.jpg",
                &mut Cursor::new(payload),
                &stamp,
                &progress,
                &counter,
            )
            .unwrap();
        assert_eq!(sent, payload.len() as u64);
        assert_eq!(counter.load(Ordering::Relaxed), payload.len() as u64);

        let collision = gvfs
            .upload(
                "DCIM/Camera/photo.jpg",
                &mut Cursor::new(b"replacement"),
                &stamp,
                &progress,
                &counter,
            )
            .unwrap_err();
        assert!(collision.is::<super::super::StageOccupied>());
        let st = gvfs.stat("DCIM/Camera/photo.jpg").unwrap().unwrap();
        assert!(!st.dir);
        assert_eq!(st.size, payload.len() as u64);

        let mut downloaded = Vec::new();
        gvfs.open("DCIM/Camera/photo.jpg", &progress)
            .unwrap()
            .read_to_end(&mut downloaded)
            .unwrap();
        assert_eq!(downloaded, payload);

        let items = gvfs.list("DCIM/Camera", &progress).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].0, "photo.jpg");

        gvfs.rename("DCIM/Camera/photo.jpg", "DCIM/moved.jpg")
            .unwrap();
        assert!(gvfs.stat("DCIM/Camera/photo.jpg").unwrap().is_none());
        assert!(gvfs.stat("DCIM/moved.jpg").unwrap().is_some());

        gvfs.remove_file("DCIM/moved.jpg").unwrap();
        assert!(gvfs.remove_file("DCIM/moved.jpg").is_err());
        assert!(gvfs.create_dir("DCIM").is_err());
        gvfs.remove_dir("DCIM/Camera").unwrap();
        assert!(gvfs.remove_dir("DCIM/Camera").is_err());
        gvfs.remove_dir("DCIM").unwrap();
        assert!(gvfs.stat("DCIM").unwrap().is_none());

        assert!(gvfs.stat("../escape").is_err());
    }
}
