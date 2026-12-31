//! Cross-platform peer-side local filesystem operations: secure path authorization,
//! volume & quick-location enumeration (Linux, macOS, Windows, Android, iOS), fast parallel
//! tree scanning, batch hashing, atomic staging & publication, block-level delta sync,
//! remote trash/versioning, and volume flush.
use crate::host::PeerHost;
use crate::platform::{
    MutexExt, StageFile, drop_page_cache, open_read_with_meta, peer_hash, rename_noreplace,
};
#[cfg(not(target_os = "linux"))]
use crate::platform::sync_file_durable;
pub use crate::platform::clear_readonly_windows;
use anyhow::{Context, Result, bail, ensure};
use rayon::prelude::*;
use sfs_protocol::identity::{AccessScope, DeviceForm, PeerOs};
use sfs_protocol::types::{
    Deletion, LinkMode, Medium, Style, canonical_name, fold_path_segment, remote_archive,
    replace_path, valid_name,
};
use sfs_protocol::wire::*;
use sha2::{Digest as _, Sha256};
use std::collections::HashMap;
use std::fs::{self, File, Metadata};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use twox_hash::XxHash3_128;

pub const DELTA_BLOCK_SIZE: u32 = 128 * 1024;
pub const DELTA_MIN_FILE_SIZE: u64 = 16 * 1024 * 1024;

/// Unified predicate for ShadowFileSync / FreeFileSync internal lock files that must be hidden
/// from scans, listings, and remote access across all platforms.
pub fn is_internal_lock_name(name: &str) -> bool {
    name.eq_ignore_ascii_case(".shadowfilesync-lock.sfs_tmp")
        || name.eq_ignore_ascii_case(".shadowfilesync-peer.lock")
        || name.eq_ignore_ascii_case("sync.ffs_lock")
        || name.eq_ignore_ascii_case(".sync.ffs_lock")
}

/// Security guard encapsulating data_dir exclusion, AccessScope, and read-only mode.
/// Pre-canonicalizes `data_dir` and `RestrictedRoots` once at construction so hot-path
/// per-file resolution performs zero redundant `canonicalize()` syscalls.
#[derive(Clone, Debug)]
pub struct SecurityPolicy {
    pub data_dir: PathBuf,
    pub access_scope: AccessScope,
    pub read_only: bool,
    data_dir_canon: PathBuf,
    restricted_roots_canon: Vec<PathBuf>,
}

impl SecurityPolicy {
    pub fn new(data_dir: PathBuf, access_scope: AccessScope, read_only: bool) -> Self {
        let data_dir_canon = data_dir
            .canonicalize()
            .unwrap_or_else(|_| data_dir.clone());
        let restricted_roots_canon = match &access_scope {
            AccessScope::RestrictedRoots { roots } => roots
                .iter()
                .map(|r| r.canonicalize().unwrap_or_else(|_| r.clone()))
                .collect(),
            AccessScope::FullAccess => Vec::new(),
        };
        Self {
            data_dir,
            access_scope,
            read_only,
            data_dir_canon,
            restricted_roots_canon,
        }
    }

    pub fn data_dir_canon(&self) -> &Path {
        &self.data_dir_canon
    }

    pub fn require_writable(&self) -> Result<()> {
        ensure!(
            !self.read_only,
            "ERR_READ_ONLY: 远程设备当前为只读模式，已拒绝写入操作"
        );
        Ok(())
    }

    /// Normalize a wire path (using `/` separators) into a native OS path.
    pub fn parse_wire_path(raw: &str) -> Result<PathBuf> {
        ensure!(!raw.chars().any(char::is_control), "路径包含无效控制字符");
        ensure!(!raw.is_empty(), "路径不能为空");

        #[cfg(windows)]
        {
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

    pub fn authorize_root(&self, raw_path: &str, must_exist: bool) -> Result<PathBuf> {
        let path = Self::parse_wire_path(raw_path)?;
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

    pub fn check_forbidden(&self, canon_anc: &Path, resolved: &Path) -> Result<()> {
        let data_canon = &self.data_dir_canon;
        ensure!(
            !path_starts_with_os(resolved, data_canon)
                && !path_starts_with_os(canon_anc, data_canon),
            "禁止访问远程设备的程序配置与密钥目录"
        );
        let mut prev_sfs_dir = false;
        for comp in resolved.components() {
            if let Component::Normal(name) = comp {
                let s = name.to_string_lossy();
                ensure!(!is_internal_lock_name(&s), "禁止访问内部同步锁路径");
                ensure!(
                    !(prev_sfs_dir && s.eq_ignore_ascii_case("writer.lock")),
                    "禁止访问内部同步锁路径"
                );
                prev_sfs_dir = s.eq_ignore_ascii_case(".shadowfilesync");
            } else {
                prev_sfs_dir = false;
            }
        }
        Ok(())
    }

    /// Reject moving or deleting any ancestor directory containing `data_dir`
    /// (prevents relocating `peer_key.pkcs8` outside the protected data directory).
    pub fn check_not_ancestor_of_data_dir(&self, path: &Path) -> Result<()> {
        let data_canon = &self.data_dir_canon;
        let path_canon = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        ensure!(
            !path_starts_with_os(data_canon, &path_canon)
                && !path_starts_with_os(data_canon, path),
            "禁止移动或删除包含程序配置与密钥目录的上级路径"
        );
        Ok(())
    }

    pub(crate) fn check_scope(&self, canon_anc: &Path, resolved: &Path) -> Result<()> {
        if let AccessScope::RestrictedRoots { roots } = &self.access_scope {
            ensure!(
                !roots.is_empty(),
                "ERR_AUTH: 远程设备尚未配置任何允许访问的共享目录"
            );
            let allowed = self.restricted_roots_canon.iter().any(|r_canon| {
                path_starts_with_os(resolved, r_canon) && path_starts_with_os(canon_anc, r_canon)
            });
            ensure!(allowed, "ERR_AUTH: 目标目录不在远程设备允许访问的共享范围内");
        }
        Ok(())
    }

    /// Fast O(1)-syscall leaf resolution inside a pre-validated canonical parent directory
    /// for callers that immediately open with `open_read_with_meta` (`O_NOFOLLOW`), skipping
    /// the redundant `symlink_metadata` syscall on every downloaded file.
    pub fn resolve_child_for_nofollow_open(
        &self,
        canon_dir: &Path,
        name: &str,
    ) -> Result<PathBuf> {
        ensure!(valid_name(name), "非法的文件名：{name}");
        let cur = canon_dir.join(name);
        self.check_forbidden(&cur, &cur)?;
        self.check_scope(&cur, &cur)?;
        if path_starts_with_os(&self.data_dir_canon, canon_dir) {
            ensure!(
                !is_same_fs_object(&cur, &self.data_dir_canon),
                "拒绝访问 ShadowFileSync 内部配置目录"
            );
            if let Ok(canon) = cur.canonicalize() {
                self.check_forbidden(&canon, &canon)?;
            }
        }
        Ok(cur)
    }

    /// Fast O(1)-syscall leaf resolution inside a pre-validated canonical parent directory.
    /// Used on TransferOpen / FetchOpen hot paths where `init.dirs` are validated once upfront.
    pub fn resolve_child_in_dir(
        &self,
        canon_dir: &Path,
        name: &str,
        allow_leaf_symlink: bool,
    ) -> Result<PathBuf> {
        ensure!(valid_name(name), "非法的文件名：{name}");
        let cur = canon_dir.join(name);
        match fs::symlink_metadata(&cur) {
            Ok(meta) => ensure!(
                allow_leaf_symlink || !meta.file_type().is_symlink(),
                "目标路径是符号链接：{}",
                cur.display()
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(e).with_context(|| format!("无法访问路径：{}", cur.display()));
            }
        }
        self.check_forbidden(&cur, &cur)?;
        self.check_scope(&cur, &cur)?;
        if path_starts_with_os(&self.data_dir_canon, canon_dir) {
            ensure!(
                !is_same_fs_object(&cur, &self.data_dir_canon),
                "拒绝访问 ShadowFileSync 内部配置目录"
            );
            if let Ok(canon) = cur.canonicalize() {
                self.check_forbidden(&canon, &canon)?;
            }
        }
        if allow_leaf_symlink && let Ok(canon) = cur.canonicalize() {
            self.check_forbidden(&canon, &canon)?;
        }
        Ok(cur)
    }

    pub fn resolve_rel(
        &self,
        root: &Path,
        rel_wire: &str,
        allow_leaf_symlink: bool,
    ) -> Result<PathBuf> {
        self.resolve_rel_inner(root, rel_wire, allow_leaf_symlink, true)
    }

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
        let near_data_dir = path_starts_with_os(&self.data_dir_canon, root);
        let mut cur = PathBuf::with_capacity(root.as_os_str().len() + 1 + rel_wire.len());
        cur.push(root);
        let mut missing_parent = false;
        let mut parts = rel_wire.split('/').peekable();
        while let Some(part) = parts.next() {
            ensure!(valid_name(part), "非法的相对路径段：{part}");
            cur.push(part);
            if parts.peek().is_none() {
                break;
            }
            if !missing_parent {
                match fs::symlink_metadata(&cur) {
                    Ok(meta) => {
                        ensure!(
                            meta.is_dir() && !meta.file_type().is_symlink(),
                            "中间路径不是真实目录（拒绝符号链接穿越）：{}",
                            cur.display()
                        );
                        if near_data_dir {
                            ensure!(
                                !is_same_fs_object(&cur, &self.data_dir_canon),
                                "拒绝访问 ShadowFileSync 内部配置目录"
                            );
                            if let Ok(canon) = cur.canonicalize() {
                                self.check_forbidden(&canon, &canon)?;
                            }
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        missing_parent = true;
                    }
                    Err(e) => {
                        return Err(e).with_context(|| format!("无法访问路径：{}", cur.display()));
                    }
                }
            }
        }
        let mut leaf_is_symlink = false;
        if !missing_parent {
            match fs::symlink_metadata(&cur) {
                Ok(meta) => {
                    leaf_is_symlink = meta.file_type().is_symlink();
                    ensure!(
                        allow_leaf_symlink || !leaf_is_symlink,
                        "目标路径是符号链接：{}",
                        cur.display()
                    );
                    if near_data_dir {
                        ensure!(
                            !is_same_fs_object(&cur, &self.data_dir_canon),
                            "拒绝访问 ShadowFileSync 内部配置目录"
                        );
                        if let Ok(canon) = cur.canonicalize() {
                            self.check_forbidden(&canon, &canon)?;
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(e).with_context(|| format!("无法访问路径：{}", cur.display()));
                }
            }
        }
        // `root` was already canonicalized by `authorize_root` and every existing intermediate
        // segment was verified non-symlink, so `cur` has zero symlink components except possibly leaf.
        self.check_forbidden(&cur, &cur)?;
        self.check_scope(&cur, &cur)?;
        if leaf_is_symlink
            && let Ok(canon) = cur.canonicalize()
        {
            self.check_forbidden(&canon, &canon)?;
            self.check_scope(&canon, &canon)?;
        }
        Ok(cur)
    }

    /// Authorize `raw_path` and create any missing directory segments step-by-step without
    /// following symlinks (prevents TOCTOU symlink-escape attacks during `create_dir_all`).
    pub fn ensure_root_dir_nofollow(&self, raw_path: &str) -> Result<PathBuf> {
        let path = Self::parse_wire_path(raw_path)?;
        ensure!(
            !path.components().any(|c| matches!(c, Component::ParentDir)),
            "路径不能包含上级目录跳转（..）"
        );
        let abs = std::path::absolute(&path)?;
        let (existing_anc, suffix, _) = split_existing_ancestor(&abs)?;
        let canon_anc = existing_anc
            .canonicalize()
            .with_context(|| format!("无法访问远程路径：{}", existing_anc.display()))?;
        let mut resolved = canon_anc.clone();
        for part in &suffix {
            resolved.push(part);
        }
        self.check_forbidden(&canon_anc, &resolved)?;
        self.check_scope(&canon_anc, &resolved)?;
        if suffix.is_empty() {
            let meta = fs::symlink_metadata(&canon_anc)?;
            ensure!(
                meta.is_dir() && !meta.file_type().is_symlink(),
                "目标根目录不是真实目录：{}",
                canon_anc.display()
            );
            return Ok(canon_anc);
        }
        let rel = suffix.join("/");
        self.create_dir_all_nofollow(&canon_anc, &rel)
    }

    /// Create `rel_dir` under an already-canonical `root` one segment at a time without ever
    /// following symlinks, enforcing `check_forbidden` and `check_scope` on every segment.
    pub fn create_dir_all_nofollow(&self, root: &Path, rel_dir: &str) -> Result<PathBuf> {
        ensure!(
            !rel_dir.chars().any(char::is_control),
            "相对路径包含控制字符"
        );
        if rel_dir.is_empty() {
            return Ok(root.to_owned());
        }
        let near_data_dir = path_starts_with_os(&self.data_dir_canon, root);
        let mut cur = PathBuf::with_capacity(root.as_os_str().len() + 1 + rel_dir.len());
        cur.push(root);
        for part in rel_dir.split('/') {
            ensure!(valid_name(part), "非法的相对路径段：{part}");
            cur.push(part);
            self.check_forbidden(&cur, &cur)?;
            self.check_scope(&cur, &cur)?;
            if near_data_dir {
                ensure!(
                    !is_same_fs_object(&cur, &self.data_dir_canon),
                    "拒绝访问 ShadowFileSync 内部配置目录"
                );
            }
            match fs::symlink_metadata(&cur) {
                Ok(m) => {
                    ensure!(
                        m.is_dir() && !m.file_type().is_symlink(),
                        "中间路径不是真实目录（拒绝符号链接穿越）：{}",
                        cur.display()
                    );
                    if near_data_dir && let Ok(canon) = cur.canonicalize() {
                        self.check_forbidden(&canon, &canon)?;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => match fs::create_dir(&cur) {
                    Ok(()) => {}
                    Err(e2) if e2.kind() == std::io::ErrorKind::AlreadyExists => {
                        let m = fs::symlink_metadata(&cur)?;
                        ensure!(
                            m.is_dir() && !m.file_type().is_symlink(),
                            "中间路径不是真实目录（拒绝符号链接穿越）：{}",
                            cur.display()
                        );
                    }
                    Err(e2) => return Err(e2.into()),
                },
                Err(e) => return Err(e).with_context(|| format!("无法访问路径：{}", cur.display())),
            }
        }
        Ok(cur)
    }
}

pub fn path_starts_with_os(path: &Path, prefix: &Path) -> bool {
    #[cfg(any(windows, target_os = "macos", target_os = "android", target_os = "ios"))]
    {
        let mut p_it = path.components();
        for pre in prefix.components() {
            let Some(cur) = p_it.next() else {
                return false;
            };
            match (cur, pre) {
                (Component::Normal(a), Component::Normal(b)) => {
                    if fold_path_segment(&a.to_string_lossy())
                        != fold_path_segment(&b.to_string_lossy())
                    {
                        return false;
                    }
                }
                (Component::Prefix(a), Component::Prefix(b)) => {
                    let a_str = a.as_os_str().to_string_lossy();
                    let b_str = b.as_os_str().to_string_lossy();
                    let a_norm = a_str.strip_prefix(r"\\?\").unwrap_or(&a_str);
                    let b_norm = b_str.strip_prefix(r"\\?\").unwrap_or(&b_str);
                    if !a_norm.eq_ignore_ascii_case(b_norm) {
                        return false;
                    }
                }
                (a, b) if a == b => {}
                _ => return false,
            }
        }
        true
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "android", target_os = "ios")))]
    {
        path.starts_with(prefix)
    }
}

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
    #[cfg(windows)]
    {
        if let (Ok(ha), Ok(hb)) = (
            same_file::Handle::from_path(a),
            same_file::Handle::from_path(b),
        ) {
            return ha == hb;
        }
        if let (Ok(ca), Ok(cb)) = (a.canonicalize(), b.canonicalize()) {
            path_starts_with_os(&ca, &cb) && path_starts_with_os(&cb, &ca)
        } else {
            false
        }
    }
    #[cfg(not(any(unix, windows)))]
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

pub fn collect_roots(policy: &SecurityPolicy, device_name: &str, host: &dyn PeerHost) -> GetRootsResp {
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
                medium: host.probe_medium(&canon),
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
            form: DeviceForm::current(),
            device_name: device_name.to_owned(),
            read_only: policy.read_only,
            restricted: true,
            default_path,
            quick,
            volumes,
        };
    }

    let mut quick = Vec::new();

    #[cfg(target_os = "android")]
    {
        let base = Path::new("/storage/emulated/0");
        let candidates = [
            ("内部存储", QuickKind::Home, base.to_path_buf()),
            ("相册 (DCIM)", QuickKind::Camera, base.join("DCIM")),
            ("下载", QuickKind::Downloads, base.join("Download")),
            ("文档", QuickKind::Documents, base.join("Documents")),
            ("图片", QuickKind::Pictures, base.join("Pictures")),
            ("视频", QuickKind::Videos, base.join("Movies")),
            ("音乐", QuickKind::Music, base.join("Music")),
        ];
        for (label, kind, p) in candidates {
            if p.is_dir() {
                let canon = p.canonicalize().unwrap_or(p);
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

    #[cfg(not(target_os = "android"))]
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

    let volumes = enumerate_volumes(host);
    let default_path = quick
        .first()
        .map(|q| q.path.clone())
        .or_else(|| volumes.first().map(|v| v.path.clone()))
        .unwrap_or_else(|| "/".into());

    GetRootsResp {
        first_page: None,
        os: PeerOs::current(),
        form: DeviceForm::current(),
        device_name: device_name.to_owned(),
        read_only: policy.read_only,
        restricted,
        default_path,
        quick,
        volumes,
    }
}

fn enumerate_volumes(host: &dyn PeerHost) -> Vec<VolumeEntry> {
    let mut out = Vec::new();

    #[cfg(target_os = "android")]
    {
        let internal = Path::new("/storage/emulated/0");
        if internal.is_dir() {
            let (total_bytes, free_bytes) = disk_space(internal);
            out.push(VolumeEntry {
                name: "内部存储".into(),
                path: SecurityPolicy::to_wire_path(internal),
                medium: host.probe_medium(internal),
                total_bytes,
                free_bytes,
            });
        }
        if let Ok(rd) = fs::read_dir("/storage") {
            for entry in rd.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if matches!(name.as_str(), "emulated" | "self") || name.starts_with('.') {
                    continue;
                }
                let p = entry.path();
                if p.is_dir() && fs::read_dir(&p).is_ok() {
                    let (total_bytes, free_bytes) = disk_space(&p);
                    out.push(VolumeEntry {
                        name: format!("外部存储 ({name})"),
                        path: SecurityPolicy::to_wire_path(&p),
                        medium: host.probe_medium(&p),
                        total_bytes,
                        free_bytes,
                    });
                }
            }
        }
    }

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
                medium: host.probe_medium(path),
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
            medium: host.probe_medium(Path::new("/")),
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
                        medium: host.probe_medium(&p),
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
                medium: host.probe_medium(&root),
                total_bytes,
                free_bytes,
            });
        }
    }

    out
}

#[allow(clippy::unnecessary_cast)]
pub fn disk_space(path: &Path) -> (u64, u64) {
    #[cfg(any(target_os = "linux", target_os = "android"))]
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
    #[cfg(not(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        windows
    )))]
    {
        let _ = path;
        (0, 0)
    }
}

// --- Remote Directory Browser Operations ---

pub fn list_directory(policy: &SecurityPolicy, req: &ListDirReq) -> Result<ListDirResp> {
    let dir = policy.authorize_root(&req.path, true)?;
    ensure!(dir.is_dir(), "路径不是目录：{}", dir.display());

    let canonical_path = SecurityPolicy::to_wire_path(&dir);
    let parent_path = dir.parent().and_then(|p| {
        if p == dir {
            return None;
        }
        let p_wire = SecurityPolicy::to_wire_path(p);
        let auth = policy.authorize_root(&p_wire, true).ok()?;
        fs::read_dir(&auth).ok().map(|_| p_wire)
    });

    let rd = fs::read_dir(&dir)
        .with_context(|| format!("无权限或无法读取目录：{}", dir.display()))?;

    let max_entries = if req.unlimited {
        usize::MAX
    } else {
        20_000usize
    };
    let data_canon = &policy.data_dir_canon;
    let may_contain_data = path_starts_with_os(data_canon, &dir);
    let include_files = req.include_files;
    let include_hidden = req.include_hidden;

    let in_sfs_dir = dir
        .file_name()
        .is_some_and(|n| n.to_string_lossy().eq_ignore_ascii_case(".shadowfilesync"));
    // Collect raw DirEntries first, filtering obvious lock/hidden/non-dir items BEFORE statting
    // (0 extra syscalls for 20k photos in folder-picker mode!).
    let mut raw_entries: Vec<(fs::DirEntry, String)> = Vec::new();
    for item in rd {
        let Ok(entry) = item else { continue };
        let name_os = entry.file_name();
        let Some(name) = name_os.to_str() else {
            continue;
        };
        if !include_hidden && name.starts_with('.') {
            continue;
        }
        if is_internal_lock_name(name) || (in_sfs_dir && name.eq_ignore_ascii_case("writer.lock")) {
            continue;
        }
        if !include_files
            && let Ok(ft) = entry.file_type()
            && ft.is_file()
        {
            continue;
        }
        raw_entries.push((entry, name.to_owned()));
    }

    let stat_one = |(entry, name): (fs::DirEntry, String)| -> Option<DirEntryItem> {
        let full = entry.path();
        if may_contain_data && path_starts_with_os(&full, data_canon) {
            return None;
        }
        // `DirEntry::metadata` does NOT traverse symlinks (lstat on Unix, WIN32_FIND_DATAW on Windows).
        let meta = entry.metadata().ok()?;
        let hidden = is_hidden_meta(&name, &meta);
        if hidden && !include_hidden {
            return None;
        }
        let is_symlink = meta.file_type().is_symlink();
        if is_symlink
            && full
                .canonicalize()
                .is_ok_and(|c| path_starts_with_os(&c, data_canon))
        {
            return None;
        }
        let is_dir = if is_symlink {
            fs::metadata(&full).is_ok_and(|m| m.is_dir())
        } else {
            meta.is_dir()
        };
        if !is_dir && !include_files {
            return None;
        }
        let (modified_sec, modified_nsec) = meta
            .modified()
            .ok()
            .map(system_time_to_sec_nsec)
            .unwrap_or((0, 0));
        let readable = check_entry_readable(&meta);
        Some(DirEntryItem {
            name,
            is_dir,
            is_symlink,
            hidden,
            readable,
            size: if is_dir { 0 } else { meta.len() },
            modified_sec,
            modified_nsec,
        })
    };

    let par_threshold = if cfg!(target_os = "android") { 64 } else { 256 };
    let items: Vec<DirEntryItem> = if raw_entries.len() > par_threshold {
        raw_entries.into_par_iter().filter_map(stat_one).collect()
    } else {
        raw_entries.into_iter().filter_map(stat_one).collect()
    };

    let mut dirs = Vec::new();
    let mut files = Vec::new();
    let mut truncated = false;
    for item in items {
        if item.is_dir {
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

fn is_hidden_meta(name: &str, meta: &Metadata) -> bool {
    if name.starts_with('.') {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        return meta.file_attributes() & 0x2 != 0;
    }
    #[cfg(not(windows))]
    {
        let _ = meta;
        false
    }
}

fn check_entry_readable(meta: &Metadata) -> bool {
    #[cfg(all(unix, not(target_os = "android")))]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o444 != 0
    }
    #[cfg(any(not(unix), target_os = "android"))]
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
    ensure!(!name.trim().is_empty() && valid_name(name), "文件夹名称无效：{name}");
    // Validate through SecurityPolicy so forbidden lock names, data_dir, and scope are enforced.
    let target = policy.resolve_child_in_dir(&parent, name, false)?;
    fs::create_dir(&target).with_context(|| format!("创建远程目录失败：{}", target.display()))?;
    sync_parent_dir_macos(&target);
    let created_path = SecurityPolicy::to_wire_path(&target);
    Ok(MkdirResp { created_path })
}

// --- ProbeRoot & Capabilities ---

pub fn detect_root_capabilities(dir: &Path) -> RootCapabilities {
    let mut caps = RootCapabilities::default();
    #[cfg(target_os = "linux")]
    {
        const MSDOS: u64 = 0x4d44;
        const EXFAT: u64 = 0x2011_bab0;
        const NTFS: u64 = 0x5346_544e;
        const NTFS3: u64 = 0x7366_746e;
        if let Ok(st) = rustix::fs::statfs(dir) {
            match st.f_type as u64 {
                MSDOS => {
                    caps.case_sensitive = false;
                    caps.mtime_granularity_ns = 2_000_000_000;
                    caps.supports_unix_mode = false;
                    caps.supports_symlinks = false;
                    caps.supports_file_id = false;
                }
                EXFAT => {
                    caps.case_sensitive = false;
                    caps.mtime_granularity_ns = 1_000_000_000;
                    caps.supports_unix_mode = false;
                    caps.supports_symlinks = false;
                    caps.supports_file_id = false;
                }
                NTFS | NTFS3 => {
                    caps.case_sensitive = false;
                    caps.mtime_granularity_ns = 100;
                    caps.supports_unix_mode = false;
                }
                _ => {
                    caps.case_sensitive = true;
                }
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        use std::ffi::{CStr, CString};
        use std::os::unix::ffi::OsStrExt;
        if let Ok(cpath) = CString::new(dir.as_os_str().as_bytes()) {
            let mut st: libc::statfs = unsafe { std::mem::zeroed() };
            if unsafe { libc::statfs(cpath.as_ptr(), &mut st) } == 0 {
                let fs_type = unsafe { CStr::from_ptr(st.f_fstypename.as_ptr()) }
                    .to_string_lossy()
                    .to_ascii_lowercase();
                match fs_type.as_str() {
                    "msdos" => {
                        caps.case_sensitive = false;
                        caps.mtime_granularity_ns = 2_000_000_000;
                        caps.supports_unix_mode = false;
                        caps.supports_symlinks = false;
                        caps.supports_file_id = false;
                    }
                    "exfat" => {
                        caps.case_sensitive = false;
                        caps.mtime_granularity_ns = 1_000_000_000;
                        caps.supports_unix_mode = false;
                        caps.supports_symlinks = false;
                        caps.supports_file_id = false;
                    }
                    "ntfs" | "smbfs" => {
                        caps.case_sensitive = false;
                        caps.supports_unix_mode = false;
                    }
                    _ => {
                        let cs = unsafe { libc::pathconf(cpath.as_ptr(), libc::_PC_CASE_SENSITIVE) };
                        if cs >= 0 {
                            caps.case_sensitive = cs == 1;
                        }
                    }
                }
            }
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{GetVolumeInformationW, GetVolumePathNameW};
        let wide: Vec<u16> = dir
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut vol_root = vec![0u16; wide.len().max(260) + 16];
        if unsafe {
            GetVolumePathNameW(wide.as_ptr(), vol_root.as_mut_ptr(), vol_root.len() as u32)
        } != 0
        {
            let mut fs_name = [0u16; 64];
            if unsafe {
                GetVolumeInformationW(
                    vol_root.as_ptr(),
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    fs_name.as_mut_ptr(),
                    fs_name.len() as u32,
                )
            } != 0
            {
                let end = fs_name.iter().position(|&c| c == 0).unwrap_or(fs_name.len());
                let fs_str = String::from_utf16_lossy(&fs_name[..end]).to_ascii_uppercase();
                match fs_str.as_str() {
                    "FAT" | "FAT32" => {
                        caps.mtime_granularity_ns = 2_000_000_000;
                        caps.supports_symlinks = false;
                        caps.supports_file_id = false;
                    }
                    "EXFAT" => {
                        caps.mtime_granularity_ns = 1_000_000_000;
                        caps.supports_symlinks = false;
                        caps.supports_file_id = false;
                    }
                    _ => {}
                }
            }
        }
    }
    #[cfg(target_os = "android")]
    {
        let s = dir.to_string_lossy();
        let is_shared = s.starts_with("/storage") || s.starts_with("/sdcard");
        caps.storage_kind = if is_shared {
            StorageKind::AndroidShared
        } else {
            StorageKind::NativePosix
        };
        caps.case_sensitive = !is_shared;
        caps.supports_unix_mode = !is_shared;
        caps.supports_symlinks = !is_shared;
        caps.supports_file_id = !is_shared;
        caps.supports_trash = false;
        caps.mtime_granularity_ns = if is_shared { 1_000_000_000 } else { 1 };
    }
    #[cfg(not(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "android",
        windows
    )))]
    {
        let _ = dir;
    }
    caps
}

pub fn probe_root(
    policy: &SecurityPolicy,
    req: &ProbeRootReq,
    host: &dyn PeerHost,
) -> Result<ProbeRootResp> {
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
    let medium = host.probe_medium(existing_anc);
    let (_, free_bytes) = disk_space(existing_anc);
    let mut capabilities = host.root_capabilities(existing_anc);
    if PeerOs::current() == PeerOs::Windows && medium == Medium::Network {
        capabilities.supports_trash = false;
    }
    Ok(ProbeRootResp {
        exists,
        is_dir,
        existing_ancestor: SecurityPolicy::to_wire_path(existing_anc),
        ancestor_id,
        missing_suffix,
        os: PeerOs::current(),
        medium,
        case_sensitive: capabilities.case_sensitive,
        mtime_granularity_ns: capabilities.mtime_granularity_ns,
        free_bytes,
        read_only: policy.read_only,
        capabilities,
    })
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
        size: if meta.is_dir() || is_symlink {
            0
        } else {
            meta.len()
        },
        mtime_sec,
        mtime_nsec,
        file_id: if is_symlink { 0 } else { meta_file_id(&meta) },
        link_target,
    })
}

// --- High-Speed Parallel Tree Scanner ---

pub fn scan_tree_streaming(
    policy: &SecurityPolicy,
    req: &ScanTreeReq,
    host: &dyn PeerHost,
    cancel: &AtomicBool,
    check_policy: &(dyn Fn() -> Result<()> + Sync),
    mut emit: impl FnMut(Vec<ScanDirBatch>) -> Result<()>,
) -> Result<()> {
    check_policy()?;
    let root = policy.authorize_root(&req.root_path, true)?;
    ensure!(root.is_dir(), "扫描根路径不是目录：{}", root.display());

    let (tx, rx) = crossbeam_channel::bounded::<Result<ScanDirBatch>>(64);
    let next_id = AtomicU32::new(1);
    let link_mode = req.link_mode;
    let need_file_id = req.need_file_id && host.root_capabilities(&root).supports_file_id;
    let data_canon = &policy.data_dir_canon;

    let filter = host.build_scan_filter(&req.filters)?;

    let start_rel = req.sub_path.trim_matches('/').to_owned();
    let start_abs = if start_rel.is_empty() {
        root.clone()
    } else {
        policy.resolve_rel(&root, &start_rel, false)?
    };
    let start_may_contain_data = path_starts_with_os(data_canon, &start_abs);

    // Avoid spawning a dedicated rayon ThreadPool for single-directory non_recursive ScanTree RPCs!
    let pool = if req.non_recursive {
        None
    } else {
        let medium = host.probe_medium(&root);
        let scan_threads = if cfg!(any(target_os = "android", target_os = "ios")) {
            4
        } else {
            match medium {
                Medium::Hdd => 2,
                Medium::Ssd => 6,
                Medium::Nvme | Medium::Ram => 10,
                _ => 4,
            }
        };
        Some(
            rayon::ThreadPoolBuilder::new()
                .num_threads(scan_threads)
                .thread_name(|i| format!("peer-scan-{i}"))
                .build()?,
        )
    };

    let scan_error: Arc<Mutex<Option<anyhow::Error>>> = Arc::new(Mutex::new(None));
    let scan_error_bg = scan_error.clone();
    let op_cancel = AtomicBool::new(false);
    std::thread::scope(|outer| {
        let tx_walk = tx.clone();
        let op_cancel_ref = &op_cancel;
        outer.spawn(move || {
            let res = if let Some(pool) = pool {
                pool.install(|| {
                    rayon::scope(|s| {
                        walk_dir_task(
                            Some(s),
                            0,
                            0,
                            start_abs,
                            start_rel,
                            start_may_contain_data,
                            &next_id,
                            link_mode,
                            need_file_id,
                            req.non_recursive,
                            data_canon,
                            filter,
                            policy,
                            &root,
                            cancel,
                            op_cancel_ref,
                            &tx_walk,
                        );
                    });
                    Ok::<(), anyhow::Error>(())
                })
            } else {
                walk_dir_task(
                    None,
                    0,
                    0,
                    start_abs,
                    start_rel,
                    start_may_contain_data,
                    &next_id,
                    link_mode,
                    need_file_id,
                    req.non_recursive,
                    data_canon,
                    filter,
                    policy,
                    &root,
                    cancel,
                    op_cancel_ref,
                    &tx_walk,
                );
                Ok::<(), anyhow::Error>(())
            };
            if let Err(e) = res {
                *scan_error_bg.lock_ok() = Some(e);
            }
            drop(tx_walk);
        });
        drop(tx);

        let mut batch = Vec::with_capacity(64);
        let mut entry_count = 0usize;
        let mut emit_err: Option<anyhow::Error> = None;

        for msg in rx {
            if cancel.load(Relaxed) {
                op_cancel.store(true, Relaxed);
                emit_err = Some(anyhow::anyhow!("操作已取消"));
                break;
            }
            if let Err(e) = check_policy() {
                op_cancel.store(true, Relaxed);
                emit_err = Some(e);
                break;
            }
            match msg {
                Ok(dir_batch) => {
                    entry_count += dir_batch.entries.len().max(1);
                    batch.push(dir_batch);
                    if entry_count >= 2048 || batch.len() >= 128 {
                        if let Err(e) = emit(std::mem::take(&mut batch)) {
                            op_cancel.store(true, Relaxed);
                            emit_err = Some(e);
                            break;
                        }
                        entry_count = 0;
                    }
                }
                Err(e) => {
                    op_cancel.store(true, Relaxed);
                    emit_err = Some(e);
                    break;
                }
            }
        }

        if emit_err.is_none()
            && !batch.is_empty()
            && let Err(e) = emit(batch)
        {
            op_cancel.store(true, Relaxed);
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
    scope: Option<&rayon::Scope<'scope>>,
    dir_id: u32,
    parent_dir_id: u32,
    abs_dir: PathBuf,
    rel_path: String,
    may_contain_data: bool,
    next_id: &'scope AtomicU32,
    link_mode: LinkMode,
    need_file_id: bool,
    non_recursive: bool,
    data_canon: &'scope Path,
    mut filter: Box<dyn crate::host::ScanFilter>,
    policy: &'scope SecurityPolicy,
    root: &'scope Path,
    cancel: &'scope AtomicBool,
    op_cancel: &'scope AtomicBool,
    tx: &'scope crossbeam_channel::Sender<Result<ScanDirBatch>>,
) {
    if cancel.load(Relaxed)
        || op_cancel.load(Relaxed)
        || (may_contain_data && path_starts_with_os(&abs_dir, data_canon))
    {
        return;
    }

    let mut rd = match fs::read_dir(&abs_dir) {
        Ok(rd) => rd,
        Err(e) => {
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

    #[cfg(target_os = "linux")]
    let data_name = (may_contain_data && data_canon.parent() == Some(abs_dir.as_path()))
        .then(|| data_canon.file_name())
        .flatten();
    let par_threshold = if cfg!(target_os = "android") { 64 } else { 512 };
    let mut window = Vec::new();
    let mut meta_list = Vec::new();
    loop {
        if cancel.load(Relaxed) || op_cancel.load(Relaxed) {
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
        // `DirEntry::metadata` never follows symlinks on Unix (lstat) or Windows (reuses
        // WIN32_FIND_DATAW directly — 0 extra syscalls on Windows instead of GetFileAttributesExW!).
        let stat = |e: &fs::DirEntry| e.metadata();
        if scope.is_some() && window.len() > par_threshold {
            window.par_iter().map(stat).collect_into_vec(&mut meta_list);
        } else {
            meta_list.extend(window.iter().map(stat));
        }
        for (entry, meta_res) in window.drain(..).zip(meta_list.drain(..)) {
            if cancel.load(Relaxed) || op_cancel.load(Relaxed) {
                return;
            }
            let Ok(name) = entry.file_name().into_string() else {
                let _ = tx.send(Err(anyhow::anyhow!(
                    "远程文件名无法用 UTF-8 表示：{}",
                    entry.path().display()
                )));
                return;
            };
            if is_internal_lock_name(&name) {
                continue;
            }
            #[cfg(target_os = "linux")]
            let protected = data_name.is_some_and(|n| n == name.as_str());
            #[cfg(not(target_os = "linux"))]
            let protected = may_contain_data && path_starts_with_os(&entry.path(), data_canon);
            if protected {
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
                        if !non_recursive
                            && let Some(limit) = filter.read_limit(&name, meta.len())
                        {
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
                                    file_id: if need_file_id { meta_file_id(&meta) } else { 0 },
                                    hash: None,
                                };
                                check_expectation_metadata(&expected, &opened)?;
                                let mut bytes = vec![0; limit];
                                f.read_exact(&mut bytes)?;
                                check_expectation_metadata(&expected, &fs::symlink_metadata(path)?)?;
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
            if entries.len() >= 2048
                && tx
                    .send(Ok(ScanDirBatch {
                        dir_id,
                        parent_dir_id,
                        rel_path: rel_path.clone(),
                        rules: std::mem::take(&mut rules),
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

    let Some(scope) = scope else {
        return;
    };
    for (child_id, child_abs, child_rel) in subdirs {
        if filter.prune(Path::new(&child_rel)) {
            continue;
        }
        let child_filter = filter.clone_box();
        if cancel.load(Relaxed) || op_cancel.load(Relaxed) {
            return;
        }
        let child_may_contain_data =
            may_contain_data && path_starts_with_os(data_canon, &child_abs);
        scope.spawn(move |s| {
            walk_dir_task(
                Some(s),
                child_id,
                dir_id,
                child_abs,
                child_rel,
                child_may_contain_data,
                next_id,
                link_mode,
                need_file_id,
                non_recursive,
                data_canon,
                child_filter,
                policy,
                root,
                cancel,
                op_cancel,
                tx,
            );
        });
    }
}

// --- Parallel Remote Batch Hashing ---

pub fn compute_batch_hashes(
    policy: &SecurityPolicy,
    req: &BatchHashReq,
    host: &dyn PeerHost,
    cancel: &AtomicBool,
    check_policy: &(dyn Fn() -> Result<()> + Sync),
    mut emit: impl FnMut(Vec<HashResultItem>) -> Result<()>,
) -> Result<()> {
    if req.items.is_empty() {
        return Ok(());
    }
    check_policy()?;
    let root = policy.authorize_root(&req.root_path, true)?;
    if req.items.len() == 1 {
        ensure!(!cancel.load(Relaxed), "操作已取消");
        let op_cancel = AtomicBool::new(false);
        let res = hash_one_file(
            policy,
            &root,
            &req.items[0],
            req.dual_hash,
            cancel,
            &op_cancel,
            check_policy,
        )?;
        return emit(vec![res]);
    }
    let medium = host.probe_medium(&root);
    let threads = if cfg!(any(target_os = "android", target_os = "ios")) {
        4
    } else {
        match medium {
            Medium::Hdd => 2,
            Medium::Ssd => 6,
            Medium::Nvme | Medium::Ram => 8,
            _ => 4,
        }
    };
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .thread_name(|i| format!("peer-hash-{i}"))
        .build()?;

    let (tx, rx) = crossbeam_channel::bounded::<HashResultItem>(256);
    let dual = req.dual_hash;
    let op_cancel = AtomicBool::new(false);
    let policy_err: Mutex<Option<anyhow::Error>> = Mutex::new(None);

    std::thread::scope(|outer| -> Result<()> {
        let tx_work = tx.clone();
        let op_cancel_ref = &op_cancel;
        let policy_err_ref = &policy_err;
        outer.spawn(move || {
            pool.install(|| {
                req.items.par_iter().for_each(|item| {
                    if cancel.load(Relaxed) || op_cancel_ref.load(Relaxed) {
                        return;
                    }
                    if let Err(e) = check_policy() {
                        let mut slot = policy_err_ref.lock_ok();
                        if slot.is_none() {
                            *slot = Some(e);
                        }
                        op_cancel_ref.store(true, Relaxed);
                        return;
                    }
                    match hash_one_file(
                        policy,
                        &root,
                        item,
                        dual,
                        cancel,
                        op_cancel_ref,
                        check_policy,
                    ) {
                        Ok(res) => {
                            if tx_work.send(res).is_err() {
                                op_cancel_ref.store(true, Relaxed);
                            }
                        }
                        Err(e) => {
                            let mut slot = policy_err_ref.lock_ok();
                            if slot.is_none() {
                                *slot = Some(e);
                            }
                            op_cancel_ref.store(true, Relaxed);
                        }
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
            if let Err(e) = check_policy() {
                op_cancel.store(true, Relaxed);
                return Err(e);
            }
            chunk.push(item);
            if chunk.len() >= 128
                && let Err(e) = emit(std::mem::take(&mut chunk))
            {
                op_cancel.store(true, Relaxed);
                return Err(e);
            }
        }
        if let Some(e) = policy_err.lock_ok().take() {
            return Err(e);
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
    op_cancel: &AtomicBool,
    check_policy: &(dyn Fn() -> Result<()> + Sync),
) -> Result<HashResultItem> {
    let mut policy_failed = false;
    let work = (|| -> Result<([u8; 16], Option<[u8; 32]>)> {
        let full = policy.resolve_rel_nonempty(root, &item.rel_path, false)?;
        let (mut f, meta) = open_read_with_meta(&full)?;
        let expected = FileExpectation {
            file_id: item.expected_file_id,
            size: item.expected_size,
            mtime_sec: item.expected_mtime_sec,
            mtime_nsec: item.expected_mtime_nsec,
            hash: None,
        };
        check_expectation_metadata(&expected, &meta)?;
        let result = peer_hash(&mut f, item.expected_size, dual_hash, |_| {
            ensure!(!cancel.load(Relaxed) && !op_cancel.load(Relaxed), "操作已取消");
            if let Err(e) = check_policy() {
                policy_failed = true;
                return Err(e);
            }
            Ok(())
        })?;
        if let Err(e) = check_policy() {
            policy_failed = true;
            return Err(e);
        }
        check_expectation_metadata(&expected, &f.metadata()?)?;
        check_expectation_metadata(&expected, &fs::symlink_metadata(&full)?)?;
        Ok(result)
    })();
    match work {
        Ok((xxh3_128, sha256)) => Ok(HashResultItem {
            item_id: item.item_id,
            ok: true,
            xxh3_128,
            sha256,
            error: String::new(),
        }),
        Err(e)
            if policy_failed
                || cancel.load(Relaxed)
                || op_cancel.load(Relaxed)
                || format!("{e:#}").starts_with("ERR_AUTH:") =>
        {
            Err(e)
        }
        Err(e) => Ok(HashResultItem {
            item_id: item.item_id,
            ok: false,
            xxh3_128: [0; 16],
            sha256: None,
            error: crate::platform::format_remote_read_error(&e),
        }),
    }
}

pub fn read_record(
    policy: &SecurityPolicy,
    req: &ReadRecordReq,
    cancel: &AtomicBool,
    check_policy: &(dyn Fn() -> Result<()> + Sync),
) -> Result<Vec<u8>> {
    check_policy()?;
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
    check_expectation_metadata(&expected, &opened)?;
    let mut result = BinWriter::with_capacity(64);
    result.put_u8(index as u8);
    result.put_varu64(meta.len());
    let mut hash = XxHash3_128::new();
    let mut buf = vec![0; meta.len().clamp(1, 256 * 1024) as usize];
    let mut remaining = meta.len();
    let inline = req.capture && remaining <= INLINE_RECORD;
    while remaining > 0 {
        ensure!(!cancel.load(Relaxed), "会话已取消");
        check_policy()?;
        let n = remaining.min(buf.len() as u64) as usize;
        f.read_exact(&mut buf[..n])?;
        hash.write(&buf[..n]);
        if inline {
            result.put_bytes(&buf[..n]);
        }
        remaining -= n as u64;
    }
    check_expectation_metadata(&expected, &f.metadata()?)?;
    check_expectation_metadata(&expected, &fs::symlink_metadata(path)?)?;
    result.put_fixed(&hash.finish_128().to_le_bytes());
    Ok(result.into_inner())
}

// --- FileExpectation Checks ---

pub fn check_expectation_metadata(exp: &FileExpectation, meta: &Metadata) -> Result<()> {
    ensure!(
        meta.is_file()
            && meta.len() == exp.size
            && system_time_to_sec_nsec(meta.modified()?) == (exp.mtime_sec, exp.mtime_nsec)
            && (exp.file_id == 0 || exp.file_id == meta_file_id(meta)),
        "文件类型、大小、修改时间或标识已改变，请重新比较"
    );
    Ok(())
}

pub fn check_expectation_digest(exp: &FileExpectation, digest: [u8; 16]) -> Result<()> {
    ensure!(
        exp.hash.is_none_or(|h| digest == h),
        "文件内容已改变，请重新比较"
    );
    Ok(())
}

pub fn check_expectation_path(exp: &FileExpectation, path: &Path) -> Result<()> {
    check_expectation_for_archive(exp, path, false, None, None).map(|_| ())
}

fn check_expectation_path_cancel_policy(
    exp: &FileExpectation,
    path: &Path,
    cancel: &AtomicBool,
    check_policy: &(dyn Fn() -> Result<()> + Sync),
) -> Result<()> {
    check_expectation_for_archive(exp, path, false, Some(cancel), Some(check_policy)).map(|_| ())
}

fn check_expectation_for_archive(
    exp: &FileExpectation,
    path: &Path,
    retain: bool,
    cancel: Option<&AtomicBool>,
    check_policy: Option<&(dyn Fn() -> Result<()> + Sync)>,
) -> Result<Option<[u8; 16]>> {
    check_expectation_metadata(exp, &fs::symlink_metadata(path)?)?;
    if retain || exp.hash.is_some() {
        let (mut f, opened) = open_read_with_meta(path)?;
        check_expectation_metadata(exp, &opened)?;
        let (digest, _) = peer_hash(&mut f, exp.size, false, |_| {
            if let Some(flag) = cancel {
                ensure!(!flag.load(Relaxed), "操作已取消");
            }
            if let Some(pol_check) = check_policy {
                pol_check()?;
            }
            Ok(())
        })?;
        check_expectation_digest(exp, digest)?;
        check_expectation_metadata(exp, &fs::symlink_metadata(path)?)?;
        return Ok(retain.then_some(digest));
    }
    Ok(None)
}

// --- Name Checks & Preflight Validation ---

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
            let old = wanted.insert(canonical_name(name), (name, exists, false, false));
            ensure!(
                old.is_none_or(|(other, present, _, _)| other == name && present == exists),
                "待同步名称冲突：{name}"
            );
        }
        verify_siblings(&root, &parent, wanted, cancel)?;
    }
    Ok(())
}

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
            canonical_name(name),
            (name, item.expect_exists, item.expect_symlink, false),
        );
        ensure!(
            old.is_none_or(|(other, present, symlink, _)| other == name
                && present == item.expect_exists
                && symlink == item.expect_symlink),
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
    mut wanted: HashMap<String, (&str, bool, bool, bool)>,
    cancel: &AtomicBool,
) -> Result<()> {
    match fs::read_dir(parent) {
        Ok(entries) => {
            for entry in entries {
                ensure!(!cancel.load(Relaxed), "操作已取消");
                let entry = entry?;
                let name = entry.file_name();
                let name = name.to_str().context("远程文件名不是有效 UTF-8")?;
                if let Some((original, exists, expect_symlink, found)) =
                    wanted.get_mut(&canonical_name(name))
                {
                    let ty = entry.file_type()?;
                    let type_ok = if *expect_symlink {
                        ty.is_symlink()
                    } else {
                        ty.is_file() || ty.is_dir()
                    };
                    ensure!(
                        *exists && !*found && *original == name && type_ok,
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
    for (_, (name, exists, _, found)) in wanted {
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
    cancel: &AtomicBool,
    check_policy: &(dyn Fn() -> Result<()> + Sync),
) -> Result<BatchValidateResp> {
    check_policy()?;
    let root = policy.authorize_root(&req.root_path, true)?;
    let policy_err: Mutex<Option<anyhow::Error>> = Mutex::new(None);
    let mismatches: Vec<ValidateMismatch> = req
        .items
        .par_iter()
        .filter_map(|item| {
            if cancel.load(Relaxed) || policy_err.lock_ok().is_some() {
                return None;
            }
            if let Err(e) = check_policy() {
                let mut slot = policy_err.lock_ok();
                if slot.is_none() {
                    *slot = Some(e);
                }
                return None;
            }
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
                return match check_expectation_path_cancel_policy(&file, &full, cancel, check_policy)
                {
                    Ok(()) => None,
                    Err(e) if format!("{e:#}").starts_with("ERR_AUTH:") => {
                        let mut slot = policy_err.lock_ok();
                        if slot.is_none() {
                            *slot = Some(e);
                        }
                        None
                    }
                    Err(e) => Some(ValidateMismatch {
                        op_id: item.op_id,
                        reason: format!("远程文件已改变或无法读取，请重新比较：{e:#}"),
                    }),
                };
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
                        if (!item.expect_symlink
                            && (!m.is_file() || m.len() != item.expect_size))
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
    if let Some(e) = policy_err.lock_ok().take() {
        return Err(e);
    }
    Ok(BatchValidateResp { mismatches })
}

pub fn batch_mkdir(
    policy: &SecurityPolicy,
    req: &BatchMkdirReq,
    check_policy: &(dyn Fn() -> Result<()> + Sync),
) -> Result<Vec<BatchOpOutcome>> {
    policy.require_writable()?;
    let root = if req.require_absent {
        policy.authorize_root(&req.root_path, true)?
    } else {
        policy.ensure_root_dir_nofollow(&req.root_path)?
    };
    let mut out = Vec::with_capacity(req.rel_dirs.len());
    let mut stopped = false;
    for (op_id, rel) in &req.rel_dirs {
        check_policy()?;
        let res = (|| -> Result<()> {
            ensure!(!stopped, "前一个目录创建失败，已停止本批操作");
            let full = policy.resolve_rel_nonempty(&root, rel, false)?;
            if req.require_absent {
                match fs::create_dir(&full) {
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        if let Some((parent_rel, _)) = rel.rsplit_once('/') {
                            policy.create_dir_all_nofollow(&root, parent_rel)?;
                        }
                        fs::create_dir(&full)?;
                    }
                    result => result?,
                }
            } else {
                policy.create_dir_all_nofollow(&root, rel)?;
            }
            Ok(())
        })();
        if !req.continue_on_error {
            stopped |= res.is_err();
        }
        if let Err(ref e) = res {
            let formatted = crate::platform::format_item_error(e, false);
            if matches!(
                crate::platform::fatal_error_prefix(&formatted),
                Some("ERR_READ_ONLY:" | "ERR_AUTH:")
            ) {
                return Err(anyhow::anyhow!("{formatted}"));
            }
        }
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
                error: crate::platform::format_item_error(&e, false),
                published_mtime_sec: 0,
                published_mtime_nsec: 0,
                published_file_id: 0,
            },
        });
    }
    Ok(out)
}

pub fn batch_move(
    policy: &SecurityPolicy,
    req: &BatchMoveReq,
    cancel: &AtomicBool,
    check_policy: &(dyn Fn() -> Result<()> + Sync),
) -> Result<Vec<BatchOpOutcome>> {
    policy.require_writable()?;
    let root = policy.authorize_root(&req.root_path, true)?;
    let mut out = Vec::with_capacity(req.items.len());
    for item in &req.items {
        ensure!(!cancel.load(Relaxed), "会话已取消");
        check_policy()?;
        let res = (|| -> Result<(i64, u32, u64)> {
            let src = policy.resolve_rel_nonempty(&root, &item.from_rel, true)?;
            let dst = policy.resolve_rel_nonempty(&root, &item.to_rel, true)?;
            policy.check_not_ancestor_of_data_dir(&src)?;
            policy.check_not_ancestor_of_data_dir(&dst)?;
            // Prevent relocating `.shadowfilesync` itself (or any dir holding an active internal
            // lock marker) out from under `SecurityPolicy::check_forbidden`!
            let is_sfs_meta = |p: &Path| {
                p.file_name()
                    .is_some_and(|n| n.to_string_lossy().eq_ignore_ascii_case(".shadowfilesync"))
            };
            ensure!(
                !is_sfs_meta(&src) && !is_sfs_meta(&dst),
                "禁止移动内部同步元数据目录 .shadowfilesync"
            );
            if fs::symlink_metadata(&src).is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink()) {
                // Join multi-segment markers via OS-native path segments (Windows `\\?\` verbatim
                // paths reject `/` with ERROR_INVALID_NAME!) and accept ONLY NotFound/NotADirectory.
                const LOCK_MARKERS: &[&[&str]] = &[
                    &[".shadowfilesync", "writer.lock"],
                    &["writer.lock"],
                    &[".shadowfilesync-lock.sfs_tmp"],
                    &[".shadowfilesync-peer.lock"],
                    &["sync.ffs_lock"],
                    &[".sync.ffs_lock"],
                ];
                for segs in LOCK_MARKERS {
                    let mut marker_path = src.clone();
                    for seg in *segs {
                        marker_path.push(seg);
                    }
                    let absent = match fs::symlink_metadata(&marker_path) {
                        Err(e) => {
                            matches!(
                                e.kind(),
                                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                            ) || {
                                #[cfg(unix)]
                                {
                                    e.raw_os_error() == Some(libc::ENOTDIR)
                                }
                                #[cfg(windows)]
                                {
                                    matches!(e.raw_os_error(), Some(2 | 3))
                                }
                                #[cfg(not(any(unix, windows)))]
                                {
                                    false
                                }
                            }
                        }
                        Ok(_) => false,
                    };
                    ensure!(absent, "禁止移动包含内部同步锁的目录");
                }
            }
            if let Some((parent_rel, _)) = item.to_rel.rsplit_once('/') {
                policy.create_dir_all_nofollow(&root, parent_rel)?;
            }
            if let Some(expected) = &item.expected {
                check_expectation_path_cancel_policy(expected, &src, cancel, check_policy)?;
            } else if item.is_dir {
                let meta = fs::symlink_metadata(&src)?;
                ensure!(
                    meta.is_dir() && !meta.file_type().is_symlink(),
                    "待移动目录类型已改变"
                );
            }
            ensure!(!cancel.load(Relaxed), "会话已取消");
            check_policy()?;
            let same_icase = item.from_rel.split('/').count() == item.to_rel.split('/').count()
                && item
                    .from_rel
                    .split('/')
                    .zip(item.to_rel.split('/'))
                    .all(|(a, b)| fold_path_segment(a) == fold_path_segment(b));
            let dst_exists = fs::symlink_metadata(&dst).is_ok();
            if dst_exists && !(same_icase && is_same_fs_object(&src, &dst)) {
                bail!("移动目标已存在：{}", item.to_rel);
            }
            if same_icase && dst_exists && src != dst {
                let parent = dst.parent().context("目标缺少父目录")?;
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
                let moved = rename_noreplace(&src, &hop);
                if moved.is_ok()
                    && let Err(e) = rename_noreplace(&hop, &dst)
                {
                    rename_noreplace(&hop, &src)
                        .with_context(|| format!("更名失败，请从 {} 恢复原文件", hop.display()))?;
                    let _ = fs::remove_dir(&hop_dir);
                    return Err(e.into());
                }
                let _ = fs::remove_dir(&hop_dir);
                moved?;
            } else {
                rename_noreplace(&src, &dst)?;
            }
            let meta = fs::symlink_metadata(&dst)?;
            let (sec, nsec) = meta
                .modified()
                .ok()
                .map(system_time_to_sec_nsec)
                .unwrap_or((0, 0));
            Ok((sec, nsec, meta_file_id(&meta)))
        })();
        if let Err(ref e) = res {
            let formatted = crate::platform::format_item_error(e, cancel.load(Relaxed));
            if matches!(
                crate::platform::fatal_error_prefix(&formatted),
                Some("ERR_READ_ONLY:" | "ERR_AUTH:")
            ) {
                return Err(anyhow::anyhow!("{formatted}"));
            }
        }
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
                error: crate::platform::format_item_error(&e, false),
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

fn remove_dir_clear_readonly(target: &Path) -> std::io::Result<()> {
    match fs::remove_dir(target) {
        #[cfg(windows)]
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            clear_readonly_windows(target);
            fs::remove_dir(target)
        }
        other => other,
    }
}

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
    host: &dyn PeerHost,
    cancel: &AtomicBool,
    check_policy: &(dyn Fn() -> Result<()> + Sync),
) -> Result<bool> {
    check_policy()?;
    match deletion {
        Deletion::Permanent => {
            let meta = fs::symlink_metadata(target)?;
            if meta.is_dir() && !meta.file_type().is_symlink() {
                match remove_dir_clear_readonly(target) {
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
                match remove_dir_clear_readonly(target) {
                    Ok(()) => Ok(true),
                    Err(e) if e.kind() == std::io::ErrorKind::DirectoryNotEmpty => Ok(false),
                    Err(e) => Err(e.into()),
                }
            } else {
                host.recycle_file(target)
                    .with_context(|| format!("移至远程回收站失败：{}", target.display()))?;
                Ok(true)
            }
        }
        Deletion::Versions => {
            let meta = fs::symlink_metadata(target)?;
            if meta.is_dir() && !meta.file_type().is_symlink() {
                match remove_dir_clear_readonly(target) {
                    Ok(()) => return Ok(true),
                    Err(e) if e.kind() == std::io::ErrorKind::DirectoryNotEmpty => {
                        return Ok(false);
                    }
                    Err(e) => return Err(e.into()),
                }
            }
            if !version_folder.trim().is_empty() {
                // Delegate custom version folders to `archive_custom_and_commit` so deletions
                // inherit symlink-safe segment creation, SecurityPolicy enforcement, Style::Replace
                // atomic rollback, and cross-volume (EXDEV) durable staging.
                archive_custom_and_commit(
                    policy,
                    target,
                    rel_path,
                    version_folder,
                    version_style,
                    timestamp_tag,
                    cancel,
                    check_policy,
                    |src, copied| {
                        if copied {
                            clear_readonly_windows(src);
                            fs::remove_file(src)?;
                        }
                        Ok(())
                    },
                )?;
                return Ok(true);
            }
            let vault_base = root.join(".shadowfilesync").join("versions");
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
            let full_rel = format!(".shadowfilesync/versions/{dest_rel}");
            let mut dest = policy.resolve_rel_nonempty(root, &full_rel, false)?;
            if let Some((parent_rel, _)) = full_rel.rsplit_once('/') {
                let mut cur = root.to_path_buf();
                for seg in parent_rel.split('/') {
                    ensure!(valid_name(seg), "非法的存档目录段：{seg}");
                    cur.push(seg);
                    match fs::symlink_metadata(&cur) {
                        Ok(m) => ensure!(
                            m.is_dir() && !m.file_type().is_symlink(),
                            "存档中间路径不是真实目录（拒绝符号链接穿越）：{}",
                            cur.display()
                        ),
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                            policy.check_forbidden(&cur, &cur)?;
                            policy.check_scope(&cur, &cur)?;
                            match fs::create_dir(&cur) {
                                Ok(()) => {}
                                Err(e2) if e2.kind() == std::io::ErrorKind::AlreadyExists => {
                                    let m = fs::symlink_metadata(&cur)?;
                                    ensure!(
                                        m.is_dir() && !m.file_type().is_symlink(),
                                        "存档中间路径不是真实目录（拒绝符号链接穿越）：{}",
                                        cur.display()
                                    );
                                }
                                Err(e2) => return Err(e2.into()),
                            }
                        }
                        Err(e) => return Err(e.into()),
                    }
                }
                dest = policy.resolve_rel_nonempty(root, &full_rel, false)?;
            }
            let _ = vault_base;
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
                    let cand = policy.resolve_child_in_dir(par, &name, false)?;
                    if fs::symlink_metadata(&cand).is_err() {
                        chosen = Some(cand);
                        break;
                    }
                }
                chosen.context("同一秒内历史版本重名次数过多")?
            } else {
                dest
            };
            if version_style == Style::Replace {
                if let Ok(dm) = fs::symlink_metadata(&dest) {
                    ensure!(
                        dm.is_file() && !dm.file_type().is_symlink(),
                        "版本位置不是普通文件"
                    );
                }
                clear_readonly_windows(&dest);
                clear_readonly_windows(target);
                fs::rename(target, &dest)?;
            } else {
                clear_readonly_windows(target);
                rename_noreplace(target, &dest)?;
            }
            sync_parent_dir_macos(&dest);
            Ok(true)
        }
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn sync_parent_dir_macos(path: &Path) {
    if let Some(parent) = path.parent()
        && let Ok(dir) = File::open(parent)
    {
        // On macOS, try F_FULLFSYNC and fall back to libc::fsync on SMB/NFS/FAT32/exFAT/FUSE mounts.
        let _ = crate::platform::sync_apple_durable(&dir, true);
    }
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn sync_parent_dir_macos(_path: &Path) {}

fn is_cross_device(err: &std::io::Error) -> bool {
    #[cfg(unix)]
    {
        err.raw_os_error() == Some(libc::EXDEV)
    }
    #[cfg(windows)]
    {
        err.raw_os_error() == Some(17) // ERROR_NOT_SAME_DEVICE
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = err;
        false
    }
}

fn copy_file_to_archive_stage(
    src: &Path,
    dst: &Path,
    cancel: &AtomicBool,
    check_policy: &(dyn Fn() -> Result<()> + Sync),
) -> Result<()> {
    let parent = dst.parent().context("无效的存档路径")?;
    let (mut src_f, meta) = open_read_with_meta(src)?;
    crate::platform::prepare_nocache_before_io(&src_f);
    let mut stage = StageFile::in_dir(parent)?;
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        ensure!(!cancel.load(Relaxed), "会话已取消");
        check_policy()?;
        let n = match src_f.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        };
        stage.write_all(&buf[..n])?;
    }
    stage.flush()?;
    drop_page_cache(&src_f);
    let (sec, nsec) = system_time_to_sec_nsec(meta.modified()?);
    let _ = apply_modified(stage.as_file(), sec, nsec);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = apply_unix_mode(stage.as_file(), meta.permissions().mode());
    }
    crate::platform::sync_file_durable(
        stage.as_file(),
        !cfg!(any(target_os = "linux", target_os = "android")),
    )?;
    ensure!(!cancel.load(Relaxed), "会话已取消");
    check_policy()?;
    let sealed = PeerStage::seal(stage, meta.len())?;
    sealed.persist(dst, false)?;
    sync_parent_dir_macos(dst);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn archive_custom_and_commit(
    policy: &SecurityPolicy,
    target: &Path,
    rel: &str,
    version_folder: &str,
    version_style: Style,
    timestamp_tag: &str,
    cancel: &AtomicBool,
    check_policy: &(dyn Fn() -> Result<()> + Sync),
    commit: impl FnOnce(&Path, bool) -> Result<()>,
) -> Result<ArchiveOutcome> {
    let mut vroot = policy.authorize_root(version_folder, false)?;
    if !vroot.exists() {
        // Safely create missing custom version_folder root step-by-step without following symlinks.
        let (ancestor, suffix, anc_meta) = split_existing_ancestor(&vroot)?;
        ensure!(
            anc_meta.is_dir() && !anc_meta.file_type().is_symlink(),
            "自定义版本根目录的上级不是真实目录：{}",
            ancestor.display()
        );
        let mut cur = ancestor.to_path_buf();
        for seg in suffix {
            ensure!(valid_name(&seg), "非法的自定义版本目录段：{seg}");
            cur.push(&seg);
            match fs::symlink_metadata(&cur) {
                Ok(m) => ensure!(
                    m.is_dir() && !m.file_type().is_symlink(),
                    "自定义版本根目录中间路径不是真实目录：{}",
                    cur.display()
                ),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    policy.check_forbidden(&cur, &cur)?;
                    policy.check_scope(&cur, &cur)?;
                    match fs::create_dir(&cur) {
                        Ok(()) => {}
                        Err(e2) if e2.kind() == std::io::ErrorKind::AlreadyExists => {
                            let m = fs::symlink_metadata(&cur)?;
                            ensure!(
                                m.is_dir() && !m.file_type().is_symlink(),
                                "自定义版本根目录中间路径不是真实目录：{}",
                                cur.display()
                            );
                        }
                        Err(e2) => return Err(e2.into()),
                    }
                }
                Err(e) => return Err(e.into()),
            }
        }
        vroot = policy.authorize_root(version_folder, true)?;
    }
    let clean_rel = rel.trim_start_matches('/');
    let dest_rel = match version_style {
        Style::Replace => clean_rel.to_owned(),
        Style::Folder => {
            let tag = validate_timestamp_tag(timestamp_tag)?;
            format!("{tag}/{clean_rel}")
        }
        Style::File => {
            let tag = validate_timestamp_tag(timestamp_tag)?;
            let (parent_rel, file_name) = match clean_rel.rsplit_once('/') {
                Some((p, n)) => (p, n),
                None => ("", clean_rel),
            };
            let p_name = Path::new(file_name);
            let stem = p_name
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("file");
            let ext = p_name.extension().and_then(|s| s.to_str());
            let name = match ext {
                Some(e) => format!("{stem} {tag}.{e}"),
                None => format!("{stem} {tag}"),
            };
            if parent_rel.is_empty() {
                name
            } else {
                format!("{parent_rel}/{name}")
            }
        }
    };
    // Strictly authorize through SecurityPolicy (blocks data_dir overwrite, RestrictedRoots escape,
    // symlink traversal, reserved Windows names, and internal lock collisions).
    let mut dest = policy.resolve_rel_nonempty(&vroot, &dest_rel, false)?;
    if let Some((parent_rel, _)) = dest_rel.rsplit_once('/') {
        let mut cur = vroot.clone();
        for seg in parent_rel.split('/') {
            ensure!(valid_name(seg), "非法的存档目录段：{seg}");
            cur.push(seg);
            match fs::symlink_metadata(&cur) {
                Ok(m) => ensure!(
                    m.is_dir() && !m.file_type().is_symlink(),
                    "存档中间路径不是真实目录（拒绝符号链接穿越）：{}",
                    cur.display()
                ),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    policy.check_forbidden(&cur, &cur)?;
                    policy.check_scope(&cur, &cur)?;
                    match fs::create_dir(&cur) {
                        Ok(()) => {}
                        Err(e2) if e2.kind() == std::io::ErrorKind::AlreadyExists => {
                            let m = fs::symlink_metadata(&cur)?;
                            ensure!(
                                m.is_dir() && !m.file_type().is_symlink(),
                                "存档中间路径不是真实目录（拒绝符号链接穿越）：{}",
                                cur.display()
                            );
                        }
                        Err(e2) => return Err(e2.into()),
                    }
                }
                Err(e) => return Err(e.into()),
            }
        }
        dest = policy.resolve_rel_nonempty(&vroot, &dest_rel, false)?;
    }
    let parent = dest.parent().context("无效的存档路径")?.to_path_buf();
    if version_style != Style::Replace && fs::symlink_metadata(&dest).is_ok() {
        let stem = dest
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("file");
        let ext = dest.extension().and_then(|s| s.to_str());
        let mut chosen = None;
        for n in 1u32..=999 {
            let name = match ext {
                Some(e) => format!("{stem} ({n}).{e}"),
                None => format!("{stem} ({n})"),
            };
            let cand = policy.resolve_child_in_dir(&parent, &name, false)?;
            if fs::symlink_metadata(&cand).is_err() {
                chosen = Some(cand);
                break;
            }
        }
        dest = chosen.context("同一秒内历史版本重名次数过多")?;
    }

    ensure!(!cancel.load(Relaxed), "会话已取消");
    check_policy()?;
    let previous = if version_style == Style::Replace && dest.try_exists()? {
        ensure!(
            fs::symlink_metadata(&dest)?.is_file(),
            "版本位置不是普通文件"
        );
        let dir = tempfile::Builder::new()
            .prefix(".shadow-")
            .suffix(".sfs_tmp")
            .tempdir_in(&parent)?;
        let old = dir.path().join("previous");
        clear_readonly_windows(&dest);
        rename_noreplace(&dest, &old)?;
        Some((dir.keep(), old))
    } else {
        None
    };

    let mut outcome = ArchiveOutcome::default();
    let result = match rename_noreplace(target, &dest) {
        Ok(()) => {
            sync_parent_dir_macos(&dest);
            if let Err(error) = commit(target, false) {
                rename_noreplace(&dest, target).with_context(|| {
                    format!("提交失败，原件保存在 {}：{error:#}", dest.display())
                })?;
                Err(error)
            } else {
                Ok(())
            }
        }
        Err(e) if is_cross_device(&e) => (|| -> Result<()> {
            // Cross-volume version folder: stage durable copy to archive first, then atomically replace target!
            // Wrapped in IIFE so any copy error still falls through to restore `previous` on Style::Replace!
            copy_file_to_archive_stage(target, &dest, cancel, check_policy)?;
            ensure!(!cancel.load(Relaxed), "会话已取消");
            check_policy()?;
            clear_readonly_windows(target);
            if let Err(error) = commit(target, true) {
                clear_readonly_windows(&dest);
                let _ = fs::remove_file(&dest);
                return Err(error);
            }
            Ok(())
        })(),
        Err(e) => Err(e.into()),
    };

    if let Some((dir, old)) = previous {
        if result.is_err() {
            clear_readonly_windows(&old);
            rename_noreplace(&old, &dest)
                .with_context(|| format!("回滚失败，旧版本保存在 {}", old.display()))?;
        } else {
            clear_readonly_windows(&old);
            if let Err(e) = fs::remove_file(&old) {
                outcome.warning = format!("清理旧版本失败 {}：{e}", old.display());
            }
        }
        let _ = fs::remove_dir(dir);
    }
    result?;
    Ok(outcome)
}

#[derive(Default)]
pub struct ArchiveOutcome {
    pub receipt: Option<ArchiveReceipt>,
    pub warning: String,
}

fn move_and_commit(
    target: &Path,
    backup: &Path,
    commit: impl FnOnce(&Path) -> Result<()>,
) -> Result<()> {
    rename_noreplace(target, backup)?;
    if let Err(error) = commit(target) {
        rename_noreplace(backup, target)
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
    check_policy: &(dyn Fn() -> Result<()> + Sync),
    commit: impl FnOnce(&Path) -> Result<()>,
) -> Result<ArchiveOutcome> {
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
        let mut candidate = remote_archive(path, style, &time)?;
        if style == Style::Replace {
            let mut prefix = PathBuf::new();
            for part in candidate.components() {
                prefix.push(part);
                let wire = prefix.to_string_lossy().replace('\\', "/");
                let part = policy.resolve_rel_nonempty(root, &wire, false)?;
                match fs::symlink_metadata(part) {
                    Ok(meta) if meta.is_dir() == (prefix == candidate) => {
                        candidate = Path::new(".shadowfilesync/versions/.shadowfilesync")
                            .join(replace_path(path, true));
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
    let parent_rel = parent
        .strip_prefix(root)
        .context("无效的存档相对路径")?
        .to_string_lossy()
        .replace('\\', "/");
    policy.create_dir_all_nofollow(root, &parent_rel)?;
    let digest = check_expectation_for_archive(
        expected,
        &target,
        retain && style != Style::Replace,
        Some(cancel),
        Some(check_policy),
    )?;
    ensure!(!cancel.load(Relaxed), "操作已取消");
    check_policy()?;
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
            clear_readonly_windows(&old);
            rename_noreplace(&old, &backup)
                .with_context(|| format!("回滚失败，旧版本保存在 {}", old.display()))?;
        } else {
            clear_readonly_windows(&old);
            if let Err(e) = fs::remove_file(&old) {
                outcome.warning = format!("清理旧版本失败 {}：{e}", old.display());
            }
        }
        let _ = fs::remove_dir(dir);
    }
    result?;
    Ok(outcome)
}

pub fn batch_delete(
    policy: &SecurityPolicy,
    req: &BatchDeleteReq,
    host: &dyn PeerHost,
    cancel: &AtomicBool,
    refresh_policy: &(dyn Fn() -> Result<Option<Arc<SecurityPolicy>>> + Sync),
) -> Result<Vec<BatchOpOutcome>> {
    policy.require_writable()?;
    let root = policy.authorize_root(&req.root_path, true)?;
    let mut live_policy: Option<Arc<SecurityPolicy>> = None;
    let mut out = Vec::with_capacity(req.items.len());
    let mut stopped = false;
    for item in &req.items {
        if let Some(updated) = refresh_policy()? {
            live_policy = Some(updated);
        }
        let cur_policy = live_policy.as_deref().unwrap_or(policy);
        let mut archive = ArchiveOutcome::default();
        let res = (|| -> Result<bool> {
            ensure!(!stopped, "前一项删除失败，已停止本批操作");
            ensure!(!cancel.load(Relaxed), "会话已取消");
            let target = cur_policy.resolve_rel_nonempty(&root, &item.rel_path, true)?;
            cur_policy.check_not_ancestor_of_data_dir(&target)?;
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
                return match remove_dir_clear_readonly(&target) {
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
                let check_pol_ok = || refresh_policy().map(|_| ());
                let custom_vf = req.version_folder.trim();
                if req.deletion == Deletion::Versions && custom_vf.is_empty() {
                    archive = archive_and_commit(
                        cur_policy,
                        &root,
                        &item.rel_path,
                        &expected,
                        req.version_style,
                        &req.timestamp_tag,
                        req.retain,
                        cancel,
                        &check_pol_ok,
                        |_| Ok(()),
                    )?;
                    return Ok(true);
                }
                check_expectation_path_cancel_policy(&expected, &target, cancel, &check_pol_ok)
                    .with_context(|| format!("待删除远程文件已发生变化：{}", item.rel_path))?;
            }
            ensure!(!cancel.load(Relaxed), "会话已取消");
            let check_pol_ok = || refresh_policy().map(|_| ());
            check_pol_ok()?;
            archive_or_trash_file(
                cur_policy,
                &root,
                &target,
                &item.rel_path,
                req.deletion,
                &req.version_folder,
                req.version_style,
                &req.timestamp_tag,
                host,
                cancel,
                &check_pol_ok,
            )
        })();
        if let Err(ref e) = res {
            let formatted = crate::platform::format_item_error(e, cancel.load(Relaxed));
            if matches!(
                crate::platform::fatal_error_prefix(&formatted),
                Some("ERR_READ_ONLY:" | "ERR_AUTH:")
            ) {
                return Err(anyhow::anyhow!("{formatted}"));
            }
        }
        if !req.continue_on_error || cancel.load(Relaxed) {
            stopped |= res.is_err();
        }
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
                error: crate::platform::format_item_error(&e, cancel.load(Relaxed)),
                published_mtime_sec: 0,
                published_mtime_nsec: 0,
                published_file_id: 0,
            },
        });
    }
    Ok(out)
}

/// Apply sanitized Unix file mode bits on platforms/filesystems that support it.
/// Gracefully skips Android/iOS/Windows and non-POSIX filesystems (FAT32/exFAT/FUSE).
pub fn apply_unix_mode(file: &File, mode: u32) -> Result<()> {
    #[cfg(all(unix, not(any(target_os = "android", target_os = "ios"))))]
    {
        use std::os::unix::fs::PermissionsExt;
        let bits = if mode != 0 { mode & 0o777 } else { 0o644 };
        match file.set_permissions(fs::Permissions::from_mode(bits)) {
            Ok(()) => {}
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::Unsupported
                ) => {}
            Err(e) => return Err(e.into()),
        }
    }
    #[cfg(any(not(unix), target_os = "android", target_os = "ios"))]
    let _ = (file, mode);
    Ok(())
}

/// Apply modified timestamp, tolerating EPERM/ENOSYS on Android FUSE / external SD cards
/// (caller reads back actual post-write `mtime` from `StageFile` metadata into `FileReceipt`).
pub fn apply_modified(file: &File, mtime_sec: i64, mtime_nsec: u32) -> Result<()> {
    let target = sec_nsec_to_system_time(mtime_sec, mtime_nsec);
    match file.set_modified(target) {
        Ok(()) => Ok(()),
        #[cfg(any(target_os = "android", target_os = "ios"))]
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::Unsupported
            ) =>
        {
            Ok(())
        }
        Err(e) => Err(e.into()),
    }
}

pub fn verify_stream_stage(file: &mut File, data: &[u8]) -> Result<()> {
    drop_page_cache(file);
    file.rewind()?;
    let mut buffer = [0; 16 * 1024];
    for part in data.chunks(buffer.len()) {
        file.read_exact(&mut buffer[..part.len()])?;
        ensure!(&buffer[..part.len()] == part, "小文件写入后校验失败");
    }
    ensure!(file.read(&mut [0])? == 0, "小文件写入后长度不一致");
    Ok(())
}

pub fn verify_file_stage(
    file: &mut File,
    size: u64,
    digest: [u8; 16],
    cancel: &AtomicBool,
) -> Result<()> {
    verify_file_stage_until(file, size, digest, || cancel.load(Relaxed))
}

pub fn verify_file_stage_until(
    file: &mut File,
    size: u64,
    digest: [u8; 16],
    should_stop: impl Fn() -> bool,
) -> Result<()> {
    drop_page_cache(file);
    file.rewind()?;
    let (stored, _) = peer_hash(file, size, false, |_| {
        ensure!(!should_stop(), "会话已取消");
        Ok(())
    })?;
    ensure!(stored == digest, "远程文件写入后校验失败");
    drop_page_cache(file);
    Ok(())
}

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

    pub fn file(&self) -> &File {
        self.tmp.as_file()
    }

    pub fn file_mut(&mut self) -> &mut File {
        self.tmp.as_file_mut()
    }

    pub fn persist(self, dst: &Path, replace: bool) -> Result<()> {
        self.tmp
            .persist_checked(dst, replace, &self.meta)
            .with_context(|| format!("提交文件失败：{}", dst.display()))
    }
}

pub fn stage_handle_budget() -> usize {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        let limit = unsafe { libc::sysconf(libc::_SC_OPEN_MAX) };
        (usize::try_from(limit).unwrap_or(1024) / 24).clamp(1, 64)
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        12
    }
}

pub struct StagedFile<T> {
    _space: crate::client::CreditSpace,
    pub file: StreamFile,
    pub stage: Result<Option<(PeerStage, T)>>,
}

pub fn stage_stream<T: Send>(
    input: crate::client::IncomingFiles,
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
                        apply_modified(tmp.as_file(), file.mtime_sec, file.mtime_nsec)?;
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

/// Whether the filesystem at `path` supports a true volume-wide `syncfs()` barrier that durably
/// flushes all dirty file data and metadata across subdirectories.
/// - Linux: always true (`syncfs()` flushes the entire filesystem and propagates errors).
/// - Android: probed once per root (`syncfs()` succeeds on native storage, may be denied on FUSE).
/// - Windows / macOS: false (`FlushVolumes` / directory `F_FULLFSYNC` does not flush closed files'
///   dirty data pages, so brand-new small files must still be durably flushed before publish).
pub fn supports_volume_syncfs(path: &Path) -> bool {
    #[cfg(target_os = "linux")]
    {
        let _ = path;
        true
    }
    #[cfg(target_os = "android")]
    {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        use std::sync::OnceLock;
        static CACHE: OnceLock<Mutex<HashMap<u64, bool>>> = OnceLock::new();
        let Ok(meta) = fs::metadata(path) else {
            return false;
        };
        let dev = meta.dev();
        let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        if let Some(&cached) = cache.lock_ok().get(&dev) {
            return cached;
        }
        let ok = File::options()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(path)
            .ok()
            .is_some_and(|dir| rustix::fs::syncfs(&dir).is_ok());
        cache.lock_ok().insert(dev, ok);
        ok
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        let _ = path;
        false
    }
}

pub fn publish_ready<T: Send, R: Send>(
    files: Vec<StagedFile<T>>,
    verify: bool,
    flush_before_publish: bool,
    publish: impl Fn(&StreamFile, PeerStage, T) -> Result<R> + Sync,
) -> Vec<(u32, Result<R>)> {
    #[cfg(target_os = "linux")]
    let flushed: std::result::Result<(), std::io::Error> = (|| {
        use std::os::unix::fs::MetadataExt;
        if verify || flush_before_publish {
            let mut volumes = std::collections::HashSet::new();
            for entry in &files {
                if let Ok(Some((stage, _))) = &entry.stage
                    && volumes.insert(stage.meta.dev())
                {
                    rustix::fs::syncfs(stage.tmp.as_file()).map_err(std::io::Error::from)?;
                }
            }
        }
        Ok(())
    })();
    #[cfg(target_os = "android")]
    let android_volume_synced = if files.len() > 1 && (verify || flush_before_publish) {
        use std::os::unix::fs::MetadataExt;
        let mut volumes = std::collections::HashSet::new();
        let mut ok = true;
        for entry in &files {
            if let Ok(Some((stage, _))) = &entry.stage
                && volumes.insert(stage.meta.dev())
                && rustix::fs::syncfs(stage.tmp.as_file()).is_err()
            {
                ok = false;
                break;
            }
        }
        ok
    } else {
        false
    };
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
                return Err(anyhow::Error::new(crate::platform::clone_io_error(e))
                    .context("落盘失败，未提交文件"));
            }
            #[cfg(target_os = "android")]
            if !android_volume_synced {
                sync_file_durable(stage.tmp.as_file(), verify || flush_before_publish)?;
            }
            #[cfg(not(any(target_os = "linux", target_os = "android")))]
            sync_file_durable(stage.tmp.as_file(), true)?;
            if verify {
                verify_stream_stage(stage.tmp.as_file_mut(), file.data())?;
            }
            publish(file, stage, target)
        })();
        Some((file.op_id, outcome))
    };
    if files.len() == 1 || (cfg!(target_os = "linux") && !verify && !flush_before_publish) {
        files.into_iter().filter_map(finish).collect()
    } else {
        files.into_par_iter().filter_map(finish).collect()
    }
}

pub type Publication = (i64, u32, u64, ArchiveOutcome);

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
    host: &dyn PeerHost,
    cancel: &AtomicBool,
    check_policy: &(dyn Fn() -> Result<()> + Sync),
) -> Result<Publication> {
    publish_stage_inner(
        policy,
        root,
        None,
        rel,
        tmp,
        replace,
        expected,
        deletion,
        version_folder,
        version_style,
        timestamp_tag,
        retain,
        host,
        cancel,
        check_policy,
    )
}

/// Fast O(1)-syscall publish variant using a pre-validated canonical parent directory
/// from `TransferOpen`'s `resolved_dirs` table instead of re-walking every ancestor via `lstat`.
#[allow(clippy::too_many_arguments)]
pub fn publish_stage_in_dir(
    policy: &SecurityPolicy,
    root: &Path,
    canon_parent: &Path,
    name: &str,
    rel: &str,
    tmp: PeerStage,
    replace: bool,
    expected: Option<&FileExpectation>,
    deletion: Deletion,
    version_folder: &str,
    version_style: Style,
    timestamp_tag: &str,
    retain: bool,
    host: &dyn PeerHost,
    cancel: &AtomicBool,
    check_policy: &(dyn Fn() -> Result<()> + Sync),
) -> Result<Publication> {
    publish_stage_inner(
        policy,
        root,
        Some((canon_parent, name)),
        rel,
        tmp,
        replace,
        expected,
        deletion,
        version_folder,
        version_style,
        timestamp_tag,
        retain,
        host,
        cancel,
        check_policy,
    )
}

#[allow(clippy::too_many_arguments)]
fn publish_stage_inner(
    policy: &SecurityPolicy,
    root: &Path,
    fast_child: Option<(&Path, &str)>,
    rel: &str,
    tmp: PeerStage,
    replace: bool,
    expected: Option<&FileExpectation>,
    deletion: Deletion,
    version_folder: &str,
    version_style: Style,
    timestamp_tag: &str,
    retain: bool,
    host: &dyn PeerHost,
    cancel: &AtomicBool,
    check_policy: &(dyn Fn() -> Result<()> + Sync),
) -> Result<Publication> {
    policy.require_writable()?;
    check_policy()?;
    ensure!(
        replace == expected.is_some(),
        "缺少覆盖目标的预览信息或上传方式不一致"
    );
    let (sec, nsec) = system_time_to_sec_nsec(tmp.meta.modified()?);
    let file_id = meta_file_id(&tmp.meta);
    // Only pre-verify sealed stage before destructive archive/recycle moves;
    // `tmp.persist()` already executes `check_sealed` atomically for direct/permanent publishes.
    if replace && deletion != Deletion::Permanent {
        tmp.check()?;
    }
    let custom_vf = version_folder.trim();
    if let Some(expected) = expected
        && deletion == Deletion::Versions
        && custom_vf.is_empty()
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
            check_policy,
            |dst| {
                tmp.persist(dst, false)?;
                sync_parent_dir_macos(dst);
                host.on_file_published(dst);
                Ok(())
            },
        )?;
        return Ok((sec, nsec, file_id, outcome));
    }
    let target = if let Some((parent, name)) = fast_child {
        policy.resolve_child_in_dir(parent, name, false)?
    } else {
        policy.resolve_rel_nonempty(root, rel, false)?
    };
    if let Some(expected) = expected {
        check_expectation_path_cancel_policy(expected, &target, cancel, check_policy)
            .with_context(|| format!("覆盖目标已改变：{rel}"))?;
    }
    ensure!(!cancel.load(Relaxed), "会话已取消");
    check_policy()?;
    let mut outcome = ArchiveOutcome::default();
    if replace && deletion == Deletion::Recycle {
        let mut opt_tmp = Some(tmp);
        if host.try_atomic_recycle_replace(&target, &mut |dst| {
            let stage = opt_tmp.take().context("内部暂存句柄丢失")?;
            stage.persist(dst, false)?;
            sync_parent_dir_macos(dst);
            host.on_file_published(dst);
            Ok(())
        })? {
            return Ok((sec, nsec, file_id, outcome));
        }
        let tmp = opt_tmp.context("内部暂存句柄丢失")?;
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
            sync_parent_dir_macos(dst);
            host.on_file_published(dst);
            Ok(())
        });
        if result.is_ok()
            && let Err(error) = host.recycle_file(&backup)
        {
            outcome.warning = format!("移至远程回收站失败 {}：{error}", backup.display());
        }
        let _ = fs::remove_dir(dir);
        result?;
        return Ok((sec, nsec, file_id, outcome));
    }
    if replace && deletion == Deletion::Versions && !custom_vf.is_empty() {
        let outcome = archive_custom_and_commit(
            policy,
            &target,
            rel,
            custom_vf,
            version_style,
            timestamp_tag,
            cancel,
            check_policy,
            |dst, overwrite| {
                tmp.persist(dst, overwrite)?;
                sync_parent_dir_macos(dst);
                host.on_file_published(dst);
                Ok(())
            },
        )?;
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
            host,
            cancel,
            check_policy,
        )?;
    }
    tmp.persist(&target, overwrite)?;
    sync_parent_dir_macos(&target);
    host.on_file_published(&target);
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
            #[cfg(target_os = "android")]
            {
                use std::os::unix::fs::OpenOptionsExt;
                if let Ok(dir) = File::options()
                    .read(true)
                    .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
                    .open(&root)
                {
                    match rustix::fs::syncfs(&dir) {
                        Ok(()) => {}
                        Err(
                            rustix::io::Errno::NOSYS
                            | rustix::io::Errno::PERM
                            | rustix::io::Errno::ACCESS
                            | rustix::io::Errno::INVAL
                            | rustix::io::Errno::OPNOTSUPP,
                        ) => {}
                        Err(e) => return Err(e.into()),
                    }
                }
            }
            #[cfg(any(target_os = "macos", target_os = "ios"))]
            {
                let dir = File::open(&root)?;
                crate::platform::sync_apple_durable(&dir, true)?;
            }
            #[cfg(all(
                unix,
                not(any(
                    target_os = "linux",
                    target_os = "android",
                    target_os = "macos",
                    target_os = "ios"
                ))
            ))]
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

pub fn compute_delta_signatures(
    path: &Path,
    block_size: u32,
    cancel: &AtomicBool,
    check_policy: &(dyn Fn() -> Result<()> + Sync),
) -> Result<DeltaSigResp> {
    check_policy()?;
    let bs = block_size.clamp(16 * 1024, 1024 * 1024) as usize;
    let (mut f, meta) = open_read_with_meta(path)?;
    crate::platform::prepare_nocache_before_io(&f);
    let len = meta.len();
    let count = len.div_ceil(bs as u64);
    ensure!(count <= 250_000, "文件过大，改用完整传输");
    let count = count as usize;
    let mut hashes = Vec::with_capacity(count);
    let mut buf = vec![0u8; bs];
    let mut remaining = len;
    while remaining != 0 {
        ensure!(!cancel.load(Relaxed), "会话已取消");
        check_policy()?;
        let n = remaining.min(bs as u64) as usize;
        f.read_exact(&mut buf[..n])?;
        hashes.push(XxHash3_128::oneshot(&buf[..n]).to_le_bytes());
        remaining -= n as u64;
    }
    ensure!(f.read(&mut [0])? == 0, "差分读取期间文件变大");
    drop_page_cache(&f);
    Ok(DeltaSigResp {
        file_size: len,
        block_size: bs as u32,
        block_hashes: hashes,
    })
}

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

        if pending_lit_bytes >= 1024 * 1024
            || ops.len() >= 128
            || matches!(ops.last(), Some(DeltaOp::CopyOld { len, .. }) if *len >= 8 * 1024 * 1024)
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

#[allow(clippy::too_many_arguments)]
pub fn apply_delta_ops(
    old_file: &mut File,
    dst_file: &mut File,
    ops: &[DeltaOp<'_>],
    hasher: &mut XxHash3_128,
    written: &mut u64,
    max_size: u64,
    copy_buf: &mut Vec<u8>,
    cancel: &AtomicBool,
    mut on_written: impl FnMut(&[u8]),
) -> Result<()> {
    for op in ops {
        ensure!(!cancel.load(Relaxed), "会话已取消");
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
                    ensure!(!cancel.load(Relaxed), "会话已取消");
                    let take = rem.min(copy_buf.len());
                    old_file.read_exact(&mut copy_buf[..take])?;
                    dst_file.write_all(&copy_buf[..take])?;
                    hasher.write(&copy_buf[..take]);
                    on_written(&copy_buf[..take]);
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
                on_written(data);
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
    #[cfg(all(unix, not(any(target_os = "android", target_os = "ios"))))]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.is_dir() || (meta.is_file() && meta.nlink() == 1) {
            meta.ino()
        } else {
            0
        }
    }
    #[cfg(any(not(unix), target_os = "android", target_os = "ios"))]
    {
        let _ = meta;
        0
    }
}
