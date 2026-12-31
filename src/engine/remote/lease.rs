//! An exclusive MKD establishes ownership. On FTP/SFTP renew by renaming
//! the unique empty child. A stale claimant can remove only the exact child
//! it observed, so a concurrent renewal and a takeover cannot both succeed.
use super::*;
use std::{
    sync::{Arc, mpsc},
    thread,
};

pub(super) const LOCK: &str = ".shadowfilesync-lock.sfs_tmp";
const PREFIX: &str = "sfs-heartbeat-v1-";
// Older Drive clients never refreshed their v1 marker. It cannot be
// reclaimed on a timeout, even when it has not changed for hours.
const DRIVE_PREFIX: &str = "sfs-drive-heartbeat-v2-";
const INTERVAL: Duration = Duration::from_secs(3);
const STALE: Duration = Duration::from_secs(15);

struct HeartbeatWorker {
    stop: mpsc::Sender<()>,
    handle: thread::JoinHandle<()>,
    cancel: Arc<AtomicBool>,
    progress: Arc<Progress>,
}

pub(crate) struct Lease {
    server: Arc<Remote>,
    _held: dir_lock::Held,
    worker: Option<HeartbeatWorker>,
    unlocked: bool,
}

fn token(prefix: &str) -> Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).context("无法生成远程锁标识")?;
    Ok(format!("{prefix}{:032x}", u128::from_le_bytes(bytes)))
}

struct Waiting<'a>(&'a Progress);
impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.waiting.fetch_sub(1, Relaxed);
        self.0.lock_wait.lock_ok().take();
    }
}

fn ffs_marker(name: &str) -> bool {
    name.strip_prefix('.')
        .unwrap_or(name)
        .eq_ignore_ascii_case("sync.ffs_lock")
}

impl Remote {
    fn root_marker(&self, p: &Progress) -> Result<Option<(String, Option<Stamp>)>> {
        Ok(self
            .list_for_scan(Path::new(""), p)?
            .into_iter()
            .find(|(name, _)| ffs_marker(name)))
    }

    // After acquiring a writer lease or starting publication, never wait
    // on a second application. A new lock invalidates the preflight.
    pub fn check_root(&self, p: &Progress) -> Result<()> {
        if let Some(peer) = &self.peer {
            p.check()?;
            return peer.check_root();
        }
        if self.lock_disabled.load(Relaxed) {
            return Ok(());
        }
        ensure!(
            self.root_marker(p)?.is_none(),
            "远程目录已锁定，请检查其他同步任务"
        );
        Ok(())
    }

    // waitOnDirLock observes the v3 marker's growing length. Its owner
    // may be writing via a mounted share. A remote client cannot acquire
    // that mount's kernel lock or safely unlink a marker by its name.
    pub(in crate::engine) fn wait_root(&self, p: &Progress) -> Result<bool> {
        if self.lock_disabled.load(Relaxed) || self.peer.is_some() {
            return Ok(false);
        }
        let mut entry = self.root_marker(p)?;
        let mut waiting = None;
        let mut elapsed = Duration::ZERO;
        let mut unchanged = Duration::ZERO;
        let mut previous = None;
        let mut retried = false;
        while let Some((name, stamp)) = entry {
            p.check()?;
            let path = Path::new(&name);
            let observation = || -> Result<_> {
                let meta = stamp.context("远程目录锁不是普通文件")?;
                ensure!(
                    !meta.dir
                        && meta.extra().link.is_none()
                        && meta.document.is_none()
                        && meta.size <= dir_lock::MAX_BYTES,
                    "无法安全读取远程目录锁"
                );
                let signature = |input: &mut (dyn Read + Send)| {
                    let mut bytes = Vec::new();
                    input
                        .take(dir_lock::MAX_BYTES + 1)
                        .read_to_end(&mut bytes)?;
                    dir_lock::marker_signature(&bytes).context("远程目录锁格式无效，已保留")
                };
                if self.address.shortcuts {
                    self.with_retry(|client| {
                        let Client::Drive(drive) = client else {
                            bail!("快捷方式仅适用于 Drive")
                        };
                        signature(&mut drive.open_marker(&self.address.folder, &name, p)?)
                    })
                } else {
                    self.read_stream_with_progress(path, p, signature)
                }
            };
            let signature = match observation() {
                Ok(value) => value,
                Err(_) if !retried => {
                    // Release may race the read, or creation may still be
                    // filling the header. Confirm against a new listing.
                    retried = true;
                    dir_lock::poll(p, Duration::from_millis(160))?;
                    entry = self.root_marker(p)?;
                    continue;
                }
                Err(err) => return Err(err.context("无法验证远程 FreeFileSync 目录锁，已停止同步")),
            };
            retried = false;
            if previous.as_ref() != Some(&signature) {
                unchanged = Duration::ZERO;
                previous = Some(signature);
            }
            ensure!(
                unchanged < dir_lock::STALE,
                "远程 FreeFileSync 目录锁未续期，无法确认持锁进程状态，已保留：{}",
                self.address.uri()
            );
            dir_lock::check_wait(p, elapsed, true)?;
            waiting.get_or_insert_with(|| {
                p.waiting.fetch_add(1, Relaxed);
                eprintln!(
                    "正在等待远程 FreeFileSync 目录锁释放：{}",
                    self.address.uri()
                );
                Waiting(p)
            });
            *p.lock_wait.lock_ok() = Some(format!(
                "等待远程 FreeFileSync 目录锁释放：{}  距失效复核 {} 秒",
                self.address.uri(),
                (dir_lock::STALE - unchanged).as_secs()
            ));
            dir_lock::poll(p, dir_lock::POLL)?;
            elapsed += dir_lock::POLL;
            unchanged += dir_lock::POLL;
            if self.address.shortcuts {
                // stat would resolve an alias introduced during the wait.
                entry = self.root_marker(p)?;
                continue;
            }
            entry = match self.stat(path)? {
                Some(meta) => Some((name, Some(meta))),
                None => self.root_marker(p)?,
            };
        }
        Ok(waiting.is_some() || retried)
    }
}

fn acquire(server: &Remote, path: &str, p: &Progress) -> Result<()> {
    acquire_with_timing(server, path, p, Duration::from_secs(1), STALE)
}

pub(super) fn acquire_with_timing(
    server: &Remote,
    path: &str,
    p: &Progress,
    poll: Duration,
    stale: Duration,
) -> Result<()> {
    let mut elapsed = Duration::ZERO;
    let mut previous = String::new();
    let mut unchanged = Duration::ZERO;
    let mut waiting = None;
    let mut pause = |renewable: bool, remaining: Option<Duration>| -> Result<()> {
        dir_lock::check_wait(p, elapsed, renewable)?;
        waiting.get_or_insert_with(|| {
            p.waiting.fetch_add(1, Relaxed);
            Waiting(p)
        });
        let mut message = format!("等待远程写入锁释放：{}", server.address.uri());
        if let Some(left) = remaining {
            message.push_str(&format!("  距失效复核 {} 秒", left.as_secs()));
        }
        *p.lock_wait.lock_ok() = Some(message);
        dir_lock::poll(p, poll)?;
        elapsed += poll;
        Ok(())
    };
    let drive = server.address.protocol == Protocol::Drive;
    let mut missing_retry = !drive;
    let mut empty_checks = 0;
    loop {
        let iter_start = std::time::Instant::now();
        p.check()?;
        let Err(error) = server.with_retry(|c| c.mkdir(path)) else {
            return Ok(());
        };
        let root = Path::new(LOCK);
        // Release can race both MKD -> stat and stat -> list. Retry once
        // on protocols with exclusive MKD, or on Drive when destination()
        // failed its pre-POST existence check (no ambiguous POST was sent).
        let can_retry_missing = missing_retry
            || (drive
                && error
                    .chain()
                    .any(|e| e.is::<drive::DriveDestinationExists>()));
        match server.stat_fresh(root)? {
            None if can_retry_missing => {
                missing_retry = false;
                previous.clear();
                pause(true, None)?;
                continue;
            }
            Some(meta) if meta.dir && meta.extra().link.is_none() => (),
            _ => return Err(error).context("无法取得远程写入锁，请检查写入权限或其他同步任务"),
        }
        let entries = match server.list(root, p) {
            Ok(entries) => entries,
            Err(_)
                if can_retry_missing && p.check().is_ok() && server.stat_fresh(root)?.is_none() =>
            {
                missing_retry = false;
                previous.clear();
                pause(true, None)?;
                continue;
            }
            Err(e) => return Err(e),
        };
        // The owner creates the marker after MKD and removes it before
        // RMD. An empty directory alone never establishes staleness.
        if entries.is_empty() && empty_checks < 3 {
            empty_checks += 1;
            previous.clear();
            pause(true, None)?;
            continue;
        }
        let [(name, Some(meta))] = entries.as_slice() else {
            bail!("远程写入锁未初始化或格式未知，已保留");
        };
        empty_checks = 0;
        if !drive {
            missing_retry = true;
        }
        let renewable = drive && name.starts_with(DRIVE_PREFIX);
        ensure!(
            meta.dir
                && meta.extra().link.is_none()
                && name
                    .strip_prefix(if renewable { DRIVE_PREFIX } else { PREFIX })
                    .is_some_and(|id| id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit())),
            "远程写入锁格式未知，已保留"
        );
        let mut observed_new = false;
        if *name != previous {
            unchanged = Duration::ZERO;
            previous.clone_from(name);
            observed_new = true;
        } else if (!drive || renewable) && unchanged >= stale {
            let mut auth_retried = false;
            loop {
                p.check()?;
                let mut marker_removed = false;
                let result = server.with(|c| {
                    c.check_lock_dir(path)?;
                    let marker = format!("{path}/{name}");
                    if let Client::Drive(d) = c {
                        d.retire_heartbeat(path, name)?;
                    } else {
                        c.rmdir(marker).context("远程锁已续期或无法接管")?;
                    }
                    marker_removed = true;
                    c.rmdir(path)
                });
                if let Err(error) = result {
                    // If we already deleted the stale heartbeat marker and only the
                    // outer `rmdir(LOCK)` failed on a transient disconnect, retry
                    // `rmdir(LOCK)` once on a fresh connection so we never leave an
                    // un-reclaimable empty lock directory behind.
                    if marker_removed
                        && p.check().is_ok()
                        && server.with_retry(|c| c.rmdir(path)).is_ok()
                    {
                        previous.clear();
                        unchanged = Duration::ZERO;
                        break;
                    }
                    if !marker_removed && !auth_retried && retry::is_drive_auth_refreshed(&error) {
                        auth_retried = true;
                        continue;
                    }
                    // A live owner may have renewed or released just before
                    // removal. Observe the successor from scratch, never try
                    // to delete it using the prior owner's elapsed time.
                    p.check()?;
                    let still_present = if server.stat_fresh(root)?.is_none() {
                        false
                    } else {
                        match server.list(root, p) {
                            Ok(entries) => {
                                if marker_removed && entries.is_empty() {
                                    let _ = server.with_retry(|c| c.rmdir(path));
                                    false
                                } else {
                                    entries.iter().any(|(entry, _)| entry == name)
                                }
                            }
                            Err(_) if p.check().is_ok() && server.stat_fresh(root)?.is_none() => {
                                false
                            }
                            Err(e) => return Err(e),
                        }
                    };
                    if still_present {
                        return Err(error);
                    }
                    previous.clear();
                    unchanged = Duration::ZERO;
                    pause(true, None)?;
                }
                break;
            }
            continue;
        }
        let io_elapsed = iter_start.elapsed();
        let timed = !drive || renewable;
        let countdown = (timed && unchanged > INTERVAL).then(|| stale.saturating_sub(unchanged));
        pause(timed, countdown)?;
        // Never charge I/O latency that happened *before* we observed a brand-new
        // nonce toward that nonce's unchanged duration.
        let elapsed = if observed_new {
            poll
        } else {
            io_elapsed.saturating_add(poll)
        };
        unchanged = unchanged.saturating_add(elapsed);
    }
}

impl Client {
    // lstat of the token alone would follow a redirected lock directory.
    fn check_lock_dir(&self, path: &str) -> Result<()> {
        if let Self::Sftp(channel) = self {
            ensure!(
                sftp::stat(channel, path, false)?.is_some_and(|s| s.dir),
                "SFTP 写入锁目录已改变"
            );
        }
        Ok(())
    }
}

impl Lease {
    pub(in crate::engine) fn server(&self) -> &Remote {
        &self.server
    }

    pub fn hold(server: Arc<Remote>, p: &Progress) -> Result<Self> {
        if let Some(peer) = &server.peer {
            peer.acquire_lock(Arc::clone(&p.lock_lost))?;
            return Ok(Self {
                server,
                _held: dir_lock::Held::new(p),
                worker: None,
                unlocked: false,
            });
        }
        ensure!(
            !server.address.shortcuts,
            "跟随 Drive 快捷方式的连接仅允许读取"
        );
        let path = server.path(Path::new(LOCK))?;
        let prefix = if server.address.protocol == Protocol::Drive {
            DRIVE_PREFIX
        } else {
            PREFIX
        };
        let name = token(prefix)?;
        acquire(&server, &path, p)?;
        if let Err(e) = server.with_retry(|c| {
            c.check_lock_dir(&path)?;
            c.mkdir(format!("{path}/{name}"))
        }) {
            // A connection can drop after the exclusive heartbeat MKD.
            // Use a fresh Progress so cancellation never aborts cleanup of the
            // empty lock directory we just created.
            let cleanup_p = Progress::default();
            if !server.confirm_heartbeat(&path, None, &name, &cleanup_p) {
                if server
                    .list(Path::new(LOCK), &cleanup_p)
                    .is_ok_and(|items| items.is_empty())
                {
                    let _ = server.with_retry(|c| c.rmdir(&path));
                }
                return Err(e);
            }
        }
        *server.lease.write_ok() = Some(name);
        let mut lease = Self {
            server: server.clone(),
            _held: dir_lock::Held::new(p),
            worker: None,
            unlocked: false,
        };
        {
            let (tx, rx) = mpsc::channel();
            let lost = p.lock_lost.clone();
            let heartbeat_progress = Arc::new(Progress::default());
            let cancel_flag = Arc::new(AtomicBool::new(false));
            let worker_cancel = cancel_flag.clone();
            let worker_progress = heartbeat_progress.clone();
            let worker = thread::Builder::new()
                .name("remote-lock".into())
                .spawn(move || {
                    while rx.recv_timeout(INTERVAL) == Err(mpsc::RecvTimeoutError::Timeout) {
                        if worker_cancel.load(Relaxed) {
                            break;
                        }
                        let mut current = server.lease.write_ok();
                        let Some(old) = current.as_ref() else { break };
                        let Ok(next) = token(prefix) else {
                            lost.store(true, Relaxed);
                            break;
                        };
                        if !server.renew_heartbeat(&path, old, &next, &worker_progress) {
                            // If Lease::drop signaled shutdown while renew_heartbeat was in
                            // flight, exit cleanly without poisoning the caller's `lock_lost`
                            // or clearing `*current` (Drop still releases the lock).
                            if worker_cancel.load(Relaxed) {
                                break;
                            }
                            // Never release a token whose ownership is uncertain.
                            lost.store(true, Relaxed);
                            *current = None;
                            break;
                        }
                        *current = Some(next);
                    }
                })?;
            lease.worker = Some(HeartbeatWorker {
                stop: tx,
                handle: worker,
                cancel: cancel_flag,
                progress: heartbeat_progress,
            });
        }
        lease.server.check_root(p)?;
        lease.verify()?;
        Ok(lease)
    }
    pub fn unlocked(server: Arc<Remote>, p: &Progress) -> Self {
        server.lock_disabled.store(true, Relaxed);
        Self {
            server,
            _held: dir_lock::Held::new(p),
            worker: None,
            unlocked: true,
        }
    }
    pub fn verify(&self) -> Result<()> {
        self.server.check_writer()
    }
    #[cfg(test)]
    pub(super) fn from_held_for_test(server: Arc<Remote>, p: &Progress) -> Self {
        Self {
            server,
            _held: dir_lock::Held::new(p),
            worker: None,
            unlocked: false,
        }
    }
}
impl Drop for Lease {
    fn drop(&mut self) {
        if self.unlocked {
            self.server.lock_disabled.store(false, Relaxed);
            return;
        }
        if let Some(peer) = &self.server.peer {
            peer.release_lock();
            return;
        }
        if let Some(worker) = self.worker.take() {
            worker.cancel.store(true, Relaxed);
            worker.progress.cancel.store(true, Relaxed);
            drop(worker.stop);
            let _ = worker.handle.join();
        }
        if let Some(token) = self.server.lease.write_ok().take()
            && let Ok(path) = self.server.path(Path::new(LOCK))
        {
            if self.server.address.protocol == Protocol::Drive {
                if self
                    .server
                    .with_retry(|c| {
                        let Client::Drive(drive) = c else {
                            unreachable!()
                        };
                        drive.release_lock_marker(&path, &token)
                    })
                    .is_ok()
                {
                    let _ = self.server.with_retry(|c| {
                        let Client::Drive(drive) = c else {
                            unreachable!()
                        };
                        drive.release_lock_folder(&path, &token)
                    });
                }
            } else {
                let _ = self.server.with_retry(|c| {
                    c.check_lock_dir(&path)?;
                    c.rmdir(format!("{path}/{token}"))?;
                    c.rmdir(&path)
                });
            }
        }
    }
}

impl Remote {
    fn check_drive_lock(&self, path: &str, token: &str) -> Result<()> {
        self.with_retry(|client| {
            let Client::Drive(drive) = client else {
                bail!("写入锁协议不一致");
            };
            drive.check_lock(path, token)
        })
    }

    fn renew_heartbeat(&self, path: &str, old: &str, next: &str, p: &Progress) -> bool {
        let rename = || {
            self.with_retry(|c| {
                c.check_lock_dir(path)?;
                c.rename(&format!("{path}/{old}"), &format!("{path}/{next}"))
            })
        };
        let Err(error) = rename() else {
            return true;
        };
        if p.cancel.load(Relaxed) {
            return false;
        }
        // An interrupted acknowledgement can follow a successful rename.
        if self.confirm_heartbeat(path, Some(old), next, p) {
            return true;
        }
        // Renewal and takeover compete for the same lock marker. Retry once on
        // transient errors (including Drive 429/503/timeouts) only when
        // `confirm_heartbeat(path, None, old, p)` proves our exact `old` token
        // (and on Drive, exact lock folder ID + marker ID) is still intact.
        if p.cancel.load(Relaxed)
            || !retry::retryable(&error)
            || !self.confirm_heartbeat(path, None, old, p)
        {
            return false;
        }
        rename().is_ok() || self.confirm_heartbeat(path, Some(old), next, p)
    }

    fn confirm_heartbeat(&self, path: &str, old: Option<&str>, next: &str, p: &Progress) -> bool {
        if self.address.protocol == Protocol::Drive {
            return self
                .with_retry(|client| {
                    let Client::Drive(drive) = client else {
                        bail!("写入锁协议不一致");
                    };
                    drive.confirm_heartbeat(path, old, next)
                })
                .is_ok();
        }
        self.list(Path::new(LOCK), p).is_ok_and(|entries|
            matches!(entries.as_slice(), [(name, Some(meta))] if name == next && meta.dir && meta.extra().link.is_none()))
    }

    pub fn check_writer(&self) -> Result<()> {
        if self.lock_disabled.load(Relaxed) {
            return Ok(());
        }
        if let Some(peer) = &self.peer {
            return peer.check_lock();
        }
        // Read lock lets parallel workers verify concurrently while still
        // serializing against the heartbeat rename's write lock.
        let guard = self.lease.read_ok();
        let token = guard.as_ref().context("远程写入锁未取得或续期失败")?;
        if self.address.protocol == Protocol::Drive {
            let path = self.path(Path::new(LOCK))?;
            return self.check_drive_lock(&path, token);
        }
        if self.address.protocol == Protocol::Sftp {
            let path = self.path(Path::new(LOCK))?;
            return self.with(|c| {
                c.check_lock_dir(&path)?;
                let Client::Sftp(channel) = c else {
                    bail!("写入锁协议不一致");
                };
                ensure!(
                    sftp::stat(channel, &format!("{path}/{token}"), false)?.is_some_and(|s| s.dir),
                    "远程写入锁已丢失"
                );
                Ok(())
            });
        }
        ensure!(
            self.stat(&Path::new(LOCK).join(token))?
                .is_some_and(|s| s.dir && s.extra().link.is_none()),
            "远程写入锁已丢失"
        );
        Ok(())
    }
}
