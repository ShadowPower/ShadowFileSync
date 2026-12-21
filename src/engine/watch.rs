//! Native filesystem notifications, coalesced into one scan after a quiet
//! interval. A bounded channel also catches events arriving during a sync.
mod command;
mod poll;
use super::*;
use notify::{
    Config, Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher,
    event::{AccessKind, AccessMode},
};
use std::{sync::mpsc, time::Instant};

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
type Identity = (u64, u64);
#[cfg(windows)]
type Identity = (u64, [u8; 16]);

// Query identity without retaining a directory handle across an offline
// interval. Prefer a 128-bit ReFS identifier over the legacy file index.
#[cfg(windows)]
fn windows_identity(path: &Path) -> std::io::Result<Identity> {
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::*;
    let dir = File::options()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let meta = dir.metadata()?;
    if !meta.is_dir() || special(&meta) {
        return Err(std::io::ErrorKind::NotADirectory.into());
    }
    if let Some(id) = file_id::wide(&dir) {
        return Ok(id);
    }
    // SAFETY: the directory and record live through the synchronous query.
    unsafe {
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        if GetFileInformationByHandle(dir.as_raw_handle(), &mut info) == 0 {
            return Err(std::io::Error::last_os_error());
        }
        let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
        if index == 0 || index == u64::MAX {
            return Err(std::io::Error::other("监视目录缺少稳定文件标识"));
        }
        Ok((
            info.dwVolumeSerialNumber.into(),
            u128::from(index).to_le_bytes(),
        ))
    }
}

struct Binding {
    raw: PathBuf,
    resolved: PathBuf,
    identity: Identity,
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
            (meta.dev(), meta.ino())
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
type Response = (String, Result<Option<Binding>>);
fn next_probe(rx: &mpsc::Receiver<Response>, p: &Progress) -> Result<(String, Option<Binding>)> {
    loop {
        p.check()?;
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok((phrase, result)) => return Ok((phrase, result?)),
            Err(mpsc::RecvTimeoutError::Timeout) => (),
            Err(_) => bail!("目录检查服务已停止"),
        }
    }
}

struct Probe {
    phrase: String,
    raw: Option<PathBuf>,
    at: crate::paths::Instant,
    reply: mpsc::Sender<Response>,
}

fn probe(phrase: &str, raw: Option<PathBuf>, at: crate::paths::Instant) -> Result<Option<Binding>> {
    let raw = if let Some(path) = raw {
        path
    } else {
        match crate::paths::resolve(phrase, at) {
            Ok(path) => path,
            Err(e) if e.downcast_ref::<std::io::Error>().is_some_and(disconnected) => {
                return Ok(None);
            }
            Err(e) => return Err(e),
        }
    };
    match Binding::read(raw) {
        Ok(binding) => Ok(Some(binding)),
        Err(e) if disconnected(&e) => Ok(None),
        Err(e) => Err(e).with_context(|| format!("无法监视目录 {phrase}")),
    }
}

fn probe_worker() -> Result<mpsc::Sender<Probe>> {
    let (tx, rx) = mpsc::channel::<Probe>();
    std::thread::Builder::new()
        .name("directory-probe".into())
        .spawn(move || {
            for Probe {
                phrase,
                raw,
                at,
                reply,
            } in rx
            {
                let result = probe(&phrase, raw, at);
                let _ = reply.send((phrase, result));
            }
        })?;
    Ok(tx)
}

pub struct Monitor {
    probe: mpsc::Sender<Probe>,
    pub at: crate::paths::Instant,
    directories: std::collections::BTreeMap<String, Directory>,
    data: PathBuf,
    subscription: Option<Subscription>,
    quiet: Duration,
    refresh: bool,
    last_change: std::sync::Arc<std::sync::Mutex<Option<(PathBuf, &'static str)>>>,
    command_trigger: std::sync::Arc<std::sync::Mutex<Option<(PathBuf, &'static str)>>>,
    other_change: std::sync::Arc<std::sync::atomic::AtomicBool>,
    targets: follow::Targets,
    linked: std::collections::BTreeMap<PathBuf, Binding>,
}

enum Missing {
    Primary(String),
    Linked,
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
            last_change: Default::default(),
            command_trigger: Default::default(),
            other_change: Default::default(),
            targets: Default::default(),
            linked: Default::default(),
        };
        monitor.ready(p)?;
        Ok(monitor)
    }

    fn phrase_rolled_over(
        phrase: &str,
        dir: &Directory,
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
                .is_ok_and(|new_raw| dir.original.as_ref().is_none_or(|b| b.raw != new_raw))
        }
    }

    fn macro_rolled_over(&self, now: crate::paths::Instant) -> bool {
        self.directories
            .iter()
            .any(|(phrase, dir)| Self::phrase_rolled_over(phrase, dir, self.at, now))
    }

    fn pass_time_at(&mut self, now: crate::paths::Instant) -> crate::paths::Instant {
        let previous = self.at;
        self.at = now;
        let mut rebound = false;
        for (phrase, dir) in &mut self.directories {
            if Self::phrase_rolled_over(phrase, dir, previous, self.at) {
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
        for (path, &dir) in &self.targets {
            if dir {
                roots.insert(path.clone());
            } else {
                files.insert(path.clone());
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
        let last = self.last_change.clone();
        let trigger = self.command_trigger.clone();
        let other = self.other_change.clone();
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
                    let ev_path = event.paths.last().cloned().unwrap_or_default();
                    if let Some((trig_path, trig_action)) = trigger.lock_ok().as_ref()
                        && (ev_path != *trig_path || action != *trig_action)
                    {
                        other.store(true, Relaxed);
                    }
                    let mut latest = last.lock_ok();
                    *latest = Some((ev_path, action));
                    let _ = tx.try_send(());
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
                .send(Probe {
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
            if let Some(current) = current {
                if slot.is_none() {
                    *slot = Some(current);
                    continue;
                }
                if slot.as_ref().is_some_and(|old| {
                    old.identity == current.identity && old.resolved == current.resolved
                }) {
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
                    continue;
                }
            }
            missing.get_or_insert(Missing::Primary(phrase));
        }
        for old in self.linked.values() {
            let (_, current) = next_probe(&rx, p)?;
            if !current.is_some_and(|b| b.identity == old.identity && b.resolved == old.resolved) {
                missing.get_or_insert(Missing::Linked);
            }
        }
        Ok(missing)
    }

    // Returns true if subscriptions were rebuilt. A reconnect always
    // schedules a fresh comparison, even when the OS emitted no event.
    fn ready(&mut self, p: &Progress) -> Result<bool> {
        let mut linked_changed = false;
        while let Some(state) = self.missing(p)? {
            match state {
                Missing::Linked => {
                    // A followed external symlink target disappeared while all
                    // primary roots remain available. Drop the stale linked set
                    // and trigger a fresh comparison so verify() can re-discover
                    // live links or report a broken link cleanly.
                    self.linked.clear();
                    self.targets.clear();
                    self.subscription = None;
                    linked_changed = true;
                    break;
                }
                Missing::Primary(phrase) => {
                    self.subscription = None;
                    self.at = chrono::Local::now();
                    *self.last_change.lock_ok() =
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
            }
        }
        if self.subscription.is_some() {
            return Ok(linked_changed);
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
                    continue;
                }
                let original = self
                    .directories
                    .get(phrase)
                    .and_then(|d| d.original.as_ref())
                    .context("同步目录未绑定")?;
                ensure!(
                    state.exists(side) && state.roots[side] == original.resolved,
                    "监视目录在比较期间改变，已停止：{phrase}"
                );
            }
        }
        if plan.job.monitor.directories.is_empty() && self.targets != plan.external_targets {
            let mut linked = std::collections::BTreeMap::new();
            for (path, &dir) in &plan.external_targets {
                p.check()?;
                let root = if dir {
                    path.as_path()
                } else {
                    path.parent().unwrap()
                };
                if !linked.contains_key(root) {
                    let binding = Binding::read(root.to_owned())?;
                    ensure!(
                        binding.resolved == root,
                        "监视目标已改变：{}",
                        root.display()
                    );
                    linked.insert(root.to_owned(), binding);
                }
            }
            self.linked = linked;
            self.targets.clone_from(&plan.external_targets);
            // Start the replacement before releasing the previous watcher.
            // Queue one rescan to cover changes during discovery.
            self.subscription = Some(self.subscribe(p)?);
            self.refresh = true;
        } else if self.subscription.is_none() {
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
                monitor.last_change.lock_ok().take();
            }
            monitor.wait_inner(p, true)?;
            p.check()?;
            let (path, action) = monitor.last_change.lock_ok().take().unwrap_or_default();
            monitor.other_change.store(false, Relaxed);
            *monitor.command_trigger.lock_ok() = Some((path.clone(), action));
            let result = command::execute(line, &path, action, p);
            monitor.command_trigger.lock_ok().take();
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
        p.check()?;
        let repeats = |(next, kind): &(PathBuf, &'static str)| next == path && *kind == action;
        let saw_other = self.other_change.swap(false, Relaxed);
        match &mut self.subscription {
            Some(Subscription::Native(native)) => {
                let mut last = self.last_change.lock_ok();
                if !saw_other
                    && last.as_ref().is_some_and(repeats)
                    && native.events.try_recv().is_ok()
                {
                    last.take();
                }
            }
            Some(Subscription::Poll(poll)) => {
                if let Some(event) =
                    poll.changed_ignoring(&self.data, p, Duration::ZERO, Some((path, action)))?
                {
                    *self.last_change.lock_ok() = Some(event);
                    self.refresh = true;
                }
            }
            None => (),
        }
        Ok(())
    }

    /// Only safe immediately before a fresh comparison, which covers
    /// any concurrent user edits coalesced with the sync's own writes.
    pub fn settle(&mut self, p: &Progress) -> Result<()> {
        p.check()?;
        self.last_change.lock_ok().take();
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
                        *self.last_change.lock_ok() = Some(ev);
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
                            self.last_change.lock_ok().take();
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
    fn blocked_directory_probe_can_be_cancelled() {
        let p = Progress::default();
        let (_tx, rx) = mpsc::channel();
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
        assert_eq!(monitor.last_change.lock_ok().take(), Some((file, "Delete")));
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
            last_change: Default::default(),
            command_trigger: Default::default(),
            other_change: Default::default(),
            targets: Default::default(),
            linked: Default::default(),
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
}
