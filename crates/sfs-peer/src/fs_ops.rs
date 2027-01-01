//! Cross-platform peer-side local filesystem operations: secure path authorization,
//! volume & quick-location enumeration (Linux, macOS, Windows, Android, iOS), fast parallel
//! tree scanning, batch hashing, atomic staging & publication, block-level delta sync,
//! remote trash/versioning, and volume flush.
use crate::host::PeerHost;
pub use crate::platform::clear_readonly_windows;
use crate::platform::sync_file_durable;
use crate::platform::{
    MutexExt, StageFile, drop_page_cache, open_read_with_meta, peer_hash, rename_noreplace,
};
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
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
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

/// Unified predicate for ShadowFileSync / FreeFileSync internal sync metadata, lock, and
/// staging files/directories (`.shadowfilesync`, `.shadowfilesync-peer.lock`, `*.ffs_db`,
/// `*.ffs_lock`, `*.ffs_tmp`, `*.sfs_tmp`, case-insensitive) matching Desktop
/// `src/engine/filter.rs::internal`.
pub(crate) fn is_internal_sync_name(name: &str) -> bool {
    name.eq_ignore_ascii_case(".shadowfilesync")
        || is_internal_lock_name(name)
        || Path::new(name)
            .extension()
            .and_then(|s| s.to_str())
            .is_some_and(|ext| {
                ext.eq_ignore_ascii_case("ffs_db")
                    || ext.eq_ignore_ascii_case("ffs_lock")
                    || ext.eq_ignore_ascii_case("ffs_tmp")
                    || ext.eq_ignore_ascii_case("sfs_tmp")
            })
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
        let data_dir_canon = data_dir.canonicalize().unwrap_or_else(|_| data_dir.clone());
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
            !path_starts_with_os(data_canon, &path_canon) && !path_starts_with_os(data_canon, path),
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
            ensure!(
                allowed,
                "ERR_AUTH: 目标目录不在远程设备允许访问的共享范围内"
            );
        }
        Ok(())
    }

    /// Fast O(1)-syscall leaf resolution inside a pre-validated canonical parent directory
    /// for callers that immediately open with `open_read_with_meta` (`O_NOFOLLOW`), skipping
    /// the redundant `symlink_metadata` syscall on every downloaded file.
    pub fn resolve_child_for_nofollow_open(&self, canon_dir: &Path, name: &str) -> Result<PathBuf> {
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
        if leaf_is_symlink && let Ok(canon) = cur.canonicalize() {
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
                Err(e) => {
                    return Err(e).with_context(|| format!("无法访问路径：{}", cur.display()));
                }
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

pub fn collect_roots(
    policy: &SecurityPolicy,
    device_name: &str,
    host: &dyn PeerHost,
) -> GetRootsResp {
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

#[cfg(any(
    target_os = "android",
    target_os = "linux",
    target_os = "macos",
    windows
))]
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

#[cfg(not(any(
    target_os = "android",
    target_os = "linux",
    target_os = "macos",
    windows
)))]
fn enumerate_volumes(_host: &dyn PeerHost) -> Vec<VolumeEntry> {
    Vec::new()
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

    let rd =
        fs::read_dir(&dir).with_context(|| format!("无权限或无法读取目录：{}", dir.display()))?;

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
    ensure!(
        !name.trim().is_empty() && valid_name(name),
        "文件夹名称无效：{name}"
    );
    // Validate through SecurityPolicy so forbidden lock names, data_dir, and scope are enforced.
    let target = policy.resolve_child_in_dir(&parent, name, false)?;
    fs::create_dir(&target).with_context(|| format!("创建远程目录失败：{}", target.display()))?;
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    sync_parent_dir_checked(&target)?;
    let created_path = SecurityPolicy::to_wire_path(&target);
    Ok(MkdirResp { created_path })
}

// --- ProbeRoot & Capabilities ---

pub fn detect_root_capabilities(dir: &Path) -> RootCapabilities {
    #[cfg(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "android",
        windows
    ))]
    let mut caps = RootCapabilities::default();
    #[cfg(not(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "android",
        windows
    )))]
    let caps = {
        let _ = dir;
        RootCapabilities::default()
    };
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
                        let cs =
                            unsafe { libc::pathconf(cpath.as_ptr(), libc::_PC_CASE_SENSITIVE) };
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
                let end = fs_name
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(fs_name.len());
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
            let name = match entry.file_name().into_string() {
                Ok(n) => n,
                Err(os_name) => {
                    entries.push(ScanEntry {
                        name: os_name.to_string_lossy().into_owned(),
                        flags: SCAN_FLAG_SCAN_ERROR,
                        size: 0,
                        mtime_sec: 0,
                        mtime_nsec: 0,
                        file_id: 0,
                        link_target: None,
                        reason: Some(format!(
                            "远程文件名无法用 UTF-8 表示：{}",
                            entry.path().display()
                        )),
                    });
                    continue;
                }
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
                        if !non_recursive && let Some(limit) = filter.read_limit(&name, meta.len())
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
                                check_expectation_metadata(
                                    &expected,
                                    &fs::symlink_metadata(path)?,
                                )?;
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
            ensure!(
                !cancel.load(Relaxed) && !op_cancel.load(Relaxed),
                "操作已取消"
            );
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
                let Some(name) = name.to_str() else {
                    continue;
                };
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

enum BatchParentState {
    Exists(PathBuf),
    Missing(PathBuf),
    Invalid(String),
}

fn resolve_batch_parent_dir(
    policy: &SecurityPolicy,
    root: &Path,
    parent_rel: &str,
) -> BatchParentState {
    if parent_rel.chars().any(char::is_control) {
        return BatchParentState::Invalid("相对路径包含控制字符".into());
    }
    if parent_rel.is_empty() {
        return BatchParentState::Exists(root.to_owned());
    }
    let near_data_dir = path_starts_with_os(&policy.data_dir_canon, root);
    let mut cur = PathBuf::with_capacity(root.as_os_str().len() + 1 + parent_rel.len());
    cur.push(root);
    let mut missing = false;
    for part in parent_rel.split('/') {
        if !valid_name(part) {
            return BatchParentState::Invalid(format!("非法的相对路径段：{part}"));
        }
        cur.push(part);
        if !missing {
            match fs::symlink_metadata(&cur) {
                Ok(meta) => {
                    if !meta.is_dir() || meta.file_type().is_symlink() {
                        return BatchParentState::Invalid(format!(
                            "中间路径不是真实目录（拒绝符号链接穿越）：{}",
                            cur.display()
                        ));
                    }
                    if near_data_dir {
                        if is_same_fs_object(&cur, &policy.data_dir_canon) {
                            return BatchParentState::Invalid(
                                "拒绝访问 ShadowFileSync 内部配置目录".into(),
                            );
                        }
                        if let Ok(canon) = cur.canonicalize()
                            && let Err(e) = policy.check_forbidden(&canon, &canon)
                        {
                            return BatchParentState::Invalid(format!("{e:#}"));
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    missing = true;
                }
                Err(e) => {
                    return BatchParentState::Invalid(format!(
                        "无法访问路径：{}：{e}",
                        cur.display()
                    ));
                }
            }
        }
    }
    if let Err(e) = policy
        .check_forbidden(&cur, &cur)
        .and_then(|()| policy.check_scope(&cur, &cur))
    {
        return BatchParentState::Invalid(format!("{e:#}"));
    }
    if missing {
        BatchParentState::Missing(cur)
    } else {
        BatchParentState::Exists(cur)
    }
}

pub fn batch_validate(
    policy: &SecurityPolicy,
    req: &BatchValidateReq,
    cancel: &AtomicBool,
    check_policy: &(dyn Fn() -> Result<()> + Sync),
) -> Result<BatchValidateResp> {
    check_policy()?;
    let root = policy.authorize_root(&req.root_path, true)?;
    let near_data_dir = path_starts_with_os(&policy.data_dir_canon, &root);

    // Pre-validate every unique parent directory once per batch (matching TransferOpen's
    // `resolved_dirs` cache) so parallel leaf checks perform at most one `symlink_metadata`.
    let mut resolved_parents: HashMap<&str, BatchParentState> = HashMap::new();
    for item in &req.items {
        if cancel.load(Relaxed) {
            break;
        }
        if item.rel_path.is_empty() {
            continue;
        }
        let parent_rel = match item.rel_path.rsplit_once('/') {
            Some((p, _)) => p,
            None => "",
        };
        resolved_parents
            .entry(parent_rel)
            .or_insert_with(|| resolve_batch_parent_dir(policy, &root, parent_rel));
    }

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
            if item.rel_path.chars().any(char::is_control) {
                return Some(ValidateMismatch {
                    op_id: item.op_id,
                    reason: "相对路径包含控制字符".into(),
                });
            }
            let (full, parent_missing) = if item.rel_path.is_empty() {
                (root.clone(), false)
            } else {
                let (parent_rel, leaf) = match item.rel_path.rsplit_once('/') {
                    Some((p, f)) => (p, f),
                    None => ("", item.rel_path.as_str()),
                };
                if !valid_name(leaf) {
                    return Some(ValidateMismatch {
                        op_id: item.op_id,
                        reason: format!("非法的相对路径段：{leaf}"),
                    });
                }
                match resolved_parents.get(parent_rel) {
                    Some(BatchParentState::Exists(dir)) => {
                        let candidate = dir.join(leaf);
                        if let Err(e) = policy
                            .check_forbidden(&candidate, &candidate)
                            .and_then(|()| policy.check_scope(&candidate, &candidate))
                        {
                            return Some(ValidateMismatch {
                                op_id: item.op_id,
                                reason: format!("{e:#}"),
                            });
                        }
                        (candidate, false)
                    }
                    Some(BatchParentState::Missing(dir)) => {
                        let candidate = dir.join(leaf);
                        if let Err(e) = policy
                            .check_forbidden(&candidate, &candidate)
                            .and_then(|()| policy.check_scope(&candidate, &candidate))
                        {
                            return Some(ValidateMismatch {
                                op_id: item.op_id,
                                reason: format!("{e:#}"),
                            });
                        }
                        (candidate, true)
                    }
                    Some(BatchParentState::Invalid(reason)) => {
                        return Some(ValidateMismatch {
                            op_id: item.op_id,
                            reason: reason.clone(),
                        });
                    }
                    None => match policy.resolve_rel(&root, &item.rel_path, true) {
                        Ok(p) => (p, false),
                        Err(e) => {
                            return Some(ValidateMismatch {
                                op_id: item.op_id,
                                reason: format!("{e:#}"),
                            });
                        }
                    },
                }
            };
            if let Some(hash) = item.expected_hash {
                if parent_missing {
                    return Some(ValidateMismatch {
                        op_id: item.op_id,
                        reason: "远程文件已改变或无法读取，请重新比较：路径不存在".into(),
                    });
                }
                if near_data_dir {
                    if is_same_fs_object(&full, &policy.data_dir_canon) {
                        return Some(ValidateMismatch {
                            op_id: item.op_id,
                            reason: "拒绝访问 ShadowFileSync 内部配置目录".into(),
                        });
                    }
                    if let Ok(canon) = full.canonicalize()
                        && let Err(e) = policy.check_forbidden(&canon, &canon)
                    {
                        return Some(ValidateMismatch {
                            op_id: item.op_id,
                            reason: format!("{e:#}"),
                        });
                    }
                }
                let file = FileExpectation {
                    size: item.expect_size,
                    mtime_sec: item.expect_mtime_sec,
                    mtime_nsec: item.expect_mtime_nsec,
                    file_id: item.expected_file_id,
                    hash: Some(hash),
                };
                return match check_expectation_path_cancel_policy(
                    &file,
                    &full,
                    cancel,
                    check_policy,
                ) {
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
            if parent_missing {
                return if item.expect_exists {
                    Some(ValidateMismatch {
                        op_id: item.op_id,
                        reason: "远程文件或目录已消失，请重新比较".into(),
                    })
                } else {
                    None
                };
            }
            match fs::symlink_metadata(&full) {
                Ok(m) => {
                    if near_data_dir {
                        if is_same_fs_object(&full, &policy.data_dir_canon) {
                            return Some(ValidateMismatch {
                                op_id: item.op_id,
                                reason: "拒绝访问 ShadowFileSync 内部配置目录".into(),
                            });
                        }
                        if let Ok(canon) = full.canonicalize()
                            && let Err(e) = policy.check_forbidden(&canon, &canon)
                        {
                            return Some(ValidateMismatch {
                                op_id: item.op_id,
                                reason: format!("{e:#}"),
                            });
                        }
                    }
                    if m.file_type().is_symlink()
                        && let Ok(canon) = full.canonicalize()
                        && let Err(e) = policy
                            .check_forbidden(&canon, &canon)
                            .and_then(|()| policy.check_scope(&canon, &canon))
                    {
                        return Some(ValidateMismatch {
                            op_id: item.op_id,
                            reason: format!("{e:#}"),
                        });
                    }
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
                        if (!item.expect_symlink && (!m.is_file() || m.len() != item.expect_size))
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
    let mut fatal_error: Option<String> = None;
    for (op_id, rel) in &req.rel_dirs {
        if let Some(err) = &fatal_error {
            out.push(BatchOpOutcome {
                archive: None,
                op_id: *op_id,
                ok: false,
                skipped: false,
                error: err.clone(),
                published_mtime_sec: 0,
                published_mtime_nsec: 0,
                published_file_id: 0,
            });
            continue;
        }
        if let Err(e) = check_policy() {
            if out.is_empty() {
                return Err(e);
            }
            let formatted = crate::platform::format_item_error(&e, false);
            out.push(BatchOpOutcome {
                archive: None,
                op_id: *op_id,
                ok: false,
                skipped: false,
                error: formatted.clone(),
                published_mtime_sec: 0,
                published_mtime_nsec: 0,
                published_file_id: 0,
            });
            fatal_error = Some(formatted);
            continue;
        }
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
            if let Some(prefix) = crate::platform::fatal_error_prefix(&formatted) {
                if out.is_empty() && matches!(prefix, "ERR_READ_ONLY:" | "ERR_AUTH:") {
                    return Err(anyhow::anyhow!("{formatted}"));
                }
                fatal_error = Some(formatted);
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
    let mut fatal_error: Option<String> = None;
    for item in &req.items {
        if let Some(err) = &fatal_error {
            out.push(BatchOpOutcome {
                archive: None,
                op_id: item.op_id,
                ok: false,
                skipped: false,
                error: err.clone(),
                published_mtime_sec: 0,
                published_mtime_nsec: 0,
                published_file_id: 0,
            });
            continue;
        }
        if cancel.load(Relaxed) {
            if out.is_empty() {
                bail!("会话已取消");
            }
            let formatted = "ERR_CANCELLED: 会话已取消".to_owned();
            out.push(BatchOpOutcome {
                archive: None,
                op_id: item.op_id,
                ok: false,
                skipped: false,
                error: formatted.clone(),
                published_mtime_sec: 0,
                published_mtime_nsec: 0,
                published_file_id: 0,
            });
            fatal_error = Some(formatted);
            continue;
        }
        if let Err(e) = check_policy() {
            if out.is_empty() {
                return Err(e);
            }
            let formatted = crate::platform::format_item_error(&e, cancel.load(Relaxed));
            out.push(BatchOpOutcome {
                archive: None,
                op_id: item.op_id,
                ok: false,
                skipped: false,
                error: formatted.clone(),
                published_mtime_sec: 0,
                published_mtime_nsec: 0,
                published_file_id: 0,
            });
            fatal_error = Some(formatted);
            continue;
        }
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
                // Only check leaf directory entries when the leaf filename itself changed;
                // a case-only parent directory rename (e.g. `Dir/a.txt` -> `dir/a.txt`) on a
                // case-insensitive volume shares the identical leaf name and must not reject itself.
                if src.file_name() != dst.file_name() {
                    for entry in fs::read_dir(parent)? {
                        ensure!(
                            Some(entry?.file_name().as_os_str()) != dst.file_name(),
                            "移动目标已存在"
                        );
                    }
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
        let cancelled = cancel.load(Relaxed);
        if let Err(ref e) = res {
            let formatted = crate::platform::format_item_error(e, cancelled);
            if let Some(prefix) = crate::platform::fatal_error_prefix(&formatted) {
                if out.is_empty() && matches!(prefix, "ERR_READ_ONLY:" | "ERR_AUTH:") {
                    return Err(anyhow::anyhow!("{formatted}"));
                }
                fatal_error = Some(formatted);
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
                error: crate::platform::format_item_error(&e, cancelled),
                published_mtime_sec: 0,
                published_mtime_nsec: 0,
                published_file_id: 0,
            },
        });
    }
    Ok(out)
}

fn parse_archive_timestamp(tag: &str) -> Result<chrono::NaiveDateTime> {
    let clean = validate_timestamp_tag(tag)?;
    chrono::NaiveDateTime::parse_from_str(clean, "%Y-%m-%d %H%M%S")
        .with_context(|| format!("版本时间戳格式无效（需 YYYY-MM-DD HHMMSS）：{tag}"))
}

fn format_offset_timestamp(base: chrono::NaiveDateTime, offset: u16) -> Result<String> {
    Ok(base
        .checked_add_signed(chrono::Duration::seconds(offset.into()))
        .context("版本时间无效")?
        .format("%Y-%m-%d %H%M%S")
        .to_string())
}

enum CandidateConflict {
    Available,
    LeafFile,
    LeafNonFile,
    AncestorNotDir,
}

/// Inspect each component of an archive candidate path top-down under `base_root` via
/// `SecurityPolicy`, rejecting symlinks/out-of-scope paths while classifying leaf collisions
/// and intermediate file-vs-dir (`NotADirectory`) conflicts cleanly.
fn inspect_archive_candidate(
    policy: &SecurityPolicy,
    base_root: &Path,
    rel_wire: &str,
) -> Result<CandidateConflict> {
    let mut prefix = String::with_capacity(rel_wire.len());
    let mut parts = rel_wire.split('/').peekable();
    while let Some(seg) = parts.next() {
        ensure!(valid_name(seg), "非法的存档路径段：{seg}");
        if !prefix.is_empty() {
            prefix.push('/');
        }
        prefix.push_str(seg);
        let is_leaf = parts.peek().is_none();
        let part_path = policy.resolve_rel_nonempty(base_root, &prefix, false)?;
        match fs::symlink_metadata(&part_path) {
            Ok(meta) => {
                ensure!(
                    !meta.file_type().is_symlink(),
                    "存档路径包含符号链接：{}",
                    part_path.display()
                );
                if is_leaf {
                    return Ok(if meta.is_file() {
                        CandidateConflict::LeafFile
                    } else {
                        CandidateConflict::LeafNonFile
                    });
                } else if !meta.is_dir() {
                    return Ok(CandidateConflict::AncestorNotDir);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let _ = policy.resolve_rel_nonempty(base_root, rel_wire, false)?;
                return Ok(CandidateConflict::Available);
            }
            Err(e) => return Err(e.into()),
        }
    }
    bail!("存档路径不能为空")
}

/// Build the relative path inside a custom version folder matching FreeFileSync / Desktop
/// `legacy::stamped_name_parts` and `replace_path` grammar.
fn custom_archive_rel(clean_rel: &str, style: Style, stamp: &str, scoped: bool) -> Result<String> {
    let rel = Path::new(clean_rel);
    match style {
        Style::Replace => {
            if scoped {
                Ok(replace_path(rel, true).to_string_lossy().replace('\\', "/"))
            } else {
                Ok(clean_rel.to_owned())
            }
        }
        Style::Folder => Ok(format!("{stamp}/{clean_rel}")),
        Style::File => {
            let (parent_rel, file_name) = match clean_rel.rsplit_once('/') {
                Some((p, n)) => (p, n),
                None => ("", clean_rel),
            };
            ensure!(!file_name.is_empty(), "文件名无效");
            // FreeFileSync `{name} {stamp}{ext}` grammar (leading dot counts as extension, e.g.
            // `.env 2026-01-01 120000.env`), with >255-byte fallback to `Style::Folder`.
            let ext = file_name.rfind('.').map_or("", |i| &file_name[i..]);
            let stamped = format!("{file_name} {stamp}{ext}");
            if stamped.len() > 255 {
                Ok(format!("{stamp}/{clean_rel}"))
            } else if parent_rel.is_empty() {
                Ok(stamped)
            } else {
                Ok(format!("{parent_rel}/{stamped}"))
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn probe_builtin_archive_dest(
    policy: &SecurityPolicy,
    root: &Path,
    rel_p: &Path,
    style: Style,
    base_date: Option<chrono::NaiveDateTime>,
    start_offset: u16,
    cancel: &AtomicBool,
    check_policy: &(dyn Fn() -> Result<()> + Sync),
) -> Result<(PathBuf, u16)> {
    if style == Style::Replace {
        ensure!(!cancel.load(Relaxed), "会话已取消");
        check_policy()?;
        let mut candidate = remote_archive(rel_p, Style::Replace, "")?;
        let mut cand_wire = candidate.to_string_lossy().replace('\\', "/");
        match inspect_archive_candidate(policy, root, &cand_wire)? {
            CandidateConflict::Available | CandidateConflict::LeafFile => {}
            CandidateConflict::LeafNonFile | CandidateConflict::AncestorNotDir => {
                candidate = Path::new(".shadowfilesync/versions/.shadowfilesync")
                    .join(replace_path(rel_p, true));
                cand_wire = candidate.to_string_lossy().replace('\\', "/");
                match inspect_archive_candidate(policy, root, &cand_wire)? {
                    CandidateConflict::Available | CandidateConflict::LeafFile => {}
                    CandidateConflict::LeafNonFile | CandidateConflict::AncestorNotDir => {
                        bail!("版本位置不是普通文件");
                    }
                }
            }
        }
        if let Some((parent_rel, _)) = cand_wire.rsplit_once('/') {
            policy.create_dir_all_nofollow(root, parent_rel)?;
        }
        let dest = policy.resolve_rel_nonempty(root, &cand_wire, false)?;
        return Ok((dest, 0));
    }

    let date = base_date.context("缺少版本时间戳")?;
    let mut offset = start_offset;
    let mut effective_style = style;
    while offset < 3600 {
        ensure!(!cancel.load(Relaxed), "会话已取消");
        check_policy()?;
        let time = format_offset_timestamp(date, offset)?;
        let candidate = remote_archive(rel_p, effective_style, &time)?;
        let cand_wire = candidate.to_string_lossy().replace('\\', "/");
        match inspect_archive_candidate(policy, root, &cand_wire)? {
            CandidateConflict::Available => {
                if let Some((parent_rel, _)) = cand_wire.rsplit_once('/') {
                    policy.create_dir_all_nofollow(root, parent_rel)?;
                }
                let dest = policy.resolve_rel_nonempty(root, &cand_wire, false)?;
                return Ok((dest, offset));
            }
            CandidateConflict::AncestorNotDir if effective_style == Style::File => {
                effective_style = Style::Folder;
            }
            CandidateConflict::LeafFile
            | CandidateConflict::LeafNonFile
            | CandidateConflict::AncestorNotDir => {
                offset += 1;
            }
        }
    }
    bail!("找不到可用的远程版本名称")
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
    archive_or_trash_file_inner(
        policy,
        root,
        target,
        rel_path,
        deletion,
        version_folder,
        version_style,
        timestamp_tag,
        DEFAULT_SYNC_PARENT,
        host,
        cancel,
        check_policy,
    )
}

#[allow(clippy::too_many_arguments)]
fn archive_or_trash_file_inner(
    policy: &SecurityPolicy,
    root: &Path,
    target: &Path,
    rel_path: &str,
    deletion: Deletion,
    version_folder: &str,
    version_style: Style,
    timestamp_tag: &str,
    sync_parent: bool,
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
                    sync_parent,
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
            let _ = policy.resolve_rel_nonempty(root, rel_path, true)?;
            let rel_p = Path::new(rel_path);
            let base_date = if version_style == Style::Replace {
                None
            } else {
                Some(parse_archive_timestamp(timestamp_tag)?)
            };
            if version_style == Style::Replace {
                let (dest, _) = probe_builtin_archive_dest(
                    policy,
                    root,
                    rel_p,
                    version_style,
                    base_date,
                    0,
                    cancel,
                    check_policy,
                )?;
                if let Ok(dm) = fs::symlink_metadata(&dest) {
                    ensure!(
                        dm.is_file() && !dm.file_type().is_symlink(),
                        "版本位置不是普通文件"
                    );
                }
                clear_readonly_windows(&dest);
                clear_readonly_windows(target);
                fs::rename(target, &dest)?;
                if sync_parent {
                    sync_parent_dir_checked(&dest)?;
                }
            } else {
                clear_readonly_windows(target);
                let mut offset = 0u16;
                loop {
                    let (dest, actual_offset) = probe_builtin_archive_dest(
                        policy,
                        root,
                        rel_p,
                        version_style,
                        base_date,
                        offset,
                        cancel,
                        check_policy,
                    )?;
                    match rename_noreplace(target, &dest) {
                        Ok(()) => {
                            if sync_parent {
                                sync_parent_dir_checked(&dest)?;
                            }
                            break;
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                            offset = actual_offset + 1;
                            ensure!(offset < 3600, "找不到可用的远程版本名称");
                        }
                        Err(e) => return Err(e.into()),
                    }
                }
            }
            Ok(true)
        }
    }
}

#[cfg(any(all(unix, not(any(target_os = "macos", target_os = "ios"))), test))]
fn is_tolerable_dir_sync_error(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::Unsupported
            | std::io::ErrorKind::InvalidInput
            | std::io::ErrorKind::PermissionDenied
    )
}

/// Parent-directory durability barrier after atomic publish/rename:
/// - Unix: opens `parent` with `O_DIRECTORY | O_NOFOLLOW` (falling back to `O_DIRECTORY` for
///   symlinked roots like `/tmp`, `/var`, `/sdcard`, propagating open errors):
///   - macOS/iOS: runs `F_FULLFSYNC` -> `F_BARRIERFSYNC` -> `fsync` (tolerating
///     unsupported/permission errors on network/virtual mounts while propagating real
///     `EIO`/`ENOSPC`/`EROFS`).
///   - Linux/Android/BSD: calls `dir.sync_all()`, tolerating ONLY
///     `Unsupported | InvalidInput | PermissionDenied` while propagating real
///     `EIO`/`ENOSPC`/`EROFS`.
/// - Windows/other: no-op returning `Ok(())`.
pub(crate) fn sync_parent_dir_checked(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let Some(parent) = path.parent() else {
            return Ok(());
        };
        let parent = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };
        let dir = File::options()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(parent)
            .or_else(|_| {
                File::options()
                    .read(true)
                    .custom_flags(libc::O_DIRECTORY)
                    .open(parent)
            })
            .with_context(|| format!("父目录落盘失败：{}", parent.display()))?;
        #[cfg(any(target_os = "macos", target_os = "ios"))]
        crate::platform::sync_apple_durable(&dir, true).context("父目录落盘失败")?;
        #[cfg(not(any(target_os = "macos", target_os = "ios")))]
        match dir.sync_all() {
            Ok(()) => {}
            Err(e) if is_tolerable_dir_sync_error(&e) => {}
            Err(e) => return Err(anyhow::Error::new(e).context("父目录落盘失败")),
        }
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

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

#[cfg(any(unix, test))]
fn unix_archive_needs_parent_sync(
    sync_parent: bool,
    target_parent_dev: Option<u64>,
    archive_root_dev: Option<u64>,
) -> bool {
    if sync_parent {
        return true;
    }
    match (target_parent_dev, archive_root_dev) {
        (Some(td), Some(vd)) => td != vd,
        _ => true,
    }
}

fn copy_file_to_archive_stage(
    src: &Path,
    dst: &Path,
    sync_parent: bool,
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
        sync_parent || !cfg!(any(target_os = "linux", target_os = "android")),
    )?;
    ensure!(!cancel.load(Relaxed), "会话已取消");
    check_policy()?;
    let sealed = PeerStage::seal(stage, meta.len())?;
    sealed.persist(dst, false)?;
    if sync_parent && let Err(err) = sync_parent_dir_checked(dst) {
        clear_readonly_windows(dst);
        let _ = fs::remove_file(dst);
        return Err(err);
    }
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
    sync_parent: bool,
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
    #[cfg(unix)]
    let sync_archive_parent = if sync_parent {
        true
    } else {
        use std::os::unix::fs::MetadataExt;
        let target_parent_dev = target
            .parent()
            .and_then(|p| fs::metadata(p).ok())
            .map(|m| m.dev());
        let vroot_dev = fs::metadata(&vroot).ok().map(|m| m.dev());
        unix_archive_needs_parent_sync(false, target_parent_dev, vroot_dev)
    };
    #[cfg(not(unix))]
    let sync_archive_parent = sync_parent;
    let clean_rel = rel.trim_start_matches('/');
    if version_style != Style::Replace {
        let date = parse_archive_timestamp(timestamp_tag)?;
        let mut commit = Some(commit);
        let mut offset = 0u16;
        let mut effective_style = version_style;
        while offset < 3600 {
            ensure!(!cancel.load(Relaxed), "会话已取消");
            check_policy()?;
            let time = format_offset_timestamp(date, offset)?;
            let dest_rel = custom_archive_rel(clean_rel, effective_style, &time, false)?;
            match inspect_archive_candidate(policy, &vroot, &dest_rel)? {
                CandidateConflict::Available => {}
                CandidateConflict::AncestorNotDir if effective_style == Style::File => {
                    effective_style = Style::Folder;
                    continue;
                }
                CandidateConflict::LeafFile
                | CandidateConflict::LeafNonFile
                | CandidateConflict::AncestorNotDir => {
                    offset += 1;
                    continue;
                }
            }
            if let Some((parent_rel, _)) = dest_rel.rsplit_once('/') {
                policy.create_dir_all_nofollow(&vroot, parent_rel)?;
            }
            let cand = policy.resolve_rel_nonempty(&vroot, &dest_rel, false)?;
            clear_readonly_windows(target);
            match rename_noreplace(target, &cand) {
                Ok(()) => {
                    if sync_archive_parent && let Err(error) = sync_parent_dir_checked(&cand) {
                        rename_noreplace(&cand, target).with_context(|| {
                            format!("存档目录落盘失败，原件保存在 {}：{error:#}", cand.display())
                        })?;
                        return Err(error);
                    }
                    let run_commit = commit.take().context("内部提交闭包丢失")?;
                    if let Err(error) = run_commit(target, false) {
                        rename_noreplace(&cand, target).with_context(|| {
                            format!("提交失败，原件保存在 {}：{error:#}", cand.display())
                        })?;
                        return Err(error);
                    }
                    return Ok(ArchiveOutcome::default());
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    offset += 1;
                    continue;
                }
                Err(e) if is_cross_device(&e) => {
                    if fs::symlink_metadata(&cand).is_ok() {
                        offset += 1;
                        continue;
                    }
                    match copy_file_to_archive_stage(
                        target,
                        &cand,
                        sync_archive_parent || cfg!(unix),
                        cancel,
                        check_policy,
                    ) {
                        Ok(()) => {
                            let post = (|| -> Result<()> {
                                ensure!(!cancel.load(Relaxed), "会话已取消");
                                check_policy()?;
                                clear_readonly_windows(target);
                                let run_commit = commit.take().context("内部提交闭包丢失")?;
                                run_commit(target, true)
                            })();
                            if let Err(error) = post {
                                clear_readonly_windows(&cand);
                                let _ = fs::remove_file(&cand);
                                return Err(error);
                            }
                            return Ok(ArchiveOutcome::default());
                        }
                        Err(err)
                            if err.chain().any(|c| {
                                c.downcast_ref::<std::io::Error>().is_some_and(|io| {
                                    io.kind() == std::io::ErrorKind::AlreadyExists
                                })
                            }) =>
                        {
                            offset += 1;
                            continue;
                        }
                        Err(err) => return Err(err),
                    }
                }
                Err(e) => return Err(e.into()),
            }
        }
        bail!("找不到可用的历史版本名称");
    }

    // Style::Replace in a custom version folder: keep `<rel>` when conflict-free, and fall back
    // to depth-scoped `latest-<depth>/<rel>` (matching `replace_path`) when a previously archived
    // file collides with a new directory ancestor (or vice versa).
    let mut dest_rel = custom_archive_rel(clean_rel, Style::Replace, "", false)?;
    match inspect_archive_candidate(policy, &vroot, &dest_rel)? {
        CandidateConflict::Available | CandidateConflict::LeafFile => {}
        CandidateConflict::LeafNonFile | CandidateConflict::AncestorNotDir => {
            dest_rel = custom_archive_rel(clean_rel, Style::Replace, "", true)?;
            match inspect_archive_candidate(policy, &vroot, &dest_rel)? {
                CandidateConflict::Available | CandidateConflict::LeafFile => {}
                CandidateConflict::LeafNonFile | CandidateConflict::AncestorNotDir => {
                    bail!("版本位置不是普通文件");
                }
            }
        }
    }
    if let Some((parent_rel, _)) = dest_rel.rsplit_once('/') {
        policy.create_dir_all_nofollow(&vroot, parent_rel)?;
    }
    let dest = policy.resolve_rel_nonempty(&vroot, &dest_rel, false)?;
    let parent = dest.parent().context("无效的存档路径")?.to_path_buf();

    ensure!(!cancel.load(Relaxed), "会话已取消");
    check_policy()?;
    let previous = if dest.try_exists()? {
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
            if sync_archive_parent && let Err(error) = sync_parent_dir_checked(&dest) {
                rename_noreplace(&dest, target).with_context(|| {
                    format!("存档目录落盘失败，原件保存在 {}：{error:#}", dest.display())
                })?;
                Err(error)
            } else if let Err(error) = commit(target, false) {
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
            copy_file_to_archive_stage(
                target,
                &dest,
                sync_archive_parent || cfg!(unix),
                cancel,
                check_policy,
            )?;
            let post = (|| -> Result<()> {
                ensure!(!cancel.load(Relaxed), "会话已取消");
                check_policy()?;
                clear_readonly_windows(target);
                commit(target, true)
            })();
            if let Err(error) = post {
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

pub(crate) fn move_and_commit(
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
pub(crate) fn archive_and_commit(
    policy: &SecurityPolicy,
    root: &Path,
    rel: &str,
    expected: Option<&FileExpectation>,
    style: Style,
    tag: &str,
    retain: bool,
    sync_parent: bool,
    cancel: &AtomicBool,
    check_policy: &(dyn Fn() -> Result<()> + Sync),
    commit: impl FnOnce(&Path) -> Result<()>,
) -> Result<ArchiveOutcome> {
    let target = policy.resolve_rel_nonempty(root, rel, false)?;
    let path = Path::new(rel);
    let base_date = if style == Style::Replace {
        None
    } else {
        Some(parse_archive_timestamp(tag)?)
    };
    let digest = if let Some(expected) = expected {
        check_expectation_for_archive(
            expected,
            &target,
            retain && style != Style::Replace,
            Some(cancel),
            Some(check_policy),
        )?
    } else {
        let meta = fs::symlink_metadata(&target)?;
        ensure!(
            meta.is_file() && !meta.file_type().is_symlink(),
            "待存档目标不是普通文件：{}",
            target.display()
        );
        if retain && style != Style::Replace {
            let (mut f, opened) = open_read_with_meta(&target)?;
            let (xxh3, _) = peer_hash(&mut f, opened.len(), false, |_| {
                ensure!(!cancel.load(Relaxed), "操作已取消");
                check_policy()?;
                Ok(())
            })?;
            Some(xxh3)
        } else {
            None
        }
    };
    ensure!(!cancel.load(Relaxed), "操作已取消");
    check_policy()?;
    if style == Style::Replace {
        let (backup, _) = probe_builtin_archive_dest(
            policy,
            root,
            path,
            style,
            base_date,
            0,
            cancel,
            check_policy,
        )?;
        let parent = backup.parent().context("无效的存档路径")?;
        let previous = if backup.try_exists()? {
            ensure!(
                fs::symlink_metadata(&backup)?.is_file(),
                "版本位置不是普通文件"
            );
            let dir = tempfile::Builder::new()
                .prefix(".shadow-")
                .suffix(".sfs_tmp")
                .tempdir_in(parent)?;
            let old = dir.path().join("previous");
            clear_readonly_windows(&backup);
            rename_noreplace(&backup, &old)?;
            Some((dir.keep(), old))
        } else {
            None
        };
        clear_readonly_windows(&target);
        let result = (|| -> Result<()> {
            rename_noreplace(&target, &backup)?;
            if sync_parent && let Err(error) = sync_parent_dir_checked(&backup) {
                rename_noreplace(&backup, &target).with_context(|| {
                    format!(
                        "存档目录落盘失败，原件保存在 {}：{error:#}",
                        backup.display()
                    )
                })?;
                return Err(error);
            }
            if let Err(error) = commit(&target) {
                rename_noreplace(&backup, &target).with_context(|| {
                    format!("提交失败，原件保存在 {}：{error:#}", backup.display())
                })?;
                return Err(error);
            }
            Ok(())
        })();
        let mut outcome = ArchiveOutcome {
            receipt: digest.map(|hash| ArchiveReceipt { offset: 0, hash }),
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
        return Ok(outcome);
    }

    let mut commit = Some(commit);
    let mut offset = 0u16;
    loop {
        let (backup, actual_offset) = probe_builtin_archive_dest(
            policy,
            root,
            path,
            style,
            base_date,
            offset,
            cancel,
            check_policy,
        )?;
        clear_readonly_windows(&target);
        match rename_noreplace(&target, &backup) {
            Ok(()) => {
                if sync_parent && let Err(error) = sync_parent_dir_checked(&backup) {
                    rename_noreplace(&backup, &target).with_context(|| {
                        format!(
                            "存档目录落盘失败，原件保存在 {}：{error:#}",
                            backup.display()
                        )
                    })?;
                    return Err(error);
                }
                let run_commit = commit.take().context("内部提交闭包丢失")?;
                if let Err(error) = run_commit(&target) {
                    rename_noreplace(&backup, &target).with_context(|| {
                        format!("提交失败，原件保存在 {}：{error:#}", backup.display())
                    })?;
                    return Err(error);
                }
                return Ok(ArchiveOutcome {
                    receipt: digest.map(|hash| ArchiveReceipt {
                        offset: actual_offset,
                        hash,
                    }),
                    warning: String::new(),
                });
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                offset = actual_offset + 1;
                ensure!(offset < 3600, "找不到可用的远程版本名称");
            }
            Err(e) => return Err(e.into()),
        }
    }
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
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let root_supports_syncfs = if req.deletion == Deletion::Versions {
        supports_volume_syncfs(&root)
    } else {
        true
    };
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let root_dev = if req.deletion == Deletion::Versions {
        use std::os::unix::fs::MetadataExt;
        fs::metadata(&root).ok().map(|m| m.dev())
    } else {
        None
    };
    let mut live_policy: Option<Arc<SecurityPolicy>> = None;
    let mut out = Vec::with_capacity(req.items.len());
    let mut stopped = false;
    let mut fatal_error: Option<String> = None;
    for item in &req.items {
        if let Some(err) = &fatal_error {
            out.push(BatchOpOutcome {
                archive: None,
                op_id: item.op_id,
                ok: false,
                skipped: false,
                error: err.clone(),
                published_mtime_sec: 0,
                published_mtime_nsec: 0,
                published_file_id: 0,
            });
            continue;
        }
        if cancel.load(Relaxed) {
            if out.is_empty() {
                bail!("会话已取消");
            }
            let formatted = "ERR_CANCELLED: 会话已取消".to_owned();
            out.push(BatchOpOutcome {
                archive: None,
                op_id: item.op_id,
                ok: false,
                skipped: false,
                error: formatted.clone(),
                published_mtime_sec: 0,
                published_mtime_nsec: 0,
                published_file_id: 0,
            });
            fatal_error = Some(formatted);
            continue;
        }
        match refresh_policy() {
            Ok(Some(updated)) => live_policy = Some(updated),
            Ok(None) => {}
            Err(e) => {
                if out.is_empty() {
                    return Err(e);
                }
                let formatted = crate::platform::format_item_error(&e, cancel.load(Relaxed));
                out.push(BatchOpOutcome {
                    archive: None,
                    op_id: item.op_id,
                    ok: false,
                    skipped: false,
                    error: formatted.clone(),
                    published_mtime_sec: 0,
                    published_mtime_nsec: 0,
                    published_file_id: 0,
                });
                fatal_error = Some(formatted);
                continue;
            }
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
            }
            #[cfg(any(target_os = "linux", target_os = "android"))]
            let sync_parent = if req.deletion == Deletion::Versions {
                use std::os::unix::fs::MetadataExt;
                let on_root_dev = fs::symlink_metadata(&target)
                    .ok()
                    .is_some_and(|m| Some(m.dev()) == root_dev);
                !root_supports_syncfs || !on_root_dev
            } else {
                false
            };
            #[cfg(not(any(target_os = "linux", target_os = "android")))]
            let sync_parent = DEFAULT_SYNC_PARENT;
            {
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
                        Some(&expected),
                        req.version_style,
                        &req.timestamp_tag,
                        req.retain,
                        sync_parent,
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
            archive_or_trash_file_inner(
                cur_policy,
                &root,
                &target,
                &item.rel_path,
                req.deletion,
                &req.version_folder,
                req.version_style,
                &req.timestamp_tag,
                sync_parent,
                host,
                cancel,
                &check_pol_ok,
            )
        })();
        let cancelled = cancel.load(Relaxed);
        if let Err(ref e) = res {
            let formatted = crate::platform::format_item_error(e, cancelled);
            if let Some(prefix) = crate::platform::fatal_error_prefix(&formatted) {
                if out.is_empty() && matches!(prefix, "ERR_READ_ONLY:" | "ERR_AUTH:") {
                    return Err(anyhow::anyhow!("{formatted}"));
                }
                fatal_error = Some(formatted);
            }
        }
        if !req.continue_on_error || cancelled {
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
                error: crate::platform::format_item_error(&e, cancelled),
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
                let mut ready = Vec::with_capacity(handles);
                ready.push(first);
                // Short 2 ms coalescing window so small staged files batch together before
                // durability flush (matching `server.rs`), avoiding single-file flush storms.
                let coalesce_deadline = Instant::now() + Duration::from_millis(2);
                while ready.len() < handles {
                    match rx.try_recv() {
                        Ok(item) => ready.push(item),
                        Err(crossbeam_channel::TryRecvError::Empty) => {
                            let rem = coalesce_deadline.saturating_duration_since(Instant::now());
                            if rem.is_zero() {
                                break;
                            }
                            match rx.recv_timeout(rem) {
                                Ok(item) => ready.push(item),
                                Err(_) => break,
                            }
                        }
                        Err(crossbeam_channel::TryRecvError::Disconnected) => break,
                    }
                }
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

/// Whether a Linux/Android `statfs.f_type` filesystem magic represents a native filesystem
/// whose `syncfs()` durably flushes file data and metadata across subdirectories.
/// Rejects FUSE (including Android 11+ MediaProvider FUSE `/storage/emulated/0`), Android
/// `sdcardfs`, CIFS/SMB2/SMB network mounts, and 9P (`v9fs`) where `syncfs()` may be a silent
/// no-op or fail to commit remote storage.
#[cfg(any(target_os = "linux", target_os = "android", test))]
pub(crate) fn is_syncfs_trusted_magic(f_type: u64) -> bool {
    const FUSE_SUPER_MAGIC: u64 = 0x6573_5546;
    const SDCARDFS_SUPER_MAGIC: u64 = 0x5dca_2df5;
    const SDCARDFS_LEGACY_MAGIC: u64 = 0xb550_ca10;
    const CIFS_SUPER_MAGIC: u64 = 0xff53_4d42;
    const SMB2_SUPER_MAGIC: u64 = 0xfe53_4d42;
    const SMB_SUPER_MAGIC: u64 = 0x517b;
    const V9FS_MAGIC: u64 = 0x0102_1997;
    // Mask to 32 bits so 32-bit targets (armv7/i686) with signed `FsWord` cannot sign-extend
    // high-bit magics like `SDCARDFS_LEGACY_MAGIC` / `CIFS_SUPER_MAGIC` / `SMB2_SUPER_MAGIC`.
    let magic = f_type & 0xFFFF_FFFF;
    !matches!(
        magic,
        FUSE_SUPER_MAGIC
            | SDCARDFS_SUPER_MAGIC
            | SDCARDFS_LEGACY_MAGIC
            | CIFS_SUPER_MAGIC
            | SMB2_SUPER_MAGIC
            | SMB_SUPER_MAGIC
            | V9FS_MAGIC
    )
}

/// Whether the filesystem at `path` supports a true volume-wide `syncfs()` barrier that durably
/// flushes all dirty file data and metadata across subdirectories.
/// - Linux: true on native filesystems (`syncfs()` flushes the entire filesystem and propagates
///   errors); false on FUSE/CIFS/SMB2/SMB/9P mounts where `syncfs()` can be a silent no-op and
///   per-file `fsync` + parent dir sync is required.
/// - Android: checks `is_syncfs_trusted_fd` first (immediately rejecting FUSE `/storage/emulated/0`
///   and `sdcardfs`), then probes `syncfs()` on the directory fd without a stale global cache.
/// - macOS: false (`FlushVolumes` / directory `F_FULLFSYNC` does not flush closed files' UBC dirty
///   data pages on its own, so callers pair per-file `F_BARRIERFSYNC`/`fsync` with a final
///   directory `F_FULLFSYNC` barrier).
/// - Windows: false (`FlushVolumes` is a no-op without volume-wide flush, so per-file
///   `FlushFileBuffers` is required).
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) fn is_syncfs_trusted_fd(file: &File) -> bool {
    rustix::fs::fstatfs(file).is_ok_and(|st| {
        #[allow(clippy::unnecessary_cast)]
        let magic = st.f_type as u64;
        is_syncfs_trusted_magic(magic)
    })
}

pub fn supports_volume_syncfs(path: &Path) -> bool {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let Ok(dir) = File::options()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(path)
            .or_else(|_| File::open(path))
        else {
            return false;
        };
        #[cfg(target_os = "android")]
        {
            is_syncfs_trusted_fd(&dir) && rustix::fs::syncfs(&dir).is_ok()
        }
        #[cfg(target_os = "linux")]
        {
            is_syncfs_trusted_fd(&dir)
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        let _ = path;
        false
    }
}

#[cfg(any(target_os = "macos", test))]
fn is_macos_fullfsync_fstype(
    fstype: &[u8],
    f_flags: u32,
    mnt_local: u32,
    mnt_journaled: u32,
) -> bool {
    if (f_flags & mnt_local) == 0 {
        return false;
    }
    fstype == b"apfs" || (fstype == b"hfs" && (f_flags & mnt_journaled) != 0)
}

#[cfg(target_os = "macos")]
fn is_macos_fullfsync_fd(file: &File) -> bool {
    use std::os::fd::AsRawFd;
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstatfs(file.as_raw_fd(), &mut st) } != 0 {
        return false;
    }
    let mut raw_name = [0u8; 16];
    let mut name_len = 0usize;
    for &c in st.f_fstypename.iter().take(raw_name.len()) {
        #[allow(clippy::unnecessary_cast)]
        let b = c as u8;
        if b == 0 {
            break;
        }
        raw_name[name_len] = b;
        name_len += 1;
    }
    is_macos_fullfsync_fstype(
        &raw_name[..name_len],
        st.f_flags,
        libc::MNT_LOCAL as u32,
        libc::MNT_JOURNALED as u32,
    )
}

/// Whether the macOS volume at `path` supports local journaled directory `F_FULLFSYNC` barriers
/// (true ONLY on local APFS or journaled HFS+ where `F_FULLFSYNC` succeeds, so a single
/// end-of-sync root directory `F_FULLFSYNC` commits the filesystem journal across subdirectories;
/// false on non-journaled HFS+, FAT32, exFAT, SMB, NFS, or macFUSE mounts where touched
/// subdirectories must be synced individually).
#[cfg(target_os = "macos")]
pub(crate) fn supports_fullfsync(path: &Path) -> bool {
    let Ok(dir) = File::open(path) else {
        return false;
    };
    is_macos_fullfsync_fd(&dir) && dir.sync_all().is_ok()
}

#[cfg(any(target_os = "macos", test))]
fn macos_publish_ready_use_barrier(
    verify: bool,
    mode: ReadyFlushMode,
    fullfsync_trusted: bool,
) -> bool {
    !verify && matches!(mode, ReadyFlushMode::Deferred) && fullfsync_trusted
}

/// Pre-publish durability policy for [`publish_ready_ex`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadyFlushMode {
    /// Brand-new small files on trusted volumes defer durability to the caller's end-of-sync
    /// volume flush (`syncfs()` on Linux, directory `F_FULLFSYNC` on macOS after per-file
    /// `F_BARRIERFSYNC`). Untrusted mounts (FUSE/SMB/9P) and Windows still flush per file.
    Deferred,
    /// Flush before publishing: uses a single volume `syncfs()` across trusted multi-file
    /// Linux/Android batches (falling back per-file if unsupported), or per-file durable sync.
    BatchSync,
    /// Caller already ran `syncfs()` on every trusted device in this batch; skip redundant
    /// `syncfs()` on trusted devices while still flushing any untrusted (FUSE/SMB/9P) device.
    PreSyncedTrusted,
    /// Always run per-file full durable sync (`fsync` / `F_FULLFSYNC` / `FlushFileBuffers`).
    PerFile,
}

pub fn publish_ready<T: Send, R: Send>(
    files: Vec<StagedFile<T>>,
    verify: bool,
    flush_before_publish: bool,
    publish: impl Fn(&StreamFile, PeerStage, T) -> Result<R> + Sync,
) -> Vec<(u32, Result<R>)> {
    publish_ready_ex(
        files,
        verify,
        if flush_before_publish {
            ReadyFlushMode::BatchSync
        } else {
            ReadyFlushMode::Deferred
        },
        publish,
    )
}

pub fn publish_ready_ex<T: Send, R: Send>(
    files: Vec<StagedFile<T>>,
    verify: bool,
    mode: ReadyFlushMode,
    publish: impl Fn(&StreamFile, PeerStage, T) -> Result<R> + Sync,
) -> Vec<(u32, Result<R>)> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let trusted_by_dev: HashMap<u64, bool> = {
        use std::os::unix::fs::MetadataExt;
        let mut map = HashMap::new();
        for e in &files {
            if let Ok(Some((s, _))) = &e.stage {
                map.entry(s.meta.dev())
                    .or_insert_with(|| is_syncfs_trusted_fd(s.tmp.as_file()));
            }
        }
        map
    };
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let all_trusted = trusted_by_dev.values().all(|&t| t);
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let want_flush = verify || mode == ReadyFlushMode::BatchSync;
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let use_volume_syncfs = matches!(mode, ReadyFlushMode::Deferred | ReadyFlushMode::BatchSync)
        && want_flush
        && all_trusted
        && files.len() > 1;
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let flushed: std::result::Result<bool, std::io::Error> = if use_volume_syncfs {
        (|| {
            use std::os::unix::fs::MetadataExt;
            let mut volumes = std::collections::HashSet::new();
            for entry in &files {
                if let Ok(Some((stage, _))) = &entry.stage
                    && volumes.insert(stage.meta.dev())
                {
                    match rustix::fs::syncfs(stage.tmp.as_file()) {
                        Ok(()) => {}
                        #[cfg(target_os = "android")]
                        Err(
                            rustix::io::Errno::NOSYS
                            | rustix::io::Errno::PERM
                            | rustix::io::Errno::ACCESS
                            | rustix::io::Errno::INVAL
                            | rustix::io::Errno::OPNOTSUPP,
                        ) => return Ok(false),
                        Err(e) => return Err(std::io::Error::from(e)),
                    }
                }
            }
            Ok(true)
        })()
    } else {
        Ok(false)
    };
    #[cfg(target_os = "macos")]
    let fullfsync_by_dev: HashMap<u64, bool> =
        if !verify && matches!(mode, ReadyFlushMode::Deferred) {
            use std::os::unix::fs::MetadataExt;
            let mut map = HashMap::new();
            for e in &files {
                if let Ok(Some((s, _))) = &e.stage {
                    map.entry(s.meta.dev())
                        .or_insert_with(|| is_macos_fullfsync_fd(s.tmp.as_file()));
                }
            }
            map
        } else {
            HashMap::new()
        };
    let finish = |entry: StagedFile<T>| {
        let file = &entry.file;
        let (mut stage, target) = match entry.stage {
            Ok(Some(stage)) => stage,
            Ok(None) => return None,
            Err(e) => return Some((file.op_id, Err(e))),
        };
        let outcome = (|| {
            #[cfg(any(target_os = "linux", target_os = "android"))]
            match mode {
                ReadyFlushMode::PreSyncedTrusted => {
                    use std::os::unix::fs::MetadataExt;
                    let trusted = trusted_by_dev
                        .get(&stage.meta.dev())
                        .copied()
                        .unwrap_or_else(|| is_syncfs_trusted_fd(stage.tmp.as_file()));
                    if !trusted {
                        sync_file_durable(stage.tmp.as_file(), true)?;
                    }
                }
                ReadyFlushMode::PerFile => {
                    sync_file_durable(stage.tmp.as_file(), true)?;
                }
                ReadyFlushMode::Deferred | ReadyFlushMode::BatchSync => match &flushed {
                    Err(e) => {
                        return Err(anyhow::Error::new(crate::platform::clone_io_error(e))
                            .context("落盘失败，未提交文件"));
                    }
                    Ok(true) => {}
                    Ok(false) => {
                        use std::os::unix::fs::MetadataExt;
                        let trusted = trusted_by_dev
                            .get(&stage.meta.dev())
                            .copied()
                            .unwrap_or_else(|| is_syncfs_trusted_fd(stage.tmp.as_file()));
                        if want_flush || !trusted || cfg!(target_os = "android") {
                            sync_file_durable(
                                stage.tmp.as_file(),
                                verify || !trusted || cfg!(target_os = "android"),
                            )?;
                        }
                    }
                },
            }
            #[cfg(target_os = "macos")]
            {
                use std::os::unix::fs::MetadataExt;
                let fullfsync_trusted = fullfsync_by_dev
                    .get(&stage.meta.dev())
                    .copied()
                    .unwrap_or(false);
                if macos_publish_ready_use_barrier(verify, mode, fullfsync_trusted) {
                    crate::platform::sync_apple_fsync(stage.tmp.as_file())
                        .map_err(|e| anyhow::Error::new(e).context("落盘失败，未提交文件"))?;
                } else {
                    sync_file_durable(stage.tmp.as_file(), true)?;
                }
            }
            #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
            {
                let _ = mode;
                sync_file_durable(stage.tmp.as_file(), true)?;
            }
            if verify {
                verify_stream_stage(stage.tmp.as_file_mut(), file.data())?;
            }
            publish(file, stage, target)
        })();
        Some((file.op_id, outcome))
    };
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let serial = files.len() <= 1
        || (cfg!(target_os = "linux")
            && !verify
            && matches!(
                mode,
                ReadyFlushMode::Deferred | ReadyFlushMode::PreSyncedTrusted
            )
            && all_trusted);
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    let serial = files.len() <= 1;
    if serial {
        files.into_iter().filter_map(finish).collect()
    } else {
        files.into_par_iter().filter_map(finish).collect()
    }
}

pub type Publication = (i64, u32, u64, ArchiveOutcome);

const DEFAULT_SYNC_PARENT: bool = cfg!(all(
    unix,
    not(any(target_os = "linux", target_os = "android"))
));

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
        DEFAULT_SYNC_PARENT,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn publish_stage_with_parent_sync(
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
    sync_parent: bool,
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
        sync_parent,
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
        DEFAULT_SYNC_PARENT,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn publish_stage_in_dir_with_parent_sync(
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
    sync_parent: bool,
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
        sync_parent,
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
    sync_parent: bool,
) -> Result<Publication> {
    policy.require_writable()?;
    check_policy()?;
    ensure!(
        replace || expected.is_none(),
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
    if replace && deletion == Deletion::Versions && custom_vf.is_empty() {
        let mut published_dst: Option<PathBuf> = None;
        let outcome = archive_and_commit(
            policy,
            root,
            rel,
            expected,
            version_style,
            timestamp_tag,
            retain,
            sync_parent,
            cancel,
            check_policy,
            |dst| {
                tmp.persist(dst, false)?;
                published_dst = Some(dst.to_path_buf());
                Ok(())
            },
        )?;
        if let Some(ref dst) = published_dst {
            if sync_parent {
                sync_parent_dir_checked(dst)?;
            }
            host.on_file_published(dst);
        }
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
            Ok(())
        })? {
            if sync_parent {
                sync_parent_dir_checked(&target)?;
            }
            host.on_file_published(&target);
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
        let result = move_and_commit(&target, &backup, |dst| tmp.persist(dst, false));
        if result.is_ok()
            && let Err(error) = host.recycle_file(&backup)
        {
            outcome.warning = format!("移至远程回收站失败 {}：{error}", backup.display());
        }
        let _ = fs::remove_dir(dir);
        result?;
        if sync_parent {
            sync_parent_dir_checked(&target)?;
        }
        host.on_file_published(&target);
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
            sync_parent,
            cancel,
            check_policy,
            |dst, overwrite| tmp.persist(dst, overwrite),
        )?;
        if sync_parent {
            sync_parent_dir_checked(&target)?;
        }
        host.on_file_published(&target);
        return Ok((sec, nsec, file_id, outcome));
    }
    let overwrite = replace && deletion == Deletion::Permanent;
    if overwrite {
        clear_readonly_windows(&target);
    }
    tmp.persist(&target, overwrite)?;
    if sync_parent {
        sync_parent_dir_checked(&target)?;
    }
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
                if is_syncfs_trusted_fd(&dir) {
                    rustix::fs::syncfs(&dir)?;
                } else {
                    match dir.sync_all() {
                        Ok(()) => {}
                        Err(e) if is_tolerable_dir_sync_error(&e) => {}
                        Err(e) => return Err(e.into()),
                    }
                }
            }
            #[cfg(target_os = "android")]
            {
                use std::os::unix::fs::OpenOptionsExt;
                let dir = File::options()
                    .read(true)
                    .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
                    .open(&root)
                    .or_else(|_| File::open(&root))?;
                let mut need_dir_sync = !is_syncfs_trusted_fd(&dir);
                if !need_dir_sync {
                    match rustix::fs::syncfs(&dir) {
                        Ok(()) => {}
                        Err(
                            rustix::io::Errno::NOSYS
                            | rustix::io::Errno::PERM
                            | rustix::io::Errno::ACCESS
                            | rustix::io::Errno::INVAL
                            | rustix::io::Errno::OPNOTSUPP,
                        ) => {
                            need_dir_sync = true;
                        }
                        Err(e) => return Err(e.into()),
                    }
                }
                if need_dir_sync {
                    match dir.sync_all() {
                        Ok(()) => {}
                        Err(e) if is_tolerable_dir_sync_error(&e) => {}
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
            {
                let dir = File::open(&root)?;
                match dir.sync_all() {
                    Ok(()) => {}
                    Err(e) if is_tolerable_dir_sync_error(&e) => {}
                    Err(e) => return Err(e.into()),
                }
            }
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
    emit: impl FnMut(Vec<DeltaOp<'static>>) -> Result<()>,
) -> Result<(u64, [u8; 16], u64)> {
    build_delta_ops_with_checkpoints(f, size, sig, cancel, 0, |_, _| {}, emit)
}

pub fn build_delta_ops_with_checkpoints(
    f: &mut File,
    size: u64,
    sig: &DeltaSigResp,
    cancel: &AtomicBool,
    checkpoint_stride: u64,
    mut on_checkpoint: impl FnMut(u64, &XxHash3_128),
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
    let mut next_ckpt = checkpoint_stride;

    while total_size < size {
        ensure!(!cancel.load(Relaxed), "操作已取消");
        let filled = (size - total_size).min(bs as u64) as usize;
        f.read_exact(&mut buf[..filled])?;
        let block = &buf[..filled];
        full_hash.write(block);
        total_size += filled as u64;
        if checkpoint_stride > 0 && total_size >= next_ckpt {
            on_checkpoint(total_size, &full_hash);
            next_ckpt = ((total_size / checkpoint_stride) + 1) * checkpoint_stride;
        }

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::DefaultPeerHost;

    fn test_policy(tmp: &Path) -> SecurityPolicy {
        SecurityPolicy::new(tmp.join("sdata"), AccessScope::FullAccess, false)
    }

    #[cfg(unix)]
    #[test]
    fn scan_tree_emits_scan_error_for_non_utf8_filename_without_aborting() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("good.txt"), b"hello").unwrap();
        let bad_name = OsStr::from_bytes(b"bad_\xff_name.txt");
        fs::write(root.join(bad_name), b"non-utf8").unwrap();

        let policy = test_policy(tmp.path());
        let cancel = AtomicBool::new(false);
        let req = ScanTreeReq {
            root_path: root.to_string_lossy().into_owned(),
            link_mode: LinkMode::Exclude,
            filters: sfs_protocol::types::Filters::default(),
            sub_path: String::new(),
            need_file_id: false,
            non_recursive: false,
        };
        let mut all_entries = Vec::new();
        scan_tree_streaming(
            &policy,
            &req,
            &DefaultPeerHost,
            &cancel,
            &|| Ok(()),
            |batches| {
                for b in batches {
                    all_entries.extend(b.entries);
                }
                Ok(())
            },
        )
        .unwrap();

        assert!(
            all_entries
                .iter()
                .any(|e| e.name == "good.txt" && e.flags & SCAN_FLAG_SCAN_ERROR == 0),
            "valid sibling file must still be scanned"
        );
        let bad = all_entries
            .iter()
            .find(|e| e.flags & SCAN_FLAG_SCAN_ERROR != 0)
            .expect("non-UTF-8 entry must emit SCAN_FLAG_SCAN_ERROR");
        assert!(bad.name.contains("bad_") && bad.name.contains("_name.txt"));
        assert!(bad.reason.as_deref().unwrap_or("").contains("UTF-8"));
    }

    #[cfg(unix)]
    #[test]
    fn check_names_and_validation_names_ignore_unrelated_non_utf8_sibling() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        let sub = root.join("sub");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("good.txt"), b"hello").unwrap();
        let bad_name = OsStr::from_bytes(b"unrelated_\xff_sibling.txt");
        if fs::write(sub.join(bad_name), b"non-utf8").is_err() {
            // Filesystems that forbid non-UTF-8 names (e.g. macOS APFS) cannot construct this case.
            return;
        }

        let policy = test_policy(tmp.path());
        let cancel = AtomicBool::new(false);

        // 1. `check_names` must succeed when an unrelated non-UTF-8 sibling exists.
        let mut w = BinWriter::with_capacity(64);
        w.put_str(&root.to_string_lossy());
        w.put_str("sub");
        w.put_varu64(2);
        w.put_u8(1);
        w.put_bytes(b"good.txt");
        w.put_u8(0);
        w.put_bytes(b"new.txt");
        check_names(&policy, &w.0, &cancel)
            .expect("check_names must ignore unrelated non-UTF-8 siblings");

        // 2. `check_validation_names` (called by `batch_validate(names=true)`) must also succeed.
        let meta = fs::symlink_metadata(sub.join("good.txt")).unwrap();
        let (sec, nsec) = system_time_to_sec_nsec(meta.modified().unwrap());
        let req = BatchValidateReq {
            root_path: root.to_string_lossy().into_owned(),
            items: vec![
                ValidateItemReq {
                    op_id: 1,
                    rel_path: "sub/good.txt".into(),
                    expect_exists: true,
                    expect_dir: false,
                    expect_symlink: false,
                    expect_size: 5,
                    expect_mtime_sec: sec,
                    expect_mtime_nsec: nsec,
                    seconds_only: false,
                    expected_file_id: meta_file_id(&meta),
                    expected_hash: None,
                },
                ValidateItemReq {
                    op_id: 2,
                    rel_path: "sub/new.txt".into(),
                    expect_exists: false,
                    expect_dir: false,
                    expect_symlink: false,
                    expect_size: 0,
                    expect_mtime_sec: 0,
                    expect_mtime_nsec: 0,
                    seconds_only: false,
                    expected_file_id: 0,
                    expected_hash: None,
                },
            ],
        };
        check_validation_names(&policy, &req, &cancel)
            .expect("check_validation_names must ignore unrelated non-UTF-8 siblings");
        let resp = batch_validate(&policy, &req, &cancel, &|| Ok(())).unwrap();
        assert!(resp.mismatches.is_empty());
    }

    #[test]
    fn batch_validate_caches_parents_and_handles_missing_and_existing_entries() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(root.join("sub/a.txt"), b"abc").unwrap();
        fs::write(root.join("sub/b.txt"), b"defg").unwrap();
        let ma = fs::symlink_metadata(root.join("sub/a.txt")).unwrap();
        let (sec_a, nsec_a) = system_time_to_sec_nsec(ma.modified().unwrap());
        let mb = fs::symlink_metadata(root.join("sub/b.txt")).unwrap();
        let (sec_b, nsec_b) = system_time_to_sec_nsec(mb.modified().unwrap());

        let policy = test_policy(tmp.path());
        let cancel = AtomicBool::new(false);
        let req = BatchValidateReq {
            root_path: root.to_string_lossy().into_owned(),
            items: vec![
                ValidateItemReq {
                    op_id: 1,
                    rel_path: "sub/a.txt".into(),
                    expect_exists: true,
                    expect_dir: false,
                    expect_symlink: false,
                    expect_size: 3,
                    expect_mtime_sec: sec_a,
                    expect_mtime_nsec: nsec_a,
                    seconds_only: false,
                    expected_file_id: meta_file_id(&ma),
                    expected_hash: None,
                },
                ValidateItemReq {
                    op_id: 2,
                    rel_path: "sub/b.txt".into(),
                    expect_exists: true,
                    expect_dir: false,
                    expect_symlink: false,
                    expect_size: 4,
                    expect_mtime_sec: sec_b,
                    expect_mtime_nsec: nsec_b,
                    seconds_only: false,
                    expected_file_id: meta_file_id(&mb),
                    expected_hash: None,
                },
                // Non-existent nested parent with expect_exists == false must succeed cleanly.
                ValidateItemReq {
                    op_id: 3,
                    rel_path: "new_dir/deep/file.txt".into(),
                    expect_exists: false,
                    expect_dir: false,
                    expect_symlink: false,
                    expect_size: 0,
                    expect_mtime_sec: 0,
                    expect_mtime_nsec: 0,
                    seconds_only: false,
                    expected_file_id: 0,
                    expected_hash: None,
                },
                // Non-existent nested parent with expect_exists == true must report mismatch.
                ValidateItemReq {
                    op_id: 4,
                    rel_path: "new_dir/deep/missing.txt".into(),
                    expect_exists: true,
                    expect_dir: false,
                    expect_symlink: false,
                    expect_size: 10,
                    expect_mtime_sec: 0,
                    expect_mtime_nsec: 0,
                    seconds_only: false,
                    expected_file_id: 0,
                    expected_hash: None,
                },
                // Regular file used as parent dir must report mismatch.
                ValidateItemReq {
                    op_id: 5,
                    rel_path: "sub/a.txt/child.txt".into(),
                    expect_exists: false,
                    expect_dir: false,
                    expect_symlink: false,
                    expect_size: 0,
                    expect_mtime_sec: 0,
                    expect_mtime_nsec: 0,
                    seconds_only: false,
                    expected_file_id: 0,
                    expected_hash: None,
                },
            ],
        };
        let resp = batch_validate(&policy, &req, &cancel, &|| Ok(())).unwrap();
        let ids: Vec<u32> = resp.mismatches.iter().map(|m| m.op_id).collect();
        assert_eq!(ids, vec![4, 5]);
    }

    #[test]
    fn archive_or_trash_file_matches_shared_layout_and_retries_collisions() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        fs::create_dir_all(root.join("sub")).unwrap();
        let policy = test_policy(tmp.path());
        let cancel = AtomicBool::new(false);
        let ok_pol = || Ok(());

        // 1. Style::Replace uses `.shadowfilesync/versions/latest/<rel>` and falls back to
        //    `.shadowfilesync/versions/.shadowfilesync/latest-<depth>/<rel>` on file/dir conflict.
        let f1 = root.join("item");
        fs::write(&f1, b"file-v1").unwrap();
        archive_or_trash_file(
            &policy,
            &root,
            &f1,
            "item",
            Deletion::Versions,
            "",
            Style::Replace,
            "2026-01-01 120000",
            &DefaultPeerHost,
            &cancel,
            &ok_pol,
        )
        .unwrap();
        assert_eq!(
            fs::read(root.join(".shadowfilesync/versions/latest/item")).unwrap(),
            b"file-v1"
        );

        // Now `item` becomes a directory containing `nested.txt`; `latest/item` is a file so it
        // must fall back to `.shadowfilesync/versions/.shadowfilesync/latest-2/item/nested.txt`.
        fs::create_dir_all(root.join("item")).unwrap();
        let f2 = root.join("item/nested.txt");
        fs::write(&f2, b"nested-v1").unwrap();
        archive_or_trash_file(
            &policy,
            &root,
            &f2,
            "item/nested.txt",
            Deletion::Versions,
            "",
            Style::Replace,
            "2026-01-01 120000",
            &DefaultPeerHost,
            &cancel,
            &ok_pol,
        )
        .unwrap();
        assert_eq!(
            fs::read(
                root.join(".shadowfilesync/versions/.shadowfilesync/latest-2/item/nested.txt")
            )
            .unwrap(),
            b"nested-v1"
        );

        // 2. Style::File uses `.shadowfilesync/versions/.shadowfilesync/files/...` and bumps
        //    timestamp `+1s` on `AlreadyExists` instead of appending non-standard `(2)` suffixes.
        let doc = root.join("sub/doc.txt");
        fs::write(&doc, b"copy-1").unwrap();
        archive_or_trash_file(
            &policy,
            &root,
            &doc,
            "sub/doc.txt",
            Deletion::Versions,
            "",
            Style::File,
            "2026-01-01 120000",
            &DefaultPeerHost,
            &cancel,
            &ok_pol,
        )
        .unwrap();
        fs::write(&doc, b"copy-2").unwrap();
        archive_or_trash_file(
            &policy,
            &root,
            &doc,
            "sub/doc.txt",
            Deletion::Versions,
            "",
            Style::File,
            "2026-01-01 120000",
            &DefaultPeerHost,
            &cancel,
            &ok_pol,
        )
        .unwrap();
        let files_dir = root.join(".shadowfilesync/versions/.shadowfilesync/files/sub");
        assert_eq!(
            fs::read(files_dir.join("doc.txt 2026-01-01 120000.txt")).unwrap(),
            b"copy-1"
        );
        assert_eq!(
            fs::read(files_dir.join("doc.txt 2026-01-01 120001.txt")).unwrap(),
            b"copy-2"
        );

        // 2b. Style::Folder intermediate file-vs-dir conflict bumps `+1s` cleanly.
        let collision_file = root.join("clash");
        fs::write(&collision_file, b"as-file").unwrap();
        archive_or_trash_file(
            &policy,
            &root,
            &collision_file,
            "clash",
            Deletion::Versions,
            "",
            Style::Folder,
            "2026-01-01 120000",
            &DefaultPeerHost,
            &cancel,
            &ok_pol,
        )
        .unwrap();
        fs::create_dir_all(root.join("clash")).unwrap();
        let collision_child = root.join("clash/inside.txt");
        fs::write(&collision_child, b"as-child").unwrap();
        archive_or_trash_file(
            &policy,
            &root,
            &collision_child,
            "clash/inside.txt",
            Deletion::Versions,
            "",
            Style::Folder,
            "2026-01-01 120000",
            &DefaultPeerHost,
            &cancel,
            &ok_pol,
        )
        .unwrap();
        assert_eq!(
            fs::read(root.join(".shadowfilesync/versions/2026-01-01 120000/clash")).unwrap(),
            b"as-file"
        );
        assert_eq!(
            fs::read(root.join(".shadowfilesync/versions/2026-01-01 120001/clash/inside.txt"))
                .unwrap(),
            b"as-child"
        );

        // 3. Style::File with >255-byte stamped filename falls back to Style::Folder.
        let long_name = format!("{}.txt", "a".repeat(240));
        let long_path = root.join(&long_name);
        fs::write(&long_path, b"long-file").unwrap();
        archive_or_trash_file(
            &policy,
            &root,
            &long_path,
            &long_name,
            Deletion::Versions,
            "",
            Style::File,
            "2026-01-01 120000",
            &DefaultPeerHost,
            &cancel,
            &ok_pol,
        )
        .unwrap();
        assert_eq!(
            fs::read(
                root.join(".shadowfilesync/versions/2026-01-01 120000")
                    .join(&long_name)
            )
            .unwrap(),
            b"long-file"
        );

        // 4. Custom version folder: Style::Folder bumps `+1s` on leaf & intermediate file-vs-dir
        //    collisions; Style::File uses FreeFileSync `{name} {tag}{ext}` (including dotfiles &
        //    >255-byte fallback to Style::Folder); Style::Replace falls back to `latest-<depth>/`.
        let vroot = tmp.path().join("custom_versions");
        let cfile = root.join("sub/c.txt");
        fs::write(&cfile, b"custom-1").unwrap();
        archive_custom_and_commit(
            &policy,
            &cfile,
            "sub/c.txt",
            &vroot.to_string_lossy(),
            Style::Folder,
            "2026-01-01 120000",
            false,
            &cancel,
            &ok_pol,
            |_, _| Ok(()),
        )
        .unwrap();
        fs::write(&cfile, b"custom-2").unwrap();
        archive_custom_and_commit(
            &policy,
            &cfile,
            "sub/c.txt",
            &vroot.to_string_lossy(),
            Style::Folder,
            "2026-01-01 120000",
            true,
            &cancel,
            &ok_pol,
            |_, _| Ok(()),
        )
        .unwrap();
        assert_eq!(
            fs::read(vroot.join("2026-01-01 120000/sub/c.txt")).unwrap(),
            b"custom-1"
        );
        assert_eq!(
            fs::read(vroot.join("2026-01-01 120001/sub/c.txt")).unwrap(),
            b"custom-2"
        );

        // Custom Style::File `{name} {tag}{ext}`, dotfile `.env`, `+1s` bump, and >255 fallback.
        let vfile_root = tmp.path().join("custom_file_style");
        let env_file = root.join(".env");
        fs::write(&env_file, b"SECRET=1").unwrap();
        archive_custom_and_commit(
            &policy,
            &env_file,
            ".env",
            &vfile_root.to_string_lossy(),
            Style::File,
            "2026-01-01 120000",
            false,
            &cancel,
            &ok_pol,
            |_, _| Ok(()),
        )
        .unwrap();
        fs::write(&env_file, b"SECRET=2").unwrap();
        archive_custom_and_commit(
            &policy,
            &env_file,
            ".env",
            &vfile_root.to_string_lossy(),
            Style::File,
            "2026-01-01 120000",
            true,
            &cancel,
            &ok_pol,
            |_, _| Ok(()),
        )
        .unwrap();
        assert_eq!(
            fs::read(vfile_root.join(".env 2026-01-01 120000.env")).unwrap(),
            b"SECRET=1"
        );
        assert_eq!(
            fs::read(vfile_root.join(".env 2026-01-01 120001.env")).unwrap(),
            b"SECRET=2"
        );

        let custom_doc = root.join("sub/report.txt");
        fs::write(&custom_doc, b"rep-1").unwrap();
        archive_custom_and_commit(
            &policy,
            &custom_doc,
            "sub/report.txt",
            &vfile_root.to_string_lossy(),
            Style::File,
            "2026-01-01 120000",
            false,
            &cancel,
            &ok_pol,
            |_, _| Ok(()),
        )
        .unwrap();
        assert_eq!(
            fs::read(vfile_root.join("sub/report.txt 2026-01-01 120000.txt")).unwrap(),
            b"rep-1"
        );

        let long_custom = root.join(&long_name);
        fs::write(&long_custom, b"long-custom").unwrap();
        archive_custom_and_commit(
            &policy,
            &long_custom,
            &long_name,
            &vfile_root.to_string_lossy(),
            Style::File,
            "2026-01-01 120000",
            false,
            &cancel,
            &ok_pol,
            |_, _| Ok(()),
        )
        .unwrap();
        assert_eq!(
            fs::read(vfile_root.join("2026-01-01 120000").join(&long_name)).unwrap(),
            b"long-custom"
        );

        // Custom Style::Replace depth-scoped fallback when an archived file collides with a dir.
        let vrep_root = tmp.path().join("custom_replace");
        let rep_file = root.join("node");
        fs::write(&rep_file, b"node-file").unwrap();
        archive_custom_and_commit(
            &policy,
            &rep_file,
            "node",
            &vrep_root.to_string_lossy(),
            Style::Replace,
            "",
            false,
            &cancel,
            &ok_pol,
            |_, _| Ok(()),
        )
        .unwrap();
        assert_eq!(fs::read(vrep_root.join("node")).unwrap(), b"node-file");
        fs::create_dir_all(root.join("node")).unwrap();
        let rep_child = root.join("node/leaf.txt");
        fs::write(&rep_child, b"node-leaf").unwrap();
        archive_custom_and_commit(
            &policy,
            &rep_child,
            "node/leaf.txt",
            &vrep_root.to_string_lossy(),
            Style::Replace,
            "",
            true,
            &cancel,
            &ok_pol,
            |_, _| Ok(()),
        )
        .unwrap();
        assert_eq!(
            fs::read(vrep_root.join("latest-2/node/leaf.txt")).unwrap(),
            b"node-leaf"
        );
    }

    #[test]
    fn batch_ops_preserve_committed_prefix_outcomes_on_mid_batch_revocation_or_cancel() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        fs::create_dir_all(&root).unwrap();
        let root_wire = SecurityPolicy::to_wire_path(&root);
        let policy = test_policy(tmp.path());

        // 1. batch_delete: item 0 archives with receipt, item 1 hits policy revocation (ERR_READ_ONLY),
        //    item 2 must remain untouched on disk and outcome 0's ok+archive receipt is preserved!
        let f0 = root.join("a.txt");
        let f1 = root.join("b.txt");
        let f2 = root.join("c.txt");
        fs::write(&f0, b"alpha").unwrap();
        fs::write(&f1, b"bravo").unwrap();
        fs::write(&f2, b"charlie").unwrap();
        let make_del_item = |op_id: u32, name: &str| {
            let meta = fs::symlink_metadata(root.join(name)).unwrap();
            let (sec, nsec) = system_time_to_sec_nsec(meta.modified().unwrap());
            BatchDeleteItem {
                op_id,
                rel_path: name.to_owned(),
                is_dir: false,
                expected_size: meta.len(),
                expected_mtime_sec: sec,
                expected_mtime_nsec: nsec,
                expected_file_id: meta_file_id(&meta),
                expected_hash: None,
            }
        };
        let del_req = BatchDeleteReq {
            retain: true,
            continue_on_error: true,
            root_path: root_wire.clone(),
            deletion: Deletion::Versions,
            version_folder: String::new(),
            version_style: Style::Folder,
            timestamp_tag: "2026-01-01 120000".into(),
            items: vec![
                make_del_item(10, "a.txt"),
                make_del_item(11, "b.txt"),
                make_del_item(12, "c.txt"),
            ],
        };
        let cancel = AtomicBool::new(false);
        let calls = AtomicU32::new(0);
        let del_out = batch_delete(&policy, &del_req, &DefaultPeerHost, &cancel, &|| {
            // Item 0 calls refresh_policy once at loop top and inside archive_and_commit;
            // revoke policy once item 0 has already been archived (after `a.txt` is gone).
            calls.fetch_add(1, Relaxed);
            if !f0.exists() {
                bail!("ERR_READ_ONLY: 远程已切换为只读模式");
            }
            Ok(None)
        })
        .unwrap();
        assert_eq!(del_out.len(), 3);
        assert_eq!(del_out[0].op_id, 10);
        assert!(del_out[0].ok);
        assert!(
            del_out[0].archive.is_some(),
            "committed ArchiveReceipt for item 0 must be preserved"
        );
        assert_eq!(del_out[1].op_id, 11);
        assert!(!del_out[1].ok);
        assert!(
            del_out[1].error.starts_with("ERR_READ_ONLY:"),
            "{}",
            del_out[1].error
        );
        assert_eq!(del_out[2].op_id, 12);
        assert!(!del_out[2].ok);
        assert!(
            f1.exists() && f2.exists(),
            "items after revocation must not be deleted"
        );

        // 2. batch_move: item 0 succeeds, cancel flips before item 1 -> returns Ok(out) with
        //    item 0 ok:true and item 1 ok:false (ERR_CANCELLED:).
        let move_cancel = AtomicBool::new(false);
        let move_req = BatchMoveReq {
            root_path: root_wire.clone(),
            items: vec![
                BatchMoveItem {
                    op_id: 20,
                    from_rel: "b.txt".into(),
                    to_rel: "b_moved.txt".into(),
                    is_dir: false,
                    expected: None,
                },
                BatchMoveItem {
                    op_id: 21,
                    from_rel: "c.txt".into(),
                    to_rel: "c_moved.txt".into(),
                    is_dir: false,
                    expected: None,
                },
            ],
        };
        let move_out = batch_move(&policy, &move_req, &move_cancel, &|| {
            if root.join("b_moved.txt").exists() {
                move_cancel.store(true, Relaxed);
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(move_out.len(), 2);
        assert!(move_out[0].ok);
        assert!(!move_out[1].ok);
        assert!(
            move_out[1].error.starts_with("ERR_CANCELLED:"),
            "{}",
            move_out[1].error
        );
        assert!(root.join("b_moved.txt").exists());
        assert!(root.join("c.txt").exists() && !root.join("c_moved.txt").exists());

        // 3. batch_mkdir: item 0 succeeds, policy revoked before item 1 -> returns Ok(out) with
        //    item 0 ok:true and item 1 ok:false (ERR_AUTH:).
        let mkdir_req = BatchMkdirReq {
            require_absent: false,
            continue_on_error: true,
            root_path: root_wire,
            rel_dirs: vec![(30, "d0".into()), (31, "d1".into())],
        };
        let mkdir_out = batch_mkdir(&policy, &mkdir_req, &|| {
            if root.join("d0").exists() {
                bail!("ERR_AUTH: 授权范围已收窄");
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(mkdir_out.len(), 2);
        assert!(mkdir_out[0].ok);
        assert!(!mkdir_out[1].ok);
        assert!(
            mkdir_out[1].error.starts_with("ERR_AUTH:"),
            "{}",
            mkdir_out[1].error
        );
        assert!(root.join("d0").is_dir());
        assert!(!root.join("d1").exists());
    }

    #[test]
    fn publish_stage_rolls_back_archived_target_when_expected_is_none_and_persist_fails() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        fs::create_dir_all(&root).unwrap();
        let policy = test_policy(tmp.path());
        let cancel = AtomicBool::new(false);

        let target = root.join("doc.txt");
        fs::write(&target, b"original-data").unwrap();

        let mut stage = StageFile::in_dir(&root).unwrap();
        stage.write_all(b"new-v2").unwrap();
        stage.flush().unwrap();
        let tamper_handle = stage.as_file().try_clone().unwrap();
        let sealed = PeerStage::seal(stage, 6).unwrap();

        // First check_policy runs at start of `publish_stage_inner` (before `tmp.check()`).
        // Second check_policy runs inside `archive_and_commit` right before `move_and_commit`,
        // where mutating the sealed stage forces `tmp.persist(dst, false)` to fail AFTER
        // `target` has already been moved into `.shadowfilesync/versions/...`.
        let policy_calls = AtomicU32::new(0);
        let tamper_mutex = Mutex::new(());
        let res = publish_stage(
            &policy,
            &root,
            "doc.txt",
            sealed,
            true,
            None,
            Deletion::Versions,
            "",
            Style::Folder,
            "2026-01-01 120000",
            false,
            &DefaultPeerHost,
            &cancel,
            &|| {
                let n = policy_calls.fetch_add(1, Relaxed);
                if n == 1 {
                    let _g = tamper_mutex.lock().unwrap();
                    let mut h = tamper_handle.try_clone().unwrap();
                    h.seek(SeekFrom::End(0)).unwrap();
                    h.write_all(b"EXTRA").unwrap();
                    h.flush().unwrap();
                }
                Ok(())
            },
        );
        assert!(res.is_err(), "tampered stage persist must fail");

        assert_eq!(
            fs::read(&target).unwrap(),
            b"original-data",
            "failed persist must atomically restore original target when expected is None"
        );
        assert!(
            !root
                .join(".shadowfilesync/versions/2026-01-01 120000/doc.txt")
                .exists(),
            "rolled-back archive copy must not be left behind"
        );
    }

    #[test]
    fn build_delta_ops_with_checkpoints_records_exact_prefix_hashes() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("src.bin");
        let data: Vec<u8> = (0..(200 * 1024u32)).map(|i| (i % 251) as u8).collect();
        fs::write(&path, &data).unwrap();
        let mut f = File::open(&path).unwrap();
        let sig = DeltaSigResp {
            file_size: 0,
            block_size: 16 * 1024,
            block_hashes: Vec::new(),
        };
        let cancel = AtomicBool::new(false);
        let mut ckpts = Vec::new();
        let (total, full_hash, _) = build_delta_ops_with_checkpoints(
            &mut f,
            data.len() as u64,
            &sig,
            &cancel,
            64 * 1024,
            |off, h| ckpts.push((off, h.clone().finish_128().to_le_bytes())),
            |_| Ok(()),
        )
        .unwrap();
        assert_eq!(total, data.len() as u64);
        assert_eq!(full_hash, XxHash3_128::oneshot(&data).to_le_bytes());
        assert_eq!(ckpts.len(), 3); // 64 KiB, 128 KiB, 192 KiB
        for (off, hash) in ckpts {
            assert_eq!(
                hash,
                XxHash3_128::oneshot(&data[..off as usize]).to_le_bytes()
            );
        }
    }

    #[test]
    fn publish_ready_handles_deferred_new_and_verified_readback() {
        let tmp = tempfile::tempdir().unwrap();
        let buf = crate::stream::Buffer::new(1024 * 1024);
        let stopped = AtomicBool::new(false);

        let make_staged = |op_id: u32, name: &str, payload: &[u8], corrupt_stage: bool| {
            let mut cursor = std::io::Cursor::new(payload);
            let (raw, _) = encode_stream_file(
                &mut cursor,
                op_id,
                0,
                name,
                (0, 0),
                0o644,
                payload.len() as u64,
            )
            .unwrap();
            let sf = decode_stream_file(raw).unwrap();
            let mut st = StageFile::in_dir(tmp.path()).unwrap();
            if corrupt_stage {
                let mut bad = payload.to_vec();
                bad[0] ^= 0xFF;
                st.write_all(&bad).unwrap();
            } else {
                st.write_all(payload).unwrap();
            }
            st.flush().unwrap();
            let stage = PeerStage::seal(st, payload.len() as u64).unwrap();
            let space = crate::client::CreditSpace::untracked(
                buf.reserve(payload.len(), &stopped).unwrap(),
            );
            StagedFile {
                _space: space,
                file: sf,
                stage: Ok(Some((stage, tmp.path().join(name)))),
            }
        };

        // 1. Brand-new small files with verify = false, flush_before_publish = false publish cleanly.
        let batch_new = vec![
            make_staged(1, "a.txt", b"alpha", false),
            make_staged(2, "b.txt", b"beta", false),
        ];
        let out_new = publish_ready(batch_new, false, false, |_, stage, dst| {
            stage.persist(&dst, false)
        });
        assert_eq!(out_new.len(), 2);
        for (_, r) in out_new {
            r.unwrap();
        }
        assert_eq!(fs::read(tmp.path().join("a.txt")).unwrap(), b"alpha");
        assert_eq!(fs::read(tmp.path().join("b.txt")).unwrap(), b"beta");

        // 2. Verified small files drop page cache + read back: good stage commits, corrupted stage fails!
        let batch_verify = vec![
            make_staged(3, "good.txt", b"verified-ok", false),
            make_staged(4, "bad.txt", b"verified-bad", true),
        ];
        let out_verify = publish_ready(batch_verify, true, false, |_, stage, dst| {
            stage.persist(&dst, false)
        });
        assert_eq!(out_verify.len(), 2);
        let mut map: HashMap<u32, Result<()>> = out_verify.into_iter().collect();
        map.remove(&3).unwrap().unwrap();
        assert!(map.remove(&4).unwrap().is_err());
        assert_eq!(
            fs::read(tmp.path().join("good.txt")).unwrap(),
            b"verified-ok"
        );
        assert!(!tmp.path().join("bad.txt").exists());

        // 3. `publish_ready_ex` with `ReadyFlushMode::PerFile` flushes each file individually
        //    (bypassing volume `syncfs`) and still enforces read-back verification when requested.
        let batch_force = vec![
            make_staged(5, "force-a.txt", b"force-alpha", false),
            make_staged(6, "force-b.txt", b"force-beta", false),
        ];
        let out_force = publish_ready_ex(
            batch_force,
            false,
            ReadyFlushMode::PerFile,
            |_, stage, dst| stage.persist(&dst, false),
        );
        assert_eq!(out_force.len(), 2);
        for (_, r) in out_force {
            r.unwrap();
        }
        assert_eq!(
            fs::read(tmp.path().join("force-a.txt")).unwrap(),
            b"force-alpha"
        );
        assert_eq!(
            fs::read(tmp.path().join("force-b.txt")).unwrap(),
            b"force-beta"
        );

        let batch_force_verify = vec![
            make_staged(7, "force-good.txt", b"force-ok", false),
            make_staged(8, "force-bad.txt", b"force-bad", true),
        ];
        let out_force_verify = publish_ready_ex(
            batch_force_verify,
            true,
            ReadyFlushMode::PerFile,
            |_, stage, dst| stage.persist(&dst, false),
        );
        assert_eq!(out_force_verify.len(), 2);
        let mut force_map: HashMap<u32, Result<()>> = out_force_verify.into_iter().collect();
        force_map.remove(&7).unwrap().unwrap();
        assert!(force_map.remove(&8).unwrap().is_err());
        assert_eq!(
            fs::read(tmp.path().join("force-good.txt")).unwrap(),
            b"force-ok"
        );
        assert!(!tmp.path().join("force-bad.txt").exists());

        // 4. `publish_ready_ex` with `ReadyFlushMode::BatchSync`: exercises both multi-file
        //    volume `syncfs` and single-file per-batch `trusted_by_dev` lookup paths.
        let batch_flush_multi = vec![
            make_staged(9, "flush-a.txt", b"flush-alpha", false),
            make_staged(10, "flush-b.txt", b"flush-beta", false),
        ];
        let out_flush_multi = publish_ready_ex(
            batch_flush_multi,
            false,
            ReadyFlushMode::BatchSync,
            |_, stage, dst| stage.persist(&dst, false),
        );
        assert_eq!(out_flush_multi.len(), 2);
        for (_, r) in out_flush_multi {
            r.unwrap();
        }
        assert_eq!(
            fs::read(tmp.path().join("flush-a.txt")).unwrap(),
            b"flush-alpha"
        );
        assert_eq!(
            fs::read(tmp.path().join("flush-b.txt")).unwrap(),
            b"flush-beta"
        );

        let batch_flush_single = vec![make_staged(11, "flush-one.txt", b"flush-solo", false)];
        let out_flush_single = publish_ready_ex(
            batch_flush_single,
            false,
            ReadyFlushMode::BatchSync,
            |_, stage, dst| stage.persist(&dst, false),
        );
        assert_eq!(out_flush_single.len(), 1);
        out_flush_single.into_iter().next().unwrap().1.unwrap();
        assert_eq!(
            fs::read(tmp.path().join("flush-one.txt")).unwrap(),
            b"flush-solo"
        );

        // 5. `publish_ready_ex` with `ReadyFlushMode::PreSyncedTrusted` and `ReadyFlushMode::Deferred`:
        //    skips redundant `syncfs` on pre-synced trusted mounts while still verifying corrupted
        //    readbacks when `verify = true`.
        let batch_presynced = vec![
            make_staged(12, "pre-a.txt", b"pre-alpha", false),
            make_staged(13, "pre-b.txt", b"pre-beta", false),
        ];
        let out_presynced = publish_ready_ex(
            batch_presynced,
            false,
            ReadyFlushMode::PreSyncedTrusted,
            |_, stage, dst| stage.persist(&dst, false),
        );
        assert_eq!(out_presynced.len(), 2);
        for (_, r) in out_presynced {
            r.unwrap();
        }
        assert_eq!(
            fs::read(tmp.path().join("pre-a.txt")).unwrap(),
            b"pre-alpha"
        );
        assert_eq!(fs::read(tmp.path().join("pre-b.txt")).unwrap(), b"pre-beta");

        let batch_presynced_verify = vec![
            make_staged(14, "pre-good.txt", b"pre-ok", false),
            make_staged(15, "pre-bad.txt", b"pre-bad", true),
        ];
        let out_presynced_verify = publish_ready_ex(
            batch_presynced_verify,
            true,
            ReadyFlushMode::PreSyncedTrusted,
            |_, stage, dst| stage.persist(&dst, false),
        );
        let mut pre_map: HashMap<u32, Result<()>> = out_presynced_verify.into_iter().collect();
        pre_map.remove(&14).unwrap().unwrap();
        assert!(pre_map.remove(&15).unwrap().is_err());
        assert_eq!(
            fs::read(tmp.path().join("pre-good.txt")).unwrap(),
            b"pre-ok"
        );
        assert!(!tmp.path().join("pre-bad.txt").exists());

        let batch_deferred_explicit = vec![make_staged(16, "def-a.txt", b"def-alpha", false)];
        let out_def = publish_ready_ex(
            batch_deferred_explicit,
            false,
            ReadyFlushMode::Deferred,
            |_, stage, dst| stage.persist(&dst, false),
        );
        assert_eq!(out_def.len(), 1);
        out_def.into_iter().next().unwrap().1.unwrap();
        assert_eq!(
            fs::read(tmp.path().join("def-a.txt")).unwrap(),
            b"def-alpha"
        );
    }

    #[test]
    fn is_syncfs_trusted_magic_filters_fuse_sdcardfs_smb_and_9p() {
        // Native filesystems are trusted.
        assert!(is_syncfs_trusted_magic(0xef53)); // EXT4_SUPER_MAGIC
        assert!(is_syncfs_trusted_magic(0x0102_1994)); // TMPFS_MAGIC
        assert!(is_syncfs_trusted_magic(0x9123_683e)); // BTRFS_SUPER_MAGIC
        assert!(is_syncfs_trusted_magic(0x5846_5342)); // XFS_SUPER_MAGIC
        assert!(is_syncfs_trusted_magic(0xf2f5_2010)); // F2FS_SUPER_MAGIC

        // Untrusted virtual/network/overlay filesystems are rejected.
        assert!(!is_syncfs_trusted_magic(0x6573_5546)); // FUSE_SUPER_MAGIC
        assert!(!is_syncfs_trusted_magic(0x5dca_2df5)); // SDCARDFS_SUPER_MAGIC
        assert!(!is_syncfs_trusted_magic(0xb550_ca10)); // SDCARDFS_LEGACY_MAGIC (Android 8.x)
        assert!(!is_syncfs_trusted_magic(0xff53_4d42)); // CIFS_SUPER_MAGIC
        assert!(!is_syncfs_trusted_magic(0xfe53_4d42)); // SMB2_SUPER_MAGIC
        assert!(!is_syncfs_trusted_magic(0x517b)); // SMB_SUPER_MAGIC
        assert!(!is_syncfs_trusted_magic(0x0102_1997)); // V9FS_MAGIC

        // Sign-extended 32-bit `FsWord` values on armv7/i686 must still be rejected.
        assert!(!is_syncfs_trusted_magic(0xffff_ffff_b550_ca10));
        assert!(!is_syncfs_trusted_magic(0xffff_ffff_ff53_4d42));
        assert!(!is_syncfs_trusted_magic(0xffff_ffff_fe53_4d42));
    }

    #[test]
    fn macos_fullfsync_fstype_requires_local_apfs_or_journaled_hfs() {
        const MNT_LOCAL: u32 = 0x0000_1000;
        const MNT_JOURNALED: u32 = 0x0080_0000;

        assert!(is_macos_fullfsync_fstype(
            b"apfs",
            MNT_LOCAL,
            MNT_LOCAL,
            MNT_JOURNALED
        ));
        assert!(is_macos_fullfsync_fstype(
            b"hfs",
            MNT_LOCAL | MNT_JOURNALED,
            MNT_LOCAL,
            MNT_JOURNALED
        ));
        // Non-journaled HFS+, network/virtual mounts, FAT32/exFAT, and non-local mounts fail.
        assert!(!is_macos_fullfsync_fstype(
            b"hfs",
            MNT_LOCAL,
            MNT_LOCAL,
            MNT_JOURNALED
        ));
        assert!(!is_macos_fullfsync_fstype(
            b"apfs",
            0,
            MNT_LOCAL,
            MNT_JOURNALED
        ));
        assert!(!is_macos_fullfsync_fstype(
            b"smbfs",
            0,
            MNT_LOCAL,
            MNT_JOURNALED
        ));
        assert!(!is_macos_fullfsync_fstype(
            b"exfat",
            MNT_LOCAL,
            MNT_LOCAL,
            MNT_JOURNALED
        ));
        assert!(!is_macos_fullfsync_fstype(
            b"msdos",
            MNT_LOCAL,
            MNT_LOCAL,
            MNT_JOURNALED
        ));
        assert!(!is_macos_fullfsync_fstype(
            b"macfuse",
            MNT_LOCAL,
            MNT_LOCAL,
            MNT_JOURNALED
        ));
    }

    #[test]
    fn supports_volume_syncfs_detects_local_tempdir_and_rejects_missing() {
        let tmp = tempfile::tempdir().unwrap();
        #[cfg(target_os = "linux")]
        {
            let dir = File::open(tmp.path()).unwrap();
            let expected = rustix::fs::fstatfs(&dir).is_ok_and(|st| {
                #[allow(clippy::unnecessary_cast)]
                let magic = st.f_type as u64;
                is_syncfs_trusted_magic(magic)
            });
            assert_eq!(is_syncfs_trusted_fd(&dir), expected);
            assert_eq!(supports_volume_syncfs(tmp.path()), expected);
            assert!(!supports_volume_syncfs(&tmp.path().join("missing-subdir")));
        }
        #[cfg(target_os = "android")]
        {
            let _ = supports_volume_syncfs(tmp.path());
            assert!(!supports_volume_syncfs(&tmp.path().join("missing-subdir")));
        }
        #[cfg(target_os = "macos")]
        {
            let dir = File::open(tmp.path()).unwrap();
            let _ = is_macos_fullfsync_fd(&dir);
            let _ = supports_fullfsync(tmp.path());
            assert!(!supports_fullfsync(&tmp.path().join("missing-subdir")));
        }
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        assert!(!supports_volume_syncfs(tmp.path()));
    }

    #[test]
    fn macos_publish_ready_use_barrier_requires_deferred_unverified_fullfsync() {
        // Only unverified Deferred stages on verified fullfsync macOS mounts use sync_apple_fsync.
        assert!(macos_publish_ready_use_barrier(
            false,
            ReadyFlushMode::Deferred,
            true
        ));
        // Untrusted mounts (SMB/NFS/exFAT/FAT32/macFUSE/non-journaled HFS+) always force full sync.
        assert!(!macos_publish_ready_use_barrier(
            false,
            ReadyFlushMode::Deferred,
            false
        ));
        // Verify or any non-Deferred mode always forces full sync even on fullfsync mounts.
        assert!(!macos_publish_ready_use_barrier(
            true,
            ReadyFlushMode::Deferred,
            true
        ));
        assert!(!macos_publish_ready_use_barrier(
            false,
            ReadyFlushMode::BatchSync,
            true
        ));
        assert!(!macos_publish_ready_use_barrier(
            false,
            ReadyFlushMode::PreSyncedTrusted,
            true
        ));
        assert!(!macos_publish_ready_use_barrier(
            false,
            ReadyFlushMode::PerFile,
            true
        ));
    }

    #[test]
    fn sync_parent_dir_checked_and_error_classification() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("a.txt");
        fs::write(&file, b"ok").unwrap();
        sync_parent_dir_checked(&file).unwrap();
        sync_parent_dir_checked(Path::new("relative_only.txt")).unwrap();
        sync_parent_dir_checked(Path::new("/")).unwrap();

        #[cfg(unix)]
        {
            assert!(
                sync_parent_dir_checked(&tmp.path().join("missing-parent/a.txt")).is_err(),
                "missing parent open error must propagate"
            );
            assert!(
                sync_parent_dir_checked(&file.join("not-a-dir-child")).is_err(),
                "non-directory parent ENOTDIR must propagate"
            );
            let real_dir = tmp.path().join("real_dir");
            fs::create_dir_all(&real_dir).unwrap();
            let link_dir = tmp.path().join("link_dir");
            std::os::unix::fs::symlink(&real_dir, &link_dir).unwrap();
            sync_parent_dir_checked(&link_dir.join("child.txt")).unwrap();
        }

        // Only Unsupported / InvalidInput / PermissionDenied are tolerated; real I/O errors fail.
        assert!(is_tolerable_dir_sync_error(&std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "unsupported"
        )));
        assert!(is_tolerable_dir_sync_error(&std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "einval"
        )));
        assert!(is_tolerable_dir_sync_error(&std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "eperm"
        )));
        assert!(!is_tolerable_dir_sync_error(&std::io::Error::other("eio")));
        #[cfg(unix)]
        {
            assert!(!is_tolerable_dir_sync_error(
                &std::io::Error::from_raw_os_error(libc::EIO)
            ));
            assert!(!is_tolerable_dir_sync_error(
                &std::io::Error::from_raw_os_error(libc::ENOSPC)
            ));
            assert!(!is_tolerable_dir_sync_error(
                &std::io::Error::from_raw_os_error(libc::EROFS)
            ));
        }
    }

    #[test]
    fn unix_archive_needs_parent_sync_detects_cross_dev_version_folder() {
        assert!(unix_archive_needs_parent_sync(true, Some(1), Some(1)));
        assert!(!unix_archive_needs_parent_sync(false, Some(1), Some(1)));
        assert!(unix_archive_needs_parent_sync(false, Some(1), Some(2)));
        assert!(unix_archive_needs_parent_sync(false, None, Some(1)));
        assert!(unix_archive_needs_parent_sync(false, Some(1), None));
    }

    #[test]
    fn publish_stage_with_parent_sync_variants_commit_cleanly() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        fs::create_dir_all(&root).unwrap();
        let policy = SecurityPolicy::new(tmp.path().join("data"), AccessScope::FullAccess, false);
        let host = crate::host::DefaultPeerHost;
        let cancel = AtomicBool::new(false);
        let ok_policy = || Ok(());

        let mut st1 = StageFile::in_dir(&root).unwrap();
        st1.write_all(b"deferred-parent").unwrap();
        let stage1 = PeerStage::seal(st1, 15).unwrap();
        publish_stage_with_parent_sync(
            &policy,
            &root,
            "deferred.txt",
            stage1,
            false,
            None,
            Deletion::Permanent,
            "",
            Style::Replace,
            "",
            false,
            &host,
            &cancel,
            &ok_policy,
            false,
        )
        .unwrap();
        assert_eq!(
            fs::read(root.join("deferred.txt")).unwrap(),
            b"deferred-parent"
        );

        let canon_root = root.canonicalize().unwrap();
        let mut st2 = StageFile::in_dir(&root).unwrap();
        st2.write_all(b"in-dir-parent").unwrap();
        let stage2 = PeerStage::seal(st2, 13).unwrap();
        publish_stage_in_dir_with_parent_sync(
            &policy,
            &root,
            &canon_root,
            "in_dir.txt",
            "in_dir.txt",
            stage2,
            false,
            None,
            Deletion::Permanent,
            "",
            Style::Replace,
            "",
            false,
            &host,
            &cancel,
            &ok_policy,
            true,
        )
        .unwrap();
        assert_eq!(fs::read(root.join("in_dir.txt")).unwrap(), b"in-dir-parent");

        // Built-in versioned overwrite (Style::Folder + Style::Replace) with sync_parent threaded.
        let mut st3 = StageFile::in_dir(&root).unwrap();
        st3.write_all(b"v2-folder").unwrap();
        let stage3 = PeerStage::seal(st3, 9).unwrap();
        publish_stage_with_parent_sync(
            &policy,
            &root,
            "deferred.txt",
            stage3,
            true,
            None,
            Deletion::Versions,
            "",
            Style::Folder,
            "2026-01-01 120000",
            false,
            &host,
            &cancel,
            &ok_policy,
            true,
        )
        .unwrap();
        assert_eq!(fs::read(root.join("deferred.txt")).unwrap(), b"v2-folder");
        assert_eq!(
            fs::read(root.join(".shadowfilesync/versions/2026-01-01 120000/deferred.txt")).unwrap(),
            b"deferred-parent"
        );

        let mut st4 = StageFile::in_dir(&root).unwrap();
        st4.write_all(b"v3-replace").unwrap();
        let stage4 = PeerStage::seal(st4, 10).unwrap();
        publish_stage_with_parent_sync(
            &policy,
            &root,
            "deferred.txt",
            stage4,
            true,
            None,
            Deletion::Versions,
            "",
            Style::Replace,
            "",
            false,
            &host,
            &cancel,
            &ok_policy,
            true,
        )
        .unwrap();
        assert_eq!(fs::read(root.join("deferred.txt")).unwrap(), b"v3-replace");
        assert_eq!(
            fs::read(root.join(".shadowfilesync/versions/latest/deferred.txt")).unwrap(),
            b"v2-folder"
        );

        // Custom version_folder overwrite with sync_parent threaded.
        let vfolder = tmp.path().join("ext_versions");
        let mut st5 = StageFile::in_dir(&root).unwrap();
        st5.write_all(b"v4-custom").unwrap();
        let stage5 = PeerStage::seal(st5, 9).unwrap();
        publish_stage_with_parent_sync(
            &policy,
            &root,
            "deferred.txt",
            stage5,
            true,
            None,
            Deletion::Versions,
            &vfolder.to_string_lossy(),
            Style::Replace,
            "",
            false,
            &host,
            &cancel,
            &ok_policy,
            true,
        )
        .unwrap();
        assert_eq!(fs::read(root.join("deferred.txt")).unwrap(), b"v4-custom");
        assert_eq!(
            fs::read(vfolder.join("deferred.txt")).unwrap(),
            b"v3-replace"
        );
    }
}
