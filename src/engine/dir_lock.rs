//! Interoperate with the FreeFileSync v3 directory lock on write targets.
//! A preview never acquires a lock. Only validated v3 markers can be reclaimed.
mod owner;
mod wait;
use super::*;
use same_file::Handle;
use std::{
    sync::{Arc, mpsc},
    thread,
};
pub(super) use wait::{MAX_BYTES, POLL, STALE, available, marker_signature, poll};

const LOCK: &str = "sync.ffs_lock";
const INTERVAL: Duration = Duration::from_secs(4);

pub(super) fn header() -> Result<Vec<u8>> {
    let mut id = [0u8; 16];
    getrandom::fill(&mut id).context("无法生成目录锁标识")?;
    let mut bytes = b"FreeFileSync\0".to_vec();
    bytes.extend(3i32.to_le_bytes());
    // Use an application-specific identity. A peer on another system
    // judges liveness by the heartbeat, without disclosing host/login names.
    for field in [&id[..], b"ShadowFileSync", b"ShadowFileSync"] {
        bytes.extend((field.len() as i32).to_le_bytes());
        bytes.extend(field);
    }
    bytes.extend(owner::session(&id).unwrap_or_default().to_le_bytes());
    bytes.extend(u64::from(std::process::id()).to_le_bytes());
    bytes.extend(crc32fast::hash(&bytes).to_le_bytes());
    bytes.push(b'x');
    Ok(bytes)
}

struct Lease {
    path: PathBuf,
    handle: Handle,
    root: roots::Anchor,
    #[cfg(windows)]
    wide: Option<(u64, [u8; 16])>,
    header: Vec<u8>,
    _native: Option<crate::lock::Exclusive>,
}

impl Lease {
    fn create(root: &Path) -> Result<Self> {
        let native = preflight::writer(root)?;
        Self::marker(root.join(LOCK), Some(native))
    }

    fn marker(path: PathBuf, native: Option<crate::lock::Exclusive>) -> Result<Self> {
        let root = roots::Anchor::local(path.parent().context("目录锁缺少父目录")?.to_owned())?;
        root.verify_local()?;
        let header = header()?;
        let mut opts = File::options();
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            opts.attributes(windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_HIDDEN);
        }
        let file = opts
            .read(true)
            .append(true)
            .create_new(true)
            .open(&path)
            .with_context(|| format!("无法独占 FreeFileSync 目录锁 {}", path.display()))?;
        let mut lease = Self {
            path,
            root,
            #[cfg(windows)]
            wide: file_id::wide(&file),
            handle: Handle::from_file(file)?,
            header: Vec::new(),
            _native: native,
        };
        lease.handle.as_file().write_all(&header)?;
        crate::safety::sync_file_durable(lease.handle.as_file())?;
        crate::safety::sync_parent_dir(&lease.path);
        lease.header = header;
        Ok(lease)
    }

    // Check both the filesystem object and the random token. Never follow a
    // replacement symlink, refresh a different file or delete a new owner.
    fn verify(&self) -> Result<()> {
        self.root.verify_local()?;
        let meta = fs::symlink_metadata(&self.path)?;
        ensure!(meta.is_file() && !special(&meta), "目录锁类型已变化");
        let mut current = Handle::from_file(read_nofollow(&self.path)?)?;
        #[cfg(windows)]
        ensure!(
            file_id::wide(current.as_file()) == self.wide,
            "目录锁文件或卷标识已改变"
        );
        ensure!(current == self.handle, "目录锁已被替换");
        let mut prefix = vec![0; self.header.len()];
        current.as_file_mut().read_exact(&mut prefix)?;
        ensure!(prefix == self.header, "目录锁标识已改变");
        Ok(())
    }

    fn heartbeat(&self) -> Result<()> {
        self.verify()?;
        self.handle.as_file().write_all(b" ")?;
        crate::safety::sync_file_durable(self.handle.as_file())?;
        Ok(())
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        if self.verify().is_ok() {
            let _ = fs::remove_file(&self.path);
        }
    }
}

// Waiting for the first writer can take as long as the other job needs.
// Once a job holds another root, limit further waits to break lock cycles.
pub(super) struct Held(Arc<AtomicU64>);

impl Held {
    pub(super) fn new(p: &Progress) -> Self {
        p.held_writers.fetch_add(1, Relaxed);
        Self(p.held_writers.clone())
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Relaxed);
    }
}

pub(super) fn check_wait(p: &Progress, elapsed: Duration, renewable: bool) -> Result<()> {
    p.check()?;
    ensure!(
        elapsed < Duration::from_secs(24) || renewable && p.held_writers.load(Relaxed) == 0,
        "目录仍在同步，已停止等待以避免互相占锁，请稍后重试"
    );
    Ok(())
}

// As in FreeFileSync SharedDirLock, renew each marker immediately and
// independently. A blocked mount must not starve the other roots.
struct Active {
    lease: Arc<Lease>,
    worker: Option<(mpsc::Sender<()>, thread::JoinHandle<()>)>,
    _held: Held,
}

impl Active {
    fn start(lease: Lease, p: &Progress, interval: Duration) -> Result<Self> {
        let lease = Arc::new(lease);
        let active = lease.clone();
        let (tx, rx) = mpsc::channel();
        let lost = p.lock_lost.clone();
        let worker = thread::Builder::new()
            .name("directory-lock".into())
            .spawn(move || {
                while let Err(mpsc::RecvTimeoutError::Timeout) = rx.recv_timeout(interval) {
                    if active.heartbeat().is_err() {
                        lost.store(true, Relaxed);
                        return;
                    }
                }
            })?;
        Ok(Self {
            lease,
            worker: Some((tx, worker)),
            _held: Held::new(p),
        })
    }
}

impl Drop for Active {
    fn drop(&mut self) {
        if let Some((tx, worker)) = self.worker.take() {
            drop(tx);
            let _ = worker.join();
        }
    }
}

#[derive(Default)]
pub(super) struct Writers {
    locks: Vec<Active>,
    enforced: bool,
}

impl Writers {
    pub fn hold<'a>(roots: impl IntoIterator<Item = &'a PathBuf>, p: &Progress) -> Result<Self> {
        Self::hold_with(roots, p, || {})
    }

    fn hold_with<'a>(
        roots: impl IntoIterator<Item = &'a PathBuf>,
        p: &Progress,
        mut on_rollback: impl FnMut(),
    ) -> Result<Self> {
        let roots = roots.into_iter().collect::<std::collections::BTreeSet<_>>();
        let mut transitions = std::collections::HashSet::new();
        let mut vanished: HashMap<&PathBuf, u8> = HashMap::new();
        'acquire: loop {
            let mut writers = Self {
                locks: Vec::new(),
                enforced: true,
            };
            for root in &roots {
                p.check()?;
                match Lease::create(root) {
                    Ok(lease) => writers.locks.push(Active::start(lease, p, INTERVAL)?),
                    Err(error) => {
                        let ffs_lock_present = preflight::check_ffs_lock(root).is_err();
                        let native_busy = matches!(
                            error.downcast_ref::<fs::TryLockError>(),
                            Some(fs::TryLockError::WouldBlock)
                        );
                        let marker_exists = error
                            .downcast_ref::<std::io::Error>()
                            .is_some_and(|e| e.kind() == std::io::ErrorKind::AlreadyExists);
                        let ffs_lock_error = error.downcast_ref::<std::io::Error>().is_none()
                            && error.to_string().starts_with("发现 FreeFileSync 目录锁");
                        // Release the partial set before waiting on a peer.
                        drop(writers);
                        on_rollback();
                        if preflight::check_ffs_lock(root).is_ok() {
                            if ffs_lock_present || marker_exists || ffs_lock_error {
                                let count = vanished.entry(*root).or_insert(0);
                                if *count < 16 {
                                    *count += 1;
                                    if *count > 1 {
                                        wait::poll(p, Duration::from_millis(50))?;
                                    }
                                    transitions.remove(*root);
                                    continue 'acquire;
                                }
                            }
                            if native_busy && transitions.insert(*root) {
                                wait::native_transition(root, p)?;
                                continue 'acquire;
                            }
                            return Err(error);
                        }
                        available(root, p)?;
                        transitions.remove(*root);
                        vanished.remove(*root);
                        continue 'acquire;
                    }
                }
            }
            p.check()?;
            return Ok(writers);
        }
    }

    // A reader does not hold a lease. A second writer may have arrived
    // during preflight or an interactive retry. Do not wait under locks.
    pub(super) fn verify_root(&self, root: &Path) -> Result<()> {
        if !self.enforced {
            return Ok(());
        }
        // hold() acquires roots in BTreeSet order.
        let owned = self
            .locks
            .binary_search_by(|entry| entry.lease.path.parent().unwrap().cmp(root));
        if let Ok(i) = owned {
            self.locks[i]
                .lease
                .verify()
                .with_context(|| format!("无法确认目录锁 {}", root.display()))?;
        }
        preflight::check_other_locks(root, owned.is_ok())
    }

    pub fn verify(&self) -> Result<()> {
        for lock in &self.locks {
            lock.lease
                .verify()
                .with_context(|| format!("无法确认目录锁 {}", lock.lease.path.display()))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_writer_waits_but_nested_waits_are_bounded_until_release() {
        let p = Progress::default();
        let limit = Duration::from_secs(24);
        check_wait(&p, limit, true).unwrap();
        assert!(check_wait(&p, limit, false).is_err());
        let no_roots = Writers::hold([], &p).unwrap();
        check_wait(&p, limit, true).unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let writers = Writers::hold([&root], &p).unwrap();
        assert!(check_wait(&p, limit, true).is_err());
        check_wait(&p, limit - Duration::from_secs(1), true).unwrap();
        drop(writers);
        check_wait(&p, limit, true).unwrap();
        drop(no_roots);
    }

    #[test]
    fn earlier_roots_renew_while_acquisition_is_paused() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let p = Progress::default();
        let mut pending = Writers::default();
        let first = Lease::create(&root).unwrap();
        let original = first.header.len();
        p.toggle_pause();
        pending
            .locks
            .push(Active::start(first, &p, Duration::from_millis(35)).unwrap());
        let started = std::time::Instant::now();
        let path = root.join(LOCK);
        while fs::read(&path).unwrap().len() <= original {
            assert!(started.elapsed() < Duration::from_secs(3));
            thread::sleep(Duration::from_millis(10));
        }
        pending.verify().unwrap();
        p.toggle_pause();
        drop(pending);
        assert!(!path.exists());
        assert_eq!(p.held_writers.load(Relaxed), 0);
    }

    #[test]
    fn native_lock_release_before_marker_is_published() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let native = preflight::writer(&root).unwrap();
        let p = Progress::default();
        thread::scope(|scope| {
            let run = scope.spawn(|| Writers::hold([&root], &p));
            let start = std::time::Instant::now();
            while p.waiting.load(Relaxed) == 0 && !run.is_finished() {
                assert!(start.elapsed() < Duration::from_secs(3));
                thread::sleep(Duration::from_millis(2));
            }
            assert!(!root.join(LOCK).exists());
            drop(native);
            run.join().unwrap().unwrap().verify().unwrap();
        });
        assert_eq!(p.waiting.load(Relaxed), 0);
        assert!(p.lock_wait.lock().unwrap().is_none());
        assert!(!root.join(LOCK).exists());
    }

    #[cfg(unix)]
    #[test]
    fn same_marker_in_replaced_root_is_never_refreshed_or_removed() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let root = base.join("root");
        let old = base.join("old");
        fs::create_dir(&root).unwrap();
        let lease = Lease::create(&root).unwrap();
        let original = lease.header.clone();
        fs::rename(&root, &old).unwrap();
        fs::create_dir(&root).unwrap();
        fs::hard_link(old.join(LOCK), root.join(LOCK)).unwrap();
        assert!(lease.heartbeat().is_err());
        drop(lease);
        assert_eq!(fs::read(root.join(LOCK)).unwrap(), original);
        assert_eq!(fs::read(old.join(LOCK)).unwrap(), original);
    }

    #[cfg(windows)]
    #[test]
    fn changed_wide_lock_id_preserves_marker() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let mut lease = Lease::create(&root).unwrap();
        let original = lease.header.clone();
        let (volume, mut id) = lease.wide.unwrap_or_default();
        id[15] ^= 1;
        lease.wide = Some((volume, id));
        assert!(lease.heartbeat().is_err());
        drop(lease);
        assert_eq!(fs::read(root.join(LOCK)).unwrap(), original);
    }

    #[test]
    fn changed_and_replaced_locks_are_never_refreshed_or_unlinked() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let path = root.join(LOCK);
        for replace in [true, false] {
            let lease = Lease::create(&root).unwrap();
            let initial = fs::read(&path).unwrap();
            let end = initial.len() - 5;
            assert_eq!(&initial[..13], b"FreeFileSync\0");
            assert_eq!(&initial[13..17], &3i32.to_le_bytes());
            assert_eq!(
                &initial[end..end + 4],
                &crc32fast::hash(&initial[..end]).to_le_bytes()
            );
            lease.heartbeat().unwrap();
            assert_eq!(
                fs::read(&path).unwrap(),
                [initial.as_slice(), b" "].concat()
            );
            if replace {
                fs::rename(&path, root.join("previous")).unwrap();
            }
            let other = header().unwrap();
            fs::write(&path, &other).unwrap();
            assert!(lease.heartbeat().is_err());
            drop(lease);
            assert_eq!(fs::read(&path).unwrap(), other);
            fs::remove_file(&path).unwrap();
        }
    }

    #[test]
    fn partial_acquisition_releases_only_our_destinations() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let a = base.join("a");
        let b = base.join("b");
        fs::create_dir(&a).unwrap();
        fs::create_dir(&b).unwrap();
        fs::write(b.join(LOCK), b"busy").unwrap();
        let p = Progress::default();
        assert!(Writers::hold([&a, &b], &p).is_err());
        assert!(!a.join(LOCK).exists());
        assert_eq!(fs::read(b.join(LOCK)).unwrap(), b"busy");
        let writer = Writers::hold([&a], &p).unwrap();
        p.cancel.store(true, Relaxed);
        drop(writer);
        assert!(!a.join(LOCK).exists());
    }

    #[test]
    fn competing_lock_released_during_rollback_retries_and_acquires() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let a = base.join("a");
        let b = base.join("b");
        fs::create_dir(&a).unwrap();
        fs::create_dir(&b).unwrap();
        let mut competing = Some(Lease::create(&b).unwrap());
        let p = Progress::default();
        let writers = Writers::hold_with([&a, &b], &p, || {
            competing.take();
        })
        .unwrap();
        assert!(competing.is_none());
        writers.verify().unwrap();
        writers.verify_root(&a).unwrap();
        writers.verify_root(&b).unwrap();
        drop(writers);
        assert!(!a.join(LOCK).exists());
        assert!(!b.join(LOCK).exists());
    }

    #[test]
    fn default_writers_skips_verify_root_when_locking_is_disabled() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        fs::write(root.join(LOCK), b"foreign").unwrap();
        let p = Progress::default();
        Writers::default().verify_root(&root).unwrap();
        assert!(Writers::hold([], &p).unwrap().verify_root(&root).is_err());
    }
}
