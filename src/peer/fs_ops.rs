//! Peer-side local filesystem operations: secure path authorization, volume & quick-location
//! enumeration, fast parallel tree scanning, batch hashing, atomic small-file staging,
//! block-level delta signatures/patching, remote trash/versioning, and volume flush.
use super::identity::{AccessScope, PeerOs};
use super::protocol::*;
use crate::engine::{StageFile, peer_hash};
use crate::model::{Deletion, LinkMode, Style};
use crate::safety::{MutexExt, open_read_with_meta};
use crate::storage::Medium;
use anyhow::{Context, Result, bail, ensure};
use rayon::prelude::*;
use sha2::{Digest as _, Sha256};
use std::collections::HashMap;
use std::fs::{self, File, Metadata};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use twox_hash::XxHash3_128;

pub const DELTA_BLOCK_SIZE: u32 = 128 * 1024; // 128 KiB blocks for large-file delta sync
pub const DELTA_MIN_FILE_SIZE: u64 = 16 * 1024 * 1024; // 16 MiB threshold for delta sync

/// Security guard encapsulating data_dir exclusion, AccessScope, and read-only mode.
#[derive(Clone, Debug)]
pub struct SecurityPolicy {
    pub data_dir: PathBuf,
    pub access_scope: AccessScope,
    pub read_only: bool,
}

impl SecurityPolicy {
    pub fn require_writable(&self) -> Result<()> {
        ensure!(!self.read_only, "远程设备当前为只读模式，已拒绝写入操作");
        Ok(())
    }

    /// Normalize a wire path (using `/` separators) into a native OS path.
    pub fn parse_wire_path(raw: &str) -> Result<PathBuf> {
        ensure!(!raw.chars().any(char::is_control), "路径包含无效控制字符");
        ensure!(!raw.is_empty(), "路径不能为空");

        #[cfg(windows)]
        {
            // Support `/C:/Users/...` or `C:/Users/...` or `C:\Users\...`. Reject UNC `\\` and bare `/`.
            ensure!(
                !raw.starts_with(r"\\") && !raw.starts_with("//"),
                "不支持通过联机路径访问 UNC 网络共享"
            );
            let s = raw.strip_prefix('/').unwrap_or(raw);
            let normalized = s.replace('/', "\\");
            let bytes = normalized.as_bytes();
            ensure!(
                bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':',
                "Windows 远程路径缺少有效盘符：{raw}"
            );
            if normalized.len() == 2 {
                return Ok(PathBuf::from(format!("{normalized}\\")));
            }
            ensure!(bytes[2] == b'\\', "Windows 远程路径必须为绝对路径：{raw}");
            return Ok(PathBuf::from(normalized));
        }

        #[cfg(not(windows))]
        {
            if raw.starts_with('/') {
                Ok(PathBuf::from(raw))
            } else {
                Ok(PathBuf::from(format!("/{raw}")))
            }
        }
    }

    /// Format a native OS path into a clean wire path string.
    pub fn to_wire_path(path: &Path) -> String {
        #[cfg(windows)]
        {
            let s = path.to_string_lossy();
            let s = s.strip_prefix(r"\\?\").unwrap_or(&s);
            let s = s.replace('\\', "/");
            if s.starts_with('/') {
                s
            } else {
                format!("/{s}")
            }
        }
        #[cfg(not(windows))]
        {
            path.to_string_lossy().into_owned()
        }
    }

    /// Resolve an absolute user-requested path and verify it is permitted by AccessScope
    /// and does not touch `data_dir` or internal lock/archive directories.
    pub fn authorize_root(&self, raw_path: &str, must_exist: bool) -> Result<PathBuf> {
        let path = Self::parse_wire_path(raw_path)?;
        // Reject explicit `..` traversal in raw input
        ensure!(
            !path.components().any(|c| matches!(c, Component::ParentDir)),
            "路径不能包含上级目录跳转（..）"
        );
        let abs = std::path::absolute(&path)?;
        let (existing_anc, suffix, _) = split_existing_ancestor(&abs)?;
        if must_exist {
            ensure!(suffix.is_empty(), "远程目录不存在：{}", abs.display());
        }
        let canon_anc = existing_anc
            .canonicalize()
            .with_context(|| format!("无法访问远程路径：{}", existing_anc.display()))?;
        let mut resolved = canon_anc.clone();
        for part in &suffix {
            resolved.push(part);
        }

        self.check_forbidden(&canon_anc, &resolved)?;
        self.check_scope(&canon_anc, &resolved)?;
        Ok(resolved)
    }

    fn check_forbidden(&self, canon_anc: &Path, resolved: &Path) -> Result<()> {
        let data_canon = self
            .data_dir
            .canonicalize()
            .unwrap_or_else(|_| self.data_dir.clone());
        ensure!(
            !path_starts_with_os(resolved, &data_canon)
                && !path_starts_with_os(canon_anc, &data_canon),
            "禁止访问远程设备的程序配置与密钥目录"
        );
        for comp in resolved.components() {
            if let Component::Normal(name) = comp {
                let s = name.to_string_lossy();
                ensure!(
                    !s.eq_ignore_ascii_case(".shadowfilesync-lock.sfs_tmp")
                        && !s.eq_ignore_ascii_case(".shadowfilesync-peer.lock")
                        && !s.eq_ignore_ascii_case("sync.ffs_lock")
                        && !s.eq_ignore_ascii_case(".sync.ffs_lock"),
                    "禁止访问内部同步锁路径"
                );
            }
        }
        Ok(())
    }

    fn check_scope(&self, canon_anc: &Path, resolved: &Path) -> Result<()> {
        if let AccessScope::RestrictedRoots { roots } = &self.access_scope {
            ensure!(!roots.is_empty(), "远程设备尚未配置任何允许访问的共享目录");
            let allowed = roots.iter().any(|r| {
                let r_canon = r.canonicalize().unwrap_or_else(|_| r.clone());
                path_starts_with_os(resolved, &r_canon) && path_starts_with_os(canon_anc, &r_canon)
            });
            ensure!(allowed, "目标目录不在远程设备允许访问的共享范围内");
        }
        Ok(())
    }

    /// Safely join a relative wire path under an already-authorized canonical root,
    /// ensuring no `..`, no absolute override, and no symlink escape in intermediate dirs.
    pub fn resolve_rel(
        &self,
        root: &Path,
        rel_wire: &str,
        allow_leaf_symlink: bool,
    ) -> Result<PathBuf> {
        self.resolve_rel_inner(root, rel_wire, allow_leaf_symlink, true)
    }

    /// Same as `resolve_rel`, but rejects empty relative paths (for file mutations/deletes/moves).
    pub fn resolve_rel_nonempty(
        &self,
        root: &Path,
        rel_wire: &str,
        allow_leaf_symlink: bool,
    ) -> Result<PathBuf> {
        self.resolve_rel_inner(root, rel_wire, allow_leaf_symlink, false)
    }

    fn resolve_rel_inner(
        &self,
        root: &Path,
        rel_wire: &str,
        allow_leaf_symlink: bool,
        allow_empty: bool,
    ) -> Result<PathBuf> {
        ensure!(
            !rel_wire.chars().any(char::is_control),
            "相对路径包含控制字符"
        );
        if rel_wire.is_empty() {
            ensure!(allow_empty, "远程相对路径不能为空");
            return Ok(root.to_owned());
        }
        let mut cur = PathBuf::with_capacity(root.as_os_str().len() + 1 + rel_wire.len());
        cur.push(root);
        let mut parts = rel_wire.split('/').peekable();
        while let Some(part) = parts.next() {
            ensure!(
                !part.is_empty()
                    && part != "."
                    && part != ".."
                    && !part.contains('\\')
                    && (!cfg!(windows) || !part.contains(':')),
                "非法的相对路径段：{part}"
            );
            cur.push(part);
            if parts.peek().is_none() {
                break;
            }
            match fs::symlink_metadata(&cur) {
                Ok(meta) => ensure!(
                    meta.is_dir() && !meta.file_type().is_symlink(),
                    "中间路径不是真实目录（拒绝符号链接穿越）：{}",
                    cur.display()
                ),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(e).with_context(|| format!("无法访问路径：{}", cur.display()));
                }
            }
        }
        // Use the same no-follow lookup for the leaf and for locating the
        // nearest existing ancestor. Never cache it across operations.
        let (existing_anc, meta) = existing_ancestor(&cur)?;
        let leaf_exists = existing_anc.as_os_str() == cur.as_os_str();
        ensure!(
            (leaf_exists && allow_leaf_symlink) || !meta.file_type().is_symlink(),
            "目标路径是符号链接：{}",
            existing_anc.display()
        );
        let canonical = existing_anc.canonicalize();
        let resolved_leaf = leaf_exists && canonical.is_ok();
        let canon_anc = canonical.as_deref().unwrap_or(existing_anc);
        let extended;
        let resolved = if leaf_exists {
            canon_anc
        } else {
            extended = canon_anc.join(cur.strip_prefix(existing_anc)?);
            &extended
        };
        self.check_forbidden(canon_anc, resolved)?;
        if cur.as_os_str() != resolved.as_os_str() {
            self.check_forbidden(&cur, &cur)?;
        }
        self.check_scope(canon_anc, resolved)?;
        if allow_leaf_symlink
            && !resolved_leaf
            && let Ok(canon) = cur.canonicalize()
        {
            self.check_forbidden(&canon, &canon)?;
        }
        Ok(cur)
    }
}

/// OS-aware path prefix check: case-insensitive on Windows & macOS so case-altered paths
/// cannot bypass `data_dir` exclusion or `RestrictedRoots` scope checks.
pub(crate) fn path_starts_with_os(path: &Path, prefix: &Path) -> bool {
    #[cfg(any(windows, target_os = "macos"))]
    {
        let mut p_it = path.components();
        for pre in prefix.components() {
            let Some(cur) = p_it.next() else {
                return false;
            };
            match (cur, pre) {
                (Component::Normal(a), Component::Normal(b)) => {
                    if a.to_string_lossy().to_lowercase() != b.to_string_lossy().to_lowercase() {
                        return false;
                    }
                }
                (Component::Prefix(a), Component::Prefix(b)) => {
                    if a.as_os_str().to_string_lossy().to_lowercase()
                        != b.as_os_str().to_string_lossy().to_lowercase()
                    {
                        return false;
                    }
                }
                (a, b) if a == b => {}
                _ => return false,
            }
        }
        true
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        path.starts_with(prefix)
    }
}

#[cfg(windows)]
pub(crate) use crate::engine::clear_readonly as clear_readonly_windows;

#[cfg(not(windows))]
pub(crate) fn clear_readonly_windows(_path: &Path) {}

fn is_same_fs_object(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(ma), Ok(mb)) = (fs::symlink_metadata(a), fs::symlink_metadata(b)) {
            ma.dev() == mb.dev() && ma.ino() == mb.ino()
        } else {
            false
        }
    }
    #[cfg(not(unix))]
    {
        if let (Ok(ca), Ok(cb)) = (a.canonicalize(), b.canonicalize()) {
            path_starts_with_os(&ca, &cb) && path_starts_with_os(&cb, &ca)
        } else {
            false
        }
    }
}

pub fn existing_ancestor(abs: &Path) -> Result<(&Path, Metadata)> {
    for cur in abs.ancestors() {
        match fs::symlink_metadata(cur) {
            Ok(meta) => return Ok((cur, meta)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("无法访问路径：{}", cur.display())),
        }
    }
    bail!("找不到有效的上级目录：{}", abs.display())
}

fn split_existing_ancestor(abs: &Path) -> Result<(&Path, Vec<String>, Metadata)> {
    let (ancestor, meta) = existing_ancestor(abs)?;
    let mut suffix = Vec::new();
    for part in abs.strip_prefix(ancestor)?.components() {
        let Component::Normal(name) = part else {
            bail!("无效的路径段：{}", abs.display());
        };
        suffix.push(name.to_string_lossy().into_owned());
    }
    Ok((ancestor, suffix, meta))
}

// --- OS Quick Locations & Volumes ---

pub fn collect_roots(policy: &SecurityPolicy, device_name: &str) -> GetRootsResp {
    let restricted = matches!(policy.access_scope, AccessScope::RestrictedRoots { .. });
    if let AccessScope::RestrictedRoots { roots } = &policy.access_scope {
        let mut quick = Vec::new();
        let mut volumes = Vec::new();
        for r in roots {
            let canon = r.canonicalize().unwrap_or_else(|_| r.clone());
            if !canon.is_dir() {
                continue;
            }
            let wire = SecurityPolicy::to_wire_path(&canon);
            let name = canon
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(&wire)
                .to_owned();
            quick.push(QuickLocation {
                label: name.clone(),
                kind: QuickKind::Root,
                path: wire.clone(),
            });
            let (total_bytes, free_bytes) = disk_space(&canon);
            volumes.push(VolumeEntry {
                name,
                path: wire,
                medium: crate::storage::probe_medium(&canon),
                total_bytes,
                free_bytes,
            });
        }
        let default_path = quick
            .first()
            .map(|q| q.path.clone())
            .unwrap_or_else(|| "/".into());
        return GetRootsResp {
            first_page: None,
            os: PeerOs::current(),
            device_name: device_name.to_owned(),
            read_only: policy.read_only,
            restricted: true,
            default_path,
            quick,
            volumes,
        };
    }

    let mut quick = Vec::new();
    if let Some(ud) = directories::UserDirs::new() {
        let candidates = [
            ("主目录", QuickKind::Home, Some(ud.home_dir())),
            ("桌面", QuickKind::Desktop, ud.desktop_dir()),
            ("文档", QuickKind::Documents, ud.document_dir()),
            ("下载", QuickKind::Downloads, ud.download_dir()),
            ("图片", QuickKind::Pictures, ud.picture_dir()),
        ];
        for (label, kind, opt) in candidates {
            if let Some(p) = opt
                && p.is_dir()
            {
                let canon = p.canonicalize().unwrap_or_else(|_| p.to_owned());
                if policy.check_forbidden(&canon, &canon).is_ok() {
                    quick.push(QuickLocation {
                        label: label.to_owned(),
                        kind,
                        path: SecurityPolicy::to_wire_path(&canon),
                    });
                }
            }
        }
    }

    let volumes = enumerate_volumes();
    let default_path = quick
        .first()
        .map(|q| q.path.clone())
        .or_else(|| volumes.first().map(|v| v.path.clone()))
        .unwrap_or_else(|| "/".into());

    GetRootsResp {
        first_page: None,
        os: PeerOs::current(),
        device_name: device_name.to_owned(),
        read_only: policy.read_only,
        restricted,
        default_path,
        quick,
        volumes,
    }
}

fn enumerate_volumes() -> Vec<VolumeEntry> {
    let mut out = Vec::new();

    #[cfg(target_os = "linux")]
    {
        let mut seen = std::collections::HashSet::new();
        let mut seen_src = std::collections::HashSet::new();
        let mut add = |name: String, path: &Path| {
            if !path.is_dir() {
                return;
            }
            let wire = SecurityPolicy::to_wire_path(path);
            if !seen.insert(wire.clone()) {
                return;
            }
            let (total_bytes, free_bytes) = disk_space(path);
            out.push(VolumeEntry {
                name,
                path: wire,
                medium: crate::storage::probe_medium(path),
                total_bytes,
                free_bytes,
            });
        };
        add("系统根目录 (/)".into(), Path::new("/"));
        if let Ok(mounts) = fs::read_to_string("/proc/mounts") {
            const SKIP_FS: &[&str] = &[
                "proc",
                "sysfs",
                "tmpfs",
                "devtmpfs",
                "devpts",
                "cgroup",
                "cgroup2",
                "pstore",
                "efivarfs",
                "bpf",
                "autofs",
                "mqueue",
                "hugetlbfs",
                "debugfs",
                "tracefs",
                "securityfs",
                "fusectl",
                "configfs",
                "ramfs",
                "overlay",
                "squashfs",
                "nsfs",
                "rpc_pipefs",
            ];
            const SKIP_PREFIXES: &[&str] = &[
                "/boot", "/snap", "/etc", "/var", "/usr", "/lib", "/bin", "/sbin", "/dev", "/proc",
                "/sys", "/tmp",
            ];
            // Record the root mount's backing device first so container/bind mounts
            // backed by the same root partition are not duplicated as fake volumes.
            for line in mounts.lines() {
                let mut cols = line.split_whitespace();
                if let (Some(src), Some(raw_mp)) = (cols.next(), cols.next())
                    && raw_mp == "/"
                    && src.starts_with('/')
                {
                    seen_src.insert(src.to_owned());
                }
            }
            for line in mounts.lines() {
                let mut cols = line.split_whitespace();
                let Some(src) = cols.next() else { continue };
                let Some(raw_mp) = cols.next() else { continue };
                let Some(fstype) = cols.next() else { continue };
                if SKIP_FS.contains(&fstype) || !src.starts_with('/') {
                    continue;
                }
                let mp = raw_mp.replace("\\040", " ").replace("\\011", "\t");
                if mp == "/"
                    || SKIP_PREFIXES
                        .iter()
                        .any(|p| mp == *p || mp.starts_with(&format!("{p}/")))
                    || (mp.starts_with("/run") && !mp.starts_with("/run/media/"))
                    || mp.contains("/.")
                {
                    continue;
                }
                // Deduplicate bind mounts sharing the same backing block device.
                if !seen_src.insert(src.to_owned()) {
                    continue;
                }
                let p = Path::new(&mp);
                let label = p
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(|n| format!("{n} ({mp})"))
                    .unwrap_or_else(|| mp.clone());
                add(label, p);
            }
        }
    }

    #[cfg(target_os = "macos")]
    {
        let (total_bytes, free_bytes) = disk_space(Path::new("/"));
        out.push(VolumeEntry {
            name: "Macintosh HD".into(),
            path: "/".into(),
            medium: crate::storage::probe_medium(Path::new("/")),
            total_bytes,
            free_bytes,
        });
        if let Ok(rd) = fs::read_dir("/Volumes") {
            for entry in rd.flatten() {
                let p = entry.path();
                if let Ok(meta) = fs::symlink_metadata(&p)
                    && meta.is_dir()
                    && !meta.file_type().is_symlink()
                {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    let (total_bytes, free_bytes) = disk_space(&p);
                    out.push(VolumeEntry {
                        name,
                        path: SecurityPolicy::to_wire_path(&p),
                        medium: crate::storage::probe_medium(&p),
                        total_bytes,
                        free_bytes,
                    });
                }
            }
        }
    }

    #[cfg(windows)]
    {
        let mask = unsafe { windows_sys::Win32::Storage::FileSystem::GetLogicalDrives() };
        for bit in 0..26u32 {
            if mask & (1 << bit) == 0 {
                continue;
            }
            let letter = (b'A' + bit as u8) as char;
            let root = PathBuf::from(format!("{letter}:\\"));
            if !root.is_dir() {
                continue;
            }
            let (total_bytes, free_bytes) = disk_space(&root);
            out.push(VolumeEntry {
                name: format!("本地磁盘 ({letter}:)"),
                path: SecurityPolicy::to_wire_path(&root),
                medium: crate::storage::probe_medium(&root),
                total_bytes,
                free_bytes,
            });
        }
    }

    out
}

#[allow(clippy::unnecessary_cast)]
pub fn disk_space(path: &Path) -> (u64, u64) {
    #[cfg(target_os = "linux")]
    {
        if let Ok(st) = rustix::fs::statvfs(path) {
            let frsize = st.f_frsize as u64;
            let total = (st.f_blocks as u64).saturating_mul(frsize);
            let avail = (st.f_bavail as u64).saturating_mul(frsize);
            return (total, avail);
        }
        (0, 0)
    }
    #[cfg(target_os = "macos")]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        if let Ok(cpath) = CString::new(path.as_os_str().as_bytes()) {
            let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
            if unsafe { libc::statvfs(cpath.as_ptr(), &mut st) } == 0 {
                let frsize = st.f_frsize as u64;
                let total = (st.f_blocks as u64).saturating_mul(frsize);
                let avail = (st.f_bavail as u64).saturating_mul(frsize);
                return (total, avail);
            }
        }
        (0, 0)
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let mut free_avail = 0u64;
        let mut total = 0u64;
        let mut total_free = 0u64;
        let ok = unsafe {
            windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(
                wide.as_ptr(),
                &mut free_avail,
                &mut total,
                &mut total_free,
            )
        };
        if ok != 0 {
            return (total, free_avail);
        }
        (0, 0)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = path;
        (0, 0)
    }
}

// --- Remote Directory Browser Operations ---

pub fn list_directory(policy: &SecurityPolicy, req: &ListDirReq) -> Result<ListDirResp> {
    let dir = policy.authorize_root(&req.path, true)?;
    ensure!(dir.is_dir(), "远程路径不是目录：{}", dir.display());

    let canonical_path = SecurityPolicy::to_wire_path(&dir);
    let parent_path = dir.parent().and_then(|p| {
        if p == dir {
            return None;
        }
        let p_wire = SecurityPolicy::to_wire_path(p);
        policy.authorize_root(&p_wire, true).ok().map(|_| p_wire)
    });

    let rd = fs::read_dir(&dir)
        .with_context(|| format!("无权限或无法读取远程目录：{}", dir.display()))?;

    let max_entries = if req.unlimited {
        usize::MAX
    } else {
        20_000usize
    };
    let mut dirs = Vec::new();
    let mut files = Vec::new();
    let mut truncated = false;

    let data_canon = policy
        .data_dir
        .canonicalize()
        .unwrap_or_else(|_| policy.data_dir.clone());

    for item in rd {
        let Ok(entry) = item else { continue };
        let name_os = entry.file_name();
        let Some(name) = name_os.to_str() else {
            continue;
        };
        let hidden = is_hidden(name, &entry);
        if hidden && !req.include_hidden {
            continue;
        }
        if name.eq_ignore_ascii_case(".shadowfilesync-lock.sfs_tmp")
            || name.eq_ignore_ascii_case(".shadowfilesync-peer.lock")
            || name.eq_ignore_ascii_case("sync.ffs_lock")
        {
            continue;
        }
        let full = entry.path();
        if path_starts_with_os(&full, &data_canon)
            || full
                .canonicalize()
                .is_ok_and(|c| path_starts_with_os(&c, &data_canon))
        {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&full) else {
            continue;
        };
        let is_symlink = meta.file_type().is_symlink();
        let is_dir = if is_symlink {
            fs::metadata(&full).is_ok_and(|m| m.is_dir())
        } else {
            meta.is_dir()
        };
        if !is_dir && !req.include_files {
            continue;
        }
        let (modified_sec, modified_nsec) = meta
            .modified()
            .ok()
            .map(system_time_to_sec_nsec)
            .unwrap_or((0, 0));
        let readable = check_entry_readable(&meta);
        let item = DirEntryItem {
            name: name.to_owned(),
            is_dir,
            is_symlink,
            hidden,
            readable,
            size: if is_dir { 0 } else { meta.len() },
            modified_sec,
            modified_nsec,
        };
        if is_dir {
            if dirs.len() < max_entries {
                dirs.push(item);
            } else {
                truncated = true;
            }
        } else if dirs.len() + files.len() < max_entries {
            files.push(item);
        } else {
            truncated = true;
        }
    }

    dirs.sort_by_cached_key(|a| a.name.to_lowercase());
    files.sort_by_cached_key(|a| a.name.to_lowercase());
    dirs.extend(files);
    if dirs.len() > max_entries {
        dirs.truncate(max_entries);
        truncated = true;
    }

    Ok(ListDirResp {
        canonical_path,
        parent_path,
        entries: dirs,
        truncated,
    })
}

fn is_hidden(name: &str, entry: &fs::DirEntry) -> bool {
    if name.starts_with('.') {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if let Ok(m) = entry.metadata() {
            return m.file_attributes() & 0x2 != 0;
        }
    }
    let _ = entry;
    false
}

fn check_entry_readable(meta: &Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = meta.permissions().mode();
        // Only flag clearly 0000 chmodded entries; root/group ownership may still allow access.
        mode & 0o444 != 0
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        true
    }
}

pub fn create_directory(policy: &SecurityPolicy, req: &MkdirReq) -> Result<MkdirResp> {
    policy.require_writable()?;
    let parent = policy.authorize_root(&req.parent_path, true)?;
    ensure!(parent.is_dir(), "父路径不是目录");
    let name = req.name.as_str();
    ensure!(
        !name.trim().is_empty()
            && !matches!(name, "." | "..")
            && !name.contains(['/', '\\'])
            && !name.chars().any(char::is_control)
            && (!cfg!(windows) || !name.contains(':')),
        "文件夹名称无效：{name}"
    );
    let target = parent.join(name);
    fs::create_dir(&target).with_context(|| format!("创建远程目录失败：{}", target.display()))?;
    let created_path = SecurityPolicy::to_wire_path(&target);
    Ok(MkdirResp { created_path })
}

// --- ProbeRoot & Stat ---

pub fn probe_root(policy: &SecurityPolicy, req: &ProbeRootReq) -> Result<ProbeRootResp> {
    let resolved = policy.authorize_root(&req.path, false)?;
    let (existing_anc, missing_suffix, meta) = split_existing_ancestor(&resolved)?;
    let exists = missing_suffix.is_empty();
    let is_dir = exists && meta.is_dir();
    #[cfg(unix)]
    let ancestor_id = {
        use std::os::unix::fs::MetadataExt;
        Some((meta.dev(), meta.ino()))
    };
    #[cfg(not(unix))]
    let ancestor_id = None;
    let medium = crate::storage::probe_medium(existing_anc);
    let (_, free_bytes) = disk_space(existing_anc);
    let case_sensitive = detect_case_sensitive(existing_anc);
    Ok(ProbeRootResp {
        exists,
        is_dir,
        existing_ancestor: SecurityPolicy::to_wire_path(existing_anc),
        ancestor_id,
        missing_suffix,
        os: PeerOs::current(),
        medium,
        case_sensitive,
        mtime_granularity_ns: 1,
        free_bytes,
        read_only: policy.read_only,
    })
}

fn detect_case_sensitive(dir: &Path) -> bool {
    #[cfg(target_os = "linux")]
    {
        let Ok(st) = rustix::fs::statfs(dir) else {
            return true;
        };
        const MSDOS: i64 = 0x4d44;
        const EXFAT: i64 = 0x2011_bab0;
        const NTFS: i64 = 0x5346_544e;
        const NTFS3: i64 = 0x7366_746e;
        !matches!(st.f_type, MSDOS | EXFAT | NTFS | NTFS3)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = dir;
        false
    }
}

pub fn stat_path(policy: &SecurityPolicy, req: &StatPathReq) -> Result<StatPathResp> {
    let root = policy.authorize_root(&req.root_path, false)?;
    let full = policy.resolve_rel(&root, &req.rel_path, true)?;
    let meta = match fs::symlink_metadata(&full) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(StatPathResp {
                exists: false,
                is_dir: false,
                is_symlink: false,
                size: 0,
                mtime_sec: 0,
                mtime_nsec: 0,
                file_id: 0,
                link_target: None,
            });
        }
        Err(e) => return Err(e.into()),
    };
    let is_symlink = meta.file_type().is_symlink();
    let link_target = if is_symlink {
        fs::read_link(&full)
            .ok()
            .and_then(|p| p.to_str().map(str::to_owned))
    } else {
        None
    };
    let (mtime_sec, mtime_nsec) = meta
        .modified()
        .ok()
        .map(system_time_to_sec_nsec)
        .unwrap_or((0, 0));
    Ok(StatPathResp {
        exists: true,
        is_dir: meta.is_dir(),
        is_symlink,
        size: if meta.is_dir() { 0 } else { meta.len() },
        mtime_sec,
        mtime_nsec,
        file_id: meta_file_id(&meta),
        link_target,
    })
}

// --- High-Speed Parallel Tree Scanner (streams compact ScanDirBatch chunks) ---

pub fn scan_tree_streaming(
    policy: &SecurityPolicy,
    req: &ScanTreeReq,
    cancel: &AtomicBool,
    mut emit: impl FnMut(Vec<ScanDirBatch>) -> Result<()>,
) -> Result<()> {
    let root = policy.authorize_root(&req.root_path, true)?;
    ensure!(root.is_dir(), "扫描根路径不是目录：{}", root.display());

    // Bounded channel for pipelining parallel disk scanning with LZ4 network streaming
    let (tx, rx) = crossbeam_channel::bounded::<Result<ScanDirBatch>>(64);
    let next_id = AtomicU32::new(1);
    let link_mode = req.link_mode;
    let need_file_id = req.need_file_id;
    let data_canon = policy
        .data_dir
        .canonicalize()
        .unwrap_or_else(|_| policy.data_dir.clone());

    let filter = crate::engine::PeerFilter::new(&req.filters)?;

    let start_rel = req.sub_path.trim_matches('/').to_owned();
    let start_abs = if start_rel.is_empty() {
        root.clone()
    } else {
        policy.resolve_rel(&root, &start_rel, false)?
    };

    let medium = crate::storage::probe_medium(&root);
    let scan_threads = match medium {
        Medium::Hdd => 2,
        Medium::Ssd => 6,
        Medium::Nvme | Medium::Ram => 10,
        _ => 4,
    };
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(scan_threads)
        .thread_name(|i| format!("peer-scan-{i}"))
        .build()?;

    let scan_error: Arc<Mutex<Option<anyhow::Error>>> = Arc::new(Mutex::new(None));
    let scan_error_bg = scan_error.clone();
    std::thread::scope(|outer| {
        let tx_walk = tx.clone();
        outer.spawn(move || {
            let res = pool.install(|| {
                rayon::scope(|s| {
                    walk_dir_task(
                        s,
                        0,
                        0,
                        start_abs,
                        start_rel,
                        &next_id,
                        link_mode,
                        need_file_id,
                        req.non_recursive,
                        &data_canon,
                        filter,
                        policy,
                        &root,
                        cancel,
                        &tx_walk,
                    );
                });
                Ok::<(), anyhow::Error>(())
            });
            if let Err(e) = res {
                *scan_error_bg.lock_ok() = Some(e);
            }
            drop(tx_walk);
        });
        drop(tx);

        // Batch directory records into ~128 KiB / 2048-entry chunks for LZ4 streaming
        let mut batch = Vec::with_capacity(64);
        let mut entry_count = 0usize;
        let mut emit_err: Option<anyhow::Error> = None;

        for msg in rx {
            if cancel.load(Relaxed) {
                emit_err = Some(anyhow::anyhow!("操作已取消"));
                break;
            }
            match msg {
                Ok(dir_batch) => {
                    entry_count += dir_batch.entries.len().max(1);
                    batch.push(dir_batch);
                    if entry_count >= 2048 || batch.len() >= 128 {
                        if let Err(e) = emit(std::mem::take(&mut batch)) {
                            cancel.store(true, Relaxed);
                            emit_err = Some(e);
                            break;
                        }
                        entry_count = 0;
                    }
                }
                Err(e) => {
                    cancel.store(true, Relaxed);
                    emit_err = Some(e);
                    break;
                }
            }
        }

        if emit_err.is_none()
            && !batch.is_empty()
            && let Err(e) = emit(batch)
        {
            emit_err = Some(e);
        }

        if let Some(e) = emit_err {
            *scan_error.lock_ok() = Some(e);
        }
    });

    if let Some(e) = scan_error.lock_ok().take() {
        return Err(e);
    }
    ensure!(!cancel.load(Relaxed), "操作已取消");
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn walk_dir_task<'scope>(
    scope: &rayon::Scope<'scope>,
    dir_id: u32,
    parent_dir_id: u32,
    abs_dir: PathBuf,
    rel_path: String,
    next_id: &'scope AtomicU32,
    link_mode: LinkMode,
    need_file_id: bool,
    non_recursive: bool,
    data_canon: &'scope Path,
    mut filter: crate::engine::PeerFilter,
    policy: &'scope SecurityPolicy,
    root: &'scope Path,
    cancel: &'scope AtomicBool,
    tx: &'scope crossbeam_channel::Sender<Result<ScanDirBatch>>,
) {
    if cancel.load(Relaxed) {
        return;
    }
    if path_starts_with_os(&abs_dir, data_canon) {
        return;
    }

    let mut rd = match fs::read_dir(&abs_dir) {
        Ok(rd) => rd,
        Err(e) => {
            // Emit a directory-level error entry instead of crashing the whole tree
            let _ = tx.send(Ok(ScanDirBatch {
                dir_id,
                parent_dir_id,
                rel_path,
                rules: Vec::new(),
                entries: vec![ScanEntry {
                    name: String::new(),
                    flags: SCAN_FLAG_SCAN_ERROR,
                    size: 0,
                    mtime_sec: 0,
                    mtime_nsec: 0,
                    file_id: 0,
                    link_target: None,
                    reason: Some(format!("无法读取目录：{e}")),
                }],
            }));
            return;
        }
    };

    let mut entries = Vec::new();
    let mut rules = Vec::new();
    let mut subdirs: Vec<(u32, PathBuf, String)> = Vec::new();

    // Keep wide directories bounded. Never drop a failed readdir or an
    // unrepresentable name: a partial mirror source could authorize deletions.
    // The directory itself was already checked. Only its immediate
    // children can now match the protected configuration directory.
    #[cfg(target_os = "linux")]
    let data_name = (data_canon.parent() == Some(abs_dir.as_path()))
        .then(|| data_canon.file_name())
        .flatten();
    let mut window = Vec::new();
    let mut meta_list = Vec::new();
    loop {
        if cancel.load(Relaxed) {
            return;
        }
        for entry in rd.by_ref().take(1024) {
            match entry {
                Ok(entry) => window.push(entry),
                Err(e) => {
                    let _ = tx.send(Err(anyhow::Error::new(e)
                        .context(format!("无法完整读取远程目录：{}", abs_dir.display()))));
                    return;
                }
            }
        }
        if window.is_empty() {
            break;
        }
        let stat = |e: &fs::DirEntry| {
            #[cfg(unix)]
            {
                e.metadata()
            }
            #[cfg(not(unix))]
            {
                fs::symlink_metadata(e.path())
            }
        };
        if window.len() > 512 {
            window.par_iter().map(stat).collect_into_vec(&mut meta_list);
        } else {
            meta_list.extend(window.iter().map(stat));
        }
        for (entry, meta_res) in window.drain(..).zip(meta_list.drain(..)) {
            if cancel.load(Relaxed) {
                return;
            }
            let Ok(name) = entry.file_name().into_string() else {
                let _ = tx.send(Err(anyhow::anyhow!(
                    "远程文件名无法用 UTF-8 表示：{}",
                    entry.path().display()
                )));
                return;
            };
            if name.eq_ignore_ascii_case(".shadowfilesync-lock.sfs_tmp")
                || name.eq_ignore_ascii_case(".shadowfilesync-peer.lock")
                || name.eq_ignore_ascii_case("sync.ffs_lock")
            {
                continue;
            }
            #[cfg(target_os = "linux")]
            let protected = data_name.is_some_and(|n| n == name.as_str());
            #[cfg(not(target_os = "linux"))]
            let protected = path_starts_with_os(&entry.path(), data_canon);
            if protected {
                // Protect a matching entry on the opposite side too.
                entries.push(ScanEntry {
                    name,
                    flags: SCAN_FLAG_SPECIAL,
                    size: 0,
                    mtime_sec: 0,
                    mtime_nsec: 0,
                    file_id: 0,
                    link_target: None,
                    reason: None,
                });
                continue;
            }
            match meta_res {
                Err(e) => {
                    entries.push(ScanEntry {
                        name,
                        flags: SCAN_FLAG_SCAN_ERROR,
                        size: 0,
                        mtime_sec: 0,
                        mtime_nsec: 0,
                        file_id: 0,
                        link_target: None,
                        reason: Some(format!("读取文件属性失败：{e}")),
                    });
                }
                Ok(meta) => {
                    let ft = meta.file_type();
                    let Ok(modified) = meta.modified() else {
                        let _ = tx.send(Err(anyhow::anyhow!(
                            "无法读取远程修改时间：{}",
                            entry.path().display()
                        )));
                        return;
                    };
                    let (mtime_sec, mtime_nsec) = system_time_to_sec_nsec(modified);

                    if ft.is_symlink() {
                        #[cfg(windows)]
                        let mut flags = SCAN_FLAG_SYMLINK;
                        #[cfg(not(windows))]
                        let flags = SCAN_FLAG_SYMLINK;
                        let link_target = if link_mode == LinkMode::Direct {
                            fs::read_link(entry.path())
                                .ok()
                                .and_then(|t| t.to_str().map(str::to_owned))
                        } else {
                            None
                        };
                        #[cfg(windows)]
                        {
                            use std::os::windows::fs::FileTypeExt;
                            if ft.is_symlink_dir() {
                                flags |= SCAN_FLAG_SYMLINK_DIR;
                            }
                        }
                        entries.push(ScanEntry {
                            name,
                            flags,
                            size: 0,
                            mtime_sec,
                            mtime_nsec,
                            file_id: 0,
                            link_target,
                            reason: None,
                        });
                    } else if ft.is_dir() {
                        if !non_recursive && !name.eq_ignore_ascii_case(".shadowfilesync") {
                            let child_id = next_id.fetch_add(1, Relaxed);
                            let child_rel = if rel_path.is_empty() {
                                name.clone()
                            } else {
                                format!("{rel_path}/{name}")
                            };
                            subdirs.push((child_id, entry.path(), child_rel));
                        }
                        entries.push(ScanEntry {
                            name,
                            flags: SCAN_FLAG_DIR,
                            size: 0,
                            mtime_sec,
                            mtime_nsec,
                            file_id: if need_file_id { meta_file_id(&meta) } else { 0 },
                            link_target: None,
                            reason: None,
                        });
                    } else if ft.is_file() {
                        if !non_recursive && let Some(limit) = filter.read_limit(&name, meta.len())
                        {
                            // Only read regular files through the same authorized path as a
                            // normal download. An unreadable file is handled by the scanner
                            // if the directory is actually visited on the controller.
                            let read = || -> Result<Vec<u8>> {
                                let rel = if rel_path.is_empty() {
                                    name.to_owned()
                                } else {
                                    format!("{rel_path}/{name}")
                                };
                                let path = policy.resolve_rel_nonempty(root, &rel, false)?;
                                let (mut f, opened) = open_read_with_meta(&path)?;
                                let expected = FileExpectation {
                                    size: meta.len(),
                                    mtime_sec,
                                    mtime_nsec,
                                    file_id: meta_file_id(&meta),
                                    hash: None,
                                };
                                expected.check_metadata(&opened)?;
                                let mut bytes = vec![0; limit];
                                f.read_exact(&mut bytes)?;
                                expected.check_metadata(&fs::symlink_metadata(path)?)?;
                                Ok(bytes)
                            };
                            if let Ok(bytes) = read() {
                                filter.add(Path::new(&rel_path), &name, &bytes);
                                rules.push((name.to_owned(), Sha256::digest(&bytes).into()));
                            }
                        }
                        entries.push(ScanEntry {
                            name,
                            flags: 0,
                            size: meta.len(),
                            mtime_sec,
                            mtime_nsec,
                            file_id: if need_file_id { meta_file_id(&meta) } else { 0 },
                            link_target: None,
                            reason: None,
                        });
                    } else {
                        entries.push(ScanEntry {
                            name,
                            flags: SCAN_FLAG_SPECIAL,
                            size: 0,
                            mtime_sec,
                            mtime_nsec,
                            file_id: 0,
                            link_target: None,
                            reason: None,
                        });
                    }
                }
            }
            // Flush wide directories in 2,048-entry chunks for EVERY entry kind (including symlinks
            // and stat errors) so a single huge directory never exceeds the 32 MiB uncompressed frame cap.
            if entries.len() >= 2048
                && tx
                    .send(Ok(ScanDirBatch {
                        dir_id,
                        parent_dir_id,
                        rel_path: rel_path.clone(),
                        rules: Vec::new(),
                        entries: std::mem::take(&mut entries),
                    }))
                    .is_err()
            {
                return;
            }
        }
    }
    if tx
        .send(Ok(ScanDirBatch {
            dir_id,
            parent_dir_id,
            rel_path,
            entries,
            rules,
        }))
        .is_err()
    {
        return;
    }

    for (child_id, child_abs, child_rel) in subdirs {
        if filter.prune(Path::new(&child_rel)) {
            continue;
        }
        let filter = filter.clone();
        if cancel.load(Relaxed) {
            return;
        }
        scope.spawn(move |s| {
            walk_dir_task(
                s,
                child_id,
                dir_id,
                child_abs,
                child_rel,
                next_id,
                link_mode,
                need_file_id,
                non_recursive,
                data_canon,
                filter,
                policy,
                root,
                cancel,
                tx,
            );
        });
    }
}

// --- Parallel Remote Batch Hashing (for Compare::Content without transferring file bytes) ---

pub fn compute_batch_hashes(
    policy: &SecurityPolicy,
    req: &BatchHashReq,
    cancel: &AtomicBool,
    mut emit: impl FnMut(Vec<HashResultItem>) -> Result<()>,
) -> Result<()> {
    let root = policy.authorize_root(&req.root_path, true)?;
    let medium = crate::storage::probe_medium(&root);
    let threads = match medium {
        Medium::Hdd => 2,
        Medium::Ssd => 6,
        Medium::Nvme | Medium::Ram => 8,
        _ => 4,
    };
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .thread_name(|i| format!("peer-hash-{i}"))
        .build()?;

    let (tx, rx) = crossbeam_channel::bounded::<HashResultItem>(256);
    let dual = req.dual_hash;
    let op_cancel = AtomicBool::new(false);

    std::thread::scope(|outer| -> Result<()> {
        let tx_work = tx.clone();
        let op_cancel_ref = &op_cancel;
        outer.spawn(move || {
            pool.install(|| {
                req.items.par_iter().for_each(|item| {
                    if cancel.load(Relaxed) || op_cancel_ref.load(Relaxed) {
                        return;
                    }
                    let res = hash_one_file(policy, &root, item, dual, cancel);
                    if tx_work.send(res).is_err() {
                        op_cancel_ref.store(true, Relaxed);
                    }
                });
            });
            drop(tx_work);
        });
        drop(tx);

        let mut chunk = Vec::with_capacity(128);
        for item in rx {
            if cancel.load(Relaxed) {
                op_cancel.store(true, Relaxed);
                bail!("操作已取消");
            }
            chunk.push(item);
            if chunk.len() >= 128
                && let Err(e) = emit(std::mem::take(&mut chunk))
            {
                op_cancel.store(true, Relaxed);
                return Err(e);
            }
        }
        if !chunk.is_empty() {
            emit(chunk)?;
        }
        Ok(())
    })
}

fn hash_one_file(
    policy: &SecurityPolicy,
    root: &Path,
    item: &HashItemReq,
    dual_hash: bool,
    cancel: &AtomicBool,
) -> HashResultItem {
    let work = || -> Result<([u8; 16], Option<[u8; 32]>)> {
        let full = policy.resolve_rel_nonempty(root, &item.rel_path, false)?;
        let (mut f, meta) = open_read_with_meta(&full)?;
        let expected = FileExpectation {
            file_id: item.expected_file_id,
            size: item.expected_size,
            mtime_sec: item.expected_mtime_sec,
            mtime_nsec: item.expected_mtime_nsec,
            hash: None,
        };
        expected.check_metadata(&meta)?;
        let result = peer_hash(&mut f, item.expected_size, dual_hash, |_| {
            ensure!(!cancel.load(Relaxed), "操作已取消");
            Ok(())
        })?;
        expected.check_metadata(&f.metadata()?)?;
        expected.check_metadata(&fs::symlink_metadata(&full)?)?;
        Ok(result)
    };
    match work() {
        Ok((xxh3_128, sha256)) => HashResultItem {
            item_id: item.item_id,
            ok: true,
            xxh3_128,
            sha256,
            error: String::new(),
        },
        Err(e) => HashResultItem {
            item_id: item.item_id,
            ok: false,
            xxh3_128: [0; 16],
            sha256: None,
            error: format!("{e:#}"),
        },
    }
}

/// Resolve both database spellings together, refusing ambiguous or unsafe
/// entries. A digest-only check never sends the history database back.
pub fn read_record(
    policy: &SecurityPolicy,
    req: &ReadRecordReq,
    cancel: &AtomicBool,
) -> Result<Vec<u8>> {
    let root = policy.authorize_root(&req.root_path, false)?;
    let mut chosen = None;
    for (index, rel) in req.paths().iter().enumerate() {
        let path = policy.resolve_rel_nonempty(&root, rel, false)?;
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if req.catalog {
                    let parent = path.parent().context("保留记录缺少父目录")?;
                    if parent.try_exists()? {
                        for entry in fs::read_dir(parent)? {
                            ensure!(
                                !entry?.file_name().eq_ignore_ascii_case("retention-v1.json"),
                                "无法读取远程保留记录"
                            );
                        }
                    }
                }
                continue;
            }
            Err(e) => return Err(e.into()),
        };
        ensure!(
            chosen.is_none() && meta.is_file() && meta.len() <= req.limit(),
            "远程历史重复、类型错误或过大"
        );
        chosen = Some((index, path, meta));
    }
    let Some((index, path, meta)) = chosen else {
        return Ok(Vec::new());
    };
    let (mtime_sec, mtime_nsec) = system_time_to_sec_nsec(meta.modified()?);
    let expected = FileExpectation {
        size: meta.len(),
        mtime_sec,
        mtime_nsec,
        file_id: meta_file_id(&meta),
        hash: None,
    };
    let (mut f, opened) = open_read_with_meta(&path)?;
    expected.check_metadata(&opened)?;
    let mut result = BinWriter::with_capacity(64);
    result.put_u8(index as u8);
    result.put_varu64(meta.len());
    let mut hash = XxHash3_128::new();
    let mut buf = vec![0; meta.len().clamp(1, 256 * 1024) as usize];
    let mut remaining = meta.len();
    let inline = req.capture && remaining <= INLINE_RECORD;
    while remaining > 0 {
        ensure!(!cancel.load(Relaxed), "会话已取消");
        let n = remaining.min(buf.len() as u64) as usize;
        f.read_exact(&mut buf[..n])?;
        hash.write(&buf[..n]);
        if inline {
            result.put_bytes(&buf[..n]);
        }
        remaining -= n as u64;
    }
    expected.check_metadata(&f.metadata()?)?;
    expected.check_metadata(&fs::symlink_metadata(path)?)?;
    result.put_fixed(&hash.finish_128().to_le_bytes());
    Ok(result.into_inner())
}

// --- Batch Preflight Validation, Mkdir, Move, Delete, Flush ---

impl FileExpectation {
    pub fn check_metadata(&self, meta: &Metadata) -> Result<()> {
        ensure!(
            meta.is_file()
                && meta.len() == self.size
                && system_time_to_sec_nsec(meta.modified()?) == (self.mtime_sec, self.mtime_nsec)
                && (self.file_id == 0 || self.file_id == meta_file_id(meta)),
            "文件类型、大小、修改时间或标识已改变，请重新比较"
        );
        Ok(())
    }

    pub fn check_digest(&self, digest: [u8; 16]) -> Result<()> {
        ensure!(
            self.hash.is_none_or(|h| digest == h),
            "文件内容已改变，请重新比较"
        );
        Ok(())
    }

    pub fn check_path(&self, path: &Path) -> Result<()> {
        self.check_for_archive(path, false).map(|_| ())
    }

    // Reuse the precondition read for retention. Never register the preview's
    // hash as a receipt without checking the file that is about to move.
    fn check_for_archive(&self, path: &Path, retain: bool) -> Result<Option<[u8; 16]>> {
        self.check_metadata(&fs::symlink_metadata(path)?)?;
        if retain || self.hash.is_some() {
            let (mut f, opened) = open_read_with_meta(path)?;
            self.check_metadata(&opened)?;
            let (digest, _) = peer_hash(&mut f, self.size, false, |_| Ok(()))?;
            self.check_digest(digest)?;
            self.check_metadata(&fs::symlink_metadata(path)?)?;
            return Ok(retain.then_some(digest));
        }
        Ok(None)
    }
}

/// Verify the original spelling and absence of aliases on the filesystem
/// itself. Send only an acknowledgment instead of listing every sibling.
pub fn check_names(policy: &SecurityPolicy, bytes: &[u8], cancel: &AtomicBool) -> Result<()> {
    let mut r = BinReader::new(bytes);
    let root = policy.authorize_root(&r.get_str()?, true)?;
    while r.remaining() > 0 {
        ensure!(!cancel.load(Relaxed), "操作已取消");
        let parent = policy.resolve_rel(&root, &r.get_str()?, false)?;
        let count = r.get_varu64()?;
        ensure!(count <= 100_000, "名称检查条目过多");
        let mut wanted = HashMap::new();
        for _ in 0..count {
            let exists = r.get_u8()? != 0;
            let name = std::str::from_utf8(r.get_bytes()?)?;
            let old = wanted.insert(crate::engine::canonical_name(name), (name, exists, false));
            ensure!(
                old.is_none_or(|(other, present, _)| other == name && present == exists),
                "待同步名称冲突：{name}"
            );
        }
        verify_siblings(&root, &parent, wanted, cancel)?;
    }
    Ok(())
}

/// Use the paths already in the compact request. The controller only
/// requests this for ordinary items with no extra move destination.
pub fn check_validation_names(
    policy: &SecurityPolicy,
    req: &BatchValidateReq,
    cancel: &AtomicBool,
) -> Result<()> {
    let root = policy.authorize_root(&req.root_path, true)?;
    let mut by_dir = HashMap::new();
    for item in &req.items {
        let (parent, name) = item
            .rel_path
            .rsplit_once('/')
            .unwrap_or(("", item.rel_path.as_str()));
        let wanted = by_dir.entry(parent).or_insert_with(HashMap::new);
        let old = wanted.insert(
            crate::engine::canonical_name(name),
            (name, item.expect_exists, false),
        );
        ensure!(
            old.is_none_or(|(other, present, _)| other == name && present == item.expect_exists),
            "待同步名称冲突：{name}"
        );
    }
    for (path, wanted) in by_dir {
        ensure!(!cancel.load(Relaxed), "操作已取消");
        verify_siblings(
            &root,
            &policy.resolve_rel(&root, path, false)?,
            wanted,
            cancel,
        )?;
    }
    Ok(())
}

fn verify_siblings(
    root: &Path,
    parent: &Path,
    mut wanted: HashMap<String, (&str, bool, bool)>,
    cancel: &AtomicBool,
) -> Result<()> {
    match fs::read_dir(parent) {
        Ok(entries) => {
            for entry in entries {
                ensure!(!cancel.load(Relaxed), "操作已取消");
                let entry = entry?;
                let name = entry.file_name();
                let name = name.to_str().context("远程文件名不是有效 UTF-8")?;
                if let Some((original, exists, found)) =
                    wanted.get_mut(&crate::engine::canonical_name(name))
                {
                    let ty = entry.file_type()?;
                    ensure!(
                        *exists && !*found && *original == name && (ty.is_file() || ty.is_dir()),
                        "远程名称已改变或出现同名项目，请重新比较：{}",
                        entry.path().display()
                    );
                    *found = true;
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && parent != root => {}
        Err(e) => {
            return Err(e).with_context(|| format!("无法检查远程目录：{}", parent.display()));
        }
    }
    for (_, (name, exists, found)) in wanted {
        ensure!(
            exists == found,
            "远程名称已改变，请重新比较：{}",
            parent.join(name).display()
        );
    }
    Ok(())
}

pub fn batch_validate(
    policy: &SecurityPolicy,
    req: &BatchValidateReq,
) -> Result<BatchValidateResp> {
    let root = policy.authorize_root(&req.root_path, true)?;
    let mismatches: Vec<ValidateMismatch> = req
        .items
        .par_iter()
        .filter_map(|item| {
            let full = match policy.resolve_rel(&root, &item.rel_path, true) {
                Ok(p) => p,
                Err(e) => {
                    return Some(ValidateMismatch {
                        op_id: item.op_id,
                        reason: format!("{e:#}"),
                    });
                }
            };
            if let Some(hash) = item.expected_hash {
                let file = FileExpectation {
                    size: item.expect_size,
                    mtime_sec: item.expect_mtime_sec,
                    mtime_nsec: item.expect_mtime_nsec,
                    file_id: item.expected_file_id,
                    hash: Some(hash),
                };
                return file.check_path(&full).err().map(|e| ValidateMismatch {
                    op_id: item.op_id,
                    reason: format!("远程文件已改变或无法读取，请重新比较：{e:#}"),
                });
            }
            match fs::symlink_metadata(&full) {
                Ok(m) => {
                    if !item.expect_exists {
                        return Some(ValidateMismatch {
                            op_id: item.op_id,
                            reason: "远程目标已出现，请重新比较".into(),
                        });
                    }
                    if m.is_dir() != item.expect_dir
                        || m.file_type().is_symlink() != item.expect_symlink
                    {
                        return Some(ValidateMismatch {
                            op_id: item.op_id,
                            reason: "远程路径类型已改变，请重新比较".into(),
                        });
                    }
                    if item.expect_dir
                        && item.expected_file_id != 0
                        && item.expected_file_id != meta_file_id(&m)
                    {
                        return Some(ValidateMismatch {
                            op_id: item.op_id,
                            reason: "远程目录已被替换，请重新比较".into(),
                        });
                    }
                    if !item.expect_dir {
                        if (!item.expect_symlink && !m.is_file())
                            || m.len() != item.expect_size
                            || (item.expected_file_id != 0
                                && item.expected_file_id != meta_file_id(&m))
                        {
                            return Some(ValidateMismatch {
                                op_id: item.op_id,
                                reason: "远程文件大小已改变，请重新比较".into(),
                            });
                        }
                        let Ok(mt) = m.modified() else {
                            return Some(ValidateMismatch {
                                op_id: item.op_id,
                                reason: "无法读取远程修改时间".into(),
                            });
                        };
                        {
                            let (sec, nsec) = system_time_to_sec_nsec(mt);
                            let time_ok = if item.seconds_only {
                                sec == item.expect_mtime_sec
                            } else {
                                sec == item.expect_mtime_sec && nsec == item.expect_mtime_nsec
                            };
                            if !time_ok {
                                return Some(ValidateMismatch {
                                    op_id: item.op_id,
                                    reason: "远程文件修改时间已改变，请重新比较".into(),
                                });
                            }
                        }
                    }
                    None
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    if item.expect_exists {
                        Some(ValidateMismatch {
                            op_id: item.op_id,
                            reason: "远程文件或目录已消失，请重新比较".into(),
                        })
                    } else {
                        None
                    }
                }
                Err(e) => Some(ValidateMismatch {
                    op_id: item.op_id,
                    reason: format!("校验远程文件失败：{e}"),
                }),
            }
        })
        .collect();
    Ok(BatchValidateResp { mismatches })
}

pub fn batch_mkdir(policy: &SecurityPolicy, req: &BatchMkdirReq) -> Result<Vec<BatchOpOutcome>> {
    policy.require_writable()?;
    let root = policy.authorize_root(&req.root_path, req.require_absent)?;
    if !req.require_absent && !root.exists() {
        fs::create_dir_all(&root)?;
    }
    let mut out = Vec::with_capacity(req.rel_dirs.len());
    let mut stopped = false;
    for (op_id, rel) in &req.rel_dirs {
        let res = (|| -> Result<()> {
            ensure!(!stopped, "前一个目录创建失败，已停止本批操作");
            let full = policy.resolve_rel_nonempty(&root, rel, false)?;
            if req.require_absent {
                // Only implicit parents may be reused. Do not adopt a leaf
                // that appeared after preflight or follow a replaced leaf.
                match fs::create_dir(&full) {
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        fs::create_dir_all(full.parent().context("目标缺少父目录")?)?;
                        fs::create_dir(&full)?;
                    }
                    result => result?,
                }
            } else if let Ok(m) = fs::symlink_metadata(&full) {
                ensure!(
                    m.is_dir() && !m.file_type().is_symlink(),
                    "目标已存在且不是目录：{}",
                    full.display()
                );
            } else {
                fs::create_dir_all(&full)?;
            }
            Ok(())
        })();
        stopped |= res.is_err();
        out.push(match res {
            Ok(()) => BatchOpOutcome {
                archive: None,
                op_id: *op_id,
                ok: true,
                skipped: false,
                error: String::new(),
                published_mtime_sec: 0,
                published_mtime_nsec: 0,
                published_file_id: 0,
            },
            Err(e) => BatchOpOutcome {
                archive: None,
                op_id: *op_id,
                ok: false,
                skipped: false,
                error: format!("{e:#}"),
                published_mtime_sec: 0,
                published_mtime_nsec: 0,
                published_file_id: 0,
            },
        });
    }
    Ok(out)
}

pub fn batch_move(policy: &SecurityPolicy, req: &BatchMoveReq) -> Result<Vec<BatchOpOutcome>> {
    policy.require_writable()?;
    let root = policy.authorize_root(&req.root_path, true)?;
    let mut out = Vec::with_capacity(req.items.len());
    for item in &req.items {
        let res = (|| -> Result<(i64, u32, u64)> {
            let src = policy.resolve_rel_nonempty(&root, &item.from_rel, true)?;
            let dst = policy.resolve_rel_nonempty(&root, &item.to_rel, true)?;
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent)?;
            }
            if let Some(expected) = &item.expected {
                expected.check_path(&src)?;
            } else if item.is_dir {
                let meta = fs::symlink_metadata(&src)?;
                ensure!(
                    meta.is_dir() && !meta.file_type().is_symlink(),
                    "待移动目录类型已改变"
                );
            }
            // Reject overwriting an unrelated existing destination unless case-only spelling rename
            // of the exact same filesystem object.
            let same_icase = item.from_rel.to_lowercase() == item.to_rel.to_lowercase();
            let dst_exists = fs::symlink_metadata(&dst).is_ok();
            if dst_exists && !(same_icase && is_same_fs_object(&src, &dst)) {
                bail!("移动目标已存在：{}", item.to_rel);
            }
            if same_icase && dst_exists && src != dst {
                // Case-only rename on a case-insensitive filesystem (Windows/macOS/FAT32):
                // hop via a unique sibling temp name so on-disk casing always updates reliably.
                let parent = dst.parent().context("目标缺少父目录")?;
                // Two different hard links may also have the same identity.
                for entry in fs::read_dir(parent)? {
                    ensure!(
                        Some(entry?.file_name().as_os_str()) != dst.file_name(),
                        "移动目标已存在"
                    );
                }
                let hop_dir = tempfile::Builder::new()
                    .prefix(".shadow-")
                    .suffix(".sfs_tmp")
                    .tempdir_in(parent)?
                    .keep();
                let hop = hop_dir.join("original");
                let moved = crate::engine::rename_noreplace(&src, &hop);
                if moved.is_ok()
                    && let Err(e) = crate::engine::rename_noreplace(&hop, &dst)
                {
                    crate::engine::rename_noreplace(&hop, &src)
                        .with_context(|| format!("更名失败，请从 {} 恢复原文件", hop.display()))?;
                    let _ = fs::remove_dir(&hop_dir);
                    return Err(e.into());
                }
                let _ = fs::remove_dir(&hop_dir);
                moved?;
            } else {
                crate::engine::rename_noreplace(&src, &dst)?;
            }
            let meta = fs::symlink_metadata(&dst)?;
            let (sec, nsec) = meta
                .modified()
                .ok()
                .map(system_time_to_sec_nsec)
                .unwrap_or((0, 0));
            Ok((sec, nsec, meta_file_id(&meta)))
        })();
        out.push(match res {
            Ok((sec, nsec, fid)) => BatchOpOutcome {
                archive: None,
                op_id: item.op_id,
                ok: true,
                skipped: false,
                error: String::new(),
                published_mtime_sec: sec,
                published_mtime_nsec: nsec,
                published_file_id: fid,
            },
            Err(e) => BatchOpOutcome {
                archive: None,
                op_id: item.op_id,
                ok: false,
                skipped: false,
                error: format!("{e:#}"),
                published_mtime_sec: 0,
                published_mtime_nsec: 0,
                published_file_id: 0,
            },
        });
    }
    Ok(out)
}

fn validate_timestamp_tag(tag: &str) -> Result<&str> {
    let t = tag.trim();
    ensure!(
        !t.is_empty()
            && t.len() <= 64
            && !matches!(t, "." | "..")
            && !t.contains(['/', '\\', ':'])
            && !t.chars().any(char::is_control),
        "版本时间戳标签无效：{tag}"
    );
    Ok(t)
}

/// Remove, trash, or version-archive `target`. Returns `Ok(true)` if removed/archived,
/// `Ok(false)` if a directory was non-empty and intentionally skipped.
#[allow(clippy::too_many_arguments)]
pub fn archive_or_trash_file(
    policy: &SecurityPolicy,
    root: &Path,
    target: &Path,
    rel_path: &str,
    deletion: Deletion,
    version_folder: &str,
    version_style: Style,
    timestamp_tag: &str,
) -> Result<bool> {
    match deletion {
        Deletion::Permanent => {
            let meta = fs::symlink_metadata(target)?;
            if meta.is_dir() && !meta.file_type().is_symlink() {
                match fs::remove_dir(target) {
                    Ok(()) => Ok(true),
                    Err(e) if e.kind() == std::io::ErrorKind::DirectoryNotEmpty => Ok(false),
                    Err(e) => Err(e.into()),
                }
            } else {
                clear_readonly_windows(target);
                fs::remove_file(target)?;
                Ok(true)
            }
        }
        Deletion::Recycle => {
            let meta = fs::symlink_metadata(target)?;
            if meta.is_dir() && !meta.file_type().is_symlink() {
                match fs::remove_dir(target) {
                    Ok(()) => Ok(true),
                    Err(e) if e.kind() == std::io::ErrorKind::DirectoryNotEmpty => Ok(false),
                    Err(e) => Err(e.into()),
                }
            } else {
                crate::engine::recycle::file(target)
                    .with_context(|| format!("移至远程回收站失败：{}", target.display()))?;
                Ok(true)
            }
        }
        Deletion::Versions => {
            let meta = fs::symlink_metadata(target)?;
            if meta.is_dir() && !meta.file_type().is_symlink() {
                match fs::remove_dir(target) {
                    Ok(()) => return Ok(true),
                    Err(e) if e.kind() == std::io::ErrorKind::DirectoryNotEmpty => {
                        return Ok(false);
                    }
                    Err(e) => return Err(e.into()),
                }
            }
            let vault_base = if version_folder.trim().is_empty() {
                root.join(".shadowfilesync").join("versions")
            } else {
                policy.authorize_root(version_folder, false)?
            };
            // Ensure rel_path itself is clean and non-empty
            let _ = policy.resolve_rel_nonempty(root, rel_path, true)?;
            let dest_rel = match version_style {
                Style::Replace => rel_path.to_owned(),
                Style::Folder => {
                    let tag = validate_timestamp_tag(timestamp_tag)?;
                    format!("{tag}/{rel_path}")
                }
                Style::File => {
                    let tag = validate_timestamp_tag(timestamp_tag)?;
                    let (par, leaf) = match rel_path.rsplit_once('/') {
                        Some((p, f)) => (Some(p), f),
                        None => (None, rel_path),
                    };
                    let new_name = match leaf.rsplit_once('.') {
                        Some((stem, ext)) if !stem.is_empty() => format!("{stem} {tag}.{ext}"),
                        _ => format!("{leaf} {tag}"),
                    };
                    match par {
                        Some(p) => format!("{p}/{new_name}"),
                        None => new_name,
                    }
                }
            };
            let dest = policy.resolve_rel_nonempty(&vault_base, &dest_rel, false)?;
            if let Some(par) = dest.parent() {
                fs::create_dir_all(par)?;
            }
            // Avoid silently clobbering an existing version created in the same second.
            let dest = if fs::symlink_metadata(&dest).is_ok() && version_style != Style::Replace {
                let par = dest.parent().context("版本目标缺少父目录")?;
                let stem = dest.file_stem().and_then(|s| s.to_str()).unwrap_or("ver");
                let ext = dest.extension().and_then(|s| s.to_str());
                let mut chosen = None;
                for n in 2..=999u32 {
                    let name = match ext {
                        Some(e) => format!("{stem} ({n}).{e}"),
                        None => format!("{stem} ({n})"),
                    };
                    let cand = par.join(name);
                    if fs::symlink_metadata(&cand).is_err() {
                        chosen = Some(cand);
                        break;
                    }
                }
                chosen.context("同一秒内历史版本重名次数过多")?
            } else {
                dest
            };
            // Never unlink the original on a failed archive move (including
            // cross-volume moves). The engine handles external vault copies.
            if version_style == Style::Replace {
                fs::rename(target, &dest)?;
            } else {
                crate::engine::rename_noreplace(target, &dest)?;
            }
            Ok(true)
        }
    }
}

// Called on the destination machine. A single data-lane receipt covers both
// the old version and publication. Keep rollback local even after disconnect.
#[derive(Default)]
pub struct ArchiveOutcome {
    pub receipt: Option<ArchiveReceipt>,
    pub warning: String,
}

// The backup must remain accessible if another writer wins the destination
// between the move and the publication. Never delete it during unwinding.
fn move_and_commit(
    target: &Path,
    backup: &Path,
    commit: impl FnOnce(&Path) -> Result<()>,
) -> Result<()> {
    crate::engine::rename_noreplace(target, backup)?;
    if let Err(error) = commit(target) {
        crate::engine::rename_noreplace(backup, target)
            .with_context(|| format!("提交失败，原件保存在 {}：{error:#}", backup.display()))?;
        return Err(error);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn archive_and_commit(
    policy: &SecurityPolicy,
    root: &Path,
    rel: &str,
    expected: &FileExpectation,
    style: Style,
    tag: &str,
    retain: bool,
    cancel: &AtomicBool,
    commit: impl FnOnce(&Path) -> Result<()>,
) -> Result<ArchiveOutcome> {
    use crate::engine::{rename_noreplace, versions};
    let target = policy.resolve_rel_nonempty(root, rel, false)?;
    let path = Path::new(rel);
    let date =
        chrono::NaiveDateTime::parse_from_str(validate_timestamp_tag(tag)?, "%Y-%m-%d %H%M%S")?;
    let mut offset = 0u16;
    let backup = loop {
        let time = date
            .checked_add_signed(chrono::Duration::seconds(offset.into()))
            .context("版本时间无效")?
            .format("%Y-%m-%d %H%M%S")
            .to_string();
        let mut candidate = versions::remote_archive(path, style, &time)?;
        if style == Style::Replace {
            // A file in the old layout may have become a directory or vice versa.
            let mut prefix = PathBuf::new();
            for part in candidate.components() {
                prefix.push(part);
                let wire = prefix.to_string_lossy().replace('\\', "/");
                let part = policy.resolve_rel_nonempty(root, &wire, false)?;
                match fs::symlink_metadata(part) {
                    Ok(meta) if meta.is_dir() == (prefix == candidate) => {
                        candidate = Path::new(".shadowfilesync/versions/.shadowfilesync")
                            .join(versions::replace_path(path, true));
                        break;
                    }
                    Ok(_) => (),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
                    Err(e) => return Err(e.into()),
                }
            }
        }
        let dest = policy.resolve_rel_nonempty(
            root,
            &candidate.to_string_lossy().replace('\\', "/"),
            false,
        )?;
        if style == Style::Replace || !dest.try_exists()? {
            break dest;
        }
        offset += 1;
        ensure!(offset < 3600, "找不到可用的远程版本名称");
    };
    let parent = backup.parent().context("无效的存档路径")?;
    fs::create_dir_all(parent)?;
    let digest = expected.check_for_archive(&target, retain && style != Style::Replace)?;
    ensure!(!cancel.load(Relaxed), "操作已取消");
    // Park a previous latest version without ever overwriting another file.
    // Keep the directory on rollback failure so the original stays accessible.
    let previous = if style == Style::Replace && backup.try_exists()? {
        ensure!(
            fs::symlink_metadata(&backup)?.is_file(),
            "版本位置不是普通文件"
        );
        let dir = tempfile::Builder::new()
            .prefix(".shadow-")
            .suffix(".sfs_tmp")
            .tempdir_in(parent)?;
        let old = dir.path().join("previous");
        rename_noreplace(&backup, &old)?;
        Some((dir.keep(), old))
    } else {
        None
    };
    let result = move_and_commit(&target, &backup, commit);
    let mut outcome = ArchiveOutcome {
        receipt: digest.map(|hash| ArchiveReceipt { offset, hash }),
        ..Default::default()
    };
    if let Some((dir, old)) = previous {
        if result.is_err() {
            rename_noreplace(&old, &backup)
                .with_context(|| format!("回滚失败，旧版本保存在 {}", old.display()))?;
        } else if let Err(e) = fs::remove_file(&old) {
            outcome.warning = format!("清理旧版本失败 {}：{e}", old.display());
        }
        let _ = fs::remove_dir(dir);
    }
    result?;
    Ok(outcome)
}

pub fn batch_delete(
    policy: &SecurityPolicy,
    req: &BatchDeleteReq,
    cancel: &AtomicBool,
) -> Result<Vec<BatchOpOutcome>> {
    policy.require_writable()?;
    let root = policy.authorize_root(&req.root_path, true)?;
    let mut out = Vec::with_capacity(req.items.len());
    let mut stopped = false;
    for item in &req.items {
        let mut archive = ArchiveOutcome::default();
        let res = (|| -> Result<bool> {
            ensure!(!stopped, "前一项删除失败，已停止本批操作");
            ensure!(!cancel.load(Relaxed), "会话已取消");
            let target = policy.resolve_rel_nonempty(&root, &item.rel_path, true)?;
            if item.is_dir {
                let meta = fs::symlink_metadata(&target)?;
                ensure!(
                    meta.is_dir() && !meta.file_type().is_symlink(),
                    "待删除目录类型已改变"
                );
                ensure!(
                    item.expected_file_id == 0 || item.expected_file_id == meta_file_id(&meta),
                    "待删除目录已被替换，请重新比较"
                );
                return match fs::remove_dir(target) {
                    Ok(()) => Ok(true),
                    Err(e) if e.kind() == std::io::ErrorKind::DirectoryNotEmpty => Ok(false),
                    Err(e) => Err(e.into()),
                };
            } else {
                let expected = FileExpectation {
                    size: item.expected_size,
                    mtime_sec: item.expected_mtime_sec,
                    mtime_nsec: item.expected_mtime_nsec,
                    file_id: item.expected_file_id,
                    hash: item.expected_hash,
                };
                if req.deletion == Deletion::Versions && req.version_folder.is_empty() {
                    archive = archive_and_commit(
                        policy,
                        &root,
                        &item.rel_path,
                        &expected,
                        req.version_style,
                        &req.timestamp_tag,
                        req.retain,
                        cancel,
                        |_| Ok(()),
                    )?;
                    return Ok(true);
                }
                expected
                    .check_path(&target)
                    .with_context(|| format!("待删除远程文件已发生变化：{}", item.rel_path))?;
            }
            ensure!(!cancel.load(Relaxed), "会话已取消");
            archive_or_trash_file(
                policy,
                &root,
                &target,
                &item.rel_path,
                req.deletion,
                &req.version_folder,
                req.version_style,
                &req.timestamp_tag,
            )
        })();
        stopped |= res.is_err();
        out.push(match res {
            Ok(deleted) => BatchOpOutcome {
                archive: archive.receipt,
                op_id: item.op_id,
                ok: true,
                skipped: !deleted,
                error: archive.warning,
                published_mtime_sec: 0,
                published_mtime_nsec: 0,
                published_file_id: 0,
            },
            Err(e) => BatchOpOutcome {
                archive: None,
                op_id: item.op_id,
                ok: false,
                skipped: false,
                error: format!("{e:#}"),
                published_mtime_sec: 0,
                published_mtime_nsec: 0,
                published_file_id: 0,
            },
        });
    }
    Ok(out)
}

/// Apply sanitized Unix file mode bits on a staged file before atomic publish.
pub fn apply_unix_mode(file: &File, mode: u32) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let bits = if mode != 0 { mode & 0o777 } else { 0o644 };
        file.set_permissions(fs::Permissions::from_mode(bits))?;
    }
    #[cfg(not(unix))]
    let _ = (file, mode);
    Ok(())
}

/// Compare the stored bytes with the authenticated file record before the original
/// destination can be replaced. Never needs a second transfer or a file-sized copy.
pub fn verify_stream_stage(file: &mut File, data: &[u8]) -> Result<()> {
    crate::engine::drop_page_cache(file);
    file.rewind()?;
    let mut buffer = [0; 16 * 1024];
    for part in data.chunks(buffer.len()) {
        file.read_exact(&mut buffer[..part.len()])?;
        ensure!(&buffer[..part.len()] == part, "小文件写入后校验失败");
    }
    ensure!(file.read(&mut [0])? == 0, "小文件写入后长度不一致");
    Ok(())
}

/// Re-read the flushed stage while we still own its handle and before
/// replacing the destination. The sender need not download the file again.
pub fn verify_file_stage(
    file: &mut File,
    size: u64,
    digest: [u8; 16],
    cancel: &AtomicBool,
) -> Result<()> {
    file.rewind()?;
    let (stored, _) = peer_hash(file, size, false, |_| {
        ensure!(!cancel.load(Relaxed), "会话已取消");
        Ok(())
    })?;
    ensure!(stored == digest, "远程文件写入后校验失败");
    Ok(())
}

// Snapshot the completed writer before queueing it. Check the name again
// at publication, even if the read-back verified the original handle.
pub struct PeerStage {
    tmp: StageFile,
    meta: Metadata,
}

impl PeerStage {
    pub fn seal(tmp: StageFile, size: u64) -> Result<Self> {
        let meta = tmp.as_file().metadata()?;
        ensure!(meta.len() == size, "联机暂存文件长度不一致");
        Ok(Self { tmp, meta })
    }

    pub fn check(&self) -> Result<()> {
        self.tmp.check_sealed(&self.meta)
    }

    pub fn metadata(&self) -> &Metadata {
        &self.meta
    }

    #[cfg(windows)]
    pub fn file(&self) -> &File {
        self.tmp.as_file()
    }

    pub fn persist(self, dst: &Path, replace: bool) -> Result<File> {
        self.tmp
            .persist_checked(dst, replace, &self.meta)
            .with_context(|| format!("提交文件失败：{}", dst.display()))
    }
}

/// Temporary handles are a separate resource from the transfer buffer. Keep
/// room for both the writer and publisher on every lane, even on systems with
/// a low open-file limit. Neither side waits for a specific number of files.
fn stage_handle_budget() -> usize {
    #[cfg(target_os = "linux")]
    {
        // Leave half the descriptors for the rest of the process. Six lanes
        // can each have a writer queue and a set of handles being flushed.
        // SAFETY: sysconf takes a constant and has no pointer arguments.
        let limit = unsafe { libc::sysconf(libc::_SC_OPEN_MAX) };
        (usize::try_from(limit).unwrap_or(1024) / 24).clamp(1, 64)
    }
    #[cfg(not(target_os = "linux"))]
    {
        12
    }
}

pub struct StagedFile<T> {
    _space: super::stream::Space,
    pub file: StreamFile,
    // A replay already has a commit receipt and needs no disk work.
    stage: Result<Option<(PeerStage, T)>>,
}

/// A writer per lane writes each record as soon as it arrives. The consumer
/// can flush and publish earlier files while this writer stages the next.
pub fn stage_stream<T: Send>(
    input: super::client::IncomingFiles,
    mut create: impl FnMut(&StreamFile) -> Result<Option<(StageFile, T)>> + Send,
    mut commit: impl FnMut(Vec<StagedFile<T>>) -> Result<()>,
) -> Result<()> {
    let handles = stage_handle_budget();
    let (tx, rx) = crossbeam_channel::bounded(handles);
    let (stop, stopped) = crossbeam_channel::bounded::<()>(0);
    std::thread::scope(|scope| {
        let writer = std::thread::Builder::new()
            .name("peer-stage".into())
            .spawn_scoped(scope, move || {
                loop {
                    let Ok((space, file)) = (crossbeam_channel::select_biased! {
                        recv(stopped) -> _ => break,
                        recv(input) -> item => item,
                    }) else {
                        break;
                    };
                    let stage = (|| {
                        let Some((mut tmp, target)) = create(&file)? else {
                            return Ok(None);
                        };
                        ensure!(
                            XxHash3_128::oneshot(file.data()).to_le_bytes() == file.xxh3_128,
                            "小文件数据校验不匹配：{}",
                            file.name
                        );
                        tmp.write_all(file.data())?;
                        tmp.as_file().set_modified(sec_nsec_to_system_time(
                            file.mtime_sec,
                            file.mtime_nsec,
                        ))?;
                        apply_unix_mode(tmp.as_file(), file.mode)?;
                        Ok(Some((
                            PeerStage::seal(tmp, file.data().len() as u64)?,
                            target,
                        )))
                    })();
                    if tx
                        .send(StagedFile {
                            _space: space,
                            file,
                            stage,
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            })?;
        // Drop both endpoints *before* joining, including on an error or panic.
        let result = (move || {
            let _stop = stop;
            while let Ok(first) = rx.recv() {
                let ready = std::iter::once(first)
                    .chain(rx.try_iter())
                    .take(handles)
                    .collect();
                commit(ready)?;
            }
            Ok(())
        })();
        writer
            .join()
            .map_err(|_| anyhow::anyhow!("联机临时文件写入线程中断"))?;
        result
    })
}

/// Only already-written handles are passed here. On Linux the first handle
/// on each filesystem predates every write it covers, so syncfs reports
/// delayed errors before verification or replacement of any original.
pub fn publish_ready<T: Send, R: Send>(
    files: Vec<StagedFile<T>>,
    verify: bool,
    flush_before_publish: bool,
    publish: impl Fn(&StreamFile, PeerStage, T) -> Result<R> + Sync,
) -> Vec<(u32, Result<R>)> {
    #[cfg(target_os = "linux")]
    let flushed = (|| -> Result<()> {
        use std::os::unix::fs::MetadataExt;
        if verify || flush_before_publish {
            let mut volumes = std::collections::HashSet::new();
            for entry in &files {
                if let Ok(Some((stage, _))) = &entry.stage
                    && volumes.insert(stage.meta.dev())
                {
                    rustix::fs::syncfs(stage.tmp.as_file())?;
                }
            }
        }
        Ok(())
    })();
    let finish = |entry: StagedFile<T>| {
        let file = &entry.file;
        let (mut stage, target) = match entry.stage {
            Ok(Some(stage)) => stage,
            Ok(None) => return None,
            Err(e) => return Some((file.op_id, Err(e))),
        };
        let outcome = (|| {
            #[cfg(target_os = "linux")]
            if let Err(e) = &flushed {
                bail!("落盘失败，未提交文件：{e:#}");
            }
            #[cfg(not(target_os = "linux"))]
            stage.tmp.as_file().sync_all()?;
            if verify {
                verify_stream_stage(stage.tmp.as_file_mut(), file.data())?;
            }
            publish(file, stage, target)
        })();
        Some((file.op_id, outcome))
    };
    // Each lane already has its own publisher. Avoid waking the shared
    // Rayon pool for individual files and inexpensive new-file renames.
    if files.len() == 1 || (cfg!(target_os = "linux") && !verify && !flush_before_publish) {
        files.into_iter().filter_map(finish).collect()
    } else {
        files.into_par_iter().filter_map(finish).collect()
    }
}

pub type Publication = (i64, u32, u64, ArchiveOutcome);

pub fn prepare_upload(
    policy: &SecurityPolicy,
    root: &Path,
    file: &StreamFile,
    init: &StreamPutInitReq,
) -> Result<(StageFile, String)> {
    policy.require_writable()?;
    let dir = init
        .dirs
        .get(file.dir_id as usize)
        .context("无效的目录索引")?;
    let rel = if dir.is_empty() {
        file.name.clone()
    } else {
        format!("{dir}/{}", file.name)
    };
    let target = policy.resolve_rel_nonempty(root, &rel, false)?;
    let parent = target.parent().context("目标缺少父目录")?;
    Ok((StageFile::in_dir(parent)?, rel))
}

/// Durability and the destination precondition are checked before removing
/// anything. After archiving, another writer must never be overwritten.
#[allow(clippy::too_many_arguments)]
pub fn publish_stage(
    policy: &SecurityPolicy,
    root: &Path,
    rel: &str,
    tmp: PeerStage,
    replace: bool,
    expected: Option<&FileExpectation>,
    deletion: Deletion,
    version_folder: &str,
    version_style: Style,
    timestamp_tag: &str,
    retain: bool,
    cancel: &AtomicBool,
) -> Result<Publication> {
    policy.require_writable()?;
    ensure!(
        replace == expected.is_some(),
        "缺少覆盖目标的预览信息或上传方式不一致"
    );
    // Capture metadata on the staged handle. After successful publication
    // a failed cleanup must never trigger a second transfer.
    let (sec, nsec) = system_time_to_sec_nsec(tmp.meta.modified()?);
    let file_id = meta_file_id(&tmp.meta);
    if replace {
        tmp.check()?;
    }
    if let Some(expected) = expected
        && deletion == Deletion::Versions
        && version_folder.is_empty()
    {
        let outcome = archive_and_commit(
            policy,
            root,
            rel,
            expected,
            version_style,
            timestamp_tag,
            retain,
            cancel,
            |dst| {
                tmp.persist(dst, false)?;
                Ok(())
            },
        )?;
        return Ok((sec, nsec, file_id, outcome));
    }
    let target = policy.resolve_rel_nonempty(root, rel, false)?;
    if let Some(expected) = expected {
        expected
            .check_path(&target)
            .with_context(|| format!("覆盖目标已改变：{rel}"))?;
    }
    ensure!(!cancel.load(Relaxed), "会话已取消");
    let mut outcome = ArchiveOutcome::default();
    if replace && deletion == Deletion::Recycle {
        // Record the real source path in the trash and keep the same
        // no-clobber rollback guarantee as the staged publication below.
        #[cfg(target_os = "linux")]
        if let Some(old) = crate::engine::recycle::home::put(&target)? {
            if let Err(error) = tmp.persist(&target, false) {
                old.rollback(&target)
                    .with_context(|| format!("提交失败，回滚原件失败：{error:#}"))?;
                return Err(error);
            }
            return Ok((sec, nsec, file_id, outcome));
        }
        let dir = tempfile::Builder::new()
            .prefix(".shadow-")
            .suffix(".sfs_tmp")
            .tempdir_in(target.parent().context("目标缺少父目录")?)?;
        let backup = dir
            .path()
            .join(target.file_name().context("目标缺少文件名")?);
        let dir = dir.keep();
        let result = move_and_commit(&target, &backup, |dst| {
            tmp.persist(dst, false)?;
            Ok(())
        });
        if result.is_ok()
            && let Err(error) = crate::engine::recycle::file(&backup)
        {
            outcome.warning = format!("移至远程回收站失败 {}：{error}", backup.display());
        }
        let _ = fs::remove_dir(dir);
        result?;
        return Ok((sec, nsec, file_id, outcome));
    }
    let overwrite = replace && deletion == Deletion::Permanent;
    if overwrite {
        clear_readonly_windows(&target);
    } else if replace {
        archive_or_trash_file(
            policy,
            root,
            &target,
            rel,
            deletion,
            version_folder,
            version_style,
            timestamp_tag,
        )?;
    }
    tmp.persist(&target, overwrite)?;
    Ok((sec, nsec, file_id, outcome))
}

pub fn flush_volumes(policy: &SecurityPolicy, req: &FlushVolumesReq) -> FlushVolumesResp {
    for raw in &req.root_paths {
        let result = (|| -> Result<()> {
            let root = policy.authorize_root(raw, true)?;
            #[cfg(target_os = "linux")]
            {
                use std::os::unix::fs::OpenOptionsExt;
                let dir = File::options()
                    .read(true)
                    .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
                    .open(&root)?;
                rustix::fs::syncfs(&dir)?;
            }
            #[cfg(all(unix, not(target_os = "linux")))]
            File::open(&root)?.sync_all()?;
            #[cfg(not(unix))]
            let _ = root;
            Ok(())
        })();
        if let Err(e) = result {
            return FlushVolumesResp {
                ok: false,
                error: format!("远程卷落盘失败 {raw}：{e:#}"),
            };
        }
    }
    FlushVolumesResp {
        ok: true,
        error: String::new(),
    }
}

// --- Large-File Block-Level Delta Signatures & Patching ---

/// Compute fixed-block xxHash3_128 signatures for an existing file (used by receiver before DeltaPatch).
pub fn compute_delta_signatures(path: &Path, block_size: u32) -> Result<DeltaSigResp> {
    let bs = block_size.clamp(16 * 1024, 1024 * 1024) as usize;
    let (mut f, meta) = open_read_with_meta(path)?;
    let len = meta.len();
    let count = len.div_ceil(bs as u64);
    ensure!(count <= 250_000, "文件过大，改用完整传输");
    let count = count as usize;
    let mut hashes = Vec::with_capacity(count);
    let mut buf = vec![0u8; bs];
    let mut remaining = len;
    while remaining != 0 {
        let n = remaining.min(bs as u64) as usize;
        f.read_exact(&mut buf[..n])?;
        hashes.push(XxHash3_128::oneshot(&buf[..n]).to_le_bytes());
        remaining -= n as u64;
    }
    ensure!(f.read(&mut [0])? == 0, "差分读取期间文件变大");
    Ok(DeltaSigResp {
        file_size: len,
        block_size: bs as u32,
        block_hashes: hashes,
    })
}

/// Compare the already checked source handle against the receiver's block table.
/// Returns `(total_size, full_xxh3_128, matched_bytes)`.
pub fn build_delta_ops(
    f: &mut File,
    size: u64,
    sig: &DeltaSigResp,
    cancel: &AtomicBool,
    mut emit: impl FnMut(Vec<DeltaOp<'static>>) -> Result<()>,
) -> Result<(u64, [u8; 16], u64)> {
    let bs = sig.block_size as usize;
    let mut index: HashMap<[u8; 16], u64> = HashMap::with_capacity(sig.block_hashes.len());
    for (i, h) in sig.block_hashes.iter().enumerate() {
        index.entry(*h).or_insert((i as u64) * (bs as u64));
    }

    let mut buf = vec![0u8; bs];
    let mut full_hash = XxHash3_128::new();
    let mut total_size = 0u64;
    let mut matched_bytes = 0u64;
    let mut ops = Vec::new();
    let mut pending_lit_bytes = 0usize;

    while total_size < size {
        ensure!(!cancel.load(Relaxed), "操作已取消");
        let filled = (size - total_size).min(bs as u64) as usize;
        f.read_exact(&mut buf[..filled])?;
        let block = &buf[..filled];
        full_hash.write(block);
        total_size += filled as u64;

        let bh = XxHash3_128::oneshot(block).to_le_bytes();
        // Prefer the same offset for repeated blocks (e.g. zero-filled
        // disk images). Sequential runs then need just one seek and op.
        let position = total_size - filled as u64;
        let matched = if position < sig.file_size
            && sig.block_hashes.get((position / bs as u64) as usize) == Some(&bh)
        {
            Some(position)
        } else {
            index.get(&bh).copied()
        };
        if let Some(old_offset) = matched
            && old_offset + (filled as u64) <= sig.file_size
        {
            matched_bytes += filled as u64;
            // Coalesce contiguous CopyOld operations
            if let Some(DeltaOp::CopyOld { offset, len }) = ops.last_mut()
                && *offset + (*len as u64) == old_offset
                && len.checked_add(filled as u32).is_some()
            {
                *len += filled as u32;
            } else {
                ops.push(DeltaOp::CopyOld {
                    offset: old_offset,
                    len: filled as u32,
                });
            }
        } else {
            pending_lit_bytes += filled;
            ops.push(DeltaOp::Literal(block.to_vec().into()));
        }

        // Bound a coalesced copy too: a huge identical file otherwise leaves
        // the connection idle until every single block has been hashed.
        if pending_lit_bytes >= 1024 * 1024
            || ops.len() >= 128
            || matches!(ops.last(), Some(DeltaOp::CopyOld {len, ..}) if *len >= 8 * 1024 * 1024)
        {
            emit(std::mem::take(&mut ops))?;
            pending_lit_bytes = 0;
        }
    }

    ensure!(f.read(&mut [0])? == 0, "差分上传期间文件变大");
    if !ops.is_empty() {
        emit(ops)?;
    }

    Ok((
        total_size,
        full_hash.finish_128().to_le_bytes(),
        matched_bytes,
    ))
}

/// Apply delta operations from `old_file` + literal chunks into `dst_file`, updating `hasher` and `written`,
/// while strictly bounding total bytes written to `max_size`.
pub fn apply_delta_ops(
    old_file: &mut File,
    dst_file: &mut File,
    ops: &[DeltaOp<'_>],
    hasher: &mut XxHash3_128,
    written: &mut u64,
    max_size: u64,
    copy_buf: &mut Vec<u8>,
) -> Result<()> {
    for op in ops {
        match op {
            DeltaOp::CopyOld { offset, len } => {
                ensure!(
                    written
                        .checked_add(*len as u64)
                        .is_some_and(|w| w <= max_size),
                    "差分补丁复制长度超过目标文件大小上限"
                );
                if copy_buf.is_empty() {
                    copy_buf.resize(256 * 1024, 0);
                }
                old_file.seek(SeekFrom::Start(*offset))?;
                let mut rem = *len as usize;
                while rem > 0 {
                    let take = rem.min(copy_buf.len());
                    old_file.read_exact(&mut copy_buf[..take])?;
                    dst_file.write_all(&copy_buf[..take])?;
                    hasher.write(&copy_buf[..take]);
                    *written += take as u64;
                    rem -= take;
                }
            }
            DeltaOp::Literal(data) => {
                ensure!(
                    written
                        .checked_add(data.len() as u64)
                        .is_some_and(|w| w <= max_size),
                    "差分补丁字面量超过目标文件大小上限"
                );
                dst_file.write_all(data)?;
                hasher.write(data);
                *written += data.len() as u64;
            }
        }
    }
    Ok(())
}

// --- Timestamp & FileId Helpers ---

pub fn system_time_to_sec_nsec(t: SystemTime) -> (i64, u32) {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => (d.as_secs() as i64, d.subsec_nanos()),
        Err(e) => {
            let d = e.duration();
            let secs = d.as_secs() as i64;
            let nanos = d.subsec_nanos();
            if nanos == 0 {
                (-secs, 0)
            } else {
                (-secs - 1, 1_000_000_000 - nanos)
            }
        }
    }
}

pub fn sec_nsec_to_system_time(sec: i64, nsec: u32) -> SystemTime {
    let nsec = nsec.min(999_999_999);
    if sec >= 0 {
        UNIX_EPOCH
            .checked_add(Duration::new(sec as u64, nsec))
            .unwrap_or(UNIX_EPOCH)
    } else {
        let abs = sec.unsigned_abs();
        let before = if nsec == 0 {
            Duration::new(abs, 0)
        } else {
            Duration::new(abs.saturating_sub(1), 1_000_000_000 - nsec)
        };
        UNIX_EPOCH.checked_sub(before).unwrap_or(UNIX_EPOCH)
    }
}

pub fn meta_file_id(meta: &Metadata) -> u64 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.is_dir() || (meta.is_file() && meta.nlink() == 1) {
            meta.ino()
        } else {
            0
        }
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peer_stage_never_publishes_or_cleans_up_a_substituted_name() {
        for publish in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let target = dir.path().join("target");
            fs::write(&target, b"original").unwrap();
            let mut writer = StageFile::in_dir(dir.path()).unwrap();
            writer.write_all(b"good").unwrap();
            let stage = PeerStage::seal(writer, 4).unwrap();
            stage.check().unwrap();
            let path = stage.tmp.path().to_owned();
            fs::rename(&path, dir.path().join("moved")).unwrap();
            fs::write(&path, b"edit").unwrap();
            File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(stage.meta.modified().unwrap())
                .unwrap();
            if publish {
                assert!(stage.persist(&target, true).is_err());
            } else {
                drop(stage);
            }
            assert_eq!(fs::read(&path).unwrap(), b"edit");
            assert_eq!(fs::read(&target).unwrap(), b"original");
        }
    }

    #[test]
    fn peer_stage_rejects_truncation_and_new_targets() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        let mut writer = StageFile::in_dir(dir.path()).unwrap();
        writer.write_all(b"good").unwrap();
        let stage = PeerStage::seal(writer, 4).unwrap();
        stage.tmp.as_file().set_len(2).unwrap();
        assert!(stage.persist(&target, false).is_err());
        assert!(!target.exists());

        let writer = StageFile::in_dir(dir.path()).unwrap();
        let path = writer.path().to_owned();
        let stage = PeerStage::seal(writer, 0).unwrap();
        fs::write(&target, b"new").unwrap();
        assert!(stage.persist(&target, false).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"new");
        assert!(!path.exists());
    }

    #[test]
    fn failed_publication_restores_both_destination_and_previous_version() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let policy = SecurityPolicy {
            data_dir: root.join("data"),
            access_scope: AccessScope::FullAccess,
            read_only: false,
        };
        let tag = "2026-10-11 090000";
        let backup = root.join(
            crate::engine::versions::remote_archive(Path::new("item"), Style::Replace, tag)
                .unwrap(),
        );
        fs::create_dir_all(backup.parent().unwrap()).unwrap();
        fs::write(&backup, b"previous").unwrap();
        let target = root.join("item");
        fs::write(&target, b"old").unwrap();
        let meta = fs::metadata(&target).unwrap();
        let (mtime_sec, mtime_nsec) = system_time_to_sec_nsec(meta.modified().unwrap());
        let expected = FileExpectation {
            size: 3,
            mtime_sec,
            mtime_nsec,
            file_id: meta_file_id(&meta),
            hash: Some(XxHash3_128::oneshot(b"old").to_le_bytes()),
        };
        let result = archive_and_commit(
            &policy,
            root,
            "item",
            &expected,
            Style::Replace,
            tag,
            false,
            &AtomicBool::new(false),
            |dst| {
                assert!(!dst.exists());
                assert_eq!(fs::read(&backup).unwrap(), b"old");
                bail!("simulated commit failure")
            },
        );
        assert!(result.is_err());
        assert_eq!(fs::read(&target).unwrap(), b"old");
        assert_eq!(fs::read(&backup).unwrap(), b"previous");
        assert_eq!(fs::read_dir(backup.parent().unwrap()).unwrap().count(), 1);
    }

    #[test]
    fn security_policy_blocks_data_dir_traversal_and_restricted_escape() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("app_data");
        let allowed = tmp.path().join("shared");
        let secret = tmp.path().join("secret");
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&allowed).unwrap();
        fs::create_dir_all(&secret).unwrap();

        let full_policy = SecurityPolicy {
            data_dir: data_dir.clone(),
            access_scope: AccessScope::FullAccess,
            read_only: false,
        };
        assert!(
            full_policy
                .authorize_root(&SecurityPolicy::to_wire_path(&data_dir), true)
                .is_err()
        );
        assert!(
            full_policy
                .authorize_root(&SecurityPolicy::to_wire_path(&allowed), true)
                .is_ok()
        );

        let restricted = SecurityPolicy {
            data_dir: data_dir.clone(),
            access_scope: AccessScope::RestrictedRoots {
                roots: vec![allowed.clone()],
            },
            read_only: true,
        };
        assert!(
            restricted
                .authorize_root(&SecurityPolicy::to_wire_path(&allowed), true)
                .is_ok()
        );
        assert!(
            restricted
                .authorize_root(&SecurityPolicy::to_wire_path(&secret), true)
                .is_err()
        );
        assert!(
            restricted
                .resolve_rel(&allowed, "../secret/a.txt", false)
                .is_err()
        );
        assert!(restricted.require_writable().is_err());
        let allowed = allowed.canonicalize().unwrap();
        assert_eq!(
            restricted
                .resolve_rel(&allowed, "new/nested/file", false)
                .unwrap(),
            allowed.join("new/nested/file")
        );
        assert!(
            restricted
                .resolve_rel(&allowed, "new/sync.ffs_lock", false)
                .is_err()
        );
        let (ancestor, suffix, meta) = split_existing_ancestor(&allowed.join("new/nested/file"))
            .map(|(ancestor, suffix, meta)| (ancestor.to_owned(), suffix, meta))
            .unwrap();
        assert_eq!(ancestor, allowed);
        assert_eq!(suffix, ["new", "nested", "file"]);
        assert!(meta.is_dir());

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&secret, allowed.join("escape")).unwrap();
            assert!(restricted.resolve_rel(&allowed, "escape", true).is_err());
            assert!(full_policy.resolve_rel(&allowed, "escape", false).is_err());
            assert!(full_policy.resolve_rel(&allowed, "escape", true).is_ok());
            assert!(
                restricted
                    .resolve_rel(&allowed, "escape/file.txt", false)
                    .is_err()
            );
        }
    }

    #[test]
    fn repeated_delta_blocks_coalesce_in_source_order() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("disk");
        let size = DELTA_BLOCK_SIZE * 16;
        File::create(&src).unwrap().set_len(size.into()).unwrap();
        let sig = compute_delta_signatures(&src, DELTA_BLOCK_SIZE).unwrap();
        let mut operations = Vec::new();
        build_delta_ops(
            &mut File::open(&src).unwrap(),
            size.into(),
            &sig,
            &AtomicBool::new(false),
            |ops| {
                operations.extend(ops);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(
            operations,
            [DeltaOp::CopyOld {
                offset: 0,
                len: size
            }]
        );
        for declared in [size - 1, size + 1] {
            assert!(
                build_delta_ops(
                    &mut File::open(&src).unwrap(),
                    declared.into(),
                    &sig,
                    &AtomicBool::new(false),
                    |_| Ok(()),
                )
                .is_err()
            );
        }
    }

    #[test]
    fn delta_sync_reconstructs_modified_large_file_with_high_savings() {
        let tmp = tempfile::tempdir().unwrap();
        let old_path = tmp.path().join("old.bin");
        let new_path = tmp.path().join("new.bin");
        let out_path = tmp.path().join("out.bin");

        // 2 MiB file with only 2 blocks modified
        let mut old_data = vec![0u8; 2 * 1024 * 1024];
        for (i, b) in old_data.iter_mut().enumerate() {
            *b = ((i.wrapping_mul(31) ^ (i >> 7)) & 0xff) as u8;
        }
        fs::write(&old_path, &old_data).unwrap();

        let mut new_data = old_data.clone();
        for b in &mut new_data[128 * 1024..128 * 1024 + 4096] {
            *b ^= 0xFF;
        }
        new_data.extend_from_slice(b"appended tail bytes");
        fs::write(&new_path, &new_data).unwrap();

        let sig = compute_delta_signatures(&old_path, DELTA_BLOCK_SIZE).unwrap();
        let cancel = AtomicBool::new(false);
        let mut all_ops = Vec::new();
        let (total_size, expected_hash, matched) = build_delta_ops(
            &mut File::open(&new_path).unwrap(),
            new_data.len() as u64,
            &sig,
            &cancel,
            |ops| {
                all_ops.extend(ops);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(total_size, new_data.len() as u64);
        assert!(matched >= 15 * 128 * 1024);

        let mut old_f = File::open(&old_path).unwrap();
        let mut out_f = File::create(&out_path).unwrap();
        let mut hasher = XxHash3_128::new();
        let mut written = 0u64;
        apply_delta_ops(
            &mut old_f,
            &mut out_f,
            &all_ops,
            &mut hasher,
            &mut written,
            total_size,
            &mut Vec::new(),
        )
        .unwrap();
        assert_eq!(written, total_size);
        assert_eq!(hasher.finish_128().to_le_bytes(), expected_hash);
        assert_eq!(fs::read(&out_path).unwrap(), new_data);
    }
}
