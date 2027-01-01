//! Only touch new objects, using their open handles where possible. In
//! particular do not change an existing destination to make a copy succeed.
use super::*;
use crate::model::MetadataOptions;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(super) use windows::compression;

pub(super) fn supported(options: MetadataOptions) -> Result<()> {
    ensure!(
        !options.audit || cfg!(windows) && options.permissions,
        "复制审计规则需在 Windows 上同时启用复制访问权限"
    );
    ensure!(
        !options.xattrs || cfg!(any(windows, target_os = "linux", target_os = "macos")),
        "当前平台无法复制扩展属性，请在同步设置中关闭此选项"
    );
    ensure!(
        !options.permissions || cfg!(any(windows, target_os = "linux", target_os = "macos")),
        "当前平台无法复制所有者和访问权限"
    );
    Ok(())
}

// Some mounted volumes report a creation time but cannot set one.
#[cfg(any(target_os = "macos", windows))]
fn basic_metadata(source: &Metadata, output: &File, modified: Option<SystemTime>) -> Result<()> {
    #[cfg(target_os = "macos")]
    use std::os::darwin::fs::FileTimesExt;
    #[cfg(windows)]
    use std::os::windows::fs::FileTimesExt;
    #[cfg(windows)]
    if source.is_dir() {
        compression(source, output);
    }
    match (source.created().ok(), modified) {
        (Some(created), Some(modified)) => {
            if output
                .set_times(
                    fs::FileTimes::new()
                        .set_created(created)
                        .set_modified(modified),
                )
                .is_err()
            {
                output.set_modified(modified)?;
            }
        }
        (Some(created), None) => {
            let _ = output.set_times(fs::FileTimes::new().set_created(created));
        }
        (None, Some(modified)) => {
            output.set_modified(modified)?;
        }
        (None, None) => {}
    }
    // Some Windows implementations reset DOS flags when setting time.
    // Apply attributes after set_times, including read-only, before sealing.
    #[cfg(windows)]
    windows::attributes(source, output)?;
    Ok(())
}

pub(super) fn copy_basic_with_meta(
    source: &Metadata,
    output: &File,
    modified: SystemTime,
) -> Result<()> {
    #[cfg(any(target_os = "macos", windows))]
    basic_metadata(source, output, Some(modified))?;
    #[cfg(not(windows))]
    if source.is_file() {
        output.set_permissions(source.permissions())?;
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    output.set_modified(modified)?;
    Ok(())
}

pub(super) fn copy_with_meta(
    input: &File,
    source: &Metadata,
    output: &File,
    options: MetadataOptions,
    modified: Option<SystemTime>,
) -> Result<()> {
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    let _ = input;
    #[cfg(windows)]
    if options.xattrs {
        windows::extended(input, output)?;
    }
    #[cfg(any(target_os = "macos", windows))]
    basic_metadata(source, output, modified)?;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if options.permissions {
        use rustix::fs::{Gid, Uid, fchown};
        use std::os::unix::fs::MetadataExt;
        let current = output.metadata()?;
        let owner = (source.uid() != current.uid()).then(|| Uid::from_raw(source.uid()));
        let group = (source.gid() != current.gid()).then(|| Gid::from_raw(source.gid()));
        if owner.is_some() || group.is_some() {
            fchown(output, owner, group).context("无法保留所有者和组，请检查目标卷和写入权限")?;
        }
    }
    // Linux requires inode write permission (MAY_WRITE) to set `user.*`
    // xattrs for non-root users, so copy them before `chmod` can strip
    // owner write bits. POSIX ACLs must still follow `chmod`, since `chmod`
    // updates the ACL access mask.
    #[cfg(target_os = "linux")]
    if options.xattrs {
        linux::xattrs(input, output)?;
    }
    // Changing owner may clear mode bits. Set the mode before restoring
    // ACLs, since a subsequent chmod can change the access mask.
    #[cfg(not(windows))]
    if source.is_file() || options.permissions {
        output.set_permissions(source.permissions())?;
    }
    #[cfg(target_os = "linux")]
    if options.permissions {
        linux::acls(input, output, source.is_dir())?;
    }
    #[cfg(target_os = "macos")]
    if options.permissions || options.xattrs {
        use std::os::fd::AsRawFd;
        let flags = if options.permissions {
            libc::COPYFILE_ACL
        } else {
            0
        } | if options.xattrs {
            libc::COPYFILE_XATTR
        } else {
            0
        };
        // SAFETY: Handles remain live. Only requested metadata is copied.
        let result = unsafe {
            libc::fcopyfile(
                input.as_raw_fd(),
                output.as_raw_fd(),
                std::ptr::null_mut(),
                flags,
            )
        };
        if result != 0 {
            return Err(std::io::Error::last_os_error()).context("无法保留访问控制列表或扩展属性");
        }
        if options.xattrs
            && let Some(modified) = modified
        {
            output.set_modified(modified)?;
        }
    }
    #[cfg(windows)]
    if options.permissions {
        windows::copy(input, output, options.audit)?;
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    if let Some(modified) = modified {
        output.set_modified(modified)?;
    }
    Ok(())
}

pub(super) fn copy(input: &File, output: &File, options: MetadataOptions) -> Result<()> {
    let source = input.metadata()?;
    copy_with_meta(input, &source, output, options, None)
}

#[cfg(unix)]
fn open_directory(path: &Path) -> Result<File> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use rustix::fs::{Mode, OFlags, open};
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        Ok(File::from(open(path, flags, Mode::empty())?))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    Ok(File::open(path)?)
}

#[cfg(windows)]
fn open_directory(path: &Path) -> Result<File> {
    windows::open(path, false)
}

#[cfg(unix)]
fn open_output_directory(path: &Path) -> Result<File> {
    open_directory(path)
}

#[cfg(windows)]
fn open_output_directory(path: &Path) -> Result<File> {
    windows::open_writable_directory(path)
}

// Only newly created directories that we own may temporarily need owner
// write permission. Keep handles up to a safe cap so deep read-only trees
// cannot exhaust RLIMIT_NOFILE; beyond the cap record (path, dev, ino) and
// re-open with O_DIRECTORY | O_NOFOLLOW + identity verification on seal.
// The lock files and shared database must be closed before sealing roots.
const MAX_DEFERRED_HANDLES: usize = 32;

enum DeferredDir {
    Handle(File, fs::Permissions),
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    Path {
        path: PathBuf,
        dev: u64,
        ino: u64,
        mode: fs::Permissions,
    },
}

#[derive(Default)]
pub(super) struct Directories {
    deferred: std::sync::Mutex<Vec<DeferredDir>>,
    // Serialize metadata publication for siblings with a common missing parent.
    pub implicit: std::sync::Mutex<()>,
}

impl Directories {
    fn seal_entry(entry: DeferredDir) -> Result<()> {
        match entry {
            DeferredDir::Handle(handle, mode) => {
                handle.set_permissions(mode).map_err(anyhow::Error::from)
            }
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            DeferredDir::Path {
                path,
                dev,
                ino,
                mode,
            } => (|| -> Result<()> {
                use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
                let handle = File::options()
                    .read(true)
                    .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
                    .open(&path)?;
                let meta = handle.metadata()?;
                ensure!(
                    (meta.dev(), meta.ino()) == (dev, ino),
                    "新建目录在恢复权限前已被替换：{}",
                    path.display()
                );
                handle.set_permissions(mode)?;
                Ok(())
            })(),
        }
    }

    pub(super) fn seal_under(&self, prefixes: &[PathBuf]) -> Result<()> {
        if prefixes.is_empty() {
            return Ok(());
        }
        let mut selected = Vec::new();
        {
            let mut deferred = self.deferred.lock_ok();
            let mut i = 0;
            while i < deferred.len() {
                let matched = match &deferred[i] {
                    DeferredDir::Handle(..) => false,
                    #[cfg(any(target_os = "macos", target_os = "linux"))]
                    DeferredDir::Path { path, .. } => prefixes.iter().any(|p| path.starts_with(p)),
                };
                if matched {
                    selected.push(deferred.remove(i));
                } else {
                    i += 1;
                }
            }
        }
        let mut result = Ok(());
        while let Some(entry) = selected.pop() {
            if let Err(error) = Self::seal_entry(entry) {
                result = Err(error).context("无法恢复新建目录的只读权限");
            }
        }
        result
    }

    pub(super) fn seal(&self) -> Result<()> {
        let mut result = Ok(());
        let mut entries = std::mem::take(&mut *self.deferred.lock_ok());
        while let Some(entry) = entries.pop() {
            if let Err(error) = Self::seal_entry(entry) {
                result = Err(error).context("无法恢复新建目录的只读权限");
            }
        }
        result
    }
}

impl Drop for Directories {
    fn drop(&mut self) {
        let _ = self.seal();
    }
}

pub(super) fn directory(
    source: &Path,
    dst: &Path,
    options: MetadataOptions,
    _pending: &Directories,
) -> Result<()> {
    #[cfg(windows)]
    let encrypted = {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_ENCRYPTED;
        source.is_absolute()
            && fs::symlink_metadata(source)?.file_attributes() & FILE_ATTRIBUTE_ENCRYPTED != 0
    };
    #[cfg(not(windows))]
    let encrypted = false;
    if options == MetadataOptions::default() && !encrypted {
        fs::create_dir(dst)?;
        #[cfg(any(target_os = "macos", windows))]
        if source.is_absolute()
            && let Ok(input) = open_directory(source)
            && let Ok(meta) = input.metadata()
            && let Ok(output) = open_output_directory(dst)
        {
            let _ = basic_metadata(&meta, &output, None);
        }
        return Ok(());
    }
    // A failed ACL/owner copy must not leave a public folder with
    // unintended inherited permissions. Publish only the finished folder.
    let mut staged = transfer::StageDir::new(dst)?;
    #[cfg(windows)]
    if encrypted {
        windows::encrypt_directory(staged.path())?;
    }
    let input = open_directory(source)?;
    let output = open_output_directory(staged.path())?;
    {
        copy(&input, &output, options)?;
        #[cfg(windows)]
        drop(output);
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        let mut defer_seal = None;
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        if options.permissions {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            let meta = output.metadata()?;
            if meta.mode() & 0o200 == 0 && meta.uid() == unsafe { libc::geteuid() } {
                output.set_permissions(fs::Permissions::from_mode(meta.mode() | 0o200))?;
                defer_seal = Some((output, meta.dev(), meta.ino(), meta.permissions()));
            }
        }
        staged.publish(dst)?;
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        if let Some((handle, dev, ino, mode)) = defer_seal {
            let mut deferred = _pending.deferred.lock_ok();
            let entry = if deferred.len() < MAX_DEFERRED_HANDLES {
                DeferredDir::Handle(handle, mode)
            } else {
                drop(handle);
                DeferredDir::Path {
                    path: dst.to_owned(),
                    dev,
                    ino,
                    mode,
                }
            };
            deferred.push(entry);
        }
    }
    Ok(())
}

pub(super) fn link(source: &Path, dst: &Path, options: MetadataOptions) -> Result<()> {
    #[cfg(target_os = "macos")]
    if options.xattrs {
        use std::{ffi::CString, os::unix::ffi::OsStrExt};
        let from = CString::new(source.as_os_str().as_bytes())?;
        let to = CString::new(dst.as_os_str().as_bytes())?;
        ensure!(
            fs::symlink_metadata(source)?.is_symlink() && fs::symlink_metadata(dst)?.is_symlink(),
            "符号链接已改变"
        );
        // Copy extended attributes directly on the symlink using XATTR_NOFOLLOW
        // so both live and dangling symlinks preserve attributes without touching referents.
        let list_len = unsafe {
            libc::listxattr(from.as_ptr(), std::ptr::null_mut(), 0, libc::XATTR_NOFOLLOW)
        };
        if list_len < 0 {
            return Err(std::io::Error::last_os_error()).context("无法读取符号链接的扩展属性列表");
        }
        if list_len > 0 {
            let mut names = vec![0u8; list_len as usize];
            let got = unsafe {
                libc::listxattr(
                    from.as_ptr(),
                    names.as_mut_ptr().cast(),
                    names.len(),
                    libc::XATTR_NOFOLLOW,
                )
            };
            if got < 0 {
                return Err(std::io::Error::last_os_error())
                    .context("无法读取符号链接的扩展属性列表");
            }
            for raw_name in names[..got as usize]
                .split(|&b| b == 0)
                .filter(|s| !s.is_empty())
            {
                let cname = CString::new(raw_name)?;
                let val_len = unsafe {
                    libc::getxattr(
                        from.as_ptr(),
                        cname.as_ptr(),
                        std::ptr::null_mut(),
                        0,
                        0,
                        libc::XATTR_NOFOLLOW,
                    )
                };
                if val_len < 0 {
                    return Err(std::io::Error::last_os_error())
                        .context("无法读取符号链接的扩展属性");
                }
                let mut val = vec![0u8; val_len as usize];
                if val_len > 0 {
                    let read = unsafe {
                        libc::getxattr(
                            from.as_ptr(),
                            cname.as_ptr(),
                            val.as_mut_ptr().cast(),
                            val.len(),
                            0,
                            libc::XATTR_NOFOLLOW,
                        )
                    };
                    if read < 0 {
                        return Err(std::io::Error::last_os_error())
                            .context("无法读取符号链接的扩展属性");
                    }
                    val.truncate(read as usize);
                }
                if unsafe {
                    libc::setxattr(
                        to.as_ptr(),
                        cname.as_ptr(),
                        val.as_ptr().cast(),
                        val.len(),
                        0,
                        libc::XATTR_NOFOLLOW,
                    )
                } != 0
                {
                    return Err(std::io::Error::last_os_error())
                        .context("无法保留符号链接的扩展属性");
                }
            }
        }
    }
    #[cfg(windows)]
    if options.xattrs {
        windows::extended(&windows::open(source, true)?, &windows::open(dst, true)?)?;
    }
    if !options.permissions {
        return Ok(());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, lchown};
        let src = fs::symlink_metadata(source)?;
        let current = fs::symlink_metadata(dst)?;
        ensure!(src.is_symlink() && current.is_symlink(), "符号链接已改变");
        if src.uid() != current.uid() || src.gid() != current.gid() {
            lchown(dst, Some(src.uid()), Some(src.gid()))
                .context("无法保留符号链接的所有者和组")?;
        }
    }
    #[cfg(windows)]
    windows::copy(
        &windows::open(source, true)?,
        &windows::open(dst, true)?,
        options.audit,
    )?;
    Ok(())
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use rustix::{
        fs::{
            XattrFlags, fgetxattr, fgetxattr_query, flistxattr, flistxattr_query, fremovexattr,
            fsetxattr,
        },
        io::Errno,
    };

    fn size(result: rustix::io::Result<usize>) -> Result<Option<usize>> {
        match result {
            Ok(n) => Ok(Some(n)),
            Err(Errno::NODATA | Errno::NOTSUP) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn attribute(input: &File, output: &File, name: &[u8], acl: bool) -> Result<()> {
        let Some(n) = size(fgetxattr_query(input, name))? else {
            ensure!(acl, "读取期间扩展属性已改变");
            // A newly created file can inherit extra entries from the
            // destination directory even when the source has no ACL.
            if size(fgetxattr_query(output, name))?.is_some() {
                fremovexattr(output, name)?;
            }
            return Ok(());
        };
        let mut value = vec![0u8; n.max(1)];
        ensure!(
            fgetxattr(input, name, &mut value[..])? == n,
            "读取期间扩展属性长度已改变"
        );
        fsetxattr(output, name, &value[..n], XattrFlags::empty())?;
        Ok(())
    }

    pub(super) fn xattrs(input: &File, output: &File) -> Result<()> {
        if let Some(n) = size(flistxattr_query(input))?
            && n != 0
        {
            let mut names = vec![0; n];
            ensure!(
                flistxattr(input, &mut names[..])? == n,
                "读取期间扩展属性列表已改变"
            );
            for name in names.split(|b| *b == 0).filter(|s| s.starts_with(b"user.")) {
                attribute(input, output, name, false).with_context(|| {
                    format!("无法复制扩展属性 {}", String::from_utf8_lossy(name))
                })?;
            }
        }
        Ok(())
    }

    pub(super) fn acls(input: &File, output: &File, dir: bool) -> Result<()> {
        attribute(input, output, b"system.posix_acl_access", true)
            .context("无法复制访问控制列表")?;
        if dir {
            attribute(input, output, b"system.posix_acl_default", true)
                .context("无法复制目录默认访问控制列表")?;
        }
        Ok(())
    }
}
