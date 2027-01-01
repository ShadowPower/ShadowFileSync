mod delete;
mod durability;
mod export;
mod peer_batch;
#[cfg(target_os = "linux")]
mod verified;
use super::*;
use crate::model::Deletion;
use durability::{Commit, FlushFailure};
use std::io::ErrorKind;
use std::sync::atomic::Ordering::Acquire;
use versions::Archives;

// Capture identity from the open handle, then check the name immediately
// before publishing. Staged batches may outlive the original handles.
pub(super) struct Staged {
    path: Option<tempfile::TempPath>,
    len: u64,
    pub(super) time: SystemTime,
    #[cfg(unix)]
    identity: (u64, u64),
    #[cfg(windows)]
    identity: Option<same_file::Handle>,
    #[cfg(windows)]
    omitted: Vec<std::ffi::OsString>,
    #[cfg(windows)]
    released_id: FileId,
    #[cfg(windows)]
    released: bool,
}
impl Drop for Staged {
    fn drop(&mut self) {
        if self.path.is_none() {
            return;
        }
        // TempPath normally unlinks by name even after a failed identity
        // check. A cancelled batch can also drop files without publishing.
        if self.check_for_cleanup().is_err() {
            if let Some(path) = &mut self.path {
                path.disable_cleanup(true);
            }
        } else {
            #[cfg(windows)]
            {
                self.identity.take();
                transfer::clear_readonly(self.path());
            }
        }
    }
}
#[derive(Debug)]
struct Published {
    modified: SystemTime,
    raw_mtime: Option<(i64, u32)>,
    file_id: FileId,
}

impl Published {
    fn from_peer(sec: i64, nsec: u32, file_id: FileId) -> Self {
        let modified = crate::peer::fs_ops::sec_nsec_to_system_time(sec, nsec);
        let raw_mtime = (crate::peer::fs_ops::system_time_to_sec_nsec(modified) != (sec, nsec))
            .then_some((sec, nsec));
        Self {
            modified,
            raw_mtime,
            file_id,
        }
    }
}
impl Staged {
    fn path(&self) -> &Path {
        self.path
            .as_deref()
            .expect("staged path before publication")
    }
    pub(super) fn publish(mut self, target: &Path, replace: bool) -> Result<()> {
        self.check()?;
        #[cfg(windows)]
        {
            // Release our open identity handle before renaming so SMB/NAS/FUSE
            // mounts on Windows do not reject the rename with SHARING_VIOLATION.
            self.released_id = self.published().file_id;
            self.released = true;
            drop(self.identity.take());
            if replace {
                use std::os::windows::fs::FileTypeExt;
                let target_is_dir_link =
                    fs::symlink_metadata(target).is_ok_and(|m| m.file_type().is_symlink_dir());
                if target_is_dir_link {
                    let temp_backup = target
                        .with_file_name(format!(".shadow-dirlink-{}.sfs_tmp", std::process::id()));
                    // Replace directory symlink/junction safely: park it, move file in, remove link.
                    let mut bytes = [0u8; 8];
                    let parked = if getrandom::fill(&mut bytes).is_ok() {
                        let hex = bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
                        target.with_file_name(format!(".shadow-dirlink-{hex}.sfs_tmp"))
                    } else {
                        temp_backup
                    };
                    moves::rename(target, &parked)?;
                    if let Err(err) = moves::rename(self.path(), target) {
                        if let Err(rollback) = moves::rename(&parked, target) {
                            return Err(anyhow::Error::from(err)).context(format!(
                                "替换目录链接失败且未能恢复原链接（保留在 {}）：{rollback}",
                                parked.display()
                            ));
                        }
                        return Err(err.into());
                    }
                    let _ = fs::remove_dir(&parked);
                } else if let Err(err) = fs::rename(self.path(), target) {
                    if err.kind() == ErrorKind::PermissionDenied {
                        transfer::clear_readonly(target);
                        if fs::rename(self.path(), target).is_err() {
                            return Err(err.into());
                        }
                    } else {
                        return Err(err.into());
                    }
                }
            } else {
                moves::rename(self.path(), target)?;
            }
            self.path.take().unwrap().disable_cleanup(true);
        }
        #[cfg(not(windows))]
        {
            let path = self.path.take().unwrap();
            let result = if replace {
                path.persist(target)
            } else {
                path.persist_noclobber(target)
            };
            if let Err(error) = result {
                self.path = Some(error.path);
                return Err(error.error.into());
            }
        }
        Ok(())
    }
    fn published(&self) -> Published {
        Published {
            modified: self.time,
            raw_mtime: None,
            #[cfg(unix)]
            file_id: std::num::NonZeroU64::new(self.identity.1),
            #[cfg(windows)]
            file_id: self
                .identity
                .as_ref()
                .and_then(|h| file_id::handle(h.as_file())),
            #[cfg(not(any(unix, windows)))]
            file_id: None,
        }
    }
    pub(super) fn capture_copy(file: transfer::StageFile, _requested: SystemTime) -> Result<Self> {
        // On macOS an SMB flush can drop mtime before we even close the
        // writer. Preserve the source time through close in that case.
        #[cfg(target_os = "macos")]
        if file.as_file().metadata()?.modified()? != _requested
            && crate::storage::is_smb(file.as_file())?
        {
            return Self::capture_with_time(file, Some(_requested));
        }
        Self::capture(file)
    }
    fn capture_local_copy(
        file: transfer::StageFile,
        meta: Metadata,
        _requested: SystemTime,
        check_close_time: bool,
    ) -> Result<Self> {
        #[cfg(target_os = "macos")]
        if meta.modified()? != _requested && crate::storage::is_smb(file.as_file())? {
            return Self::capture_from_meta(file, meta, Some(_requested), true);
        }
        Self::capture_from_meta(file, meta, None, check_close_time)
    }
    pub(super) fn capture(file: transfer::StageFile) -> Result<Self> {
        Self::capture_with_time(file, None)
    }
    fn capture_with_time(file: transfer::StageFile, requested: Option<SystemTime>) -> Result<Self> {
        let meta = file.as_file().metadata()?;
        Self::capture_from_meta(file, meta, requested, true)
    }
    fn capture_from_meta(
        file: transfer::StageFile,
        meta: Metadata,
        requested: Option<SystemTime>,
        check_close_time: bool,
    ) -> Result<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        #[cfg(windows)]
        let identity = {
            use std::os::windows::fs::OpenOptionsExt;
            use windows_sys::Win32::Storage::FileSystem::{
                FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
            };
            // Duplicating the writer keeps it open through publication.
            let reader = File::options()
                .access_mode(FILE_READ_ATTRIBUTES)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                .open(file.path())?;
            let handle = same_file::Handle::from_file(reader)?;
            ensure!(
                handle == same_file::Handle::from_file(file.as_file().try_clone()?)?,
                "暂存文件已被替换"
            );
            handle
        };
        let mut staged = Self {
            len: meta.len(),
            time: requested.unwrap_or(meta.modified()?),
            #[cfg(unix)]
            identity: (meta.dev(), meta.ino()),
            #[cfg(windows)]
            identity: Some(identity),
            #[cfg(windows)]
            omitted: Vec::new(),
            #[cfg(windows)]
            released_id: None,
            #[cfg(windows)]
            released: false,
            path: Some(file.into_inner().into_temp_path()),
        };
        if check_close_time {
            staged.finish_time(requested.is_some())?;
        }
        Ok(staged)
    }

    // As in FreeFileSync zen/file_access.cpp, Samba can reset mtime when
    // closing the writer. Repair only on the same object, before publication.
    fn finish_time(&mut self, smb: bool) -> Result<()> {
        let meta = fs::symlink_metadata(self.path())?;
        if meta.modified()? != self.time {
            let mut options = File::options();
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options
                    .read(true)
                    .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
            }
            #[cfg(windows)]
            {
                use std::os::windows::fs::OpenOptionsExt;
                use windows_sys::Win32::Storage::FileSystem::{
                    FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_WRITE_ATTRIBUTES,
                };
                options
                    .access_mode(FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES)
                    .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
            }
            let file = options.open(self.path())?;
            self.verify_object(&file.metadata()?)?;
            #[cfg(windows)]
            {
                let current = same_file::Handle::from_file(file.try_clone()?)?;
                ensure!(
                    self.identity.as_ref().is_some_and(|id| current == *id),
                    "暂存文件已被替换"
                );
            }
            if smb {
                // Explicit times avoid UTIME_OMIT on SMB drivers. Record
                // the server's actual precision for the publication check.
                file.set_times(
                    fs::FileTimes::new()
                        .set_accessed(SystemTime::now())
                        .set_modified(self.time),
                )?;
                let actual = file.metadata()?.modified()?;
                ensure!(
                    timestamp::seconds(actual) == timestamp::seconds(self.time),
                    "SMB 服务器未保留文件修改时间"
                );
                self.time = actual;
            } else {
                file.set_modified(self.time)?;
            }
            drop(file);
            self.check()?;
        }
        Ok(())
    }
    fn verify_object(&self, meta: &Metadata) -> Result<()> {
        let valid = meta.is_file() && !special(meta) && self.len == meta.len();
        #[cfg(unix)]
        let valid = {
            use std::os::unix::fs::MetadataExt;
            valid && (meta.dev(), meta.ino()) == self.identity
        };
        ensure!(valid, "暂存文件发生变化，请重新比较");
        Ok(())
    }
    pub(super) fn check(&self) -> Result<()> {
        self.check_inner(false)
    }
    fn check_for_cleanup(&self) -> Result<()> {
        self.check_inner(true)
    }
    fn check_inner(&self, cleanup: bool) -> Result<()> {
        let meta = fs::symlink_metadata(self.path())?;
        self.verify_object(&meta)?;
        ensure!(
            self.time == meta.modified()?,
            "暂存文件时间发生变化，请重新比较"
        );
        #[cfg(windows)]
        ensure!(
            match &self.identity {
                Some(id) => same_file::Handle::from_path(self.path()).is_ok_and(|h| h == *id),
                None => {
                    if self.released_id.is_some() {
                        self.released_id == file_id::exact_at(self.path())
                    } else {
                        cleanup && self.released
                    }
                }
            },
            "暂存文件已被替换"
        );
        #[cfg(not(windows))]
        let _ = cleanup;
        Ok(())
    }
}

const BATCH_SIZE: usize = 2048;
const SLICE_WINDOW: usize = BATCH_SIZE;
const DELETE_RECHECK: std::time::Duration = std::time::Duration::from_millis(250);
const PARENT_CACHE_TTL: Duration = Duration::from_millis(500);
const PARENT_CACHE_MAX_DIRS: usize = 4_096;
const BATCH_BYTES: u64 = 128 * 1024 * 1024;
pub(super) const BATCH_MIN: usize = 16;
const HDD_BATCH_FILE_MAX: u64 = 4 * 1024 * 1024;
pub(super) const HDD_BATCH_BYTES: u64 = 64 * 1024 * 1024;
pub(super) const HDD_BATCH_FILES: usize = 512;
pub(super) const HDD_BATCH_MIN: usize = 4;

#[cfg(target_os = "linux")]
pub(super) fn verified_batch_limit(limit: usize, open: usize, pairs: usize) -> usize {
    // Leave room for UI, lock, journal, and unrelated descriptors. Count the
    // process's existing handles too so a large batch cannot crowd them out.
    let reserve = (limit / 4).max(16);
    limit
        .saturating_sub(open)
        .saturating_sub(reserve)
        .saturating_div(2)
        .saturating_div(pairs.max(1))
        .min(256)
}

// The same iterator must be used by the space estimate and publication.
// Bound both the number of directory entries and the staged logical bytes.
pub(super) fn batches<'a, T: std::ops::Deref<Target = Row>>(
    plan: &Plan,
    mut rows: &'a [T],
) -> impl Iterator<Item = &'a [T]> {
    let limit = plan.batch_limit().max(1);
    std::iter::from_fn(move || {
        if rows.is_empty() {
            return None;
        }
        let mut count = 0;
        let mut bytes = 0;
        for row in rows.iter().take(limit) {
            let src = 1 - row.action.target().unwrap();
            let size = row.sides[src].as_ref().unwrap().size;
            if count != 0 && size > BATCH_BYTES - bytes {
                break;
            }
            count += 1;
            bytes += size;
            if bytes >= BATCH_BYTES {
                break;
            }
        }
        let (chunk, rest) = rows.split_at(count);
        rows = rest;
        Some(chunk)
    })
}

// Same wave chunking for preflight space estimation (Linux) and shared-HDD execution.
pub(super) fn hdd_batches<T: std::ops::Deref<Target = Row>>(
    mut rows: &[T],
) -> impl Iterator<Item = &[T]> {
    std::iter::from_fn(move || {
        if rows.is_empty() {
            return None;
        }
        let mut count = 0usize;
        let mut bytes = 0u64;
        for row in rows.iter().take(HDD_BATCH_FILES) {
            let src = 1 - row.action.target().unwrap();
            let size = row.sides[src].as_ref().unwrap().size;
            if count != 0 && size > HDD_BATCH_BYTES - bytes {
                break;
            }
            count += 1;
            bytes += size;
            if bytes >= HDD_BATCH_BYTES {
                break;
            }
        }
        let (wave, rest) = rows.split_at(count);
        rows = rest;
        Some(wave)
    })
}

pub(super) fn metadata(path: &Path) -> Result<Option<Metadata>> {
    leaf_metadata(path, false)
}
pub(super) fn leaf_metadata(path: &Path, allow_link: bool) -> Result<Option<Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(m) => {
            ensure!(
                !special(&m) || (allow_link && m.is_symlink()),
                "路径含链接或特殊文件：{}",
                path.display()
            );
            Ok(Some(m))
        }
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

// Validate components before creating anything. Never recurse through a link
// or remove a directory tree to satisfy an individual preview row.
pub(super) fn check_parents(root: &Path, rel: &Path, create: bool) -> Result<bool> {
    check_parents_with(root, rel, create, |path| Ok(fs::create_dir(path)?))
}

fn check_parents_with(
    root: &Path,
    rel: &Path,
    create: bool,
    mut mkdir: impl FnMut(&Path) -> Result<()>,
) -> Result<bool> {
    ensure!(
        metadata(root)?.is_some_and(|m| m.is_dir()) && root.canonicalize()? == root,
        "根目录已改变：{}",
        root.display()
    );
    let mut path = root.to_owned();
    for part in rel.parent().unwrap().components() {
        path.push(part);
        if let Some(m) = metadata(&path)? {
            ensure!(m.is_dir(), "父目录已改变：{}", path.display());
        } else if create {
            match mkdir(&path) {
                Ok(()) => (),
                Err(e)
                    if e.downcast_ref::<std::io::Error>()
                        .is_some_and(|io| io.kind() == ErrorKind::AlreadyExists)
                        && metadata(&path)?.is_some_and(|m| m.is_dir()) => {}
                Err(e) => return Err(e),
            }
        } else {
            return Ok(false);
        }
    }
    Ok(true)
}

#[derive(Clone, Copy)]
pub(super) struct DirEntry {
    pub(super) exists: bool,
    #[cfg(target_os = "linux")]
    dev: Option<u64>,
}

pub(super) struct RootParents {
    #[cfg(target_os = "linux")]
    root_dev: u64,
    pub(super) dirs: HashMap<PathBuf, DirEntry>,
}

// Window-scoped freshness gate for remote `preflight_files` listings (<= SLICE_WINDOW rows).
// Captured BEFORE listing so any pause, interactive prompt, failure, or retry during or after
// the remote listing immediately invalidates it. Intentionally does NOT expire against the
// 500 ms local-FS `PARENT_CACHE_TTL`, because WAN remote listings routinely exceed 500 ms.
#[derive(Clone, Copy)]
pub(super) struct ListedFreshness {
    wait_epoch: u64,
    failed: u64,
    retries: u64,
}

impl ListedFreshness {
    pub(super) fn capture(p: &Progress) -> Self {
        Self {
            wait_epoch: p.wait_epoch(),
            failed: p.decisions.failure_count.load(Acquire),
            retries: p.retries.load(Acquire),
        }
    }

    pub(super) fn is_fresh(&self, p: &Progress) -> bool {
        !p.waiting_for_input()
            && p.wait_epoch() == self.wait_epoch
            && p.decisions.failure_count.load(Acquire) == self.failed
            && p.retries.load(Acquire) == self.retries
    }
}

fn preflight_listed_window(
    state: &PairState,
    rows: &[&Row],
    p: &Progress,
) -> Result<([Vec<bool>; 2], Option<ListedFreshness>)> {
    if rows.is_empty() || (state.server(0).is_none() && state.server(1).is_none()) {
        return Ok(([Vec::new(), Vec::new()], None));
    }
    p.check()?;
    let fresh = ListedFreshness::capture(p);
    let listed = |side| -> Result<Vec<bool>> {
        let mut flags = Vec::new();
        if let Some(remote) = state.server(side) {
            let ids = remote.preflight_files(rows, side, p)?;
            if !ids.is_empty() {
                flags.resize(rows.len(), false);
                for i in ids {
                    flags[i] = true;
                }
            }
        }
        Ok(flags)
    };
    let (left, right) = rayon::join(|| listed(0), || listed(1));
    Ok(([left?, right?], Some(fresh)))
}

// Phase-scoped parent/root verification cache. Never shared across phases,
// waits/pauses/prompts, or retries, and never caches errors: any unexpected
// or invalid component falls back to uncached `check_parents` so error
// handling and retries stay identical.
pub(super) struct CheckedParents {
    mtp: remote::mtp::Preview,
    pub(super) by_root: HashMap<PathBuf, RootParents>,
    wait_epoch: u64,
    checked_at: std::time::Instant,
    progress_baseline: Option<(u64, u64)>,
}

impl CheckedParents {
    pub(super) fn new(wait_epoch: u64) -> Self {
        Self {
            mtp: remote::mtp::Preview::default(),
            by_root: HashMap::new(),
            wait_epoch,
            checked_at: std::time::Instant::now(),
            progress_baseline: None,
        }
    }

    pub(super) fn with_progress_baseline(
        mut self,
        failures_before: u64,
        retries_before: u64,
    ) -> Self {
        self.progress_baseline = Some((failures_before, retries_before));
        self
    }

    pub(super) fn is_fresh(&self, p: &Progress) -> bool {
        !p.waiting_for_input()
            && p.wait_epoch() == self.wait_epoch
            && self.checked_at.elapsed() < PARENT_CACHE_TTL
            && self.progress_baseline.is_none_or(|(failures, retries)| {
                p.decisions.failure_count.load(Acquire) == failures
                    && p.retries.load(Acquire) == retries
            })
    }

    pub(super) fn clear(&mut self) {
        self.by_root.clear();
    }

    pub(super) fn refresh_if_stale(
        &mut self,
        p: &Progress,
        last_wait_epoch: &mut u64,
        last_failed: &mut u64,
        last_retries: &mut u64,
    ) -> bool {
        let cur_wait_epoch = p.wait_epoch();
        let cur_failed = p.decisions.failure_count.load(Acquire);
        let cur_retries = p.retries.load(Acquire);
        if cur_wait_epoch != *last_wait_epoch
            || cur_failed != *last_failed
            || cur_retries != *last_retries
            || !self.is_fresh(p)
        {
            *self = Self::new(cur_wait_epoch).with_progress_baseline(cur_failed, cur_retries);
            *last_wait_epoch = cur_wait_epoch;
            *last_failed = cur_failed;
            *last_retries = cur_retries;
            return true;
        }
        false
    }

    fn ensure_root(&mut self, root: &Path) -> Option<&mut RootParents> {
        if !self.by_root.contains_key(root) {
            if let Some(m) = metadata(root).ok().flatten().filter(Metadata::is_dir)
                && root.canonicalize().ok().as_deref() == Some(root)
            {
                #[cfg(target_os = "linux")]
                let root_dev = {
                    use std::os::unix::fs::MetadataExt;
                    m.dev()
                };
                #[cfg(not(target_os = "linux"))]
                let _ = m;
                self.by_root.insert(
                    root.to_owned(),
                    RootParents {
                        #[cfg(target_os = "linux")]
                        root_dev,
                        dirs: HashMap::new(),
                    },
                );
            } else {
                return None;
            }
        }
        self.by_root.get_mut(root)
    }

    fn dir_count(&self) -> usize {
        self.by_root.values().map(|r| r.dirs.len()).sum()
    }

    pub(super) fn record(&mut self, root: &Path, rel: &Path, cache_missing: bool) {
        self.record_capped(root, rel, cache_missing, usize::MAX);
    }

    fn record_capped(&mut self, root: &Path, rel: &Path, cache_missing: bool, max_dirs: usize) {
        let current_total = self.dir_count();
        if current_total >= max_dirs {
            return;
        }
        let Some(root_entry) = self.ensure_root(root) else {
            return;
        };
        let other_dirs = current_total - root_entry.dirs.len();
        let root_limit = max_dirs.saturating_sub(other_dirs);
        let dirs = &mut root_entry.dirs;
        let Some(parent) = rel.parent().filter(|p| !p.as_os_str().is_empty()) else {
            return;
        };
        if dirs.contains_key(parent) {
            return;
        }
        let mut rel_cur = PathBuf::new();
        let mut full_cur = root.to_owned();
        for part in parent.components() {
            rel_cur.push(part);
            full_cur.push(part);
            if let Some(entry) = dirs.get(&rel_cur) {
                if entry.exists {
                    continue;
                }
                if cache_missing && dirs.len() < root_limit {
                    dirs.insert(
                        parent.to_owned(),
                        DirEntry {
                            exists: false,
                            #[cfg(target_os = "linux")]
                            dev: None,
                        },
                    );
                }
                return;
            }
            if dirs.len() >= root_limit {
                return;
            }
            match metadata(&full_cur) {
                Ok(Some(m)) if m.is_dir() => {
                    #[cfg(target_os = "linux")]
                    let dev = {
                        use std::os::unix::fs::MetadataExt;
                        Some(m.dev())
                    };
                    dirs.insert(
                        rel_cur.clone(),
                        DirEntry {
                            exists: true,
                            #[cfg(target_os = "linux")]
                            dev,
                        },
                    );
                }
                Ok(None) => {
                    if cache_missing {
                        dirs.insert(
                            rel_cur,
                            DirEntry {
                                exists: false,
                                #[cfg(target_os = "linux")]
                                dev: None,
                            },
                        );
                        if dirs.len() < root_limit {
                            dirs.insert(
                                parent.to_owned(),
                                DirEntry {
                                    exists: false,
                                    #[cfg(target_os = "linux")]
                                    dev: None,
                                },
                            );
                        }
                    }
                    return;
                }
                _ => return,
            }
        }
    }

    pub(super) fn mark_existing(&mut self, root: &Path, rel_dir: &Path) {
        if let Some(root_entry) = self.by_root.get_mut(root) {
            root_entry.dirs.insert(
                rel_dir.to_owned(),
                DirEntry {
                    exists: true,
                    #[cfg(target_os = "linux")]
                    dev: None,
                },
            );
        }
    }

    /// Record `root` and every ancestor of `rel`'s parent as existing after an
    /// uncached `check_parents(root, rel, true)` just succeeded.
    pub(super) fn note_verified_parents(&mut self, root: &Path, rel: &Path) {
        if !self.by_root.contains_key(root) {
            #[cfg(target_os = "linux")]
            let root_dev = {
                use std::os::unix::fs::MetadataExt;
                let Ok(Some(m)) = metadata(root) else {
                    return;
                };
                if !m.is_dir() {
                    return;
                }
                m.dev()
            };
            self.by_root.insert(
                root.to_owned(),
                RootParents {
                    #[cfg(target_os = "linux")]
                    root_dev,
                    dirs: HashMap::new(),
                },
            );
        }
        let Some(root_entry) = self.by_root.get_mut(root) else {
            return;
        };
        let Some(parent) = rel.parent().filter(|p| !p.as_os_str().is_empty()) else {
            return;
        };
        let mut cur = PathBuf::new();
        for part in parent.components() {
            cur.push(part);
            root_entry
                .dirs
                .entry(cur.clone())
                .and_modify(|e| e.exists = true)
                .or_insert(DirEntry {
                    exists: true,
                    #[cfg(target_os = "linux")]
                    dev: None,
                });
        }
    }

    fn prepare_rows_with_budget<T: std::ops::Deref<Target = Row>>(
        pairs: &[PairState],
        rows: &[T],
        p: &Progress,
        cache_missing: bool,
        max_dirs: usize,
        max_build_time: Duration,
    ) -> Result<Self> {
        p.check()?;
        let wait_epoch = p.wait_epoch();
        let failed_before = p.decisions.failure_count.load(Acquire);
        let retries_before = p.retries.load(Acquire);
        // Capture `checked_at` BEFORE walking so entries are never treated as
        // fresher than when they were stat'd; stop populating early at half the
        // TTL so populated entries still retain usable cache life.
        let mut cache = Self::new(wait_epoch).with_progress_baseline(failed_before, retries_before);
        let mut last = [None; 2];
        for (idx, row) in rows.iter().enumerate() {
            if idx.is_multiple_of(64) {
                if idx != 0 {
                    p.check()?;
                    if !cache.is_fresh(p) {
                        break;
                    }
                }
                if cache.dir_count() >= max_dirs || cache.checked_at.elapsed() >= max_build_time {
                    break;
                }
            }
            let state = &pairs[row.pair];
            if row.follows_links() {
                continue;
            }
            for (side, previous) in last.iter_mut().enumerate() {
                if state.server(side).is_some() {
                    continue;
                }
                // Consecutive siblings need only one walk of their shared
                // prefix. A failed lookup still falls back to check_parents.
                let path = row.path(side);
                let key = (row.pair, path.parent().map(Path::as_os_str));
                if *previous != Some(key) {
                    if cache.dir_count() >= max_dirs || cache.checked_at.elapsed() >= max_build_time
                    {
                        return Ok(cache);
                    }
                    cache.record_capped(&state.roots[side], path, cache_missing, max_dirs);
                    *previous = Some(key);
                }
                if row.diff == Diff::Moved {
                    if cache.dir_count() >= max_dirs || cache.checked_at.elapsed() >= max_build_time
                    {
                        return Ok(cache);
                    }
                    cache.record_capped(
                        &state.roots[side],
                        row.path(1 - side),
                        cache_missing,
                        max_dirs,
                    );
                }
            }
        }
        Ok(cache)
    }

    fn prepare_rows_with_missing<T: std::ops::Deref<Target = Row>>(
        pairs: &[PairState],
        rows: &[T],
        p: &Progress,
        cache_missing: bool,
    ) -> Result<Self> {
        Self::prepare_rows_with_budget(
            pairs,
            rows,
            p,
            cache_missing,
            PARENT_CACHE_MAX_DIRS,
            PARENT_CACHE_TTL / 2,
        )
    }

    pub(super) fn prepare_rows<T: std::ops::Deref<Target = Row>>(
        pairs: &[PairState],
        rows: &[T],
        p: &Progress,
    ) -> Result<Self> {
        Self::prepare_rows_with_missing(pairs, rows, p, true)
    }

    pub(super) fn prepare_existing_rows<T: std::ops::Deref<Target = Row>>(
        pairs: &[PairState],
        rows: &[T],
        p: &Progress,
    ) -> Result<Self> {
        Self::prepare_rows_with_missing(pairs, rows, p, false)
    }

    pub(super) fn lookup(&self, root: &Path, rel: &Path) -> Option<bool> {
        let root_entry = self.by_root.get(root)?;
        let Some(parent) = rel.parent().filter(|p| !p.as_os_str().is_empty()) else {
            return Some(true);
        };
        root_entry.dirs.get(parent).map(|e| e.exists)
    }

    #[cfg(target_os = "linux")]
    fn parent_dev(&self, root: &Path, rel: &Path) -> Option<u64> {
        let root_entry = self.by_root.get(root)?;
        let Some(parent) = rel.parent().filter(|p| !p.as_os_str().is_empty()) else {
            return Some(root_entry.root_dev);
        };
        root_entry
            .dirs
            .get(parent)
            .filter(|e| e.exists)
            .and_then(|e| e.dev)
    }

    pub(super) fn check_parents(&self, root: &Path, rel: &Path, create: bool) -> Result<bool> {
        if let Some(exists) = self.lookup(root, rel)
            && (exists || !create)
        {
            return Ok(exists);
        }
        check_parents(root, rel, create)
    }
}

fn note_if_untrusted(
    commit: &Commit<'_>,
    root: &Path,
    rel: &Path,
    full_path: &Path,
    cache: Option<&CheckedParents>,
) {
    #[cfg(target_os = "linux")]
    if let Some(dev) = cache.and_then(|c| c.parent_dev(root, rel)) {
        commit.note_if_untrusted_dev(dev);
        return;
    }
    #[cfg(not(target_os = "linux"))]
    let _ = (root, rel, cache);
    commit.note_if_untrusted_path(full_path);
}

pub(super) fn validate(
    root: &Path,
    rel: &Path,
    expected: Option<&Stamp>,
    progress: &Progress,
    hash: bool,
    buffer: usize,
) -> Result<()> {
    validate_with_parents(
        root,
        rel,
        expected,
        progress,
        hash,
        buffer,
        Validation::Stored,
    )
}

// Archive receipts can describe copies on another volume or installation.
// Only compare file IDs for live entries in this preview.
enum Validation<'a> {
    Stored,
    Preview(Option<&'a CheckedParents>),
}

pub(super) fn validate_preview(
    root: &Path,
    rel: &Path,
    expected: Option<&Stamp>,
    progress: &Progress,
    hash: bool,
    buffer: usize,
) -> Result<()> {
    validate_with_parents(
        root,
        rel,
        expected,
        progress,
        hash,
        buffer,
        Validation::Preview(None),
    )
}

fn validate_with_parents(
    root: &Path,
    rel: &Path,
    expected: Option<&Stamp>,
    progress: &Progress,
    hash: bool,
    buffer: usize,
    validation: Validation<'_>,
) -> Result<()> {
    progress.check()?;
    let exists = match validation {
        Validation::Preview(Some(cache)) if cache.is_fresh(progress) => {
            cache.check_parents(root, rel, false)?
        }
        _ => check_parents(root, rel, false)?,
    };
    if !exists {
        ensure!(
            expected.is_none(),
            "比较后路径已改变，请重新比较：{}",
            root.join(rel).display()
        );
        return Ok(());
    }
    let path = root.join(rel);
    #[cfg(windows)]
    let (actual, preloaded_id) = if matches!(validation, Validation::Preview(_))
        && let Some(stamp) = expected
        && stamp.extra().link.is_none()
        && stamp.file_id.or(stamp.extra().preview_id).is_some()
    {
        match file_id::entry_meta_and_id(&path, stamp.dir) {
            Ok((m, id)) => {
                ensure!(!special(&m), "路径含链接或特殊文件：{}", path.display());
                (Some(m), Some(id))
            }
            Err(e) if e.kind() == ErrorKind::NotFound => (None, None),
            Err(_) => (leaf_metadata(&path, false)?, None),
        }
    } else {
        (
            leaf_metadata(&path, expected.is_some_and(|s| s.extra().link.is_some()))?,
            None,
        )
    };
    #[cfg(not(windows))]
    let actual = leaf_metadata(&path, expected.is_some_and(|s| s.extra().link.is_some()))?;
    let same = match (actual, expected) {
        (None, None) => true,
        (Some(m), Some(stamp)) => {
            let mut now = Stamp::read_entry(&path, &m)?;
            if matches!(validation, Validation::Preview(_))
                && let Some(expected_id) = stamp.file_id.or(stamp.extra().preview_id)
            {
                // Move detection excludes hard links. For a preview we must
                // still compare the actual ID even if the link count changed.
                #[cfg(windows)]
                let current = preloaded_id.unwrap_or_else(|| {
                    if stamp.dir {
                        file_id::dir_at(&path)
                    } else {
                        file_id::exact_at(&path)
                    }
                });
                #[cfg(unix)]
                let current = {
                    use std::os::unix::fs::MetadataExt;
                    std::num::NonZeroU64::new(m.ino())
                };
                ensure!(
                    current == Some(expected_id),
                    "比较后文件已被替换，请重新比较：{}",
                    path.display()
                );
            }
            if hash && stamp.hash.is_some() {
                ensure!(
                    now.extra().link.is_some() == stamp.extra().link.is_some() && !now.dir,
                    "路径类型已改变"
                );
                now.hash = Some(match now.link_target() {
                    Some(target) => transfer::digest(target.as_bytes()),
                    None => transfer::fingerprint_checked(&path, &m, progress, buffer)?,
                });
                ensure!(
                    now.hash == stamp.hash,
                    "比较后文件内容已改变：{}",
                    path.display()
                );
            }
            now.same(stamp) && (stamp.extra().link.is_none() || now.modified == stamp.modified)
        }
        _ => false,
    };
    ensure!(same, "比较后路径已改变，请重新比较：{}", path.display());
    Ok(())
}

// Independent finalizers must all run, including after a failed transfer.
// Preserve the original error chain when there is a single failure.
pub(super) fn finish_errors(errors: impl IntoIterator<Item = anyhow::Error>) -> Result<()> {
    let mut errors = errors.into_iter();
    if let Some(first) = errors.next() {
        let details = errors.map(|e| format!("{e:#}")).collect::<Vec<_>>();
        if details.is_empty() {
            return Err(first);
        }
        bail!("{first:#}\n{}", details.join("\n"));
    }
    Ok(())
}

fn finalize<T>(outcome: Result<T>, cleanup: Result<()>) -> Result<T> {
    match (outcome, cleanup) {
        (result, Ok(())) => result,
        (Ok(_), Err(error)) => Err(error),
        (Err(error), Err(other)) => Err(error.context(format!("{other:#}"))),
    }
}

pub(super) fn local_lock(data: &Path) -> Result<crate::lock::Exclusive> {
    fs::create_dir_all(data)?;
    let mut opts = File::options();
    opts.write(true).create(true).truncate(false);
    let lock = crate::safety::open_nofollow(&data.join("sync.lock"), &mut opts)?;
    crate::lock::Exclusive::acquire(lock).context("另一个同步任务正在执行")
}

// Each confirmed operation owns a completion slot. Recording the staged
// metadata at publication avoids a second stat and avoids mistaking a later
// edit by another program for our own write.
struct Operation<'a> {
    row: &'a Row,
    completed: std::sync::OnceLock<Option<Published>>,
    // A published replacement still needs a durability barrier if its rename fails.
    partial: AtomicBool,
}
impl std::ops::Deref for Operation<'_> {
    type Target = Row;
    fn deref(&self) -> &Row {
        self.row
    }
}
impl Operation<'_> {
    fn ensure_parents(
        &self,
        plan: &Plan,
        pending: &permissions::Directories,
        base: &Path,
        rel: &Path,
        cache: Option<&CheckedParents>,
    ) -> Result<()> {
        if cache.and_then(|c| c.lookup(base, rel)) == Some(true) {
            return Ok(());
        }
        let pair = &plan.pairs[self.pair];
        if plan.copy_destination.is_some()
            || self.follows_links()
            || pair.remote()
            || plan.job.metadata == Default::default()
        {
            check_parents(base, rel, true)?;
            return Ok(());
        }
        let t = self.action.target().unwrap();
        check_parents_with(base, rel, true, |dst| {
            // Multiple files in a batch can share a missing parent. Recheck
            // under the lock so its metadata is applied exactly once.
            let _guard = pending.implicit.lock_ok();
            if let Some(meta) = metadata(dst)? {
                ensure!(meta.is_dir(), "父目录已改变：{}", dst.display());
                return Ok(());
            }
            let depth = dst.strip_prefix(base)?.components().count();
            let src_rel: PathBuf = self.path(1 - t).components().take(depth).collect();
            let src = pair.roots[1 - t].join(&src_rel);
            metadata(&src)?
                .filter(Metadata::is_dir)
                .context("源父目录已改变")?;
            permissions::directory(&src, dst, plan.job.metadata, pending)
        })?;
        Ok(())
    }

    fn finish_copy(&self, root: &Path, p: &Progress, published: Published) -> Result<()> {
        if let Err(e) = self.fix_name(root) {
            self.partial.store(true, Relaxed);
            return Err(e);
        }
        self.finish(p, Some(published));
        Ok(())
    }

    fn finish(&self, p: &Progress, published: Option<Published>) {
        self.completed
            .set(published)
            .expect("operation already recorded");
        p.done.fetch_add(1, Relaxed);
    }
}

impl Plan {
    pub(super) fn validate(&self, row: &Row, p: &Progress, hash: bool) -> Result<()> {
        self.validate_with_parents(row, p, hash, None, [false; 2], None)
    }

    fn validate_side_with_parents(
        row: &Row,
        state: &PairState,
        i: usize,
        p: &Progress,
        hash: bool,
        parents: Option<&CheckedParents>,
    ) -> Result<()> {
        let parents = parents.filter(|cache| cache.is_fresh(p));
        if hash
            && p.phase() == Phase::Preflight
            && let Some(cache) = parents
            && let Some(server) = state.server(i)
            && server.address.protocol == remote::Protocol::Mtp
            && row.sides[i].as_ref().is_none_or(|s| s.hash.is_none())
        {
            p.check()?;
            if cache.is_fresh(p) {
                return cache
                    .mtp
                    .validate(server, row.path(i), row.sides[i].as_ref(), p);
            }
            return row.validate_side(state, i, p, hash);
        }
        if let Some(cache) = parents
            && state.server(i).is_none()
            && !row.follows_links()
        {
            return validate_with_parents(
                &state.roots[i],
                row.path(i),
                row.sides[i].as_ref(),
                p,
                hash,
                row.policy(state).buffer,
                Validation::Preview(Some(cache)),
            );
        }
        row.validate_side(state, i, p, hash)
    }

    fn validate_with_parents(
        &self,
        row: &Row,
        p: &Progress,
        hash: bool,
        parents: Option<&CheckedParents>,
        listed: [bool; 2],
        listed_fresh: Option<&ListedFreshness>,
    ) -> Result<()> {
        let state = &self.pairs[row.pair];
        if !row.moves_only()
            && let Some(t) = row.action.target()
        {
            if !row.action.deletes()
                && row.sides[1 - t]
                    .as_ref()
                    .is_some_and(|s| s.document.is_some())
            {
                ensure!(!self.job.verify, "Google 在线文档不支持逐字节写后校验");
            }
            if let Some(doc) = row.sides[t].as_ref().filter(|s| s.document.is_some()) {
                let rule = self.target_protection(row.pair, t);
                if rule.deletion == Deletion::Versions {
                    if !rule.folder.is_empty() {
                        let vault = remote::Address::at(&rule.folder, self.at)
                            .context("Google 在线文档需要同账号 Drive 版本目录")?;
                        ensure!(
                            state
                                .server(t)
                                .is_some_and(|s| vault.can_archive_documents(&s.address)),
                            "Google 在线文档需要可写且启用在线文档的同账号 Drive 版本目录"
                        );
                    }
                    if !rule.folder.is_empty()
                        || rule.style != crate::model::Style::Replace
                            && (rule.days > 0 || rule.max_count > 0)
                    {
                        ensure!(
                            doc.verified_receipt(),
                            "Drive 未提供在线文档版本号，无法核对存档"
                        );
                    }
                }
            }
        }
        let policy = row.policy(state);
        let check = |i: usize| -> Result<()> {
            let root = &state.roots[i];
            let validation = if listed[i]
                && listed_fresh.is_some_and(|fresh| fresh.is_fresh(p))
                && hash
                && let Some(remote) = state.server(i)
            {
                remote.validate_contents(row.path(i), row.sides[i].as_ref(), p)
            } else {
                Self::validate_side_with_parents(row, state, i, p, hash, parents)
            };
            #[cfg(windows)]
            let validation = if self.job.copy_locked
                && hash
                && state.server(i).is_none()
                && !row.action.deletes()
                && !row.moves_only()
                && row.action.target() == Some(1 - i)
                && validation.as_ref().is_err_and(snapshot::locked)
            {
                Self::validate_side_with_parents(row, state, i, p, false, parents)?;
                let stamp = row.sides[i].as_ref().context("缺少来源信息")?;
                let path = snapshot::source(&row.physical(state, i, false), stamp, p)?;
                ensure!(
                    stamp.hash == Some(fingerprint(&path, p, policy.buffer)?),
                    "快照与预览内容不同"
                );
                Ok(())
            } else {
                validation
            };
            validation?;
            if row.diff == Diff::Moved {
                if let Some(remote) = state.server(i) {
                    remote.validate(row.path(1 - i), None, false, p)?;
                } else {
                    validate_with_parents(
                        root,
                        row.path(1 - i),
                        None,
                        p,
                        false,
                        policy.buffer,
                        Validation::Preview(parents),
                    )?;
                    ensure!(
                        moves::single_link(state, i, row.path(i))?,
                        "移动前文件链接数量已改变"
                    );
                }
            }
            Ok(())
        };
        if hash
            && row.sides.iter().all(|side| {
                side.as_ref()
                    .is_some_and(|s| s.hash.is_some() && policy.parallel_reads(s.size))
            })
        {
            let (left, right) = rayon::join(|| check(0), || check(1));
            left?;
            right?;
        } else {
            check(0)?;
            check(1)?;
        }
        if row.diff == Diff::Moved && !state.remote() {
            ensure!(
                moves::matching_files(
                    &state.roots[0].join(row.path(0)),
                    &state.roots[1].join(row.path(1)),
                    row.sides[0].as_ref().unwrap(),
                    row.sides[1].as_ref().unwrap(),
                )?,
                "移动前文件标识或权限已改变，请重新比较：{}",
                row.path_label()
            );
        }
        Ok(())
    }

    pub(super) fn recheck_ignores(&self, p: &Progress) -> Result<Option<Plan>> {
        // An ignore file may itself be excluded, or may have been added after
        // the preview. Re-evaluate the visible paths before applying any edits.
        let filters = &self.job.filters;
        if filters.cache_tag || filters.ignores.contains(&true) {
            let mut check = self.job.clone();
            check.compare = Compare::Time;
            check.detect_moves = false;
            for pair in &mut check.pairs {
                pair.local.compare = None
            }
            let fresh = compare_at(check, &self.data, p, self.at)?;
            // Root creation and shared history can write even with no rows.
            if filters.cache_tag {
                for i in 0..self.pairs.len() {
                    ensure!(
                        !fresh.root_excluded(i) || self.root_excluded(i),
                        "第 {} 组根目录新增了 CACHEDIR.TAG 标记，请重新比较",
                        i + 1
                    );
                }
            }
            return Ok(Some(fresh));
        }
        Ok(None)
    }

    pub(super) fn check_visible(&self, action: &Row) -> Result<()> {
        for path in std::iter::once(action.rel.as_path()).chain(
            action
                .alternate()
                .filter(|_| action.diff == Diff::Moved)
                .map(|(_, path)| path.as_path()),
        ) {
            let found = self.rows.binary_search_by(|r| {
                r.pair
                    .cmp(&action.pair)
                    .then_with(|| r.rel.as_path().cmp(path))
            });
            // A manual exception is valid only for size/date limits.
            // Hard exclusions are always resolved first on both sides.
            if action.included_by_user
                && found.is_err()
                && self
                    .excluded
                    .binary_search_by(|e| {
                        e.pair
                            .cmp(&action.pair)
                            .then_with(|| e.path.as_path().cmp(path))
                    })
                    .is_ok_and(|i| self.excluded[i].can_include)
            {
                continue;
            }
            ensure!(
                found.is_ok_and(|i| {
                    let current = &self.rows[i];
                    current.diff != Diff::Ambiguous
                        && (current.diff != Diff::Type || action.diff == Diff::Type)
                        && (action.diff == Diff::Moved
                            || (0..2).all(|side| current.path(side) == action.path(side)))
                }),
                "过滤规则或目录已改变，请重新比较：{}",
                path.display()
            );
        }

        Ok(())
    }
    pub fn apply(&self, p: &Progress) -> Result<Totals> {
        self.apply_recorded(p, None)
    }

    pub fn apply_recorded<'a>(
        &'a self,
        p: &Progress,
        completed: Option<&mut std::collections::HashSet<(usize, &'a Path)>>,
    ) -> Result<Totals> {
        p.check()?;
        ensure!(
            self.pairs.iter().all(|pair| pair.empty_side.is_none()),
            "单侧浏览不能同步，请补全左右文件夹后重新比较"
        );
        permissions::supported(self.job.metadata)?;
        ensure!(
            self.job.metadata == Default::default() || self.pairs.iter().all(|pair| !pair.remote()),
            "远程存储不支持复制所有者、权限或扩展属性"
        );
        #[cfg(any(windows, target_os = "macos"))]
        let _activity = activity::begin();
        p.skipped_conflicts.store(
            self.rows
                .iter()
                .filter(|r| !r.omitted && r.action == Action::Conflict)
                .count() as u64,
            Relaxed,
        );
        self.register_errors(p);
        p.set_phase(Phase::Preflight);
        if self.job.lock_directories {
            for state in &self.pairs {
                for side in 0..2 {
                    if state.exists(side) && state.server(side).is_none() {
                        dir_lock::available(&state.roots[side], p)?;
                    }
                }
            }
        }
        peer_batch::warm_data_lanes(self);
        // Wait for remote roots before acquiring the local data lock so other
        // jobs sharing `self.data` are not blocked while waiting on a remote lock.
        self.verify_roots(p, true)?;
        let _lock = local_lock(&self.data)?;
        let mut pending = permissions::Directories::default();
        #[cfg(windows)]
        let _snapshots = p.snapshots.scope();
        let result = self.apply_locked(p, completed, &mut pending);
        finalize(result, pending.seal())
    }

    fn verify_roots(&self, p: &Progress, wait: bool) -> Result<bool> {
        let mut waited = false;
        if let Some(destination) = &self.copy_destination {
            destination.verify_local()?;
            destination.verify_drive(p)?;
        }
        let local_roots = roots::probe::local(&self.job, self.at, p)?;
        for (state, pair) in self.pairs.iter().zip(&self.job.pairs) {
            for (i, phrase) in [&pair.left, &pair.right].into_iter().enumerate() {
                // A peer has no external lock wait. Probe it under the local
                // lock, once, including canonical path and volume identity.
                if wait && state.server(i).is_some_and(|s| s.peer.is_some()) {
                    continue;
                }
                let (root, anchor) = match local_roots.get(phrase) {
                    Some(found) => found.clone(),
                    None => roots::Anchor::sync_endpoint(phrase, self.at, p)?,
                };
                ensure!(
                    root == state.roots[i] && state.anchors[i].same(&anchor),
                    "比较后目录或挂载卷已改变，请重新比较：{phrase}"
                );
            }
            for side in 0..2 {
                if let Some(remote) = state.server(side) {
                    if state.exists(side) && self.job.lock_directories && remote.peer.is_none() {
                        if wait {
                            waited |= remote.wait_root(p)?;
                        } else {
                            remote.check_root(p)?;
                        }
                    }
                } else if state.exists(side) && self.job.lock_directories {
                    preflight::check_ffs_lock(&state.roots[side])?;
                }
            }
            // Peer roots have no external lock wait. Verify their history
            // once under the local lock and again at the publication boundary.
            if let Some(db) = &state.foreign
                && (!wait || !peer_batch::pair_has_peer(state))
            {
                db.verify(p)?;
            }
            if state.tracked {
                let (file, reversed) = history::location(&self.data, &state.roots)?;
                ensure!(
                    file == state.file && reversed == state.reversed_history,
                    "另一方向的任务更新了同步历史，请重新比较"
                );
                let revision = if let Some(meta) = apply::metadata(&state.file)? {
                    Some(digest_file(&state.file, meta.len(), p)?)
                } else {
                    None
                };
                ensure!(
                    revision == state.revision,
                    "另一个任务更新了同步历史，请重新比较"
                );
            }
        }
        Ok(waited)
    }

    // Equal directories have no operation of their own. Recheck each
    // affected local ancestor once, including the side whose missing child
    // authorizes a deletion. Unrelated selections must remain independent.
    pub(super) fn verify_preview_parents<'a>(
        &self,
        paths: impl Iterator<Item = (&'a Row, usize)>,
        p: &Progress,
    ) -> Result<()> {
        let mut parents = std::collections::HashSet::new();
        for (row, side) in paths {
            p.check()?;
            if self.pairs[row.pair].server(side).is_some() {
                continue;
            }
            let mut record = |path: &'a Path| {
                for dir in path.ancestors().skip(1) {
                    if dir.as_os_str().is_empty() || !parents.insert((row.pair, side, dir)) {
                        break;
                    }
                }
            };
            record(row.path(side));
            if row.diff == Diff::Moved {
                record(row.path(1 - side));
            }
        }
        if parents.is_empty() {
            return Ok(());
        }
        let mut last_wait_epoch = p.wait_epoch();
        let mut last_failed = p.decisions.failure_count.load(Acquire);
        let mut last_retries = p.retries.load(Acquire);
        let mut cache =
            CheckedParents::new(last_wait_epoch).with_progress_baseline(last_failed, last_retries);
        for row in &self.rows {
            p.check()?;
            if !row.is_dir() {
                continue;
            }
            let state = &self.pairs[row.pair];
            for side in 0..2 {
                if row.sides[side]
                    .as_ref()
                    .is_some_and(|s| s.extra().preview_id.is_some())
                    && parents.contains(&(row.pair, side, row.path(side)))
                {
                    cache.refresh_if_stale(
                        p,
                        &mut last_wait_epoch,
                        &mut last_failed,
                        &mut last_retries,
                    );
                    if !row.follows_links() && cache.is_fresh(p) {
                        cache.record(&state.roots[side], row.path(side), false);
                    }
                    Self::validate_side_with_parents(row, state, side, p, false, Some(&cache))?;
                    if !row.follows_links()
                        && row.sides[side].as_ref().is_some_and(|s| s.dir)
                        && cache.is_fresh(p)
                    {
                        cache.mark_existing(&state.roots[side], row.path(side));
                    }
                }
            }
        }
        Ok(())
    }

    fn apply_locked<'a>(
        &'a self,
        p: &Progress,
        completed: Option<&mut std::collections::HashSet<(usize, &'a Path)>>,
        pending: &mut permissions::Directories,
    ) -> Result<Totals> {
        // Re-verify under `local_lock` without blocking so any change during
        // earlier waits is caught immediately.
        self.verify_roots(p, false)?;
        let mut actions: Vec<_> = self.rows.iter().filter(|r| r.active()).collect();
        p.check()?;
        for r in &actions {
            let state = &self.pairs[r.pair];
            ensure!(
                state.exists(0) && state.exists(1) || !r.action.deletes(),
                "另一侧根目录不存在，不能据此删除文件"
            );
        }
        // Collect and deterministically sort every remote root that needs a
        // writer lease (actions, portable history, and retention cleanup) so
        // concurrent jobs acquire remote leases in the same canonical order.
        let shared = preflight::shared_roots(self);
        let mut remote_locks = Vec::new();
        let mut export_server = None;
        let mut locked = std::collections::HashSet::new();
        let mut pending_remote: std::collections::BTreeMap<String, std::sync::Arc<remote::Remote>> =
            std::collections::BTreeMap::new();
        for r in &actions {
            let state = &self.pairs[r.pair];
            let t = r.action.target().unwrap();
            if let Some(server) = &state.anchors[t].server {
                if !r.is_dir() && r.sides[t].is_some() && !r.moves_only() {
                    server.check_rule(self.target_protection(r.pair, t))?;
                }
                if self.copy_destination.is_some() {
                    if let Some(previous) = export_server {
                        ensure!(std::sync::Arc::ptr_eq(previous, server), "复制目标不一致");
                        continue;
                    }
                    export_server = Some(server);
                }
                if locked.insert((r.pair, t)) {
                    ensure!(
                        self.copy_destination.is_some()
                            || !shared.contains(state.roots[t].as_path()),
                        "不能写入多组共用的远程来源"
                    );
                    if state.exists(t) {
                        pending_remote.insert(server.address.uri(), server.clone());
                    }
                }
            }
        }
        if self.job.portable_history {
            for (i, state) in self.pairs.iter().enumerate() {
                if state.foreign.is_some()
                    && state.tracked
                    && (self.wants_root(i) || !self.limited && state.exists(0) && state.exists(1))
                {
                    for side in 0..2 {
                        if state.exists(side)
                            && !locked.contains(&(i, side))
                            && let Some(server) = &state.anchors[side].server
                        {
                            pending_remote.insert(server.address.uri(), server.clone());
                            locked.insert((i, side));
                        }
                    }
                }
            }
        }
        for (i, state) in self.pairs.iter().enumerate() {
            if !state.exists(0) || !state.exists(1) {
                continue;
            }
            let rule = self.job.protection_for(i);
            if !rule.folder.is_empty() || !self.trim_versions(i) {
                continue;
            }
            for side in 0..2 {
                if let Some(server) = &state.anchors[side].server
                    && !locked.contains(&(i, side))
                    && !server.address.shortcuts
                    && server.retention_index(&self.data)?.try_exists()?
                    && !shared.contains(state.roots[side].as_path())
                {
                    pending_remote.insert(server.address.uri(), server.clone());
                    locked.insert((i, side));
                }
            }
        }
        if !self.job.lock_directories {
            // When directory locking is disabled, also mark read-only remote
            // endpoints unlocked so `check_root` on retries ignores foreign locks.
            for state in &self.pairs {
                for anchor in &state.anchors {
                    if let Some(server) = &anchor.server {
                        pending_remote
                            .entry(server.address.uri())
                            .or_insert_with(|| server.clone());
                    }
                }
            }
        }
        for server in pending_remote.into_values() {
            if self.job.lock_directories {
                remote_locks.push(remote::Lease::hold(server, p)?);
            } else {
                remote_locks.push(remote::Lease::unlocked(server, p));
            }
        }
        self.check_link_writes(&actions, p)?;
        let created_new_targets = self.new_targets().next().is_some();
        if self.job.filters.cache_tag && created_new_targets {
            self.recheck_ignores(p)?;
        }
        let mut parents = remote::CreatedParents::default();
        let skipped = self.create_roots(p, pending, &mut remote_locks, &mut parents)?;
        if !skipped.is_empty() {
            actions.retain(|r| !skipped.contains(&r.pair));
        }
        let writers = preflight::acquire(self, &actions, &shared, &skipped, p)?;
        if self.job.portable_history {
            for (i, state) in self.pairs.iter().enumerate() {
                if !skipped.contains(&i)
                    && let Some(db) = &state.foreign
                {
                    db.verify(p)?;
                }
            }
        }
        // Check the entire selection before the first write. Create directories
        // from the top down and remove empty directories from the bottom up.
        let mut workers = Workers::new(self.job.background_priority);
        // A failed preflight must prevent publication in every pair.
        // Interactive checks retain parent-before-child ordering per pair.
        let groups: Vec<_> = actions.chunk_by(|a, b| a.pair == b.pair).collect();
        let combine_names = groups.len() == 1 && peer_batch::combine_names(self, &actions);
        let names_checked = AtomicBool::new(false);
        parallel::run(
            &self.job,
            &self.pairs,
            &mut workers,
            &groups,
            |_, group| (group[0].pair, self.policy(group[0].pair)),
            |_, wave| {
                wave.par_iter().try_for_each(|group| {
                    // A followed link needs additional route checks.
                    // Keep the rest of a large peer tree on the batched preflight.
                    let mut special = Vec::new();
                    let mut group = *group;
                    let mut peer_fallback = Vec::new();
                    if peer_batch::pair_has_peer(&self.pairs[group[0].pair]) {
                        let mut ordinary = Vec::new();
                        if group.iter().any(|r| r.follows_links()) {
                            (special, ordinary) =
                                group.iter().copied().partition(|r| r.follows_links());
                        }
                        let batch = if special.is_empty() { group } else { &ordinary };
                        let names = combine_names && special.is_empty();
                        if let Some(mismatched) = peer_batch::peer_preflight(self, batch, p, names)?
                        {
                            names_checked.store(names && mismatched.is_empty(), Relaxed);
                            if special.is_empty() && mismatched.is_empty() {
                                return Ok(());
                            }
                            peer_fallback.extend(mismatched.into_iter().map(|i| batch[i]));
                            peer_fallback.extend(special.iter().copied());
                            group = &peer_fallback;
                        }
                    }
                    let state = &self.pairs[group[0].pair];
                    let check_one =
                        |idx: usize,
                         r: &Row,
                         parents: &CheckedParents,
                         listed: &[Vec<bool>; 2],
                         window_listed_fresh: Option<&ListedFreshness>| {
                            let t = r.action.target().unwrap();
                            let side = if r.action.deletes() || r.moves_only() {
                                t
                            } else {
                                1 - t
                            };
                            let _file = p.track_with(|| {
                                FileTask::Check(r.physical(&self.pairs[r.pair], side, true))
                            });
                            self.file_step(r, p, |retry| {
                                let mut first = !retry;
                                retry::run(&self.job, p, || {
                                    let is_first = first;
                                    first = false;
                                    let cache =
                                        (is_first && parents.is_fresh(p)).then_some(parents);
                                    let listed_gate =
                                        window_listed_fresh.filter(|f| is_first && f.is_fresh(p));
                                    let row_listed = if listed_gate.is_some() {
                                        listed
                                            .each_ref()
                                            .map(|s| s.get(idx).copied().unwrap_or(false))
                                    } else {
                                        [false; 2]
                                    };
                                    self.validate_with_parents(
                                        r,
                                        p,
                                        true,
                                        cache,
                                        row_listed,
                                        listed_gate,
                                    )
                                })
                            })
                            .map(|_| ())
                        };
                    if !self.job.continue_on_error && !p.can_prompt() {
                        for window in group.chunks(SLICE_WINDOW) {
                            let (listed, listed_fresh) = preflight_listed_window(state, window, p)?;
                            let parents = CheckedParents::prepare_rows(&self.pairs, window, p)?;
                            let window_listed_fresh =
                                listed_fresh.as_ref().filter(|f| f.is_fresh(p));
                            window.par_iter().enumerate().try_for_each(|(i, r)| {
                                check_one(i, r, &parents, &listed, window_listed_fresh)
                            })?;
                        }
                        return Ok(());
                    }
                    let (dirs, non_dirs): (Vec<&Row>, Vec<&Row>) = group
                        .iter()
                        .copied()
                        .partition(|r| r.is_dir() && !r.action.deletes() && !r.moves_only());
                    let empty_listed = [Vec::new(), Vec::new()];
                    for window in dirs.chunks(SLICE_WINDOW) {
                        let parents = CheckedParents::prepare_rows(&self.pairs, window, p)?;
                        for &r in window {
                            check_one(0, r, &parents, &empty_listed, None)?;
                        }
                    }
                    for window in non_dirs.chunks(SLICE_WINDOW) {
                        let (listed, listed_fresh) = preflight_listed_window(state, window, p)?;
                        let parents = CheckedParents::prepare_rows(&self.pairs, window, p)?;
                        let window_listed_fresh = listed_fresh.as_ref().filter(|f| f.is_fresh(p));
                        window.par_iter().enumerate().try_for_each(|(i, r)| {
                            check_one(i, r, &parents, &listed, window_listed_fresh)
                        })?;
                    }
                    Ok(())
                })
            },
        )?;
        actions.sort_by_cached_key(|r| {
            if r.is_dir() && r.moves_only() {
                (3u8, usize::MAX - r.rel.components().count(), 0usize, None)
            } else if r.action.deletes() {
                let t = r.action.target().unwrap();
                let group = (r.pair << 2) | (t << 1) | usize::from(r.is_dir());
                let parent = r.path(t).parent().map(Path::as_os_str);
                (
                    2u8,
                    usize::MAX - r.path(t).components().count(),
                    group,
                    parent,
                )
            } else if !r.is_dir() {
                // Adjacent file names can have radically different sizes.
                // Collect local small files without fragmenting the I/O pool.
                (
                    1u8,
                    r.pair,
                    (self.transfer_policy(r).workers << 1) | usize::from(!self.can_batch(r)),
                    None,
                )
            } else if self.copy_destination.is_some() {
                (
                    0u8,
                    0,
                    r.path(r.action.target().unwrap()).components().count(),
                    None,
                )
            } else {
                // Keep parents ahead of descendants. At a given depth,
                // group independent peer creations by destination so a
                // two-way sync can batch both uploads and downloads.
                let depth = r.rel.components().count();
                let order = if peer_batch::pair_has_peer(&self.pairs[r.pair]) {
                    depth * 2 + r.action.target().unwrap()
                } else {
                    depth
                };
                (0u8, r.pair, order, None)
            }
        });
        let remaining;
        let visible = if p.decisions.failed.load(Relaxed) {
            remaining = actions
                .iter()
                .copied()
                .filter(|r| !self.skipped_copy(p, r))
                .collect::<Vec<_>>();
            remaining.as_slice()
        } else {
            &actions
        };
        retry::run(&self.job, p, || {
            if names_checked.load(Relaxed) && !p.decisions.failed.load(Relaxed) {
                names::check_local_spelling(self, visible, p)
            } else {
                names::check_spelling(self, visible, p, Some(&mut workers))
            }
        })?;
        // Root creation, writer locks and interactive retries can all wait.
        // Never authorize file operations with a scan made before that wait.
        // With no file operations there are no paths to authorize. Root
        // markers still protect directory creation and shared history writes.
        if (!visible.is_empty() || self.job.filters.cache_tag)
            && let Some(fresh) = self.recheck_ignores(p)?
        {
            for action in visible {
                fresh.check_visible(action)?;
            }
        }
        self.verify_preview_parents(visible.iter().flat_map(|&row| [(row, 0), (row, 1)]), p)?;
        let archives = Archives::prepare(self, visible, &skipped, &mut parents, p)?;
        // Vault creation can skip replacements after the first preflight.
        // Keep their operations for history but reserve space only for work
        // which can still run.
        let ready;
        let writes = if p.decisions.failed.load(Relaxed) {
            ready = visible
                .iter()
                .copied()
                .filter(|r| !self.skipped_copy(p, r) && r.independent_copy())
                .collect::<Vec<_>>();
            ready.as_slice()
        } else {
            visible
        };
        preflight::check_space(self, writes, &archives)?;
        let commit = Commit::prepare(self, writes, &archives, pending, &writers)?;
        let operations: Vec<_> = actions
            .into_iter()
            .map(|row| Operation {
                row,
                completed: Default::default(),
                partial: AtomicBool::new(false),
            })
            .collect();
        writers.verify()?;
        for lock in &remote_locks {
            lock.verify()?;
        }
        // Locks and interactive retries can leave a long gap after preflight.
        // Read-only sources are not protected by the destination writer lock.
        self.verify_operation_roots(&operations, &writers, p, false)?;
        p.set_phase(Phase::Transferring);
        let outcome = self
            .execute(&operations, &commit, p, &mut workers)
            .and_then(|totals| {
                writers.verify()?;
                for lock in &remote_locks {
                    lock.verify()?;
                }
                Ok(totals)
            });
        p.set_phase(Phase::Saving);
        let outcome_flush_failed = outcome.as_ref().is_err_and(FlushFailure::matches);
        let failed_flush = commit.failed() || outcome_flush_failed;
        let flushed = if outcome_flush_failed {
            Ok(())
        } else if failed_flush {
            Err(anyhow::Error::new(FlushFailure::new()))
        } else {
            commit.flush(self, &operations).and_then(|()| {
                peer_batch::peer_flush_volumes(self, &operations).map_err(FlushFailure::wrap)
            })
        };
        #[cfg(target_os = "linux")]
        drop(commit);
        if let Some(completed) = completed {
            completed.extend(
                operations
                    .iter()
                    .filter(|op| op.completed.get().is_some())
                    .map(|op| (op.row.pair, op.row.rel.as_path())),
            );
        }
        let history = if outcome_flush_failed {
            // The transfer error already explains why history is unsafe.
            Ok(())
        } else {
            flushed.and_then(|()| self.save_history(&operations, outcome.is_ok(), &writers, p))
        };

        locked.retain(|&(pair, _)| {
            !skipped.contains(&pair) && self.job.protection_for(pair).folder.is_empty()
        });
        let committed = outcome.is_ok() && history.is_ok();
        let full_run = !self.limited && committed;
        let versions = archives
            .finish(committed, full_run, p, self, &mut workers, &writers, locked)
            .context("历史版本索引或清理未完成，请检查存档目录");
        let finalizers = finish_errors([history.err(), versions.err()].into_iter().flatten());
        finalize(outcome, finalizers)
    }

    fn save_history(
        &self,
        operations: &[Operation<'_>],
        success: bool,
        writers: &dir_lock::Writers,
        p: &Progress,
    ) -> Result<()> {
        if !self.job.tracks_history() {
            return Ok(());
        }

        let mut next = vec![history::Snapshot::default(); self.pairs.len()];
        let mut unchanged = vec![false; self.pairs.len()];
        // Temporarily excluded trees must keep their baseline, otherwise
        // turning the filter off could resurrect a deleted file.
        for (i, state) in self.pairs.iter().enumerate() {
            if !state.tracked
                || self.root_excluded(i)
                || (state.history.is_empty() && state.deferred.is_empty())
            {
                continue;
            }
            let first = self.rows.partition_point(|r| r.pair < i);
            let rows = &self.rows[first..self.rows.partition_point(|r| r.pair <= i)];
            // Exact equality includes IDs, both timestamps and comparison
            // strength. Never skip a pending portable write or a deferred row.
            if state.plain_history
                && success
                && !self.limited
                && rows.len() == state.history.len()
                && rows.iter().all(|r| {
                    !r.active()
                        && !r.omitted
                        && r.diff == Diff::Equal
                        && state.history.get(&r.rel).is_some_and(|old| {
                            r.sides.iter().zip(old).all(|(side, saved)| {
                                side.as_ref()
                                    .is_some_and(|now| history::same_stored_stamp(now, saved))
                            })
                        })
                })
            {
                unchanged[i] = true;
                continue;
            }
            let excluded = &self.excluded[self.excluded.partition_point(|e| e.pair < i)
                ..self.excluded.partition_point(|e| e.pair <= i)];
            let exact_hidden: std::collections::HashSet<String> = excluded
                .iter()
                .filter(|e| e.descended)
                .map(|e| names::key(&e.path))
                .collect();
            let hidden: std::collections::HashSet<String> = excluded
                .iter()
                .filter(|e| !e.descended)
                .map(|e| names::key(&e.path))
                .chain(
                    rows.iter()
                        .filter(|r| r.locked())
                        .map(|r| names::key(&r.rel)),
                )
                .collect();
            // Skipped directories are appended in pair order by compare_at.
            let skipped = &self.skipped_dirs[self.skipped_dirs.partition_point(|d| d.pair < i)
                ..self.skipped_dirs.partition_point(|d| d.pair <= i)];
            let hidden_parents: std::collections::HashSet<String> = excluded
                .iter()
                .flat_map(|e| e.path.ancestors().skip(1))
                .filter(|path| !path.as_os_str().is_empty())
                .map(names::key)
                .chain(skipped.iter().map(|d| names::key(&d.path)))
                .collect();
            if !unchanged[i] {
                next[i].synced.reserve(state.history.len().max(rows.len()));
            }
            if !hidden.is_empty() || !exact_hidden.is_empty() || !hidden_parents.is_empty() {
                let next = &mut next[i];
                for (source, dest) in [
                    (&state.history, &mut next.synced),
                    (&state.deferred, &mut next.deferred),
                ] {
                    for (name, old) in source {
                        let key = names::key(name);
                        if exact_hidden.contains(&key)
                            || Path::new(&key)
                                .ancestors()
                                .any(|path| hidden.contains(path.to_str().unwrap()))
                            || (old[0].dir && old[1].dir && hidden_parents.contains(&key))
                        {
                            dest.insert(name.clone(), old.clone());
                        }
                    }
                }
                // A Docker exception can expose a file below a hidden parent,
                // and an unaffected directory above an excluded descendant stays
                // visible in `self.rows`. Give visible rows the normal history
                // handling below, including retiring deleted files and moving
                // deferred entries to synced.
                if !next.synced.is_empty() || !next.deferred.is_empty() {
                    for row in rows {
                        next.synced.remove(row.old_name());
                        next.deferred.remove(row.old_name());
                    }
                }
            }
        }
        for r in &self.rows {
            if unchanged[r.pair] || r.active() || !self.pairs[r.pair].tracked {
                continue;
            }
            if r.diff == Diff::Equal && !r.omitted {
                next[r.pair]
                    .synced
                    .insert(r.rel.clone(), r.sides.clone().map(Option::unwrap));
            } else if !success
                || r.action == Action::Conflict
                || self.limited
                || r.omitted
                || r.diff != Diff::Moved
                || r.old_name() == r.path(0)
                || r.old_name() == r.path(1)
            {
                // An unresolved dual rename needs its missing original even
                // when other work succeeded. Without it, the next scan turns
                // the conflict into two independent file creations.
                next[r.pair].preserve(r, &self.pairs[r.pair]);
            }
        }
        let mut missing_dirs: std::collections::HashSet<_> = self
            .skipped_dirs
            .iter()
            .filter_map(|d| Some((d.pair, d.missing?, d.path.as_path())))
            .collect();
        let mut implicit = vec![HashMap::new(); self.pairs.len()];
        let mut touched = vec![false; self.pairs.len()];
        for op in operations {
            let pair = &self.pairs[op.pair];
            if !pair.tracked {
                continue;
            }
            let Some(published) = op.completed.get() else {
                // A skipped non-empty directory or a cancelled/failed action
                // must not lose its old baseline, even if its peers finished.
                let snapshot = &mut next[op.pair];
                snapshot.preserve(op, pair);
                if snapshot.deferred.contains_key(op.old_name()) {
                    snapshot.failed_updates.insert(names::key(op.old_name()));
                }
                continue;
            };
            touched[op.pair] = true;
            if op.action.deletes() {
                continue;
            }
            let t = op.action.target().unwrap();
            let source = op.sides[1 - t].as_ref().unwrap();
            let mut both = if op.moves_only() {
                op.sides.clone().map(Option::unwrap)
            } else {
                [source.clone(), source.clone()]
            };
            if let Some(output) = published {
                both[t].modified = output.modified;
                if let Some((sec, nsec)) = output.raw_mtime {
                    both[t].set_wire_mtime(sec, nsec);
                } else if let Some(extra) = both[t].extra.as_mut() {
                    extra.raw_mtime = None;
                }
                both[t].file_id = output.file_id;
                both[t].seconds_only = both[t].document.is_none()
                    && pair
                        .server(t)
                        .is_some_and(|s| s.peer.as_ref().is_none_or(|p| p.coarse_mtime()));
            }
            if !missing_dirs.is_empty() {
                let dest = if op.diff == Diff::Moved {
                    op.path(1 - t)
                } else {
                    op.path(t)
                };
                for dir in dest.ancestors().skip(1) {
                    if missing_dirs.remove(&(op.pair, t, dir)) {
                        implicit[op.pair].insert(names::key(dir), dir);
                    }
                }
            }
            next[op.pair].synced.insert(op.path(1 - t).to_owned(), both);
        }
        // A successful directory unlink removes the logical tree in one
        // operation, including any hidden entries in its old baseline.
        let mut unlinked = std::collections::HashSet::new();
        let mut renamed_dirs: Vec<HashMap<String, std::ffi::OsString>> =
            vec![HashMap::new(); self.pairs.len()];
        for op in operations {
            if op.completed.get().is_none() {
                continue;
            }
            if op.action.deletes() && op.is_dir() && op.follows_leaf(op.action.target().unwrap()) {
                unlinked.insert((op.pair, names::key(op.old_name())));
            } else if op.diff == Diff::Rename
                && op.is_dir()
                && !op.action.deletes()
                && let Some(t) = op.action.target()
                && let Some(leaf) = op.path(1 - t).file_name()
            {
                renamed_dirs[op.pair].insert(names::key(&op.rel), leaf.to_owned());
            }
        }
        let mut errors = Vec::new();
        for (i, (pair, mut snapshot)) in self.pairs.iter().zip(next).enumerate() {
            if unchanged[i]
                || !pair.tracked
                || self.root_excluded(i)
                || ((self.limited || !success) && !touched[i])
                || ((!pair.exists(0) || !pair.exists(1)) && !self.wants_root(i))
            {
                continue;
            }
            if !implicit[i].is_empty() {
                // Retire a preserved spelling before recording a newly created
                // directory. A failed or omitted child alone cannot add a parent.
                snapshot.synced.retain(|name, old| {
                    !old[0].dir || !implicit[i].contains_key(&names::key(name))
                });
                for &dir in implicit[i].values() {
                    // FFS directory baselines likewise record only presence.
                    snapshot.synced.insert(
                        dir.to_owned(),
                        std::array::from_fn(|_| {
                            Stamp::local(true, 0, SystemTime::UNIX_EPOCH, None)
                        }),
                    );
                }
            }
            if !unlinked.is_empty() {
                let has_unlinked = |name: &Path| {
                    let folded = names::key(name);
                    let mut slice = folded.as_str();
                    loop {
                        if unlinked.contains(&(i, slice.to_owned())) {
                            return true;
                        }
                        let Some((parent, _)) = slice.rsplit_once(std::path::MAIN_SEPARATOR) else {
                            return false;
                        };
                        slice = parent;
                    }
                };
                for table in [&mut snapshot.synced, &mut snapshot.deferred] {
                    table.retain(|name, _| !has_unlinked(name));
                }
            }
            if !renamed_dirs[i].is_empty() {
                rewrite_history(&mut snapshot.synced, &renamed_dirs[i]);
                rewrite_history(&mut snapshot.deferred, &renamed_dirs[i]);
            }
            normalize_history_parents(
                &mut snapshot.synced,
                &mut snapshot.deferred,
                &pair.history,
                &renamed_dirs[i],
            );
            if !pair.failed_updates.is_empty() || !snapshot.failed_updates.is_empty() {
                snapshot.failed_updates = snapshot
                    .deferred
                    .keys()
                    .map(|path| names::key(path))
                    .filter(|key| {
                        pair.failed_updates.contains(key) || snapshot.failed_updates.contains(key)
                    })
                    .collect();
            }
            if self.job.portable_history
                && let Some(db) = &pair.foreign
            {
                snapshot.shared = db.token;
                let unchanged = !db.pending
                    && db.token.is_some()
                    && snapshot.synced.len() == pair.history.len()
                    && snapshot.synced.iter().all(|(path, now)| {
                        pair.history
                            .get(path)
                            .is_some_and(|old| old == now || old[0].dir && now[0].dir)
                    });
                snapshot.shared_pending = !unchanged;
                if success && !unchanged {
                    match db.save(&snapshot.synced, self.job.compare_for(i), writers, p) {
                        Ok(token) => {
                            snapshot.shared = Some(token);
                            snapshot.shared_pending = false;
                        }
                        Err(e) => {
                            errors.push(e.context(format!("第 {} 组配对历史写入失败", i + 1)))
                        }
                    }
                }
            }
            snapshot.orient(pair.reversed_history);
            if let Err(error) = snapshot.save(&pair.file) {
                errors.push(error.context(format!("第 {} 组本机历史写入失败", i + 1)));
            }
        }
        finish_errors(errors)
    }
    fn verify_operation_roots(
        &self,
        operations: &[Operation<'_>],
        writers: &dir_lock::Writers,
        p: &Progress,
        before_delete: bool,
    ) -> Result<()> {
        if !before_delete && let Some(destination) = &self.copy_destination {
            destination.verify_local()?;
            destination.verify_drive(p)?;
        }
        let mut seen = std::collections::HashSet::new();
        for op in operations {
            if seen.insert(op.pair) {
                let state = &self.pairs[op.pair];
                for (side, root) in state.anchors.iter().enumerate() {
                    p.check()?;
                    root.verify_local()?;
                    root.verify_drive(p)?;
                    if root.server.is_none() && self.job.lock_directories {
                        writers.verify_root(&state.roots[side])?;
                    }
                    // FTP MLST can return 550 for an inaccessible root as
                    // well as a missing item. Require a fresh listing before
                    // accepting absence as evidence for mirror deletions.
                    if before_delete && let Some(server) = &root.server {
                        server.check_root(p)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn execute(
        &self,
        actions: &[Operation<'_>],
        commit: &Commit<'_>,
        p: &Progress,
        workers: &mut Workers,
    ) -> Result<Totals> {
        let archives = commit.archives;
        let writers = commit.writers;
        let mut totals = Totals::calculate(&self.rows);
        let (ordinary, renames) =
            actions.split_at(actions.partition_point(|r| !(r.is_dir() && r.moves_only())));
        let (copies, deletes) =
            ordinary.split_at(ordinary.partition_point(|r| !r.action.deletes()));
        let (dirs, files) = copies.split_at(copies.partition_point(|r| r.is_dir()));
        // Keep directory creation ordered inside a pair. In particular, two
        // paths can have an implicit common parent on a remote server.
        // Copy-to pairs all share one destination root, so run all directory
        // creations in depth order within a single sequential group.
        let groups: Vec<_> = if self.copy_destination.is_some() {
            (!dirs.is_empty()).then_some(dirs).into_iter().collect()
        } else {
            dirs.chunk_by(|a, b| a.pair == b.pair).collect()
        };
        parallel::run(
            &self.job,
            &self.pairs,
            workers,
            &groups,
            |_, group| (group[0].pair, self.policy(group[0].pair)),
            |_, wave| {
                wave.par_iter().try_for_each(|group| {
                    // Phase-scoped parent cache; automatically invalidated on any
                    // pause/prompt wait_epoch bump, failure, retry, or 500ms TTL.
                    let mut last_wait_epoch = p.wait_epoch();
                    let mut last_failed = p.decisions.failure_count.load(Acquire);
                    let mut last_retries = p.retries.load(Acquire);
                    let mut dir_parents = CheckedParents::new(last_wait_epoch)
                        .with_progress_baseline(last_failed, last_retries);
                    let peer = self.copy_destination.is_none()
                        && peer_batch::pair_has_peer(&self.pairs[group[0].pair]);
                    for run in
                        group.chunk_by(|a, b| !peer || a.action.target() == b.action.target())
                    {
                        if peer_batch::peer_batch_dirs(self, run, p)? {
                            continue;
                        }
                        let mut rem = run;
                        let mut allow_batch = true;
                        while !rem.is_empty() {
                            let window = &rem[..rem.len().min(1024)];
                            let mut checked_at = if allow_batch {
                                let ok = peer_batch::check_download_dirs(self, window, p)?;
                                if !ok {
                                    allow_batch = false;
                                }
                                ok.then(std::time::Instant::now)
                            } else {
                                None
                            };
                            let failed_before = p.decisions.failure_count.load(Acquire);
                            let wait_before = p.wait_epoch();
                            let mut advanced = 0usize;
                            for row in window {
                                if advanced > 0
                                    && allow_batch
                                    && checked_at.is_some_and(|at| at.elapsed() >= DELETE_RECHECK)
                                    && p.decisions.failure_count.load(Acquire) == failed_before
                                    && p.wait_epoch() == wait_before
                                {
                                    // Refresh the remaining window in 1 BatchValidate RTT instead
                                    // of degrading to O(N) sequential StatPath calls!
                                    break;
                                }
                                advanced += 1;
                                if row.completed.get().is_some() {
                                    continue;
                                }
                                p.check()?;
                                dir_parents.refresh_if_stale(
                                    p,
                                    &mut last_wait_epoch,
                                    &mut last_failed,
                                    &mut last_retries,
                                );
                                let t = row.action.target().unwrap();
                                let state = &self.pairs[row.pair];
                                if !row.follows_links() && dir_parents.is_fresh(p) {
                                    for side in 0..2 {
                                        if state.server(side).is_none() {
                                            dir_parents.record(
                                                &state.roots[side],
                                                row.path(side),
                                                false,
                                            );
                                        }
                                    }
                                }
                                let _file = p.track_with(|| self.file_task(row));
                                let created = self.file_step(row, p, |retry| {
                                    if retry {
                                        checked_at = None;
                                    }
                                    let mut first = !retry;
                                    retry::run(&self.job, p, || {
                                        let is_first = first;
                                        first = false;
                                        let cache = (is_first && dir_parents.is_fresh(p))
                                            .then_some(&dir_parents);
                                        let reuse_source = is_first
                                            && checked_at
                                                .is_some_and(|at| at.elapsed() < DELETE_RECHECK)
                                            && p.decisions.failure_count.load(Acquire)
                                                == failed_before
                                            && p.wait_epoch() == wait_before;
                                        if reuse_source {
                                            Self::validate_side_with_parents(
                                                row, state, t, p, false, cache,
                                            )?;
                                        } else {
                                            checked_at = None;
                                            self.validate_with_parents(
                                                row, p, false, cache, [false; 2], None,
                                            )?;
                                        }
                                        // copyToAlternateFolderFrom counts a selected directory
                                        // even when it already exists. Do not change its metadata.
                                        if self.copy_destination.is_some()
                                            && row.sides[t].as_ref().is_some_and(|s| s.dir)
                                        {
                                            return Ok(());
                                        }
                                        if let Some(remote) = state.server(t) {
                                            if let Err(error) = remote.check_writer() {
                                                p.lock_lost.store(true, Relaxed);
                                                return Err(error);
                                            }
                                            return remote.ensure_dir(row.path(t));
                                        }
                                        let (target, rel) = row.location(&state.roots[t], t, false);
                                        let ensure_cache =
                                            cache.filter(|c| !row.follows_links() && c.is_fresh(p));
                                        row.ensure_parents(
                                            self,
                                            commit.pending,
                                            target,
                                            rel,
                                            ensure_cache,
                                        )?;
                                        let path = target.join(rel);
                                        note_if_untrusted(commit, target, rel, &path, ensure_cache);
                                        let source = row.physical(state, 1 - t, false);
                                        permissions::directory(
                                            &source,
                                            &path,
                                            self.job.metadata,
                                            commit.pending,
                                        )
                                        .with_context(
                                            || format!("创建目录失败：{}", path.display()),
                                        )
                                    })
                                })?;
                                dir_parents.refresh_if_stale(
                                    p,
                                    &mut last_wait_epoch,
                                    &mut last_failed,
                                    &mut last_retries,
                                );
                                if created.is_some() {
                                    if !row.follows_links()
                                        && state.server(t).is_none()
                                        && dir_parents.is_fresh(p)
                                    {
                                        dir_parents.mark_existing(&state.roots[t], row.path(t));
                                    }
                                    row.finish(p, None);
                                }
                            }
                            rem = &rem[advanced..];
                        }
                    }
                    Ok(())
                })
            },
        )?;
        // Limit concurrent writes, particularly on network mounts. The
        // directory tree is established before transfers, deletions come last.
        parallel::run(
            &self.job,
            &self.pairs,
            workers,
            files,
            |_, row| (row.pair, self.transfer_policy(row)),
            |_, wave| {
                let groups: Vec<_> = wave.chunk_by(|a, b| a.pair == b.pair).collect();
                groups.into_par_iter().try_for_each(|group| -> Result<()> {
                    let transfer = |row: &Operation<'_>| {
                        let _file = p.track_with(|| self.file_task(row));
                        if row.moves_only() {
                            return self.transfer_move(row, commit, p);
                        }
                        let Err(error) = self.transfer_file(row, commit, p) else {
                            return Ok(());
                        };
                        self.publication_error(row, archives, writers, p, error)
                    };
                    if let Some(unhandled) = peer_batch::peer_batch_files(self, group, commit, p)? {
                        return unhandled
                            .par_iter()
                            .try_for_each(|&idx| transfer(&group[idx]));
                    }
                    let state = &self.pairs[group[0].pair];
                    if group.len() > 1
                        && state.policy.workers > 1
                        && state.policy.network_volume.contains(&true)
                        && (0..2).all(|side| {
                            state.server(side).is_none_or(|server| {
                                matches!(
                                    server.address.protocol,
                                    remote::Protocol::Ftp
                                        | remote::Protocol::Sftp
                                        | remote::Protocol::Drive
                                )
                            })
                        })
                        && group.iter().all(|op| op.independent_copy())
                    {
                        // Submit the largest assets early, interleaved with
                        // small files. Workers pull the next ready operation
                        // without waiting for a fixed partition to complete.
                        let size = |op: &Operation<'_>| {
                            op.sides[1 - op.action.target().unwrap()]
                                .as_ref()
                                .unwrap()
                                .size
                        };
                        const LARGE: u64 = 2 << 20;
                        let mut assets: Vec<_> =
                            group.iter().filter(|op| size(op) > LARGE).collect();
                        if !assets.is_empty() {
                            assets.sort_unstable_by_key(|op| size(op));
                            let mut small = group.iter().filter(|op| size(op) <= LARGE);
                            let mut asset_turn = false;
                            return std::iter::from_fn(|| {
                                asset_turn = !asset_turn;
                                if asset_turn {
                                    assets.pop().or_else(|| small.next())
                                } else {
                                    small.next().or_else(|| assets.pop())
                                }
                            })
                            .par_bridge()
                            .try_for_each(transfer);
                        }
                    }
                    #[cfg(target_os = "linux")]
                    let group = {
                        let eligible = group.partition_point(|r| self.can_batch(r));
                        if eligible >= BATCH_MIN
                            && self.batch_limit() >= BATCH_MIN
                            && (!(p.can_prompt() || self.job.continue_on_error)
                                || group[..eligible].iter().all(|r| r.independent_copy()))
                        {
                            for chunk in batches(self, &group[..eligible]) {
                                self.batch(chunk, commit, p)?;
                            }
                            &group[eligible..]
                        } else {
                            group
                        }
                    };
                    if group.is_empty() {
                        return Ok(());
                    }
                    let solo_large = group
                        .iter()
                        .filter(|r| {
                            !r.moves_only()
                                && r.action.target().is_some_and(|t| {
                                    r.sides[1 - t].as_ref().is_some_and(|s| {
                                        s.extra().link.is_none()
                                            && s.size >= transfer::PIPELINE_THRESHOLD
                                    })
                                })
                        })
                        .count()
                        <= 1;
                    let transfer_slice = |slice: &[Operation<'_>]| -> Result<()> {
                        for window in slice.chunks(SLICE_WINDOW) {
                            p.check()?;
                            let slice_parents = if !state.remote() && window.len() >= 2 {
                                Some(CheckedParents::prepare_existing_rows(
                                    &self.pairs,
                                    window,
                                    p,
                                )?)
                            } else {
                                None
                            };
                            window.par_iter().try_for_each(|row| {
                                let _file = p.track_with(|| self.file_task(row));
                                let fresh_parents =
                                    slice_parents.as_ref().filter(|c| c.is_fresh(p));
                                if row.moves_only() {
                                    return self.transfer_move_with_parents(
                                        row,
                                        commit,
                                        p,
                                        fresh_parents,
                                    );
                                }
                                let Err(error) = self.transfer_file_with_parents(
                                    row,
                                    commit,
                                    p,
                                    fresh_parents,
                                    solo_large,
                                ) else {
                                    return Ok(());
                                };
                                self.publication_error(row, archives, writers, p, error)
                            })?;
                        }
                        Ok(())
                    };
                    let hdd_shared = is_hdd_shared_policy(state, state.policy);
                    if hdd_shared
                        && group
                            .iter()
                            .filter(|r| {
                                self.can_hdd_batch(r) && (!p.can_prompt() || r.independent_copy())
                            })
                            .count()
                            >= HDD_BATCH_MIN
                    {
                        for run in group.chunk_by(|a, b| {
                            let ea =
                                self.can_hdd_batch(a) && (!p.can_prompt() || a.independent_copy());
                            let eb =
                                self.can_hdd_batch(b) && (!p.can_prompt() || b.independent_copy());
                            ea == eb
                        }) {
                            let eligible = self.can_hdd_batch(&run[0])
                                && (!p.can_prompt() || run[0].independent_copy());
                            if eligible && run.len() >= 2 {
                                self.hdd_batch(run, commit, p)?;
                            } else {
                                transfer_slice(run)?;
                            }
                        }
                        return Ok(());
                    }
                    transfer_slice(group)
                })
            },
        )?;
        // Never run mirror purges or parent renames on an incomplete copy.
        // Returning an error here still records every committed operation.
        if p.decisions.failed.load(Relaxed) {
            let errors = p.file_errors.lock_ok();
            if !errors.is_empty() {
                let details = errors
                    .iter()
                    .take(8)
                    .map(|((pair, path), why)| {
                        format!("第 {} 组  {}  {why}", pair + 1, path.display())
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                bail!(
                    "{} 项出错，已提交 {} 项，后续删除和目录更名已停止。\n{details}",
                    errors.len(),
                    p.done.load(Relaxed)
                );
            }
        }
        if !deletes.is_empty() {
            commit.flush(self, copies)?;
            peer_batch::peer_flush_volumes(self, copies).map_err(FlushFailure::wrap)?;
        }
        self.verify_operation_roots(deletes, writers, p, true)?;
        let mut created_parents = std::collections::HashSet::new();
        if deletes.iter().any(|op| op.is_dir()) {
            for op in dirs.iter().chain(files.iter()) {
                if op.completed.get().is_none() || op.action.deletes() {
                    continue;
                }
                if let Some(t) = op.action.target() {
                    let dest = if op.diff == Diff::Moved {
                        op.path(1 - t)
                    } else {
                        op.path(t)
                    };
                    for anc in dest.ancestors().skip(1) {
                        if anc.as_os_str().is_empty() {
                            break;
                        }
                        created_parents.insert((op.pair, t, names::key(anc)));
                    }
                }
            }
        }
        let preserved = |row: &Row| {
            let t = row.action.target().unwrap();
            row.is_dir()
                && row.sides[1 - t].is_none()
                && created_parents.contains(&(row.pair, 1 - t, names::key(row.path(t))))
        };
        let mut rest = deletes;
        while let Some(first) = rest.first() {
            if preserved(first) {
                totals.count -= 1;
                totals.remove -= 1;
                rest = &rest[1..];
                continue;
            }
            let t = first.action.target().unwrap();
            let state = &self.pairs[first.pair];
            let count = peer_batch::delete_window(self, rest, archives, preserved);
            let mut checked = None;
            let mut local_count = 1;
            if count > 0 && state.server(t).is_some() {
                let done = peer_batch::peer_batch_deletes(
                    self,
                    &rest[..count],
                    archives,
                    writers,
                    &mut totals,
                    p,
                )?;
                rest = &rest[done..];
                if done == count {
                    continue;
                }
                // Retry only the failed operation, never the confirmed prefix.
            } else if count == 0 {
                let local_run = delete::run_len(self, rest, archives, preserved);
                if local_run >= delete::LOCAL_DELETE_MIN {
                    delete::delete_local_run(
                        self,
                        &rest[..local_run],
                        commit,
                        &mut totals,
                        p,
                        workers,
                    )?;
                    rest = &rest[local_run..];
                    continue;
                }
            } else if count > 1
                && peer_batch::check_missing_sources(state, 1 - t, &rest[..count], p)?
            {
                checked = Some(std::time::Instant::now());
                local_count = count;
            }
            for row in &rest[..local_count] {
                p.check()?;
                // Do not rely on a whole window after a pause, a slow trash
                // operation or an interactive decision. Refresh the remainder.
                if checked.is_some_and(|at| at.elapsed() >= DELETE_RECHECK) {
                    break;
                }
                let _file = p.track_with(|| self.file_task(row));
                match self.delete_one(row, commit, p, checked)? {
                    true => row.finish(p, None),
                    false => {
                        totals.count -= 1;
                        totals.remove -= 1;
                    }
                }
                rest = &rest[1..];
            }
        }
        // Seal path-based deferred read-only directories under folders about
        // to be case-renamed, while keeping root directories writable until
        // lock files and portable databases are closed.
        if !renames.is_empty() {
            let renamed_dirs: Vec<PathBuf> = renames
                .iter()
                .filter_map(|row| {
                    let t = row.action.target().unwrap();
                    let state = &self.pairs[row.pair];
                    if state.server(t).is_some() {
                        return None;
                    }
                    let (base, rel) = row.location(&state.roots[t], t, true);
                    Some(base.join(rel))
                })
                .collect();
            commit.pending.seal_under(&renamed_dirs)?;
        }
        // Descendants keep their original parents through every write and
        // removal. Rename directories last, from deepest to shallowest.
        let mut protected = std::collections::HashSet::new();
        let mut skipped = 0;
        for row in renames {
            let t = row.action.target().unwrap();
            let path = row.path(t);
            if protected.contains(&(row.pair, t, path)) {
                skipped += 1;
                continue;
            }
            let _file = p.track_with(|| self.file_task(row));
            self.transfer_move(row, commit, p)?;
            if row.completed.get().is_none() {
                skipped += 1;
                protected.extend(path.ancestors().skip(1).map(|dir| (row.pair, t, dir)));
            }
        }
        if skipped > 0 {
            let errors = p.file_errors.lock_ok();
            let detail = errors
                .values()
                .next()
                .map(String::as_str)
                .unwrap_or_default();
            bail!("已跳过 {skipped} 项目录更名（含上级目录）。{detail}");
        }
        p.check()?;
        Ok(totals)
    }

    fn publication_error(
        &self,
        row: &Operation<'_>,
        archives: &Archives,
        writers: &dir_lock::Writers,
        p: &Progress,
        error: anyhow::Error,
    ) -> Result<()> {
        // Do not replay a failed publication. Continue only if
        // both original paths are intact and guards still hold.
        if !(self.job.continue_on_error || p.can_prompt())
            || !row.independent_copy()
            || row.completed.get().is_some()
        {
            return Err(error);
        }
        p.check()?;
        let t = row.action.target().unwrap();
        if let Some(server) = self.pairs[row.pair].server(t)
            && let Err(e) = server.check_writer()
        {
            p.lock_lost.store(true, Relaxed);
            return Err(e);
        }
        if let Err(e) = writers.verify().and_then(|()| archives.verify()) {
            p.lock_lost.store(true, Relaxed);
            return Err(e);
        }
        if let Err(changed) = self.validate(row, p, true) {
            return Err(error).context(format!("无法确认提交后的文件状态：{changed:#}"));
        }
        self.retry_or_skip(p, row.pair, &row.rel, "提交或存档", error, false)?;
        Ok(())
    }

    fn recheck_delete_row(
        &self,
        row: &Row,
        commit: &Commit<'_>,
        p: &Progress,
        after_failure: bool,
    ) -> Result<()> {
        let t = row.action.target().unwrap();
        let state = &self.pairs[row.pair];
        p.check()?;
        commit.writers.verify()?;
        commit.archives.verify()?;
        // The normal cross-vault path also revalidates after backup.
        // Relist remote roots only on failure, never per archived item.
        for (side, anchor) in state.anchors.iter().enumerate() {
            if let Some(server) = &anchor.server {
                if after_failure {
                    server.check_root(p)?;
                }
            } else {
                anchor.verify_local()?;
                if self.job.lock_directories {
                    commit.writers.verify_root(&state.roots[side])?;
                }
            }
        }
        if let Some(server) = state.server(t) {
            server.check_writer()?;
        }
        self.validate(row, p, true)?;
        Ok(())
    }

    fn handle_delete_unlink_error(
        &self,
        row: &Row,
        commit: &Commit<'_>,
        p: &Progress,
        error: anyhow::Error,
        is_dir: bool,
    ) -> Result<bool> {
        if row.follows_links() || !(p.can_prompt() || self.job.continue_on_error) {
            return Err(error);
        }
        if let Err(changed) = self.recheck_delete_row(row, commit, p, true) {
            return Err(error).context(format!("无法确认删除后的文件状态：{changed:#}"));
        }
        let why = format!("{error:#}");
        let can_retry = is_dir;
        let decision = self.retry_or_skip(p, row.pair, &row.rel, "删除或存档", error, can_retry)?;
        if !decision {
            bail!(
                "已跳过 {}，后续删除和目录更名已停止：{why}",
                row.rel.display()
            );
        }
        // Re-verify all locks, anchors, and item state AFTER interactive user wait
        // before handing off to `delete_one(first = true)`.
        self.recheck_delete_row(row, commit, p, true)?;
        self.delete_one(row, commit, p, None)
    }

    fn delete_one(
        &self,
        row: &Row,
        commit: &Commit<'_>,
        p: &Progress,
        source_absence_checked: Option<std::time::Instant>,
    ) -> Result<bool> {
        let archives = commit.archives;
        let t = row.action.target().unwrap();
        let state = &self.pairs[row.pair];
        let stamp = row.entry_stamp(t);
        let rule = self.target_protection(row.pair, t);
        let external = !stamp.dir && archives.external(row);
        let target = row.physical(state, t, true);
        if source_absence_checked.is_some() {
            row.validate_side(state, t, p, true)?;
        } else {
            self.validate(row, p, true)?;
        }

        // Never replay a move to trash or an archive publication. For a
        // separate vault only the final unlink can be repeated.
        let plain =
            !row.follows_links() && (stamp.dir || external || rule.deletion == Deletion::Permanent);
        let digest = || {
            if state.server(t).is_some() {
                row.content_hash(state, t, p)
            } else {
                fingerprint(&target, p, row.policy(state).buffer)
            }
        };
        // Time and size alone cannot exclude a replacement during a retry
        // delay. Avoid an extra full read unless retries were requested.
        let extra = if plain
            && self.job.retry_count > 0
            && stamp.document.is_none()
            && !stamp.dir
            && stamp.extra().link.is_none()
            && stamp.hash.is_none()
        {
            let hash = retry::run(&self.job, p, digest)?;
            self.validate(row, p, true)?;
            Some(hash)
        } else {
            None
        };
        let replay = plain
            && (stamp.dir
                || stamp.extra().link.is_some()
                || stamp.hash.is_some()
                || extra.is_some());
        let recheck = |after_failure: bool| -> Result<()> {
            self.recheck_delete_row(row, commit, p, after_failure)?;
            if let Some(hash) = extra {
                ensure!(
                    digest()? == hash,
                    "待删除文件内容已改变：{}",
                    row.rel.display()
                );
            }
            Ok(())
        };
        let remove = || -> Result<bool> {
            if let Some(remote) = state.server(t) {
                if external {
                    remote.check_writer()?;
                    remote.remove_checked(row.path(t), stamp, p)?;
                } else {
                    return remote.delete(
                        row.path(t),
                        stamp,
                        rule,
                        self.at,
                        self.job.portable_history && state.tracked,
                        p,
                    );
                }
            } else {
                commit.note_if_untrusted_path(&target);
                if external {
                    stamp.unlink(&target)?;
                } else if stamp.dir {
                    let removed = match fs::remove_dir(&target) {
                        #[cfg(windows)]
                        Err(e) if e.kind() == ErrorKind::PermissionDenied => {
                            transfer::clear_readonly(&target);
                            fs::remove_dir(&target)
                        }
                        other => other,
                    };
                    match removed {
                        Ok(()) => (),
                        Err(e) if e.kind() == ErrorKind::DirectoryNotEmpty => return Ok(false),
                        Err(e) => {
                            return Err(e)
                                .with_context(|| format!("无法删除目录 {}", target.display()));
                        }
                    }
                } else {
                    archives.remove(self, row, p)?;
                }
            }
            Ok(true)
        };
        let mut first = true;
        let mut attempt = || {
            if external || !first {
                recheck(!first)?;
            } else {
                // A pause or a long local digest can exhaust the source
                // window even when this file started immediately.
                p.check()?;
                if source_absence_checked.is_some_and(|at| at.elapsed() >= DELETE_RECHECK) {
                    row.validate_side(state, 1 - t, p, true)?;
                }
            }
            first = false;
            remove()
        };
        let backup = if external {
            archives.backup(self, row, p)
        } else {
            Ok(())
        };
        let rollback = |external: bool, backup_ok: bool| {
            if external && backup_ok {
                let _ = archives.rollback_backup(self, row, p);
            }
        };
        let backup_ok = backup.is_ok();
        let can_retry = backup_ok && replay;
        let mut result = backup.and_then(|()| {
            if replay {
                retry::run(&self.job, p, &mut attempt)
            } else {
                attempt()
            }
        });
        loop {
            let error = match result {
                Ok(removed) => return Ok(removed),
                Err(error) => error,
            };
            if row.follows_links() || !(p.can_prompt() || self.job.continue_on_error) {
                rollback(external, backup_ok);
                return Err(error);
            }
            if let Err(changed) = recheck(true) {
                rollback(external, backup_ok);
                return Err(error).context(format!("无法确认删除后的文件状态：{changed:#}"));
            }
            let why = format!("{error:#}");
            let decision =
                match self.retry_or_skip(p, row.pair, &row.rel, "删除或存档", error, can_retry)
                {
                    Ok(d) => d,
                    Err(cancel) => {
                        rollback(external, backup_ok);
                        return Err(cancel);
                    }
                };
            if !decision {
                rollback(external, backup_ok);
                bail!(
                    "已跳过 {}，后续删除和目录更名已停止：{why}",
                    row.rel.display()
                );
            }
            result = retry::run(&self.job, p, &mut attempt);
        }
    }

    // A move has no archive side effects. Only retry it when both
    // originals still match the verified preview and neither destination
    // has appeared. A lost reply after a successful remote rename is
    // handled by publish_verified before reaching this recovery path.
    fn transfer_move(&self, row: &Operation<'_>, commit: &Commit<'_>, p: &Progress) -> Result<()> {
        self.transfer_move_with_parents(row, commit, p, None)
    }

    fn transfer_move_with_parents(
        &self,
        row: &Operation<'_>,
        commit: &Commit<'_>,
        p: &Progress,
        parents: Option<&CheckedParents>,
    ) -> Result<()> {
        let writers = commit.writers;
        let state = &self.pairs[row.pair];
        let target = row.action.target().unwrap();
        if !row.is_dir() && p.decisions.failed.load(Relaxed) {
            return Ok(());
        }
        let spelling = row.diff == Diff::Rename;
        let mut saved = row.entry_stamp(target).clone();
        let simple = !row.follows_links() && saved.document.is_none();
        // Directories have no content digest. Pin a local directory before
        // retrying its rename. FTP/SFTP cannot prove identity on reconnect.
        // On Windows, avoid holding an open directory handle across rename,
        // which causes MoveFileExW to fail with SHARING_VIOLATION/ACCESS_DENIED.
        #[cfg(not(windows))]
        let directory = if simple
            && saved.dir
            && state.server(target).is_none()
            && (self.job.retry_count > 0 || p.can_prompt())
        {
            Some(roots::Anchor::local(
                state.roots[target].join(row.path(target)),
            )?)
        } else {
            None
        };
        #[cfg(windows)]
        let directory = if simple
            && saved.dir
            && state.server(target).is_none()
            && (self.job.retry_count > 0 || p.can_prompt())
        {
            file_id::dir_at(&state.roots[target].join(row.path(target)))
        } else {
            None
        };
        // A spelling change need not have been compared by content.
        // Avoid downloading a remote file unless retries are requested.
        if spelling
            && !saved.dir
            && simple
            && self.job.retry_count > 0
            && saved.hash.is_none()
            && saved.extra().link.is_none()
        {
            saved.hash = Some(retry::run(&self.job, p, || {
                row.content_hash(state, target, p)
            })?);
        }
        let replay = simple
            && (directory.is_some() || saved.hash.is_some() || saved.extra().link.is_some())
            && (spelling
                || row
                    .sides
                    .iter()
                    .all(|s| s.as_ref().is_some_and(|v| v.hash.is_some())));
        let recheck = || -> Result<()> {
            p.check()?;
            ensure!(row.completed.get().is_none(), "移动已完成");
            writers.verify()?;
            for (side, anchor) in state.anchors.iter().enumerate() {
                anchor.verify_local()?;
                anchor.verify_drive(p)?;
                if let Some(server) = &anchor.server {
                    server.check_root(p)?;
                } else if self.job.lock_directories {
                    writers.verify_root(&state.roots[side])?;
                }
            }
            self.validate(row, p, true)?;
            #[cfg(not(windows))]
            if let Some(original) = &directory {
                original.verify_local()?;
            }
            #[cfg(windows)]
            if let Some(original) = directory {
                ensure!(
                    file_id::dir_at(&state.roots[target].join(row.path(target))) == Some(original),
                    "目录已被替换，请重新比较"
                );
            }
            if spelling {
                names::check_spelling(self, &[row.row], p, None)?;
                if row.entry_stamp(target).hash.is_none()
                    && let Some(hash) = saved.hash
                {
                    ensure!(
                        row.content_hash(state, target, p)? == hash,
                        "更名前文件内容已改变"
                    );
                    self.validate(row, p, false)?;
                }
            }
            if let Some(server) = state.server(target) {
                if !spelling {
                    server.confirm_absent(row.path(1 - target), p)?;
                }
                server.check_writer()?;
            }
            writers.verify()
        };
        let perform = |attempt_parents: Option<&CheckedParents>| -> Result<()> {
            p.check()?;
            if !row.is_dir() && p.decisions.failed.load(Relaxed) {
                return Ok(());
            }
            let fresh_parents = attempt_parents.filter(|c| c.is_fresh(p));
            let Some(remote) = state.server(target) else {
                if row.is_dir() {
                    self.validate_with_parents(row, p, false, fresh_parents, [false; 2], None)?;
                    let from = row.physical(state, target, true);
                    let to = from.with_file_name(row.path(1 - target).file_name().unwrap());
                    let dev_cache = fresh_parents.filter(|c| !row.follows_links() && c.is_fresh(p));
                    note_if_untrusted(
                        commit,
                        &state.roots[target],
                        row.path(target),
                        &from,
                        dev_cache,
                    );
                    note_if_untrusted(
                        commit,
                        &state.roots[target],
                        row.path(target),
                        &to,
                        dev_cache,
                    );
                    row.fix_name(&state.roots[target])?;
                    row.finish(p, None);
                    return Ok(());
                }
                return self.transfer_file_with_parents(row, commit, p, fresh_parents, false);
            };
            self.validate(row, p, false)?;
            remote.check_writer()?;
            let from = row.path(target);
            let other = row.path(1 - target);
            let dst = if spelling {
                from.with_file_name(other.file_name().unwrap())
            } else {
                remote.ensure_dir(other.parent().unwrap())?;
                other.to_owned()
            };
            remote.publish_verified_with_progress(
                from,
                &dst,
                &saved,
                || remote.check_writer(),
                p,
            )?;
            let published = remote
                .published_link_time(&dst, &saved)?
                .map(|modified| Published {
                    modified,
                    raw_mtime: None,
                    file_id: saved.file_id,
                });
            row.finish(p, published);
            Ok(())
        };
        let mut first = true;
        loop {
            let result = if replay {
                retry::run(&self.job, p, || {
                    let is_first = first;
                    if !is_first {
                        recheck()?;
                    }
                    first = false;
                    perform(is_first.then_some(parents).flatten())
                })
            } else {
                let is_first = first;
                first = false;
                perform(is_first.then_some(parents).flatten())
            };
            let Err(error) = result else { return Ok(()) };
            if !simple || !(self.job.continue_on_error || p.can_prompt()) {
                return Err(error);
            }
            if let Err(changed) = recheck() {
                return Err(error).context(format!("无法确认移动后的文件状态：{changed:#}"));
            }
            if !self.retry_or_skip(p, row.pair, &row.rel, row.label(row.action), error, replay)? {
                return Ok(());
            }
        }
    }

    #[cfg(any(target_os = "macos", test))]
    fn needs_per_file_flush_policy(&self, row: &Row, windows_mode: bool) -> bool {
        // On Windows, NTFS $LogFile journals MFT size + mtime + rename
        // independently of ValidDataLength lazy data writeback; never skip
        // FlushFileBuffers before MoveFileExW or a crash can leave zero-filled
        // files with matching (size, mtime) that Compare::Time would skip.
        if windows_mode {
            return true;
        }
        let Some(t) = row.action.target() else {
            return true;
        };
        let state = &self.pairs[row.pair];
        let is_network = state.policy.network_volume[t]
            || [state.policy.left, state.policy.right][t] == crate::storage::Medium::Network;
        let large = row.sides[1 - t]
            .as_ref()
            .is_none_or(|s| s.size > 4 * 1024 * 1024);
        row.sides[t].is_some()
            || self.job.verify
            || self.job.pairs[row.pair].local.io.per_file_flush
            || is_network
            || state.server(1 - t).is_some()
            || row.follows_links()
            || large
    }

    fn needs_per_file_flush(&self, row: &Row) -> bool {
        #[cfg(target_os = "macos")]
        {
            self.needs_per_file_flush_policy(row, false)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = row;
            true
        }
    }

    fn transfer_file(&self, row: &Operation<'_>, commit: &Commit<'_>, p: &Progress) -> Result<()> {
        self.transfer_file_with_parents(row, commit, p, None, false)
    }

    fn finish_local_move(
        &self,
        row: &Operation<'_>,
        commit: &Commit<'_>,
        p: &Progress,
        parents: Option<&CheckedParents>,
        wait_before: u64,
    ) -> Result<()> {
        self.finish_local_move_with_hook(row, commit, p, parents, wait_before, || {})
    }

    fn finish_local_move_with_hook(
        &self,
        row: &Operation<'_>,
        commit: &Commit<'_>,
        p: &Progress,
        parents: Option<&CheckedParents>,
        wait_before: u64,
        after_verify: impl FnOnce(),
    ) -> Result<()> {
        let t = row.action.target().unwrap();
        let state = &self.pairs[row.pair];
        let target = &state.roots[t];
        let from = row.physical(state, t, false);
        let to = target.join(row.path(1 - t));
        let mut verified_bytes = false;
        if self.job.verify
            && state.server(1 - t).is_none()
            && row.sides[t].as_ref().unwrap().extra().link.is_none()
        {
            transfer::verify_bytes(
                &mut crate::safety::open_read_nofollow(&from)?,
                &mut crate::safety::open_read_nofollow(&row.physical(state, 1 - t, false))?,
                p,
                self.policy(row.pair).buffer,
            )?;
            verified_bytes = true;
        }
        after_verify();
        p.check()?;
        if verified_bytes || p.wait_epoch() != wait_before {
            for side in 0..2 {
                if state.server(side).is_none() {
                    state.anchors[side].verify_local()?;
                }
            }
            self.validate(row, p, false)?;
            if row.diff == Diff::Rename {
                let (base, rel) = row.location(target, t, true);
                ensure!(
                    check_parents(base, rel, false)?,
                    "目标父目录已改变：{}",
                    base.join(rel).display()
                );
            } else if !row.follows_links() {
                ensure!(
                    check_parents(target, row.path(1 - t), false)?,
                    "目标父目录已改变：{}",
                    target.join(row.path(1 - t)).display()
                );
            }
        }
        let dev_cache = parents.filter(|c| !row.follows_links() && c.is_fresh(p));
        if row.diff == Diff::Rename {
            let renamed = row.physical(state, t, true);
            note_if_untrusted(commit, target, row.path(t), &renamed, dev_cache);
            row.fix_name(target)?;
        } else {
            note_if_untrusted(commit, target, row.path(t), &from, dev_cache);
            note_if_untrusted(commit, target, row.path(1 - t), &to, dev_cache);
            moves::rename(&from, &to)
                .with_context(|| format!("无法移动 {} 至 {}", from.display(), to.display()))?;
        }
        row.finish(p, None);
        Ok(())
    }

    fn transfer_file_with_parents(
        &self,
        row: &Operation<'_>,
        commit: &Commit<'_>,
        p: &Progress,
        parents: Option<&CheckedParents>,
        solo_large: bool,
    ) -> Result<()> {
        let archives = commit.archives;
        p.check()?;
        let t = row.action.target().unwrap();
        let state = &self.pairs[row.pair];
        if let Some(remote) = state.server(t) {
            debug_assert!(!row.moves_only());
            if let Some(saved) = remote.upload(self, row, archives, p)? {
                row.finish(
                    p,
                    Some(Published {
                        modified: saved.modified,
                        raw_mtime: saved.extra().raw_mtime,
                        file_id: saved.file_id,
                    }),
                );
            }
            return Ok(());
        }
        let target = &self.pairs[row.pair].roots[t];
        let mut target_parent_cached = false;
        let mut wait_after_parents = 0u64;
        if self
            .file_step(row, p, |retry| {
                let cache = parents.filter(|c| !retry && c.is_fresh(p));
                self.validate_with_parents(row, p, retry, cache, [false; 2], None)?;
                let (base, rel) = if row.diff == Diff::Moved {
                    (target.as_path(), row.path(1 - t))
                } else {
                    row.location(target, t, row.moves_only())
                };
                let ensure_cache = cache.filter(|c| !row.follows_links() && c.is_fresh(p));
                let cached_epoch = ensure_cache
                    .filter(|c| c.lookup(base, rel) == Some(true))
                    .map(|c| c.wait_epoch);
                target_parent_cached = !row.moves_only() && cached_epoch.is_some();
                let pre_wait = cached_epoch.unwrap_or_else(|| p.wait_epoch());
                row.ensure_parents(self, commit.pending, base, rel, ensure_cache)?;
                wait_after_parents = pre_wait;
                Ok(())
            })?
            .is_none()
        {
            return Ok(());
        }
        if row.moves_only() {
            return self.finish_local_move(row, commit, p, parents, wait_after_parents);
        }
        if let Some(link) = &row.sides[1 - t].as_ref().unwrap().extra().link {
            let dst = target.join(row.path(t));
            let source = row.physical(&self.pairs[row.pair], 1 - t, false);
            let Some(tmp) = self.file_step(row, p, |retry| {
                let mut first = !retry;
                retry::run(&self.job, p, || {
                    let cache = first
                        .then_some(parents)
                        .flatten()
                        .filter(|c| c.is_fresh(p) && target_parent_cached);
                    first = false;
                    self.validate_with_parents(row, p, false, cache, [false; 2], None)?;
                    let tmp = link.stage(&dst, row.sides[1 - t].as_ref().unwrap().modified)?;
                    permissions::link(&source, &tmp.path, self.job.metadata)?;
                    let cache = cache.filter(|c| c.is_fresh(p));
                    self.validate_with_parents(row, p, false, cache, [false; 2], None)?;
                    tmp.check(link)?;
                    Ok(tmp)
                })
            })?
            else {
                return Ok(());
            };
            let time = tmp.modified;
            let dev_cache = parents.filter(|c| !row.follows_links() && c.is_fresh(p));
            note_if_untrusted(commit, target, row.path(t), &dst, dev_cache);
            self.publish(row, archives, p, &dst, |replace| {
                tmp.publish(&dst, row.sides[t].as_ref().filter(|_| replace), p)
            })?;
            return row.finish_copy(
                target,
                p,
                Published {
                    modified: time,
                    raw_mtime: None,
                    file_id: None,
                },
            );
        }
        let flush = self.needs_per_file_flush(row);
        let failed_before = p.decisions.failure_count.load(Acquire);
        let retries_before = p.retries.load(Acquire);
        let mut prepared_retry = false;
        let Some(tmp) = self.file_step(row, p, |retry| {
            if retry {
                prepared_retry = true;
            }
            self.prepare_with_pipeline(
                row,
                flush,
                retry,
                4,
                solo_large,
                Some(commit),
                wait_after_parents,
                p,
                None,
            )
        })?
        else {
            return Ok(());
        };
        let published = tmp.published();
        let commit_cache = parents.filter(|c| {
            target_parent_cached
                && !prepared_retry
                && !row.follows_links()
                && row.sides[1 - t]
                    .as_ref()
                    .is_some_and(|s| s.size < 256 * 1024)
                && p.decisions.failure_count.load(Acquire) == failed_before
                && p.retries.load(Acquire) == retries_before
                && c.is_fresh(p)
        });
        self.commit_with_parents(row, tmp, archives, p, commit_cache)
            .with_context(|| {
                format!(
                    "{}   {}",
                    row.label(row.action),
                    target.join(row.path(t)).display()
                )
            })?;
        row.finish_copy(target, p, published).with_context(|| {
            format!(
                "{}   {}",
                row.label(row.action),
                target.join(row.path(t)).display()
            )
        })?;
        Ok(())
    }

    // The versioning device participates only in replacements. Keep new
    // files on the normal source/destination pool even with a slow vault.
    pub(super) fn transfer_policy(&self, row: &Row) -> Policy {
        let pair = &self.pairs[row.pair];
        let mut policy = row.policy(pair);
        if let Some(limit) = pair.archive_workers
            && !row.moves_only()
            && row
                .action
                .target()
                .is_some_and(|side| row.sides[side].is_some())
        {
            policy.workers = policy.workers.min(limit);
        }
        policy
    }

    pub(super) fn batch_limit(&self) -> usize {
        #[cfg(target_os = "linux")]
        if self.job.verify {
            // Two descriptors per copy, shared across pairs and capped at a
            // quarter of the process limit to reserve room for unrelated work.
            // SAFETY: sysconf only reads the process limit.
            let limit = unsafe { libc::sysconf(libc::_SC_OPEN_MAX) };
            let available = usize::try_from(limit).unwrap_or(0);
            let open = std::fs::read_dir("/proc/self/fd")
                .map(|entries| entries.count())
                .unwrap_or(available / 2);
            return verified_batch_limit(available, open, self.pairs.len());
        }
        BATCH_SIZE
    }

    pub(super) fn can_batch(&self, row: &Row) -> bool {
        let Some(t) = row.action.target() else {
            return false;
        };
        let policy = self.policy(row.pair);
        let limit = policy.batch_file_limit(t);
        cfg!(target_os = "linux")
            && !self.pairs[row.pair].remote()
            && !policy.network_volume.contains(&true)
            && limit > 0
            && (!self.job.verify || self.job.retry_count == 0)
            && (!self.job.continue_on_error || row.independent_copy())
            && !row.follows_links()
            && !row.moves_only()
            && !row.action.deletes()
            && !row.sides.iter().flatten().any(|m| m.extra().link.is_some())
            && !self.job.pairs[row.pair].local.io.per_file_flush
            && row.sides[1 - t].as_ref().unwrap().size <= limit
    }

    pub(super) fn can_hdd_batch(&self, row: &Row) -> bool {
        let Some(t) = row.action.target() else {
            return false;
        };
        let state = &self.pairs[row.pair];
        let policy = self.policy(row.pair);
        is_hdd_shared_policy(state, policy)
            && !self.job.verify
            && !self.job.metadata.permissions
            && !self.job.metadata.xattrs
            && !self.job.metadata.audit
            && !self.job.pairs[row.pair].local.io.per_file_flush
            && (!self.job.continue_on_error || row.independent_copy())
            && !row.follows_links()
            && !row.moves_only()
            && !row.action.deletes()
            && !row.sides.iter().flatten().any(|m| m.extra().link.is_some())
            && row.sides[1 - t].as_ref().unwrap().size <= HDD_BATCH_FILE_MAX
    }

    fn hdd_batch(&self, rows: &[Operation<'_>], commit: &Commit<'_>, p: &Progress) -> Result<()> {
        for wave in hdd_batches(rows) {
            p.check()?;
            self.hdd_batch_wave(wave, commit, p)?;
        }
        Ok(())
    }

    fn hdd_batch_wave(
        &self,
        wave: &[Operation<'_>],
        commit: &Commit<'_>,
        p: &Progress,
    ) -> Result<()> {
        enum HddItem {
            Buffered { bytes: Vec<u8>, meta: Metadata },
            Fallback,
            Skipped,
        }

        let archives = commit.archives;
        let writers = commit.writers;
        let stage_parents = CheckedParents::prepare_existing_rows(&self.pairs, wave, p)?;
        let fresh_stage_parents = || stage_parents.is_fresh(p).then_some(&stage_parents);

        // Phase 1: Sequential reads into bounded RAM (<= 64 MiB) to avoid
        // interleaving read/write seeks on a shared spindle.
        let verify_source = cfg!(unix);
        let mut items = Vec::with_capacity(wave.len());
        for row in wave {
            let _file = p.track_with(|| self.file_task(row));
            let t = row.action.target().unwrap();
            let stamp = row.sides[1 - t].as_ref().unwrap();
            let read = self.file_step(row, p, |retry| {
                let mut first = !retry;
                retry::run(&self.job, p, || {
                    let is_first = first;
                    first = false;
                    let cache = if is_first {
                        fresh_stage_parents()
                    } else {
                        None
                    };
                    self.validate_with_parents(row, p, !is_first, cache, [false; 2], None)?;
                    self.stage_source(row, p, |src| {
                        transfer::read_buffered_small(src, stamp, verify_source, p)
                    })
                })
            })?;
            items.push(match read {
                Some(Some((bytes, meta))) => HddItem::Buffered { bytes, meta },
                Some(None) => HddItem::Fallback,
                None => HddItem::Skipped,
            });
        }
        p.check()?;

        // Phase 2: Sequential writes & commits, dropping each payload right
        // after writing so peak RAM decreases progressively.
        let mut fallbacks: Vec<&Operation<'_>> = Vec::new();
        #[cfg(target_os = "linux")]
        let mut staged_wave: Vec<Option<Staged>> = Vec::with_capacity(wave.len());

        for (row, item) in wave.iter().zip(items) {
            let HddItem::Buffered { bytes, meta } = item else {
                if matches!(item, HddItem::Fallback) {
                    fallbacks.push(row);
                }
                #[cfg(target_os = "linux")]
                staged_wave.push(None);
                continue;
            };
            let _file = p.track_with(|| self.file_task(row));
            let t = row.action.target().unwrap();
            let state = &self.pairs[row.pair];
            let target = &state.roots[t];
            let dst = row.physical(state, t, false);
            let stamp = row.sides[1 - t].as_ref().unwrap();
            let policy = row.policy(state);
            let check_close_time = cfg!(any(target_os = "macos", windows))
                || policy.network_volume[t]
                || [policy.left, policy.right][t] == crate::storage::Medium::Network;
            #[cfg(not(target_os = "linux"))]
            let flush_item = self.needs_per_file_flush(row);
            #[cfg(not(target_os = "linux"))]
            let mut item_parent_cached = false;

            let staged = self.file_step(row, p, |interactive_retry| {
                let mut attempt = usize::from(interactive_retry);
                retry::run(&self.job, p, || {
                    let cur = attempt;
                    attempt += 1;
                    if cur == 0 {
                        let ensure_cache = fresh_stage_parents();
                        let cached_epoch = ensure_cache
                            .filter(|c| c.lookup(target, row.path(t)) == Some(true))
                            .map(|c| c.wait_epoch);
                        #[cfg(not(target_os = "linux"))]
                        {
                            item_parent_cached = cached_epoch.is_some();
                        }
                        let wait_before = cached_epoch.unwrap_or_else(|| p.wait_epoch());
                        row.ensure_parents(
                            self,
                            commit.pending,
                            target,
                            row.path(t),
                            ensure_cache,
                        )?;
                        p.check()?;
                        Self::recheck_stage_parents_if_waited(state, row, t, wait_before, p)?;
                        let mut tmp = transfer::stage(&dst)?;
                        #[cfg(target_os = "linux")]
                        let flush_attempt = false;
                        #[cfg(not(target_os = "linux"))]
                        let flush_attempt = flush_item;
                        let written_meta = transfer::write_buffered_small(
                            &bytes,
                            &meta,
                            &mut tmp,
                            stamp,
                            flush_attempt,
                            p,
                        )
                        .with_context(|| format!("暂存失败：{}", dst.display()))?;
                        let staged = (|| -> Result<Staged> {
                            #[cfg(target_os = "linux")]
                            {
                                use std::os::unix::fs::MetadataExt;
                                if !commit.has_volume(written_meta.dev()) {
                                    commit.note_untrusted_mount();
                                    tmp.as_file()
                                        .sync_all()
                                        .with_context(|| format!("暂存失败：{}", dst.display()))?;
                                }
                            }
                            Staged::capture_local_copy(
                                tmp,
                                written_meta,
                                stamp.modified,
                                check_close_time,
                            )
                        })();
                        if staged.is_err() && !bytes.is_empty() {
                            atomic_saturating_sub(&p.bytes, bytes.len() as u64);
                        }
                        staged
                    } else {
                        #[cfg(not(target_os = "linux"))]
                        {
                            item_parent_cached = false;
                        }
                        self.validate(row, p, true)?;
                        let wait_before = p.wait_epoch();
                        row.ensure_parents(self, commit.pending, target, row.path(t), None)?;
                        #[cfg(target_os = "linux")]
                        let retry_flush = false;
                        #[cfg(not(target_os = "linux"))]
                        let retry_flush = flush_item;
                        self.stage_local_once(row, retry_flush, false, Some(commit), wait_before, p)
                    }
                })
            })?;
            drop(bytes);
            drop(_file);

            #[cfg(target_os = "linux")]
            staged_wave.push(staged);

            #[cfg(not(target_os = "linux"))]
            if let Some(tmp) = staged {
                let published = tmp.published();
                let _commit = p.track_with(|| FileTask::Commit(dst.clone()));
                let commit_cache =
                    fresh_stage_parents().filter(|_| item_parent_cached && stamp.size < 256 * 1024);
                if let Err(error) = self.commit_with_parents(row, tmp, archives, p, commit_cache) {
                    self.publication_error(row, archives, writers, p, error)?;
                    continue;
                }
                row.finish_copy(target, p, published)
                    .with_context(|| format!("{}   {}", row.label(row.action), dst.display()))?;
            }
        }

        #[cfg(target_os = "linux")]
        {
            p.check()?;
            let mut synced_devs = std::collections::HashSet::new();
            for tmp in staged_wave.iter().flatten() {
                let dev = tmp.identity.0;
                if commit.has_volume(dev) && synced_devs.insert(dev) {
                    commit.sync_dev(dev)?;
                }
            }
            let commit_parents = CheckedParents::prepare_existing_rows(&self.pairs, wave, p)?;
            for (row, tmp) in wave.iter().zip(staged_wave) {
                let Some(tmp) = tmp else {
                    continue;
                };
                let published = tmp.published();
                let t = row.action.target().unwrap();
                let target = &self.pairs[row.pair].roots[t];
                let dst = row.physical(&self.pairs[row.pair], t, false);
                let _commit = p.track_with(|| FileTask::Commit(dst.clone()));
                if let Err(error) = self.commit_with_parents(
                    row,
                    tmp,
                    archives,
                    p,
                    commit_parents.is_fresh(p).then_some(&commit_parents),
                ) {
                    self.publication_error(row, archives, writers, p, error)?;
                    continue;
                }
                row.finish_copy(target, p, published)
                    .with_context(|| format!("{}   {}", row.label(row.action), dst.display()))?;
            }
        }

        for row in fallbacks {
            let _file = p.track_with(|| self.file_task(row));
            if let Err(error) = self.transfer_file_with_parents(row, commit, p, None, false) {
                self.publication_error(row, archives, writers, p, error)?;
            }
        }
        Ok(())
    }

    // Keep the old targets live until all staged data reaches the filesystem.
    // Only read-back batches retain open handles, with a separate size cap.
    #[cfg(target_os = "linux")]
    fn batch(&self, rows: &[Operation<'_>], commit: &Commit<'_>, p: &Progress) -> Result<()> {
        let archives = commit.archives;
        let writers = commit.writers;
        let staged = if self.job.verify {
            self.verified_batch(rows, commit, p)?
        } else {
            let stage_parents = CheckedParents::prepare_existing_rows(&self.pairs, rows, p)?;
            let staged: Result<Vec<_>> = rows
                .par_iter()
                .map(|row| {
                    let _file = p.track_with(|| self.file_task(row));
                    self.file_step(row, p, |retry| {
                        let t = row.action.target().unwrap();
                        let state = &self.pairs[row.pair];
                        let target = &state.roots[t];
                        let Some(stage_parents) =
                            (!retry && stage_parents.is_fresh(p)).then_some(&stage_parents)
                        else {
                            self.validate(row, p, retry)?;
                            let wait_before = p.wait_epoch();
                            row.ensure_parents(self, commit.pending, target, row.path(t), None)?;
                            return self.prepare(
                                row,
                                false,
                                false,
                                4,
                                Some(commit),
                                wait_before,
                                p,
                            );
                        };
                        let wait_before = if stage_parents.lookup(target, row.path(t)) == Some(true)
                        {
                            stage_parents.wait_epoch
                        } else {
                            p.wait_epoch()
                        };
                        row.ensure_parents(
                            self,
                            commit.pending,
                            target,
                            row.path(t),
                            Some(stage_parents),
                        )?;
                        if !stage_parents.is_fresh(p)
                            || stage_parents.lookup(&state.roots[1 - t], row.path(1 - t))
                                != Some(true)
                        {
                            self.validate(row, p, false)?;
                        }
                        self.prepare(row, false, false, 4, Some(commit), wait_before, p)
                    })
                })
                .collect();
            let staged = staged?;
            p.check()?;
            let mut synced_devs = std::collections::HashSet::new();
            for tmp in staged.iter().flatten() {
                let dev = tmp.identity.0;
                if commit.has_volume(dev) && synced_devs.insert(dev) {
                    commit.sync_dev(dev)?;
                }
            }
            staged
        };
        let commit_parents = CheckedParents::prepare_existing_rows(&self.pairs, rows, p)?;
        rows.par_iter()
            .zip(staged)
            .try_for_each(|(row, tmp)| -> Result<()> {
                let Some(tmp) = tmp else {
                    return Ok(());
                };
                let published = tmp.published();
                let _file = p.track_with(|| {
                    FileTask::Commit(row.physical(
                        &self.pairs[row.pair],
                        row.action.target().unwrap(),
                        false,
                    ))
                });
                if let Err(error) = self.commit_with_parents(
                    row,
                    tmp,
                    archives,
                    p,
                    commit_parents.is_fresh(p).then_some(&commit_parents),
                ) {
                    return self.publication_error(row, archives, writers, p, error);
                }
                let t = row.action.target().unwrap();
                row.finish_copy(&self.pairs[row.pair].roots[t], p, published)
            })
    }

    // Restart the complete staging operation on a locked byte range. Never
    // append snapshot data to a prefix read from the live file.
    pub(super) fn stage_source<T>(
        &self,
        row: &Row,
        p: &Progress,
        stage: impl Fn(&Path) -> Result<T>,
    ) -> Result<T> {
        let side = 1 - row.action.target().unwrap();
        let state = &self.pairs[row.pair];
        let src = row.physical(state, side, false);
        p.check()?;
        let result = stage(&src);
        #[cfg(windows)]
        if self.job.copy_locked
            && state.server(side).is_none()
            && result.as_ref().is_err_and(snapshot::locked)
        {
            row.validate_side(state, side, p, false)?;
            let stamp = row.sides[side].as_ref().context("缺少来源信息")?;
            let path = snapshot::source(&src, stamp, p)
                .with_context(|| format!("无法为锁定文件创建卷影副本：{}", src.display()))?;
            return stage(&path);
        }
        result
    }

    fn recheck_stage_parents_if_waited(
        state: &PairState,
        row: &Row,
        t: usize,
        wait_before: u64,
        p: &Progress,
    ) -> Result<()> {
        if p.wait_epoch() != wait_before {
            state.anchors[t].verify_local()?;
            if state.server(1 - t).is_none() {
                state.anchors[1 - t].verify_local()?;
            }
            row.verify_hop(&state.roots[t], t, p)?;
            let (base, rel) = row.location(&state.roots[t], t, false);
            ensure!(
                check_parents(base, rel, false)?,
                "目标父目录已改变：{}",
                base.join(rel).display()
            );
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[allow(clippy::too_many_arguments)]
    fn prepare(
        &self,
        row: &Row,
        flush: bool,
        retry: bool,
        lanes: usize,
        commit: Option<&Commit<'_>>,
        wait_before: u64,
        p: &Progress,
    ) -> Result<Staged> {
        self.prepare_with_pipeline(
            row,
            flush,
            retry,
            lanes,
            false,
            commit,
            wait_before,
            p,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn prepare_with_progress(
        &self,
        row: &Row,
        flush: bool,
        retry: bool,
        lanes: usize,
        commit: Option<&Commit<'_>>,
        wait_before: u64,
        p: &Progress,
        peer_prog: Option<&dyn sfs_peer::host::TransferProgress>,
    ) -> Result<Staged> {
        self.prepare_with_pipeline(
            row,
            flush,
            retry,
            lanes,
            false,
            commit,
            wait_before,
            p,
            peer_prog,
        )
    }

    fn stage_local_once(
        &self,
        row: &Row,
        flush: bool,
        solo_large: bool,
        commit: Option<&Commit<'_>>,
        wait_before: u64,
        p: &Progress,
    ) -> Result<Staged> {
        let t = row.action.target().unwrap();
        let state = &self.pairs[row.pair];
        let dst = row.physical(state, t, false);
        let stamp = row.sides[1 - t].as_ref().unwrap();
        let policy = row.policy(state);
        let check_close_time = cfg!(any(target_os = "macos", windows))
            || policy.network_volume[t]
            || [policy.left, policy.right][t] == crate::storage::Medium::Network;
        #[cfg(not(target_os = "linux"))]
        let _ = commit;
        self.stage_source(row, p, |src| {
            Self::recheck_stage_parents_if_waited(state, row, t, wait_before, p)?;
            let mut tmp = transfer::stage(&dst)?;
            let options = transfer::Options {
                verify: self.job.verify,
                flush,
                metadata: self.job.metadata,
            };
            // Check the handle we actually copy, including non-batched
            // files. A Windows snapshot can have a separate identity.
            let verify_source = cfg!(unix) && !row.follows_links();
            let copied = transfer::copy_staged_hashed(
                src,
                &mut tmp,
                stamp,
                policy,
                options,
                verify_source,
                false,
                solo_large || policy.workers <= 1,
                p,
            )
            .with_context(|| format!("暂存失败：{}", dst.display()))?;
            #[cfg(target_os = "linux")]
            if let Some(c) = commit {
                use std::os::unix::fs::MetadataExt;
                if !c.has_volume(copied.meta.dev()) {
                    c.note_untrusted_mount();
                    if !flush && !self.job.verify {
                        tmp.as_file()
                            .sync_all()
                            .with_context(|| format!("暂存失败：{}", dst.display()))?;
                    }
                }
            }
            #[allow(unused_mut)]
            let mut staged =
                Staged::capture_local_copy(tmp, copied.meta, stamp.modified, check_close_time)?;
            #[cfg(windows)]
            {
                staged.omitted = copied.omitted;
            }
            #[cfg(not(windows))]
            {
                debug_assert!(copied.omitted.is_empty());
            }
            Ok(staged)
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn prepare_with_pipeline(
        &self,
        row: &Row,
        flush: bool,
        retry: bool,
        lanes: usize,
        solo_large: bool,
        commit: Option<&Commit<'_>>,
        wait_before: u64,
        p: &Progress,
        peer_prog: Option<&dyn sfs_peer::host::TransferProgress>,
    ) -> Result<Staged> {
        let t = row.action.target().unwrap();
        let state = &self.pairs[row.pair];
        let dst = row.physical(state, t, false);
        let stamp = row.sides[1 - t].as_ref().unwrap();
        let policy = row.policy(state);
        let mut first = !retry;
        retry::run(&self.job, p, || {
            if let Some(pp) = peer_prog {
                pp.check()?;
            }
            if !first {
                self.validate(row, p, true)?;
            }
            first = false;
            if let Some(remote) = state.server(1 - t) {
                p.check()?;
                Self::recheck_stage_parents_if_waited(state, row, t, wait_before, p)?;
                let mut tmp = transfer::stage(&dst)?;
                #[cfg(target_os = "linux")]
                if let Some(c) = commit {
                    use std::os::unix::fs::MetadataExt;
                    if !tmp
                        .as_file()
                        .metadata()
                        .is_ok_and(|m| c.has_volume(m.dev()))
                    {
                        c.note_untrusted_mount();
                    }
                }
                let hash = if let Some(peer) = &remote.peer {
                    peer.download_checked(
                        row.path(1 - t),
                        tmp.as_file_mut(),
                        stamp,
                        lanes,
                        peer_prog.unwrap_or(p),
                    )?
                } else {
                    remote.download(row.path(1 - t), &mut tmp, stamp.size, p)?
                };
                ensure!(
                    stamp.hash.is_none_or(|h| h == hash),
                    "远程来源内容已改变，请重新比较"
                );
                tmp.as_file().set_modified(stamp.modified)?;
                crate::safety::sync_file_durable(tmp.as_file())?;
                if self.job.verify {
                    let _verify = p.verifying();
                    transfer::drop_page_cache(tmp.as_file());
                    transfer::verify_file_digest(
                        tmp.as_file_mut(),
                        hash,
                        stamp.size,
                        p,
                        policy.buffer,
                    )
                    .context("远程下载校验失败")?;
                }
                p.bytes.fetch_add(stamp.size, Relaxed);
                return Staged::capture_copy(tmp, stamp.modified);
            }
            self.stage_local_once(row, flush, solo_large, commit, wait_before, p)
        })
    }

    fn commit_with_parents(
        &self,
        row: &Row,
        tmp: Staged,
        archives: &Archives,
        p: &Progress,
        parents: Option<&CheckedParents>,
    ) -> Result<()> {
        let t = row.action.target().unwrap();
        let state = &self.pairs[row.pair];
        // The source was hashed while copying. Recheck both routes and
        // hash the old destination before replacing it.
        Self::validate_side_with_parents(row, state, 1 - t, p, false, parents)?;
        self.commit_checked_source(row, tmp, archives, p, parents)
    }

    fn commit_checked_source(
        &self,
        row: &Row,
        tmp: Staged,
        archives: &Archives,
        p: &Progress,
        parents: Option<&CheckedParents>,
    ) -> Result<()> {
        let t = row.action.target().unwrap();
        let state = &self.pairs[row.pair];
        let dst = row.physical(state, t, false);
        Self::validate_side_with_parents(row, state, t, p, true, parents)?;
        let needs_archive = row.sides[t].is_some()
            && (archives.external(row)
                || self.target_protection(row.pair, t).deletion != Deletion::Permanent);
        if needs_archive {
            tmp.check()?;
        }
        #[cfg(windows)]
        let omitted = tmp.omitted.clone();
        self.publish(row, archives, p, &dst, |replace| tmp.publish(&dst, replace))?;
        #[cfg(windows)]
        if !omitted.is_empty() {
            let mut warnings = p.omitted_streams.lock_ok();
            for name in omitted {
                warnings.push(format!("{}{}", dst.display(), name.to_string_lossy()));
            }
        }
        Ok(())
    }

    pub(super) fn publish(
        &self,
        row: &Row,
        archives: &Archives,
        p: &Progress,
        dst: &Path,
        write: impl FnOnce(bool) -> Result<()>,
    ) -> Result<()> {
        let t = row.action.target().unwrap();
        if row.sides[t].is_none() {
            write(false)?;
        } else if archives.external(row) {
            archives.backup(self, row, p)?;
            if let Err(error) = write(true) {
                if let Err(rollback) = archives.rollback_backup(self, row, p) {
                    return Err(error).context(format!("无法恢复跨端旧历史版本：{rollback:#}"));
                }
                return Err(error);
            }
        } else if self.target_protection(row.pair, t).deletion == Deletion::Permanent {
            write(true)?;
        } else {
            #[cfg(target_os = "linux")]
            if self.target_protection(row.pair, t).deletion == Deletion::Recycle
                && let Some(old) = recycle::home::put(dst)?
            {
                if let Err(error) = write(false) {
                    old.rollback(dst)
                        .with_context(|| format!("提交失败，回滚原件失败：{error:#}"))?;
                    return Err(error);
                }
                return Ok(());
            }
            match archives.remove(self, row, p)? {
                versions::Removal::Copied(_) => {
                    if let Err(error) = write(true) {
                        if let Err(rollback) = archives.rollback_copied(self, row) {
                            return Err(error).context(format!("无法恢复旧历史版本：{rollback:#}"));
                        }
                        return Err(error);
                    }
                }
                versions::Removal::Discarded => {
                    write(false).context("提交失败，原文件已移至回收站")?
                }
                versions::Removal::Moved(old) => {
                    if let Err(error) = write(false) {
                        if let Err(rollback) = archives.rollback(self, row, &old, dst) {
                            return Err(error).context(format!(
                                "回滚失败，请检查 {}：{rollback:#}",
                                old.display()
                            ));
                        }
                        return Err(error);
                    }
                }
            }
        }
        Ok(())
    }
}

fn atomic_saturating_sub(counter: &AtomicU64, delta: u64) {
    let mut cur = counter.load(Relaxed);
    while let Err(next) =
        counter.compare_exchange_weak(cur, cur.saturating_sub(delta), Relaxed, Relaxed)
    {
        cur = next;
    }
}

fn is_hdd_shared_policy(state: &PairState, policy: Policy) -> bool {
    #[cfg(target_os = "linux")]
    let reflink = policy.reflink && policy.native;
    #[cfg(not(target_os = "linux"))]
    let reflink = false;
    !state.remote()
        && policy.relation == crate::storage::Relation::Shared
        && (policy.left == crate::storage::Medium::Hdd
            || policy.right == crate::storage::Medium::Hdd)
        && policy.left != crate::storage::Medium::Network
        && policy.right != crate::storage::Medium::Network
        && !policy.network_volume.contains(&true)
        && !reflink
}

fn normalize_history_parents(
    synced: &mut History,
    deferred: &mut History,
    prior: &History,
    renamed_dirs: &HashMap<String, std::ffi::OsString>,
) {
    if synced.is_empty() && deferred.is_empty() {
        return;
    }
    let mut dirs: HashMap<String, std::ffi::OsString> = HashMap::new();
    let mut ambiguous: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut synced_dirs: Vec<&Path> = synced
        .iter()
        .filter(|(_, s)| s[0].dir)
        .map(|(p, _)| p.as_path())
        .collect();
    synced_dirs.sort_unstable();
    let mut deferred_dirs: Vec<&Path> = deferred
        .iter()
        .filter(|(_, s)| s[0].dir)
        .map(|(p, _)| p.as_path())
        .collect();
    deferred_dirs.sort_unstable();
    let mut record_dir = |path: &Path| {
        if let Some(leaf) = path.file_name() {
            let key = names::key(path);
            if let Some(existing) = dirs.get(&key) {
                if existing != leaf {
                    ambiguous.insert(key);
                }
            } else {
                dirs.insert(key, leaf.to_owned());
            }
        }
    };
    for path in synced_dirs {
        record_dir(path);
    }
    for path in deferred_dirs {
        record_dir(path);
    }
    let mut prior_dirs: Vec<&Path> = prior
        .iter()
        .filter(|(_, s)| s[0].dir)
        .map(|(p, _)| p.as_path())
        .collect();
    prior_dirs.sort_unstable();
    for path in prior_dirs {
        let key = names::key(path);
        let leaf = renamed_dirs
            .get(&key)
            .cloned()
            .or_else(|| path.file_name().map(ToOwned::to_owned));
        if let Some(leaf) = leaf {
            dirs.entry(key).or_insert(leaf);
        }
    }
    // Siblings have the same ancestors. Preserve the original sorted
    // first-spelling choice, including for implicit ancestors.
    let parents: std::collections::HashSet<&Path> = synced
        .keys()
        .chain(deferred.keys())
        .filter_map(|path| path.parent())
        .filter(|dir| !dir.as_os_str().is_empty())
        .collect();
    let mut implicit: Vec<_> = parents.into_iter().collect();
    implicit.sort_unstable();
    let mut needs_rewrite = false;
    for path in implicit {
        for anc in path.ancestors() {
            if anc.as_os_str().is_empty() {
                break;
            }
            if let Some(leaf) = anc.file_name() {
                let spelling = dirs
                    .entry(names::key(anc))
                    .or_insert_with(|| leaf.to_owned());
                needs_rewrite |= spelling.as_os_str() != leaf;
            }
        }
    }
    // Explicit directory leaves already match their entry or are ambiguous.
    // Only an ancestor spelling change can require rebuilding either table.
    if !needs_rewrite {
        return;
    }
    for key in ambiguous {
        dirs.remove(&key);
    }
    rewrite_history_parents(synced, &dirs);
    rewrite_history_parents(deferred, &dirs);
}

fn rewrite_history_parents(table: &mut History, dirs: &HashMap<String, std::ffi::OsString>) {
    if dirs.is_empty() || table.is_empty() {
        return;
    }
    *table = std::mem::take(table)
        .into_iter()
        .map(|(path, stamps)| {
            let rewritten = if stamps[0].dir {
                rewrite_renamed_path(&path, dirs)
            } else if let (Some(parent), Some(leaf)) = (path.parent(), path.file_name()) {
                if parent.as_os_str().is_empty() {
                    path
                } else {
                    rewrite_renamed_path(parent, dirs).join(leaf)
                }
            } else {
                path
            };
            (rewritten, stamps)
        })
        .collect();
}

fn rewrite_renamed_path(
    path: &Path,
    renamed_dirs: &HashMap<String, std::ffi::OsString>,
) -> PathBuf {
    let mut prefix = PathBuf::new();
    let mut out = PathBuf::new();
    for component in path.components() {
        prefix.push(component);
        if let Some(leaf) = renamed_dirs.get(&names::key(&prefix)) {
            out.push(leaf);
        } else {
            out.push(component);
        }
    }
    out
}

fn rewrite_history(table: &mut History, renamed_dirs: &HashMap<String, std::ffi::OsString>) {
    if renamed_dirs.is_empty() || table.is_empty() {
        return;
    }
    *table = std::mem::take(table)
        .into_iter()
        .map(|(path, stamps)| (rewrite_renamed_path(&path, renamed_dirs), stamps))
        .collect();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    #[test]
    fn preview_rejects_replacement_by_an_unrelated_hard_link() {
        let tmp = tempfile::tempdir().unwrap();
        // Use the same canonical root that the scanner passes to validation.
        let root = &tmp.path().canonicalize().unwrap();
        let original = root.join("target");
        let other = root.join("other");
        fs::write(&original, b"old").unwrap();
        fs::write(&other, b"new").unwrap();
        let stamp = Stamp::read(&original.metadata().unwrap()).unwrap();
        #[cfg(windows)]
        let stamp = Stamp {
            file_id: file_id::at(&original),
            ..stamp
        };
        // Keep the other inode alive and give it the same time and size.
        File::options()
            .write(true)
            .open(&other)
            .unwrap()
            .set_modified(stamp.modified)
            .unwrap();
        fs::hard_link(&original, root.join("alias")).unwrap();
        let check = || {
            validate_preview(
                root,
                Path::new("target"),
                Some(&stamp),
                &Progress::default(),
                false,
                4096,
            )
        };
        check().unwrap();
        fs::remove_file(&original).unwrap();
        fs::hard_link(&other, &original).unwrap();
        assert!(check().is_err());
        assert_eq!(fs::read(&original).unwrap(), b"new");
    }

    #[test]
    fn rewrite_renamed_path_updates_simple_and_nested_directory_ancestors() {
        let mut renamed = HashMap::new();
        renamed.insert(names::key(Path::new("dir")), OsString::from("DIR"));
        renamed.insert(names::key(Path::new("a")), OsString::from("A"));
        renamed.insert(names::key(Path::new("a/b")), OsString::from("b"));
        renamed.insert(names::key(Path::new("a/b/sub")), OsString::from("Sub"));

        assert_eq!(
            rewrite_renamed_path(Path::new("dir"), &renamed),
            PathBuf::from("DIR")
        );
        assert_eq!(
            rewrite_renamed_path(Path::new("dir/file.txt"), &renamed),
            PathBuf::from("DIR/file.txt")
        );
        assert_eq!(
            rewrite_renamed_path(Path::new("A/B"), &renamed),
            PathBuf::from("A/b")
        );
        assert_eq!(
            rewrite_renamed_path(Path::new("a/B/SUB/leaf.txt"), &renamed),
            PathBuf::from("A/b/Sub/leaf.txt")
        );
        assert_eq!(
            rewrite_renamed_path(Path::new("other/file.txt"), &renamed),
            PathBuf::from("other/file.txt")
        );
    }

    #[test]
    fn deleted_directory_with_excluded_descendant_keeps_two_way_history() {
        let tmp = tempfile::tempdir().unwrap();
        let left = tmp.path().join("left");
        let right = tmp.path().join("right");
        let data = tmp.path().join("data");
        fs::create_dir(&left).unwrap();
        fs::create_dir(&right).unwrap();
        fs::create_dir_all(left.join("work")).unwrap();
        fs::write(left.join("work/keep.txt"), "keep").unwrap();
        fs::create_dir_all(right.join("work")).unwrap();
        fs::write(right.join("work/cache.tmp"), "temp").unwrap();

        let mut job = Job::default();
        job.pairs[0] = crate::model::Pair {
            local: crate::model::Overrides::default(),
            left: left.display().to_string(),
            right: right.display().to_string(),
        };
        job.filters.exclude = "*.tmp".into();

        let p = Progress::default();
        compare(job.clone(), &data, &p).unwrap().apply(&p).unwrap();
        assert!(right.join("work/keep.txt").exists());

        fs::remove_dir_all(left.join("work")).unwrap();
        let first = compare(job.clone(), &data, &p).unwrap();
        assert!(first.rows.iter().all(|r| r.rel != Path::new("work")));
        first.apply(&p).unwrap();
        assert!(!right.join("work/keep.txt").exists());
        assert!(right.join("work/cache.tmp").exists());

        let second = compare(job.clone(), &data, &p).unwrap();
        assert!(second.rows.iter().all(|r| r.rel != Path::new("work")));
        second.apply(&p).unwrap();
        assert!(!left.join("work").exists());

        fs::remove_file(right.join("work/cache.tmp")).unwrap();
        let third = compare(job, &data, &p).unwrap();
        let dir = third
            .rows
            .iter()
            .find(|r| r.rel == Path::new("work"))
            .unwrap();
        assert_eq!(dir.action, Action::DeleteRight);
        third.apply(&p).unwrap();
        assert!(!right.join("work").exists());
    }

    #[test]
    fn omitted_dual_rename_preserves_history_baseline() {
        let tmp = tempfile::tempdir().unwrap();
        let left = tmp.path().join("left");
        let right = tmp.path().join("right");
        let data = tmp.path().join("data");
        fs::create_dir(&left).unwrap();
        fs::create_dir(&right).unwrap();
        fs::write(left.join("orig.txt"), "same-bytes").unwrap();
        fs::write(left.join("other.txt"), "v1").unwrap();

        let mut job = Job::default();
        job.pairs[0] = crate::model::Pair {
            local: crate::model::Overrides::default(),
            left: left.display().to_string(),
            right: right.display().to_string(),
        };
        job.detect_moves = true;

        let p = Progress::default();
        compare(job.clone(), &data, &p).unwrap().apply(&p).unwrap();

        fs::rename(left.join("orig.txt"), left.join("left-name.txt")).unwrap();
        fs::rename(right.join("orig.txt"), right.join("right-name.txt")).unwrap();
        fs::write(left.join("other.txt"), "v2-updated").unwrap();

        let mut plan = compare(job.clone(), &data, &p).unwrap();
        let moved_id = plan
            .rows
            .iter()
            .position(|r| r.diff == Diff::Moved)
            .expect("expected dual-rename moved row");
        assert_eq!(plan.rows[moved_id].action, Action::Conflict);
        let exclude = std::collections::HashSet::from([moved_id]);
        plan.filter_selection(&exclude, Selection::Exclude);
        assert!(plan.rows[moved_id].omitted);
        assert!(!plan.limited);
        plan.apply(&p).unwrap();
        assert_eq!(
            fs::read_to_string(right.join("other.txt")).unwrap(),
            "v2-updated"
        );

        let next = compare(job, &data, &p).unwrap();
        let moved = next
            .rows
            .iter()
            .find(|r| r.diff == Diff::Moved)
            .expect("omitted dual-rename baseline should remain in history");
        assert_eq!(moved.action, Action::Conflict);
    }

    #[test]
    fn lock_directories_false_ignores_foreign_lock_markers() {
        let tmp = tempfile::tempdir().unwrap();
        let left = tmp.path().join("left");
        let right = tmp.path().join("right");
        let data = tmp.path().join("data");
        fs::create_dir(&left).unwrap();
        fs::create_dir(&right).unwrap();
        fs::write(left.join("a.txt"), "one").unwrap();
        fs::write(right.join("stale.txt"), "bye").unwrap();
        fs::write(left.join("sync.ffs_lock"), b"foreign-left").unwrap();
        fs::write(right.join("sync.ffs_lock"), b"foreign-right").unwrap();

        let mut job = Job {
            mode: Mode::Mirror,
            lock_directories: false,
            ..Default::default()
        };
        job.pairs[0] = crate::model::Pair {
            local: crate::model::Overrides::default(),
            left: left.display().to_string(),
            right: right.display().to_string(),
        };

        let p = Progress::default();
        compare(job, &data, &p).unwrap().apply(&p).unwrap();
        assert_eq!(fs::read_to_string(right.join("a.txt")).unwrap(), "one");
        assert!(!right.join("stale.txt").exists());
        assert_eq!(
            fs::read(left.join("sync.ffs_lock")).unwrap(),
            b"foreign-left"
        );
        assert_eq!(
            fs::read(right.join("sync.ffs_lock")).unwrap(),
            b"foreign-right"
        );
    }

    #[test]
    fn checked_parents_invalidated_across_pause_resume() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        fs::create_dir_all(root.join("sub")).unwrap();
        let root = root.canonicalize().unwrap();
        #[cfg(unix)]
        let outside = {
            let dir = tmp.path().join("outside");
            fs::create_dir_all(&dir).unwrap();
            dir.canonicalize().unwrap()
        };

        let p = Progress::default();
        let mut cache = CheckedParents::new(p.wait_epoch());
        cache.record(&root, Path::new("sub/file.txt"), false);
        assert!(cache.is_fresh(&p));
        assert_eq!(cache.lookup(&root, Path::new("sub/file.txt")), Some(true));

        validate_with_parents(
            &root,
            Path::new("sub/file.txt"),
            None,
            &p,
            false,
            64 * 1024,
            Validation::Preview(Some(&cache)),
        )
        .unwrap();

        // Simulate a pause/resume during which `sub` is replaced by a symlink (or file).
        p.toggle_pause();
        fs::remove_dir(root.join("sub")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, root.join("sub")).unwrap();
        #[cfg(not(unix))]
        fs::write(root.join("sub"), "not-a-dir").unwrap();
        p.toggle_pause();

        assert!(
            !cache.is_fresh(&p),
            "CheckedParents must be invalidated after pause/resume"
        );
        // Validation must ignore the stale CheckedParents entry and reject the altered parent.
        let err = validate_with_parents(
            &root,
            Path::new("sub/file.txt"),
            None,
            &p,
            false,
            64 * 1024,
            Validation::Preview(Some(&cache)),
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("路径含链接或特殊文件") || msg.contains("父目录已改变"),
            "unexpected error: {err:#}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_batch_continue_on_error_isolates_missing_file_without_aborting_siblings() {
        use crate::storage::Medium;
        for verify in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let left = tmp.path().join("left");
            let right = tmp.path().join("right");
            let data = tmp.path().join("data");
            fs::create_dir(&left).unwrap();
            fs::create_dir(&right).unwrap();

            let mut expected_verified = 0u64;
            for i in 0..24 {
                let body = format!("payload-{i:02}-{}", "x".repeat(i * 13));
                fs::write(left.join(format!("f{i:02}.txt")), &body).unwrap();
                if i != 11 {
                    expected_verified += body.len() as u64;
                }
            }
            fs::write(right.join("obsolete.txt"), "keep-me").unwrap();

            let mut job = Job {
                mode: Mode::Mirror,
                continue_on_error: true,
                verify,
                ..Default::default()
            };
            job.protection.deletion = Deletion::Permanent;
            job.pairs[0] = crate::model::Pair {
                local: crate::model::Overrides::default(),
                left: left.display().to_string(),
                right: right.display().to_string(),
            };
            job.pairs[0].local.io.left = Medium::Ssd;
            job.pairs[0].local.io.right = Medium::Ssd;

            let p = Progress::default();
            let plan = compare(job, &data, &p).unwrap();
            assert_eq!(plan.rows.iter().filter(|r| plan.can_batch(r)).count(), 24);

            // Remove one source file after comparison to trigger a mid-batch failure.
            fs::remove_file(left.join("f11.txt")).unwrap();
            let err = plan
                .apply(&p)
                .err()
                .expect("expected error on missing source");
            assert!(
                err.to_string().contains("1 项出错"),
                "unexpected error for verify={verify}: {err:#}"
            );
            assert!(
                p.file_errors
                    .lock_ok()
                    .contains_key(&(0, PathBuf::from("f11.txt")))
            );
            assert!(right.join("obsolete.txt").exists());
            assert!(!right.join("f11.txt").exists());
            for i in (0..24).filter(|i| *i != 11) {
                let expected = format!("payload-{i:02}-{}", "x".repeat(i * 13));
                assert_eq!(
                    fs::read_to_string(right.join(format!("f{i:02}.txt"))).unwrap(),
                    expected
                );
            }
            if verify {
                assert_eq!(p.verified.load(Relaxed), expected_verified);
            }
            assert!(!fs::read_dir(&right).unwrap().any(|entry| {
                entry
                    .unwrap()
                    .path()
                    .extension()
                    .is_some_and(|ext| ext == "sfs_tmp")
            }));
        }
    }

    #[test]
    fn hdd_batch_copies_overwrites_preserves_mtimes_and_archives_versions() {
        use crate::storage::{Medium, Relation};
        let tmp = tempfile::tempdir().unwrap();
        let left = tmp.path().join("left");
        let right = tmp.path().join("right");
        let data = tmp.path().join("data");
        let vault = tmp.path().join("vault");
        fs::create_dir(&left).unwrap();
        fs::create_dir(&right).unwrap();

        let base_time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let mut expected = Vec::new();
        for i in 0..8usize {
            let name = format!("item_{i:02}.bin");
            let mut body = vec![(i as u8).wrapping_mul(31).wrapping_add(7); 300 * 1024 + i * 97];
            body[0] = i as u8;
            let mtime = base_time + Duration::from_secs((i as u64 + 1) * 60);
            let src = left.join(&name);
            fs::write(&src, &body).unwrap();
            File::options()
                .write(true)
                .open(&src)
                .unwrap()
                .set_modified(mtime)
                .unwrap();
            if i < 4 {
                let dst = right.join(&name);
                let old_body = format!("old-version-{i}");
                fs::write(&dst, &old_body).unwrap();
                File::options()
                    .write(true)
                    .open(&dst)
                    .unwrap()
                    .set_modified(base_time)
                    .unwrap();
            }
            expected.push((name, body, mtime));
        }

        let mut job = Job {
            mode: Mode::Mirror,
            ..Default::default()
        };
        job.protection.deletion = Deletion::Versions;
        job.protection.style = crate::model::Style::Replace;
        job.protection.folder = vault.display().to_string();
        job.pairs[0] = crate::model::Pair {
            local: crate::model::Overrides::default(),
            left: left.display().to_string(),
            right: right.display().to_string(),
        };
        job.pairs[0].local.io.left = Medium::Hdd;
        job.pairs[0].local.io.right = Medium::Hdd;
        job.pairs[0].local.io.relation = Relation::Shared;

        let p = Progress::default();
        let mut plan = compare(job.clone(), &data, &p).unwrap();
        #[cfg(target_os = "linux")]
        {
            plan.pairs[0].policy.reflink = false;
        }
        plan.pairs[0].policy.network_volume = [false, false];
        let active: Vec<_> = plan.rows.iter().filter(|r| r.active()).collect();
        assert_eq!(active.len(), 8);
        for row in &active {
            assert!(!plan.can_batch(row));
            assert!(plan.can_hdd_batch(row));
        }

        let totals = plan.apply(&p).unwrap();
        assert_eq!(totals.count, 8);
        let expected_bytes: u64 = expected.iter().map(|(_, b, _)| b.len() as u64).sum();
        assert_eq!(p.bytes.load(Relaxed), expected_bytes);
        for (name, body, mtime) in &expected {
            let dst = right.join(name);
            assert_eq!(fs::read(&dst).unwrap(), *body);
            assert_eq!(fs::metadata(&dst).unwrap().modified().unwrap(), *mtime);
        }
        let after = compare(job.clone(), &data, &p).unwrap();
        assert_eq!(Totals::calculate(&after.rows).count, 0);

        let archived = versions::list(&job, 0, &data).unwrap();
        assert_eq!(archived.len(), 4);
        let vault_canon = vault.canonicalize().unwrap();
        for (i, (name, _, _)) in expected.iter().take(4).enumerate() {
            let entry = archived
                .iter()
                .find(|v| v.name() == Path::new(name))
                .expect("expected archived version for overwritten file");
            assert!(entry.directory().unwrap().starts_with(&vault_canon));
            let restored = entry.restore(&data, &p).unwrap();
            assert_eq!(
                fs::read_to_string(restored).unwrap(),
                format!("old-version-{i}")
            );
        }
    }

    #[test]
    fn hdd_batch_continue_on_error_isolates_failed_file() {
        use crate::storage::{Medium, Relation};
        let tmp = tempfile::tempdir().unwrap();
        let left = tmp.path().join("left");
        let right = tmp.path().join("right");
        let data = tmp.path().join("data");
        fs::create_dir(&left).unwrap();
        fs::create_dir(&right).unwrap();

        let base_time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_100_000);
        for i in 0..8usize {
            let name = format!("file_{i}.bin");
            let body = vec![(i as u8) + 1; 300 * 1024 + i * 17];
            let path = left.join(&name);
            fs::write(&path, &body).unwrap();
            File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(base_time + Duration::from_secs(i as u64 * 10))
                .unwrap();
        }
        fs::write(right.join("keep_me.txt"), "still-here").unwrap();

        let mut job = Job {
            mode: Mode::Mirror,
            continue_on_error: true,
            ..Default::default()
        };
        job.protection.deletion = Deletion::Permanent;
        job.pairs[0] = crate::model::Pair {
            local: crate::model::Overrides::default(),
            left: left.display().to_string(),
            right: right.display().to_string(),
        };
        job.pairs[0].local.io.left = Medium::Hdd;
        job.pairs[0].local.io.right = Medium::Hdd;
        job.pairs[0].local.io.relation = Relation::Shared;

        let p = Progress::default();
        let mut plan = compare(job, &data, &p).unwrap();
        #[cfg(target_os = "linux")]
        {
            plan.pairs[0].policy.reflink = false;
        }
        plan.pairs[0].policy.network_volume = [false, false];
        let copy_rows: Vec<_> = plan
            .rows
            .iter()
            .filter(|r| r.active() && !r.action.deletes())
            .collect();
        assert_eq!(copy_rows.len(), 8);
        assert!(copy_rows.iter().all(|r| plan.can_hdd_batch(r)));

        fs::remove_file(left.join("file_3.bin")).unwrap();
        let err = plan
            .apply(&p)
            .err()
            .expect("expected error on missing source");
        assert!(err.to_string().contains("1 项出错"), "{err:#}");
        assert!(
            p.file_errors
                .lock_ok()
                .contains_key(&(0, PathBuf::from("file_3.bin")))
        );
        assert!(right.join("keep_me.txt").exists());
        assert!(!right.join("file_3.bin").exists());
        let mut expected_bytes = 0u64;
        for i in (0..8usize).filter(|i| *i != 3) {
            let expected = vec![(i as u8) + 1; 300 * 1024 + i * 17];
            expected_bytes += expected.len() as u64;
            let dst = right.join(format!("file_{i}.bin"));
            assert_eq!(fs::read(&dst).unwrap(), expected);
            assert_eq!(
                fs::metadata(&dst).unwrap().modified().unwrap(),
                base_time + Duration::from_secs(i as u64 * 10)
            );
        }
        assert_eq!(p.bytes.load(Relaxed), expected_bytes);
        assert!(!fs::read_dir(&right).unwrap().any(|entry| {
            entry
                .unwrap()
                .path()
                .extension()
                .is_some_and(|ext| ext == "sfs_tmp")
        }));
    }

    #[test]
    fn checked_parents_expires_after_ttl() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        fs::create_dir_all(root.join("sub")).unwrap();
        let root = root.canonicalize().unwrap();
        #[cfg(unix)]
        let outside = {
            let dir = tmp.path().join("outside");
            fs::create_dir_all(&dir).unwrap();
            dir.canonicalize().unwrap()
        };

        let p = Progress::default();
        let mut cache = CheckedParents::new(p.wait_epoch());
        cache.record(&root, Path::new("sub/file.txt"), false);
        assert!(cache.is_fresh(&p));

        // Simulate TTL expiry without sleeping, then replace `sub` with a symlink/file.
        cache.checked_at -= PARENT_CACHE_TTL + Duration::from_millis(1);
        assert!(
            !cache.is_fresh(&p),
            "CheckedParents must expire after PARENT_CACHE_TTL"
        );

        fs::remove_dir(root.join("sub")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, root.join("sub")).unwrap();
        #[cfg(not(unix))]
        fs::write(root.join("sub"), "not-a-dir").unwrap();

        let err = validate_with_parents(
            &root,
            Path::new("sub/file.txt"),
            None,
            &p,
            false,
            64 * 1024,
            Validation::Preview(Some(&cache)),
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("路径含链接或特殊文件") || msg.contains("父目录已改变"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn checked_parents_invalidated_on_failure_or_retry() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        fs::create_dir_all(root.join("sub")).unwrap();
        let root = root.canonicalize().unwrap();
        #[cfg(unix)]
        let outside = {
            let dir = tmp.path().join("outside");
            fs::create_dir_all(&dir).unwrap();
            dir.canonicalize().unwrap()
        };

        // First failure must invalidate a baseline-bound cache.
        let p_fail = Progress::default();
        let mut cache_fail = CheckedParents::new(p_fail.wait_epoch()).with_progress_baseline(
            p_fail.decisions.failure_count.load(Acquire),
            p_fail.retries.load(Acquire),
        );
        cache_fail.record(&root, Path::new("sub/file.txt"), false);
        assert!(cache_fail.is_fresh(&p_fail));

        p_fail.decisions.record_failure();
        assert!(p_fail.decisions.failed.load(Acquire));
        assert!(
            !cache_fail.is_fresh(&p_fail),
            "CheckedParents must be invalidated after first failure"
        );
        fs::remove_dir(root.join("sub")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, root.join("sub")).unwrap();
        #[cfg(not(unix))]
        fs::write(root.join("sub"), "not-a-dir").unwrap();
        let err = validate_with_parents(
            &root,
            Path::new("sub/file.txt"),
            None,
            &p_fail,
            false,
            64 * 1024,
            Validation::Preview(Some(&cache_fail)),
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("路径含链接或特殊文件") || msg.contains("父目录已改变"),
            "unexpected error: {err:#}"
        );

        // Restore `sub` and verify a SECOND failure (after `decisions.failed` is already true!)
        // STILL invalidates a newly created CheckedParents baseline.
        fs::remove_file(root.join("sub")).unwrap();
        fs::create_dir(root.join("sub")).unwrap();
        assert!(p_fail.decisions.failed.load(Acquire));
        let mut cache_fail2 = CheckedParents::new(p_fail.wait_epoch()).with_progress_baseline(
            p_fail.decisions.failure_count.load(Acquire),
            p_fail.retries.load(Acquire),
        );
        cache_fail2.record(&root, Path::new("sub/file.txt"), false);
        assert!(cache_fail2.is_fresh(&p_fail));

        p_fail.decisions.record_failure();
        assert!(
            !cache_fail2.is_fresh(&p_fail),
            "CheckedParents must be invalidated after a second failure even when failed was already true"
        );
        fs::remove_dir(root.join("sub")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, root.join("sub")).unwrap();
        #[cfg(not(unix))]
        fs::write(root.join("sub"), "not-a-dir").unwrap();
        let err = validate_with_parents(
            &root,
            Path::new("sub/file.txt"),
            None,
            &p_fail,
            false,
            64 * 1024,
            Validation::Preview(Some(&cache_fail2)),
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("路径含链接或特殊文件") || msg.contains("父目录已改变"),
            "unexpected error: {err:#}"
        );

        // Restore `sub` as a directory and verify incrementing `retries` invalidates too.
        fs::remove_file(root.join("sub")).unwrap();
        fs::create_dir(root.join("sub")).unwrap();
        let p_retry = Progress::default();
        let mut cache_retry = CheckedParents::new(p_retry.wait_epoch()).with_progress_baseline(
            p_retry.decisions.failure_count.load(Acquire),
            p_retry.retries.load(Acquire),
        );
        cache_retry.record(&root, Path::new("sub/file.txt"), false);
        assert!(cache_retry.is_fresh(&p_retry));

        p_retry
            .retries
            .fetch_add(1, std::sync::atomic::Ordering::Release);
        assert!(
            !cache_retry.is_fresh(&p_retry),
            "CheckedParents must be invalidated after retries increments"
        );
        fs::remove_dir(root.join("sub")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, root.join("sub")).unwrap();
        #[cfg(not(unix))]
        fs::write(root.join("sub"), "not-a-dir").unwrap();
        let err = validate_with_parents(
            &root,
            Path::new("sub/file.txt"),
            None,
            &p_retry,
            false,
            64 * 1024,
            Validation::Preview(Some(&cache_retry)),
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("路径含链接或特殊文件") || msg.contains("父目录已改变"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn can_batch_excludes_detected_network_volume_even_unverified_and_ssd_override() {
        use crate::storage::Medium;
        let tmp = tempfile::tempdir().unwrap();
        let left = tmp.path().join("left");
        let right = tmp.path().join("right");
        let data = tmp.path().join("data");
        fs::create_dir(&left).unwrap();
        fs::create_dir(&right).unwrap();
        fs::write(left.join("small.txt"), b"hello").unwrap();

        let mut job = Job {
            mode: Mode::Mirror,
            verify: false,
            ..Default::default()
        };
        job.pairs[0] = crate::model::Pair {
            local: crate::model::Overrides::default(),
            left: left.display().to_string(),
            right: right.display().to_string(),
        };
        job.pairs[0].local.io.left = Medium::Ssd;
        job.pairs[0].local.io.right = Medium::Ssd;

        let p = Progress::default();
        let mut plan = compare(job, &data, &p).unwrap();
        plan.pairs[0].policy.left = Medium::Ssd;
        plan.pairs[0].policy.right = Medium::Ssd;
        plan.pairs[0].policy.network_volume = [false, false];
        let idx = plan
            .rows
            .iter()
            .position(|r| r.rel == Path::new("small.txt"))
            .unwrap();

        #[cfg(target_os = "linux")]
        assert!(plan.can_batch(&plan.rows[idx]));
        #[cfg(not(target_os = "linux"))]
        assert!(!plan.can_batch(&plan.rows[idx]));

        // Detected network volume on target must exclude can_batch even with verify=false & SSD override.
        plan.pairs[0].policy.network_volume = [false, true];
        assert!(!plan.can_batch(&plan.rows[idx]));

        // Detected network volume on source must also exclude can_batch.
        plan.pairs[0].policy.network_volume = [true, false];
        assert!(!plan.can_batch(&plan.rows[idx]));

        // Also remains excluded when verify=true.
        plan.job.verify = true;
        plan.pairs[0].policy.network_volume = [false, true];
        assert!(!plan.can_batch(&plan.rows[idx]));
    }

    #[test]
    fn can_hdd_batch_excludes_manual_network_and_linux_reflink() {
        use crate::storage::{Medium, Relation};
        let tmp = tempfile::tempdir().unwrap();
        let left = tmp.path().join("left");
        let right = tmp.path().join("right");
        let data = tmp.path().join("data");
        fs::create_dir(&left).unwrap();
        fs::create_dir(&right).unwrap();
        fs::write(left.join("sample.bin"), vec![0xAB; 300 * 1024]).unwrap();

        let mut job = Job {
            mode: Mode::Mirror,
            ..Default::default()
        };
        job.pairs[0] = crate::model::Pair {
            local: crate::model::Overrides::default(),
            left: left.display().to_string(),
            right: right.display().to_string(),
        };
        job.pairs[0].local.io.left = Medium::Hdd;
        job.pairs[0].local.io.right = Medium::Hdd;
        job.pairs[0].local.io.relation = Relation::Shared;

        let p = Progress::default();
        let mut plan = compare(job, &data, &p).unwrap();
        #[cfg(target_os = "linux")]
        {
            plan.pairs[0].policy.reflink = false;
        }
        plan.pairs[0].policy.network_volume = [false, false];
        let idx = plan
            .rows
            .iter()
            .position(|r| r.rel == Path::new("sample.bin"))
            .unwrap();
        assert!(plan.can_hdd_batch(&plan.rows[idx]));

        // Manual Medium::Network override on either side must exclude hdd_batch.
        plan.pairs[0].policy.right = Medium::Network;
        assert!(!plan.can_hdd_batch(&plan.rows[idx]));
        plan.pairs[0].policy.right = Medium::Hdd;
        plan.pairs[0].policy.left = Medium::Network;
        assert!(!plan.can_hdd_batch(&plan.rows[idx]));
        plan.pairs[0].policy.left = Medium::Hdd;
        assert!(plan.can_hdd_batch(&plan.rows[idx]));

        // On Linux, Btrfs CoW reflink must bypass hdd_batch when native copy is enabled.
        #[cfg(target_os = "linux")]
        {
            plan.pairs[0].policy.reflink = true;
            plan.pairs[0].policy.native = true;
            assert!(!plan.can_hdd_batch(&plan.rows[idx]));
            plan.pairs[0].policy.native = false;
            assert!(plan.can_hdd_batch(&plan.rows[idx]));
        }
    }

    #[test]
    fn needs_per_file_flush_protects_overwrites_and_special_modes() {
        use crate::storage::Medium;
        let tmp = tempfile::tempdir().unwrap();
        let left = tmp.path().join("left");
        let right = tmp.path().join("right");
        let data = tmp.path().join("data");
        fs::create_dir(&left).unwrap();
        fs::create_dir(&right).unwrap();

        let t1 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let t2 = t1 + Duration::from_secs(60);
        fs::write(left.join("new.txt"), "brand-new").unwrap();
        fs::write(left.join("exact_4m.bin"), vec![1u8; 4 * 1024 * 1024]).unwrap();
        fs::write(left.join("large_4m.bin"), vec![2u8; 4 * 1024 * 1024 + 1]).unwrap();
        fs::write(left.join("overwrite.txt"), "newer-data").unwrap();
        File::options()
            .write(true)
            .open(left.join("overwrite.txt"))
            .unwrap()
            .set_modified(t2)
            .unwrap();
        fs::write(right.join("overwrite.txt"), "older-data").unwrap();
        File::options()
            .write(true)
            .open(right.join("overwrite.txt"))
            .unwrap()
            .set_modified(t1)
            .unwrap();

        let mut job = Job {
            mode: Mode::Mirror,
            ..Default::default()
        };
        job.pairs[0] = crate::model::Pair {
            local: crate::model::Overrides::default(),
            left: left.display().to_string(),
            right: right.display().to_string(),
        };

        let p = Progress::default();
        #[cfg(unix)]
        let mut link_job = job.clone();
        let mut plan = compare(job, &data, &p).unwrap();
        plan.pairs[0].policy.network_volume = [false, false];
        plan.pairs[0].policy.left = Medium::Ssd;
        plan.pairs[0].policy.right = Medium::Ssd;
        let new_idx = plan
            .rows
            .iter()
            .position(|r| r.rel == Path::new("new.txt"))
            .unwrap();
        let exact_4m_idx = plan
            .rows
            .iter()
            .position(|r| r.rel == Path::new("exact_4m.bin"))
            .unwrap();
        let large_4m_idx = plan
            .rows
            .iter()
            .position(|r| r.rel == Path::new("large_4m.bin"))
            .unwrap();
        let overwrite_idx = plan
            .rows
            .iter()
            .position(|r| r.rel == Path::new("overwrite.txt"))
            .unwrap();

        #[cfg(target_os = "macos")]
        {
            assert!(!plan.needs_per_file_flush(&plan.rows[new_idx]));
            assert!(plan.needs_per_file_flush(&plan.rows[overwrite_idx]));
        }
        #[cfg(not(target_os = "macos"))]
        {
            assert!(plan.needs_per_file_flush(&plan.rows[new_idx]));
            assert!(plan.needs_per_file_flush(&plan.rows[overwrite_idx]));
        }

        // macOS (windows_mode = false): fast libc::fsync (false) ONLY for brand-new
        // <= 4 MiB local ordinary files; full F_FULLFSYNC (true) for overwrites and > 4 MiB.
        assert!(!plan.needs_per_file_flush_policy(&plan.rows[new_idx], false));
        assert!(!plan.needs_per_file_flush_policy(&plan.rows[exact_4m_idx], false));
        assert!(plan.needs_per_file_flush_policy(&plan.rows[large_4m_idx], false));
        assert!(plan.needs_per_file_flush_policy(&plan.rows[overwrite_idx], false));

        // Windows (windows_mode = true): ALWAYS requires FlushFileBuffers before MoveFileExW.
        assert!(plan.needs_per_file_flush_policy(&plan.rows[new_idx], true));
        assert!(plan.needs_per_file_flush_policy(&plan.rows[exact_4m_idx], true));
        assert!(plan.needs_per_file_flush_policy(&plan.rows[large_4m_idx], true));
        assert!(plan.needs_per_file_flush_policy(&plan.rows[overwrite_idx], true));

        // Two-Way history keeps fast fsync on macOS, always flushes on Windows.
        plan.job.mode = Mode::TwoWay;
        assert!(plan.job.tracks_history());
        assert!(!plan.needs_per_file_flush_policy(&plan.rows[new_idx], false));
        assert!(plan.needs_per_file_flush_policy(&plan.rows[new_idx], true));
        plan.job.mode = Mode::Mirror;

        // Verify mode forces per-file full flush on both platforms.
        plan.job.verify = true;
        assert!(plan.needs_per_file_flush_policy(&plan.rows[new_idx], false));
        assert!(plan.needs_per_file_flush_policy(&plan.rows[new_idx], true));
        plan.job.verify = false;

        // Explicit per_file_flush tuning forces per-file full flush on both platforms.
        plan.job.pairs[0].local.io.per_file_flush = true;
        assert!(plan.needs_per_file_flush_policy(&plan.rows[new_idx], false));
        assert!(plan.needs_per_file_flush_policy(&plan.rows[new_idx], true));
        plan.job.pairs[0].local.io.per_file_flush = false;

        // Detected network target volume forces per-file full flush on both platforms.
        let t = plan.rows[new_idx].action.target().unwrap();
        plan.pairs[0].policy.network_volume[t] = true;
        assert!(plan.needs_per_file_flush_policy(&plan.rows[new_idx], false));
        assert!(plan.needs_per_file_flush_policy(&plan.rows[new_idx], true));
        plan.pairs[0].policy.network_volume[t] = false;

        // Manual Medium::Network override forces per-file full flush on both platforms.
        plan.pairs[0].policy.right = Medium::Network;
        assert!(plan.needs_per_file_flush_policy(&plan.rows[new_idx], false));
        assert!(plan.needs_per_file_flush_policy(&plan.rows[new_idx], true));
        plan.pairs[0].policy.right = Medium::Ssd;

        // Followed symlink forces per-file full flush on both platforms.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(left.join("new.txt"), left.join("linked.txt")).unwrap();
            link_job.links = LinkMode::Follow;
            let link_plan = compare(link_job, &data, &p).unwrap();
            let linked = link_plan
                .rows
                .iter()
                .find(|r| r.rel == Path::new("linked.txt"))
                .unwrap();
            assert!(linked.follows_links());
            assert!(link_plan.needs_per_file_flush_policy(linked, false));
            assert!(link_plan.needs_per_file_flush_policy(linked, true));
        }
    }

    #[test]
    fn checked_parents_refresh_if_stale_resets_on_ttl_retry_failure_and_wait_epoch() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        fs::create_dir_all(root.join("a/b")).unwrap();
        let root = root.canonicalize().unwrap();

        let p = Progress::default();
        let mut last_wait_epoch = p.wait_epoch();
        let mut last_failed = p.decisions.failure_count.load(Acquire);
        let mut last_retries = p.retries.load(Acquire);
        let mut cache =
            CheckedParents::new(last_wait_epoch).with_progress_baseline(last_failed, last_retries);
        cache.record(&root, Path::new("a/b/child"), false);
        assert!(cache.is_fresh(&p));
        assert_eq!(cache.lookup(&root, Path::new("a/b/child")), Some(true));

        // Fresh cache with unchanged counters must not be reset.
        assert!(!cache.refresh_if_stale(
            &p,
            &mut last_wait_epoch,
            &mut last_failed,
            &mut last_retries,
        ));
        assert_eq!(cache.lookup(&root, Path::new("a/b/child")), Some(true));

        // TTL expiry must reset and drop stale entries rather than accumulating dead entries.
        cache.checked_at -= PARENT_CACHE_TTL + Duration::from_millis(1);
        assert!(!cache.is_fresh(&p));
        assert!(cache.refresh_if_stale(
            &p,
            &mut last_wait_epoch,
            &mut last_failed,
            &mut last_retries,
        ));
        assert!(cache.is_fresh(&p));
        assert!(cache.by_root.is_empty());
        // mark_existing on a freshly reset cache must not inject entries before root re-verification.
        cache.mark_existing(&root, Path::new("a/b"));
        assert!(cache.by_root.is_empty());

        // Retries increment must reset cache and advance last_retries.
        cache.record(&root, Path::new("a/b/child"), false);
        assert_eq!(cache.lookup(&root, Path::new("a/b/child")), Some(true));
        p.retries.fetch_add(1, std::sync::atomic::Ordering::Release);
        assert!(!cache.is_fresh(&p));
        assert!(cache.refresh_if_stale(
            &p,
            &mut last_wait_epoch,
            &mut last_failed,
            &mut last_retries,
        ));
        assert_eq!(last_retries, 1);
        assert!(cache.is_fresh(&p));
        assert!(cache.by_root.is_empty());

        // Failure increment must reset cache and advance last_failed.
        cache.record(&root, Path::new("a/b/child"), false);
        p.decisions.record_failure();
        assert!(!cache.is_fresh(&p));
        assert!(cache.refresh_if_stale(
            &p,
            &mut last_wait_epoch,
            &mut last_failed,
            &mut last_retries,
        ));
        assert_eq!(last_failed, 1);
        assert!(cache.is_fresh(&p));
        assert!(cache.by_root.is_empty());

        // Pause/resume (wait_epoch bump) must reset cache and advance last_wait_epoch.
        cache.record(&root, Path::new("a/b/child"), false);
        p.toggle_pause();
        p.toggle_pause();
        assert!(!cache.is_fresh(&p));
        assert!(cache.refresh_if_stale(
            &p,
            &mut last_wait_epoch,
            &mut last_failed,
            &mut last_retries,
        ));
        assert_eq!(last_wait_epoch, p.wait_epoch());
        assert!(cache.is_fresh(&p));
        assert!(cache.by_root.is_empty());
    }

    #[test]
    fn preflight_prepare_rows_baseline_invalidates_on_retry_and_failure() {
        let tmp = tempfile::tempdir().unwrap();
        let left = tmp.path().join("left");
        let right = tmp.path().join("right");
        let data = tmp.path().join("data");
        fs::create_dir_all(left.join("sub")).unwrap();
        fs::create_dir(&right).unwrap();
        fs::write(left.join("sub/file.txt"), "hello").unwrap();

        let mut job = Job {
            mode: Mode::Mirror,
            ..Default::default()
        };
        job.pairs[0] = crate::model::Pair {
            local: crate::model::Overrides::default(),
            left: left.display().to_string(),
            right: right.display().to_string(),
        };

        let p = Progress::default();
        let plan = compare(job, &data, &p).unwrap();
        let group: Vec<&Row> = plan.rows.iter().filter(|r| r.active()).collect();
        let parents = CheckedParents::prepare_rows(&plan.pairs, &group, &p).unwrap();
        assert!(parents.is_fresh(&p));

        p.retries.fetch_add(1, std::sync::atomic::Ordering::Release);
        assert!(
            !parents.is_fresh(&p),
            "preflight CheckedParents must invalidate when retries increments"
        );

        let parents2 = CheckedParents::prepare_rows(&plan.pairs, &group, &p).unwrap();
        assert!(parents2.is_fresh(&p));
        p.decisions.record_failure();
        assert!(
            !parents2.is_fresh(&p),
            "preflight CheckedParents must invalidate when failure_count increments"
        );
    }

    #[test]
    fn bulk_local_moves_with_checked_parents_and_verify_preview_parents() {
        let tmp = tempfile::tempdir().unwrap();
        let left = tmp.path().join("left");
        let right = tmp.path().join("right");
        let data = tmp.path().join("data");
        fs::create_dir(&left).unwrap();
        fs::create_dir(&right).unwrap();

        for d in 0..3 {
            fs::create_dir_all(left.join(format!("old_{d}"))).unwrap();
            fs::create_dir_all(left.join(format!("new_{d}/deep"))).unwrap();
            for f in 0..4 {
                fs::write(
                    left.join(format!("old_{d}/doc_{f}.txt")),
                    format!("unique-move-body-{d}-{f}"),
                )
                .unwrap();
            }
        }

        let mut job = Job {
            mode: Mode::TwoWay,
            detect_moves: true,
            ..Default::default()
        };
        job.pairs[0] = crate::model::Pair {
            local: crate::model::Overrides::default(),
            left: left.display().to_string(),
            right: right.display().to_string(),
        };
        let p = Progress::default();
        compare(job.clone(), &data, &p).unwrap().apply(&p).unwrap();

        // Move all 12 files on the left into `new_d/deep/`.
        for d in 0..3 {
            for f in 0..4 {
                fs::rename(
                    left.join(format!("old_{d}/doc_{f}.txt")),
                    left.join(format!("new_{d}/deep/moved_{f}.txt")),
                )
                .unwrap();
            }
        }

        let plan = compare(job.clone(), &data, &p).unwrap();
        let moved_rows: Vec<&Row> = plan
            .rows
            .iter()
            .filter(|r| r.active() && r.diff == Diff::Moved)
            .collect();
        assert_eq!(moved_rows.len(), 12);
        plan.verify_preview_parents(moved_rows.iter().flat_map(|&row| [(row, 0), (row, 1)]), &p)
            .unwrap();

        let totals = plan.apply(&p).unwrap();
        assert_eq!(totals.moved, 12);
        for d in 0..3 {
            for f in 0..4 {
                assert!(!right.join(format!("old_{d}/doc_{f}.txt")).exists());
                assert_eq!(
                    fs::read_to_string(right.join(format!("new_{d}/deep/moved_{f}.txt"))).unwrap(),
                    format!("unique-move-body-{d}-{f}")
                );
            }
        }
        let after = compare(job.clone(), &data, &p).unwrap();
        assert_eq!(Totals::calculate(&after.rows).count, 0);

        // Verify `verify_preview_parents` rejects a parent directory replaced with a new inode.
        fs::rename(
            left.join("new_0/deep/moved_0.txt"),
            left.join("old_0/back_0.txt"),
        )
        .unwrap();
        let plan2 = compare(job, &data, &p).unwrap();
        let moved2: Vec<&Row> = plan2
            .rows
            .iter()
            .filter(|r| r.active() && r.diff == Diff::Moved)
            .collect();
        assert_eq!(moved2.len(), 1);
        let replaced = right.join("old_0");
        let backup = tmp.path().join("old_0_orig_inode");
        fs::rename(&replaced, &backup).unwrap();
        fs::create_dir(&replaced).unwrap();
        let err = plan2
            .verify_preview_parents(moved2.iter().flat_map(|&row| [(row, 0), (row, 1)]), &p)
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("已被替换") || format!("{err:#}").contains("路径已改变"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn desktop_can_prompt_mode_uses_checked_parents_and_invalidates_on_pause() {
        let tmp = tempfile::tempdir().unwrap();
        let left = tmp.path().join("left");
        let right = tmp.path().join("right");
        let data = tmp.path().join("data");
        fs::create_dir(&left).unwrap();
        fs::create_dir(&right).unwrap();
        for d in 0..4 {
            fs::create_dir_all(left.join(format!("dir_{d}/sub"))).unwrap();
            for f in 0..6 {
                fs::write(
                    left.join(format!("dir_{d}/sub/f_{f}.txt")),
                    format!("gui-payload-{d}-{f}"),
                )
                .unwrap();
            }
        }
        fs::create_dir_all(right.join("stale/sub")).unwrap();
        for f in 0..4 {
            fs::write(right.join(format!("stale/sub/old_{f}.txt")), "stale").unwrap();
        }

        let mut job = Job {
            mode: Mode::Mirror,
            ..Default::default()
        };
        job.protection.deletion = Deletion::Permanent;
        job.pairs[0] = crate::model::Pair {
            local: crate::model::Overrides::default(),
            left: left.display().to_string(),
            right: right.display().to_string(),
        };

        let p = Progress::default();
        p.enable_questions();
        assert!(p.can_prompt());
        let plan = compare(job.clone(), &data, &p).unwrap();

        // Verify `CheckedParents::is_fresh` works in interactive (`can_prompt`) mode,
        // flips false while paused (`waiting_for_input`) or prompting (`asking`), and
        // stays invalid after `wait_epoch` advances on resume / prompt answer.
        let group: Vec<&Row> = plan.rows.iter().filter(|r| r.active()).collect();
        let parents = CheckedParents::prepare_rows(&plan.pairs, &group, &p).unwrap();
        assert!(parents.is_fresh(&p));

        p.toggle_pause();
        assert!(p.waiting_for_input());
        assert!(
            !parents.is_fresh(&p),
            "CheckedParents must be stale while paused"
        );
        assert!(
            !CheckedParents::new(p.wait_epoch()).is_fresh(&p),
            "freshly constructed CheckedParents must stay non-fresh while paused"
        );
        p.toggle_pause();
        assert!(!p.waiting_for_input());
        assert!(
            !parents.is_fresh(&p),
            "CheckedParents must remain stale after resume bumped wait_epoch"
        );

        let parents_before_prompt = CheckedParents::prepare_rows(&plan.pairs, &group, &p).unwrap();
        assert!(parents_before_prompt.is_fresh(&p));
        std::thread::scope(|s| {
            let waiter = s.spawn(|| {
                plan.retry_or_skip(
                    &p,
                    0,
                    Path::new("dir_0/sub/f_0.txt"),
                    "写入",
                    anyhow::anyhow!("transient"),
                    true,
                )
                .unwrap()
            });
            let issue = loop {
                if let Some(issue) = p.file_issue() {
                    break issue;
                }
                std::thread::sleep(Duration::from_millis(5));
            };
            assert!(p.waiting_for_input());
            assert!(
                !parents_before_prompt.is_fresh(&p),
                "CheckedParents must be stale while prompting"
            );
            assert!(
                !CheckedParents::new(p.wait_epoch()).is_fresh(&p),
                "freshly constructed CheckedParents must stay non-fresh while prompting"
            );
            issue.answer(Decision::Retry);
            assert!(waiter.join().unwrap());
        });
        assert!(!p.waiting_for_input());
        assert!(
            !parents_before_prompt.is_fresh(&p),
            "CheckedParents must remain stale after prompt finishes"
        );
        assert!(CheckedParents::new(p.wait_epoch()).is_fresh(&p));

        p.start_pass();
        assert!(p.can_prompt());
        plan.apply(&p).unwrap();
        assert!(!right.join("stale").exists());
        for d in 0..4 {
            for f in 0..6 {
                assert_eq!(
                    fs::read_to_string(right.join(format!("dir_{d}/sub/f_{f}.txt"))).unwrap(),
                    format!("gui-payload-{d}-{f}")
                );
            }
        }
        let clean = compare(job, &data, &p).unwrap();
        assert_eq!(Totals::calculate(&clean.rows).count, 0);
    }

    #[test]
    fn checked_parents_note_verified_parents_flips_prior_missing_entry() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let rel = Path::new("a/b/file.txt");
        let mut cache = CheckedParents::new(0);
        cache.record(&root, rel, true);
        assert_eq!(cache.lookup(&root, rel), Some(false));

        fs::create_dir_all(root.join("a/b")).unwrap();
        cache.note_verified_parents(&root, rel);
        assert_eq!(cache.lookup(&root, rel), Some(true));
        assert_eq!(cache.lookup(&root, Path::new("a/sibling.txt")), Some(true));
    }

    #[test]
    fn checked_parents_prepare_rows_honors_cancel_and_caps_dirs_and_ttl() {
        let tmp = tempfile::tempdir().unwrap();
        let left = tmp.path().join("left");
        let right = tmp.path().join("right");
        let data = tmp.path().join("data");
        fs::create_dir(&left).unwrap();
        fs::create_dir(&right).unwrap();
        for i in 0..12 {
            fs::create_dir_all(left.join(format!("dir_{i:02}/sub"))).unwrap();
            fs::write(left.join(format!("dir_{i:02}/sub/f.txt")), format!("v{i}")).unwrap();
        }
        let mut job = Job {
            mode: Mode::Mirror,
            ..Default::default()
        };
        job.pairs[0] = crate::model::Pair {
            local: crate::model::Overrides::default(),
            left: left.display().to_string(),
            right: right.display().to_string(),
        };
        let p = Progress::default();
        let plan = compare(job, &data, &p).unwrap();
        let rows: Vec<&Row> = plan
            .rows
            .iter()
            .filter(|r| r.active() && !r.is_dir())
            .collect();
        assert_eq!(rows.len(), 12);

        // 1. Honors `p.cancel` immediately.
        let cancelled = Progress::default();
        cancelled.cancel.store(true, Relaxed);
        assert!(
            CheckedParents::prepare_rows_with_missing(&plan.pairs, &rows, &cancelled, true)
                .is_err()
        );

        // 2. Honors `p.lock_lost` immediately.
        let lost = Progress::default();
        lost.lock_lost.store(true, Relaxed);
        assert!(
            CheckedParents::prepare_rows_with_missing(&plan.pairs, &rows, &lost, false).is_err()
        );

        // 3. Respects max_dirs cap strictly (never exceeds cap, leaves uncached entries as None).
        let capped = CheckedParents::prepare_rows_with_budget(
            &plan.pairs,
            &rows,
            &p,
            true,
            5,
            PARENT_CACHE_TTL / 2,
        )
        .unwrap();
        assert!(
            capped.dir_count() <= 5,
            "dir_count {} exceeded cap 5",
            capped.dir_count()
        );
        assert!(capped.dir_count() > 0);
        assert!(capped.is_fresh(&p));

        // 4. Respects TTL build cutoff (`Duration::ZERO` stops immediately without walking all rows)
        //    and preserves `checked_at` captured before walking.
        let before = std::time::Instant::now();
        let ttl_cut = CheckedParents::prepare_rows_with_budget(
            &plan.pairs,
            &rows,
            &p,
            true,
            PARENT_CACHE_MAX_DIRS,
            Duration::ZERO,
        )
        .unwrap();
        assert_eq!(
            ttl_cut.dir_count(),
            0,
            "zero build-time budget must stop populating immediately"
        );
        assert!(ttl_cut.checked_at >= before);

        // 5. Normal bounded call populates within PARENT_CACHE_MAX_DIRS and stays fresh,
        //    and handles > 64 rows exercising the periodic `p.check()` cadence.
        let many_rows: Vec<&Row> = rows.iter().copied().cycle().take(150).collect();
        let normal =
            CheckedParents::prepare_rows_with_missing(&plan.pairs, &many_rows, &p, true).unwrap();
        assert!(normal.dir_count() > 0 && normal.dir_count() <= PARENT_CACHE_MAX_DIRS);
        assert!(normal.is_fresh(&p));
    }

    #[cfg(unix)]
    #[test]
    fn moves_only_revalidates_destination_parent_symlink_swap_after_pause_and_verify_bytes() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();

        // Case 1: `verify = false`, pause (`wait_epoch` bump) + destination parent symlink swap
        // after `ensure_parents` must refuse to move outside the sync root.
        {
            let left = root.join("m1_left");
            let right = root.join("m1_right");
            let outside = root.join("m1_outside");
            let data = root.join("m1_data");
            fs::create_dir_all(left.join("old")).unwrap();
            fs::create_dir_all(left.join("dst")).unwrap();
            fs::create_dir(&right).unwrap();
            fs::create_dir(&outside).unwrap();
            fs::write(left.join("old/doc.txt"), "move-pause-payload").unwrap();

            let mut job = Job {
                mode: Mode::TwoWay,
                detect_moves: true,
                verify: false,
                ..Default::default()
            };
            job.pairs[0] = crate::model::Pair {
                local: crate::model::Overrides::default(),
                left: left.display().to_string(),
                right: right.display().to_string(),
            };
            let p = Progress::default();
            compare(job.clone(), &data, &p).unwrap().apply(&p).unwrap();

            fs::rename(left.join("old/doc.txt"), left.join("dst/doc.txt")).unwrap();
            let plan = compare(job, &data, &p).unwrap();
            let row = plan
                .rows
                .iter()
                .find(|r| r.active() && r.diff == Diff::Moved)
                .expect("expected Diff::Moved row");
            let op = Operation {
                row,
                completed: std::sync::OnceLock::new(),
                partial: AtomicBool::new(false),
            };
            let archives = Archives::prepare(
                &plan,
                &[row],
                &std::collections::HashSet::new(),
                &mut remote::CreatedParents::default(),
                &p,
            )
            .unwrap();
            let pending = permissions::Directories::default();
            let writers = dir_lock::Writers::default();
            let commit = Commit::prepare(&plan, &[row], &archives, &pending, &writers).unwrap();

            let wait_before = p.wait_epoch();
            // Simulate a pause occurring right after `ensure_parents`: swap `right/dst` to a
            // symlink pointing outside the sync root and advance `wait_epoch`.
            let err = plan
                .finish_local_move_with_hook(&op, &commit, &p, None, wait_before, || {
                    fs::remove_dir(right.join("dst")).unwrap();
                    symlink(&outside, right.join("dst")).unwrap();
                    p.bump_wait_epoch();
                })
                .unwrap_err();
            assert!(
                format!("{err:#}").contains("链接"),
                "expected symlink rejection after pause, got: {err:#}"
            );
            assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
            assert_eq!(
                fs::read_to_string(right.join("old/doc.txt")).unwrap(),
                "move-pause-payload"
            );
        }

        // Case 2: `verify = true`, destination parent swapped during `verify_bytes` even WITHOUT
        // `wait_epoch` changing must still be caught by post-`verify_bytes` revalidation.
        {
            let left = root.join("m2_left");
            let right = root.join("m2_right");
            let outside = root.join("m2_outside");
            let data = root.join("m2_data");
            fs::create_dir_all(left.join("old")).unwrap();
            fs::create_dir_all(left.join("dst")).unwrap();
            fs::create_dir(&right).unwrap();
            fs::create_dir(&outside).unwrap();
            fs::write(left.join("old/doc.txt"), "move-verify-payload").unwrap();

            let mut job = Job {
                mode: Mode::TwoWay,
                detect_moves: true,
                verify: true,
                ..Default::default()
            };
            job.pairs[0] = crate::model::Pair {
                local: crate::model::Overrides::default(),
                left: left.display().to_string(),
                right: right.display().to_string(),
            };
            let p = Progress::default();
            compare(job.clone(), &data, &p).unwrap().apply(&p).unwrap();

            fs::rename(left.join("old/doc.txt"), left.join("dst/doc.txt")).unwrap();
            let plan = compare(job, &data, &p).unwrap();
            let row = plan
                .rows
                .iter()
                .find(|r| r.active() && r.diff == Diff::Moved)
                .expect("expected Diff::Moved row");
            let op = Operation {
                row,
                completed: std::sync::OnceLock::new(),
                partial: AtomicBool::new(false),
            };
            let archives = Archives::prepare(
                &plan,
                &[row],
                &std::collections::HashSet::new(),
                &mut remote::CreatedParents::default(),
                &p,
            )
            .unwrap();
            let pending = permissions::Directories::default();
            let writers = dir_lock::Writers::default();
            let commit = Commit::prepare(&plan, &[row], &archives, &pending, &writers).unwrap();

            let wait_before = p.wait_epoch();
            // Swap `right/dst` to an outside symlink right after `verify_bytes` without bumping
            // `wait_epoch`.
            let err = plan
                .finish_local_move_with_hook(&op, &commit, &p, None, wait_before, || {
                    fs::remove_dir(right.join("dst")).unwrap();
                    symlink(&outside, right.join("dst")).unwrap();
                })
                .unwrap_err();
            assert!(
                format!("{err:#}").contains("链接"),
                "expected symlink rejection after verify_bytes, got: {err:#}"
            );
            assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
            assert_eq!(
                fs::read_to_string(right.join("old/doc.txt")).unwrap(),
                "move-verify-payload"
            );
        }

        // Case 3: `Diff::Rename` (`fix_name`), parent swapped to symlink + `wait_epoch` bump
        // after `ensure_parents` must refuse to rename outside the sync root.
        {
            let left = root.join("m3_left");
            let right = root.join("m3_right");
            let outside = root.join("m3_outside");
            let data = root.join("m3_data");
            fs::create_dir_all(left.join("sub")).unwrap();
            fs::create_dir_all(right.join("sub")).unwrap();
            fs::create_dir(&outside).unwrap();
            fs::write(left.join("sub/Doc.txt"), "rename-payload").unwrap();
            fs::write(right.join("sub/doc.txt"), "rename-payload").unwrap();
            let ts = fs::metadata(left.join("sub/Doc.txt"))
                .unwrap()
                .modified()
                .unwrap();
            File::options()
                .write(true)
                .open(right.join("sub/doc.txt"))
                .unwrap()
                .set_modified(ts)
                .unwrap();
            // Put a decoy file with the old name in `outside` so if `fix_name` wrongly followed
            // the swapped symlink, it would rename `outside/doc.txt` -> `outside/Doc.txt`!
            fs::write(outside.join("doc.txt"), "outside-decoy").unwrap();

            let mut job = Job {
                mode: Mode::Mirror,
                ..Default::default()
            };
            job.pairs[0] = crate::model::Pair {
                local: crate::model::Overrides::default(),
                left: left.display().to_string(),
                right: right.display().to_string(),
            };
            let p = Progress::default();
            let mut plan = compare(job, &data, &p).unwrap();
            // Construct a `Diff::Rename` row matching case-insensitive spelling repair.
            plan.rows.retain(|r| r.rel == Path::new("sub/Doc.txt"));
            assert_eq!(plan.rows.len(), 1);
            {
                let rename_row = &mut plan.rows[0];
                rename_row.diff = Diff::Rename;
                rename_row.action = Action::ToRight;
                rename_row.sides[1] = Some(
                    Stamp::read_entry(
                        &right.join("sub/doc.txt"),
                        &fs::symlink_metadata(right.join("sub/doc.txt")).unwrap(),
                    )
                    .unwrap(),
                );
                rename_row.names = Some(RowNames::right(PathBuf::from("sub/doc.txt")));
            }
            let row = &plan.rows[0];
            assert!(row.moves_only() && row.diff == Diff::Rename);

            let op = Operation {
                row,
                completed: std::sync::OnceLock::new(),
                partial: AtomicBool::new(false),
            };
            let archives = Archives::prepare(
                &plan,
                &[row],
                &std::collections::HashSet::new(),
                &mut remote::CreatedParents::default(),
                &p,
            )
            .unwrap();
            let pending = permissions::Directories::default();
            let writers = dir_lock::Writers::default();
            let commit = Commit::prepare(&plan, &[row], &archives, &pending, &writers).unwrap();

            let moved_sub = root.join("m3_moved_sub");
            let wait_before = p.wait_epoch();
            let err = plan
                .finish_local_move_with_hook(&op, &commit, &p, None, wait_before, || {
                    fs::rename(right.join("sub"), &moved_sub).unwrap();
                    symlink(&outside, right.join("sub")).unwrap();
                    p.bump_wait_epoch();
                })
                .unwrap_err();
            assert!(
                format!("{err:#}").contains("链接"),
                "expected symlink rejection before fix_name, got: {err:#}"
            );
            let outside_names: Vec<std::ffi::OsString> = fs::read_dir(&outside)
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect();
            assert_eq!(
                outside_names,
                vec![std::ffi::OsString::from("doc.txt")],
                "outside decoy must never be renamed through a swapped symlink"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn stage_local_once_rechecks_parents_after_pause_before_creating_tmp() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let left = root.join("left");
        let right = root.join("right");
        let outside = root.join("outside");
        let data = root.join("data");
        fs::create_dir_all(left.join("sub")).unwrap();
        fs::create_dir_all(right.join("sub")).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(left.join("sub/file.txt"), "stage-payload").unwrap();

        let mut job = Job {
            mode: Mode::Mirror,
            ..Default::default()
        };
        job.pairs[0] = crate::model::Pair {
            local: crate::model::Overrides::default(),
            left: left.display().to_string(),
            right: right.display().to_string(),
        };
        let p = Progress::default();
        let plan = compare(job, &data, &p).unwrap();
        let row = plan
            .rows
            .iter()
            .find(|r| r.active() && !r.is_dir())
            .expect("expected file row");
        let wait_before = p.wait_epoch();

        // Simulate pause occurring after `ensure_parents` and before `transfer::stage(&dst)`:
        // replace `right/sub` with a symlink pointing outside the sync root and bump wait_epoch.
        fs::remove_dir(right.join("sub")).unwrap();
        symlink(&outside, right.join("sub")).unwrap();
        p.bump_wait_epoch();

        let err = plan
            .stage_local_once(row, true, false, None, wait_before, &p)
            .err()
            .expect("expected symlink rejection before staging temp file");
        assert!(
            format!("{err:#}").contains("链接"),
            "expected symlink rejection before staging, got: {err:#}"
        );
        assert_eq!(
            fs::read_dir(&outside).unwrap().count(),
            0,
            "outside directory must never receive .sfs_tmp files"
        );
    }

    #[cfg(unix)]
    #[test]
    fn stage_local_once_rechecks_parents_when_pause_occurs_during_ensure_parents() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let left = root.join("left");
        let right = root.join("right");
        let outside = root.join("outside");
        let parked = root.join("parked_a");
        let data = root.join("data");
        fs::create_dir_all(left.join("a/b")).unwrap();
        fs::create_dir_all(right.join("a")).unwrap();
        fs::create_dir_all(outside.join("b")).unwrap();
        fs::write(left.join("a/b/file.txt"), "mid-ensure-payload").unwrap();

        let mut job = Job {
            mode: Mode::Mirror,
            ..Default::default()
        };
        job.pairs[0] = crate::model::Pair {
            local: crate::model::Overrides::default(),
            left: left.display().to_string(),
            right: right.display().to_string(),
        };
        let p = Progress::default();
        let plan = compare(job, &data, &p).unwrap();
        let row = plan
            .rows
            .iter()
            .find(|r| r.active() && !r.is_dir())
            .expect("expected file row");

        // Sample `wait_before` BEFORE uncached `ensure_parents` (`check_parents_with`),
        // then simulate a full pause+resume cycle + ancestor symlink swap occurring
        // mid-`ensure_parents` after `right/a` was already verified.
        let wait_before = p.wait_epoch();
        let ok = check_parents_with(&right, row.path(1), true, |dir| {
            fs::create_dir(dir)?;
            fs::rename(right.join("a"), &parked)?;
            symlink(&outside, right.join("a"))?;
            p.toggle_pause();
            p.toggle_pause();
            Ok(())
        })
        .unwrap();
        assert!(
            ok,
            "check_parents_with already checked `right/a` before mkdir on `right/a/b`"
        );
        let wait_after = p.wait_epoch();
        assert_ne!(wait_before, wait_after);

        // Using `wait_before` (sampled BEFORE `ensure_parents`) must reject the swapped
        // ancestor symlink before creating any `.sfs_tmp` file under `outside/b`.
        let err = plan
            .stage_local_once(row, true, false, None, wait_before, &p)
            .err()
            .expect("expected symlink rejection when pause occurred during ensure_parents");
        assert!(
            format!("{err:#}").contains("链接"),
            "expected symlink rejection before staging, got: {err:#}"
        );
        assert_eq!(
            fs::read_dir(outside.join("b")).unwrap().count(),
            0,
            "outside/b must never receive .sfs_tmp files"
        );
    }

    #[test]
    fn listed_freshness_invalidates_windowed_preflight_across_fresh_checked_parents() {
        let tmp = tempfile::tempdir().unwrap();
        let left = tmp.path().join("left");
        let right = tmp.path().join("right");
        let data = tmp.path().join("data");
        fs::create_dir(&left).unwrap();
        fs::create_dir(&right).unwrap();
        fs::write(left.join("file.txt"), "payload").unwrap();

        let mut job = Job {
            mode: Mode::Mirror,
            ..Default::default()
        };
        job.pairs[0] = crate::model::Pair {
            local: crate::model::Overrides::default(),
            left: left.display().to_string(),
            right: right.display().to_string(),
        };

        let p = Progress::default();
        let mut plan = compare(job, &data, &p).unwrap();

        // Four fallback validations must hit the remote server (`GET /drive/v3/files?`),
        // while both the baseline and post-`PARENT_CACHE_TTL` fresh validations take
        // `validate_contents` with zero requests.
        let unexpected_remote = serde_json::json!({
            "incompleteSearch": false,
            "files": [remote::workspace_entry("unexpected", "file.txt")]
        })
        .to_string();
        let (server, worker) = remote::workspace_server(vec![
            ("GET /drive/v3/files?", unexpected_remote.clone()),
            ("GET /drive/v3/files?", unexpected_remote.clone()),
            ("GET /drive/v3/files?", unexpected_remote.clone()),
            ("GET /drive/v3/files?", unexpected_remote),
        ]);
        plan.pairs[0].anchors[1].server = Some(std::sync::Arc::new(server));

        let row = plan
            .rows
            .iter()
            .find(|r| r.active() && !r.is_dir())
            .expect("expected active file row");
        assert!(row.sides[1].is_none());

        // 0. Baseline: fresh `ListedFreshness` trusts `listed[1] = true` (uses `validate_contents`
        //    and makes zero HTTP calls to the mock server).
        let listed_fresh = ListedFreshness::capture(&p);
        let parents_w0 = CheckedParents::prepare_rows(&plan.pairs, &[row], &p).unwrap();
        assert!(listed_fresh.is_fresh(&p));
        assert!(parents_w0.is_fresh(&p));
        plan.validate_with_parents(
            row,
            &p,
            true,
            Some(&parents_w0),
            [false, true],
            Some(&listed_fresh),
        )
        .expect("fresh listed_fresh should take validate_contents fast path");

        // 1. Remote `ListedFreshness` MUST stay valid even after > 500 ms (`PARENT_CACHE_TTL`)
        //    has elapsed so slow WAN remote listings are never invalidated by the local-FS TTL.
        std::thread::sleep(PARENT_CACHE_TTL + Duration::from_millis(20));
        assert!(
            !parents_w0.is_fresh(&p),
            "local CheckedParents should expire after PARENT_CACHE_TTL"
        );
        let parents_after_ttl = CheckedParents::prepare_rows(&plan.pairs, &[row], &p).unwrap();
        assert!(parents_after_ttl.is_fresh(&p));
        assert!(
            listed_fresh.is_fresh(&p),
            "remote ListedFreshness must not expire against 500ms local PARENT_CACHE_TTL"
        );
        plan.validate_with_parents(
            row,
            &p,
            true,
            Some(&parents_after_ttl),
            [false, true],
            Some(&listed_fresh),
        )
        .expect("remote listed_fresh must remain valid after >500ms elapsed");

        // 2. `waiting_for_input()` (both interactive `asking` and `paused`) immediately
        //    invalidates `ListedFreshness`.
        p.decisions
            .asking
            .store(true, std::sync::atomic::Ordering::Release);
        assert!(p.waiting_for_input());
        assert!(
            !listed_fresh.is_fresh(&p),
            "ListedFreshness must be stale while prompting"
        );
        p.decisions
            .asking
            .store(false, std::sync::atomic::Ordering::Release);
        assert!(!p.waiting_for_input());
        assert!(listed_fresh.is_fresh(&p));

        p.toggle_pause();
        assert!(p.waiting_for_input());
        assert!(
            !listed_fresh.is_fresh(&p),
            "ListedFreshness must be stale while paused"
        );
        p.toggle_pause();
        assert!(!p.waiting_for_input());

        // 3. Pause/resume (`wait_epoch` bump) invalidates `ListedFreshness` even when a
        //    subsequent preflight window builds a fresh `CheckedParents`.
        let parents_w1 = CheckedParents::prepare_rows(&plan.pairs, &[row], &p).unwrap();
        assert!(
            parents_w1.is_fresh(&p),
            "subsequent window CheckedParents is fresh"
        );
        assert!(
            !listed_fresh.is_fresh(&p),
            "ListedFreshness must remain stale after wait_epoch bump"
        );
        assert!(
            plan.validate_with_parents(
                row,
                &p,
                true,
                Some(&parents_w1),
                [false, true],
                Some(&listed_fresh),
            )
            .is_err(),
            "stale ListedFreshness after pause must fall back to remote.validate even with fresh CheckedParents"
        );

        // 4. Failure (`failure_count` bump) invalidates `ListedFreshness` even when a
        //    subsequent window builds a fresh `CheckedParents`.
        let listed_before_fail = ListedFreshness::capture(&p);
        assert!(listed_before_fail.is_fresh(&p));
        p.decisions.record_failure();
        let parents_w2 = CheckedParents::prepare_rows(&plan.pairs, &[row], &p).unwrap();
        assert!(parents_w2.is_fresh(&p));
        assert!(!listed_before_fail.is_fresh(&p));
        assert!(
            plan.validate_with_parents(
                row,
                &p,
                true,
                Some(&parents_w2),
                [false, true],
                Some(&listed_before_fail),
            )
            .is_err(),
            "stale ListedFreshness after failure must fall back to remote.validate"
        );

        // 5. Retry (`retries` bump) invalidates `ListedFreshness` even when a
        //    subsequent window builds a fresh `CheckedParents`.
        let listed_before_retry = ListedFreshness::capture(&p);
        assert!(listed_before_retry.is_fresh(&p));
        p.retries.fetch_add(1, std::sync::atomic::Ordering::Release);
        let parents_w3 = CheckedParents::prepare_rows(&plan.pairs, &[row], &p).unwrap();
        assert!(parents_w3.is_fresh(&p));
        assert!(!listed_before_retry.is_fresh(&p));
        assert!(
            plan.validate_with_parents(
                row,
                &p,
                true,
                Some(&parents_w3),
                [false, true],
                Some(&listed_before_retry),
            )
            .is_err(),
            "stale ListedFreshness after retry must fall back to remote.validate"
        );

        // 6. Passing `listed_fresh: None` (non-preflight callers / stale window gate)
        //    always falls back to `validate_side_with_parents` even with fresh CheckedParents.
        assert!(
            plan.validate_with_parents(row, &p, true, Some(&parents_w3), [false, true], None)
                .is_err(),
            "None listed_fresh must fall back to remote.validate"
        );

        worker.join().unwrap();
    }

    #[test]
    fn preflight_listed_window_batches_remote_window_and_skips_local_only_pairs() {
        let tmp = tempfile::tempdir().unwrap();
        let left = tmp.path().join("left");
        let right = tmp.path().join("right");
        let data = tmp.path().join("data");
        fs::create_dir(&left).unwrap();
        fs::create_dir(&right).unwrap();
        for i in 0..4 {
            fs::write(left.join(format!("f{i}.txt")), format!("payload-{i}")).unwrap();
        }

        let mut job = Job {
            mode: Mode::Mirror,
            ..Default::default()
        };
        job.pairs[0] = crate::model::Pair {
            local: crate::model::Overrides::default(),
            left: left.display().to_string(),
            right: right.display().to_string(),
        };

        let p = Progress::default();
        let mut plan = compare(job, &data, &p).unwrap();
        let rows: Vec<&Row> = plan
            .rows
            .iter()
            .filter(|r| r.active() && !r.is_dir())
            .collect();
        assert_eq!(rows.len(), 4);

        // Local-only pair returns empty flags and `None` freshness with zero work.
        let (local_listed, local_fresh) =
            preflight_listed_window(&plan.pairs[0], &rows, &p).unwrap();
        assert!(local_listed[0].is_empty() && local_listed[1].is_empty());
        assert!(local_fresh.is_none());

        // Remote Drive pair batches the 4-row window in a single listing call and returns
        // a fresh `ListedFreshness` that invalidates on wait_epoch bump.
        let empty_remote = serde_json::json!({
            "incompleteSearch": false,
            "files": []
        })
        .to_string();
        let (server, worker) =
            remote::workspace_server(vec![("GET /drive/v3/files?", empty_remote)]);
        plan.pairs[0].anchors[1].server = Some(std::sync::Arc::new(server));

        let rows: Vec<&Row> = plan
            .rows
            .iter()
            .filter(|r| r.active() && !r.is_dir())
            .collect();
        let (listed, fresh) = preflight_listed_window(&plan.pairs[0], &rows, &p).unwrap();
        assert!(listed[0].is_empty());
        assert_eq!(listed[1], vec![true; 4]);
        let fresh = fresh.expect("remote window must return ListedFreshness");
        assert!(fresh.is_fresh(&p));

        p.bump_wait_epoch();
        assert!(
            !fresh.is_fresh(&p),
            "wait_epoch bump must immediately invalidate window ListedFreshness"
        );

        worker.join().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn recheck_stage_parents_if_waited_rejects_replaced_local_target_and_source_roots() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();

        // Case 1: Local target root renamed & replaced with a new directory at the same
        // canonical path during a pause (`wait_epoch` bump).
        {
            let left = root.join("t_left");
            let right = root.join("t_right");
            let parked = root.join("t_right_old");
            let data = root.join("t_data");
            fs::create_dir_all(left.join("sub")).unwrap();
            fs::create_dir_all(right.join("sub")).unwrap();
            fs::write(left.join("sub/file.txt"), "target-root-swap").unwrap();

            let mut job = Job {
                mode: Mode::Mirror,
                ..Default::default()
            };
            job.pairs[0] = crate::model::Pair {
                local: crate::model::Overrides::default(),
                left: left.display().to_string(),
                right: right.display().to_string(),
            };
            let p = Progress::default();
            let plan = compare(job, &data, &p).unwrap();
            let row = plan
                .rows
                .iter()
                .find(|r| r.active() && !r.is_dir())
                .expect("expected file row");
            let state = &plan.pairs[row.pair];
            let wait_before = p.wait_epoch();

            // No wait -> fast no-op.
            Plan::recheck_stage_parents_if_waited(state, row, 1, wait_before, &p).unwrap();

            // Rename & replace the target root with a fresh directory at the same canonical path.
            fs::rename(&right, &parked).unwrap();
            fs::create_dir_all(right.join("sub")).unwrap();
            assert_eq!(right.canonicalize().unwrap(), state.roots[1]);
            assert!(
                check_parents(&state.roots[1], row.path(1), false).unwrap(),
                "check_parents alone cannot detect a root replaced at the same canonical path"
            );

            p.toggle_pause();
            p.toggle_pause();

            let err = Plan::recheck_stage_parents_if_waited(state, row, 1, wait_before, &p)
                .expect_err("recheck_stage_parents_if_waited must reject replaced target root");
            assert!(
                format!("{err:#}").contains("目录或挂载卷已改变"),
                "unexpected target-root error: {err:#}"
            );

            let stage_err = plan
                .stage_local_once(row, true, false, None, wait_before, &p)
                .err()
                .expect("stage_local_once must reject replaced target root before staging");
            assert!(
                format!("{stage_err:#}").contains("目录或挂载卷已改变"),
                "unexpected stage_local_once error: {stage_err:#}"
            );
            assert_eq!(
                fs::read_dir(right.join("sub")).unwrap().count(),
                0,
                "replaced target root must never receive .sfs_tmp files"
            );
        }

        // Case 2: Local source root renamed & replaced with a new directory at the same
        // canonical path during a pause (`wait_epoch` bump).
        {
            let left = root.join("s_left");
            let right = root.join("s_right");
            let parked = root.join("s_left_old");
            let data = root.join("s_data");
            fs::create_dir_all(left.join("sub")).unwrap();
            fs::create_dir_all(right.join("sub")).unwrap();
            fs::write(left.join("sub/file.txt"), "source-root-swap").unwrap();

            let mut job = Job {
                mode: Mode::Mirror,
                ..Default::default()
            };
            job.pairs[0] = crate::model::Pair {
                local: crate::model::Overrides::default(),
                left: left.display().to_string(),
                right: right.display().to_string(),
            };
            let p = Progress::default();
            let plan = compare(job, &data, &p).unwrap();
            let row = plan
                .rows
                .iter()
                .find(|r| r.active() && !r.is_dir())
                .expect("expected file row");
            let state = &plan.pairs[row.pair];
            let wait_before = p.wait_epoch();

            // Rename & replace the source root with a fresh directory at the same canonical path.
            fs::rename(&left, &parked).unwrap();
            fs::create_dir_all(left.join("sub")).unwrap();
            fs::write(left.join("sub/file.txt"), "source-root-swap").unwrap();
            assert_eq!(left.canonicalize().unwrap(), state.roots[0]);

            p.toggle_pause();
            p.toggle_pause();

            let err = Plan::recheck_stage_parents_if_waited(state, row, 1, wait_before, &p)
                .expect_err("recheck_stage_parents_if_waited must reject replaced source root");
            assert!(
                format!("{err:#}").contains("目录或挂载卷已改变"),
                "unexpected source-root error: {err:#}"
            );

            let stage_err = plan
                .stage_local_once(row, true, false, None, wait_before, &p)
                .err()
                .expect("stage_local_once must reject replaced source root before staging");
            assert!(
                format!("{stage_err:#}").contains("目录或挂载卷已改变"),
                "unexpected stage_local_once error: {stage_err:#}"
            );
            assert_eq!(
                fs::read_dir(right.join("sub")).unwrap().count(),
                0,
                "target must not receive .sfs_tmp files after source root replacement"
            );
        }

        // Case 3: Remote source + local target: intact target succeeds after pause, while a
        // replaced local target root is still rejected.
        {
            let left = root.join("r_left");
            let right = root.join("r_right");
            let parked = root.join("r_right_old");
            let data = root.join("r_data");
            fs::create_dir_all(left.join("sub")).unwrap();
            fs::create_dir_all(right.join("sub")).unwrap();
            fs::write(left.join("sub/file.txt"), "remote-src").unwrap();

            let mut job = Job {
                mode: Mode::Mirror,
                ..Default::default()
            };
            job.pairs[0] = crate::model::Pair {
                local: crate::model::Overrides::default(),
                left: left.display().to_string(),
                right: right.display().to_string(),
            };
            let p = Progress::default();
            let mut plan = compare(job, &data, &p).unwrap();
            let (server, worker) = remote::workspace_server(vec![]);
            plan.pairs[0].anchors[0].server = Some(std::sync::Arc::new(server));

            let row = plan
                .rows
                .iter()
                .find(|r| r.active() && !r.is_dir())
                .expect("expected file row");
            let state = &plan.pairs[row.pair];
            let wait_before = p.wait_epoch();

            p.toggle_pause();
            p.toggle_pause();
            Plan::recheck_stage_parents_if_waited(state, row, 1, wait_before, &p)
                .expect("intact local target with remote source must pass after pause");

            fs::rename(&right, &parked).unwrap();
            fs::create_dir_all(right.join("sub")).unwrap();
            let err = Plan::recheck_stage_parents_if_waited(state, row, 1, wait_before, &p)
                .expect_err("replaced local target with remote source must fail");
            assert!(
                format!("{err:#}").contains("目录或挂载卷已改变"),
                "unexpected remote-source target-root error: {err:#}"
            );
            worker.join().unwrap();
        }
    }
}
