//! FreeFileSync base/dir_lock.cpp waitOnDirLock. Never infer abandonment
//! from wall-clock age: server clocks and mount timestamp precision vary.
use super::*;
use std::io::ErrorKind;
#[cfg(test)]
use std::time::Instant;

pub(in crate::engine) const STALE: Duration = Duration::from_secs(12);
pub(in crate::engine) const POLL: Duration = Duration::from_secs(2);
const MAX_LEVEL: u8 = 10;
pub(in crate::engine) const MAX_BYTES: u64 = 1024 * 1024;

#[derive(PartialEq, Eq, Debug)]
struct Mark {
    id: [u8; 16],
    checksum: u32,
    size: u64,
    modified: SystemTime,
    file: FileId,
    #[cfg(windows)]
    wide: Option<(u64, [u8; 16])>,
    owner: Option<Owner>,
}

#[derive(PartialEq, Eq, Debug)]
struct Owner {
    session: u64,
    pid: u64,
}

fn parse(bytes: &[u8]) -> Option<([u8; 16], u32, Option<Owner>)> {
    let end = bytes.iter().rposition(|&b| b != b' ')?;
    if bytes[end] != b'x' {
        return None;
    }
    let (body, checksum) = bytes[..end].split_at_checked(end.checked_sub(4)?)?;
    let crc = u32::from_le_bytes(checksum.try_into().ok()?);
    if crc32fast::hash(body) != crc {
        return None;
    }
    let mut fields = body.strip_prefix(b"FreeFileSync\0\x03\0\0\0")?;
    let mut read = || {
        let (len, tail) = fields.split_at_checked(4)?;
        let (value, rest) =
            tail.split_at_checked(u32::from_le_bytes(len.try_into().ok()?) as usize)?;
        fields = rest;
        Some(value)
    };
    let id = read()?.try_into().ok()?;
    let host = read()?;
    let user = read()?;
    // Exactly two u64 fields remain (session ID, process ID).
    let (session, pid) = fields.split_at_checked(8)?;
    let owner = Owner {
        session: u64::from_le_bytes(session.try_into().ok()?),
        pid: u64::from_le_bytes(pid.try_into().ok()?),
    };
    Some((
        id,
        crc,
        (host == b"ShadowFileSync" && user == host).then_some(owner),
    ))
}

pub(in crate::engine) fn marker_signature(bytes: &[u8]) -> Option<([u8; 16], u32, usize)> {
    if bytes.len() as u64 > MAX_BYTES {
        return None;
    }
    let (id, crc, _) = parse(bytes)?;
    Some((id, crc, bytes.len()))
}

fn observe(path: &Path) -> Result<Option<Mark>> {
    let Some(meta) = apply::metadata(path)? else {
        return Ok(None);
    };
    ensure!(
        meta.is_file() && meta.len() <= MAX_BYTES,
        "无效的 FreeFileSync 目录锁：{}",
        path.display()
    );
    let file = match read_nofollow(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        other => other?,
    };
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && !special(&meta),
        "FreeFileSync 目录锁类型已改变"
    );
    #[cfg(windows)]
    let identity = file_id::handle(&file);
    #[cfg(windows)]
    let wide = file_id::wide(&file);
    #[cfg(not(windows))]
    let identity = file_id::metadata(&meta);
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 <= MAX_BYTES, "FreeFileSync 目录锁过大");
    let (id, checksum, owner) = parse(&bytes).with_context(|| {
        format!(
            "无法验证 FreeFileSync 目录锁，已保留原文件：{}",
            path.display()
        )
    })?;
    Ok(Some(Mark {
        id,
        checksum,
        owner,
        size: bytes.len() as u64,
        modified: meta.modified()?,
        file: identity,
        #[cfg(windows)]
        wide,
    }))
}

struct Waiting<'a>(&'a Progress);
impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.waiting.fetch_sub(1, Relaxed);
        self.0.lock_wait.lock_ok().take();
    }
}

// Only count time spent actively polling. A long pause or a suspended
// laptop does not constitute evidence that the other writer stopped.
pub(in crate::engine) fn poll(p: &Progress, mut delay: Duration) -> Result<()> {
    while !delay.is_zero() {
        p.check()?;
        let step = delay.min(Duration::from_millis(80));
        thread::sleep(step);
        delay -= step;
    }
    p.check()
}

// Creation and removal of the v3 marker happen inside the native lease.
// Give an overlapping writer one poll to publish or finish releasing it.
pub(super) fn native_transition(root: &Path, p: &Progress) -> Result<()> {
    p.waiting.fetch_add(1, Relaxed);
    let _waiting = Waiting(p);
    *p.lock_wait.lock_ok() = Some(format!("{}  等待目录锁交接", root.display()));
    poll(p, Duration::from_millis(250))
}

fn marker_path(root: &Path, name: &str, level: u8) -> PathBuf {
    root.join(if level == 0 {
        name.to_owned()
    } else {
        format!("Delete.{}.{name}", level - 1)
    })
}
fn observe_ready(path: &Path, p: &Progress) -> Result<Option<Mark>> {
    match observe(path) {
        Err(_) => {
            // A creator may still be writing the header after exclusive open.
            poll(p, Duration::from_millis(160))?;
            observe(path)
        }
        ok => ok,
    }
}

fn reclaim(
    root: &Path,
    name: &str,
    level: u8,
    mark: &Mark,
    p: &Progress,
    stale: Duration,
    early: bool,
) -> Result<()> {
    ensure!(level < MAX_LEVEL, "FreeFileSync 目录锁接管层级过深");
    let guard_name = format!("Delete.{level}.{name}");
    let guard_path = root.join(&guard_name);
    let guard = match Lease::marker(guard_path, None) {
        Ok(lease) => Active::start(lease, p, INTERVAL)?,
        Err(e)
            if e.downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == ErrorKind::AlreadyExists) =>
        {
            wait_one(root, name, level + 1, p, stale)?;
            return Ok(());
        }
        Err(e) => return Err(e),
    };
    // A suspended ShadowFileSync process may hold its kernel lock even
    // when its heartbeat thread cannot run. Do not evict that process.
    let _native = if level == 0 && mark.owner.is_some() {
        let rel = Path::new(".shadowfilesync/writer.lock");
        if apply::check_parents(root, rel, false)? && apply::metadata(&root.join(rel))?.is_some() {
            let mut opts = File::options();
            opts.read(true).write(true);
            match crate::safety::open_nofollow(&root.join(rel), &mut opts) {
                Ok(file) => match crate::lock::Exclusive::acquire(file) {
                    Ok(lock) => Some(lock),
                    Err(fs::TryLockError::WouldBlock) => return Ok(()),
                    Err(e) => return Err(e.into()),
                },
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    if early {
                        return Ok(());
                    }
                    None
                }
                Err(e) => return Err(e.into()),
            }
        } else if early {
            // Without a native writer lock we cannot corroborate the
            // local process check. Fall back to full heartbeat observation.
            return Ok(());
        } else {
            None
        }
    } else {
        None
    };
    let path = marker_path(root, name, level);
    p.check()?;
    guard.lease.verify()?;
    if observe(&path)?.as_ref() == Some(mark) {
        match fs::remove_file(&path) {
            Err(e) if e.kind() == ErrorKind::NotFound => (),
            result => result?,
        }
    }
    Ok(())
}

fn wait_one(root: &Path, name: &str, level: u8, p: &Progress, stale: Duration) -> Result<()> {
    let path = marker_path(root, name, level);
    let anchor = roots::Anchor::local(root.to_owned())?;
    anchor.verify_local()?;
    let initial = observe_ready(&path, p)?;
    let Some(mut last) = initial else {
        return Ok(());
    };
    p.waiting.fetch_add(1, Relaxed);
    let _waiting = Waiting(p);
    eprintln!("正在等待 FreeFileSync 目录锁释放：{}", path.display());
    let mut unchanged = Duration::ZERO;
    let mut elapsed = Duration::ZERO;
    let mut tried = None;
    loop {
        // Probe again during the wait in case a live owner just exited.
        // A missing or busy native lock must not cause a tight retry loop.
        let early = level == 0
            && tried != Some(last.id)
            && last
                .owner
                .as_ref()
                .is_some_and(|o| owner::exited(&last.id, o.session, o.pid));
        let left = if early {
            Duration::ZERO
        } else {
            stale.saturating_sub(unchanged)
        };
        *p.lock_wait.lock_ok() = Some(format!(
            "{}  距失效复核 {} 秒",
            path.display(),
            left.as_secs_f64().ceil() as u64
        ));
        check_wait(p, elapsed, true)?;
        let delay = left.min(POLL);
        poll(p, delay)?;
        elapsed += delay;
        unchanged += delay;
        anchor.verify_local()?;
        let Some(now) = observe_ready(&path, p)? else {
            return Ok(());
        };
        if now != last {
            last = now;
            unchanged = Duration::ZERO;
        } else if early || unchanged >= stale {
            tried = Some(last.id);
            reclaim(root, name, level, &last, p, stale, early)?;
            unchanged = Duration::ZERO;
            anchor.verify_local()?;
            let Some(now) = observe_ready(&path, p)? else {
                return Ok(());
            };
            last = now;
        }
    }
}

pub(in crate::engine) fn available(root: &Path, p: &Progress) -> Result<()> {
    for name in [LOCK, ".sync.ffs_lock"] {
        wait_one(root, name, 0, p, STALE)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    const FAST: Duration = Duration::from_millis(60);

    #[test]
    fn local_process_exit_allows_early_takeover_only_with_native_lock() {
        const CHILD: &str = "SFS_TEST_LOCK_OWNER_DIRECTORY";
        if let Some(path) = std::env::var_os(CHILD) {
            // Leave the marker exactly as a process terminated without
            // running destructors would. The OS releases both handles.
            let lease = Lease::create(Path::new(&path)).unwrap();
            lease.heartbeat().unwrap();
            std::mem::forget(lease);
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("dir_lock::wait::tests::local_process_exit_allows_early_takeover_only_with_native_lock")
            .env(CHILD, &root)
            .spawn().unwrap();
        let pid = u64::from(child.id());
        assert!(child.wait().unwrap().success());
        let path = root.join(LOCK);
        let mark = observe(&path).unwrap().unwrap();
        let info = mark.owner.as_ref().unwrap();
        assert_eq!(info.pid, pid);
        assert!(!owner::exited(&mark.id, 0, pid));
        assert!(!owner::exited(&mark.id, info.session ^ 1, pid));
        assert!(!owner::exited(
            &mark.id,
            info.session,
            u64::from(std::process::id())
        ));
        assert!(owner::exited(&mark.id, info.session, pid));
        let native = root.join(".shadowfilesync/writer.lock");
        let p = Progress::default();
        fs::remove_file(&native).unwrap();
        reclaim(&root, LOCK, 0, &mark, &p, FAST, true).unwrap();
        assert!(path.exists());
        let busy = crate::lock::Exclusive::acquire(File::create(&native).unwrap()).unwrap();
        reclaim(&root, LOCK, 0, &mark, &p, FAST, true).unwrap();
        assert!(path.exists());
        drop(busy);
        let start = Instant::now();
        available(&root, &p).unwrap();
        assert!(start.elapsed() < Duration::from_secs(4));
        assert!(!path.exists() && !root.join("Delete.0.sync.ffs_lock").exists());
    }

    #[test]
    fn validates_crc_envelope_and_reclaims_only_unchanged_markers() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let p = Progress::default();
        let path = root.join(LOCK);
        let mut old = header().unwrap();
        old.extend(b"   ");
        fs::write(&path, &old).unwrap();
        let first = observe(&path).unwrap().unwrap();
        old.push(b' ');
        fs::write(&path, &old).unwrap();
        reclaim(&root, LOCK, 0, &first, &p, FAST, false).unwrap();
        assert_eq!(fs::read(&path).unwrap(), old);
        let active = observe(&path).unwrap().unwrap();
        let mut other = header().unwrap();
        other.extend(b"    ");
        fs::write(&path, &other).unwrap();
        reclaim(&root, LOCK, 0, &active, &p, FAST, false).unwrap();
        assert_eq!(fs::read(&path).unwrap(), other);
        other[28] ^= 1;
        assert!(parse(&other).is_none());
        let deletion = root.join("Delete.0.sync.ffs_lock");
        fs::write(&deletion, header().unwrap()).unwrap();
        wait_one(&root, LOCK, 0, &p, FAST).unwrap();
        assert!(
            !path.exists() && !deletion.exists() && !root.join("Delete.1.sync.ffs_lock").exists()
        );
        assert_eq!(p.waiting.load(Relaxed), 0);
        assert!(p.lock_wait.lock().unwrap().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn replaced_root_during_wait_never_reclaims_replacement() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap().join("root");
        fs::create_dir(&root).unwrap();
        let mark = header().unwrap();
        fs::write(root.join(LOCK), &mark).unwrap();
        let p = Progress::default();
        thread::scope(|scope| {
            let task = scope.spawn(|| wait_one(&root, LOCK, 0, &p, Duration::from_millis(350)));
            let timer = Instant::now();
            while p.waiting.load(Relaxed) == 0 {
                assert!(timer.elapsed() < Duration::from_secs(2));
                thread::sleep(Duration::from_millis(5));
            }
            fs::rename(&root, tmp.path().join("old")).unwrap();
            fs::create_dir(&root).unwrap();
            fs::write(root.join(LOCK), &mark).unwrap();
            assert!(task.join().unwrap().is_err());
        });
        assert_eq!(fs::read(root.join(LOCK)).unwrap(), mark);
    }

    #[test]
    fn cancellation_retains_owner_and_kernel_lock_prevents_false_takeover() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let owner = Lease::create(&root).unwrap();
        let mark = observe(&root.join(LOCK)).unwrap().unwrap();
        let p = Progress::default();
        reclaim(&root, LOCK, 0, &mark, &p, FAST, false).unwrap();
        owner.verify().unwrap();
        thread::scope(|scope| {
            let waiting = scope.spawn(|| available(&root, &p));
            let start = Instant::now();
            while p.waiting.load(Relaxed) == 0 && start.elapsed() < Duration::from_secs(2) {
                thread::sleep(Duration::from_millis(5));
            }
            p.cancel.store(true, Relaxed);
            assert!(waiting.join().unwrap().is_err());
            assert!(start.elapsed() < Duration::from_secs(2));
        });
        owner.verify().unwrap();
        assert!(p.lock_wait.lock().unwrap().is_none());
        assert_eq!(p.waiting.load(Relaxed), 0);
    }

    #[test]
    fn another_writer_releases_the_entire_set_while_waiting() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let a = root.join("a");
        let b = root.join("b");
        fs::create_dir(&a).unwrap();
        fs::create_dir(&b).unwrap();
        let p = Progress::default();
        let owner = Lease::create(&b).unwrap();
        thread::scope(|scope| {
            let worker = scope.spawn(|| Writers::hold([&a, &b], &p));
            let start = Instant::now();
            while p.waiting.load(Relaxed) == 0 && start.elapsed() < Duration::from_secs(3) {
                thread::sleep(Duration::from_millis(5));
            }
            assert!(!a.join(LOCK).exists());
            owner.heartbeat().unwrap();
            drop(owner);
            let writer = worker.join().unwrap().unwrap();
            writer.verify().unwrap();
            assert!(a.join(LOCK).exists() && b.join(LOCK).exists());
        });
        assert!(!a.join(LOCK).exists() && !b.join(LOCK).exists());
    }
}
