//! Native filesystem notifications, coalesced into one scan after a quiet
//! interval. A bounded channel also catches events arriving during a sync.
mod command;
mod poll;
use super::*;
use notify::{
    Config, Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher,
    event::{AccessKind, AccessMode},
};
use std::{
    sync::{Arc, mpsc},
    time::Instant,
};

fn relevant(event: &Event, data: &Path) -> bool {
    if event.need_rescan() {
        return true;
    }
    if let EventKind::Access(access) = event.kind
        && !matches!(access, AccessKind::Close(AccessMode::Write))
    {
        return false;
    }
    event.paths.is_empty()
        || event.paths.iter().any(|p| {
            !p.starts_with(data)
                && !p
                    .components()
                    .any(|c| c.as_os_str().eq_ignore_ascii_case(".shadowfilesync"))
                && !filter::internal(p)
        })
}

fn use_polling(e: &notify::Error) -> bool {
    match &e.kind {
        notify::ErrorKind::MaxFilesWatch => true,
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        notify::ErrorKind::Io(e) => matches!(
            e.raw_os_error(),
            Some(libc::EMFILE | libc::ENFILE | libc::ENOSPC | libc::ENOTSUP)
        ),
        #[cfg(windows)]
        notify::ErrorKind::Io(e) => {
            use windows_sys::Win32::Foundation::*;
            matches!(
                e.raw_os_error().map(|code| code as u32),
                Some(
                    ERROR_TOO_MANY_OPEN_FILES
                        | ERROR_INVALID_FUNCTION
                        | ERROR_NOT_SUPPORTED
                        | ERROR_NOTIFY_ENUM_DIR
                        | ERROR_NO_SYSTEM_RESOURCES
                )
            )
        }
        _ => false,
    }
}

struct Paths {
    roots: std::collections::BTreeSet<PathBuf>,
    files: std::collections::HashSet<PathBuf>,
}

enum Subscription {
    Native(Native),
    Poll(poll::Poll),
}

struct Native {
    _watch: RecommendedWatcher,
    events: mpsc::Receiver<()>,
    errors: mpsc::Receiver<notify::Error>,
}

// Do not hold additional directory descriptors on Unix. They can prevent
// removable volumes from being unmounted while the monitor is idle.
#[cfg(unix)]
pub(super) type Identity = (u64, u64, Option<SystemTime>);
#[cfg(windows)]
pub(super) type Identity = (u64, [u8; 16]);

// Query identity without retaining a directory handle across an offline
// interval. Prefer a 128-bit ReFS identifier over the legacy file index.
// Returns `Ok(None)` when the filesystem itself does not provide a stable
// directory identifier (e.g., some WebDAV/virtual/shared mounts).
#[cfg(windows)]
pub(super) fn windows_handle_identity(dir: &File) -> std::io::Result<Option<Identity>> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::{
        Foundation::{ERROR_INVALID_FUNCTION, ERROR_NOT_SUPPORTED},
        Storage::FileSystem::*,
    };
    if let Some(id) = file_id::wide(dir) {
        return Ok(Some(id));
    }
    // SAFETY: the directory and record live through the synchronous query.
    unsafe {
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        if GetFileInformationByHandle(dir.as_raw_handle(), &mut info) == 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Unsupported
                || matches!(
                    err.raw_os_error().map(|code| code as u32),
                    Some(ERROR_INVALID_FUNCTION | ERROR_NOT_SUPPORTED)
                )
            {
                return Ok(None);
            }
            return Err(err);
        }
        let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
        if index == 0 || index == u64::MAX {
            return Ok(None);
        }
        Ok(Some((
            info.dwVolumeSerialNumber.into(),
            u128::from(index).to_le_bytes(),
        )))
    }
}

#[cfg(windows)]
fn windows_identity(path: &Path) -> std::io::Result<Option<Identity>> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::*;
    let dir = File::options()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let meta = dir.metadata()?;
    if !meta.is_dir() || special(&meta) {
        return Err(std::io::ErrorKind::NotADirectory.into());
    }
    windows_handle_identity(&dir)
}

struct Binding {
    raw: PathBuf,
    resolved: PathBuf,
    identity: Option<Identity>,
}

impl Binding {
    fn read(raw: PathBuf) -> std::io::Result<Self> {
        let resolved = raw.canonicalize()?;
        #[cfg(target_os = "macos")]
        crate::storage::check_mount(&resolved)?;
        let meta = fs::metadata(&resolved)?;
        if !meta.is_dir() {
            return Err(std::io::Error::from(std::io::ErrorKind::NotADirectory));
        }
        #[cfg(unix)]
        let identity = {
            use std::os::unix::fs::MetadataExt;
            (meta.ino() != 0).then(|| (meta.dev(), meta.ino(), meta.created().ok()))
        };
        #[cfg(windows)]
        let identity = windows_identity(&resolved)?;
        Ok(Self {
            raw,
            resolved,
            identity,
        })
    }
}

fn disconnected(e: &std::io::Error) -> bool {
    use std::io::ErrorKind::*;
    matches!(
        e.kind(),
        NotFound
            | NetworkUnreachable
            | HostUnreachable
            | NotConnected
            | ConnectionAborted
            | ConnectionReset
            | TimedOut
            | StaleNetworkFileHandle
    ) || cfg!(windows)
        && matches!(
            e.raw_os_error(),
            Some(21 | 53 | 55 | 64 | 67 | 121 | 1167 | 1201 | 1231)
        )
        || cfg!(target_os = "macos") && matches!(e.raw_os_error(), Some(6 | 19 | 57 | 60 | 64 | 65))
}

#[derive(Default)]
struct Directory {
    subscribe: bool,
    original: Option<Binding>,
}

// As in RealTimeSync/monitor.cpp, even a single metadata operation on a
// disconnected share may block. The monitor must remain cancellable. Never
// hand the worker a writable object or let it start a sync.
fn next_probe<T>(rx: &mpsc::Receiver<T>, p: &Progress) -> Result<T> {
    loop {
        p.check()?;
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(result) => return Ok(result),
            Err(mpsc::RecvTimeoutError::Timeout) => (),
            Err(_) => bail!("目录检查服务已停止"),
        }
    }
}

enum ProbeOutcome {
    Present(Binding),
    Missing,
    VolumeOffline,
}

enum Probe {
    Directory {
        phrase: String,
        raw: Option<PathBuf>,
        at: crate::paths::Instant,
        reply: mpsc::Sender<(String, Result<ProbeOutcome>)>,
    },
    Links {
        root: PathBuf,
        targets: Arc<follow::Targets>,
        reply: mpsc::Sender<Result<bool>>,
    },
}

fn probe(phrase: &str, raw: Option<PathBuf>, at: crate::paths::Instant) -> Result<ProbeOutcome> {
    let raw = if let Some(path) = raw {
        path
    } else {
        match crate::paths::resolve(phrase, at) {
            Ok(path) => path,
            Err(e) if e.downcast_ref::<std::io::Error>().is_some_and(disconnected) => {
                return Ok(if phrase.starts_with('[') {
                    ProbeOutcome::VolumeOffline
                } else {
                    ProbeOutcome::Missing
                });
            }
            Err(e) => return Err(e),
        }
    };
    match Binding::read(raw) {
        Ok(binding) => Ok(ProbeOutcome::Present(binding)),
        Err(e) if disconnected(&e) => Ok(ProbeOutcome::Missing),
        Err(e) => Err(e).with_context(|| format!("无法监视目录 {phrase}")),
    }
}

fn still_linked(root: &Path, targets: &follow::Targets) -> Result<bool> {
    let sources = targets
        .iter()
        .filter(|(path, target)| target.watch_root(path) == root)
        .flat_map(|(_, target)| &target.sources);
    for (path, expected) in sources {
        match fs::read_link(path) {
            Ok(text) if text == *expected => return Ok(true),
            Ok(_) => (),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::InvalidInput
                ) => {}
            Err(e) => return Err(e).with_context(|| path.display().to_string()),
        }
    }
    Ok(false)
}

fn probe_worker() -> Result<mpsc::Sender<Probe>> {
    let (tx, rx) = mpsc::channel::<Probe>();
    std::thread::Builder::new()
        .name("directory-probe".into())
        .spawn(move || {
            for request in rx {
                match request {
                    Probe::Directory {
                        phrase,
                        raw,
                        at,
                        reply,
                    } => {
                        let result = probe(&phrase, raw, at);
                        let _ = reply.send((phrase, result));
                    }
                    Probe::Links {
                        root,
                        targets,
                        reply,
                    } => {
                        let _ = reply.send(still_linked(&root, &targets));
                    }
                }
            }
        })?;
    Ok(tx)
}

type Change = (PathBuf, &'static str);

#[derive(Default)]
struct Changes {
    latest: Option<Change>,
    trigger: Option<Change>,
}

impl Changes {
    // A command can touch its own trigger after a different event. Suppress
    // the echo at arrival so it cannot overwrite that event's path or action.
    fn record(&mut self, change: Change, wake: &mpsc::SyncSender<()>) {
        if self.trigger.as_ref() != Some(&change) {
            self.latest = Some(change);
            let _ = wake.try_send(());
        }
    }
}

pub struct Monitor {
    probe: mpsc::Sender<Probe>,
    pub at: crate::paths::Instant,
    directories: std::collections::BTreeMap<String, Directory>,
    data: PathBuf,
    subscription: Option<Subscription>,
    quiet: Duration,
    refresh: bool,
    changes: std::sync::Arc<std::sync::Mutex<Changes>>,
    watch_external: bool,
    targets: Arc<follow::Targets>,
    linked: std::collections::BTreeMap<PathBuf, Binding>,
    warned_unstable: std::collections::HashSet<String>,
}

enum Missing {
    Primary(String),
    Linked(PathBuf),
}

impl Plan {
    // A recheck with no transfers can still establish new equal pairs or
    // retire files removed from both sides. Commit through normal locking
    // and history validation without running post-sync actions again.
    pub(crate) fn record_settled_history(&self, p: &Progress) -> Result<()> {
        if !self.job.tracks_history() {
            return Ok(());
        }
        let mut seen = vec![0usize; self.pairs.len()];
        let changed = self.rows.iter().any(|row| {
            let pair = &self.pairs[row.pair];
            if !pair.tracked {
                return false;
            }
            seen[row.pair] += 1;
            row.diff == Diff::Equal
                && pair.history.get(&row.rel).is_none_or(|old| {
                    (0..2).any(|side| {
                        row.sides[side]
                            .as_ref()
                            .is_none_or(|now| !now.matches_history(&old[side]))
                    })
                })
        });
        if changed
            || self.pairs.iter().zip(seen).any(|(pair, count)| {
                pair.tracked && pair.history.len() + pair.deferred.len() != count
            })
        {
            ensure!(
                !self.rows.iter().any(Row::active),
                "复查仍有待执行操作，请重新比较"
            );
            self.apply(p)?;
        }
        Ok(())
    }
}

fn unstable_identity_warning(path: &str, remote: bool) -> String {
    if remote {
        format!(
            "远程目录 {path} 所用协议或远端系统未提供稳定的目录唯一标识（例如 SFTP/FTP/MTP 或部分 Windows 对端目录），已降级为仅检查路径存在性。受协议技术限制，轮询或监视期间若远端发生「原目录被同路径空目录替换」「目录删除后原地重建」或「远端挂载断开后暴露同名空目录」，程序无法可靠识别，在镜像、双向等会执行删除的模式下不保证另一侧数据安全。建议启用 --stop-on-difference true（差异过大时暂停）并配合回收站或历史版本保护使用。"
        )
    } else {
        format!(
            "目录 {path} 所在文件系统未提供稳定的目录唯一标识（例如部分 WebDAV/网盘挂载、虚拟文件系统或共享文件夹），已降级为仅检查路径与目录类型。受底层文件系统技术限制，轮询或监视期间若发生「原目录被同路径空目录替换」「目录删除后原地重建」或「挂载意外断开后暴露同名空目录」，程序无法可靠识别，在镜像、双向等会执行删除的模式下不保证另一侧数据安全。建议启用 --stop-on-difference true（差异过大时暂停）并配合回收站或历史版本保护使用。"
        )
    }
}

fn warn_unstable_identity(
    warned: &mut std::collections::HashSet<String>,
    p: &Progress,
    label: &str,
    remote: bool,
) {
    let message = unstable_identity_warning(label, remote);
    {
        let mut warnings = p.identity_warnings.lock_ok();
        if !warnings.iter().any(|w| w == &message) {
            warnings.push(message.clone());
        }
    }
    if warned.insert(label.to_owned()) {
        eprintln!("警告：{message}");
    }
}

fn volume_remounted(old: &Binding, current: &Binding) -> bool {
    old.raw != current.raw
        || (old.resolved == current.resolved
            && matches!((old.identity, current.identity), (Some(a), Some(b)) if a.0 != b.0))
}

fn phrase_rolled_over(
    phrase: &str,
    original: Option<&Binding>,
    previous: crate::paths::Instant,
    now: crate::paths::Instant,
) -> bool {
    if !phrase.contains('%') {
        return false;
    }
    // Avoid synchronous filesystem or mount queries here so an offline
    // share cannot stall the monitor; probe_worker rebinds on demand.
    if phrase.starts_with('[') {
        crate::paths::expand_macros(phrase, previous, true).ok()
            != crate::paths::expand_macros(phrase, now, true).ok()
    } else {
        crate::paths::resolve(phrase, now)
            .is_ok_and(|new_raw| original.is_none_or(|b| b.raw != new_raw))
    }
}

#[derive(Default)]
struct GuardedDir {
    original: Option<Binding>,
    volume_offline: bool,
}

#[derive(Default)]
struct JobTargets {
    targets: Arc<follow::Targets>,
    linked: std::collections::BTreeMap<PathBuf, Binding>,
}

/// Preserves root and external-link directory identities across `--watch`
/// polling intervals so a replaced empty directory at the same path cannot
/// trigger deletions on the opposite side.
pub struct Guard {
    probe: mpsc::Sender<Probe>,
    at: crate::paths::Instant,
    directories: std::collections::BTreeMap<String, GuardedDir>,
    remote_roots: std::collections::BTreeMap<String, roots::RemoteIdentity>,
    jobs: Vec<JobTargets>,
    warned_unstable: std::collections::HashSet<String>,
}

pub enum Session<'a> {
    Monitor(&'a mut Monitor),
    Watch(&'a mut Guard, usize),
}

impl Session<'_> {
    pub fn before_compare(&mut self, job: &Job, p: &Progress) -> Result<()> {
        match self {
            Self::Monitor(_) => Ok(()),
            Self::Watch(guard, index) => guard.before_compare(*index, job, p),
        }
    }

    pub fn verify(&mut self, plan: &Plan, p: &Progress) -> Result<()> {
        match self {
            Self::Monitor(monitor) => monitor.verify(plan, p),
            Self::Watch(guard, index) => guard.verify(*index, plan, p),
        }
    }

    pub fn after_apply(&mut self, plan: &Plan, p: &Progress) {
        if let Self::Watch(guard, _) = self {
            guard.after_apply(plan, p);
        }
    }
}

impl Guard {
    pub fn start(jobs: &[Job], p: &Progress) -> Result<Self> {
        let mut directories = std::collections::BTreeMap::<String, GuardedDir>::new();
        for job in jobs {
            for pair in &job.pairs {
                for path in [&pair.left, &pair.right] {
                    if path.trim().is_empty() || remote::is_remote(path) {
                        continue;
                    }
                    directories.entry(path.clone()).or_default();
                }
            }
        }
        let at = chrono::Local::now();
        let probe = probe_worker()?;
        let mut guard = Self {
            probe,
            at,
            directories,
            remote_roots: Default::default(),
            jobs: (0..jobs.len()).map(|_| JobTargets::default()).collect(),
            warned_unstable: Default::default(),
        };
        guard.bind_existing(p)?;
        Ok(guard)
    }

    fn bind_existing(&mut self, p: &Progress) -> Result<()> {
        if self.directories.is_empty() {
            return Ok(());
        }
        let (reply, rx) = mpsc::channel();
        for phrase in self.directories.keys() {
            p.check()?;
            self.probe
                .send(Probe::Directory {
                    phrase: phrase.clone(),
                    raw: None,
                    at: self.at,
                    reply: reply.clone(),
                })
                .map_err(|_| anyhow::anyhow!("目录检查服务已停止"))?;
        }
        drop(reply);
        for (phrase, dir) in &mut self.directories {
            let (_, outcome) = next_probe(&rx, p)?;
            if let Ok(ProbeOutcome::Present(binding)) = outcome {
                if binding.identity.is_none() {
                    warn_unstable_identity(&mut self.warned_unstable, p, phrase, false);
                }
                dir.original = Some(binding);
            }
        }
        Ok(())
    }

    fn pass_time_at(&mut self, now: crate::paths::Instant) -> crate::paths::Instant {
        let previous = self.at;
        self.at = now;
        for (phrase, dir) in &mut self.directories {
            if phrase_rolled_over(phrase, dir.original.as_ref(), previous, self.at) {
                dir.original = None;
                dir.volume_offline = false;
            }
        }
        self.remote_roots.retain(|phrase, _| {
            !phrase.contains('%')
                || crate::paths::expand_macros(phrase, previous, false).ok()
                    == crate::paths::expand_macros(phrase, self.at, false).ok()
        });
        self.at
    }

    pub fn pass_time(&mut self) -> crate::paths::Instant {
        self.pass_time_at(chrono::Local::now())
    }

    fn check_still_linked(
        &self,
        root: &Path,
        targets: Arc<follow::Targets>,
        p: &Progress,
    ) -> Result<bool> {
        let (reply, rx) = mpsc::channel();
        self.probe
            .send(Probe::Links {
                root: root.to_owned(),
                targets,
                reply,
            })
            .map_err(|_| anyhow::anyhow!("目录检查服务已停止"))?;
        next_probe(&rx, p)?
    }

    fn ensure_job_slot(&mut self, job_index: usize) {
        if self.jobs.len() <= job_index {
            self.jobs.resize_with(job_index + 1, JobTargets::default);
        }
    }

    pub fn before_compare(&mut self, job_index: usize, job: &Job, p: &Progress) -> Result<()> {
        self.ensure_job_slot(job_index);
        let mut phrases = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for pair in &job.pairs {
            for path in [&pair.left, &pair.right] {
                if !path.trim().is_empty() && !remote::is_remote(path) && seen.insert(path.as_str())
                {
                    phrases.push(path.clone());
                }
            }
        }
        let linked_roots: Vec<PathBuf> = self.jobs[job_index].linked.keys().cloned().collect();
        if phrases.is_empty() && linked_roots.is_empty() {
            return Ok(());
        }
        let (reply, rx) = mpsc::channel();
        for phrase in &phrases {
            p.check()?;
            let cached_raw = if phrase.starts_with('[') || phrase.contains('%') {
                None
            } else {
                self.directories
                    .get(phrase)
                    .and_then(|d| d.original.as_ref())
                    .map(|b| b.raw.clone())
            };
            self.probe
                .send(Probe::Directory {
                    phrase: phrase.clone(),
                    raw: cached_raw,
                    at: self.at,
                    reply: reply.clone(),
                })
                .map_err(|_| anyhow::anyhow!("目录检查服务已停止"))?;
        }
        for root in &linked_roots {
            p.check()?;
            self.probe
                .send(Probe::Directory {
                    phrase: root.display().to_string(),
                    raw: Some(root.clone()),
                    at: self.at,
                    reply: reply.clone(),
                })
                .map_err(|_| anyhow::anyhow!("目录检查服务已停止"))?;
        }
        drop(reply);

        let mut failure: Option<anyhow::Error> = None;
        for phrase in phrases {
            let (_, outcome) = next_probe(&rx, p)?;
            let mut warn_local = false;
            {
                let slot = self.directories.entry(phrase.clone()).or_default();
                match outcome {
                    Ok(ProbeOutcome::Present(current)) => {
                        if let Some(old) = &slot.original {
                            if old.identity == current.identity && old.resolved == current.resolved
                            {
                                slot.volume_offline = false;
                                warn_local = current.identity.is_none();
                            } else if (phrase.starts_with('[')
                                && (slot.volume_offline || volume_remounted(old, &current)))
                                || (phrase.contains('%') && old.raw != current.raw)
                            {
                                warn_local = current.identity.is_none();
                                slot.original = Some(current);
                                slot.volume_offline = false;
                            } else {
                                failure.get_or_insert_with(|| {
                                    anyhow::anyhow!(
                                        "原目录已被替换或路径已改变，已停止同步：{phrase}"
                                    )
                                });
                            }
                        } else {
                            warn_local = current.identity.is_none();
                            slot.original = Some(current);
                            slot.volume_offline = false;
                        }
                    }
                    Ok(ProbeOutcome::VolumeOffline) => {
                        if slot.original.is_some() {
                            slot.volume_offline = true;
                            failure.get_or_insert_with(|| {
                                anyhow::anyhow!("原目录已离线或不可访问，已停止同步：{phrase}")
                            });
                        }
                    }
                    Ok(ProbeOutcome::Missing) => {
                        if slot.original.is_some() {
                            failure.get_or_insert_with(|| {
                                anyhow::anyhow!("原目录已离线或不可访问，已停止同步：{phrase}")
                            });
                        }
                    }
                    Err(e) => {
                        if slot.original.is_some() {
                            failure.get_or_insert(e);
                        }
                    }
                }
            }
            if warn_local {
                warn_unstable_identity(&mut self.warned_unstable, p, &phrase, false);
            }
        }

        let mut drop_links = Vec::new();
        for root in linked_roots {
            let (_, outcome) = next_probe(&rx, p)?;
            let Some(old) = self.jobs[job_index].linked.get(&root) else {
                continue;
            };
            let matches = matches!(
                outcome,
                Ok(ProbeOutcome::Present(ref now))
                    if now.identity == old.identity && now.resolved == old.resolved
            );
            if !matches {
                let targets = Arc::clone(&self.jobs[job_index].targets);
                if self.check_still_linked(&root, targets, p)? {
                    failure.get_or_insert_with(|| match outcome {
                        Err(e) => e,
                        _ => anyhow::anyhow!(
                            "外部链接目标目录已离线或被替换，已停止同步：{}",
                            root.display()
                        ),
                    });
                } else {
                    drop_links.push(root);
                }
            }
        }
        if !drop_links.is_empty() {
            let jt = &mut self.jobs[job_index];
            for root in drop_links {
                jt.linked.remove(&root);
                Arc::make_mut(&mut jt.targets)
                    .retain(|path, target| target.watch_root(path) != root);
            }
        }
        if let Some(err) = failure {
            return Err(err);
        }
        Ok(())
    }

    pub fn verify(&mut self, job_index: usize, plan: &Plan, p: &Progress) -> Result<()> {
        self.ensure_job_slot(job_index);
        let mut local_phrases = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for (pair, state) in plan.job.pairs.iter().zip(&plan.pairs) {
            for (side, phrase) in [&pair.left, &pair.right].into_iter().enumerate() {
                if state.empty_side == Some(side) || phrase.trim().is_empty() {
                    continue;
                }
                if remote::is_remote(phrase) {
                    if state.exists(side) {
                        if let Some(now_id) = state.anchors[side].remote_identity() {
                            if !now_id.is_stable() {
                                warn_unstable_identity(&mut self.warned_unstable, p, phrase, true);
                            }
                            if let Some(old_id) = self.remote_roots.get(phrase) {
                                ensure!(
                                    old_id == &now_id,
                                    "远程目录已离线或被替换，已停止同步：{phrase}"
                                );
                            } else {
                                self.remote_roots.insert(phrase.clone(), now_id);
                            }
                        } else {
                            warn_unstable_identity(&mut self.warned_unstable, p, phrase, true);
                        }
                    } else {
                        ensure!(
                            !self.remote_roots.contains_key(phrase),
                            "远程目录已离线或被替换，已停止同步：{phrase}"
                        );
                    }
                    continue;
                }
                if state.exists(side) && seen.insert(phrase.as_str()) {
                    local_phrases.push(phrase.clone());
                }
            }
        }
        let linked_roots: Vec<PathBuf> = self.jobs[job_index].linked.keys().cloned().collect();
        let mut probed = HashMap::with_capacity(local_phrases.len());
        let mut linked_outcomes = Vec::with_capacity(linked_roots.len());
        if !local_phrases.is_empty() || !linked_roots.is_empty() {
            let (reply, rx) = mpsc::channel();
            for phrase in &local_phrases {
                p.check()?;
                let cached_raw = if phrase.starts_with('[') || phrase.contains('%') {
                    None
                } else {
                    self.directories
                        .get(phrase)
                        .and_then(|d| d.original.as_ref())
                        .map(|b| b.raw.clone())
                };
                self.probe
                    .send(Probe::Directory {
                        phrase: phrase.clone(),
                        raw: cached_raw,
                        at: self.at,
                        reply: reply.clone(),
                    })
                    .map_err(|_| anyhow::anyhow!("目录检查服务已停止"))?;
            }
            for root in &linked_roots {
                p.check()?;
                self.probe
                    .send(Probe::Directory {
                        phrase: root.display().to_string(),
                        raw: Some(root.clone()),
                        at: self.at,
                        reply: reply.clone(),
                    })
                    .map_err(|_| anyhow::anyhow!("目录检查服务已停止"))?;
            }
            drop(reply);
            for phrase in local_phrases {
                let (_, outcome) = next_probe(&rx, p)?;
                probed.insert(phrase, outcome);
            }
            for root in linked_roots {
                let (_, outcome) = next_probe(&rx, p)?;
                linked_outcomes.push((root, outcome));
            }
        }

        for (pair, state) in plan.job.pairs.iter().zip(&plan.pairs) {
            for (side, phrase) in [&pair.left, &pair.right].into_iter().enumerate() {
                if state.empty_side == Some(side)
                    || phrase.trim().is_empty()
                    || remote::is_remote(phrase)
                {
                    continue;
                }
                let slot = self.directories.entry(phrase.clone()).or_default();
                if !state.exists(side) {
                    ensure!(
                        slot.original.is_none(),
                        "原目录在比较期间离线或被替换，已停止同步：{phrase}"
                    );
                    continue;
                }
                let plan_id = state.anchors[side].watch_identity();
                let current = match probed.get(phrase) {
                    Some(Ok(ProbeOutcome::Present(now))) => now,
                    Some(Err(e)) => bail!("原目录在比较期间不可访问，已停止同步：{phrase}：{e:#}"),
                    _ => bail!("原目录在比较期间离线或被替换，已停止同步：{phrase}"),
                };
                ensure!(
                    current.resolved == state.roots[side] && plan_id == current.identity,
                    "原目录在比较期间改变，已停止同步：{phrase}"
                );
                let unstable = current.identity.is_none();
                if let Some(old) = &slot.original {
                    ensure!(
                        old.resolved == current.resolved && old.identity == current.identity,
                        "原目录在比较期间离线或被替换，已停止同步：{phrase}"
                    );
                    slot.volume_offline = false;
                } else {
                    slot.original = Some(Binding {
                        raw: current.raw.clone(),
                        resolved: current.resolved.clone(),
                        identity: current.identity,
                    });
                    slot.volume_offline = false;
                }
                if unstable {
                    warn_unstable_identity(&mut self.warned_unstable, p, phrase, false);
                }
            }
        }

        let mut drop_links = Vec::new();
        for (root, outcome) in linked_outcomes {
            let Some(old) = self.jobs[job_index].linked.get(&root) else {
                continue;
            };
            let matches = matches!(
                outcome,
                Ok(ProbeOutcome::Present(ref now))
                    if now.identity == old.identity && now.resolved == old.resolved
            );
            if !matches {
                let targets = Arc::clone(&self.jobs[job_index].targets);
                if self.check_still_linked(&root, targets, p)? {
                    bail!(
                        "外部链接目标目录在比较期间离线或被替换，已停止同步：{}",
                        root.display()
                    );
                }
                drop_links.push(root);
            }
        }
        if !drop_links.is_empty() {
            let jt = &mut self.jobs[job_index];
            for root in drop_links {
                jt.linked.remove(&root);
                Arc::make_mut(&mut jt.targets)
                    .retain(|path, target| target.watch_root(path) != root);
            }
        }

        if self.jobs[job_index].targets != plan.external_targets {
            let mut linked = std::collections::BTreeMap::new();
            for (path, target) in plan.external_targets.iter() {
                p.check()?;
                let root = target.watch_root(path);
                if !linked.contains_key(root) {
                    let binding = Binding::read(root.to_owned())?;
                    ensure!(
                        binding.resolved == root,
                        "外部链接目标已改变：{}",
                        root.display()
                    );
                    if let Some(old) = self.jobs[job_index].linked.get(root) {
                        ensure!(
                            old.identity == binding.identity && old.resolved == binding.resolved,
                            "外部链接目标目录已被替换，已停止同步：{}",
                            root.display()
                        );
                    }
                    if binding.identity.is_none() {
                        let label = root.display().to_string();
                        warn_unstable_identity(&mut self.warned_unstable, p, &label, false);
                    }
                    linked.insert(root.to_owned(), binding);
                }
            }
            let jt = &mut self.jobs[job_index];
            jt.linked = linked;
            jt.targets.clone_from(&plan.external_targets);
        }
        Ok(())
    }

    pub fn after_apply(&mut self, plan: &Plan, p: &Progress) {
        if p.check().is_err() {
            return;
        }
        let mut local_created = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for (pair, state) in plan.job.pairs.iter().zip(&plan.pairs) {
            for (side, phrase) in [&pair.left, &pair.right].into_iter().enumerate() {
                if state.empty_side == Some(side) || state.exists(side) || phrase.trim().is_empty()
                {
                    continue;
                }
                if remote::is_remote(phrase) {
                    if !self.remote_roots.contains_key(phrase)
                        && state.anchors[side].server.as_ref().is_some_and(|s| {
                            s.address.protocol == remote::Protocol::Drive || s.peer.is_some()
                        })
                        && let Ok((root, anchor)) = roots::Anchor::sync_endpoint(phrase, self.at, p)
                        && root == anchor.path()
                        && let Some(id) = anchor.remote_identity()
                    {
                        self.remote_roots.insert(phrase.clone(), id);
                    }
                    continue;
                }
                if self
                    .directories
                    .get(phrase)
                    .and_then(|d| d.original.as_ref())
                    .is_none()
                    && seen.insert(phrase.as_str())
                {
                    local_created.push((phrase.clone(), state.roots[side].clone()));
                }
            }
        }
        if local_created.is_empty() {
            return;
        }
        let (reply, rx) = mpsc::channel();
        for (phrase, _) in &local_created {
            if p.check().is_err() {
                return;
            }
            if self
                .probe
                .send(Probe::Directory {
                    phrase: phrase.clone(),
                    raw: None,
                    at: self.at,
                    reply: reply.clone(),
                })
                .is_err()
            {
                return;
            }
        }
        drop(reply);
        for (phrase, expected_root) in local_created {
            let Ok((_, Ok(ProbeOutcome::Present(binding)))) = next_probe(&rx, p) else {
                continue;
            };
            if binding.resolved == expected_root {
                if binding.identity.is_none() {
                    warn_unstable_identity(&mut self.warned_unstable, p, &phrase, false);
                }
                let slot = self.directories.entry(phrase).or_default();
                if slot.original.is_none() {
                    slot.original = Some(binding);
                    slot.volume_offline = false;
                }
            }
        }
    }
}

impl Monitor {
    pub fn start(job: &Job, data: &Path, quiet: Duration, p: &Progress) -> Result<Self> {
        ensure!(
            job.monitor
                .directories
                .iter()
                .all(|d| !remote::is_remote(d)),
            "自定义监视目录仅支持本地路径（远程同步请监视本地侧目录）"
        );
        let mut directories = std::collections::BTreeMap::<String, Directory>::new();
        for pair in &job.pairs {
            for path in [&pair.left, &pair.right] {
                ensure!(!path.trim().is_empty(), crate::i18n::tr("请选择左右文件夹"));
                if remote::is_remote(path) {
                    continue;
                }
                directories.entry(path.clone()).or_default().subscribe =
                    job.monitor.directories.is_empty();
            }
        }
        for path in &job.monitor.directories {
            directories.entry(path.clone()).or_default().subscribe = true;
        }
        ensure!(
            !directories.is_empty(),
            "纯远程任务无法订阅目录事件，请改用 --watch 周期比较或指定本地监视目录"
        );
        let at = chrono::Local::now();
        let mut monitor = Self {
            probe: probe_worker()?,
            at,
            data: data.canonicalize().unwrap_or_else(|_| data.to_owned()),
            subscription: None,
            directories,
            quiet,
            refresh: false,
            changes: Default::default(),
            watch_external: job.monitor.directories.is_empty(),
            targets: Default::default(),
            linked: Default::default(),
            warned_unstable: Default::default(),
        };
        monitor.ready(p)?;
        Ok(monitor)
    }

    fn macro_rolled_over(&self, now: crate::paths::Instant) -> bool {
        self.directories
            .iter()
            .any(|(phrase, dir)| phrase_rolled_over(phrase, dir.original.as_ref(), self.at, now))
    }

    fn pass_time_at(&mut self, now: crate::paths::Instant) -> crate::paths::Instant {
        let previous = self.at;
        self.at = now;
        let mut rebound = false;
        for (phrase, dir) in &mut self.directories {
            if phrase_rolled_over(phrase, dir.original.as_ref(), previous, self.at) {
                dir.original = None;
                rebound = true;
            }
        }
        if rebound {
            self.subscription = None;
        }
        self.at
    }

    pub fn pass_time(&mut self) -> crate::paths::Instant {
        self.pass_time_at(chrono::Local::now())
    }

    /// Returns true if the watcher is subscribed to any synced pair root (or an
    /// overlapping ancestor/descendant), so our own writes can trigger a wakeup.
    pub fn watches_synced_root(&self, job: &Job) -> bool {
        if job.monitor.directories.is_empty() {
            return true;
        }
        let subscribed: Vec<&Path> = self
            .directories
            .values()
            .filter(|d| d.subscribe)
            .filter_map(|d| d.original.as_ref().map(|b| b.resolved.as_path()))
            .collect();
        job.pairs
            .iter()
            .flat_map(|p| [&p.left, &p.right])
            .any(|phrase| {
                self.directories
                    .get(phrase)
                    .and_then(|d| d.original.as_ref())
                    .is_some_and(|b| {
                        subscribed
                            .iter()
                            .any(|&sub| roots::overlap(sub, &b.resolved))
                    })
            })
    }

    fn paths(&self) -> Paths {
        let mut roots: std::collections::BTreeSet<_> = self
            .directories
            .values()
            .filter(|d| d.subscribe)
            .map(|d| d.original.as_ref().unwrap().resolved.clone())
            .collect();
        let mut files = std::collections::HashSet::new();
        if self.watch_external {
            for (path, target) in self.targets.iter() {
                if target.directory {
                    roots.insert(path.clone());
                } else {
                    files.insert(path.clone());
                }
            }
        }
        let all = roots;
        let roots = all
            .iter()
            .filter(|path| !path.ancestors().skip(1).any(|a| all.contains(a)))
            .cloned()
            .collect();
        files.retain(|f| !f.ancestors().any(|a| all.contains(a)));
        Paths { roots, files }
    }

    fn native(&self) -> Result<Subscription> {
        let data = self.data.clone();
        let changes = self.changes.clone();
        let (tx, events) = mpsc::sync_channel(1);
        let (err, errors) = mpsc::sync_channel(1);
        let Paths { roots, files } = self.paths();
        let parents = files
            .iter()
            .map(|path| path.parent().unwrap())
            .collect::<std::collections::BTreeSet<_>>();
        let mut watches = roots
            .iter()
            .map(|root| (root.clone(), RecursiveMode::Recursive))
            .collect::<Vec<_>>();
        watches.extend(
            parents
                .into_iter()
                .map(|root| (root.to_owned(), RecursiveMode::NonRecursive)),
        );
        let interested = move |event: &Event| {
            files.is_empty()
                || event.need_rescan()
                || event.paths.is_empty()
                || event
                    .paths
                    .iter()
                    .any(|path| files.contains(path) || path.ancestors().any(|a| roots.contains(a)))
        };
        let mut watcher = RecommendedWatcher::new(
            move |r: notify::Result<Event>| match r {
                Ok(event) if relevant(&event, &data) && interested(&event) => {
                    let action = match event.kind {
                        EventKind::Create(_) => "Create",
                        EventKind::Remove(_) => "Delete",
                        _ => "Update",
                    };
                    let path = event.paths.into_iter().next_back().unwrap_or_default();
                    changes.lock_ok().record((path, action), &tx);
                }
                Err(e) => {
                    let _ = err.try_send(e);
                }
                _ => {}
            },
            Config::default().with_follow_symlinks(false),
        )?;
        for (root, mode) in watches {
            watcher
                .watch(&root, mode)
                .with_context(|| format!("无法监视 {}，可改用周期扫描", root.display()))?;
        }
        Ok(Subscription::Native(Native {
            _watch: watcher,
            events,
            errors,
        }))
    }

    fn subscribe(&self, p: &Progress) -> Result<Subscription> {
        if !p.polling.load(Relaxed) {
            match self.native() {
                Err(e) if e.downcast_ref::<notify::Error>().is_some_and(use_polling) => (),
                result => return result,
            }
        }
        self.polling(p)
    }

    fn polling(&self, p: &Progress) -> Result<Subscription> {
        if !p.polling.swap(true, Relaxed) {
            eprintln!("系统监视服务不可用或额度已用尽，已切换为目录轮询");
        }
        Ok(Subscription::Poll(poll::Poll::new(
            self.paths(),
            &self.data,
            p,
        )?))
    }

    fn missing(&mut self, p: &Progress) -> Result<Option<Missing>> {
        let (reply, rx) = mpsc::channel();
        let offline = self.subscription.is_none();
        for (phrase, raw) in self
            .directories
            .iter()
            .map(|(phrase, dir)| {
                // Re-resolve [VolumeName] and dynamic %macro% paths freshly while
                // offline so hotplugged removable volumes and midnight rollovers
                // bind to the actual target instead of a stale mount path.
                let cached_raw = if offline && (phrase.starts_with('[') || phrase.contains('%')) {
                    None
                } else {
                    dir.original.as_ref().map(|b| b.raw.clone())
                };
                (phrase.clone(), cached_raw)
            })
            .chain(
                self.linked
                    .keys()
                    .map(|path| (path.display().to_string(), Some(path.clone()))),
            )
        {
            p.check()?;
            self.probe
                .send(Probe::Directory {
                    phrase,
                    raw,
                    at: self.at,
                    reply: reply.clone(),
                })
                .map_err(|_| anyhow::anyhow!("目录检查服务已停止"))?;
        }
        drop(reply);
        let mut missing = None;
        // Replies preserve submission order. Distinguish linked roots from
        // configured paths even if their display names happen to be equal.
        for (phrase_key, dir) in &mut self.directories {
            let slot = &mut dir.original;
            let (phrase, current) = next_probe(&rx, p)?;
            if let ProbeOutcome::Present(current) = current? {
                let unstable = current.identity.is_none();
                if slot.is_none() {
                    *slot = Some(current);
                    if unstable {
                        warn_unstable_identity(&mut self.warned_unstable, p, phrase_key, false);
                    }
                    continue;
                }
                if slot.as_ref().is_some_and(|old| {
                    old.identity == current.identity && old.resolved == current.resolved
                }) {
                    if unstable {
                        warn_unstable_identity(&mut self.warned_unstable, p, phrase_key, false);
                    }
                    continue;
                }
                // Removable volumes addressed by [VolumeName] can receive a new
                // device ID after unplugging and re-plugging, and dynamic
                // %macro% paths can roll over to a new target path while offline;
                // allow re-binding once the subscription was torn down.
                if self.subscription.is_none()
                    && (phrase_key.starts_with('[')
                        || (phrase_key.contains('%')
                            && slot.as_ref().is_some_and(|old| old.raw != current.raw)))
                {
                    *slot = Some(current);
                    if unstable {
                        warn_unstable_identity(&mut self.warned_unstable, p, phrase_key, false);
                    }
                    continue;
                }
            }
            missing.get_or_insert(Missing::Primary(phrase));
        }
        for old in self.linked.values() {
            let (_, current) = next_probe(&rx, p)?;
            if !matches!(current?, ProbeOutcome::Present(b) if b.identity == old.identity && b.resolved == old.resolved)
            {
                missing.get_or_insert_with(|| Missing::Linked(old.raw.clone()));
            }
        }
        Ok(missing)
    }

    // Returns true if subscriptions were rebuilt. A reconnect always
    // schedules a fresh comparison, even when the OS emitted no event.
    fn ready(&mut self, p: &Progress) -> Result<bool> {
        while let Some(state) = self.missing(p)? {
            self.subscription = None;
            let phrase = match state {
                Missing::Primary(phrase) => phrase,
                Missing::Linked(root) => {
                    // A replacement directory can be empty. Never let a mirror
                    // interpret the replacement as a deletion of every child.
                    let (reply, rx) = mpsc::channel();
                    self.probe
                        .send(Probe::Links {
                            root: root.clone(),
                            targets: Arc::clone(&self.targets),
                            reply,
                        })
                        .map_err(|_| anyhow::anyhow!("目录检查服务已停止"))?;
                    if !next_probe(&rx, p)?? {
                        // Every link to this root was removed or redirected.
                        // Other offline roots must keep their original bindings.
                        self.linked.remove(&root);
                        Arc::make_mut(&mut self.targets)
                            .retain(|path, target| target.watch_root(path) != root);
                        continue;
                    }
                    root.display().to_string()
                }
            };
            self.at = chrono::Local::now();
            self.changes.lock_ok().latest =
                Some((phrase.clone().into(), "Base Folder Unavailable"));
            {
                let mut offline = p.offline.lock_ok();
                if offline.as_ref() != Some(&phrase) {
                    eprintln!("等待原目录重新可用：{phrase}");
                    *offline = Some(phrase);
                }
            }
            for _ in 0..10 {
                p.check()?;
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        if self.subscription.is_some() {
            return Ok(false);
        }
        self.subscription = Some(self.subscribe(p)?);
        if p.offline.lock_ok().take().is_some() {
            eprintln!("监视目录已恢复，重新比较");
        }
        Ok(true)
    }

    // Also guard unmonitored batch destinations of a RealTimeSync file.
    // If a disconnect overlapped the scan, discard that plan before writes.
    pub fn verify(&mut self, plan: &Plan, p: &Progress) -> Result<()> {
        ensure!(
            self.missing(p)?.is_none(),
            "监视目录在比较期间离线或被替换，已停止"
        );
        for (pair, state) in plan.job.pairs.iter().zip(&plan.pairs) {
            for (side, phrase) in [&pair.left, &pair.right].into_iter().enumerate() {
                if remote::is_remote(phrase) {
                    if state.exists(side)
                        && !state.anchors[side]
                            .remote_identity()
                            .is_some_and(|id| id.is_stable())
                    {
                        warn_unstable_identity(&mut self.warned_unstable, p, phrase, true);
                    }
                    continue;
                }
                let original = self
                    .directories
                    .get(phrase)
                    .and_then(|d| d.original.as_ref())
                    .context("同步目录未绑定")?;
                ensure!(
                    state.exists(side)
                        && state.roots[side] == original.resolved
                        && state.anchors[side].watch_identity() == original.identity,
                    "监视目录在比较期间改变，已停止：{phrase}"
                );
                if original.identity.is_none() {
                    warn_unstable_identity(&mut self.warned_unstable, p, phrase, false);
                }
            }
        }
        // A custom trigger limits subscriptions, but the same identity
        // checks still apply to external directories used by the sync.
        if self.targets != plan.external_targets {
            let mut linked = std::collections::BTreeMap::new();
            for (path, target) in plan.external_targets.iter() {
                p.check()?;
                let root = target.watch_root(path);
                if !linked.contains_key(root) {
                    let binding = Binding::read(root.to_owned())?;
                    ensure!(
                        binding.resolved == root,
                        "监视目标已改变：{}",
                        root.display()
                    );
                    if binding.identity.is_none() {
                        let label = root.display().to_string();
                        warn_unstable_identity(&mut self.warned_unstable, p, &label, false);
                    }
                    linked.insert(root.to_owned(), binding);
                }
            }
            self.linked = linked;
            self.targets.clone_from(&plan.external_targets);
            if self.watch_external {
                // Start the replacement before releasing the previous watcher.
                // Queue one rescan to cover changes during discovery.
                self.subscription = Some(self.subscribe(p)?);
                self.refresh = true;
            }
        }
        if self.subscription.is_none() {
            self.subscription = Some(self.subscribe(p)?);
        }
        Ok(())
    }

    pub(crate) fn command_watch(
        options: crate::model::MonitorOptions,
        line: &str,
        data: &Path,
        p: &Progress,
        report: impl Fn(Option<String>),
    ) -> Result<()> {
        ensure!(!line.trim().is_empty(), "缺少监视命令");
        ensure!(
            options
                .directories
                .iter()
                .all(|s| !s.trim().is_empty() && !remote::is_remote(s)),
            crate::i18n::tr("请选择本地监视目录")
        );
        let quiet = Duration::from_secs(options.delay.into());
        let job = Job {
            pairs: vec![],
            monitor: options,
            ..Default::default()
        };
        let mut monitor = Self::start(&job, data, quiet, p)?;
        monitor.refresh = true;
        loop {
            let now = chrono::Local::now();
            if monitor.macro_rolled_over(now) {
                monitor.pass_time_at(now);
                monitor.ready(p)?;
                monitor.changes.lock_ok().latest.take();
            }
            monitor.wait_inner(p, true)?;
            p.check()?;
            let (path, action) = {
                let mut changes = monitor.changes.lock_ok();
                // Consume a late wakeup together with the path it describes.
                if let Some(Subscription::Native(native)) = &monitor.subscription {
                    let _ = native.events.try_recv();
                }
                let change = changes.latest.take().unwrap_or_default();
                changes.trigger = Some(change.clone());
                change
            };
            let result = command::execute(line, &path, action, p);
            monitor.finish_command(&path, action, p)?;
            // Keep changes arriving during error recovery for the next interval.
            if let Err(e) = result {
                p.check()?;
                report(Some(format!("{e:#}。15 秒后继续监视，等待下一次变化。")));
                for _ in 0..150 {
                    p.check()?;
                    std::thread::sleep(Duration::from_millis(100));
                }
                report(None);
            }
        }
    }

    // A command may itself modify the file that triggered it. Coalesce a
    // repeat of that event during execution, but keep a deletion, a new
    // path, or another kind of change for the next quiet interval.
    fn finish_command(&mut self, path: &Path, action: &str, p: &Progress) -> Result<()> {
        self.changes.lock_ok().trigger = None;
        p.check()?;
        if let Some(Subscription::Poll(poll)) = &mut self.subscription
            && let Some(event) =
                poll.changed_ignoring(&self.data, p, Duration::ZERO, Some((path, action)))?
        {
            self.changes.lock_ok().latest = Some(event);
            self.refresh = true;
        }
        Ok(())
    }

    /// Only safe immediately before a fresh comparison, which covers
    /// any concurrent user edits coalesced with the sync's own writes.
    pub fn settle(&mut self, p: &Progress) -> Result<()> {
        p.check()?;
        self.changes.lock_ok().latest.take();
        match &mut self.subscription {
            Some(Subscription::Native(native)) => {
                // The bounded queue holds at most one coalesced notification.
                // Never wait for (and discard) the next user edit here.
                let _ = native.events.try_recv();
            }
            Some(Subscription::Poll(poll)) => {
                poll.reset_snapshot(&self.data, p)?;
            }
            None => (),
        }
        Ok(())
    }

    pub fn wait(&mut self, p: &Progress) -> Result<()> {
        self.wait_inner(p, false)
    }

    fn wait_inner(&mut self, p: &Progress, rebind_in_place: bool) -> Result<()> {
        let mut since = std::mem::take(&mut self.refresh).then(Instant::now);
        let mut check = Instant::now();
        loop {
            p.check()?;
            if self.subscription.is_none() {
                if self.ready(p)? {
                    since = Some(Instant::now());
                }
                check = Instant::now();
            }
            let timeout = since.map_or(Duration::from_millis(200), |t| {
                Duration::from_millis(200).min(self.quiet.saturating_sub(t.elapsed()))
            });
            let sub = self.subscription.as_mut().context("监视服务未启动")?;
            let result = match sub {
                Subscription::Poll(poll) => match poll.changed(&self.data, p, timeout) {
                    Ok(Some(ev)) => {
                        self.changes.lock_ok().latest = Some(ev);
                        Ok(true)
                    }
                    Ok(None) => Ok(false),
                    Err(e) => Err(e),
                },
                Subscription::Native(native) => {
                    if let Ok(e) = native.errors.try_recv() {
                        if use_polling(&e) {
                            self.subscription = None;
                            if self.missing(p)?.is_none() {
                                self.subscription = Some(self.polling(p)?);
                            } else {
                                self.ready(p)?;
                            }
                            // Cover any events lost while switching backends.
                            since = Some(Instant::now());
                            continue;
                        }
                        Err(e.into())
                    } else {
                        match native.events.recv_timeout(timeout) {
                            Ok(()) => Ok(true),
                            Err(mpsc::RecvTimeoutError::Timeout) => Ok(false),
                            Err(_) => Err(anyhow::anyhow!("文件监视服务已停止")),
                        }
                    }
                }
            };
            let due = match result {
                Ok(true) => {
                    since = Some(Instant::now());
                    false
                }
                Ok(false) => {
                    since.is_some_and(|t| t.elapsed() >= self.quiet)
                        && (timeout.is_zero() || matches!(sub, Subscription::Native(_)))
                }
                Err(e) => {
                    if self.ready(p)? {
                        since = Some(Instant::now());
                        continue;
                    }
                    return Err(e);
                }
            };
            if due || check.elapsed() >= Duration::from_secs(1) {
                if !rebind_in_place || since.is_none() {
                    let now = chrono::Local::now();
                    if self.macro_rolled_over(now) {
                        self.pass_time_at(now);
                        self.ready(p)?;
                        if rebind_in_place {
                            self.changes.lock_ok().latest.take();
                            check = Instant::now();
                            continue;
                        }
                        return Ok(());
                    }
                }
                if self.ready(p)? {
                    since = Some(Instant::now());
                } else if due {
                    return Ok(());
                }
                check = Instant::now();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use notify::event::ModifyKind;
    #[test]
    fn command_echo_does_not_replace_a_concurrent_change() {
        let (tx, rx) = mpsc::sync_channel(1);
        let trigger = (PathBuf::from("a"), "Update");
        let mut changes = Changes {
            trigger: Some(trigger.clone()),
            ..Default::default()
        };
        changes.record(trigger.clone(), &tx);
        assert!(rx.try_recv().is_err());
        for other in [
            (PathBuf::from("b"), "Update"),
            (PathBuf::from("a"), "Delete"),
        ] {
            changes.record(other.clone(), &tx);
            changes.record(trigger.clone(), &tx);
            assert!(rx.try_recv().is_ok());
            assert_eq!(changes.latest.take(), Some(other));
        }
        changes.trigger = None;
        changes.record(trigger.clone(), &tx);
        assert_eq!(changes.latest, Some(trigger));
    }

    #[test]
    fn blocked_directory_probe_can_be_cancelled() {
        let p = Progress::default();
        let (_tx, rx) = mpsc::channel::<()>();
        std::thread::scope(|scope| {
            let p_ref = &p;
            let pending = scope.spawn(move || {
                let start = Instant::now();
                let result = next_probe(&rx, p_ref);
                (start.elapsed(), result.is_err())
            });
            std::thread::sleep(Duration::from_millis(40));
            p.cancel.store(true, Relaxed);
            let (elapsed, failed) = pending.join().unwrap();
            assert!(failed && elapsed < Duration::from_secs(2));
        });
    }

    #[test]
    fn falls_back_for_unavailable_watches_and_keeps_custom_scope() {
        #[cfg(windows)]
        for code in [1, 4, 50, 1022, 1450] {
            assert!(use_polling(&notify::Error::io(
                std::io::Error::from_raw_os_error(code)
            )));
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        for code in [libc::EMFILE, libc::ENFILE, libc::ENOTSUP] {
            assert!(use_polling(&notify::Error::io(
                std::io::Error::from_raw_os_error(code)
            )));
        }
        assert!(use_polling(&notify::Error::new(
            notify::ErrorKind::MaxFilesWatch
        )));
        assert!(!use_polling(&notify::Error::io(
            std::io::ErrorKind::PermissionDenied.into()
        )));
        let tmp = tempfile::tempdir().unwrap();
        let left = tmp.path().join("left");
        let right = tmp.path().join("right");
        let trigger = tmp.path().join("trigger");
        for path in [&left, &right, &trigger] {
            fs::create_dir(path).unwrap();
        }
        let mut job = Job::default();
        job.pairs[0].left = left.display().to_string();
        job.pairs[0].right = right.display().to_string();
        job.monitor.directories.push(trigger.display().to_string());
        let p = Progress::default();
        p.polling.store(true, Relaxed);
        let data = tmp.path().join("app");
        let mut monitor = Monitor::start(&job, &data, Duration::ZERO, &p).unwrap();
        let Some(Subscription::Poll(poll)) = monitor.subscription.as_mut() else {
            panic!()
        };
        fs::write(left.join("new"), "source").unwrap();
        assert!(poll.changed(&data, &p, Duration::ZERO).unwrap().is_none());
        fs::write(trigger.join("new"), "signal").unwrap();
        let ev = poll.changed(&data, &p, Duration::ZERO).unwrap();
        assert!(ev.is_some());
        assert_eq!(ev.unwrap().1, "Create");

        let file = trigger.join("new").canonicalize().unwrap();
        fs::write(&file, "changed").unwrap();
        monitor.finish_command(&file, "Update", &p).unwrap();
        assert!(!monitor.refresh);
        fs::remove_file(&file).unwrap();
        monitor.finish_command(&file, "Update", &p).unwrap();
        assert!(monitor.refresh);
        assert_eq!(
            monitor.changes.lock_ok().latest.take(),
            Some((file, "Delete"))
        );
    }

    #[test]
    fn refuses_replacement_of_a_batch_directory_not_in_the_watch_list() {
        let dir = tempfile::tempdir().unwrap();
        let left = dir.path().join("left");
        let right = dir.path().join("right");
        let saved = dir.path().join("unplugged");
        fs::create_dir(&left).unwrap();
        fs::create_dir(&right).unwrap();
        let mut job = Job::default();
        job.pairs[0].left = left.display().to_string();
        job.pairs[0].right = right.display().to_string();
        job.monitor.directories.push(job.pairs[0].right.clone());
        let p = Progress::default();
        let data = dir.path().join("app");
        let mut monitor = Monitor::start(&job, &data, Duration::ZERO, &p).unwrap();
        let plan = compare(job, &data, &p).unwrap();
        monitor.verify(&plan, &p).unwrap();
        fs::rename(&left, &saved).unwrap();
        fs::create_dir(&left).unwrap();
        assert!(monitor.verify(&plan, &p).is_err());
        fs::remove_dir(&left).unwrap();
        fs::rename(&saved, &left).unwrap();
        monitor.verify(&plan, &p).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn shared_external_root_stays_bound_until_every_link_changes() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let data = base.join("app");
        let left = base.join("left");
        let right = base.join("right");
        let external = base.join("external");
        for path in [&left, &right, &external] {
            fs::create_dir(path).unwrap();
        }
        symlink(&external, left.join("a")).unwrap();
        symlink("../external", left.join("b")).unwrap();
        let mut job = Job {
            links: LinkMode::Follow,
            allow_external_links: true,
            ..Default::default()
        };
        job.pairs[0].left = left.display().to_string();
        job.pairs[0].right = right.display().to_string();
        let p = Progress::default();
        p.polling.store(true, Relaxed);
        let mut monitor = Monitor::start(&job, &data, Duration::ZERO, &p).unwrap();
        let plan = compare(job.clone(), &data, &p).unwrap();
        monitor.verify(&plan, &p).unwrap();
        job.monitor.directories.push(job.pairs[0].right.clone());
        let mut custom = Monitor::start(&job, &data, Duration::ZERO, &p).unwrap();
        let triggered = compare(job, &data, &p).unwrap();
        custom.verify(&triggered, &p).unwrap();
        assert!(!custom.paths().roots.contains(&external));
        assert!(!custom.refresh);
        let sources = &plan.external_targets[&external].sources;
        assert_eq!(sources.len(), 2);
        fs::rename(&external, base.join("offline")).unwrap();
        fs::create_dir(&external).unwrap();
        assert!(monitor.verify(&plan, &p).is_err());
        assert!(custom.verify(&triggered, &p).is_err());
        fs::remove_file(left.join("a")).unwrap();
        assert!(still_linked(&external, &plan.external_targets).unwrap());
        fs::remove_file(left.join("b")).unwrap();
        symlink("../another", left.join("b")).unwrap();
        assert!(!still_linked(&external, &plan.external_targets).unwrap());
        assert!(monitor.ready(&p).unwrap());
        assert!(monitor.linked.is_empty() && monitor.targets.is_empty());
    }

    #[test]
    fn cancelled_watch_does_not_create_missing_directories() {
        let dir = tempfile::tempdir().unwrap();
        let mut job = Job::default();
        let absent = dir.path().join("absent");
        job.pairs[0].left = dir.path().display().to_string();
        job.pairs[0].right = absent.display().to_string();
        let p = Progress::default();
        p.cancel.store(true, Relaxed);
        assert!(Monitor::start(&job, dir.path(), Duration::ZERO, &p).is_err());
        assert!(!absent.exists());
    }

    #[test]
    fn ignores_internal_writes_and_reads_but_keeps_changes() {
        let data = Path::new("/profile");
        let event =
            |p: &str| Event::new(EventKind::Modify(ModifyKind::Any)).add_path(PathBuf::from(p));
        assert!(!relevant(
            &event("/pair/.shadowfilesync/versions/report"),
            data
        ));
        assert!(!relevant(&event("/profile/state/a.json"), data));
        assert!(!relevant(
            &Event::new(EventKind::Access(AccessKind::Read)),
            data
        ));
        for file in [
            "/pair/sync.ffs_lock",
            "/pair/.sync.ffs_db",
            "/pair/other.ffs_tmp",
        ] {
            assert!(!relevant(&event(file), data));
        }
        assert!(relevant(&event("/pair/report"), data));
    }

    #[test]
    fn macro_rolled_over_detects_date_rollover_and_rebinds() {
        use chrono::TimeZone;
        let tmp = tempfile::tempdir().unwrap();
        let day1_dir = tmp.path().join("2026-06-01");
        let day2_dir = tmp.path().join("2026-06-02");
        let static_dir = tmp.path().join("static");
        for path in [&day1_dir, &day2_dir, &static_dir] {
            fs::create_dir(path).unwrap();
        }
        let day1 = chrono::Local
            .with_ymd_and_hms(2026, 6, 1, 23, 59, 59)
            .single()
            .unwrap();
        let day2 = chrono::Local
            .with_ymd_and_hms(2026, 6, 2, 0, 0, 1)
            .single()
            .unwrap();
        let macro_phrase = tmp.path().join("%Date%").display().to_string();
        let static_phrase = static_dir.display().to_string();
        let mut directories = std::collections::BTreeMap::new();
        directories.insert(
            macro_phrase.clone(),
            Directory {
                subscribe: true,
                original: None,
            },
        );
        directories.insert(
            static_phrase.clone(),
            Directory {
                subscribe: true,
                original: None,
            },
        );
        let p = Progress::default();
        p.polling.store(true, Relaxed);
        let mut monitor = Monitor {
            probe: probe_worker().unwrap(),
            at: day1,
            directories,
            data: tmp.path().join("app"),
            subscription: None,
            quiet: Duration::ZERO,
            refresh: false,
            changes: Default::default(),
            watch_external: true,
            targets: Default::default(),
            linked: Default::default(),
            warned_unstable: Default::default(),
        };
        assert!(monitor.ready(&p).unwrap());
        assert_eq!(
            monitor.directories[&macro_phrase]
                .original
                .as_ref()
                .unwrap()
                .resolved,
            day1_dir.canonicalize().unwrap()
        );
        assert!(!monitor.macro_rolled_over(day1));
        assert!(monitor.macro_rolled_over(day2));

        assert_eq!(monitor.pass_time_at(day2), day2);
        assert!(monitor.subscription.is_none());
        assert!(monitor.directories[&macro_phrase].original.is_none());
        assert!(monitor.directories[&static_phrase].original.is_some());

        assert!(monitor.ready(&p).unwrap());
        assert_eq!(
            monitor.directories[&macro_phrase]
                .original
                .as_ref()
                .unwrap()
                .resolved,
            day2_dir.canonicalize().unwrap()
        );
        assert!(!monitor.macro_rolled_over(day2));

        // Static-only monitor never reports rollover.
        monitor.directories.remove(&macro_phrase);
        assert!(!monitor.macro_rolled_over(day2 + chrono::Duration::days(1)));

        // Volume-prefixed macro phrases detect rollover without touching mounts.
        let vol_phrase = "[BACKUP_VOL]/%Date%".to_owned();
        monitor.directories.insert(
            vol_phrase.clone(),
            Directory {
                subscribe: true,
                original: None,
            },
        );
        assert!(!monitor.macro_rolled_over(day2));
        assert!(monitor.macro_rolled_over(day2 + chrono::Duration::days(1)));
    }

    #[test]
    fn watch_guard_blocks_same_path_empty_replacement_in_mirror_and_two_way() {
        for mode in [Mode::Mirror, Mode::TwoWay] {
            let tmp = tempfile::tempdir().unwrap();
            let base = tmp.path().canonicalize().unwrap();
            let left = base.join("left");
            let right = base.join("right");
            let saved = base.join("unplugged");
            let data = base.join("app");
            fs::create_dir(&left).unwrap();
            fs::create_dir(&right).unwrap();
            for i in 0..30 {
                fs::write(
                    left.join(format!("file-{i:02}.txt")),
                    format!("payload-{i}"),
                )
                .unwrap();
            }
            let mut job = Job {
                mode,
                ..Default::default()
            };
            job.protection.deletion = crate::model::Deletion::Permanent;
            job.pairs[0].left = left.display().to_string();
            job.pairs[0].right = right.display().to_string();
            let p = Progress::default();
            let mut guard = Guard::start(std::slice::from_ref(&job), &p).unwrap();

            // Round 1: initial sync of 30 files.
            guard.before_compare(0, &job, &p).unwrap();
            let plan = compare(job.clone(), &data, &p).unwrap();
            guard.verify(0, &plan, &p).unwrap();
            plan.apply(&p).unwrap();
            guard.after_apply(&plan, &p);
            for i in 0..30 {
                assert_eq!(
                    fs::read_to_string(right.join(format!("file-{i:02}.txt"))).unwrap(),
                    format!("payload-{i}")
                );
            }

            // Replace left with an empty directory at the same path.
            fs::rename(&left, &saved).unwrap();
            fs::create_dir(&left).unwrap();

            // Round 2: both before_compare and verify must refuse the replaced root.
            assert!(guard.before_compare(0, &job, &p).is_err());
            let bad_plan = compare(job.clone(), &data, &p).unwrap();
            assert!(guard.verify(0, &bad_plan, &p).is_err());

            // Round 3: repeated polling must not rebind to the replacement.
            assert!(guard.before_compare(0, &job, &p).is_err());
            for i in 0..30 {
                assert_eq!(
                    fs::read_to_string(right.join(format!("file-{i:02}.txt"))).unwrap(),
                    format!("payload-{i}")
                );
            }

            // Restore the original directory and confirm syncing resumes.
            fs::remove_dir(&left).unwrap();
            fs::rename(&saved, &left).unwrap();
            fs::write(left.join("file-30.txt"), "resumed").unwrap();
            guard.before_compare(0, &job, &p).unwrap();
            let resumed = compare(job.clone(), &data, &p).unwrap();
            guard.verify(0, &resumed, &p).unwrap();
            resumed.apply(&p).unwrap();
            assert_eq!(
                fs::read_to_string(right.join("file-30.txt")).unwrap(),
                "resumed"
            );
        }
    }

    #[test]
    fn watch_guard_binds_newly_created_target_and_blocks_its_replacement() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let left = base.join("left");
        let right = base.join("right");
        let saved = base.join("saved-right");
        let data = base.join("app");
        fs::create_dir(&left).unwrap();
        fs::write(left.join("a.txt"), "alpha").unwrap();
        let mut job = Job {
            mode: Mode::Mirror,
            ..Default::default()
        };
        job.pairs[0].left = left.display().to_string();
        job.pairs[0].right = right.display().to_string();
        let p = Progress::default();
        let mut guard = Guard::start(std::slice::from_ref(&job), &p).unwrap();
        assert!(!right.exists());

        guard.before_compare(0, &job, &p).unwrap();
        let plan = compare(job.clone(), &data, &p).unwrap();
        guard.verify(0, &plan, &p).unwrap();
        plan.apply(&p).unwrap();
        guard.after_apply(&plan, &p);
        assert_eq!(fs::read_to_string(right.join("a.txt")).unwrap(), "alpha");

        // Replacing the newly created target must be detected on the next pass.
        fs::rename(&right, &saved).unwrap();
        fs::create_dir(&right).unwrap();
        assert!(guard.before_compare(0, &job, &p).is_err());

        fs::remove_dir(&right).unwrap();
        fs::rename(&saved, &right).unwrap();
        guard.before_compare(0, &job, &p).unwrap();
    }

    #[test]
    fn verify_rejects_plan_scanned_from_transient_swap_and_swap_back() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let left = base.join("left");
        let right = base.join("right");
        let saved = base.join("saved");
        let data = base.join("app");
        fs::create_dir(&left).unwrap();
        fs::create_dir(&right).unwrap();
        fs::write(left.join("keep.txt"), "keep").unwrap();
        fs::write(right.join("keep.txt"), "keep").unwrap();
        let mut job = Job {
            mode: Mode::Mirror,
            ..Default::default()
        };
        job.pairs[0].left = left.display().to_string();
        job.pairs[0].right = right.display().to_string();
        let p = Progress::default();
        let mut guard = Guard::start(std::slice::from_ref(&job), &p).unwrap();
        let mut monitor = Monitor::start(&job, &data, Duration::ZERO, &p).unwrap();

        // Swap left with empty dir, build a stale plan from the replacement, then swap back.
        fs::rename(&left, &saved).unwrap();
        fs::create_dir(&left).unwrap();
        let stale_plan = compare(job, &data, &p).unwrap();
        fs::remove_dir(&left).unwrap();
        fs::rename(&saved, &left).unwrap();

        assert!(guard.verify(0, &stale_plan, &p).is_err());
        assert!(monitor.verify(&stale_plan, &p).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn watch_guard_blocks_replaced_external_link_target_until_unlinked() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let data = base.join("app");
        let left = base.join("left");
        let right = base.join("right");
        let external = base.join("external");
        let offline = base.join("offline");
        for path in [&left, &right, &external] {
            fs::create_dir(path).unwrap();
        }
        fs::write(external.join("photo.jpg"), "data").unwrap();
        symlink(&external, left.join("album")).unwrap();
        let mut job = Job {
            mode: Mode::Mirror,
            links: LinkMode::Follow,
            allow_external_links: true,
            ..Default::default()
        };
        job.pairs[0].left = left.display().to_string();
        job.pairs[0].right = right.display().to_string();
        let p = Progress::default();
        let mut guard = Guard::start(std::slice::from_ref(&job), &p).unwrap();
        guard.before_compare(0, &job, &p).unwrap();
        let plan = compare(job.clone(), &data, &p).unwrap();
        guard.verify(0, &plan, &p).unwrap();
        plan.apply(&p).unwrap();
        assert_eq!(fs::read(right.join("album/photo.jpg")).unwrap(), b"data");

        fs::rename(&external, &offline).unwrap();
        fs::create_dir(&external).unwrap();
        assert!(guard.before_compare(0, &job, &p).is_err());
        let bad_plan = compare(job.clone(), &data, &p).unwrap();
        assert!(guard.verify(0, &bad_plan, &p).is_err());

        // Removing the symlink releases the old external root binding.
        fs::remove_file(left.join("album")).unwrap();
        guard.before_compare(0, &job, &p).unwrap();
    }

    #[test]
    fn watch_guard_allows_macro_date_rollover_but_blocks_in_place_replacement() {
        use chrono::TimeZone;
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let day1_dir = base.join("2026-06-01");
        let day2_dir = base.join("2026-06-02");
        let saved = base.join("saved-day2");
        let right = base.join("right");
        for path in [&day1_dir, &day2_dir, &right] {
            fs::create_dir(path).unwrap();
        }
        let day1 = chrono::Local
            .with_ymd_and_hms(2026, 6, 1, 23, 59, 59)
            .single()
            .unwrap();
        let day2 = chrono::Local
            .with_ymd_and_hms(2026, 6, 2, 0, 0, 1)
            .single()
            .unwrap();
        let mut job = Job {
            mode: Mode::Mirror,
            ..Default::default()
        };
        job.pairs[0].left = base.join("%Date%").display().to_string();
        job.pairs[0].right = right.display().to_string();
        let p = Progress::default();
        let mut guard = Guard {
            probe: probe_worker().unwrap(),
            at: day1,
            directories: std::collections::BTreeMap::from([
                (job.pairs[0].left.clone(), GuardedDir::default()),
                (job.pairs[0].right.clone(), GuardedDir::default()),
            ]),
            remote_roots: Default::default(),
            jobs: vec![JobTargets::default()],
            warned_unstable: Default::default(),
        };
        guard.bind_existing(&p).unwrap();
        assert_eq!(
            guard.directories[&job.pairs[0].left]
                .original
                .as_ref()
                .unwrap()
                .resolved,
            day1_dir
        );
        guard.pass_time_at(day2);
        guard.before_compare(0, &job, &p).unwrap();
        assert_eq!(
            guard.directories[&job.pairs[0].left]
                .original
                .as_ref()
                .unwrap()
                .resolved,
            day2_dir
        );
        // Same day in-place replacement is still blocked.
        fs::rename(&day2_dir, &saved).unwrap();
        fs::create_dir(&day2_dir).unwrap();
        assert!(guard.before_compare(0, &job, &p).is_err());
    }

    #[test]
    fn volume_remounted_allows_remount_but_rejects_in_place_or_symlink_swap() {
        #[cfg(unix)]
        let id = |dev: u64, ino: u64| Some((dev, ino, None));
        #[cfg(windows)]
        let id = |vol: u64, idx: u64| Some((vol, u128::from(idx).to_le_bytes()));

        let old = Binding {
            raw: PathBuf::from("/mnt/backup/data"),
            resolved: PathBuf::from("/mnt/backup/data"),
            identity: id(10, 100),
        };
        // Remounted at a new mount point / drive letter.
        let moved_mount = Binding {
            raw: PathBuf::from("/mnt/backup1/data"),
            resolved: PathBuf::from("/mnt/backup1/data"),
            identity: id(10, 200),
        };
        assert!(volume_remounted(&old, &moved_mount));

        // Remounted at the same mount point with a new device/volume ID.
        let new_dev = Binding {
            raw: PathBuf::from("/mnt/backup/data"),
            resolved: PathBuf::from("/mnt/backup/data"),
            identity: id(11, 200),
        };
        assert!(volume_remounted(&old, &new_dev));

        // Replaced in-place on the same mounted volume.
        let in_place = Binding {
            raw: PathBuf::from("/mnt/backup/data"),
            resolved: PathBuf::from("/mnt/backup/data"),
            identity: id(10, 200),
        };
        assert!(!volume_remounted(&old, &in_place));

        // Replaced with a symlink pointing onto a different filesystem.
        let symlink_swap = Binding {
            raw: PathBuf::from("/mnt/backup/data"),
            resolved: PathBuf::from("/tmp/empty"),
            identity: id(99, 200),
        };
        assert!(!volume_remounted(&old, &symlink_swap));

        // Unstable identities at the same mount point are never treated as remounts.
        let unstable_old = Binding {
            raw: PathBuf::from("/mnt/backup/data"),
            resolved: PathBuf::from("/mnt/backup/data"),
            identity: None,
        };
        let unstable_cur = Binding {
            raw: PathBuf::from("/mnt/backup/data"),
            resolved: PathBuf::from("/mnt/backup/data"),
            identity: None,
        };
        assert!(!volume_remounted(&unstable_old, &unstable_cur));
    }

    #[test]
    fn unstable_identity_emits_warning_and_rejects_identity_state_change() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let left = base.join("left");
        let right = base.join("right");
        fs::create_dir(&left).unwrap();
        fs::create_dir(&right).unwrap();
        let left_phrase = left.display().to_string();
        let right_phrase = right.display().to_string();
        let mut job = Job {
            mode: Mode::Mirror,
            ..Default::default()
        };
        job.pairs[0].left = left_phrase.clone();
        job.pairs[0].right = right_phrase.clone();

        let p = Progress::default();
        let mut warned = std::collections::HashSet::new();
        warn_unstable_identity(&mut warned, &p, &left_phrase, false);
        warn_unstable_identity(&mut warned, &p, &left_phrase, false);
        warn_unstable_identity(&mut warned, &p, "sftp://host/data", true);
        let warnings = p.identity_warnings.lock_ok().clone();
        assert_eq!(warnings.len(), 2);
        assert!(warnings[0].contains("未提供稳定的目录唯一标识"));
        assert!(warnings[0].contains("同路径空目录替换"));
        assert!(warnings[0].contains("不保证另一侧数据安全"));
        assert!(warnings[0].contains("--stop-on-difference true"));
        assert!(warnings[1].contains("远程目录"));
        assert!(warnings[1].contains("不保证另一侧数据安全"));
        assert_eq!(p.warning_count(), 2);

        // If a directory was previously bound without a stable identity (None) and
        // is later replaced by a filesystem WITH a stable identity (Some), Guard
        // still rejects the mismatch.
        let mut guard = Guard::start(std::slice::from_ref(&job), &p).unwrap();
        guard
            .directories
            .get_mut(&left_phrase)
            .unwrap()
            .original
            .as_mut()
            .unwrap()
            .identity = None;
        assert!(guard.before_compare(0, &job, &p).is_err());

        // Same when a directory previously had a stable identity and becomes absent or
        // replaced by a file.
        let mut guard2 = Guard::start(std::slice::from_ref(&job), &p).unwrap();
        fs::remove_dir(&left).unwrap();
        fs::write(&left, "not a dir").unwrap();
        assert!(guard2.before_compare(0, &job, &p).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn watch_guard_verify_rebinds_external_target_when_link_was_rewritten() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let data = base.join("app");
        let left = base.join("left");
        let right = base.join("right");
        let external = base.join("external");
        let old_ext = base.join("old-external");
        for path in [&left, &right, &external] {
            fs::create_dir(path).unwrap();
        }
        fs::write(external.join("a.txt"), "v1").unwrap();
        symlink(&external, left.join("album")).unwrap();
        let mut job = Job {
            mode: Mode::Mirror,
            links: LinkMode::Follow,
            allow_external_links: true,
            ..Default::default()
        };
        job.pairs[0].left = left.display().to_string();
        job.pairs[0].right = right.display().to_string();
        let p = Progress::default();
        let mut guard = Guard::start(std::slice::from_ref(&job), &p).unwrap();

        guard.before_compare(0, &job, &p).unwrap();
        let first = compare(job.clone(), &data, &p).unwrap();
        guard.verify(0, &first, &p).unwrap();

        // Replace target AND rewrite the symlink text (simulating change during scan).
        fs::rename(&external, &old_ext).unwrap();
        fs::create_dir(&external).unwrap();
        fs::write(external.join("b.txt"), "v2").unwrap();
        fs::remove_file(left.join("album")).unwrap();
        symlink("../external", left.join("album")).unwrap();

        // Directly calling verify (without an intervening before_compare) must drop
        // the old link binding and accept the rewritten link cleanly.
        let second = compare(job, &data, &p).unwrap();
        guard.verify(0, &second, &p).unwrap();
        assert_eq!(
            guard.jobs[0].linked[&external].identity,
            Binding::read(external.clone()).unwrap().identity
        );
    }
}
