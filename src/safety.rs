//! Shared safety utilities: poison-tolerant mutex helpers, bounded file reads,
//! symlink-safe local opens, parent-directory fsync, and child-process env scrubbing.
use anyhow::{Context, Result, bail, ensure};
use std::{
    ffi::OsStr,
    fs::{File, OpenOptions},
    io::{self, Read},
    path::Path,
    process::{Command, Stdio},
    sync::{Mutex, MutexGuard},
};

pub const MAX_CONFIG_BYTES: u64 = 16 * 1024 * 1024;
pub const MAX_LEDGER_BYTES: u64 = 32 * 1024 * 1024;

pub trait MutexExt<T> {
    fn lock_ok(&self) -> MutexGuard<'_, T>;
}

impl<T> MutexExt<T> for Mutex<T> {
    fn lock_ok(&self) -> MutexGuard<'_, T> {
        self.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Open a local file without following a trailing symlink where the OS supports it.
pub fn open_nofollow(path: &Path, options: &mut OpenOptions) -> io::Result<File> {
    open_nofollow_with_meta(path, options).map(|(file, _)| file)
}

/// Return the metadata used to approve this open. It is only an initial
/// observation, never a substitute for the checks after reading or writing.
pub(crate) fn open_nofollow_with_meta(
    path: &Path,
    options: &mut OpenOptions,
) -> io::Result<(File, std::fs::Metadata)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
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

pub fn open_read_nofollow(path: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    open_nofollow(path, &mut opts)
}

/// Read at most `max_bytes` from an already-opened handle.
pub fn read_file_limited(file: File, max_bytes: u64, label: &Path) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .with_context(|| format!("无法读取 {}", label.display()))?;
    ensure!(
        bytes.len() as u64 <= max_bytes,
        "文件超过大小上限（{max_bytes} 字节）：{}",
        label.display()
    );
    Ok(bytes)
}

/// Open a regular file (following symlinks for user-chosen configs, rejecting special/huge files)
/// and read at most `max_bytes`.
pub fn read_limited(path: &Path, max_bytes: u64) -> Result<Vec<u8>> {
    let mut options = File::options();
    options.read(true);
    #[cfg(unix)]
    {
        // A FIFO blocks in open(), before we can check the handle's type.
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options
        .open(path)
        .with_context(|| format!("无法打开 {}", path.display()))?;
    let meta = file
        .metadata()
        .with_context(|| format!("无法读取文件信息 {}", path.display()))?;
    ensure!(meta.is_file(), "目标不是普通文件：{}", path.display());
    read_file_limited(file, max_bytes, path)
}

pub fn read_to_string_limited(path: &Path, max_bytes: u64) -> Result<String> {
    let bytes = read_limited(path, max_bytes)?;
    String::from_utf8(bytes).with_context(|| format!("文件不是有效的 UTF-8：{}", path.display()))
}

#[cfg(any(unix, test))]
fn is_sync_unsupported(err: &io::Error, enotty: i32) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::Unsupported | io::ErrorKind::InvalidInput
    ) || err.raw_os_error() == Some(enotty)
}

#[cfg(any(target_os = "macos", test))]
fn retry_eintr(mut op: impl FnMut() -> io::Result<()>) -> io::Result<()> {
    loop {
        match op() {
            Ok(()) => return Ok(()),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
}

#[cfg(any(target_os = "macos", test))]
fn flush_barrier_then_fsync(
    barrier: impl FnMut() -> io::Result<()>,
    fsync: impl FnMut() -> io::Result<()>,
    enotty: i32,
) -> io::Result<()> {
    match retry_eintr(barrier) {
        Ok(()) => Ok(()),
        Err(err) if is_sync_unsupported(&err, enotty) => retry_eintr(fsync),
        Err(err) => Err(err),
    }
}

#[cfg(any(target_os = "macos", test))]
fn sync_full_then_barrier_then_fsync(
    full: impl FnMut() -> io::Result<()>,
    barrier: impl FnMut() -> io::Result<()>,
    fsync: impl FnMut() -> io::Result<()>,
    enotty: i32,
) -> io::Result<()> {
    match retry_eintr(full) {
        Ok(()) => Ok(()),
        Err(err) if is_sync_unsupported(&err, enotty) => {
            flush_barrier_then_fsync(barrier, fsync, enotty)
        }
        Err(err) => Err(err),
    }
}

#[cfg(any(target_os = "macos", test))]
fn flush_directory_fallback(
    full: impl FnMut() -> io::Result<()>,
    barrier: impl FnMut() -> io::Result<()>,
    fsync: impl FnMut() -> io::Result<()>,
    enotty: i32,
) -> io::Result<()> {
    match sync_full_then_barrier_then_fsync(full, barrier, fsync, enotty) {
        Ok(()) => Ok(()),
        Err(err) if is_sync_unsupported(&err, enotty) => Ok(()),
        Err(err) => Err(err),
    }
}

#[cfg(target_os = "macos")]
fn macos_barrier_fsync(fd: std::os::fd::RawFd) -> io::Result<()> {
    // SAFETY: `fd` belongs to a live `File` descriptor for this synchronous call.
    if unsafe { libc::fcntl(fd, libc::F_BARRIERFSYNC) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(target_os = "macos")]
fn macos_posix_fsync(fd: std::os::fd::RawFd) -> io::Result<()> {
    // SAFETY: `fd` belongs to a live `File` descriptor for this synchronous call.
    if unsafe { libc::fsync(fd) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Issue a macOS drive-level write-ordering barrier (`F_BARRIERFSYNC`) without
/// `F_FULLFSYNC`'s full drive-cache flush stall, falling back to `fsync` on
/// mounts that do not support `F_BARRIERFSYNC`.
#[cfg(target_os = "macos")]
pub(crate) fn flush_file_data(file: &File) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let fd = file.as_raw_fd();
    flush_barrier_then_fsync(
        || macos_barrier_fsync(fd),
        || macos_posix_fsync(fd),
        libc::ENOTTY,
    )
}

/// Flush file data and metadata durably across platforms.
/// On macOS, degrades `F_FULLFSYNC` (`sync_all`) -> `F_BARRIERFSYNC` -> `fsync`
/// when a mount reports `Unsupported`, `InvalidInput`, or `ENOTTY`.
pub(crate) fn sync_file_durable(file: &File) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd;
        let fd = file.as_raw_fd();
        sync_full_then_barrier_then_fsync(
            || file.sync_all(),
            || macos_barrier_fsync(fd),
            || macos_posix_fsync(fd),
            libc::ENOTTY,
        )
    }
    #[cfg(not(target_os = "macos"))]
    {
        file.sync_all()
    }
}

// Some network and removable filesystems do not implement directory
// fsync. Only ignore an explicit lack of support, never EIO or ENOSPC.
#[cfg(unix)]
pub fn flush_directory(dir: &File) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd;
        let fd = dir.as_raw_fd();
        flush_directory_fallback(
            || dir.sync_all(),
            || macos_barrier_fsync(fd),
            || macos_posix_fsync(fd),
            libc::ENOTTY,
        )
    }
    #[cfg(not(target_os = "macos"))]
    {
        match dir.sync_all() {
            Err(e) if is_sync_unsupported(&e, libc::ENOTTY) => Ok(()),
            result => result,
        }
    }
}

pub fn sync_parent_dir_checked(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        File::open(parent)
            .and_then(|dir| flush_directory(&dir))
            .with_context(|| format!("文件已写入，但无法确认目录已落盘：{}", parent.display()))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

pub fn sync_parent_dir(path: &Path) {
    let _ = sync_parent_dir_checked(path);
}

/// Strip every `SFS_*` environment variable (case-insensitive) from a child process.
pub fn scrub_sfs_env(cmd: &mut Command) {
    for (key, _) in std::env::vars_os() {
        let lower = key.to_string_lossy().to_ascii_lowercase();
        if lower.starts_with("sfs_") {
            cmd.env_remove(&key);
        }
    }
}

// Dropping Child leaves a zombie on Unix. A thread per detached program
// would also accumulate when several long-running apps are launched.
struct Reaper {
    running: bool,
    children: Vec<(std::process::Child, Option<String>)>,
}

fn reaper() -> io::Result<MutexGuard<'static, Reaper>> {
    static QUEUE: Mutex<Reaper> = Mutex::new(Reaper {
        running: false,
        children: Vec::new(),
    });
    let mut queue = QUEUE.lock_ok();
    if !queue.running {
        std::thread::Builder::new()
            .name("child-wait".into())
            .spawn(|| {
                loop {
                    {
                        let mut queue = QUEUE.lock_ok();
                        queue.children.retain_mut(|(child, name)| {
                            match child.try_wait() {
                                Ok(None) => return true,
                                Ok(Some(status)) if !status.success() => {
                                    if let Some(name) = name {
                                        eprintln!("同步后命令 {name} 退出异常：{status}");
                                    }
                                }
                                _ => {}
                            }
                            false
                        });
                        if queue.children.is_empty() {
                            queue.running = false;
                            queue.children = Vec::new();
                            return;
                        }
                    }
                    std::thread::sleep(std::time::Duration::from_millis(200));
                }
            })?;
        queue.running = true;
    }
    Ok(queue)
}

pub fn spawn_detached(cmd: &mut Command) -> io::Result<()> {
    #[cfg(unix)]
    reaper()?.children.push((cmd.spawn()?, None));
    #[cfg(not(unix))]
    drop(cmd.spawn()?);
    Ok(())
}

pub fn reap_post_command(mut child: std::process::Child, name: String) -> io::Result<()> {
    match reaper() {
        Ok(mut queue) => {
            queue.children.push((child, Some(name)));
            Ok(())
        }
        Err(e) => {
            // Already running. Reap it on the desktop worker if no new thread is available.
            let _ = child.wait();
            Err(e)
        }
    }
}

/// Launch a file or URL with the OS default handler after scrubbing all `SFS_*` secrets.
pub fn open_detached_clean(target: impl AsRef<OsStr>) -> Result<()> {
    let mut commands = open::commands(target.as_ref());
    if commands.is_empty() {
        bail!("找不到系统默认打开程序");
    }
    let mut last_error = None;
    for mut cmd in commands.drain(..) {
        scrub_sfs_env(&mut cmd);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        match spawn_detached(&mut cmd) {
            Ok(()) => return Ok(()),
            Err(err) => last_error = Some(err),
        }
    }
    Err(last_error.unwrap()).context("无法启动系统默认程序")
}

/// True if `path` is a Windows UNC share or device namespace path (which can trigger SMB/NTLM).
pub fn is_windows_unc_or_device(path: &Path) -> bool {
    if cfg!(windows) {
        if let Some(std::path::Component::Prefix(prefix)) = path.components().next() {
            use std::path::Prefix;
            return !matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_));
        }
        let raw = path.to_string_lossy();
        if raw.starts_with(r"\\") || raw.starts_with("//") {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[cfg(target_os = "linux")]
    #[test]
    fn detached_viewers_are_reaped_while_the_app_stays_open() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..8 {
            let file = dir.path().join(i.to_string());
            spawn_detached(
                Command::new("sh")
                    .args(["-c", "echo $$ > \"$1\"", "sh"])
                    .arg(file),
            )
            .unwrap();
        }
        let start = std::time::Instant::now();
        for i in 0..8 {
            let file = dir.path().join(i.to_string());
            loop {
                if let Ok(pid) = fs::read_to_string(&file)
                    && !pid.trim().is_empty()
                    && !Path::new("/proc").join(pid.trim()).exists()
                {
                    break;
                }
                assert!(start.elapsed().as_secs() < 5);
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }
    }

    #[test]
    fn read_limited_rejects_oversized_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("big.json");
        fs::write(&file, vec![b'a'; 2048]).unwrap();
        assert!(read_limited(&file, 1024).is_err());
        assert_eq!(read_limited(&file, 2048).unwrap().len(), 2048);
    }

    #[cfg(unix)]
    #[test]
    fn reads_reject_pipes_and_only_config_reads_follow_links() {
        use std::ffi::CString;
        use std::os::unix::{ffi::OsStrExt, fs::symlink};
        let dir = tempfile::tempdir().unwrap();
        let pipe = dir.path().join("pipe");
        let c_pipe = CString::new(pipe.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_pipe.as_ptr(), 0o400) }, 0);
        assert!(read_limited(&pipe, 10).is_err());
        assert!(open_read_nofollow(&pipe).is_err());
        let link = dir.path().join("link");
        let target = dir.path().join("config");
        fs::write(&target, b"{}").unwrap();
        symlink(target, &link).unwrap();
        assert!(open_read_nofollow(&link).is_err());
        assert_eq!(read_limited(&link, 10).unwrap(), b"{}");
    }

    #[test]
    fn mutex_ext_recovers_after_poison() {
        let mutex = std::sync::Arc::new(Mutex::new(42u32));
        let poisoned = mutex.clone();
        let _ = std::thread::spawn(move || {
            let mut guard = poisoned.lock().unwrap();
            *guard = 99;
            panic!("intentional poison");
        })
        .join();
        assert_eq!(*mutex.lock_ok(), 99);
    }

    #[test]
    fn sync_file_durable_and_flush_directory_fallback_classification() {
        const TEST_ENOTTY: i32 = 25;

        // Ensure raw ENOTTY exercises the raw_os_error branch distinctly from ErrorKind.
        let enotty_err = io::Error::from_raw_os_error(TEST_ENOTTY);
        assert!(
            !matches!(
                enotty_err.kind(),
                io::ErrorKind::Unsupported | io::ErrorKind::InvalidInput
            ),
            "TEST_ENOTTY must exercise raw_os_error fallback"
        );
        assert!(is_sync_unsupported(&enotty_err, TEST_ENOTTY));
        assert!(is_sync_unsupported(
            &io::Error::new(io::ErrorKind::Unsupported, "enotsup"),
            TEST_ENOTTY
        ));
        assert!(is_sync_unsupported(
            &io::Error::new(io::ErrorKind::InvalidInput, "einval"),
            TEST_ENOTTY
        ));
        assert!(!is_sync_unsupported(
            &io::Error::from(io::ErrorKind::Interrupted),
            TEST_ENOTTY
        ));
        assert!(!is_sync_unsupported(
            &io::Error::new(io::ErrorKind::StorageFull, "enospc"),
            TEST_ENOTTY
        ));
        assert!(!is_sync_unsupported(
            &io::Error::from_raw_os_error(TEST_ENOTTY + 1),
            TEST_ENOTTY
        ));

        // 1. Barrier succeeds after EINTR retries without invoking fsync.
        let mut barrier_calls = 0;
        let mut fsync_calls = 0;
        flush_barrier_then_fsync(
            || {
                barrier_calls += 1;
                if barrier_calls < 3 {
                    Err(io::Error::from(io::ErrorKind::Interrupted))
                } else {
                    Ok(())
                }
            },
            || {
                fsync_calls += 1;
                Ok(())
            },
            TEST_ENOTTY,
        )
        .unwrap();
        assert_eq!(barrier_calls, 3);
        assert_eq!(fsync_calls, 0);

        // 2. Full -> barrier -> fsync degrades cleanly on Unsupported/InvalidInput/ENOTTY
        //    and retries EINTR at every stage.
        let unsupported_makers: [fn() -> io::Error; 3] = [
            || io::Error::new(io::ErrorKind::Unsupported, "enotsup"),
            || io::Error::new(io::ErrorKind::InvalidInput, "einval"),
            || io::Error::from_raw_os_error(TEST_ENOTTY),
        ];
        for make_err in unsupported_makers {
            let mut full_calls = 0;
            let mut barrier_calls = 0;
            let mut fsync_calls = 0;
            sync_full_then_barrier_then_fsync(
                || {
                    full_calls += 1;
                    if full_calls == 1 {
                        Err(io::Error::from(io::ErrorKind::Interrupted))
                    } else {
                        Err(make_err())
                    }
                },
                || {
                    barrier_calls += 1;
                    if barrier_calls == 1 {
                        Err(io::Error::from(io::ErrorKind::Interrupted))
                    } else {
                        Err(make_err())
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
                TEST_ENOTTY,
            )
            .unwrap();
            assert_eq!(full_calls, 2);
            assert_eq!(barrier_calls, 2);
            assert_eq!(fsync_calls, 2);

            // File durable sync MUST fail if fsync itself also fails (even with unsupported).
            let err = sync_full_then_barrier_then_fsync(
                || Err(make_err()),
                || Err(make_err()),
                || Err(make_err()),
                TEST_ENOTTY,
            )
            .unwrap_err();
            assert!(is_sync_unsupported(&err, TEST_ENOTTY));
        }

        // 3. Hard errors (ENOSPC/EIO/PermissionDenied/EBADF) stop immediately without falling back.
        let hard_errors = [
            io::Error::new(io::ErrorKind::StorageFull, "enospc"),
            io::Error::other("eio"),
            io::Error::new(io::ErrorKind::PermissionDenied, "eperm"),
            io::Error::from_raw_os_error(9),
        ];
        for hard_err in hard_errors {
            let expected_kind = hard_err.kind();
            let expected_raw = hard_err.raw_os_error();
            let mut slot = Some(hard_err);
            let mut barrier_calls = 0;
            let mut fsync_calls = 0;
            let got = flush_directory_fallback(
                || Err(slot.take().unwrap()),
                || {
                    barrier_calls += 1;
                    Ok(())
                },
                || {
                    fsync_calls += 1;
                    Ok(())
                },
                TEST_ENOTTY,
            )
            .unwrap_err();
            assert_eq!(got.kind(), expected_kind);
            assert_eq!(got.raw_os_error(), expected_raw);
            assert_eq!(barrier_calls, 0);
            assert_eq!(fsync_calls, 0);
        }

        // 4. flush_directory_fallback tolerates unsupported ONLY after full, barrier, AND fsync
        //    all report unsupported; a hard error on barrier or fsync MUST still propagate!
        for make_err in unsupported_makers {
            let mut full_calls = 0;
            let mut barrier_calls = 0;
            let mut fsync_calls = 0;
            flush_directory_fallback(
                || {
                    full_calls += 1;
                    Err(make_err())
                },
                || {
                    barrier_calls += 1;
                    Err(make_err())
                },
                || {
                    fsync_calls += 1;
                    Err(make_err())
                },
                TEST_ENOTTY,
            )
            .unwrap();
            assert_eq!(full_calls, 1);
            assert_eq!(barrier_calls, 1);
            assert_eq!(fsync_calls, 1);

            // Hard error on fsync after unsupported full/barrier MUST propagate.
            let err = flush_directory_fallback(
                || Err(make_err()),
                || Err(make_err()),
                || Err(io::Error::new(io::ErrorKind::StorageFull, "enospc")),
                TEST_ENOTTY,
            )
            .unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::StorageFull);
        }

        // 5. Real file & directory smoke test.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("durable.bin");
        let mut file = File::create(&path).unwrap();
        io::Write::write_all(&mut file, b"durable-sync-test").unwrap();
        sync_file_durable(&file).unwrap();
        #[cfg(target_os = "macos")]
        flush_file_data(&file).unwrap();
        #[cfg(unix)]
        flush_directory(&File::open(dir.path()).unwrap()).unwrap();
    }
}
