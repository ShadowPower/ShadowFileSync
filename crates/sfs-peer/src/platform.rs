//! Cross-platform file safety, locking, staging, and hashing primitives shared by
//! desktop, Android, and future mobile targets.
use anyhow::{Context, Result, ensure};
use sha2::{Digest as _, Sha256};
use std::cell::RefCell;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::{Mutex, MutexGuard};
use twox_hash::XxHash3_128;

pub trait MutexExt<T> {
    fn lock_ok(&self) -> MutexGuard<'_, T>;
}

impl<T> MutexExt<T> for Mutex<T> {
    fn lock_ok(&self) -> MutexGuard<'_, T> {
        self.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Exclusive OS advisory file lock guard.
pub struct ExclusiveLock(File);

impl ExclusiveLock {
    pub fn acquire(file: File) -> Result<Self, std::fs::TryLockError> {
        file.try_lock()?;
        Ok(Self(file))
    }
}

impl Drop for ExclusiveLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// Open a regular file without following a trailing symlink where the OS supports it.
pub fn open_nofollow(path: &Path, options: &mut OpenOptions) -> io::Result<File> {
    open_nofollow_with_meta(path, options).map(|(file, _)| file)
}

pub fn open_nofollow_with_meta(
    path: &Path,
    options: &mut OpenOptions,
) -> io::Result<(File, Metadata)> {
    open_nofollow_with_meta_inner(path, options, false)
}

fn open_nofollow_with_meta_inner(
    path: &Path,
    options: &mut OpenOptions,
    sequential_read: bool,
) -> io::Result<(File, Metadata)> {
    #[cfg(unix)]
    {
        let _ = sequential_read;
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_FLAG_SEQUENTIAL_SCAN,
        };
        let mut flags = FILE_FLAG_OPEN_REPARSE_POINT;
        if sequential_read {
            flags |= FILE_FLAG_SEQUENTIAL_SCAN;
        }
        options.custom_flags(flags);
    }
    #[cfg(not(any(unix, windows)))]
    let _ = sequential_read;
    let file = options.open(path)?;
    let meta = file.metadata()?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "拒绝通过重解析点打开文件",
            ));
        }
    }
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "目标不是普通文件",
        ));
    }
    Ok((file, meta))
}

pub fn open_read_with_meta(path: &Path) -> io::Result<(File, Metadata)> {
    open_nofollow_with_meta_inner(path, File::options().read(true), true)
}

pub fn open_read_nofollow(path: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    open_nofollow_with_meta_inner(path, &mut opts, true).map(|(file, _)| file)
}

pub fn drop_page_cache(file: &File) {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        let _ = rustix::fs::fadvise(file, 0, None, rustix::fs::Advice::DontNeed);
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd;
        unsafe {
            libc::fcntl(file.as_raw_fd(), libc::F_NOCACHE, 1);
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
    let _ = file;
}

#[cfg(any(target_os = "macos", target_os = "ios", test))]
fn is_apple_sync_unsupported(err: &io::Error) -> bool {
    #[cfg(unix)]
    if err.raw_os_error() == Some(libc::ENOTTY) {
        return true;
    }
    matches!(
        err.kind(),
        io::ErrorKind::Unsupported | io::ErrorKind::InvalidInput
    )
}

#[cfg(any(target_os = "macos", target_os = "ios", test))]
fn sync_apple_durable_with(
    tolerate_unsupported: bool,
    full: impl FnOnce() -> io::Result<()>,
    mut barrier: impl FnMut() -> io::Result<()>,
    mut fsync: impl FnMut() -> io::Result<()>,
) -> io::Result<()> {
    match full() {
        Ok(()) => Ok(()),
        Err(e)
            if is_apple_sync_unsupported(&e)
                || (tolerate_unsupported && e.kind() == io::ErrorKind::PermissionDenied) =>
        {
            loop {
                match barrier() {
                    Ok(()) => return Ok(()),
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                    Err(err) if is_apple_sync_unsupported(&err) => break,
                    Err(err)
                        if tolerate_unsupported
                            && err.kind() == io::ErrorKind::PermissionDenied =>
                    {
                        break;
                    }
                    Err(err) => return Err(err),
                }
            }
            loop {
                match fsync() {
                    Ok(()) => return Ok(()),
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                    Err(err)
                        if tolerate_unsupported
                            && (is_apple_sync_unsupported(&err)
                                || err.kind() == io::ErrorKind::PermissionDenied) =>
                    {
                        return Ok(());
                    }
                    Err(err) => return Err(err),
                }
            }
        }
        Err(e) => Err(e),
    }
}

/// Apple (`macos`/`ios`) durability helper: `File::sync_all()` / `sync_data()` invoke
/// `fcntl(F_FULLFSYNC)` exclusively, which fails with `ENOTSUP`/`EINVAL`/`ENOTTY` on SMB, NFS,
/// FUSE, and some FAT32/exFAT mounts. Fall back to `fcntl(F_BARRIERFSYNC)` and then
/// `libc::fsync(fd)` when `F_FULLFSYNC` is unsupported.
#[cfg(any(target_os = "macos", target_os = "ios"))]
pub fn sync_apple_durable(file: &File, tolerate_unsupported: bool) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let fd = file.as_raw_fd();
    sync_apple_durable_with(
        tolerate_unsupported,
        || file.sync_all(),
        || {
            if unsafe { libc::fcntl(fd, libc::F_BARRIERFSYNC) } == 0 {
                Ok(())
            } else {
                Err(io::Error::last_os_error())
            }
        },
        || {
            if unsafe { libc::fsync(fd) } == 0 {
                Ok(())
            } else {
                Err(io::Error::last_os_error())
            }
        },
    )
}

/// Fast macOS UBC data-page flush with write-order barrier (`fcntl(F_BARRIERFSYNC)`),
/// falling back to `libc::fsync(fd)` only when `F_BARRIERFSYNC` is unsupported
/// (`ENOTSUP`/`EINVAL`/`ENOTTY`, e.g. SMB/NFS/FAT32/exFAT/macFUSE). Used for brand-new
/// staged files that will be sealed collectively by a subsequent directory `F_FULLFSYNC`
/// (`FlushVolumes` / `Commit::flush`).
#[cfg(target_os = "macos")]
pub fn sync_apple_fsync(file: &File) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let fd = file.as_raw_fd();
    loop {
        let rc = unsafe { libc::fcntl(fd, libc::F_BARRIERFSYNC) };
        if rc == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        if matches!(
            err.kind(),
            io::ErrorKind::Unsupported | io::ErrorKind::InvalidInput
        ) || err.raw_os_error() == Some(libc::ENOTTY)
        {
            break;
        }
        return Err(err);
    }
    loop {
        let rc = unsafe { libc::fsync(fd) };
        if rc == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return Err(err);
    }
}

/// Durably flush a staged file to disk. Always propagates I/O and ENOSPC errors;
/// on macOS/iOS falls back from `F_FULLFSYNC` to `libc::fsync` on mounts lacking `F_FULLFSYNC`,
/// and on Android/iOS only tolerates `Unsupported`/`PermissionDenied` from virtual/FUSE mounts.
pub fn sync_file_durable(file: &File, full: bool) -> Result<()> {
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        let _ = full;
        return sync_apple_durable(file, cfg!(target_os = "ios"))
            .map_err(|e| anyhow::Error::new(e).context("落盘失败，未提交文件"));
    }
    #[cfg(not(any(target_os = "macos", target_os = "ios")))]
    {
        let res = if full {
            file.sync_all()
        } else {
            file.sync_data()
        };
        match res {
            Ok(()) => Ok(()),
            #[cfg(target_os = "android")]
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::Unsupported | io::ErrorKind::PermissionDenied
                ) =>
            {
                Ok(())
            }
            Err(e) => Err(anyhow::Error::new(e).context("落盘失败，未提交文件")),
        }
    }
}

pub fn prepare_nocache_before_io(file: &File) {
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd;
        unsafe {
            libc::fcntl(file.as_raw_fd(), libc::F_NOCACHE, 1);
        }
    }
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        let _ = rustix::fs::fadvise(file, 0, None, rustix::fs::Advice::Sequential);
    }
    #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
    let _ = file;
}

/// Best-effort physical extent preallocation for a newly created file (`size >= 256 KiB`)
/// WITHOUT modifying logical EOF (`st_size` stays 0 until bytes are actually written).
/// Ignores unsupported-filesystem errors and never fails the caller.
///
/// On Linux/Android, sequential writes already get contiguous extents from kernel delayed
/// allocation (`delalloc`), whereas `fallocate(KEEP_SIZE)` zero-fills RAM pages on `tmpfs`,
/// causes extent-tree stalls on `btrfs`, and adds extra FUSE IPC overhead on Android.
/// Preallocation is therefore enabled only on Windows (NTFS) and macOS (APFS/HFS+).
pub fn preallocate_file(file: &File, size: u64) {
    if size < 256 * 1024 {
        return;
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_ALLOCATION_INFO, FileAllocationInfo, SetFileInformationByHandle,
        };
        if let Ok(alloc_size) = i64::try_from(size) {
            let info = FILE_ALLOCATION_INFO {
                AllocationSize: alloc_size,
            };
            unsafe {
                let _ = SetFileInformationByHandle(
                    file.as_raw_handle(),
                    FileAllocationInfo,
                    (&raw const info).cast(),
                    std::mem::size_of::<FILE_ALLOCATION_INFO>() as u32,
                );
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd;
        if let Ok(len) = libc::off_t::try_from(size) {
            let mut store = libc::fstore_t {
                fst_flags: libc::F_ALLOCATECONTIG | libc::F_ALLOCATEALL,
                fst_posmode: libc::F_PEOFPOSMODE,
                fst_offset: 0,
                fst_length: len,
                fst_bytesalloc: 0,
            };
            let fd = file.as_raw_fd();
            unsafe {
                if libc::fcntl(fd, libc::F_PREALLOCATE, &mut store) == -1 {
                    store.fst_flags = libc::F_ALLOCATEALL;
                    store.fst_bytesalloc = 0;
                    let _ = libc::fcntl(fd, libc::F_PREALLOCATE, &mut store);
                }
            }
        }
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    let _ = file;
}

#[cfg(windows)]
#[allow(clippy::permissions_set_readonly_false)]
pub fn clear_readonly_windows(path: &Path) {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_READ_ATTRIBUTES, FILE_WRITE_ATTRIBUTES,
    };
    if let Ok(file) = File::options()
        .access_mode(FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        && let Ok(meta) = file.metadata()
        && meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
        && meta.permissions().readonly()
    {
        let mut perms = meta.permissions();
        perms.set_readonly(false);
        let _ = file.set_permissions(perms);
    }
}

#[cfg(not(windows))]
pub fn clear_readonly_windows(_path: &Path) {}

/// Atomic no-replace rename across Linux, Android, macOS, and Windows.
/// Uses `renameat2(RENAME_NOREPLACE)` on Linux/Android/macOS with safe fallback on FUSE/FAT32.
#[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
pub fn rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
    use rustix::{
        fs::{CWD, RenameFlags, renameat_with},
        io::Errno,
    };
    // On Android shared FUSE storage (/storage/..., /sdcard/...), renameat2(NOREPLACE)
    // is universally unsupported; skip the wasted failing syscall and run the check directly.
    #[cfg(target_os = "android")]
    {
        let raw = to.as_os_str().as_encoded_bytes();
        if raw.starts_with(b"/storage/") || raw.starts_with(b"/sdcard/") {
            return match fs::symlink_metadata(to) {
                Ok(_) => Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "目标路径已存在",
                )),
                Err(e) if e.kind() == io::ErrorKind::NotFound => fs::rename(from, to),
                Err(e) => Err(e),
            };
        }
    }
    match renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE) {
        Ok(()) => Ok(()),
        #[allow(unreachable_patterns)]
        Err(Errno::INVAL | Errno::NOSYS | Errno::OPNOTSUPP | Errno::NOTSUP) => {
            match fs::symlink_metadata(to) {
                Ok(_) => Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "目标路径已存在",
                )),
                Err(e) if e.kind() == io::ErrorKind::NotFound => fs::rename(from, to),
                Err(e) => Err(e),
            }
        }
        Err(e) => Err(e.into()),
    }
}

#[cfg(windows)]
pub fn rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::MoveFileExW;
    let wide = |p: &Path| {
        p.as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect::<Vec<_>>()
    };
    let (from, to) = (wide(from), wide(to));
    if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    windows
)))]
pub fn rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
    match fs::symlink_metadata(to) {
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "目标路径已存在",
        )),
        Err(e) if e.kind() == io::ErrorKind::NotFound => fs::rename(from, to),
        Err(e) => Err(e),
    }
}

/// Private staged temp file with identity-verified atomic publish and safe cleanup.
pub struct StageFile(Option<tempfile::NamedTempFile>);

impl std::ops::Deref for StageFile {
    type Target = tempfile::NamedTempFile;
    fn deref(&self) -> &Self::Target {
        self.0.as_ref().unwrap()
    }
}

impl std::ops::DerefMut for StageFile {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.0.as_mut().unwrap()
    }
}

impl Write for StageFile {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.as_file_mut().write(data)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.as_file_mut().flush()
    }
}

impl StageFile {
    pub fn in_dir(dir: &Path) -> Result<Self> {
        let mut builder = tempfile::Builder::new();
        builder.prefix(".shadow-").suffix(".sfs_tmp");
        #[cfg(windows)]
        let file = builder
            .make_in(dir, |path| {
                // `tempfile_in` sets FILE_ATTRIBUTE_TEMPORARY and causes `persist` to
                // reset attributes to NORMAL on Windows. Create an ordinary file instead.
                File::options()
                    .read(true)
                    .write(true)
                    .create_new(true)
                    .open(path)
            })
            .with_context(|| format!("无法在 {} 创建暂存文件", dir.display()))?;
        #[cfg(not(windows))]
        let file = builder
            .tempfile_in(dir)
            .with_context(|| format!("无法在 {} 创建暂存文件", dir.display()))?;
        Ok(Self(Some(file)))
    }

    pub fn persist_checked(mut self, dst: &Path, replace: bool, sealed: &Metadata) -> Result<()> {
        self.check_sealed(sealed)?;
        let file = self.0.take().unwrap();
        #[cfg(windows)]
        {
            // Close the writable handle BEFORE rename so Windows SMB/NAS/WinFsp/Dokan
            // shares never reject persist with ERROR_SHARING_VIOLATION, and never reopen
            // `dst` post-commit (avoids spurious Windows Defender sharing-violation rollbacks).
            let (handle, temp_path) = file.into_parts();
            drop(handle);
            let res = if replace {
                temp_path.persist(dst)
            } else {
                temp_path.persist_noclobber(dst)
            };
            match res {
                Ok(()) => Ok(()),
                Err(error) => {
                    // Only allow TempPath Drop to unlink if it still looks like our sealed file.
                    let looks_ours = fs::symlink_metadata(&error.path).is_ok_and(|m| {
                        m.is_file() && !m.file_type().is_symlink() && m.len() == sealed.len()
                    });
                    if !looks_ours {
                        let _ = error.path.keep();
                    }
                    Err(error.error.into())
                }
            }
        }
        #[cfg(not(windows))]
        if replace {
            file.persist(dst).map(|_| ()).map_err(|error| {
                self.0 = Some(error.file);
                error.error.into()
            })
        } else {
            // Avoid `NamedTempFile::persist_noclobber`, which uses `hard_link` on Unix
            // and fails on Android FUSE (/storage/emulated/0) and FAT32/exFAT volumes.
            let (handle, temp_path) = file.into_parts();
            match rename_noreplace(&temp_path, dst) {
                Ok(()) => {
                    let _ = temp_path.keep();
                    drop(handle);
                    Ok(())
                }
                Err(error) => {
                    self.0 = Some(tempfile::NamedTempFile::from_parts(handle, temp_path));
                    Err(error.into())
                }
            }
        }
    }

    pub fn check_sealed(&self, sealed: &Metadata) -> Result<()> {
        let named = self.check_identity(sealed)?;
        ensure!(
            named.len() == sealed.len() && named.modified()? == sealed.modified()?,
            "暂存文件发生变化，请重新比较"
        );
        Ok(())
    }

    fn verify_name(&self) -> Result<()> {
        self.check_identity(&self.as_file().metadata()?).map(|_| ())
    }

    fn check_identity(&self, original: &Metadata) -> Result<Metadata> {
        let meta = fs::symlink_metadata(self.path())?;
        ensure!(meta.is_file(), "暂存路径类型已改变");
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            ensure!(
                (original.dev(), original.ino()) == (meta.dev(), meta.ino()),
                "暂存文件已被替换"
            );
        }
        #[cfg(windows)]
        ensure!(
            same_file::Handle::from_file(self.as_file().try_clone()?)?
                == same_file::Handle::from_path(self.path())?,
            "暂存文件已被替换"
        );
        #[cfg(not(unix))]
        let _ = original;
        Ok(meta)
    }
}

impl Drop for StageFile {
    fn drop(&mut self) {
        if self.0.is_some() {
            if self.verify_name().is_err() {
                self.disable_cleanup(true);
            } else {
                clear_readonly_windows(self.path());
            }
        }
    }
}

thread_local! {
    #[cfg_attr(target_os = "android", allow(clippy::missing_const_for_thread_local))]
    static HASH_SCRATCH: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

/// Stream-hash exactly `size` bytes from an open file using thread-local scratch memory.
pub fn peer_hash(
    file: &mut File,
    size: u64,
    dual: bool,
    mut progress: impl FnMut(u64) -> Result<()>,
) -> Result<([u8; 16], Option<[u8; 32]>)> {
    const BLOCK: usize = 256 * 1024;
    progress(0)?;
    HASH_SCRATCH.with_borrow_mut(|scratch| {
        let capacity = size.min(BLOCK as u64) as usize;
        if scratch.len() < capacity {
            scratch.resize(capacity, 0);
        }
        let result = if size <= BLOCK as u64 {
            let bytes = &mut scratch[..capacity];
            file.read_exact(bytes)?;
            progress(size)?;
            (
                XxHash3_128::oneshot(bytes).to_le_bytes(),
                dual.then(|| Sha256::digest(bytes).into()),
            )
        } else {
            let mut xxh = XxHash3_128::new();
            let mut sha = dual.then(Sha256::new);
            let mut remaining = size;
            while remaining > 0 {
                let n = remaining.min(BLOCK as u64) as usize;
                let bytes = &mut scratch[..n];
                file.read_exact(bytes)?;
                xxh.write(bytes);
                if let Some(sha) = &mut sha {
                    sha.update(bytes);
                }
                remaining -= n as u64;
                progress(n as u64)?;
            }
            (
                xxh.finish_128().to_le_bytes(),
                sha.map(|s| s.finalize().into()),
            )
        };
        ensure!(file.read(&mut [0])? == 0, "哈希校验期间文件变大");
        Ok(result)
    })
}

/// Check for FreeFileSync active write locks (`sync.ffs_lock` / `.sync.ffs_lock`).
/// Fail-closed via `symlink_metadata`: allows `Ok(())` ONLY on `ErrorKind::NotFound`,
/// rejects existing lock files (including dangling symlinks), and propagates I/O errors.
pub fn check_ffs_lock(root: &Path) -> Result<()> {
    for name in ["sync.ffs_lock", ".sync.ffs_lock"] {
        let path = root.join(name);
        match fs::symlink_metadata(&path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("无法检查目录锁：{}", path.display())),
            Ok(_) => anyhow::bail!("目标目录存在活跃的外部同步锁：{}", path.display()),
        }
    }
    Ok(())
}

/// Returns true if `err` represents an out-of-space / quota-exceeded disk error (fatal for sync).
pub fn is_disk_full_error(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        if let Some(e) = cause.downcast_ref::<io::Error>() {
            if e.kind() == io::ErrorKind::StorageFull {
                return true;
            }
            #[cfg(unix)]
            if matches!(e.raw_os_error(), Some(libc::ENOSPC | libc::EDQUOT)) {
                return true;
            }
            #[cfg(windows)]
            if matches!(e.raw_os_error(), Some(39 | 112)) {
                // ERROR_HANDLE_DISK_FULL (39), ERROR_DISK_FULL (112)
                return true;
            }
        }
        #[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
        if let Some(e) = cause.downcast_ref::<rustix::io::Errno>()
            && matches!(*e, rustix::io::Errno::NOSPC | rustix::io::Errno::DQUOT)
        {
            return true;
        }
        false
    })
}

/// Wrapper around a local `std::io::Error` that prevents network retry loops (`downcast_ref::<io::Error>()`)
/// from retrying local disk errors while still exposing the underlying `io::Error` via `.source()`
/// so `is_disk_full_error` detects `ENOSPC` / `EDQUOT` / `ERROR_DISK_FULL` reliably!
#[derive(Debug)]
pub struct LocalIoError {
    ctx: &'static str,
    source: io::Error,
}

impl LocalIoError {
    pub fn new(ctx: &'static str, source: io::Error) -> Self {
        Self { ctx, source }
    }
}

impl std::fmt::Display for LocalIoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}：{}", self.ctx, self.source)
    }
}

impl std::error::Error for LocalIoError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

/// Returns true if `err` contains an underlying OS I/O error (`std::io::Error` or Unix `Errno`),
/// distinguishing real filesystem I/O failures from symlink-traversal (`ELOOP`), Windows reparse
/// point, non-regular file, policy, or integrity rejections.
pub fn has_io_error(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        if let Some(e) = cause.downcast_ref::<io::Error>() {
            #[cfg(unix)]
            if e.raw_os_error() == Some(libc::ELOOP) {
                return false;
            }
            if e.kind() == io::ErrorKind::InvalidInput {
                let msg = e.to_string();
                if msg.contains("拒绝通过重解析点打开文件") || msg.contains("目标不是普通文件")
                {
                    return false;
                }
            }
            return true;
        }
        #[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
        if let Some(e) = cause.downcast_ref::<rustix::io::Errno>() {
            return *e != rustix::io::Errno::LOOP;
        }
        false
    })
}

/// Tag genuine OS I/O errors with `"ERR_IO: "` on remote read/stat/hash responses so clients
/// can safely skip or retry OS I/O errors without masking symlink/policy/expectation rejections.
pub fn format_remote_read_error(err: &anyhow::Error) -> String {
    let raw = format!("{err:#}");
    if has_io_error(err) && !raw.starts_with("ERR_IO:") {
        format!("ERR_IO: {raw}")
    } else {
        raw
    }
}

/// Clone a `std::io::Error` preserving its OS error code (e.g. `ENOSPC`/`EDQUOT`) or `ErrorKind`.
pub fn clone_io_error(err: &io::Error) -> io::Error {
    if let Some(code) = err.raw_os_error() {
        io::Error::from_raw_os_error(code)
    } else {
        io::Error::new(err.kind(), err.to_string())
    }
}

/// Return the structured fatal error prefix if `msg` begins with one.
pub fn fatal_error_prefix(msg: &str) -> Option<&'static str> {
    [
        "ERR_READ_ONLY:",
        "ERR_LOCK:",
        "ERR_DISK_FULL:",
        "ERR_CANCELLED:",
        "ERR_AUTH:",
    ]
    .into_iter()
    .find(|prefix| msg.starts_with(prefix))
}

/// Format a per-item error with structured fatal prefixes (`ERR_DISK_FULL:`, `ERR_CANCELLED:`,
/// `ERR_READ_ONLY:`, `ERR_LOCK:`, `ERR_AUTH:`) so resilient clients never rely on fragile
/// substring heuristics that could false-match user filenames.
pub fn format_item_error(err: &anyhow::Error, cancelled: bool) -> String {
    let raw = format!("{err:#}");
    if fatal_error_prefix(&raw).is_some() {
        return raw;
    }
    if let Some(prefix) = err
        .chain()
        .find_map(|cause| fatal_error_prefix(&cause.to_string()))
    {
        return format!("{prefix} {raw}");
    }
    if is_disk_full_error(err) {
        return format!("ERR_DISK_FULL: {raw}");
    }
    if cancelled {
        return format!("ERR_CANCELLED: {raw}");
    }
    raw
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context;

    #[test]
    fn format_item_error_preserves_nested_fatal_prefix_through_context() {
        let err = Err::<(), _>(anyhow::anyhow!("ERR_READ_ONLY: 当前为只读模式"))
            .context("无法归档或删除目标文件：foo.txt")
            .unwrap_err();
        let formatted = format_item_error(&err, false);
        assert!(formatted.starts_with("ERR_READ_ONLY:"), "{formatted}");
        assert!(formatted.contains("foo.txt"), "{formatted}");

        let auth_err = Err::<(), _>(anyhow::anyhow!("ERR_AUTH: 路径超出授权范围"))
            .context("待删除远程文件已发生变化：bar.txt")
            .unwrap_err();
        let formatted_auth = format_item_error(&auth_err, false);
        assert!(formatted_auth.starts_with("ERR_AUTH:"), "{formatted_auth}");

        // A user filename containing "ERR_AUTH:" in the middle must NOT be misclassified.
        let benign = anyhow::anyhow!("无法读取文件：docs/ERR_AUTH:notes.txt");
        assert!(fatal_error_prefix(&format_item_error(&benign, false)).is_none());
    }

    #[test]
    fn check_ffs_lock_fails_closed_on_dangling_symlink_and_lock_files() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(check_ffs_lock(tmp.path()).is_ok());

        let hidden_lock = tmp.path().join(".sync.ffs_lock");
        fs::write(&hidden_lock, b"lock").unwrap();
        assert!(check_ffs_lock(tmp.path()).is_err());
        fs::remove_file(&hidden_lock).unwrap();
        assert!(check_ffs_lock(tmp.path()).is_ok());

        #[cfg(unix)]
        {
            let dangling = tmp.path().join("sync.ffs_lock");
            std::os::unix::fs::symlink(tmp.path().join("nonexistent-target"), &dangling).unwrap();
            assert!(!dangling.exists());
            assert!(
                check_ffs_lock(tmp.path()).is_err(),
                "dangling sync.ffs_lock symlink must fail closed"
            );
        }
    }

    #[test]
    fn preallocate_file_preserves_zero_logical_eof() {
        let tmp = tempfile::tempdir().unwrap();
        let mut stage = StageFile::in_dir(tmp.path()).unwrap();
        // Below 256 KiB threshold: no-op, logical EOF remains 0.
        preallocate_file(stage.as_file(), 64 * 1024);
        assert_eq!(stage.as_file().metadata().unwrap().len(), 0);
        // At/above 256 KiB threshold: best-effort extent reservation must NOT extend logical EOF.
        preallocate_file(stage.as_file(), 1024 * 1024);
        assert_eq!(
            stage.as_file().metadata().unwrap().len(),
            0,
            "preallocate_file must not extend logical file size before data is written"
        );
        // Subsequent writes extend logical EOF normally.
        stage.write_all(b"hello-prealloc").unwrap();
        stage.flush().unwrap();
        assert_eq!(stage.as_file().metadata().unwrap().len(), 14);
    }

    #[test]
    fn open_read_helpers_read_regular_files_and_reject_symlinks() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("sample.bin");
        fs::write(&path, b"sequential-read-ok").unwrap();

        let (mut f1, meta) = open_read_with_meta(&path).unwrap();
        assert_eq!(meta.len(), 18);
        let mut buf = Vec::new();
        f1.read_to_end(&mut buf).unwrap();
        assert_eq!(buf, b"sequential-read-ok");

        let mut f2 = open_read_nofollow(&path).unwrap();
        buf.clear();
        f2.read_to_end(&mut buf).unwrap();
        assert_eq!(buf, b"sequential-read-ok");

        #[cfg(unix)]
        {
            let link = tmp.path().join("link.bin");
            std::os::unix::fs::symlink(&path, &link).unwrap();
            assert!(open_read_with_meta(&link).is_err());
            assert!(open_read_nofollow(&link).is_err());
        }
    }

    #[test]
    fn sync_apple_durable_permission_denied_falls_back_to_fsync() {
        // When F_BARRIERFSYNC returns PermissionDenied with tolerate_unsupported == true,
        // fallback must attempt fsync() before giving up.
        let mut fsync_calls = 0usize;
        sync_apple_durable_with(
            true,
            || Err(io::Error::from(io::ErrorKind::Unsupported)),
            || Err(io::Error::from(io::ErrorKind::PermissionDenied)),
            || {
                fsync_calls += 1;
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(fsync_calls, 1);

        // If fsync() also returns PermissionDenied with tolerate_unsupported == true, tolerate it.
        fsync_calls = 0;
        sync_apple_durable_with(
            true,
            || Err(io::Error::from(io::ErrorKind::Unsupported)),
            || Err(io::Error::from(io::ErrorKind::PermissionDenied)),
            || {
                fsync_calls += 1;
                Err(io::Error::from(io::ErrorKind::PermissionDenied))
            },
        )
        .unwrap();
        assert_eq!(fsync_calls, 1);

        // Real I/O error from fsync() must still propagate even with tolerate_unsupported == true.
        let err = sync_apple_durable_with(
            true,
            || Err(io::Error::from(io::ErrorKind::Unsupported)),
            || Err(io::Error::from(io::ErrorKind::PermissionDenied)),
            || Err(io::Error::other("disk i/o error")),
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Other);

        // With tolerate_unsupported == false, PermissionDenied from F_BARRIERFSYNC fails without fsync.
        fsync_calls = 0;
        let err = sync_apple_durable_with(
            false,
            || Err(io::Error::from(io::ErrorKind::Unsupported)),
            || Err(io::Error::from(io::ErrorKind::PermissionDenied)),
            || {
                fsync_calls += 1;
                Ok(())
            },
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(fsync_calls, 0);

        // Interrupted on F_BARRIERFSYNC and fsync retries cleanly.
        let mut barrier_calls = 0usize;
        fsync_calls = 0;
        sync_apple_durable_with(
            false,
            || Err(io::Error::from(io::ErrorKind::InvalidInput)),
            || {
                barrier_calls += 1;
                if barrier_calls == 1 {
                    Err(io::Error::from(io::ErrorKind::Interrupted))
                } else {
                    Err(io::Error::from(io::ErrorKind::Unsupported))
                }
            },
            || {
                fsync_calls += 1;
                if fsync_calls == 1 {
                    Err(io::Error::from(io::ErrorKind::Interrupted))
                } else {
                    Ok(())
                }
            },
        )
        .unwrap();
        assert_eq!(barrier_calls, 2);
        assert_eq!(fsync_calls, 2);

        // When F_FULLFSYNC returns PermissionDenied with tolerate_unsupported == true,
        // fallback must still try F_BARRIERFSYNC before falling back to fsync().
        barrier_calls = 0;
        fsync_calls = 0;
        sync_apple_durable_with(
            true,
            || Err(io::Error::from(io::ErrorKind::PermissionDenied)),
            || {
                barrier_calls += 1;
                Ok(())
            },
            || {
                fsync_calls += 1;
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(barrier_calls, 1);
        assert_eq!(fsync_calls, 0);

        // If F_FULLFSYNC and F_BARRIERFSYNC both return PermissionDenied with
        // tolerate_unsupported == true, fallback must try fsync() next.
        barrier_calls = 0;
        fsync_calls = 0;
        sync_apple_durable_with(
            true,
            || Err(io::Error::from(io::ErrorKind::PermissionDenied)),
            || {
                barrier_calls += 1;
                Err(io::Error::from(io::ErrorKind::PermissionDenied))
            },
            || {
                fsync_calls += 1;
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(barrier_calls, 1);
        assert_eq!(fsync_calls, 1);

        // If F_FULLFSYNC, F_BARRIERFSYNC, and fsync() all return PermissionDenied with
        // tolerate_unsupported == true, tolerate it only after trying all three.
        barrier_calls = 0;
        fsync_calls = 0;
        sync_apple_durable_with(
            true,
            || Err(io::Error::from(io::ErrorKind::PermissionDenied)),
            || {
                barrier_calls += 1;
                Err(io::Error::from(io::ErrorKind::PermissionDenied))
            },
            || {
                fsync_calls += 1;
                Err(io::Error::from(io::ErrorKind::PermissionDenied))
            },
        )
        .unwrap();
        assert_eq!(barrier_calls, 1);
        assert_eq!(fsync_calls, 1);

        // Hard I/O error from fsync() after F_FULLFSYNC PermissionDenied must still propagate.
        barrier_calls = 0;
        fsync_calls = 0;
        let err = sync_apple_durable_with(
            true,
            || Err(io::Error::from(io::ErrorKind::PermissionDenied)),
            || {
                barrier_calls += 1;
                Err(io::Error::from(io::ErrorKind::PermissionDenied))
            },
            || {
                fsync_calls += 1;
                Err(io::Error::other("disk i/o error"))
            },
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Other);
        assert_eq!(barrier_calls, 1);
        assert_eq!(fsync_calls, 1);

        // With tolerate_unsupported == false, PermissionDenied from F_FULLFSYNC fails immediately.
        barrier_calls = 0;
        fsync_calls = 0;
        let err = sync_apple_durable_with(
            false,
            || Err(io::Error::from(io::ErrorKind::PermissionDenied)),
            || {
                barrier_calls += 1;
                Ok(())
            },
            || {
                fsync_calls += 1;
                Ok(())
            },
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(barrier_calls, 0);
        assert_eq!(fsync_calls, 0);
    }
}
