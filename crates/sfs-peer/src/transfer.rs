//! Cross-platform high-level File/Folder Transfer & Directory Sync Engine built directly on
//! the ShadowFileSync v2 pipelined `PeerSession` — powers Android <-> PC and Android <-> Android
//! transfers and directory syncs with identical reliability and line-rate performance.
use crate::client::{BatchLanes, PeerSession, PipelinedDownloadSpec, UploadFile};
use crate::fs_ops::{
    PeerStage, SecurityPolicy, apply_modified, apply_unix_mode, archive_or_trash_file,
    meta_file_id, system_time_to_sec_nsec,
};
use crate::host::{PeerHost, SimpleProgress, TransferProgress};
use crate::ignore_engine::{
    CACHE_TAG, CacheTagCheck, CompiledIgnoreFile, EnabledIgnores, IgnoreMatch, IgnoreRuleTree,
    MAX_IGNORE_FILE_BYTES, WalkIgnoreLayer, cache_signature_sha256, check_cache_tag_in_dir,
    is_valid_cache_tag_bytes,
};
use crate::platform::{
    StageFile, clear_readonly_windows, drop_page_cache, prepare_nocache_before_io,
};
use crate::sync_config::{
    HistoryPairEntry, HistoryStamp, SyncCompareMode, SyncFilterMatcher, SyncHistoryDb, SyncOptions,
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use sfs_protocol::identity::AccessScope;
use sfs_protocol::types::{
    Deletion, Filters, GROUPS, IgnoreFormat, LinkMode, Style, canonical_name,
};
use sfs_protocol::wire::*;
use sha2::{Digest as _, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering::Relaxed;
use std::time::{Duration, Instant};
use twox_hash::XxHash3_128;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SyncDirectionMode {
    /// Local -> Remote mirror (upload new/newer, optionally delete remote extras)
    MirrorUpload,
    /// Local -> Remote update (upload new/newer, never delete)
    UpdateUpload,
    /// Remote -> Local mirror (download new/newer, optionally delete local extras)
    MirrorDownload,
    /// Remote -> Local update (download new/newer, never delete)
    UpdateDownload,
    /// Two-way (newest wins on both sides; never auto-delete without history)
    TwoWay,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SyncActionKind {
    Upload,
    Download,
    DeleteRemote,
    DeleteLocal,
    MkdirRemote,
    MkdirLocal,
    Conflict,
    Skip,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SyncActionItem {
    pub rel_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_rel_path: Option<String>,
    pub action: SyncActionKind,
    pub is_dir: bool,
    pub size: u64,
    #[serde(default)]
    pub local_size: u64,
    #[serde(default)]
    pub local_exists: bool,
    pub local_mtime_sec: i64,
    pub local_mtime_nsec: u32,
    pub local_file_id: u64,
    pub remote_size: u64,
    pub remote_mtime_sec: i64,
    pub remote_mtime_nsec: u32,
    pub remote_file_id: u64,
    pub remote_exists: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conflict_reason: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SyncPreview {
    pub local_root: String,
    pub remote_root: String,
    pub mode: SyncDirectionMode,
    pub upload_count: usize,
    pub download_count: usize,
    pub delete_count: usize,
    #[serde(default)]
    pub conflict_count: usize,
    pub total_bytes: u64,
    #[serde(default)]
    pub skipped_count: usize,
    #[serde(default)]
    pub warnings: Vec<String>,
    #[serde(default)]
    pub options: SyncOptions,
    pub items: Vec<SyncActionItem>,
    #[serde(skip)]
    pub equal_entries: Vec<(String, HistoryPairEntry)>,
    #[serde(skip)]
    pub history_scope: String,
    #[serde(skip)]
    pub case_insensitive: bool,
}

/// Apply user-selected per-item action overrides (e.g. resolving conflicts or skipping specific
/// files/deletions) and recompute all preview counters in a single O(N) pass.
pub fn apply_preview_overrides(
    preview: &mut SyncPreview,
    overrides: &HashMap<String, SyncActionKind>,
) {
    if !overrides.is_empty() {
        for item in &mut preview.items {
            let Some(&wanted) = overrides.get(&item.rel_path) else {
                continue;
            };
            let valid = match wanted {
                SyncActionKind::Skip => true,
                SyncActionKind::Upload => !item.is_dir && item.local_exists,
                SyncActionKind::Download => !item.is_dir && item.remote_exists,
                SyncActionKind::DeleteLocal => item.local_exists,
                SyncActionKind::DeleteRemote => item.remote_exists,
                SyncActionKind::MkdirRemote => {
                    item.is_dir && item.local_exists && !item.remote_exists
                }
                SyncActionKind::MkdirLocal => {
                    item.is_dir && item.remote_exists && !item.local_exists
                }
                SyncActionKind::Conflict => false,
            };
            if valid {
                item.action = wanted;
                item.size = match wanted {
                    SyncActionKind::Upload | SyncActionKind::DeleteLocal => item.local_size,
                    SyncActionKind::Download | SyncActionKind::DeleteRemote => item.remote_size,
                    _ => item.size,
                };
            }
        }
    }
    let mut upload_count = 0usize;
    let mut download_count = 0usize;
    let mut delete_count = 0usize;
    let mut conflict_count = 0usize;
    let mut total_bytes = 0u64;
    for item in &preview.items {
        match item.action {
            SyncActionKind::Upload => {
                upload_count += 1;
                total_bytes = total_bytes.saturating_add(item.local_size);
            }
            SyncActionKind::Download => {
                download_count += 1;
                total_bytes = total_bytes.saturating_add(item.remote_size);
            }
            SyncActionKind::DeleteLocal | SyncActionKind::DeleteRemote => {
                delete_count += 1;
            }
            SyncActionKind::Conflict => {
                conflict_count += 1;
            }
            SyncActionKind::MkdirLocal | SyncActionKind::MkdirRemote | SyncActionKind::Skip => {}
        }
    }
    preview.upload_count = upload_count;
    preview.download_count = download_count;
    preview.delete_count = delete_count;
    preview.conflict_count = conflict_count;
    preview.total_bytes = total_bytes;
}

#[derive(Clone)]
struct SyncExecPolicy {
    deletion: Deletion,
    version_style: Style,
    version_retain: u32,
    timestamp_tag: String,
    verify: bool,
    continue_on_error: bool,
    archived_rels: Arc<std::sync::Mutex<Vec<(PathBuf, String)>>>,
    skipped_dir_dels: Arc<std::sync::Mutex<HashSet<String>>>,
    published_mtimes: Arc<std::sync::Mutex<HashMap<String, (i64, u32)>>>,
}

impl SyncExecPolicy {
    fn permanent() -> Self {
        Self {
            deletion: Deletion::Permanent,
            version_style: Style::Folder,
            version_retain: 0,
            timestamp_tag: String::new(),
            verify: false,
            continue_on_error: true,
            archived_rels: Arc::default(),
            skipped_dir_dels: Arc::default(),
            published_mtimes: Arc::default(),
        }
    }

    fn from_options(options: &SyncOptions) -> Self {
        // Match Desktop & `fs_ops::archive_and_commit` exact format `"%Y-%m-%d %H%M%S"` (space)!
        let timestamp_tag = if options.deletion == Deletion::Versions {
            chrono::Local::now().format("%Y-%m-%d %H%M%S").to_string()
        } else {
            String::new()
        };
        Self {
            deletion: options.deletion,
            version_style: options.version_style,
            version_retain: options.version_retain,
            timestamp_tag,
            verify: options.verify,
            continue_on_error: options.continue_on_error,
            archived_rels: Arc::default(),
            skipped_dir_dels: Arc::default(),
            published_mtimes: Arc::default(),
        }
    }

    fn record_archived(&self, root: &Path, rel_path: &str) {
        if self.deletion == Deletion::Versions
            && self.version_retain > 0
            && self.version_style != Style::Replace
        {
            self.archived_rels
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push((root.to_path_buf(), rel_path.to_owned()));
        }
    }

    fn record_skipped_dir_del(&self, rel: &str) {
        if !rel.is_empty() {
            self.skipped_dir_dels
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(rel.to_owned());
        }
    }

    fn record_published_mtime(&self, rel: &str, sec: i64, nsec: u32) {
        if !rel.is_empty() && (sec != 0 || nsec != 0) {
            self.published_mtimes
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(rel.to_owned(), (sec, nsec));
        }
    }

    fn prune_archived_versions(&self) {
        if self.deletion != Deletion::Versions
            || self.version_retain == 0
            || self.version_style == Style::Replace
        {
            return;
        }
        let items =
            std::mem::take(&mut *self.archived_rels.lock().unwrap_or_else(|p| p.into_inner()));
        if items.is_empty() {
            return;
        }
        let _ =
            prune_local_versions_batch(&items, self.version_style, self.version_retain as usize);
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TransferSummary {
    pub files_transferred: u64,
    pub bytes_transferred: u64,
    pub dirs_created: u64,
    pub items_deleted: u64,
    #[serde(default)]
    pub skipped_count: u64,
    #[serde(default)]
    pub warnings: Vec<String>,
}

const MAX_SUMMARY_WARNINGS: usize = 50;

/// Thread-safe bounded collector for non-fatal per-item errors (permission denied, missing file,
/// locked target, invalid filename, etc.) so one bad file never interrupts the rest of a sync!
#[derive(Default)]
struct IssueCollector {
    inner: std::sync::Mutex<(u64, Vec<String>, HashSet<String>)>,
}

impl IssueCollector {
    fn new() -> Self {
        Self::default()
    }

    fn record(&self, msg: String) {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        guard.0 += 1;
        if guard.1.len() < MAX_SUMMARY_WARNINGS {
            guard.1.push(msg);
        }
    }

    fn record_failed_rel(&self, rel: &str, msg: String) {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        guard.0 += 1;
        if !rel.is_empty() {
            guard.2.insert(rel.to_owned());
        }
        if guard.1.len() < MAX_SUMMARY_WARNINGS {
            guard.1.push(msg);
        }
    }

    fn merge_counts(&self, skipped: u64, warnings: Vec<String>) {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        guard.0 = guard.0.saturating_add(skipped);
        let rem = MAX_SUMMARY_WARNINGS.saturating_sub(guard.1.len());
        guard.1.extend(warnings.into_iter().take(rem));
    }

    fn into_parts(self) -> (u64, Vec<String>) {
        let (cnt, msgs, _) = self.inner.into_inner().unwrap_or_else(|p| p.into_inner());
        (cnt, msgs)
    }

    fn merge_into(self, summary: &mut TransferSummary) -> HashSet<String> {
        let (cnt, msgs, failed) = self.inner.into_inner().unwrap_or_else(|p| p.into_inner());
        summary.skipped_count = summary.skipped_count.saturating_add(cnt);
        let rem = MAX_SUMMARY_WARNINGS.saturating_sub(summary.warnings.len());
        summary.warnings.extend(msgs.into_iter().take(rem));
        failed
    }
}

fn is_fatal_remote_msg(msg: &str) -> bool {
    msg.starts_with("ERR_READ_ONLY:")
        || msg.starts_with("ERR_LOCK:")
        || msg.starts_with("ERR_DISK_FULL:")
        || msg.starts_with("ERR_CANCELLED:")
        || msg.starts_with("ERR_AUTH:")
}

fn has_ancestor_in(key: &str, prefixes: &HashSet<String>) -> bool {
    if prefixes.is_empty() {
        return false;
    }
    for (idx, _) in key.match_indices('/') {
        if prefixes.contains(&key[..idx]) {
            return true;
        }
    }
    false
}

fn unfiltered() -> Filters {
    Filters {
        groups: [false; GROUPS.len()],
        ..Filters::default()
    }
}

fn generate_token() -> String {
    let mut raw = [0u8; 16];
    let _ = getrandom::fill(&mut raw);
    let mut s = String::with_capacity(32);
    for b in raw {
        use std::fmt::Write as _;
        let _ = write!(s, "{b:02x}");
    }
    s
}

/// Send any selection of local files and/or folders into `remote_dir` on the connected peer.
/// Uses parallel v2 full-duplex pipelined lanes for both small and large files.
pub fn send_local_paths(
    session: &Arc<PeerSession>,
    local_paths: &[PathBuf],
    remote_dir: &str,
    overwrite: bool,
    progress: &Arc<SimpleProgress>,
) -> Result<TransferSummary> {
    ensure!(!local_paths.is_empty(), "请选择要发送的文件或文件夹");
    ensure!(
        !session.read_only.load(Relaxed),
        "对方设备当前处于只读模式，无法发送文件"
    );

    let lane_cap = session.lane_limit(6);
    session.prewarm(lane_cap);

    let mut remote_dirs: Vec<String> = Vec::new();
    let mut small_files: Vec<UploadFile> = Vec::new();
    let mut large_files: Vec<UploadFile> = Vec::new();
    let mut total_bytes = 0u64;
    let mut next_op = 0u32;

    // Probe destination metadata once (case sensitivity & existence) without scanning unrelated trees!
    let probe = session.probe_root(remote_dir)?;
    let case_insensitive = !probe.case_sensitive;
    let key_of = |rel: &str| -> String {
        if case_insensitive {
            rel.split('/')
                .map(canonical_name)
                .collect::<Vec<_>>()
                .join("/")
        } else {
            rel.to_owned()
        }
    };

    // When sending >2 items with overwrite enabled, fetch the top-level remote listing in 1 RTT
    // instead of N sequential stat_path round-trips.
    let top_remote: Option<HashMap<String, ScanEntry>> =
        if overwrite && probe.exists && probe.is_dir && local_paths.len() > 2 {
            let req = ScanTreeReq {
                root_path: remote_dir.to_owned(),
                filters: unfiltered(),
                link_mode: LinkMode::Exclude,
                need_file_id: true,
                sub_path: String::new(),
                non_recursive: true,
            };
            session
                .scan_tree(
                    &req,
                    progress.as_ref(),
                    |acc: &mut HashMap<String, ScanEntry>, batches| {
                        for b in batches {
                            for e in b.entries {
                                if e.flags
                                    & (SCAN_FLAG_SCAN_ERROR | SCAN_FLAG_SYMLINK | SCAN_FLAG_SPECIAL)
                                    != 0
                                {
                                    continue;
                                }
                                acc.insert(key_of(&e.name), e);
                            }
                        }
                        Ok(())
                    },
                )
                .ok()
        } else {
            None
        };

    // Detect colliding top-level basenames (e.g. DCIM/IMG_1.jpg + Pictures/IMG_1.jpg) up front
    let mut seen_top: HashSet<String> = HashSet::with_capacity(local_paths.len());
    let mut remote_existing: HashMap<String, FileExpectation> = HashMap::new();
    let issues = IssueCollector::new();

    for src in local_paths {
        progress.check()?;
        let meta = match fs::symlink_metadata(src) {
            Ok(m) => m,
            Err(e) => {
                issues.record(format!("跳过无法读取的本地项 {}：{e}", src.display()));
                continue;
            }
        };
        let base_name = src
            .file_name()
            .and_then(|s| s.to_str())
            .context("本地文件名无效")?
            .to_owned();
        let top_key = key_of(&base_name);
        ensure!(
            seen_top.insert(top_key.clone()),
            "选中项存在同名文件或文件夹「{base_name}」，请分批发送"
        );

        // Targeted lookup ONLY for the exact destination item(s) being uploaded
        let mut need_remote_subdir_scan = false;
        if overwrite && probe.exists && probe.is_dir {
            if let Some(ref map) = top_remote {
                if let Some(e) = map.get(&top_key) {
                    let remote_is_dir = e.flags & SCAN_FLAG_DIR != 0;
                    if meta.is_dir() && remote_is_dir {
                        need_remote_subdir_scan = true;
                    } else if meta.is_file() && !remote_is_dir {
                        remote_existing.insert(
                            top_key.clone(),
                            FileExpectation {
                                size: e.size,
                                mtime_sec: e.mtime_sec,
                                mtime_nsec: e.mtime_nsec,
                                file_id: e.file_id,
                                hash: None,
                            },
                        );
                    }
                }
            } else if let Ok(st) = session.stat_path(remote_dir, &base_name)
                && st.exists
            {
                if meta.is_dir() && st.is_dir {
                    need_remote_subdir_scan = true;
                } else if meta.is_file() && !st.is_dir {
                    remote_existing.insert(
                        top_key.clone(),
                        FileExpectation {
                            size: st.size,
                            mtime_sec: st.mtime_sec,
                            mtime_nsec: st.mtime_nsec,
                            file_id: st.file_id,
                            hash: None,
                        },
                    );
                }
            }
        }

        if meta.is_dir() {
            remote_dirs.push(base_name.clone());
            // Overlap remote subdir scan and local parallel directory walk concurrently!
            let entries = if need_remote_subdir_scan {
                let mut sub_remote = HashMap::new();
                let (loc_res, rem_res) = std::thread::scope(|s| {
                    let lh = s.spawn(|| {
                        walk_local_dir_parallel(src, &base_name, false, progress.as_ref(), &issues)
                    });
                    let rh = s.spawn(|| {
                        scan_remote_sub_map(
                            session,
                            remote_dir,
                            &base_name,
                            &key_of,
                            progress.as_ref(),
                            &mut sub_remote,
                        )
                    });
                    (
                        lh.join()
                            .map_err(|_| anyhow::anyhow!("本地扫描中断"))
                            .and_then(|r| r),
                        rh.join()
                            .map_err(|_| anyhow::anyhow!("远程扫描中断"))
                            .and_then(|r| r),
                    )
                });
                if let Err(e) = rem_res {
                    if progress.stopping() || !session.is_alive() {
                        return Err(e);
                    }
                    issues.record(format!("读取目标子目录 {base_name} 状态失败：{e:#}"));
                } else {
                    remote_existing.extend(sub_remote);
                }
                loc_res?
            } else {
                walk_local_dir_parallel(src, &base_name, false, progress.as_ref(), &issues)?
            };
            collect_walked_entries_for_upload(
                entries,
                &remote_existing,
                &key_of,
                case_insensitive,
                overwrite,
                &mut remote_dirs,
                &mut small_files,
                &mut large_files,
                &mut total_bytes,
                &mut next_op,
            )?;
        } else if meta.is_file() {
            let (sec, nsec) = system_time_to_sec_nsec(meta.modified()?);
            let target = if overwrite {
                remote_existing.get(&top_key).cloned()
            } else {
                None
            };
            let item = UploadFile {
                op_id: next_op,
                rel: base_name,
                path: src.clone(),
                source: FileExpectation {
                    size: meta.len(),
                    mtime_sec: sec,
                    mtime_nsec: nsec,
                    file_id: meta_file_id(&meta),
                    hash: None,
                },
                target,
                staged: false,
            };
            next_op += 1;
            total_bytes = total_bytes.saturating_add(meta.len());
            if meta.len() <= SMALL_FILE_THRESHOLD {
                small_files.push(item);
            } else {
                large_files.push(item);
            }
        }
    }

    // Sort and dedup remote directories before setting `items_total` so mkdir progress
    // counted by `chunked_batch_mkdir` never exceeds `items_total`.
    remote_dirs.sort_by_key(|d| (d.matches('/').count(), d.clone()));
    remote_dirs.dedup();
    let total_items = (small_files.len() + large_files.len() + remote_dirs.len()) as u64;
    progress.items_total.store(total_items, Relaxed);
    progress.bytes_total.store(total_bytes, Relaxed);

    // Always acquire remote directory writer lock (server creates root dir if missing)
    let lock_id = Some(
        session
            .acquire_lock(remote_dir)
            .context("目标远程目录正被其他同步任务占用，请稍后重试")?,
    );
    let run = (|| -> Result<TransferSummary> {
        let mut summary = TransferSummary::default();

        // 1. Create remote directories in depth order in chunked RPCs (<= 4096 items / 2 MiB)
        let perm_policy = SyncExecPolicy::permanent();
        summary.dirs_created += chunked_batch_mkdir(
            session,
            remote_dir,
            &remote_dirs,
            &perm_policy,
            progress.as_ref(),
            &issues,
        )?;

        // 2. Upload small & large files concurrently over v2 pipelined lanes!
        let abort = std::sync::atomic::AtomicBool::new(false);
        let root_err: std::sync::Mutex<Option<anyhow::Error>> = std::sync::Mutex::new(None);
        let up_res = upload_batches(
            session,
            remote_dir,
            &mut small_files,
            &mut large_files,
            lane_cap,
            0,
            &perm_policy,
            progress,
            &abort,
            &root_err,
            &issues,
            &mut summary,
        );
        if let Some(err) = root_err.into_inner().unwrap_or_else(|p| p.into_inner()) {
            return Err(err);
        }
        up_res?;

        session.flush_volumes(vec![remote_dir.to_owned()])?;
        issues.merge_into(&mut summary);
        Ok(summary)
    })();

    if let Some(id) = lock_id {
        session.release_lock(id);
    }
    run
}

/// Download selected remote files and/or folders from `remote_root` into `local_dir`.
pub fn receive_remote_paths(
    session: &Arc<PeerSession>,
    remote_root: &str,
    remote_rel_paths: &[String],
    local_dir: &Path,
    host: &dyn PeerHost,
    progress: &Arc<SimpleProgress>,
) -> Result<TransferSummary> {
    ensure!(
        !remote_rel_paths.is_empty(),
        "请选择要下载的远程文件或文件夹"
    );
    let init_policy_epoch = session.policy_epoch.load(Relaxed);
    let probe = session.probe_root(remote_root)?;
    ensure!(
        probe.exists && probe.is_dir,
        "远程目录不存在或不是文件夹：{remote_root}"
    );
    fs::create_dir_all(local_dir)?;

    let lane_cap = session.lane_limit(6);
    session.prewarm(lane_cap);

    let local_case_insensitive = !host.root_capabilities(local_dir).case_sensitive;
    let local_key_of = |rel: &str| -> String {
        if local_case_insensitive {
            rel.split('/')
                .map(canonical_name)
                .collect::<Vec<_>>()
                .join("/")
        } else {
            rel.to_owned()
        }
    };
    let mut seen_local_keys: HashMap<String, String> = HashMap::new();
    let mut check_local_collision = |rel: &str| -> Result<()> {
        if local_case_insensitive {
            let k = local_key_of(rel);
            if let Some(prev) = seen_local_keys.get(&k)
                && prev != rel
            {
                bail!(
                    "检测到大小写同名冲突：「{prev}」与「{rel}」，当前设备文件系统不区分大小写，请先重命名后再下载"
                );
            }
            seen_local_keys.insert(k, rel.to_owned());
        }
        Ok(())
    };

    let mut local_dirs: Vec<String> = Vec::new();
    let mut small_files: Vec<SmallDownloadItem> = Vec::new();
    let mut large_files: Vec<LargeDownloadItem> = Vec::new();
    let mut total_bytes = 0u64;
    let mut next_op = 0u32;

    // When downloading >2 single-segment items from the same folder, fetch their stats in 1 RTT
    // via a non-recursive ScanTree instead of N sequential stat_path round-trips.
    let all_top_level = remote_rel_paths.len() > 2
        && remote_rel_paths
            .iter()
            .all(|r| !r.trim_matches('/').contains('/'));
    let top_entries: Option<HashMap<String, ScanEntry>> = if all_top_level {
        let req = ScanTreeReq {
            root_path: remote_root.to_owned(),
            filters: unfiltered(),
            link_mode: LinkMode::Exclude,
            need_file_id: true,
            sub_path: String::new(),
            non_recursive: true,
        };
        Some(session.scan_tree(
            &req,
            progress.as_ref(),
            |acc: &mut HashMap<String, ScanEntry>, batches| {
                for b in batches {
                    for e in b.entries {
                        if e.flags & (SCAN_FLAG_SCAN_ERROR | SCAN_FLAG_SYMLINK | SCAN_FLAG_SPECIAL)
                            != 0
                        {
                            continue;
                        }
                        acc.insert(e.name.clone(), e);
                    }
                }
                Ok(())
            },
        )?)
    } else {
        None
    };

    let issues = IssueCollector::new();
    // Deduplicate exact and nested paths (e.g. `["a", "a/b.txt"]`) shortest-first so
    // `a/b.txt` is never downloaded twice in parallel to the same destination.
    let mut normalized_inputs: Vec<(String, String)> = remote_rel_paths
        .iter()
        .filter_map(|r| {
            let clean = r.trim_matches('/').to_owned();
            (!clean.is_empty()).then(|| {
                let k = local_key_of(&clean);
                (k, clean)
            })
        })
        .collect();
    normalized_inputs.sort_by(|a, b| {
        a.0.matches('/')
            .count()
            .cmp(&b.0.matches('/').count())
            .then_with(|| a.0.cmp(&b.0))
    });
    let mut deduped_rel_paths: Vec<String> = Vec::with_capacity(normalized_inputs.len());
    let mut seen_input_keys: HashSet<String> = HashSet::new();
    for (k, clean) in normalized_inputs {
        if seen_input_keys.contains(&k) || has_ancestor_in(&k, &seen_input_keys) {
            continue;
        }
        seen_input_keys.insert(k);
        deduped_rel_paths.push(clean);
    }

    for clean_rel in deduped_rel_paths {
        progress.check()?;
        let st = if let Some(e) = top_entries.as_ref().and_then(|m| m.get(&clean_rel)) {
            StatPathResp {
                exists: true,
                is_dir: e.flags & SCAN_FLAG_DIR != 0,
                is_symlink: false,
                size: e.size,
                mtime_sec: e.mtime_sec,
                mtime_nsec: e.mtime_nsec,
                file_id: e.file_id,
                link_target: None,
            }
        } else {
            match session.stat_path(remote_root, &clean_rel) {
                Ok(st) => st,
                Err(e) => {
                    let msg = format!("{e:#}");
                    if session.policy_epoch.load(Relaxed) != init_policy_epoch {
                        let _ = session.probe_root(remote_root)?;
                    }
                    if !progress.stopping() && session.is_alive() && !is_fatal_remote_msg(&msg) {
                        issues.record(format!("跳过不可读远程项 {clean_rel}：{msg}"));
                        continue;
                    }
                    return Err(e);
                }
            }
        };
        if !st.exists || st.is_symlink {
            continue;
        }
        check_local_collision(&clean_rel)?;
        if st.is_dir {
            local_dirs.push(clean_rel.clone());
            let req = ScanTreeReq {
                root_path: remote_root.to_owned(),
                filters: unfiltered(),
                link_mode: LinkMode::Exclude,
                need_file_id: true,
                sub_path: clean_rel.clone(),
                non_recursive: false,
            };
            #[derive(Default)]
            struct ScanAcc {
                dirs: Vec<String>,
                small: Vec<(String, u64, i64, u32, u64)>,
                large: Vec<LargeDownloadItem>,
                total_bytes: u64,
            }
            let acc: ScanAcc =
                session.scan_tree(&req, progress.as_ref(), |acc: &mut ScanAcc, batches| {
                    for b in batches {
                        for e in b.entries {
                            let full_rel = if b.rel_path.is_empty() {
                                e.name
                            } else if e.name.is_empty() {
                                b.rel_path.clone()
                            } else {
                                format!("{}/{}", b.rel_path, e.name)
                            };
                            if e.flags & SCAN_FLAG_SCAN_ERROR != 0 {
                                let label = if full_rel.is_empty() {
                                    clean_rel.as_str()
                                } else {
                                    full_rel.as_str()
                                };
                                issues.record(format!(
                                    "跳过不可读远程项 {label}（{}）",
                                    e.reason.as_deref().unwrap_or("无读取权限或 I/O 错误")
                                ));
                                continue;
                            }
                            if e.flags & (SCAN_FLAG_SYMLINK | SCAN_FLAG_SPECIAL) != 0 {
                                continue;
                            }
                            if e.flags & SCAN_FLAG_DIR != 0 {
                                acc.dirs.push(full_rel);
                            } else {
                                acc.total_bytes = acc.total_bytes.saturating_add(e.size);
                                if e.size <= SMALL_FILE_THRESHOLD {
                                    acc.small.push((
                                        full_rel,
                                        e.size,
                                        e.mtime_sec,
                                        e.mtime_nsec,
                                        e.file_id,
                                    ));
                                } else {
                                    acc.large.push(LargeDownloadItem {
                                        remote_rel: full_rel.clone(),
                                        local_rel: full_rel,
                                        size: e.size,
                                        expected_remote: FileExpectation {
                                            size: e.size,
                                            mtime_sec: e.mtime_sec,
                                            mtime_nsec: e.mtime_nsec,
                                            file_id: e.file_id,
                                            hash: None,
                                        },
                                        expected_local: None,
                                    });
                                }
                            }
                        }
                    }
                    Ok(())
                })?;
            for d in &acc.dirs {
                check_local_collision(d)?;
            }
            local_dirs.extend(acc.dirs);
            total_bytes = total_bytes.saturating_add(acc.total_bytes);
            for (rel_path, size, mtime_sec, mtime_nsec, fid) in acc.small {
                check_local_collision(&rel_path)?;
                small_files.push(SmallDownloadItem {
                    op_id: next_op,
                    remote_rel: rel_path.clone(),
                    local_rel: rel_path,
                    size,
                    remote_mtime_sec: mtime_sec,
                    remote_mtime_nsec: mtime_nsec,
                    remote_file_id: fid,
                    check_remote_mtime: false,
                    expected_local: None,
                });
                next_op += 1;
            }
            for item in acc.large {
                check_local_collision(&item.local_rel)?;
                large_files.push(item);
            }
        } else {
            total_bytes = total_bytes.saturating_add(st.size);
            if st.size <= SMALL_FILE_THRESHOLD {
                small_files.push(SmallDownloadItem {
                    op_id: next_op,
                    remote_rel: clean_rel.clone(),
                    local_rel: clean_rel,
                    size: st.size,
                    remote_mtime_sec: st.mtime_sec,
                    remote_mtime_nsec: st.mtime_nsec,
                    remote_file_id: st.file_id,
                    check_remote_mtime: false,
                    expected_local: None,
                });
                next_op += 1;
            } else {
                large_files.push(LargeDownloadItem {
                    remote_rel: clean_rel.clone(),
                    local_rel: clean_rel,
                    size: st.size,
                    expected_remote: FileExpectation {
                        size: st.size,
                        mtime_sec: st.mtime_sec,
                        mtime_nsec: st.mtime_nsec,
                        file_id: st.file_id,
                        hash: None,
                    },
                    expected_local: None,
                });
            }
        }
    }

    local_dirs.sort_by_key(|d| (d.matches('/').count(), d.clone()));
    local_dirs.dedup();
    let total_items = (small_files.len() + large_files.len() + local_dirs.len()) as u64;
    progress.items_total.store(total_items, Relaxed);
    progress.bytes_total.store(total_bytes, Relaxed);

    let mut summary = TransferSummary::default();
    for d in &local_dirs {
        progress.check()?;
        match create_dir_all_nofollow(local_dir, d) {
            Ok(_) => summary.dirs_created += 1,
            Err(e) if !progress.stopping() && !crate::platform::is_disk_full_error(&e) => {
                issues.record(format!("跳过创建本地目录 {d}：{e:#}"));
            }
            Err(e) => return Err(e),
        }
        progress.items_done.fetch_add(1, Relaxed);
    }

    let abort = std::sync::atomic::AtomicBool::new(false);
    let root_err: std::sync::Mutex<Option<anyhow::Error>> = std::sync::Mutex::new(None);
    let dl_res = download_batches(
        session,
        remote_root,
        local_dir,
        &small_files,
        &large_files,
        lane_cap,
        0,
        &SyncExecPolicy::permanent(),
        host,
        progress,
        &abort,
        &root_err,
        &issues,
        &mut summary,
    );
    if let Some(err) = root_err.into_inner().unwrap_or_else(|p| p.into_inner()) {
        return Err(err);
    }
    dl_res?;
    issues.merge_into(&mut summary);

    Ok(summary)
}

/// Compare `local_dir` and `remote_dir` using parallel local walk + single-RPC remote `ScanTree`.
pub fn preview_dir_sync(
    session: &Arc<PeerSession>,
    local_dir: &Path,
    remote_dir: &str,
    mode: SyncDirectionMode,
    progress: &Arc<SimpleProgress>,
) -> Result<SyncPreview> {
    preview_dir_sync_with_options(
        session,
        local_dir,
        remote_dir,
        SyncOptions::basic(mode),
        None,
        progress,
    )
}

/// Desktop-parity remote directory comparison supporting filters, Time/Size/Content comparison,
/// and two-way sync history for deletion propagation and conflict detection.
pub fn preview_dir_sync_with_options(
    session: &Arc<PeerSession>,
    local_dir: &Path,
    remote_dir: &str,
    options: SyncOptions,
    history_dir: Option<&Path>,
    progress: &Arc<SimpleProgress>,
) -> Result<SyncPreview> {
    ensure!(
        local_dir.is_dir(),
        "本地目录不存在：{}",
        local_dir.display()
    );
    let probe = session.probe_root(remote_dir)?;
    let local_caps = crate::fs_ops::detect_root_capabilities(local_dir);
    let case_insensitive = !probe.case_sensitive || !local_caps.case_sensitive;
    let time_tolerance_sec: i64 = if options.tolerance_sec > 0 {
        i64::from(options.tolerance_sec)
    } else if probe
        .mtime_granularity_ns
        .max(local_caps.mtime_granularity_ns)
        >= 1_000_000_000
        || cfg!(any(target_os = "android", target_os = "ios"))
    {
        2
    } else {
        1
    };

    let matcher = SyncFilterMatcher::from_filters(&options.filters, case_insensitive);
    let filter_opt = (!matcher.is_empty()).then_some(&matcher);
    let enabled_ignores = EnabledIgnores::from_filters(&options.filters);
    let cache_sig_sha = cache_signature_sha256();

    progress.local_scanned.store(0, Relaxed);
    progress.remote_scanned.store(0, Relaxed);
    progress.set_stage("scanning");
    progress.set_current("");

    let norm_key = |rel: &str| -> String {
        if case_insensitive {
            rel.split('/')
                .map(canonical_name)
                .collect::<Vec<_>>()
                .join("/")
        } else {
            rel.to_owned()
        }
    };

    #[derive(Default)]
    struct RemoteScanAcc {
        map: BTreeMap<String, SyncLocalEntry>,
        scanned: u64,
        dir_tick: u64,
        cache_dirs: Vec<String>,
        rule_files: Vec<RemoteRuleCandidate>,
        unreadable_prefixes: HashSet<String>,
        unreadable_keys: HashSet<String>,
        skipped_count: u64,
        warnings: Vec<String>,
    }

    let scan_issues = IssueCollector::new();
    let unreadable_prefixes: std::sync::Mutex<HashSet<String>> = std::sync::Mutex::default();
    let unreadable_keys: std::sync::Mutex<HashSet<String>> = std::sync::Mutex::default();
    let local_ignores = std::sync::Mutex::new(CollectedLocalIgnores::default());
    let scan_abort = std::sync::atomic::AtomicBool::new(false);

    let (local_res, remote_res) = std::thread::scope(|s| {
        let issues_loc = &scan_issues;
        let prefixes_loc = &unreadable_prefixes;
        let keys_loc = &unreadable_keys;
        let ignores_loc = &local_ignores;
        let enabled_loc = &enabled_ignores;
        let abort_loc = &scan_abort;
        let local_h = s.spawn(move || -> Result<BTreeMap<String, SyncLocalEntry>> {
            let mut map: BTreeMap<String, SyncLocalEntry> = BTreeMap::new();
            let res = walk_local_sync_into_map(
                local_dir,
                "",
                &norm_key,
                filter_opt,
                enabled_loc,
                ignores_loc,
                case_insensitive,
                false,
                &mut map,
                progress.as_ref(),
                abort_loc,
                prefixes_loc,
                keys_loc,
                issues_loc,
            );
            if res.is_err() {
                abort_loc.store(true, std::sync::atomic::Ordering::Release);
            }
            res?;
            Ok(map)
        });
        let enabled_rem = &enabled_ignores;
        let abort_rem = &scan_abort;
        let req_filters = options.filters.clone();
        let remote_h = s.spawn(move || -> Result<RemoteScanAcc> {
            if !probe.exists {
                return Ok(RemoteScanAcc::default());
            }
            let req = ScanTreeReq {
                root_path: remote_dir.to_owned(),
                filters: req_filters,
                link_mode: LinkMode::Exclude,
                need_file_id: true,
                sub_path: String::new(),
                non_recursive: false,
            };
            let gp = crate::host::GroupAbortProgress::new(progress.as_ref(), abort_rem);
            let res: Result<RemoteScanAcc> = session.scan_tree(
                &req,
                &gp,
                |acc: &mut RemoteScanAcc, batches| {
                    for b in batches {
                        acc.dir_tick += 1;
                        acc.scanned += b.entries.len() as u64;
                        progress.remote_scanned.store(acc.scanned, Relaxed);
                        if acc.dir_tick % 16 == 1 && !b.rel_path.is_empty() {
                            progress.set_current(b.rel_path.clone());
                        }
                        if !enabled_rem.is_empty() {
                            let mut seen_rule_names: HashSet<&str> = HashSet::new();
                            for (rule_name, rule_hash) in &b.rules {
                                if rule_name == CACHE_TAG && enabled_rem.cache_tag {
                                    seen_rule_names.insert(CACHE_TAG);
                                    if *rule_hash == cache_sig_sha {
                                        acc.cache_dirs.push(b.rel_path.clone());
                                    }
                                } else if let Some((spec_name, format)) =
                                    enabled_rem.lookup_ignore(rule_name)
                                {
                                    seen_rule_names.insert(spec_name);
                                    let file_size = b
                                        .entries
                                        .iter()
                                        .find(|e| e.name == spec_name && (e.flags & SCAN_FLAG_DIR == 0))
                                        .map(|e| e.size)
                                        .unwrap_or(0);
                                    // Record even when `file_size == 0` here because a chunked
                                    // directory may emit the rule file entry in another chunk;
                                    // final size lookup & bounds check run after `scan_tree`.
                                    acc.rule_files.push(RemoteRuleCandidate {
                                        dir_rel: b.rel_path.clone(),
                                        name: spec_name,
                                        format: Some(format),
                                        sha256: Some(*rule_hash),
                                        size: file_size,
                                    });
                                }
                            }
                            // Inspect entries directly for any rule file omitted from `b.rules`
                            // (e.g. >2 MiB ignore files, unreadable sibling rules, or servers that
                            // don't populate `b.rules`) so oversized/unreadable rules ALWAYS protect
                            // their directory instead of being silently dropped!
                            for e in &b.entries {
                                if e.flags
                                    & (SCAN_FLAG_DIR
                                        | SCAN_FLAG_SYMLINK
                                        | SCAN_FLAG_SPECIAL
                                        | SCAN_FLAG_SCAN_ERROR)
                                    != 0
                                {
                                    continue;
                                }
                                if e.name == CACHE_TAG
                                    && enabled_rem.cache_tag
                                    && e.size >= 43
                                    && !seen_rule_names.contains(CACHE_TAG)
                                {
                                    acc.rule_files.push(RemoteRuleCandidate {
                                        dir_rel: b.rel_path.clone(),
                                        name: CACHE_TAG,
                                        format: None,
                                        sha256: None,
                                        size: e.size,
                                    });
                                } else if let Some((spec_name, format)) =
                                    enabled_rem.lookup_ignore(&e.name)
                                    && e.size > 0
                                    && !seen_rule_names.contains(spec_name)
                                {
                                    acc.rule_files.push(RemoteRuleCandidate {
                                        dir_rel: b.rel_path.clone(),
                                        name: spec_name,
                                        format: Some(format),
                                        sha256: None,
                                        size: e.size,
                                    });
                                }
                            }
                        }
                        for e in b.entries {
                            let rel = if b.rel_path.is_empty() {
                                e.name
                            } else if e.name.is_empty() {
                                b.rel_path.clone()
                            } else {
                                format!("{}/{}", b.rel_path, e.name)
                            };
                            if e.flags & SCAN_FLAG_SCAN_ERROR != 0 {
                                let reason =
                                    e.reason.as_deref().unwrap_or("无读取权限或 I/O 错误");
                                // Root directory itself failed: fatal (cannot compare an unreadable root).
                                if rel.is_empty() && b.rel_path.is_empty() {
                                    bail!("远程根目录无法读取：{reason}");
                                }
                                let target_rel = if rel.is_empty() {
                                    b.rel_path.as_str()
                                } else {
                                    rel.as_str()
                                };
                                if target_rel
                                    .split('/')
                                    .any(crate::fs_ops::is_internal_sync_name)
                                    || filter_opt.is_some_and(|f| f.is_dir_excluded(target_rel))
                                {
                                    continue;
                                }
                                let key = norm_key(target_rel);
                                // Protect BOTH the item itself and any subtree underneath from
                                // partial upload/download or destructive Mirror deletions!
                                acc.unreadable_prefixes.insert(key.clone());
                                acc.unreadable_keys.insert(key);
                                acc.skipped_count += 1;
                                if acc.warnings.len() < MAX_SUMMARY_WARNINGS {
                                    acc.warnings.push(format!(
                                        "远程跳过不可读项目 {target_rel}：{reason}"
                                    ));
                                }
                                continue;
                            }
                            if e.flags & (SCAN_FLAG_SYMLINK | SCAN_FLAG_SPECIAL) != 0 {
                                continue;
                            }
                            if rel.split('/').any(crate::fs_ops::is_internal_sync_name) {
                                continue;
                            }
                            let is_dir = e.flags & SCAN_FLAG_DIR != 0;
                            if let Some(f) = filter_opt {
                                if is_dir {
                                    if f.is_dir_excluded(&rel) {
                                        continue;
                                    }
                                } else if !f.accepts_file(&rel, e.size, e.mtime_sec) {
                                    continue;
                                }
                            }
                            let key = norm_key(&rel);
                            if let Some(prev) = acc.map.get(&key) {
                                bail!(
                                    "远程目录存在大小写同名冲突：「{}」与「{}」，当前文件系统不区分大小写，请先重命名后再同步",
                                    prev.rel,
                                    rel
                                );
                            }
                            acc.map.insert(
                                key,
                                SyncLocalEntry {
                                    rel,
                                    is_dir,
                                    size: e.size,
                                    mtime_sec: e.mtime_sec,
                                    mtime_nsec: e.mtime_nsec,
                                    file_id: e.file_id,
                                },
                            );
                        }
                    }
                    Ok(())
                },
            );
            match &res {
                Ok(acc) => progress.remote_scanned.store(acc.scanned, Relaxed),
                Err(_) => abort_rem.store(true, std::sync::atomic::Ordering::Release),
            }
            res
        });
        (
            local_h
                .join()
                .map_err(|_| anyhow::anyhow!("本地扫描中断"))
                .and_then(|r| r),
            remote_h
                .join()
                .map_err(|_| anyhow::anyhow!("远程扫描中断"))
                .and_then(|r| r),
        )
    });

    let mut local_map = local_res?;
    let remote_acc = remote_res?;
    let mut remote_map = remote_acc.map;
    if !remote_acc.unreadable_prefixes.is_empty() {
        unreadable_prefixes
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .extend(remote_acc.unreadable_prefixes);
    }
    if !remote_acc.unreadable_keys.is_empty() {
        unreadable_keys
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .extend(remote_acc.unreadable_keys);
    }
    if remote_acc.skipped_count > 0 || !remote_acc.warnings.is_empty() {
        scan_issues.merge_counts(remote_acc.skipped_count, remote_acc.warnings);
    }

    let protect_rule_dir = |dir_rel: &str, msg: String| -> Result<()> {
        if dir_rel.is_empty() {
            bail!("{msg}");
        }
        let key = norm_key(dir_rel);
        unreadable_prefixes
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(key.clone());
        unreadable_keys
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(key);
        scan_issues.record(msg);
        Ok(())
    };

    if !enabled_ignores.is_empty() {
        let local_collected = local_ignores
            .into_inner()
            .unwrap_or_else(|p| p.into_inner());
        let rem_cache = remote_acc.cache_dirs;
        let rem_candidates = remote_acc.rule_files;

        let mut left_tree = IgnoreRuleTree::new(case_insensitive);
        let mut local_by_hash: HashMap<(String, &'static str, [u8; 32]), &[u8]> = HashMap::new();
        for d in &local_collected.cache_tagged_dirs {
            left_tree.mark_cache_tagged_dir(d);
        }
        for entry in &local_collected.ignore_files {
            if let Err(e) =
                left_tree.add_ignore_bytes(&entry.dir_rel, entry.name, entry.format, &entry.bytes)
            {
                protect_rule_dir(
                    &entry.dir_rel,
                    format!(
                        "本地忽略文件 {}/{} 解析失败：{e:#}",
                        entry.dir_rel, entry.name
                    ),
                )?;
                continue;
            }
            local_by_hash.insert(
                (entry.dir_rel.clone(), entry.name, entry.sha256),
                entry.bytes.as_slice(),
            );
        }

        let mut right_tree = IgnoreRuleTree::new(case_insensitive);
        for d in rem_cache {
            right_tree.mark_cache_tagged_dir(&d);
        }
        // Deduplicate `(dir_rel, name)` across chunks and resolve sizes from `remote_map`.
        let mut seen_rem_rules: HashSet<(String, &'static str)> = HashSet::new();
        let mut need_fetch: Vec<RemoteRuleCandidate> = Vec::new();
        for mut cand in rem_candidates {
            if !seen_rem_rules.insert((cand.dir_rel.clone(), cand.name)) {
                continue;
            }
            let rel_rule = if cand.dir_rel.is_empty() {
                cand.name.to_owned()
            } else {
                format!("{}/{}", cand.dir_rel, cand.name)
            };
            if cand.size == 0
                && let Some(e) = remote_map.get(&norm_key(&rel_rule))
                && !e.is_dir
            {
                cand.size = e.size;
            }
            if cand.size == 0 {
                continue;
            }
            if cand.size > MAX_IGNORE_FILE_BYTES {
                protect_rule_dir(
                    &cand.dir_rel,
                    format!("远程忽略文件 {rel_rule} 超过 2 MiB 限制，已保护该目录跳过"),
                )?;
                continue;
            }
            if let (Some(fmt), Some(sha)) = (cand.format, cand.sha256)
                && let Some(local_bytes) =
                    local_by_hash.get(&(cand.dir_rel.clone(), cand.name, sha))
            {
                // Identical ignore file on both sides -> 0 network round-trips!
                if let Err(e) =
                    right_tree.add_ignore_bytes(&cand.dir_rel, cand.name, fmt, local_bytes)
                {
                    protect_rule_dir(
                        &cand.dir_rel,
                        format!("远程忽略文件 {rel_rule} 解析失败：{e:#}"),
                    )?;
                }
                continue;
            }
            need_fetch.push(cand);
        }
        if !need_fetch.is_empty() {
            progress.set_stage("rules");
            let fetch_specs: Vec<(u32, String, u64, u64)> = need_fetch
                .iter()
                .enumerate()
                .map(|(idx, c)| {
                    let rel = if c.dir_rel.is_empty() {
                        c.name.to_owned()
                    } else {
                        format!("{}/{}", c.dir_rel, c.name)
                    };
                    (idx as u32, rel, c.size, 0)
                })
                .collect();
            let fetched: std::sync::Mutex<Vec<(u32, Vec<u8>)>> = std::sync::Mutex::default();
            let failed_fetches: std::sync::Mutex<Vec<(u32, String)>> = std::sync::Mutex::default();
            session.stream_get_small_files_resilient(
                remote_dir,
                &fetch_specs,
                BatchLanes::only(1),
                progress.as_ref(),
                &|op_id, err| {
                    failed_fetches
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .push((op_id, err));
                },
                &|incoming| {
                    let mut g = fetched.lock().unwrap_or_else(|p| p.into_inner());
                    for (_space, f) in incoming {
                        g.push((f.op_id, f.data().to_vec()));
                    }
                    Ok(())
                },
            )?;
            for (op_id, err) in failed_fetches
                .into_inner()
                .unwrap_or_else(|p| p.into_inner())
            {
                if let Some(cand) = need_fetch.get(op_id as usize) {
                    protect_rule_dir(
                        &cand.dir_rel,
                        format!(
                            "读取远程忽略文件 {}/{} 失败：{err}",
                            cand.dir_rel, cand.name
                        ),
                    )?;
                }
            }
            for (op_id, bytes) in fetched.into_inner().unwrap_or_else(|p| p.into_inner()) {
                if let Some(cand) = need_fetch.get(op_id as usize) {
                    if let Some(fmt) = cand.format {
                        if let Err(e) =
                            right_tree.add_ignore_bytes(&cand.dir_rel, cand.name, fmt, &bytes)
                        {
                            protect_rule_dir(
                                &cand.dir_rel,
                                format!(
                                    "远程忽略文件 {}/{} 解析失败：{e:#}",
                                    cand.dir_rel, cand.name
                                ),
                            )?;
                        }
                    } else if cand.name == CACHE_TAG && is_valid_cache_tag_bytes(&bytes) {
                        right_tree.mark_cache_tagged_dir(&cand.dir_rel);
                    }
                }
            }
        }
        apply_two_sided_ignores(&mut local_map, &mut remote_map, &left_tree, &right_tree);
    }

    if matcher.has_file_only_restrictions() {
        prune_empty_dirs_in_map(&mut local_map);
        prune_empty_dirs_in_map(&mut remote_map);
    }
    let unreadable_prefixes: HashSet<String> = unreadable_prefixes
        .into_inner()
        .unwrap_or_else(|p| p.into_inner());
    let mut unreadable_keys: HashSet<String> = unreadable_keys
        .into_inner()
        .unwrap_or_else(|p| p.into_inner());

    let same_content_keys = if options.compare == SyncCompareMode::Content {
        progress.set_stage("hashing");
        compare_content_remote(
            session,
            local_dir,
            remote_dir,
            &local_map,
            &remote_map,
            &unreadable_prefixes,
            &mut unreadable_keys,
            &scan_issues,
            progress.as_ref(),
        )?
    } else {
        HashSet::new()
    };
    let (scan_skipped, scan_warnings) = scan_issues.into_parts();

    progress.set_stage("diffing");

    let local_root_str = local_dir.to_string_lossy().into_owned();
    let history_scope = session.device_id.clone();
    let history_db = if options.mode == SyncDirectionMode::TwoWay && options.use_history {
        history_dir.map(|dir| {
            let p = SyncHistoryDb::pair_file_path(dir, &history_scope, &local_root_str, remote_dir);
            SyncHistoryDb::load(&p)
        })
    } else {
        None
    };

    Ok(diff_sync_maps(
        local_root_str,
        remote_dir.to_owned(),
        history_scope,
        options,
        case_insensitive,
        time_tolerance_sec,
        &local_map,
        &remote_map,
        &same_content_keys,
        history_db.as_ref(),
        &unreadable_prefixes,
        &unreadable_keys,
        scan_skipped as usize,
        scan_warnings,
    ))
}

fn validate_distinct_non_overlapping_dirs(left_dir: &Path, right_dir: &Path) -> Result<()> {
    ensure!(left_dir.is_dir(), "左侧目录不存在：{}", left_dir.display());
    ensure!(
        right_dir.is_dir(),
        "右侧目录不存在：{}",
        right_dir.display()
    );
    let left_canon = fs::canonicalize(left_dir)
        .with_context(|| format!("无法解析左侧目录路径：{}", left_dir.display()))?;
    let right_canon = fs::canonicalize(right_dir)
        .with_context(|| format!("无法解析右侧目录路径：{}", right_dir.display()))?;
    ensure!(
        left_canon != right_canon,
        "左侧与右侧不能是同一个文件夹，请选择两个不同的目录"
    );
    ensure!(
        !crate::fs_ops::path_starts_with_os(&left_canon, &right_canon)
            && !crate::fs_ops::path_starts_with_os(&right_canon, &left_canon),
        "不能同步相互包含的父子文件夹，请选择互不包含的两个目录"
    );
    Ok(())
}

/// Compare two local directories offline using parallel filesystem walks and the same
/// deterministic diff & unreadable-subtree protection used by remote directory sync.
pub fn preview_local_dir_sync(
    left_dir: &Path,
    right_dir: &Path,
    mode: SyncDirectionMode,
    progress: &Arc<SimpleProgress>,
) -> Result<SyncPreview> {
    preview_local_dir_sync_with_options(
        left_dir,
        right_dir,
        SyncOptions::basic(mode),
        None,
        progress,
    )
}

/// Desktop-parity offline local-to-local directory comparison supporting filters,
/// Time/Size/Content comparison, and two-way sync history.
pub fn preview_local_dir_sync_with_options(
    left_dir: &Path,
    right_dir: &Path,
    options: SyncOptions,
    history_dir: Option<&Path>,
    progress: &Arc<SimpleProgress>,
) -> Result<SyncPreview> {
    validate_distinct_non_overlapping_dirs(left_dir, right_dir)?;
    let left_caps = crate::fs_ops::detect_root_capabilities(left_dir);
    let right_caps = crate::fs_ops::detect_root_capabilities(right_dir);
    let case_insensitive = !left_caps.case_sensitive || !right_caps.case_sensitive;
    let time_tolerance_sec: i64 = if options.tolerance_sec > 0 {
        i64::from(options.tolerance_sec)
    } else if left_caps
        .mtime_granularity_ns
        .max(right_caps.mtime_granularity_ns)
        >= 1_000_000_000
        || cfg!(any(target_os = "android", target_os = "ios"))
    {
        2
    } else {
        1
    };

    let matcher = SyncFilterMatcher::from_filters(&options.filters, case_insensitive);
    let filter_opt = (!matcher.is_empty()).then_some(&matcher);
    let enabled_ignores = EnabledIgnores::from_filters(&options.filters);

    progress.local_scanned.store(0, Relaxed);
    progress.remote_scanned.store(0, Relaxed);
    progress.set_stage("scanning");
    progress.set_current("");

    let norm_key = |rel: &str| -> String {
        if case_insensitive {
            rel.split('/')
                .map(canonical_name)
                .collect::<Vec<_>>()
                .join("/")
        } else {
            rel.to_owned()
        }
    };

    let scan_issues = IssueCollector::new();
    let unreadable_prefixes: std::sync::Mutex<HashSet<String>> = std::sync::Mutex::default();
    let unreadable_keys: std::sync::Mutex<HashSet<String>> = std::sync::Mutex::default();
    let left_ignores = std::sync::Mutex::new(CollectedLocalIgnores::default());
    let right_ignores = std::sync::Mutex::new(CollectedLocalIgnores::default());
    let scan_abort = std::sync::atomic::AtomicBool::new(false);

    let (left_res, right_res) = std::thread::scope(|s| {
        let issues_l = &scan_issues;
        let prefixes_l = &unreadable_prefixes;
        let keys_l = &unreadable_keys;
        let ignores_l = &left_ignores;
        let enabled_l = &enabled_ignores;
        let abort_l = &scan_abort;
        let left_h = s.spawn(move || -> Result<BTreeMap<String, SyncLocalEntry>> {
            let mut map: BTreeMap<String, SyncLocalEntry> = BTreeMap::new();
            let res = walk_local_sync_into_map(
                left_dir,
                "",
                &norm_key,
                filter_opt,
                enabled_l,
                ignores_l,
                case_insensitive,
                false,
                &mut map,
                progress.as_ref(),
                abort_l,
                prefixes_l,
                keys_l,
                issues_l,
            );
            if res.is_err() {
                abort_l.store(true, std::sync::atomic::Ordering::Release);
            }
            res?;
            Ok(map)
        });
        let issues_r = &scan_issues;
        let prefixes_r = &unreadable_prefixes;
        let keys_r = &unreadable_keys;
        let ignores_r = &right_ignores;
        let enabled_r = &enabled_ignores;
        let abort_r = &scan_abort;
        let right_h = s.spawn(move || -> Result<BTreeMap<String, SyncLocalEntry>> {
            let mut map: BTreeMap<String, SyncLocalEntry> = BTreeMap::new();
            let res = walk_local_sync_into_map(
                right_dir,
                "",
                &norm_key,
                filter_opt,
                enabled_r,
                ignores_r,
                case_insensitive,
                true,
                &mut map,
                progress.as_ref(),
                abort_r,
                prefixes_r,
                keys_r,
                issues_r,
            );
            if res.is_err() {
                abort_r.store(true, std::sync::atomic::Ordering::Release);
            }
            res?;
            Ok(map)
        });
        (
            left_h
                .join()
                .map_err(|_| anyhow::anyhow!("左侧目录扫描中断"))
                .and_then(|r| r),
            right_h
                .join()
                .map_err(|_| anyhow::anyhow!("右侧目录扫描中断"))
                .and_then(|r| r),
        )
    });

    let mut left_map = left_res?;
    let mut right_map = right_res?;
    let protect_rule_dir = |dir_rel: &str, msg: String| -> Result<()> {
        if dir_rel.is_empty() {
            bail!("{msg}");
        }
        let key = norm_key(dir_rel);
        unreadable_prefixes
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(key.clone());
        unreadable_keys
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(key);
        scan_issues.record(msg);
        Ok(())
    };
    if !enabled_ignores.is_empty() {
        let mut left_tree = IgnoreRuleTree::new(case_insensitive);
        let l_col = left_ignores.into_inner().unwrap_or_else(|p| p.into_inner());
        for d in l_col.cache_tagged_dirs {
            left_tree.mark_cache_tagged_dir(&d);
        }
        for entry in l_col.ignore_files {
            if let Err(e) =
                left_tree.add_ignore_bytes(&entry.dir_rel, entry.name, entry.format, &entry.bytes)
            {
                protect_rule_dir(
                    &entry.dir_rel,
                    format!(
                        "左侧忽略文件 {}/{} 解析失败：{e:#}",
                        entry.dir_rel, entry.name
                    ),
                )?;
            }
        }
        let mut right_tree = IgnoreRuleTree::new(case_insensitive);
        let r_col = right_ignores
            .into_inner()
            .unwrap_or_else(|p| p.into_inner());
        for d in r_col.cache_tagged_dirs {
            right_tree.mark_cache_tagged_dir(&d);
        }
        for entry in r_col.ignore_files {
            if let Err(e) =
                right_tree.add_ignore_bytes(&entry.dir_rel, entry.name, entry.format, &entry.bytes)
            {
                protect_rule_dir(
                    &entry.dir_rel,
                    format!(
                        "右侧忽略文件 {}/{} 解析失败：{e:#}",
                        entry.dir_rel, entry.name
                    ),
                )?;
            }
        }
        apply_two_sided_ignores(&mut left_map, &mut right_map, &left_tree, &right_tree);
    }
    if matcher.has_file_only_restrictions() {
        prune_empty_dirs_in_map(&mut left_map);
        prune_empty_dirs_in_map(&mut right_map);
    }
    let unreadable_prefixes: HashSet<String> = unreadable_prefixes
        .into_inner()
        .unwrap_or_else(|p| p.into_inner());
    let mut unreadable_keys: HashSet<String> = unreadable_keys
        .into_inner()
        .unwrap_or_else(|p| p.into_inner());

    let same_content_keys = if options.compare == SyncCompareMode::Content {
        progress.set_stage("hashing");
        compare_content_local(
            left_dir,
            right_dir,
            &left_map,
            &right_map,
            &unreadable_prefixes,
            &mut unreadable_keys,
            &scan_issues,
            progress.as_ref(),
        )?
    } else {
        HashSet::new()
    };
    let (scan_skipped, scan_warnings) = scan_issues.into_parts();

    progress.set_stage("diffing");

    let left_root_str = left_dir.to_string_lossy().into_owned();
    let right_root_str = right_dir.to_string_lossy().into_owned();
    let history_scope = "__local__".to_owned();
    let history_db = if options.mode == SyncDirectionMode::TwoWay && options.use_history {
        history_dir.map(|dir| {
            let p =
                SyncHistoryDb::pair_file_path(dir, &history_scope, &left_root_str, &right_root_str);
            SyncHistoryDb::load(&p)
        })
    } else {
        None
    };

    Ok(diff_sync_maps(
        left_root_str,
        right_root_str,
        history_scope,
        options,
        case_insensitive,
        time_tolerance_sec,
        &left_map,
        &right_map,
        &same_content_keys,
        history_db.as_ref(),
        &unreadable_prefixes,
        &unreadable_keys,
        scan_skipped as usize,
        scan_warnings,
    ))
}

fn prune_empty_dirs_in_map(map: &mut BTreeMap<String, SyncLocalEntry>) {
    let mut keep_dirs: HashSet<String> = HashSet::new();
    for (key, entry) in map.iter() {
        if !entry.is_dir {
            let mut cur = key.as_str();
            while let Some((parent, _)) = cur.rsplit_once('/') {
                if !keep_dirs.insert(parent.to_owned()) {
                    break;
                }
                cur = parent;
            }
        }
    }
    map.retain(|k, e| !e.is_dir || keep_dirs.contains(k));
}

fn hash_local_file_xxh3(
    root: &Path,
    rel: &str,
    expected_size: u64,
    progress: &dyn TransferProgress,
) -> Result<[u8; 16]> {
    let path = join_safe_rel(root, rel)?;
    let (mut file, meta) = crate::platform::open_read_with_meta(&path)?;
    ensure!(
        meta.is_file() && meta.len() == expected_size,
        "文件已变化：{rel}"
    );
    let large = expected_size >= 4 * 1024 * 1024;
    if large {
        prepare_nocache_before_io(&file);
    }
    let res = crate::platform::peer_hash(&mut file, expected_size, false, |_| progress.check())
        .map(|(xxh, _)| xxh);
    if large {
        drop_page_cache(&file);
    }
    res
}

fn run_content_hash_pool<R: Send>(f: impl FnOnce() -> R + Send) -> R {
    if cfg!(any(target_os = "android", target_os = "ios"))
        && let Ok(pool) = rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .thread_name(|i| format!("sfs-hash-{i}"))
            .build()
    {
        return pool.install(f);
    }
    f()
}

#[allow(clippy::too_many_arguments)]
fn compare_content_local(
    left_dir: &Path,
    right_dir: &Path,
    left_map: &BTreeMap<String, SyncLocalEntry>,
    right_map: &BTreeMap<String, SyncLocalEntry>,
    unreadable_prefixes: &HashSet<String>,
    unreadable_keys: &mut HashSet<String>,
    issues: &IssueCollector,
    progress: &dyn TransferProgress,
) -> Result<HashSet<String>> {
    let mut candidates: Vec<(&str, &SyncLocalEntry, &SyncLocalEntry)> = Vec::new();
    for (k, l) in left_map {
        if l.is_dir
            || unreadable_keys.contains(k)
            || unreadable_prefixes.contains(k)
            || has_ancestor_in(k, unreadable_prefixes)
        {
            continue;
        }
        if let Some(r) = right_map.get(k)
            && !r.is_dir
            && l.size == r.size
        {
            candidates.push((k.as_str(), l, r));
        }
    }
    if candidates.is_empty() {
        return Ok(HashSet::new());
    }
    enum HashOutcome {
        Same(String),
        Diff,
        Failed(String, String),
    }
    use rayon::prelude::*;
    let outcomes: Result<Vec<HashOutcome>> = run_content_hash_pool(|| {
        candidates
            .par_iter()
            .map(|&(k, l, r)| {
                progress.check()?;
                if l.size == 0 {
                    return Ok(HashOutcome::Same(k.to_owned()));
                }
                let lh = hash_local_file_xxh3(left_dir, &l.rel, l.size, progress);
                progress.check()?;
                let rh = hash_local_file_xxh3(right_dir, &r.rel, r.size, progress);
                progress.check()?;
                match (lh, rh) {
                    (Ok(a), Ok(b)) if a == b => Ok(HashOutcome::Same(k.to_owned())),
                    (Ok(_), Ok(_)) => Ok(HashOutcome::Diff),
                    (Err(e), _) => Ok(HashOutcome::Failed(
                        k.to_owned(),
                        format!("跳过内容比较失败项 {}（左侧）：{e:#}", l.rel),
                    )),
                    (_, Err(e)) => Ok(HashOutcome::Failed(
                        k.to_owned(),
                        format!("跳过内容比较失败项 {}（右侧）：{e:#}", r.rel),
                    )),
                }
            })
            .collect()
    });
    let mut same = HashSet::new();
    for o in outcomes? {
        match o {
            HashOutcome::Same(k) => {
                same.insert(k);
            }
            HashOutcome::Diff => {}
            HashOutcome::Failed(k, msg) => {
                unreadable_keys.insert(k);
                issues.record(msg);
            }
        }
    }
    Ok(same)
}

#[allow(clippy::too_many_arguments)]
fn compare_content_remote(
    session: &Arc<PeerSession>,
    local_dir: &Path,
    remote_dir: &str,
    local_map: &BTreeMap<String, SyncLocalEntry>,
    remote_map: &BTreeMap<String, SyncLocalEntry>,
    unreadable_prefixes: &HashSet<String>,
    unreadable_keys: &mut HashSet<String>,
    issues: &IssueCollector,
    progress: &dyn TransferProgress,
) -> Result<HashSet<String>> {
    let mut candidates: Vec<(&str, &SyncLocalEntry, &SyncLocalEntry)> = Vec::new();
    let mut same = HashSet::new();
    for (k, l) in local_map {
        if l.is_dir
            || unreadable_keys.contains(k)
            || unreadable_prefixes.contains(k)
            || has_ancestor_in(k, unreadable_prefixes)
        {
            continue;
        }
        if let Some(r) = remote_map.get(k)
            && !r.is_dir
            && l.size == r.size
        {
            if l.size == 0 {
                same.insert(k.clone());
            } else {
                candidates.push((k.as_str(), l, r));
            }
        }
    }
    if candidates.is_empty() {
        return Ok(same);
    }

    let hash_abort = std::sync::atomic::AtomicBool::new(false);
    let (local_hashes, remote_hashes) = std::thread::scope(|s| {
        let cands_l = &candidates;
        let abort_l = &hash_abort;
        let loc_h = s.spawn(
            move || -> Result<Vec<std::result::Result<[u8; 16], String>>> {
                let gp = crate::host::GroupAbortProgress::new(progress, abort_l);
                use rayon::prelude::*;
                let res: Result<Vec<std::result::Result<[u8; 16], String>>> =
                    run_content_hash_pool(|| {
                        cands_l
                            .par_iter()
                            .map(|&(_, l, _)| {
                                gp.check()?;
                                let h = hash_local_file_xxh3(local_dir, &l.rel, l.size, &gp);
                                gp.check()?;
                                Ok(h.map_err(|e| format!("{e:#}")))
                            })
                            .collect()
                    });
                if res.is_err() {
                    abort_l.store(true, std::sync::atomic::Ordering::Release);
                }
                res
            },
        );
        let cands_r = &candidates;
        let abort_r = &hash_abort;
        let rem_h = s.spawn(
            move || -> Result<HashMap<u32, std::result::Result<[u8; 16], String>>> {
                let gp = crate::host::GroupAbortProgress::new(progress, abort_r);
                let mut out = HashMap::with_capacity(cands_r.len());
                let mut idx = 0usize;
                while idx < cands_r.len() {
                    if let Err(e) = gp.check() {
                        abort_r.store(true, std::sync::atomic::Ordering::Release);
                        return Err(e);
                    }
                    let end = (idx + 2048).min(cands_r.len());
                    let items: Vec<HashItemReq> = (idx..end)
                        .map(|i| {
                            let r = cands_r[i].2;
                            HashItemReq {
                                item_id: i as u32,
                                rel_path: r.rel.clone(),
                                expected_size: r.size,
                                expected_mtime_sec: r.mtime_sec,
                                expected_mtime_nsec: r.mtime_nsec,
                                expected_file_id: r.file_id,
                            }
                        })
                        .collect();
                    let res = match session.batch_hash(
                        &BatchHashReq {
                            root_path: remote_dir.to_owned(),
                            dual_hash: false,
                            items,
                        },
                        &gp,
                    ) {
                        Ok(r) => r,
                        Err(e) => {
                            abort_r.store(true, std::sync::atomic::Ordering::Release);
                            return Err(e);
                        }
                    };
                    for item in res {
                        if item.ok {
                            out.insert(item.item_id, Ok(item.xxh3_128));
                        } else {
                            out.insert(item.item_id, Err(item.error));
                        }
                    }
                    idx = end;
                }
                Ok(out)
            },
        );
        (
            loc_h
                .join()
                .map_err(|_| anyhow::anyhow!("本地内容摘要线程中断"))
                .and_then(|r| r),
            rem_h
                .join()
                .map_err(|_| anyhow::anyhow!("远程内容摘要线程中断"))
                .and_then(|r| r),
        )
    });

    let lh = local_hashes?;
    let rh = remote_hashes?;
    for (i, &(k, l, r)) in candidates.iter().enumerate() {
        match (&lh[i], rh.get(&(i as u32))) {
            (Ok(a), Some(Ok(b))) if a == b => {
                same.insert(k.to_owned());
            }
            (Ok(_), Some(Ok(_))) => {}
            (Err(e), _) => {
                unreadable_keys.insert(k.to_owned());
                issues.record(format!("跳过本地内容摘要失败项 {}：{e}", l.rel));
            }
            (_, Some(Err(e))) => {
                unreadable_keys.insert(k.to_owned());
                issues.record(format!("跳过远程内容摘要失败项 {}：{e}", r.rel));
            }
            (_, None) => {
                unreadable_keys.insert(k.to_owned());
                issues.record(format!("跳过缺少远程内容摘要项 {}", r.rel));
            }
        }
    }
    Ok(same)
}

#[allow(clippy::too_many_arguments)]
fn diff_sync_maps(
    local_root: String,
    remote_root: String,
    history_scope: String,
    options: SyncOptions,
    case_insensitive: bool,
    time_tolerance_sec: i64,
    local_map: &BTreeMap<String, SyncLocalEntry>,
    remote_map: &BTreeMap<String, SyncLocalEntry>,
    same_content_keys: &HashSet<String>,
    history: Option<&SyncHistoryDb>,
    unreadable_prefixes: &HashSet<String>,
    unreadable_keys: &HashSet<String>,
    mut scan_skipped: usize,
    mut scan_warnings: Vec<String>,
) -> SyncPreview {
    let mode = options.mode;
    let compare = options.compare;
    let mut items = Vec::new();
    let mut equal_entries: Vec<(String, HistoryPairEntry)> = Vec::new();
    let mut upload_count = 0usize;
    let mut download_count = 0usize;
    let mut delete_count = 0usize;
    let mut conflict_count = 0usize;
    let mut total_bytes = 0u64;

    // Zero-allocation two-pointer sorted merge over the two BTreeMaps.
    // Track file-vs-directory type conflict prefixes in a HashSet for O(depth) checks
    // so we never schedule descendant operations underneath a path where one side is a
    // regular file and the other is a directory.
    let mut conflict_prefixes: HashSet<String> = HashSet::new();
    // Memoized parent-dir spelling alignment (uses already-normalized `key` slices: 0 `norm_key` reallocs!)
    let mut remote_dir_cache: HashMap<String, Option<String>> = HashMap::new();
    let mut local_dir_cache: HashMap<String, Option<String>> = HashMap::new();
    let mut loc_iter = local_map.iter().peekable();
    let mut rem_iter = remote_map.iter().peekable();
    while loc_iter.peek().is_some() || rem_iter.peek().is_some() {
        let (key, loc, rem) = match (loc_iter.peek(), rem_iter.peek()) {
            (Some(&(lk, lv)), Some(&(rk, rv))) => match lk.cmp(rk) {
                std::cmp::Ordering::Less => {
                    loc_iter.next();
                    (lk.as_str(), Some(lv), None)
                }
                std::cmp::Ordering::Greater => {
                    rem_iter.next();
                    (rk.as_str(), None, Some(rv))
                }
                std::cmp::Ordering::Equal => {
                    loc_iter.next();
                    rem_iter.next();
                    (lk.as_str(), Some(lv), Some(rv))
                }
            },
            (Some(&(lk, lv)), None) => {
                loc_iter.next();
                (lk.as_str(), Some(lv), None)
            }
            (None, Some(&(rk, rv))) => {
                rem_iter.next();
                (rk.as_str(), None, Some(rv))
            }
            (None, None) => break,
        };
        if has_ancestor_in(key, &conflict_prefixes) {
            continue;
        }
        // CRITICAL SAFETY INVARIANT: never schedule uploads, downloads, or destructive mirror
        // deletions for any path whose scan failed on either side (or inside an unreadable subdir)!
        if unreadable_keys.contains(key)
            || unreadable_prefixes.contains(key)
            || has_ancestor_in(key, unreadable_prefixes)
        {
            continue;
        }
        // Align ancestor directory spelling with the opposite side's existing directories using
        // the already-normalized `key` (zero `norm_key` allocations + O(1) memoized lookup!).
        let align_parent_spelling = |rel: &str,
                                     norm_full: &str,
                                     other_map: &BTreeMap<String, SyncLocalEntry>,
                                     cache: &mut HashMap<String, Option<String>>|
         -> String {
            if !case_insensitive {
                return rel.to_owned();
            }
            let Some((parent_rel, leaf)) = rel.rsplit_once('/') else {
                return rel.to_owned();
            };
            if let Some(cached) = cache.get(parent_rel) {
                return match cached {
                    Some(mapped_parent) => format!("{mapped_parent}/{leaf}"),
                    None => rel.to_owned(),
                };
            }
            let mut cur_rel = parent_rel;
            let mut cur_norm = norm_full.rsplit_once('/').map(|(p, _)| p).unwrap_or("");
            let mut mapped_parent: Option<String> = None;
            loop {
                if let Some(existing) = other_map.get(cur_norm)
                    && existing.is_dir
                {
                    if existing.rel != cur_rel {
                        let suffix = &parent_rel[cur_rel.len()..];
                        mapped_parent = Some(format!("{}{}", existing.rel, suffix));
                    }
                    break;
                }
                match (cur_rel.rsplit_once('/'), cur_norm.rsplit_once('/')) {
                    (Some((pr, _)), Some((pn, _))) => {
                        cur_rel = pr;
                        cur_norm = pn;
                    }
                    _ => break,
                }
            }
            let out = match &mapped_parent {
                Some(mp) => format!("{mp}/{leaf}"),
                None => rel.to_owned(),
            };
            cache.insert(parent_rel.to_owned(), mapped_parent);
            out
        };
        let hist_entry = history.and_then(|db| db.entries.get(key));
        match (loc, rem) {
            (Some(l), None) => match mode {
                SyncDirectionMode::TwoWay if hist_entry.is_some() => {
                    let prev = hist_entry.unwrap();
                    let left_unchanged = SyncHistoryDb::stamp_matches(
                        &prev.left,
                        l.size,
                        l.mtime_sec,
                        l.is_dir,
                        time_tolerance_sec,
                    );
                    if left_unchanged {
                        delete_count += 1;
                        items.push(SyncActionItem {
                            rel_path: l.rel.clone(),
                            remote_rel_path: None,
                            action: SyncActionKind::DeleteLocal,
                            is_dir: l.is_dir,
                            size: l.size,
                            local_size: l.size,
                            local_exists: true,
                            local_mtime_sec: l.mtime_sec,
                            local_mtime_nsec: l.mtime_nsec,
                            local_file_id: l.file_id,
                            remote_size: 0,
                            remote_mtime_sec: 0,
                            remote_mtime_nsec: 0,
                            remote_file_id: 0,
                            remote_exists: false,
                            conflict_reason: None,
                        });
                    } else {
                        conflict_count += 1;
                        let mapped_remote =
                            align_parent_spelling(&l.rel, key, remote_map, &mut remote_dir_cache);
                        let remote_rel_path = (mapped_remote != l.rel).then_some(mapped_remote);
                        items.push(SyncActionItem {
                            rel_path: l.rel.clone(),
                            remote_rel_path,
                            action: SyncActionKind::Conflict,
                            is_dir: l.is_dir,
                            size: l.size,
                            local_size: l.size,
                            local_exists: true,
                            local_mtime_sec: l.mtime_sec,
                            local_mtime_nsec: l.mtime_nsec,
                            local_file_id: l.file_id,
                            remote_size: 0,
                            remote_mtime_sec: 0,
                            remote_mtime_nsec: 0,
                            remote_file_id: 0,
                            remote_exists: false,
                            conflict_reason: Some("一侧已修改，但另一侧已删除".into()),
                        });
                    }
                }
                SyncDirectionMode::MirrorUpload
                | SyncDirectionMode::UpdateUpload
                | SyncDirectionMode::TwoWay => {
                    let action = if l.is_dir {
                        SyncActionKind::MkdirRemote
                    } else {
                        upload_count += 1;
                        total_bytes = total_bytes.saturating_add(l.size);
                        SyncActionKind::Upload
                    };
                    let mapped_remote =
                        align_parent_spelling(&l.rel, key, remote_map, &mut remote_dir_cache);
                    let remote_rel_path = (mapped_remote != l.rel).then_some(mapped_remote);
                    items.push(SyncActionItem {
                        rel_path: l.rel.clone(),
                        remote_rel_path,
                        action,
                        is_dir: l.is_dir,
                        size: l.size,
                        local_size: l.size,
                        local_exists: true,
                        local_mtime_sec: l.mtime_sec,
                        local_mtime_nsec: l.mtime_nsec,
                        local_file_id: l.file_id,
                        remote_size: 0,
                        remote_mtime_sec: 0,
                        remote_mtime_nsec: 0,
                        remote_file_id: 0,
                        remote_exists: false,
                        conflict_reason: None,
                    });
                }
                SyncDirectionMode::MirrorDownload => {
                    delete_count += 1;
                    items.push(SyncActionItem {
                        rel_path: l.rel.clone(),
                        remote_rel_path: None,
                        action: SyncActionKind::DeleteLocal,
                        is_dir: l.is_dir,
                        size: l.size,
                        local_size: l.size,
                        local_exists: true,
                        local_mtime_sec: l.mtime_sec,
                        local_mtime_nsec: l.mtime_nsec,
                        local_file_id: l.file_id,
                        remote_size: 0,
                        remote_mtime_sec: 0,
                        remote_mtime_nsec: 0,
                        remote_file_id: 0,
                        remote_exists: false,
                        conflict_reason: None,
                    });
                }
                SyncDirectionMode::UpdateDownload => {}
            },
            (None, Some(r)) => match mode {
                SyncDirectionMode::TwoWay if hist_entry.is_some() => {
                    let prev = hist_entry.unwrap();
                    let right_unchanged = SyncHistoryDb::stamp_matches(
                        &prev.right,
                        r.size,
                        r.mtime_sec,
                        r.is_dir,
                        time_tolerance_sec,
                    );
                    if right_unchanged {
                        delete_count += 1;
                        items.push(SyncActionItem {
                            rel_path: r.rel.clone(),
                            remote_rel_path: None,
                            action: SyncActionKind::DeleteRemote,
                            is_dir: r.is_dir,
                            size: r.size,
                            local_size: 0,
                            local_exists: false,
                            local_mtime_sec: 0,
                            local_mtime_nsec: 0,
                            local_file_id: 0,
                            remote_size: r.size,
                            remote_mtime_sec: r.mtime_sec,
                            remote_mtime_nsec: r.mtime_nsec,
                            remote_file_id: r.file_id,
                            remote_exists: true,
                            conflict_reason: None,
                        });
                    } else {
                        conflict_count += 1;
                        let local_rel =
                            align_parent_spelling(&r.rel, key, local_map, &mut local_dir_cache);
                        let remote_rel_path = (local_rel != r.rel).then(|| r.rel.clone());
                        items.push(SyncActionItem {
                            rel_path: local_rel,
                            remote_rel_path,
                            action: SyncActionKind::Conflict,
                            is_dir: r.is_dir,
                            size: r.size,
                            local_size: 0,
                            local_exists: false,
                            local_mtime_sec: 0,
                            local_mtime_nsec: 0,
                            local_file_id: 0,
                            remote_size: r.size,
                            remote_mtime_sec: r.mtime_sec,
                            remote_mtime_nsec: r.mtime_nsec,
                            remote_file_id: r.file_id,
                            remote_exists: true,
                            conflict_reason: Some("一侧已删除，但另一侧已修改".into()),
                        });
                    }
                }
                SyncDirectionMode::MirrorDownload
                | SyncDirectionMode::UpdateDownload
                | SyncDirectionMode::TwoWay => {
                    let action = if r.is_dir {
                        SyncActionKind::MkdirLocal
                    } else {
                        download_count += 1;
                        total_bytes = total_bytes.saturating_add(r.size);
                        SyncActionKind::Download
                    };
                    let local_rel =
                        align_parent_spelling(&r.rel, key, local_map, &mut local_dir_cache);
                    let remote_rel_path = (local_rel != r.rel).then(|| r.rel.clone());
                    items.push(SyncActionItem {
                        rel_path: local_rel,
                        remote_rel_path,
                        action,
                        is_dir: r.is_dir,
                        size: r.size,
                        local_size: 0,
                        local_exists: false,
                        local_mtime_sec: 0,
                        local_mtime_nsec: 0,
                        local_file_id: 0,
                        remote_size: r.size,
                        remote_mtime_sec: r.mtime_sec,
                        remote_mtime_nsec: r.mtime_nsec,
                        remote_file_id: r.file_id,
                        remote_exists: true,
                        conflict_reason: None,
                    });
                }
                SyncDirectionMode::MirrorUpload => {
                    delete_count += 1;
                    items.push(SyncActionItem {
                        rel_path: r.rel.clone(),
                        remote_rel_path: None,
                        action: SyncActionKind::DeleteRemote,
                        is_dir: r.is_dir,
                        size: r.size,
                        local_size: 0,
                        local_exists: false,
                        local_mtime_sec: 0,
                        local_mtime_nsec: 0,
                        local_file_id: 0,
                        remote_size: r.size,
                        remote_mtime_sec: r.mtime_sec,
                        remote_mtime_nsec: r.mtime_nsec,
                        remote_file_id: r.file_id,
                        remote_exists: true,
                        conflict_reason: None,
                    });
                }
                SyncDirectionMode::UpdateUpload => {}
            },
            (Some(l), Some(r)) => {
                if l.is_dir != r.is_dir {
                    conflict_prefixes.insert(key.to_owned());
                    scan_skipped += 1;
                    if scan_warnings.len() < MAX_SUMMARY_WARNINGS {
                        scan_warnings.push(format!(
                            "跳过类型冲突项目 {}（一侧为文件，另一侧为文件夹）",
                            l.rel
                        ));
                    }
                    continue;
                }
                if l.is_dir && r.is_dir {
                    equal_entries.push((
                        key.to_owned(),
                        HistoryPairEntry {
                            left: HistoryStamp {
                                is_dir: true,
                                size: 0,
                                mtime_sec: l.mtime_sec,
                                mtime_nsec: l.mtime_nsec,
                            },
                            right: HistoryStamp {
                                is_dir: true,
                                size: 0,
                                mtime_sec: r.mtime_sec,
                                mtime_nsec: r.mtime_nsec,
                            },
                        },
                    ));
                    continue;
                }
                let same_time = l.mtime_sec.abs_diff(r.mtime_sec) <= time_tolerance_sec as u64;
                let is_equal = match compare {
                    SyncCompareMode::TimeSize => l.size == r.size && same_time,
                    SyncCompareMode::Size => l.size == r.size,
                    SyncCompareMode::Content => l.size == r.size && same_content_keys.contains(key),
                };
                if is_equal {
                    equal_entries.push((
                        key.to_owned(),
                        HistoryPairEntry {
                            left: HistoryStamp {
                                is_dir: false,
                                size: l.size,
                                mtime_sec: l.mtime_sec,
                                mtime_nsec: l.mtime_nsec,
                            },
                            right: HistoryStamp {
                                is_dir: false,
                                size: r.size,
                                mtime_sec: r.mtime_sec,
                                mtime_nsec: r.mtime_nsec,
                            },
                        },
                    ));
                    continue;
                }
                // Two-Way history check: detect simultaneous edits on both sides as Conflict!
                if mode == SyncDirectionMode::TwoWay
                    && let Some(prev) = hist_entry
                {
                    let left_changed = !SyncHistoryDb::stamp_matches(
                        &prev.left,
                        l.size,
                        l.mtime_sec,
                        false,
                        time_tolerance_sec,
                    );
                    let right_changed = !SyncHistoryDb::stamp_matches(
                        &prev.right,
                        r.size,
                        r.mtime_sec,
                        false,
                        time_tolerance_sec,
                    );
                    if left_changed && right_changed {
                        conflict_count += 1;
                        items.push(SyncActionItem {
                            rel_path: l.rel.clone(),
                            remote_rel_path: (r.rel != l.rel).then(|| r.rel.clone()),
                            action: SyncActionKind::Conflict,
                            is_dir: false,
                            size: l.size.max(r.size),
                            local_size: l.size,
                            local_exists: true,
                            local_mtime_sec: l.mtime_sec,
                            local_mtime_nsec: l.mtime_nsec,
                            local_file_id: l.file_id,
                            remote_size: r.size,
                            remote_mtime_sec: r.mtime_sec,
                            remote_mtime_nsec: r.mtime_nsec,
                            remote_file_id: r.file_id,
                            remote_exists: true,
                            conflict_reason: Some("两侧均已修改，请手动选择保留哪一侧".into()),
                        });
                        continue;
                    } else if left_changed && !right_changed {
                        upload_count += 1;
                        total_bytes = total_bytes.saturating_add(l.size);
                        items.push(SyncActionItem {
                            rel_path: l.rel.clone(),
                            remote_rel_path: (r.rel != l.rel).then(|| r.rel.clone()),
                            action: SyncActionKind::Upload,
                            is_dir: false,
                            size: l.size,
                            local_size: l.size,
                            local_exists: true,
                            local_mtime_sec: l.mtime_sec,
                            local_mtime_nsec: l.mtime_nsec,
                            local_file_id: l.file_id,
                            remote_size: r.size,
                            remote_mtime_sec: r.mtime_sec,
                            remote_mtime_nsec: r.mtime_nsec,
                            remote_file_id: r.file_id,
                            remote_exists: true,
                            conflict_reason: None,
                        });
                        continue;
                    } else if !left_changed && right_changed {
                        download_count += 1;
                        total_bytes = total_bytes.saturating_add(r.size);
                        items.push(SyncActionItem {
                            rel_path: l.rel.clone(),
                            remote_rel_path: (r.rel != l.rel).then(|| r.rel.clone()),
                            action: SyncActionKind::Download,
                            is_dir: false,
                            size: r.size,
                            local_size: l.size,
                            local_exists: true,
                            local_mtime_sec: l.mtime_sec,
                            local_mtime_nsec: l.mtime_nsec,
                            local_file_id: l.file_id,
                            remote_size: r.size,
                            remote_mtime_sec: r.mtime_sec,
                            remote_mtime_nsec: r.mtime_nsec,
                            remote_file_id: r.file_id,
                            remote_exists: true,
                            conflict_reason: None,
                        });
                        continue;
                    }
                }

                let local_newer =
                    !same_time && (l.mtime_sec, l.mtime_nsec) > (r.mtime_sec, r.mtime_nsec);
                let remote_newer =
                    !same_time && (r.mtime_sec, r.mtime_nsec) > (l.mtime_sec, l.mtime_nsec);
                // When timestamps fall within coarse-FS tolerance but sizes or content differ,
                // resolve deterministically instead of silently skipping.
                let same_window_diff = same_time && !is_equal;
                let (twoway_upload, twoway_download) = if same_window_diff {
                    if (l.mtime_sec, l.mtime_nsec) > (r.mtime_sec, r.mtime_nsec) {
                        (true, false)
                    } else if (r.mtime_sec, r.mtime_nsec) > (l.mtime_sec, l.mtime_nsec) {
                        (false, true)
                    } else if l.size >= r.size {
                        (true, false)
                    } else {
                        (false, true)
                    }
                } else {
                    (local_newer, remote_newer)
                };
                let do_upload = match mode {
                    SyncDirectionMode::MirrorUpload => true,
                    SyncDirectionMode::UpdateUpload => local_newer || same_window_diff,
                    SyncDirectionMode::TwoWay => twoway_upload,
                    SyncDirectionMode::MirrorDownload | SyncDirectionMode::UpdateDownload => false,
                };
                let do_download = match mode {
                    SyncDirectionMode::MirrorDownload => true,
                    SyncDirectionMode::UpdateDownload => remote_newer || same_window_diff,
                    SyncDirectionMode::TwoWay => twoway_download,
                    SyncDirectionMode::MirrorUpload | SyncDirectionMode::UpdateUpload => false,
                };
                if do_upload && !l.is_dir {
                    upload_count += 1;
                    total_bytes = total_bytes.saturating_add(l.size);
                    items.push(SyncActionItem {
                        rel_path: l.rel.clone(),
                        remote_rel_path: (r.rel != l.rel).then(|| r.rel.clone()),
                        action: SyncActionKind::Upload,
                        is_dir: false,
                        size: l.size,
                        local_size: l.size,
                        local_exists: true,
                        local_mtime_sec: l.mtime_sec,
                        local_mtime_nsec: l.mtime_nsec,
                        local_file_id: l.file_id,
                        remote_size: r.size,
                        remote_mtime_sec: r.mtime_sec,
                        remote_mtime_nsec: r.mtime_nsec,
                        remote_file_id: r.file_id,
                        remote_exists: true,
                        conflict_reason: None,
                    });
                } else if do_download && !r.is_dir {
                    download_count += 1;
                    total_bytes = total_bytes.saturating_add(r.size);
                    items.push(SyncActionItem {
                        rel_path: l.rel.clone(),
                        remote_rel_path: (r.rel != l.rel).then(|| r.rel.clone()),
                        action: SyncActionKind::Download,
                        is_dir: false,
                        size: r.size,
                        local_size: l.size,
                        local_exists: true,
                        local_mtime_sec: l.mtime_sec,
                        local_mtime_nsec: l.mtime_nsec,
                        local_file_id: l.file_id,
                        remote_size: r.size,
                        remote_mtime_sec: r.mtime_sec,
                        remote_mtime_nsec: r.mtime_nsec,
                        remote_file_id: r.file_id,
                        remote_exists: true,
                        conflict_reason: None,
                    });
                }
            }
            (None, None) => {}
        }
    }

    SyncPreview {
        local_root,
        remote_root,
        mode,
        upload_count,
        download_count,
        delete_count,
        conflict_count,
        total_bytes,
        skipped_count: scan_skipped,
        warnings: scan_warnings,
        options,
        items,
        equal_entries,
        history_scope,
        case_insensitive,
    }
}

/// Execute a previously previewed directory sync over v2 parallel full-duplex lanes.
pub fn execute_dir_sync(
    session: &Arc<PeerSession>,
    preview: &SyncPreview,
    host: &dyn PeerHost,
    progress: &Arc<SimpleProgress>,
) -> Result<TransferSummary> {
    execute_dir_sync_with_options(session, preview, host, None, progress)
}

/// Desktop-parity remote directory sync execution supporting version archiving, post-write
/// verification, strict/resilient error handling, per-item overrides, and two-way history DB updates.
pub fn execute_dir_sync_with_options(
    session: &Arc<PeerSession>,
    preview: &SyncPreview,
    host: &dyn PeerHost,
    history_dir: Option<&Path>,
    progress: &Arc<SimpleProgress>,
) -> Result<TransferSummary> {
    let local_root = Path::new(&preview.local_root);
    let remote_root = preview.remote_root.as_str();
    let policy = SyncExecPolicy::from_options(&preview.options);
    let needs_remote_write = preview.items.iter().any(|i| {
        matches!(
            i.action,
            SyncActionKind::Upload | SyncActionKind::MkdirRemote | SyncActionKind::DeleteRemote
        )
    });
    if needs_remote_write {
        ensure!(
            !session.read_only.load(Relaxed),
            "对方设备当前处于只读模式，无法写入或删除远程文件"
        );
    }

    let mut remote_dirs: Vec<String> = preview
        .items
        .iter()
        .filter(|i| i.action == SyncActionKind::MkdirRemote)
        .map(|i| {
            i.remote_rel_path
                .clone()
                .unwrap_or_else(|| i.rel_path.clone())
        })
        .collect();
    remote_dirs.sort_by_key(|d| (d.matches('/').count(), d.clone()));
    remote_dirs.dedup();
    let local_dirs: Vec<&SyncActionItem> = preview
        .items
        .iter()
        .filter(|i| i.action == SyncActionKind::MkdirLocal)
        .collect();
    let mut del_remote: Vec<&SyncActionItem> = preview
        .items
        .iter()
        .filter(|i| i.action == SyncActionKind::DeleteRemote)
        .collect();
    del_remote.sort_by_key(|i| (i.is_dir, std::cmp::Reverse(i.rel_path.matches('/').count())));
    let mut del_local: Vec<&SyncActionItem> = preview
        .items
        .iter()
        .filter(|i| i.action == SyncActionKind::DeleteLocal)
        .collect();
    del_local.sort_by_key(|i| (i.is_dir, std::cmp::Reverse(i.rel_path.matches('/').count())));

    let total_items = (preview.upload_count
        + preview.download_count
        + remote_dirs.len()
        + local_dirs.len()
        + del_remote.len()
        + del_local.len()) as u64;
    progress.items_total.store(total_items, Relaxed);
    progress.bytes_total.store(preview.total_bytes, Relaxed);

    let lock_id = if needs_remote_write {
        Some(
            session
                .acquire_lock(remote_root)
                .context("远程同步目录正被其他任务占用，请稍后重试")?,
        )
    } else {
        None
    };

    let run = (|| -> Result<TransferSummary> {
        let mut summary = TransferSummary::default();
        let issues = IssueCollector::new();
        for item in &preview.items {
            if item.action == SyncActionKind::Conflict {
                issues.record(format!("跳过未解决冲突：{}", item.rel_path));
            }
        }

        // 1. Create directories on both sides first (chunked <= 4096 items / 2 MiB)
        summary.dirs_created += chunked_batch_mkdir(
            session,
            remote_root,
            &remote_dirs,
            &policy,
            progress,
            &issues,
        )?;
        let mut last_ui = Instant::now() - Duration::from_secs(1);
        for item in &local_dirs {
            progress.check()?;
            if last_ui.elapsed() >= Duration::from_millis(50) {
                progress.set_current(item.rel_path.clone());
                last_ui = Instant::now();
            }
            match create_dir_all_nofollow(local_root, &item.rel_path) {
                Ok(_) => summary.dirs_created += 1,
                Err(e)
                    if policy.continue_on_error
                        && !progress.stopping()
                        && !crate::platform::is_disk_full_error(&e) =>
                {
                    issues.record_failed_rel(
                        &item.rel_path,
                        format!("跳过创建本地目录 {}：{e:#}", item.rel_path),
                    );
                }
                Err(e) => return Err(e),
            }
            progress.items_done.fetch_add(1, Relaxed);
        }

        // 2. Partition uploads & downloads into small/large waves
        let mut up_small = Vec::new();
        let mut up_large = Vec::new();
        let mut dl_small: Vec<SmallDownloadItem> = Vec::new();
        let mut dl_large: Vec<LargeDownloadItem> = Vec::new();
        let mut verified_up_dirs: HashSet<String> = HashSet::new();
        let mut next_op = 0u32;

        for item in &preview.items {
            let remote_rel = item
                .remote_rel_path
                .clone()
                .unwrap_or_else(|| item.rel_path.clone());
            match item.action {
                SyncActionKind::Upload => {
                    let abs = match verify_existing_parents_nofollow_cached(
                        local_root,
                        &item.rel_path,
                        &mut verified_up_dirs,
                    ) {
                        Ok(p) => p,
                        Err(e) if policy.continue_on_error && !progress.stopping() => {
                            issues.record_failed_rel(
                                &item.rel_path,
                                format!("跳过上传 {}：{e:#}", item.rel_path),
                            );
                            progress.items_done.fetch_add(1, Relaxed);
                            continue;
                        }
                        Err(e) => return Err(e),
                    };
                    let target = item.remote_exists.then_some(FileExpectation {
                        size: item.remote_size,
                        mtime_sec: item.remote_mtime_sec,
                        mtime_nsec: item.remote_mtime_nsec,
                        file_id: item.remote_file_id,
                        hash: None,
                    });
                    let uf = UploadFile {
                        op_id: next_op,
                        rel: remote_rel,
                        path: abs,
                        source: FileExpectation {
                            size: item.local_size,
                            mtime_sec: item.local_mtime_sec,
                            mtime_nsec: item.local_mtime_nsec,
                            file_id: item.local_file_id,
                            hash: None,
                        },
                        target,
                        staged: false,
                    };
                    next_op += 1;
                    if item.local_size <= SMALL_FILE_THRESHOLD {
                        up_small.push(uf);
                    } else {
                        up_large.push(uf);
                    }
                }
                SyncActionKind::Download => {
                    let expected_local = Some(if item.local_exists {
                        LocalExpectation::MustMatch {
                            size: item.local_size,
                            mtime_sec: item.local_mtime_sec,
                            mtime_nsec: item.local_mtime_nsec,
                            file_id: item.local_file_id,
                        }
                    } else {
                        LocalExpectation::MustBeAbsent
                    });
                    if item.remote_size <= SMALL_FILE_THRESHOLD {
                        dl_small.push(SmallDownloadItem {
                            op_id: next_op,
                            remote_rel,
                            local_rel: item.rel_path.clone(),
                            size: item.remote_size,
                            remote_mtime_sec: item.remote_mtime_sec,
                            remote_mtime_nsec: item.remote_mtime_nsec,
                            remote_file_id: item.remote_file_id,
                            check_remote_mtime: true,
                            expected_local,
                        });
                        next_op += 1;
                    } else {
                        dl_large.push(LargeDownloadItem {
                            remote_rel,
                            local_rel: item.rel_path.clone(),
                            size: item.remote_size,
                            expected_remote: FileExpectation {
                                size: item.remote_size,
                                mtime_sec: item.remote_mtime_sec,
                                mtime_nsec: item.remote_mtime_nsec,
                                file_id: item.remote_file_id,
                                hash: None,
                            },
                            expected_local,
                        });
                    }
                }
                _ => {}
            }
        }

        let lane_cap = session.lane_limit(6);
        session.prewarm(lane_cap);

        let has_up = !up_small.is_empty() || !up_large.is_empty();
        let has_dl = !dl_small.is_empty() || !dl_large.is_empty();
        let abort = std::sync::atomic::AtomicBool::new(false);
        let root_err: std::sync::Mutex<Option<anyhow::Error>> = std::sync::Mutex::new(None);
        if has_up && has_dl && lane_cap >= 2 {
            // Full-duplex concurrent upload & download for TwoWay sync with exact Budget partitioning!
            let up_cap = (lane_cap / 2).max(1);
            let dl_cap = lane_cap.saturating_sub(up_cap).max(1);
            let mut up_summary = TransferSummary::default();
            let mut dl_summary = TransferSummary::default();
            let (up_res, dl_res) = std::thread::scope(|s| {
                let issues_up = &issues;
                let pol_up = &policy;
                let up_h = s.spawn(|| {
                    let r = upload_batches(
                        session,
                        remote_root,
                        &mut up_small,
                        &mut up_large,
                        up_cap,
                        dl_cap,
                        pol_up,
                        progress,
                        &abort,
                        &root_err,
                        issues_up,
                        &mut up_summary,
                    );
                    if let Err(e) = r {
                        record_first_err(&abort, &root_err, e);
                        return Err(anyhow::anyhow!("并发上传失败"));
                    }
                    Ok(())
                });
                let issues_dl = &issues;
                let pol_dl = &policy;
                let dl_h = s.spawn(|| {
                    let r = download_batches(
                        session,
                        remote_root,
                        local_root,
                        &dl_small,
                        &dl_large,
                        dl_cap,
                        up_cap,
                        pol_dl,
                        host,
                        progress,
                        &abort,
                        &root_err,
                        issues_dl,
                        &mut dl_summary,
                    );
                    if let Err(e) = r {
                        record_first_err(&abort, &root_err, e);
                        return Err(anyhow::anyhow!("并发下载失败"));
                    }
                    Ok(())
                });
                (
                    up_h.join()
                        .map_err(|_| anyhow::anyhow!("上传线程中断"))
                        .and_then(|r| r),
                    dl_h.join()
                        .map_err(|_| anyhow::anyhow!("下载线程中断"))
                        .and_then(|r| r),
                )
            });
            if let Some(err) = root_err.into_inner().unwrap_or_else(|p| p.into_inner()) {
                return Err(err);
            }
            up_res?;
            dl_res?;
            summary.files_transferred +=
                up_summary.files_transferred + dl_summary.files_transferred;
            summary.bytes_transferred +=
                up_summary.bytes_transferred + dl_summary.bytes_transferred;
        } else {
            let mut run_err: Option<anyhow::Error> = None;
            if has_up
                && let Err(e) = upload_batches(
                    session,
                    remote_root,
                    &mut up_small,
                    &mut up_large,
                    lane_cap,
                    0,
                    &policy,
                    progress,
                    &abort,
                    &root_err,
                    &issues,
                    &mut summary,
                )
            {
                run_err = Some(e);
            }
            if run_err.is_none()
                && has_dl
                && let Err(e) = download_batches(
                    session,
                    remote_root,
                    local_root,
                    &dl_small,
                    &dl_large,
                    lane_cap,
                    0,
                    &policy,
                    host,
                    progress,
                    &abort,
                    &root_err,
                    &issues,
                    &mut summary,
                )
            {
                run_err = Some(e);
            }
            if let Some(err) = root_err.into_inner().unwrap_or_else(|p| p.into_inner()) {
                return Err(err);
            }
            if let Some(err) = run_err {
                return Err(err);
            }
        }

        // 3. Process deletions (files first, deepest dirs last; chunked <= 4096 items / 2 MiB)
        summary.items_deleted += chunked_batch_delete(
            session,
            remote_root,
            &del_remote,
            &policy,
            progress,
            &issues,
        )?;

        let mut verified_del_dirs: HashSet<String> = HashSet::new();
        let mut last_del_ui = Instant::now() - Duration::from_secs(1);
        for it in &del_local {
            progress.check()?;
            if last_del_ui.elapsed() >= Duration::from_millis(50) {
                progress.set_current(it.rel_path.clone());
                last_del_ui = Instant::now();
            }
            let del_one = delete_local_sync_item(
                local_root,
                &it.rel_path,
                it.is_dir,
                it.local_size,
                it.local_mtime_sec,
                it.local_mtime_nsec,
                it.local_file_id,
                &policy,
                host,
                &progress.cancel,
                &mut verified_del_dirs,
            );
            match del_one {
                Ok(true) => summary.items_deleted += 1,
                Ok(false) => {}
                Err(e)
                    if policy.continue_on_error
                        && !progress.stopping()
                        && !crate::platform::is_disk_full_error(&e) =>
                {
                    issues.record_failed_rel(
                        &it.rel_path,
                        format!("跳过删除本地项 {}：{e:#}", it.rel_path),
                    );
                }
                Err(e) => return Err(e),
            }
            progress.items_done.fetch_add(1, Relaxed);
        }

        if needs_remote_write {
            session.flush_volumes(vec![remote_root.to_owned()])?;
        }
        policy.prune_archived_versions();
        let failed_rels = issues.merge_into(&mut summary);
        if preview.options.use_history
            && let Some(hdir) = history_dir
        {
            let _ = save_post_sync_history(hdir, preview, &failed_rels, &policy);
        }
        Ok(summary)
    })();

    if let Some(id) = lock_id {
        session.release_lock(id);
    }
    run
}

fn save_post_sync_history(
    history_dir: &Path,
    preview: &SyncPreview,
    failed_rels: &HashSet<String>,
    policy: &SyncExecPolicy,
) -> Result<()> {
    let scope = if preview.history_scope.is_empty() {
        "__local__"
    } else {
        preview.history_scope.as_str()
    };
    let path = SyncHistoryDb::pair_file_path(
        history_dir,
        scope,
        &preview.local_root,
        &preview.remote_root,
    );
    let mut db = SyncHistoryDb::load(&path);
    let case_insensitive = preview.case_insensitive;
    let key_of = |rel: &str| -> String {
        if case_insensitive {
            rel.split('/')
                .map(canonical_name)
                .collect::<Vec<_>>()
                .join("/")
        } else {
            rel.to_owned()
        }
    };
    let skipped_dir_dels = policy
        .skipped_dir_dels
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let failed_keys: HashSet<String> = failed_rels
        .iter()
        .chain(skipped_dir_dels.iter())
        .map(|r| key_of(r))
        .collect();
    let published_raw = policy
        .published_mtimes
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let published_by_key: HashMap<String, (i64, u32)> = published_raw
        .iter()
        .map(|(r, &ts)| (key_of(r), ts))
        .collect();
    // When scan had zero skipped/unreadable items, rebuild `db.entries` cleanly so files
    // deleted on both sides are pruned instead of lingering forever. When scan had unreadable
    // subtrees, keep prior entries as a base so protected subtrees retain their history.
    let prev_entries = if preview.skipped_count == 0 {
        std::mem::take(&mut db.entries)
    } else {
        db.entries.clone()
    };
    for (k, entry) in &preview.equal_entries {
        db.entries.insert(k.clone(), entry.clone());
    }
    for item in &preview.items {
        let k = key_of(&item.rel_path);
        let remote_k = item.remote_rel_path.as_deref().map(key_of);
        let is_failed = failed_keys.contains(&k)
            || remote_k.as_ref().is_some_and(|rk| failed_keys.contains(rk));
        if is_failed || matches!(item.action, SyncActionKind::Conflict | SyncActionKind::Skip) {
            if let Some(prev) = prev_entries.get(&k) {
                db.entries.insert(k, prev.clone());
            }
            continue;
        }
        let lookup_pub = || {
            published_by_key
                .get(&k)
                .or_else(|| remote_k.as_ref().and_then(|rk| published_by_key.get(rk)))
                .copied()
        };
        match item.action {
            SyncActionKind::Upload | SyncActionKind::MkdirRemote => {
                let left_st = HistoryStamp {
                    is_dir: item.is_dir,
                    size: item.local_size,
                    mtime_sec: item.local_mtime_sec,
                    mtime_nsec: item.local_mtime_nsec,
                };
                let (r_sec, r_nsec) =
                    lookup_pub().unwrap_or((item.local_mtime_sec, item.local_mtime_nsec));
                let right_st = HistoryStamp {
                    is_dir: item.is_dir,
                    size: item.local_size,
                    mtime_sec: r_sec,
                    mtime_nsec: r_nsec,
                };
                db.entries.insert(
                    k,
                    HistoryPairEntry {
                        left: left_st,
                        right: right_st,
                    },
                );
            }
            SyncActionKind::Download | SyncActionKind::MkdirLocal => {
                let right_st = HistoryStamp {
                    is_dir: item.is_dir,
                    size: item.remote_size,
                    mtime_sec: item.remote_mtime_sec,
                    mtime_nsec: item.remote_mtime_nsec,
                };
                let (l_sec, l_nsec) =
                    lookup_pub().unwrap_or((item.remote_mtime_sec, item.remote_mtime_nsec));
                let left_st = HistoryStamp {
                    is_dir: item.is_dir,
                    size: item.remote_size,
                    mtime_sec: l_sec,
                    mtime_nsec: l_nsec,
                };
                db.entries.insert(
                    k,
                    HistoryPairEntry {
                        left: left_st,
                        right: right_st,
                    },
                );
            }
            SyncActionKind::DeleteLocal | SyncActionKind::DeleteRemote => {
                db.entries.remove(&k);
            }
            SyncActionKind::Conflict | SyncActionKind::Skip => {}
        }
    }
    db.save(&path)
}

#[allow(clippy::too_many_arguments)]
fn archive_local_existing(
    root: &Path,
    target: &Path,
    rel_path: &str,
    policy: &SyncExecPolicy,
    host: &dyn PeerHost,
    cancel: &std::sync::atomic::AtomicBool,
) -> Result<bool> {
    // Use an unreachable sentinel path (never `PathBuf::new()`, which matches every path via `starts_with("")`!)
    let sec_pol = SecurityPolicy::new(
        PathBuf::from("/__sfs_local_archive_sentinel__"),
        AccessScope::FullAccess,
        false,
    );
    let ok_pol = || Ok(());
    let moved = archive_or_trash_file(
        &sec_pol,
        root,
        target,
        rel_path,
        policy.deletion,
        "",
        policy.version_style,
        &policy.timestamp_tag,
        host,
        cancel,
        &ok_pol,
    )?;
    if moved {
        policy.record_archived(root, rel_path);
    }
    Ok(moved)
}

/// Validates exact timestamp tag `YYYY-MM-DD_HHMMSS` optionally followed by ` (N)`.
/// Parses exact timestamp tag `YYYY-MM-DD HHMMSS` (or legacy `YYYY-MM-DD_HHMMSS`) optionally
/// followed by ` (N)` and returns `(normalized_17_bytes, numeric_collision_suffix)` for accurate
/// chronological sorting (`(2)` before `(10)`).
fn parse_version_timestamp_tag(s: &str) -> Option<([u8; 17], u32)> {
    let b = s.as_bytes();
    if b.len() < 17 {
        return None;
    }
    let is_d = |i: usize| b[i].is_ascii_digit();
    if !(is_d(0)
        && is_d(1)
        && is_d(2)
        && is_d(3)
        && b[4] == b'-'
        && is_d(5)
        && is_d(6)
        && b[7] == b'-'
        && is_d(8)
        && is_d(9)
        && matches!(b[10], b' ' | b'_')
        && is_d(11)
        && is_d(12)
        && is_d(13)
        && is_d(14)
        && is_d(15)
        && is_d(16))
    {
        return None;
    }
    let mut ts = [0u8; 17];
    ts.copy_from_slice(&b[..17]);
    ts[10] = b' ';
    let tail = &s[17..];
    if tail.is_empty() {
        return Some((ts, 0));
    }
    let inner = tail.strip_prefix(" (").and_then(|t| t.strip_suffix(')'))?;
    if inner.is_empty() || !inner.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let n = inner.parse::<u32>().ok()?;
    Some((ts, n))
}

fn is_real_dir_nofollow(p: &Path) -> bool {
    fs::symlink_metadata(p).is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
}

fn is_real_file_nofollow(p: &Path) -> bool {
    fs::symlink_metadata(p).is_ok_and(|m| m.is_file() && !m.file_type().is_symlink())
}

fn prune_local_versions_batch(
    archived: &[(PathBuf, String)],
    style: Style,
    retain: usize,
) -> Result<()> {
    match style {
        Style::Folder => {
            let mut by_root: HashMap<&Path, HashSet<&str>> = HashMap::new();
            for (root, rel) in archived {
                by_root
                    .entry(root.as_path())
                    .or_default()
                    .insert(rel.as_str());
            }
            for (root, rels) in by_root {
                let versions_root = root.join(".shadowfilesync").join("versions");
                if !is_real_dir_nofollow(&versions_root) {
                    continue;
                }
                let mut tags: Vec<(([u8; 17], u32), PathBuf)> = Vec::new();
                if let Ok(rd) = fs::read_dir(&versions_root) {
                    for entry in rd.flatten() {
                        let p = entry.path();
                        if let Ok(tag) = entry.file_name().into_string()
                            && let Some(key) = parse_version_timestamp_tag(&tag)
                            && is_real_dir_nofollow(&p)
                        {
                            tags.push((key, p));
                        }
                    }
                }
                if tags.len() <= retain {
                    continue;
                }
                tags.sort_by_key(|(k, _)| *k);
                for rel in rels {
                    let mut copies: Vec<PathBuf> = Vec::new();
                    for (_, tag_dir) in &tags {
                        let candidate = tag_dir.join(rel);
                        if is_real_file_nofollow(&candidate) {
                            copies.push(candidate);
                        }
                    }
                    if copies.len() > retain {
                        for p in copies.iter().take(copies.len() - retain) {
                            clear_readonly_windows(p);
                            let _ = fs::remove_file(p);
                        }
                    }
                }
            }
        }
        Style::File => {
            type VersionTagKey = ([u8; 17], u32);
            // Collect versions per `(root, rel)` from BOTH:
            // 1. `.shadowfilesync/versions/.shadowfilesync/files/<parent>/<file_name> <stamp><ext>`
            //    (matching `sfs_protocol::types::remote_archive` exact grammar using `file_name` and `rfind('.')`)
            // 2. `.shadowfilesync/versions/<stamp>/<rel>` (Style::Folder fallback for >255-byte
            //    stamped names or `AncestorNotDir` conflicts).
            let mut unique_items: Vec<(&Path, &str)> = Vec::new();
            let mut seen_items: HashSet<(&Path, &str)> = HashSet::new();
            let mut by_files_dir: HashMap<PathBuf, HashMap<(String, String), usize>> =
                HashMap::new();
            let mut by_root: HashMap<&Path, Vec<(usize, &str)>> = HashMap::new();

            for (root, rel) in archived {
                let clean_rel = rel.trim_start_matches('/');
                if clean_rel.is_empty() || !seen_items.insert((root.as_path(), clean_rel)) {
                    continue;
                }
                let item_idx = unique_items.len();
                unique_items.push((root.as_path(), clean_rel));
                by_root
                    .entry(root.as_path())
                    .or_default()
                    .push((item_idx, clean_rel));

                let rel_p = Path::new(clean_rel);
                let Some(file_name) = rel_p.file_name().and_then(|s| s.to_str()) else {
                    continue;
                };
                let files_root = root
                    .join(".shadowfilesync")
                    .join("versions")
                    .join(".shadowfilesync")
                    .join("files");
                let dir = match rel_p.parent() {
                    Some(p) if !p.as_os_str().is_empty() => files_root.join(p),
                    _ => files_root,
                };
                let ext = file_name.rfind('.').map_or("", |i| &file_name[i..]);
                let prefix = format!("{file_name} ");
                by_files_dir
                    .entry(dir)
                    .or_default()
                    .insert((prefix, ext.to_owned()), item_idx);
            }

            let mut copies_by_item: Vec<Vec<(VersionTagKey, PathBuf)>> =
                vec![Vec::new(); unique_items.len()];

            for (dir, patterns) in by_files_dir {
                if !is_real_dir_nofollow(&dir) {
                    continue;
                }
                if let Ok(rd) = fs::read_dir(&dir) {
                    for entry in rd.flatten() {
                        let p = entry.path();
                        let Ok(name) = entry.file_name().into_string() else {
                            continue;
                        };
                        if !is_real_file_nofollow(&p) {
                            continue;
                        }
                        let (base, suffix) = match name.rfind('.') {
                            Some(i) => (&name[..i], &name[i..]),
                            None => (name.as_str(), ""),
                        };
                        let mut tag_start = None;
                        for (idx, ch) in base.match_indices(' ') {
                            let cand = &base[idx + ch.len()..];
                            if let Some(parsed) = parse_version_timestamp_tag(cand) {
                                tag_start = Some((idx + 1, parsed));
                                break;
                            }
                        }
                        if let Some((prefix_end, parsed)) = tag_start {
                            let key = (base[..prefix_end].to_owned(), suffix.to_owned());
                            if let Some(&item_idx) = patterns.get(&key) {
                                copies_by_item[item_idx].push((parsed, p));
                            }
                        }
                    }
                }
            }

            for (root, items) in by_root {
                let versions_root = root.join(".shadowfilesync").join("versions");
                if !is_real_dir_nofollow(&versions_root) {
                    continue;
                }
                let mut tags: Vec<(VersionTagKey, PathBuf)> = Vec::new();
                if let Ok(rd) = fs::read_dir(&versions_root) {
                    for entry in rd.flatten() {
                        let p = entry.path();
                        if let Ok(tag) = entry.file_name().into_string()
                            && let Some(key) = parse_version_timestamp_tag(&tag)
                            && is_real_dir_nofollow(&p)
                        {
                            tags.push((key, p));
                        }
                    }
                }
                if tags.is_empty() {
                    continue;
                }
                for (item_idx, rel) in items {
                    for (key, tag_dir) in &tags {
                        let candidate = tag_dir.join(rel);
                        if is_real_file_nofollow(&candidate) {
                            copies_by_item[item_idx].push((*key, candidate));
                        }
                    }
                }
            }

            for mut copies in copies_by_item {
                if copies.len() > retain {
                    copies.sort_by_key(|(k, _)| *k);
                    for (_, p) in copies.iter().take(copies.len() - retain) {
                        clear_readonly_windows(p);
                        let _ = fs::remove_file(p);
                    }
                }
            }
        }
        Style::Replace => {}
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn delete_local_sync_item(
    root: &Path,
    rel_path: &str,
    is_dir: bool,
    expected_size: u64,
    expected_mtime_sec: i64,
    expected_mtime_nsec: u32,
    expected_file_id: u64,
    policy: &SyncExecPolicy,
    host: &dyn PeerHost,
    cancel: &std::sync::atomic::AtomicBool,
    verified_del_dirs: &mut HashSet<String>,
) -> Result<bool> {
    let full = verify_existing_parents_nofollow_cached(root, rel_path, verified_del_dirs)?;
    let meta = match fs::symlink_metadata(&full) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    ensure!(
        !meta.file_type().is_symlink(),
        "拒绝删除符号链接：{rel_path}"
    );
    if is_dir {
        ensure!(meta.is_dir(), "本地路径类型在预览后发生变化：{rel_path}");
        match fs::remove_dir(&full) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) if e.kind() == std::io::ErrorKind::DirectoryNotEmpty => {
                policy.record_skipped_dir_del(rel_path);
                Ok(false)
            }
            Err(e) => Err(e).with_context(|| format!("删除本地目录失败：{rel_path}")),
        }
    } else {
        ensure!(meta.is_file(), "本地路径类型在预览后发生变化：{rel_path}");
        let (sec, nsec) = system_time_to_sec_nsec(meta.modified()?);
        let fid = meta_file_id(&meta);
        ensure!(
            meta.len() == expected_size
                && sec == expected_mtime_sec
                && nsec == expected_mtime_nsec
                && (expected_file_id == 0 || fid == 0 || fid == expected_file_id),
            "本地文件在预览后被修改，已中止删除：{rel_path}"
        );
        if policy.deletion == Deletion::Versions
            || (policy.deletion == Deletion::Recycle && host.supports_recycle_bin())
        {
            archive_local_existing(root, &full, rel_path, policy, host, cancel)
        } else {
            clear_readonly_windows(&full);
            fs::remove_file(&full)?;
            Ok(true)
        }
    }
}

/// Execute a previously previewed offline local-to-local directory sync with atomic staging,
/// post-preview modification guards, resilient per-file error isolation, and parallel copy workers.
pub fn execute_local_dir_sync(
    preview: &SyncPreview,
    host: &dyn PeerHost,
    progress: &Arc<SimpleProgress>,
) -> Result<TransferSummary> {
    execute_local_dir_sync_with_options(preview, host, None, progress)
}

/// Desktop-parity offline local-to-local sync execution supporting version archiving, post-write
/// verification, strict/resilient error handling, per-item overrides, and two-way history DB updates.
pub fn execute_local_dir_sync_with_options(
    preview: &SyncPreview,
    host: &dyn PeerHost,
    history_dir: Option<&Path>,
    progress: &Arc<SimpleProgress>,
) -> Result<TransferSummary> {
    let left_root = Path::new(&preview.local_root);
    let right_root = Path::new(&preview.remote_root);
    validate_distinct_non_overlapping_dirs(left_root, right_root)?;
    let policy = SyncExecPolicy::from_options(&preview.options);

    let mut right_dirs: Vec<String> = preview
        .items
        .iter()
        .filter(|i| i.action == SyncActionKind::MkdirRemote)
        .map(|i| {
            i.remote_rel_path
                .clone()
                .unwrap_or_else(|| i.rel_path.clone())
        })
        .collect();
    right_dirs.sort_by_key(|d| (d.matches('/').count(), d.clone()));
    right_dirs.dedup();

    let mut left_dirs: Vec<String> = preview
        .items
        .iter()
        .filter(|i| i.action == SyncActionKind::MkdirLocal)
        .map(|i| i.rel_path.clone())
        .collect();
    left_dirs.sort_by_key(|d| (d.matches('/').count(), d.clone()));
    left_dirs.dedup();

    let mut del_right: Vec<&SyncActionItem> = preview
        .items
        .iter()
        .filter(|i| i.action == SyncActionKind::DeleteRemote)
        .collect();
    del_right.sort_by_key(|i| (i.is_dir, std::cmp::Reverse(i.rel_path.matches('/').count())));

    let mut del_left: Vec<&SyncActionItem> = preview
        .items
        .iter()
        .filter(|i| i.action == SyncActionKind::DeleteLocal)
        .collect();
    del_left.sort_by_key(|i| (i.is_dir, std::cmp::Reverse(i.rel_path.matches('/').count())));

    struct LocalCopyTask<'a> {
        src_root: &'a Path,
        src_rel: &'a str,
        dst_root: &'a Path,
        dst_rel: &'a str,
        size: u64,
        src_mtime_sec: i64,
        src_mtime_nsec: u32,
        src_file_id: u64,
        dst_expected: LocalExpectation,
    }

    let mut copies: Vec<LocalCopyTask<'_>> =
        Vec::with_capacity(preview.upload_count.saturating_add(preview.download_count));
    for item in &preview.items {
        let right_rel = item
            .remote_rel_path
            .as_deref()
            .unwrap_or(item.rel_path.as_str());
        match item.action {
            SyncActionKind::Upload => {
                let dst_expected = if item.remote_exists {
                    LocalExpectation::MustMatch {
                        size: item.remote_size,
                        mtime_sec: item.remote_mtime_sec,
                        mtime_nsec: item.remote_mtime_nsec,
                        file_id: item.remote_file_id,
                    }
                } else {
                    LocalExpectation::MustBeAbsent
                };
                copies.push(LocalCopyTask {
                    src_root: left_root,
                    src_rel: &item.rel_path,
                    dst_root: right_root,
                    dst_rel: right_rel,
                    size: item.local_size,
                    src_mtime_sec: item.local_mtime_sec,
                    src_mtime_nsec: item.local_mtime_nsec,
                    src_file_id: item.local_file_id,
                    dst_expected,
                });
            }
            SyncActionKind::Download => {
                let dst_expected = if item.local_exists {
                    LocalExpectation::MustMatch {
                        size: item.local_size,
                        mtime_sec: item.local_mtime_sec,
                        mtime_nsec: item.local_mtime_nsec,
                        file_id: item.local_file_id,
                    }
                } else {
                    LocalExpectation::MustBeAbsent
                };
                copies.push(LocalCopyTask {
                    src_root: right_root,
                    src_rel: right_rel,
                    dst_root: left_root,
                    dst_rel: &item.rel_path,
                    size: item.remote_size,
                    src_mtime_sec: item.remote_mtime_sec,
                    src_mtime_nsec: item.remote_mtime_nsec,
                    src_file_id: item.remote_file_id,
                    dst_expected,
                });
            }
            _ => {}
        }
    }

    let total_items =
        (copies.len() + right_dirs.len() + left_dirs.len() + del_right.len() + del_left.len())
            as u64;
    progress.items_total.store(total_items, Relaxed);
    progress.bytes_total.store(preview.total_bytes, Relaxed);

    let mut summary = TransferSummary::default();
    let issues = IssueCollector::new();
    for item in &preview.items {
        if item.action == SyncActionKind::Conflict {
            issues.record(format!("跳过未解决冲突：{}", item.rel_path));
        }
    }

    // 1. Create directories on both sides shallowest-first
    let mut last_ui = Instant::now() - Duration::from_secs(1);
    for (root, rel) in right_dirs
        .iter()
        .map(|d| (right_root, d.as_str()))
        .chain(left_dirs.iter().map(|d| (left_root, d.as_str())))
    {
        progress.check()?;
        if last_ui.elapsed() >= Duration::from_millis(50) {
            progress.set_current(rel.to_owned());
            last_ui = Instant::now();
        }
        match create_dir_all_nofollow(root, rel) {
            Ok(_) => summary.dirs_created += 1,
            Err(e)
                if policy.continue_on_error
                    && !progress.stopping()
                    && !crate::platform::is_disk_full_error(&e) =>
            {
                issues.record_failed_rel(rel, format!("跳过创建目录 {rel}：{e:#}"));
            }
            Err(e) => return Err(e),
        }
        progress.items_done.fetch_add(1, Relaxed);
    }

    // 2. Copy files in parallel across adaptive workers (4 on desktop, 2 on Android to keep UFS/eMMC
    // saturated with low RAM), using best-effort extent preallocation, Linux kernel zero-copy
    // (`ioctl_ficlone` + chunked `copy_file_range`), and a decoupled 2-thread pipeline for large
    // userspace/verified copies.
    if !copies.is_empty() {
        let left_supports_syncfs = crate::fs_ops::supports_volume_syncfs(left_root);
        let right_supports_syncfs = crate::fs_ops::supports_volume_syncfs(right_root);
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let (left_dev, right_dev) = {
            use std::os::unix::fs::MetadataExt;
            (
                fs::metadata(left_root).ok().map(|m| m.dev()),
                fs::metadata(right_root).ok().map(|m| m.dev()),
            )
        };
        let max_workers = if cfg!(target_os = "android") { 2 } else { 4 };
        let workers = copies.len().min(max_workers);
        let solo_large = copies.iter().filter(|t| t.size >= 8 * 1024 * 1024).count() <= 1;
        let next_idx = std::sync::atomic::AtomicUsize::new(0);
        let files_ok = std::sync::atomic::AtomicU64::new(0);
        let bytes_ok = std::sync::atomic::AtomicU64::new(0);
        let fatal_abort = std::sync::atomic::AtomicBool::new(false);
        let fatal_err: std::sync::Mutex<Option<anyhow::Error>> = std::sync::Mutex::new(None);
        let copies_ref = &copies;
        let issues_ref = &issues;
        let policy_ref = &policy;
        let next_idx_ref = &next_idx;
        let files_ok_ref = &files_ok;
        let bytes_ok_ref = &bytes_ok;
        let fatal_abort_ref = &fatal_abort;
        let fatal_err_ref = &fatal_err;

        std::thread::scope(|s| {
            for w in 0..workers {
                let _ = std::thread::Builder::new()
                    .name(format!("sfs-local-sync-{w}"))
                    .spawn_scoped(s, move || {
                        let mut buf = vec![0u8; 256 * 1024];
                        let mut verified_src_left: HashSet<String> = HashSet::new();
                        let mut verified_src_right: HashSet<String> = HashSet::new();
                        let mut verified_dst_left: HashSet<String> = HashSet::new();
                        let mut verified_dst_right: HashSet<String> = HashSet::new();
                        let mut last_ui_w = Instant::now() - Duration::from_secs(1);

                        loop {
                            if fatal_abort_ref.load(std::sync::atomic::Ordering::Acquire) {
                                break;
                            }
                            if let Err(e) = progress.check() {
                                record_first_err(fatal_abort_ref, fatal_err_ref, e);
                                break;
                            }
                            let idx = next_idx_ref.fetch_add(1, Relaxed);
                            let Some(task) = copies_ref.get(idx) else {
                                break;
                            };
                            if last_ui_w.elapsed() >= Duration::from_millis(50) {
                                progress.set_current(task.src_rel.to_owned());
                                last_ui_w = Instant::now();
                            }
                            let mut copied_this_file = 0u64;
                            let copy_res = (|| -> Result<u64> {
                                let src_cache = if task.src_root == left_root {
                                    &mut verified_src_left
                                } else {
                                    &mut verified_src_right
                                };
                                let src_path = verify_existing_parents_nofollow_cached(
                                    task.src_root,
                                    task.src_rel,
                                    src_cache,
                                )?;
                                let (mut src_file, src_meta) =
                                    crate::platform::open_read_with_meta(&src_path).with_context(
                                        || format!("无法打开源文件：{}", task.src_rel),
                                    )?;
                                ensure!(
                                    src_meta.is_file() && !src_meta.file_type().is_symlink(),
                                    "源路径不再是普通文件：{}",
                                    task.src_rel
                                );
                                let (sec, nsec) = system_time_to_sec_nsec(src_meta.modified()?);
                                let fid = meta_file_id(&src_meta);
                                ensure!(
                                    src_meta.len() == task.size
                                        && sec == task.src_mtime_sec
                                        && nsec == task.src_mtime_nsec
                                        && (task.src_file_id == 0
                                            || fid == 0
                                            || fid == task.src_file_id),
                                    "源文件在预览后被修改，已跳过：{}",
                                    task.src_rel
                                );
                                #[cfg(unix)]
                                let mode = {
                                    use std::os::unix::fs::PermissionsExt;
                                    src_meta.permissions().mode()
                                };
                                #[cfg(not(unix))]
                                let mode = 0u32;

                                let dst_cache = if task.dst_root == left_root {
                                    &mut verified_dst_left
                                } else {
                                    &mut verified_dst_right
                                };
                                let dst_path = ensure_parent_nofollow_cached(
                                    task.dst_root,
                                    task.dst_rel,
                                    dst_cache,
                                )?;
                                let dst_parent = dst_path.parent().context("缺少目标父目录")?;
                                let mut tmp = StageFile::in_dir(dst_parent)?;
                                let mut hasher = policy_ref.verify.then(XxHash3_128::new);
                                let mut remaining = task.size;
                                #[allow(unused_mut)]
                                let mut used_ficlone = false;
                                let mut used_pipelined = false;

                                // Fast path A (Linux, !verify): attempt O(1) CoW reflink first
                                // before preallocating extents or advising sequential page cache reads.
                                // Strictly Linux-only (Android filesystems don't support FICLONE).
                                #[cfg(all(
                                    target_os = "linux",
                                    not(any(target_arch = "sparc", target_arch = "sparc64"))
                                ))]
                                if !policy_ref.verify
                                    && task.size >= 64 * 1024
                                    && task.size <= 256 * 1024 * 1024
                                {
                                    progress.check()?;
                                    if fatal_abort_ref.load(std::sync::atomic::Ordering::Acquire) {
                                        bail!("操作已取消");
                                    }
                                    match rustix::fs::ioctl_ficlone(tmp.as_file(), &src_file) {
                                        Ok(()) => {
                                            used_ficlone = true;
                                            copied_this_file = task.size;
                                            remaining = 0;
                                            progress.add_bytes(task.size);
                                        }
                                        Err(
                                            e @ (rustix::io::Errno::NOSPC
                                            | rustix::io::Errno::DQUOT),
                                        ) => return Err(e.into()),
                                        #[allow(unreachable_patterns)]
                                        Err(
                                            rustix::io::Errno::NOTSUP
                                            | rustix::io::Errno::XDEV
                                            | rustix::io::Errno::INVAL
                                            | rustix::io::Errno::OPNOTSUPP
                                            | rustix::io::Errno::NOTTY,
                                        ) => {}
                                        Err(_) => {
                                            if tmp.as_file().metadata()?.len() != 0 {
                                                tmp.as_file().set_len(0)?;
                                                std::io::Seek::rewind(tmp.as_file_mut())?;
                                            }
                                        }
                                    }
                                }

                                if remaining > 0 {
                                    if task.size >= 4 * 1024 * 1024 {
                                        prepare_nocache_before_io(&src_file);
                                    }
                                    if task.size >= 256 * 1024 {
                                        crate::platform::preallocate_file(tmp.as_file(), task.size);
                                    }
                                }

                                // Fast path B (Linux, !verify): kernel zero-copy via chunked
                                // `copy_file_range` (4 MiB chunks) with responsive cancellation checks.
                                // Strictly Linux-only: Android 8–13 Zygote seccomp-bpf kills apps with
                                // SIGSYS on raw `SYS_copy_file_range`.
                                #[cfg(target_os = "linux")]
                                if !policy_ref.verify && remaining >= 64 * 1024 {
                                    const CFR_CHUNK: u64 = 4 * 1024 * 1024;
                                    while remaining > 0 {
                                        progress.check()?;
                                        if fatal_abort_ref
                                            .load(std::sync::atomic::Ordering::Acquire)
                                        {
                                            bail!("操作已取消");
                                        }
                                        let want = remaining.min(CFR_CHUNK) as usize;
                                        match rustix::fs::copy_file_range(
                                            &src_file,
                                            None,
                                            tmp.as_file(),
                                            None,
                                            want,
                                        ) {
                                            Ok(0) => break,
                                            Ok(n) => {
                                                let n64 = n as u64;
                                                remaining = remaining.saturating_sub(n64);
                                                copied_this_file += n64;
                                                progress.add_bytes(n64);
                                            }
                                            Err(rustix::io::Errno::INTR) => continue,
                                            Err(
                                                e @ (rustix::io::Errno::NOSPC
                                                | rustix::io::Errno::DQUOT),
                                            ) => return Err(e.into()),
                                            Err(_) => break,
                                        }
                                    }
                                }

                                // Fast path C: decoupled 2-thread producer-consumer pipeline for large
                                // userspace copies (>= 8 MiB, e.g. `verify == true`, non-Linux, or
                                // `copy_file_range` fallback), when a single worker or solo large file
                                // is active so we never oversubscribe CPU cores.
                                if remaining >= 8 * 1024 * 1024 && (workers <= 1 || solo_large) {
                                    used_pipelined = copy_large_pipelined(
                                        &mut src_file,
                                        tmp.as_file_mut(),
                                        task.src_rel,
                                        &mut remaining,
                                        &mut copied_this_file,
                                        &mut hasher,
                                        progress,
                                        fatal_abort_ref,
                                    )?;
                                }

                                // Buffered copy / tail fallback: lazily grow from 256 KiB to 1 MiB
                                // once encountering a >= 512 KiB copy so tiny-file syncs stay lean.
                                if remaining > 0 {
                                    if remaining >= 512 * 1024 && buf.len() < 1024 * 1024 {
                                        buf.resize(1024 * 1024, 0);
                                    }
                                    use std::io::Read;
                                    while remaining > 0 {
                                        progress.check()?;
                                        if fatal_abort_ref
                                            .load(std::sync::atomic::Ordering::Acquire)
                                        {
                                            bail!("操作已取消");
                                        }
                                        let want = remaining.min(buf.len() as u64) as usize;
                                        let n = loop {
                                            match src_file.read(&mut buf[..want]) {
                                                Ok(n) => break n,
                                                Err(e)
                                                    if e.kind()
                                                        == std::io::ErrorKind::Interrupted =>
                                                {
                                                    progress.check()?;
                                                    if fatal_abort_ref
                                                        .load(std::sync::atomic::Ordering::Acquire)
                                                    {
                                                        bail!("操作已取消");
                                                    }
                                                }
                                                Err(e) => return Err(e.into()),
                                            }
                                        };
                                        if n == 0 {
                                            bail!("源文件在复制期间被截断：{}", task.src_rel);
                                        }
                                        if let Some(ref mut h) = hasher {
                                            h.write(&buf[..n]);
                                        }
                                        tmp.as_file_mut().write_all(&buf[..n])?;
                                        let n64 = n as u64;
                                        remaining -= n64;
                                        copied_this_file += n64;
                                        progress.add_bytes(n64);
                                    }
                                }
                                if !used_ficlone && !used_pipelined {
                                    use std::io::Read;
                                    let mut extra = [0u8; 1];
                                    let n = loop {
                                        match src_file.read(&mut extra) {
                                            Ok(n) => break n,
                                            Err(e)
                                                if e.kind() == std::io::ErrorKind::Interrupted =>
                                            {
                                                progress.check()?;
                                                if fatal_abort_ref
                                                    .load(std::sync::atomic::Ordering::Acquire)
                                                {
                                                    bail!("操作已取消");
                                                }
                                            }
                                            Err(e) => return Err(e.into()),
                                        }
                                    };
                                    if n > 0 {
                                        bail!("源文件在复制期间变大：{}", task.src_rel);
                                    }
                                }
                                let after_meta = src_file.metadata()?;
                                let (after_sec, after_nsec) =
                                    system_time_to_sec_nsec(after_meta.modified()?);
                                ensure!(
                                    after_meta.len() == task.size
                                        && after_sec == sec
                                        && after_nsec == nsec,
                                    "源文件在复制期间发生变化：{}",
                                    task.src_rel
                                );
                                apply_modified(tmp.as_file(), sec, nsec)?;
                                let _ = apply_unix_mode(tmp.as_file(), mode);
                                let dst_supports_syncfs = if task.dst_root == left_root {
                                    left_supports_syncfs
                                } else {
                                    right_supports_syncfs
                                };
                                #[cfg(any(target_os = "linux", target_os = "android"))]
                                let effective_syncfs = {
                                    use std::os::unix::fs::MetadataExt;
                                    let dst_root_dev = if task.dst_root == left_root {
                                        left_dev
                                    } else {
                                        right_dev
                                    };
                                    let stage_on_root_dev = tmp
                                        .as_file()
                                        .metadata()
                                        .ok()
                                        .zip(dst_root_dev)
                                        .is_some_and(|(m, d)| m.dev() == d);
                                    dst_supports_syncfs && stage_on_root_dev
                                };
                                #[cfg(not(any(target_os = "linux", target_os = "android")))]
                                let effective_syncfs = dst_supports_syncfs;
                                if let Some(h) = hasher {
                                    let expected_digest = h.finish_128().to_le_bytes();
                                    crate::platform::sync_file_durable(tmp.as_file(), true)?;
                                    crate::fs_ops::verify_file_stage_until(
                                        tmp.as_file_mut(),
                                        task.size,
                                        expected_digest,
                                        || {
                                            progress.stopping()
                                                || fatal_abort_ref
                                                    .load(std::sync::atomic::Ordering::Acquire)
                                        },
                                    )?;
                                } else if matches!(
                                    task.dst_expected,
                                    LocalExpectation::MustMatch { .. }
                                ) || !effective_syncfs
                                {
                                    #[cfg(any(target_os = "linux", target_os = "android"))]
                                    let full = !effective_syncfs;
                                    #[cfg(not(any(target_os = "linux", target_os = "android")))]
                                    let full = true;
                                    crate::platform::sync_file_durable(tmp.as_file(), full)?;
                                }
                                if task.size >= 4 * 1024 * 1024 {
                                    drop_page_cache(&src_file);
                                    if !policy_ref.verify {
                                        drop_page_cache(tmp.as_file());
                                    }
                                }
                                let stage = PeerStage::seal(tmp, task.size)?;
                                #[cfg(any(target_os = "linux", target_os = "android"))]
                                let sync_parent = !effective_syncfs;
                                #[cfg(all(
                                    unix,
                                    not(any(target_os = "linux", target_os = "android"))
                                ))]
                                let sync_parent = true;
                                #[cfg(not(unix))]
                                let sync_parent = false;
                                persist_downloaded_stage_with_policy_ex(
                                    stage,
                                    task.dst_root,
                                    &dst_path,
                                    task.dst_rel,
                                    Some(task.dst_expected),
                                    policy_ref,
                                    host,
                                    &progress.cancel,
                                    sync_parent,
                                )?;
                                host.on_file_published(&dst_path);
                                Ok(task.size)
                            })();

                            match copy_res {
                                Ok(sz) => {
                                    files_ok_ref.fetch_add(1, Relaxed);
                                    bytes_ok_ref.fetch_add(sz, Relaxed);
                                }
                                Err(e) => {
                                    if copied_this_file > 0 {
                                        progress.sub_bytes(copied_this_file);
                                    }
                                    if !policy_ref.continue_on_error
                                        || progress.stopping()
                                        || fatal_abort_ref
                                            .load(std::sync::atomic::Ordering::Acquire)
                                        || crate::platform::is_disk_full_error(&e)
                                    {
                                        record_first_err(fatal_abort_ref, fatal_err_ref, e);
                                        break;
                                    }
                                    issues_ref.record_failed_rel(
                                        task.src_rel,
                                        format!("跳过复制 {}：{e:#}", task.src_rel),
                                    );
                                }
                            }
                            progress.items_done.fetch_add(1, Relaxed);
                        }
                    });
            }
        });

        if let Some(err) = fatal_err.into_inner().unwrap_or_else(|p| p.into_inner()) {
            return Err(err);
        }
        summary.files_transferred += files_ok.load(Relaxed);
        summary.bytes_transferred += bytes_ok.load(Relaxed);
    }

    if !left_dirs.is_empty() || copies.iter().any(|c| c.dst_root == left_root) {
        flush_local_volume(left_root)?;
    }
    if !right_dirs.is_empty() || copies.iter().any(|c| c.dst_root == right_root) {
        flush_local_volume(right_root)?;
    }

    // 3. Process deletions on both sides (files before dirs, deepest-first)
    let mut verified_del_left: HashSet<String> = HashSet::new();
    let mut verified_del_right: HashSet<String> = HashSet::new();
    let mut last_del_ui = Instant::now() - Duration::from_secs(1);

    for it in &del_right {
        progress.check()?;
        let rel = it
            .remote_rel_path
            .as_deref()
            .unwrap_or(it.rel_path.as_str());
        if last_del_ui.elapsed() >= Duration::from_millis(50) {
            progress.set_current(rel.to_owned());
            last_del_ui = Instant::now();
        }
        match delete_local_sync_item(
            right_root,
            rel,
            it.is_dir,
            it.remote_size,
            it.remote_mtime_sec,
            it.remote_mtime_nsec,
            it.remote_file_id,
            &policy,
            host,
            &progress.cancel,
            &mut verified_del_right,
        ) {
            Ok(true) => summary.items_deleted += 1,
            Ok(false) => {}
            Err(e)
                if policy.continue_on_error
                    && !progress.stopping()
                    && !crate::platform::is_disk_full_error(&e) =>
            {
                issues.record_failed_rel(rel, format!("跳过删除右侧项 {rel}：{e:#}"));
            }
            Err(e) => return Err(e),
        }
        progress.items_done.fetch_add(1, Relaxed);
    }

    for it in &del_left {
        progress.check()?;
        if last_del_ui.elapsed() >= Duration::from_millis(50) {
            progress.set_current(it.rel_path.clone());
            last_del_ui = Instant::now();
        }
        match delete_local_sync_item(
            left_root,
            &it.rel_path,
            it.is_dir,
            it.local_size,
            it.local_mtime_sec,
            it.local_mtime_nsec,
            it.local_file_id,
            &policy,
            host,
            &progress.cancel,
            &mut verified_del_left,
        ) {
            Ok(true) => summary.items_deleted += 1,
            Ok(false) => {}
            Err(e)
                if policy.continue_on_error
                    && !progress.stopping()
                    && !crate::platform::is_disk_full_error(&e) =>
            {
                issues.record_failed_rel(
                    &it.rel_path,
                    format!("跳过删除左侧项 {}：{e:#}", it.rel_path),
                );
            }
            Err(e) => return Err(e),
        }
        progress.items_done.fetch_add(1, Relaxed);
    }

    policy.prune_archived_versions();
    let failed_rels = issues.merge_into(&mut summary);
    if preview.options.use_history
        && let Some(hdir) = history_dir
    {
        let _ = save_post_sync_history(hdir, preview, &failed_rels, &policy);
    }
    Ok(summary)
}

// --- Internal helpers ---

const MAX_BATCH_RPC_ITEMS: usize = 4096;
const MAX_BATCH_RPC_PATH_BYTES: usize = 2 * 1024 * 1024;

thread_local! {
    #[cfg_attr(target_os = "android", allow(clippy::missing_const_for_thread_local))]
    static LOCAL_PIPELINE_POOL: std::cell::RefCell<Vec<Vec<u8>>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Decoupled 2-thread producer-consumer pipeline for large userspace copies (`>= 8 MiB`),
/// overlapping source read + optional `XXH3-128` hashing with destination writes using
/// 4 × 1 MiB reusable buffers (4 MiB peak RAM, reused via thread-local pool). Returns
/// `Ok(false)` only if spawning the scoped reader thread fails so the caller can seamlessly
/// fall back to buffered copying.
#[allow(clippy::too_many_arguments)]
fn copy_large_pipelined(
    src_file: &mut fs::File,
    dst_file: &mut fs::File,
    src_rel: &str,
    remaining: &mut u64,
    copied_this_file: &mut u64,
    hasher: &mut Option<XxHash3_128>,
    progress: &Arc<SimpleProgress>,
    fatal_abort: &std::sync::atomic::AtomicBool,
) -> Result<bool> {
    const PIPELINE_SLOTS: usize = 4;
    const PIPELINE_CHUNK_SIZE: usize = 1024 * 1024;

    let mut cached = LOCAL_PIPELINE_POOL.take();
    let (free_tx, free_rx) = crossbeam_channel::bounded::<Vec<u8>>(PIPELINE_SLOTS);
    let (full_tx, full_rx) = crossbeam_channel::bounded::<(Vec<u8>, usize)>(PIPELINE_SLOTS);
    for _ in 0..PIPELINE_SLOTS {
        let mut buf = cached.pop().unwrap_or_default();
        if buf.len() != PIPELINE_CHUNK_SIZE {
            buf.resize(PIPELINE_CHUNK_SIZE, 0);
        }
        let _ = free_tx.send(buf);
    }
    let stop_reader = std::sync::atomic::AtomicBool::new(false);
    let stop_reader_ref = &stop_reader;
    let initial_remaining = *remaining;
    let free_rx_ref = &free_rx;

    let result = std::thread::scope(|s| {
        let reader_handle = match std::thread::Builder::new()
            .name("sfs-local-reader".into())
            .spawn_scoped(s, move || -> Result<()> {
                use std::io::Read;
                let mut reader_remaining = initial_remaining;
                while reader_remaining > 0 {
                    if stop_reader_ref.load(std::sync::atomic::Ordering::Acquire) {
                        break;
                    }
                    progress.check()?;
                    if fatal_abort.load(std::sync::atomic::Ordering::Acquire) {
                        bail!("操作已取消");
                    }
                    let Ok(mut chunk) = free_rx_ref.recv() else {
                        break;
                    };
                    if stop_reader_ref.load(std::sync::atomic::Ordering::Acquire) {
                        break;
                    }
                    let want = reader_remaining.min(chunk.len() as u64) as usize;
                    let mut filled = 0;
                    while filled < want {
                        if stop_reader_ref.load(std::sync::atomic::Ordering::Acquire) {
                            return Ok(());
                        }
                        progress.check()?;
                        if fatal_abort.load(std::sync::atomic::Ordering::Acquire) {
                            bail!("操作已取消");
                        }
                        let n = match src_file.read(&mut chunk[filled..want]) {
                            Ok(n) => n,
                            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                            Err(e) => return Err(e.into()),
                        };
                        if n == 0 {
                            bail!("源文件在复制期间被截断：{src_rel}");
                        }
                        filled += n;
                    }
                    if let Some(h) = hasher.as_mut() {
                        h.write(&chunk[..filled]);
                    }
                    reader_remaining -= filled as u64;
                    if full_tx.send((chunk, filled)).is_err() {
                        return Ok(());
                    }
                }
                if reader_remaining == 0
                    && !stop_reader_ref.load(std::sync::atomic::Ordering::Acquire)
                {
                    let mut extra = [0u8; 1];
                    let n = loop {
                        if stop_reader_ref.load(std::sync::atomic::Ordering::Acquire) {
                            return Ok(());
                        }
                        progress.check()?;
                        if fatal_abort.load(std::sync::atomic::Ordering::Acquire) {
                            bail!("操作已取消");
                        }
                        match src_file.read(&mut extra) {
                            Ok(n) => break n,
                            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                            Err(e) => return Err(e.into()),
                        }
                    };
                    if n > 0 {
                        bail!("源文件在复制期间变大：{src_rel}");
                    }
                }
                Ok(())
            }) {
            Ok(h) => h,
            Err(_) => return Ok(false),
        };

        let mut writer_res: Result<()> = Ok(());
        while let Ok((chunk, n)) = full_rx.recv() {
            if let Err(e) = progress.check() {
                writer_res = Err(e);
                break;
            }
            if fatal_abort.load(std::sync::atomic::Ordering::Acquire) {
                writer_res = Err(anyhow::anyhow!("操作已取消"));
                break;
            }
            if let Err(e) = dst_file.write_all(&chunk[..n]) {
                writer_res = Err(e.into());
                break;
            }
            let n64 = n as u64;
            *remaining = remaining.saturating_sub(n64);
            *copied_this_file += n64;
            progress.add_bytes(n64);
            let _ = free_tx.send(chunk);
        }

        // Drop both channel endpoints immediately before joining so a blocked reader unblocks
        // with zero thread leaks on writer error or cancellation. On the normal path every
        // buffer has already been returned to `free_rx` and is reclaimed below.
        stop_reader.store(true, std::sync::atomic::Ordering::Release);
        drop(full_rx);
        drop(free_tx);

        let reader_res = reader_handle
            .join()
            .map_err(|_| anyhow::anyhow!("本地同步读取线程异常中断"))?;

        writer_res?;
        reader_res?;
        ensure!(*remaining == 0, "源文件在复制期间被截断：{src_rel}");
        Ok(true)
    });
    while let Ok(buf) = free_rx.try_recv() {
        if cached.len() < PIPELINE_SLOTS {
            cached.push(buf);
        }
    }
    cached.truncate(PIPELINE_SLOTS);
    LOCAL_PIPELINE_POOL.set(cached);
    result
}

fn record_first_err(
    abort: &std::sync::atomic::AtomicBool,
    root_err: &std::sync::Mutex<Option<anyhow::Error>>,
    err: anyhow::Error,
) {
    {
        let mut slot = root_err.lock().unwrap_or_else(|p| p.into_inner());
        if slot.is_none() {
            *slot = Some(err);
        }
    }
    abort.store(true, std::sync::atomic::Ordering::Release);
}

fn chunked_batch_mkdir(
    session: &PeerSession,
    remote_root: &str,
    dirs: &[String],
    policy: &SyncExecPolicy,
    progress: &SimpleProgress,
    issues: &IssueCollector,
) -> Result<u64> {
    let mut created = 0u64;
    let mut idx = 0usize;
    while idx < dirs.len() {
        progress.check()?;
        progress.set_current(dirs[idx].clone());
        let start = idx;
        let mut bytes = 0usize;
        let mut rel_dirs = Vec::new();
        while idx < dirs.len() && rel_dirs.len() < MAX_BATCH_RPC_ITEMS {
            let d = &dirs[idx];
            if !rel_dirs.is_empty() && bytes + d.len() + 32 > MAX_BATCH_RPC_PATH_BYTES {
                break;
            }
            bytes += d.len() + 32;
            rel_dirs.push((rel_dirs.len() as u32, d.clone()));
            idx += 1;
        }
        let chunk_count = rel_dirs.len() as u64;
        let outcomes = session.batch_mkdir(&BatchMkdirReq {
            require_absent: false,
            continue_on_error: policy.continue_on_error,
            root_path: remote_root.to_owned(),
            rel_dirs,
        })?;
        for o in outcomes {
            if o.ok {
                created += 1;
            } else {
                if !policy.continue_on_error || is_fatal_remote_msg(&o.error) {
                    bail!("创建远程目录失败：{}", o.error);
                }
                let dir_name = dirs
                    .get(start + o.op_id as usize)
                    .map(String::as_str)
                    .unwrap_or("");
                issues.record_failed_rel(
                    dir_name,
                    format!("跳过创建远程目录 {dir_name}：{}", o.error),
                );
            }
        }
        progress.items_done.fetch_add(chunk_count, Relaxed);
    }
    Ok(created)
}

fn chunked_batch_delete(
    session: &PeerSession,
    remote_root: &str,
    del_remote: &[&SyncActionItem],
    policy: &SyncExecPolicy,
    progress: &SimpleProgress,
    issues: &IssueCollector,
) -> Result<u64> {
    let mut deleted = 0u64;
    let mut idx = 0usize;
    while idx < del_remote.len() {
        progress.check()?;
        progress.set_current(del_remote[idx].rel_path.clone());
        let start = idx;
        let mut bytes = 0usize;
        let mut items = Vec::new();
        while idx < del_remote.len() && items.len() < MAX_BATCH_RPC_ITEMS {
            let it = del_remote[idx];
            let rel = it.remote_rel_path.as_deref().unwrap_or(&it.rel_path);
            if !items.is_empty() && bytes + rel.len() + 64 > MAX_BATCH_RPC_PATH_BYTES {
                break;
            }
            bytes += rel.len() + 64;
            items.push(BatchDeleteItem {
                op_id: items.len() as u32,
                rel_path: rel.to_owned(),
                is_dir: it.is_dir,
                expected_size: it.remote_size,
                expected_mtime_sec: it.remote_mtime_sec,
                expected_mtime_nsec: it.remote_mtime_nsec,
                expected_file_id: it.remote_file_id,
                expected_hash: None,
            });
            idx += 1;
        }
        let chunk_count = items.len() as u64;
        let outcomes = session.batch_delete(&BatchDeleteReq {
            retain: policy.version_retain > 0,
            continue_on_error: policy.continue_on_error,
            root_path: remote_root.to_owned(),
            deletion: policy.deletion,
            version_folder: String::new(),
            version_style: policy.version_style,
            timestamp_tag: policy.timestamp_tag.clone(),
            items,
        })?;
        for o in outcomes {
            if o.ok {
                if !o.skipped {
                    deleted += 1;
                } else if let Some(it) = del_remote.get(start + o.op_id as usize)
                    && it.is_dir
                {
                    policy.record_skipped_dir_del(&it.rel_path);
                }
            } else {
                if !policy.continue_on_error || is_fatal_remote_msg(&o.error) {
                    bail!("删除远程项失败：{}", o.error);
                }
                let rel = del_remote
                    .get(start + o.op_id as usize)
                    .map(|it| it.rel_path.as_str())
                    .unwrap_or("");
                issues.record_failed_rel(rel, format!("跳过删除远程项 {rel}：{}", o.error));
            }
        }
        progress.items_done.fetch_add(chunk_count, Relaxed);
    }
    Ok(deleted)
}

#[allow(clippy::too_many_arguments)]
fn upload_batches(
    session: &Arc<PeerSession>,
    remote_root: &str,
    small: &mut [UploadFile],
    large: &mut [UploadFile],
    lane_cap: usize,
    other_lanes: usize,
    policy: &SyncExecPolicy,
    progress: &Arc<SimpleProgress>,
    abort: &std::sync::atomic::AtomicBool,
    root_err: &std::sync::Mutex<Option<anyhow::Error>>,
    issues: &IssueCollector,
    summary: &mut TransferSummary,
) -> Result<()> {
    let run_small = |small: &mut [UploadFile], cap: usize, sibling: usize| -> Result<(u64, u64)> {
        if small.is_empty() {
            return Ok((0, 0));
        }
        small.sort_unstable_by(|a, b| a.rel.cmp(&b.rel));
        let done_files = std::sync::atomic::AtomicU64::new(0);
        let done_bytes = std::sync::atomic::AtomicU64::new(0);
        let fatal_err: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);
        let meta_by_op: HashMap<u32, (&str, u64)> = small
            .iter()
            .map(|f| (f.op_id, (f.rel.as_str(), f.source.size)))
            .collect();
        let gp = crate::host::GroupAbortProgress::new(progress.as_ref(), abort);
        let on_ack = |outcome: BatchOpOutcome| {
            let (rel, sz) = meta_by_op.get(&outcome.op_id).copied().unwrap_or(("", 0));
            if outcome.ok {
                policy.record_published_mtime(
                    rel,
                    outcome.published_mtime_sec,
                    outcome.published_mtime_nsec,
                );
                done_files.fetch_add(1, Relaxed);
                done_bytes.fetch_add(sz, Relaxed);
                progress.items_done.fetch_add(1, Relaxed);
            } else if !policy.continue_on_error || is_fatal_remote_msg(&outcome.error) {
                let msg = outcome.error;
                {
                    let mut slot = fatal_err.lock().unwrap_or_else(|e| e.into_inner());
                    if slot.is_none() {
                        *slot = Some(msg.clone());
                    }
                }
                record_first_err(abort, root_err, anyhow::anyhow!("小文件上传失败：{msg}"));
            } else {
                issues.record_failed_rel(rel, format!("跳过上传 {rel}：{}", outcome.error));
                progress.items_done.fetch_add(1, Relaxed);
            }
        };
        let lanes = BatchLanes {
            limit: cap,
            other: sibling,
        };
        let res = if policy.continue_on_error {
            session.stream_put_small_files_resilient(
                remote_root,
                small,
                policy.verify,
                policy.deletion,
                "",
                policy.version_style,
                &policy.timestamp_tag,
                policy.version_retain > 0,
                lanes,
                &gp,
                &on_ack,
            )
        } else {
            session.stream_put_small_files(
                remote_root,
                small,
                policy.verify,
                policy.deletion,
                "",
                policy.version_style,
                &policy.timestamp_tag,
                policy.version_retain > 0,
                lanes,
                &gp,
                &on_ack,
            )
        };
        if let Some(err) = fatal_err.into_inner().unwrap_or_else(|e| e.into_inner()) {
            anyhow::bail!("小文件上传失败：{err}");
        }
        res?;
        Ok((done_files.load(Relaxed), done_bytes.load(Relaxed)))
    };

    let run_large = |large: &mut [UploadFile], cap: usize, sibling: usize| -> Result<(u64, u64)> {
        if large.is_empty() {
            return Ok((0, 0));
        }
        large.sort_unstable_by_key(|f| std::cmp::Reverse(f.source.size));
        let width = cap.min(large.len()).max(1);
        let total_lanes = width + sibling;
        // Greedy LPT bin packing balances cumulative byte load across parallel lanes.
        let mut buckets: Vec<Vec<(&UploadFile, String)>> = (0..width).map(|_| Vec::new()).collect();
        let mut bucket_loads = vec![0u64; width];
        for f in large.iter() {
            let best = bucket_loads
                .iter()
                .enumerate()
                .min_by_key(|&(_, &load)| load)
                .map(|(i, _)| i)
                .unwrap_or(0);
            buckets[best].push((f, generate_token()));
            bucket_loads[best] = bucket_loads[best].saturating_add(f.source.size);
        }
        let done_files = std::sync::atomic::AtomicU64::new(0);
        let done_bytes = std::sync::atomic::AtomicU64::new(0);
        std::thread::scope(|scope| -> Result<()> {
            let mut handles = Vec::with_capacity(buckets.len());
            for bucket in buckets {
                if bucket.is_empty() {
                    continue;
                }
                let done_f = &done_files;
                let done_b = &done_bytes;
                handles.push(
                    std::thread::Builder::new()
                        .name("peer-mob-up".into())
                        .spawn_scoped(scope, move || -> Result<()> {
                            let gp = crate::host::GroupAbortProgress::new(progress.as_ref(), abort);
                            let mut fatal_err: Option<String> = None;
                            let mut on_done = |idx: usize, outcome: BatchOpOutcome, _: [u8; 16]| {
                                if outcome.ok {
                                    policy.record_published_mtime(
                                        &bucket[idx].0.rel,
                                        outcome.published_mtime_sec,
                                        outcome.published_mtime_nsec,
                                    );
                                    done_f.fetch_add(1, Relaxed);
                                    done_b.fetch_add(bucket[idx].0.source.size, Relaxed);
                                    progress.items_done.fetch_add(1, Relaxed);
                                } else if !policy.continue_on_error
                                    || is_fatal_remote_msg(&outcome.error)
                                {
                                    let msg = outcome.error;
                                    if fatal_err.is_none() {
                                        fatal_err = Some(msg.clone());
                                    }
                                    record_first_err(
                                        abort,
                                        root_err,
                                        anyhow::anyhow!("大文件上传失败：{msg}"),
                                    );
                                } else {
                                    issues.record_failed_rel(
                                        &bucket[idx].0.rel,
                                        format!(
                                            "跳过上传 {}：{}",
                                            bucket[idx].0.rel, outcome.error
                                        ),
                                    );
                                    progress.items_done.fetch_add(1, Relaxed);
                                }
                            };
                            let res = if policy.continue_on_error {
                                session.put_large_files_pipelined_resilient(
                                    remote_root,
                                    &bucket,
                                    policy.deletion,
                                    "",
                                    policy.version_style,
                                    &policy.timestamp_tag,
                                    policy.version_retain > 0,
                                    total_lanes,
                                    policy.verify,
                                    &gp,
                                    &mut on_done,
                                )
                            } else {
                                session.put_large_files_pipelined(
                                    remote_root,
                                    &bucket,
                                    policy.deletion,
                                    "",
                                    policy.version_style,
                                    &policy.timestamp_tag,
                                    policy.version_retain > 0,
                                    total_lanes,
                                    policy.verify,
                                    &gp,
                                    &mut on_done,
                                )
                            };
                            let lane_res = match (res, fatal_err) {
                                (_, Some(err)) => Err(anyhow::anyhow!("大文件上传失败：{err}")),
                                (Err(e), None) => Err(e),
                                (Ok(()), None) => Ok(()),
                            };
                            if let Err(e) = lane_res {
                                record_first_err(abort, root_err, e);
                            }
                            Ok(())
                        })?,
                );
            }
            for h in handles {
                h.join()
                    .map_err(|_| anyhow::anyhow!("大文件上传线程中断"))??;
            }
            Ok(())
        })?;
        if abort.load(std::sync::atomic::Ordering::Acquire) {
            bail!("大文件上传已中止");
        }
        Ok((done_files.load(Relaxed), done_bytes.load(Relaxed)))
    };

    if !small.is_empty() && !large.is_empty() && lane_cap >= 2 {
        // Overlap small & large upload waves with exact Budget sharing so neither starves the other!
        let small_lanes = (lane_cap / 2).max(1);
        let large_lanes = lane_cap.saturating_sub(small_lanes).min(large.len()).max(1);
        let (sr, lr) = std::thread::scope(|s| {
            let sh = s.spawn(|| {
                let r = run_small(small, small_lanes, other_lanes + large_lanes);
                if let Err(e) = r {
                    record_first_err(abort, root_err, e);
                    return Err(anyhow::anyhow!("小文件上传已中止"));
                }
                r
            });
            let lh = s.spawn(|| {
                let r = run_large(large, large_lanes, other_lanes + small_lanes);
                if let Err(e) = r {
                    record_first_err(abort, root_err, e);
                    return Err(anyhow::anyhow!("大文件上传已中止"));
                }
                r
            });
            (
                sh.join()
                    .map_err(|_| anyhow::anyhow!("小文件上传线程中断"))
                    .and_then(|r| r),
                lh.join()
                    .map_err(|_| anyhow::anyhow!("大文件上传线程中断"))
                    .and_then(|r| r),
            )
        });
        let (sf, sb) = sr?;
        let (lf, lb) = lr?;
        summary.files_transferred += sf + lf;
        summary.bytes_transferred += sb + lb;
    } else {
        if !small.is_empty() {
            let (sf, sb) = run_small(small, lane_cap, other_lanes)?;
            summary.files_transferred += sf;
            summary.bytes_transferred += sb;
        }
        if !large.is_empty() {
            let (lf, lb) = run_large(large, lane_cap, other_lanes)?;
            summary.files_transferred += lf;
            summary.bytes_transferred += lb;
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum LocalExpectation {
    MustBeAbsent,
    MustMatch {
        size: u64,
        mtime_sec: i64,
        mtime_nsec: u32,
        file_id: u64,
    },
}

struct SmallDownloadItem {
    op_id: u32,
    remote_rel: String,
    local_rel: String,
    size: u64,
    remote_mtime_sec: i64,
    remote_mtime_nsec: u32,
    remote_file_id: u64,
    check_remote_mtime: bool,
    expected_local: Option<LocalExpectation>,
}

struct LargeDownloadItem {
    remote_rel: String,
    local_rel: String,
    size: u64,
    expected_remote: FileExpectation,
    expected_local: Option<LocalExpectation>,
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn persist_downloaded_stage_with_policy(
    stage: PeerStage,
    root: &Path,
    dst: &Path,
    local_rel: &str,
    expected_local: Option<LocalExpectation>,
    policy: &SyncExecPolicy,
    host: &dyn PeerHost,
    cancel: &std::sync::atomic::AtomicBool,
) -> Result<()> {
    persist_downloaded_stage_with_policy_ex(
        stage,
        root,
        dst,
        local_rel,
        expected_local,
        policy,
        host,
        cancel,
        cfg!(all(
            unix,
            not(any(target_os = "linux", target_os = "android"))
        )),
    )
}

#[allow(clippy::too_many_arguments)]
fn persist_downloaded_stage_with_policy_ex(
    stage: PeerStage,
    root: &Path,
    dst: &Path,
    local_rel: &str,
    expected_local: Option<LocalExpectation>,
    policy: &SyncExecPolicy,
    host: &dyn PeerHost,
    cancel: &std::sync::atomic::AtomicBool,
    sync_parent: bool,
) -> Result<()> {
    let actual_mtime = stage
        .metadata()
        .modified()
        .ok()
        .map(system_time_to_sec_nsec);
    match expected_local {
        None => {
            stage.check()?;
            clear_readonly_windows(dst);
            stage.persist(dst, true)?;
        }
        Some(LocalExpectation::MustBeAbsent) => {
            stage
                .persist(dst, false)
                .with_context(|| format!("本地文件在预览后被新建，已中止覆盖：{local_rel}"))?;
        }
        Some(LocalExpectation::MustMatch {
            size,
            mtime_sec,
            mtime_nsec,
            file_id,
        }) => {
            let meta = fs::symlink_metadata(dst)
                .with_context(|| format!("本地文件在预览后已消失：{local_rel}"))?;
            ensure!(
                meta.is_file() && !meta.file_type().is_symlink(),
                "本地路径类型在预览后发生变化：{local_rel}"
            );
            let (sec, nsec) = system_time_to_sec_nsec(meta.modified()?);
            let fid = meta_file_id(&meta);
            ensure!(
                meta.len() == size
                    && sec == mtime_sec
                    && nsec == mtime_nsec
                    && (file_id == 0 || fid == 0 || fid == file_id),
                "本地文件在预览后被修改，已中止覆盖：{local_rel}"
            );
            stage.check()?;
            if policy.deletion == Deletion::Versions {
                let sec_pol = SecurityPolicy::new(
                    PathBuf::from("/__sfs_local_archive_sentinel__"),
                    AccessScope::FullAccess,
                    false,
                );
                let ok_pol = || Ok(());
                crate::fs_ops::archive_and_commit(
                    &sec_pol,
                    root,
                    local_rel,
                    None,
                    policy.version_style,
                    &policy.timestamp_tag,
                    false,
                    sync_parent,
                    cancel,
                    &ok_pol,
                    |target| stage.persist(target, false),
                )?;
                policy.record_archived(root, local_rel);
            } else if policy.deletion == Deletion::Recycle && host.supports_recycle_bin() {
                let mut stage_slot = Some(stage);
                let handled = host.try_atomic_recycle_replace(dst, &mut |p| {
                    let s = stage_slot.take().context("缺少待提交临时文件")?;
                    s.persist(p, true)
                })?;
                if !handled {
                    let s = stage_slot.take().context("缺少待提交临时文件")?;
                    let dir = tempfile::Builder::new()
                        .prefix(".shadow-")
                        .suffix(".sfs_tmp")
                        .tempdir_in(dst.parent().context("目标缺少父目录")?)?;
                    let backup = dir.path().join(dst.file_name().context("目标缺少文件名")?);
                    let dir = dir.keep();
                    clear_readonly_windows(dst);
                    let result = crate::fs_ops::move_and_commit(dst, &backup, |target| {
                        s.persist(target, false)
                    });
                    if result.is_ok() {
                        let _ = host.recycle_file(&backup);
                    }
                    let _ = fs::remove_dir(dir);
                    result?;
                }
            } else {
                clear_readonly_windows(dst);
                stage.persist(dst, true)?;
            }
        }
    }
    if sync_parent {
        crate::fs_ops::sync_parent_dir_checked(dst)?;
    }
    if let Some((p_sec, p_nsec)) = actual_mtime {
        policy.record_published_mtime(local_rel, p_sec, p_nsec);
    }
    Ok(())
}

fn flush_local_volume(dir_path: &Path) -> Result<()> {
    #[cfg(target_os = "linux")]
    {
        let dir = fs::File::open(dir_path).context("同步落盘失败")?;
        if crate::fs_ops::is_syncfs_trusted_fd(&dir) {
            rustix::fs::syncfs(&dir).context("同步落盘失败")?;
        } else {
            match dir.sync_all() {
                Ok(()) => {}
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::Unsupported
                            | std::io::ErrorKind::InvalidInput
                            | std::io::ErrorKind::PermissionDenied
                    ) => {}
                Err(e) => return Err(anyhow::Error::new(e).context("同步落盘失败")),
            }
        }
    }
    #[cfg(target_os = "android")]
    {
        let dir = fs::File::open(dir_path).context("同步落盘失败")?;
        let mut need_dir_sync = !crate::fs_ops::is_syncfs_trusted_fd(&dir);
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
                Err(e) => return Err(anyhow::Error::new(e).context("同步落盘失败")),
            }
        }
        if need_dir_sync {
            match dir.sync_all() {
                Ok(()) => {}
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::Unsupported
                            | std::io::ErrorKind::InvalidInput
                            | std::io::ErrorKind::PermissionDenied
                    ) => {}
                Err(e) => return Err(anyhow::Error::new(e).context("同步落盘失败")),
            }
        }
    }
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        let dir = fs::File::open(dir_path).context("同步落盘失败")?;
        crate::platform::sync_apple_durable(&dir, true).context("同步落盘失败")?;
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
        let dir = fs::File::open(dir_path).context("同步落盘失败")?;
        match dir.sync_all() {
            Ok(()) => {}
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::Unsupported
                        | std::io::ErrorKind::InvalidInput
                        | std::io::ErrorKind::PermissionDenied
                ) => {}
            Err(e) => return Err(anyhow::Error::new(e).context("同步落盘失败")),
        }
    }
    #[cfg(not(unix))]
    let _ = dir_path;
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn small_download_full_sync(supports_syncfs: bool, on_root_dev: bool, verify: bool) -> bool {
    !supports_syncfs || !on_root_dev || (cfg!(target_os = "linux") && verify)
}

fn small_download_needs_flush(
    verify: bool,
    allow_defer_new_small: bool,
    exp: Option<LocalExpectation>,
    dst: &Path,
) -> bool {
    if verify {
        return true;
    }
    match exp {
        Some(LocalExpectation::MustBeAbsent) => !allow_defer_new_small,
        None => !allow_defer_new_small || fs::symlink_metadata(dst).is_ok(),
        Some(LocalExpectation::MustMatch { .. }) => true,
    }
}

#[allow(clippy::too_many_arguments)]
fn download_batches(
    session: &Arc<PeerSession>,
    remote_root: &str,
    local_dir: &Path,
    small: &[SmallDownloadItem],
    large: &[LargeDownloadItem],
    lane_cap: usize,
    other_lanes: usize,
    policy: &SyncExecPolicy,
    host: &dyn PeerHost,
    progress: &Arc<SimpleProgress>,
    abort: &std::sync::atomic::AtomicBool,
    root_err: &std::sync::Mutex<Option<anyhow::Error>>,
    issues: &IssueCollector,
    summary: &mut TransferSummary,
) -> Result<()> {
    let run_small = |small: &[SmallDownloadItem],
                     cap: usize,
                     sibling: usize|
     -> Result<(u64, u64)> {
        if small.is_empty() {
            return Ok((0, 0));
        }
        let wire_items: Vec<(u32, String, u64, u64)> = small
            .iter()
            .map(|it| (it.op_id, it.remote_rel.clone(), it.size, it.remote_file_id))
            .collect();
        let item_by_op: HashMap<u32, &SmallDownloadItem> =
            small.iter().map(|it| (it.op_id, it)).collect();
        let done_files = std::sync::atomic::AtomicU64::new(0);
        let done_bytes = std::sync::atomic::AtomicU64::new(0);
        let handle_budget = crate::fs_ops::stage_handle_budget();
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let supports_syncfs = crate::fs_ops::supports_volume_syncfs(local_dir);
        #[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
        let root_dev = {
            use std::os::unix::fs::MetadataExt;
            fs::metadata(local_dir).ok().map(|m| m.dev())
        };
        #[cfg(target_os = "macos")]
        let root_fullfsync = crate::fs_ops::supports_fullfsync(local_dir);
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let allow_defer_new_small = supports_syncfs;
        #[cfg(target_os = "macos")]
        let allow_defer_new_small = root_fullfsync;
        #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
        let allow_defer_new_small = false;
        let gp = crate::host::GroupAbortProgress::new(progress.as_ref(), abort);
        let small_fatal: std::sync::Mutex<Option<anyhow::Error>> = std::sync::Mutex::new(None);
        let on_item_err = |op_id: u32, err: String| {
            let rel = item_by_op
                .get(&op_id)
                .map(|it| it.local_rel.as_str())
                .unwrap_or("");
            if !policy.continue_on_error || is_fatal_remote_msg(&err) {
                let e = anyhow::anyhow!("下载 {rel} 失败：{err}");
                let mut slot = small_fatal.lock().unwrap_or_else(|e| e.into_inner());
                if slot.is_none() {
                    *slot = Some(anyhow::anyhow!("{e:#}"));
                }
                record_first_err(abort, root_err, e);
            } else {
                issues.record_failed_rel(rel, format!("跳过下载 {rel}：{err}"));
                progress.items_done.fetch_add(1, Relaxed);
            }
        };
        let on_ready = |rx: crate::client::IncomingFiles| -> Result<()> {
            let mut verified_dirs: HashSet<String> = HashSet::new();
            let mut last_ui = Instant::now() - Duration::from_secs(1);
            type StagedSmall<'a> = (
                PathBuf,
                &'a str,
                Option<LocalExpectation>,
                PeerStage,
                u64,
                [u8; 16],
            );
            let mut staged_batch: Vec<StagedSmall<'_>> = Vec::with_capacity(handle_budget);
            let flush_batch = |batch: &mut Vec<StagedSmall<'_>>| -> Result<()> {
                if batch.is_empty() {
                    return Ok(());
                }
                // Brand-new small files skip per-file full sync on trusted Linux/Android volumes
                // (deferred to final `flush_local_volume` `syncfs()` barrier) and use fast
                // `F_BARRIERFSYNC` on macOS local APFS/journaled-HFS+ mounts (`root_fullfsync`,
                // sealed by final directory `F_FULLFSYNC`). On Linux/Android FUSE/sdcardfs/SMB/9P
                // (`!supports_syncfs`), macOS non-APFS/non-journaled/network/FUSE mounts
                // (`!root_fullfsync`), nested submounts (`stage_dev != root_dev` on
                // Linux/Android/macOS), Windows/iOS/BSD (`allow_defer_new_small == false`),
                // overwrites (`MustMatch` or quick-receive `None` where `dst` exists), and
                // verified files, stages always durably flush (and sync parent dirs on
                // untrusted/off-root mounts) before atomic publish.
                #[cfg(any(target_os = "linux", target_os = "android"))]
                let all_on_root_dev = {
                    use std::os::unix::fs::MetadataExt;
                    batch
                        .iter()
                        .all(|(_, _, _, stage, _, _)| Some(stage.metadata().dev()) == root_dev)
                };
                let needs_flush: Vec<bool> = batch
                    .iter()
                    .map(|(dst, _, exp, stage, _, _)| {
                        #[cfg(any(
                            target_os = "linux",
                            target_os = "android",
                            target_os = "macos"
                        ))]
                        let allow_defer = {
                            use std::os::unix::fs::MetadataExt;
                            allow_defer_new_small && Some(stage.metadata().dev()) == root_dev
                        };
                        #[cfg(not(any(
                            target_os = "linux",
                            target_os = "android",
                            target_os = "macos"
                        )))]
                        let allow_defer = {
                            let _ = stage;
                            allow_defer_new_small
                        };
                        small_download_needs_flush(policy.verify, allow_defer, *exp, dst)
                    })
                    .collect();
                let any_flush = needs_flush.iter().any(|&v| v);
                let any_stage_sync = any_flush || cfg!(target_os = "macos");
                let mut synced_volume = !any_stage_sync;
                #[cfg(any(target_os = "linux", target_os = "android"))]
                if supports_syncfs && all_on_root_dev && any_flush && batch.len() > 1 {
                    use std::os::unix::fs::MetadataExt;
                    let mut volumes = HashSet::new();
                    #[allow(unused_mut)]
                    let mut ok = true;
                    for (_, _, _, stage, _, _) in batch.iter() {
                        if volumes.insert(stage.metadata().dev()) {
                            match rustix::fs::syncfs(stage.file()) {
                                Ok(()) => {}
                                #[cfg(target_os = "android")]
                                Err(
                                    rustix::io::Errno::NOSYS
                                    | rustix::io::Errno::PERM
                                    | rustix::io::Errno::ACCESS
                                    | rustix::io::Errno::INVAL
                                    | rustix::io::Errno::OPNOTSUPP,
                                ) => {
                                    ok = false;
                                    break;
                                }
                                Err(e) => return Err(e.into()),
                            }
                        }
                    }
                    synced_volume = ok;
                }
                let sync_one_stage = |stage: &PeerStage, item_needs_flush: bool| -> Result<()> {
                    if item_needs_flush {
                        #[cfg(any(target_os = "linux", target_os = "android"))]
                        let full_sync = {
                            use std::os::unix::fs::MetadataExt;
                            let on_root_dev = Some(stage.metadata().dev()) == root_dev;
                            small_download_full_sync(supports_syncfs, on_root_dev, policy.verify)
                        };
                        #[cfg(not(any(target_os = "linux", target_os = "android")))]
                        let full_sync = true;
                        crate::platform::sync_file_durable(stage.file(), full_sync)?;
                    }
                    #[cfg(target_os = "macos")]
                    if !item_needs_flush {
                        crate::platform::sync_apple_fsync(stage.file())
                            .map_err(|e| anyhow::Error::new(e).context("落盘失败，未提交文件"))?;
                    }
                    Ok(())
                };
                let mut sync_iter = if !synced_volume && batch.len() > 1 {
                    use rayon::prelude::*;
                    let results: Vec<Result<()>> = batch
                        .par_iter()
                        .enumerate()
                        .map(|(i, (_, _, _, stage, _, _))| sync_one_stage(stage, needs_flush[i]))
                        .collect();
                    synced_volume = true;
                    results.into_iter()
                } else {
                    Vec::new().into_iter()
                };
                for (
                    (dst, local_rel, expected_local, stage, len, expected_digest),
                    item_needs_flush,
                ) in batch.drain(..).zip(needs_flush)
                {
                    let sync_res = sync_iter.next();
                    let pub_res: Result<()> = (|| {
                        if let Some(sr) = sync_res {
                            sr?;
                        } else if !synced_volume {
                            sync_one_stage(&stage, item_needs_flush)?;
                        }
                        if policy.verify {
                            let mut f = stage.file().try_clone()?;
                            crate::fs_ops::verify_file_stage_until(
                                &mut f,
                                len,
                                expected_digest,
                                || gp.stopping(),
                            )?;
                        }
                        #[cfg(any(
                            target_os = "linux",
                            target_os = "android",
                            target_os = "macos"
                        ))]
                        let on_root_dev = {
                            use std::os::unix::fs::MetadataExt;
                            Some(stage.metadata().dev()) == root_dev
                        };
                        #[cfg(target_os = "macos")]
                        let sync_parent = item_needs_flush || !root_fullfsync || !on_root_dev;
                        #[cfg(any(target_os = "linux", target_os = "android"))]
                        let sync_parent = !supports_syncfs || !on_root_dev;
                        #[cfg(all(
                            unix,
                            not(any(
                                target_os = "macos",
                                target_os = "linux",
                                target_os = "android"
                            ))
                        ))]
                        let sync_parent = true;
                        #[cfg(not(unix))]
                        let sync_parent = false;
                        persist_downloaded_stage_with_policy_ex(
                            stage,
                            local_dir,
                            &dst,
                            local_rel,
                            expected_local,
                            policy,
                            host,
                            &progress.cancel,
                            sync_parent,
                        )
                    })();
                    match pub_res {
                        Ok(()) => {
                            host.on_file_published(&dst);
                            done_files.fetch_add(1, Relaxed);
                            done_bytes.fetch_add(len, Relaxed);
                            progress.add_bytes(len);
                            progress.items_done.fetch_add(1, Relaxed);
                        }
                        Err(e)
                            if policy.continue_on_error
                                && !progress.stopping()
                                && !crate::platform::is_disk_full_error(&e) =>
                        {
                            issues.record_failed_rel(
                                local_rel,
                                format!("跳过保存 {local_rel}：{e:#}"),
                            );
                            progress.items_done.fetch_add(1, Relaxed);
                        }
                        Err(e) => return Err(e),
                    }
                }
                Ok(())
            };

            for (space, file) in rx {
                gp.check()?;
                let item = *item_by_op.get(&file.op_id).context("未知下载编号")?;
                if last_ui.elapsed() >= Duration::from_millis(50) {
                    progress.set_current(file.name.clone());
                    last_ui = Instant::now();
                }
                let expected_digest = file.xxh3_128;
                let staged = (|| -> Result<(PathBuf, PeerStage, u64)> {
                    ensure!(
                        file.data().len() as u64 == item.size
                            && (!item.check_remote_mtime
                                || (file.mtime_sec == item.remote_mtime_sec
                                    && file.mtime_nsec == item.remote_mtime_nsec)),
                        "远程文件在预览后发生变化，请重新比较：{}",
                        item.remote_rel
                    );
                    let dst = ensure_parent_nofollow_cached(
                        local_dir,
                        &item.local_rel,
                        &mut verified_dirs,
                    )?;
                    ensure!(
                        XxHash3_128::oneshot(file.data()).to_le_bytes() == expected_digest,
                        "小文件下载摘要校验不匹配：{}",
                        file.name
                    );
                    let mut tmp = StageFile::in_dir(dst.parent().context("缺少父目录")?)?;
                    tmp.write_all(file.data())?;
                    apply_modified(tmp.as_file(), file.mtime_sec, file.mtime_nsec)?;
                    apply_unix_mode(tmp.as_file(), file.mode)?;
                    let len = file.data().len() as u64;
                    let stage = PeerStage::seal(tmp, len)?;
                    Ok((dst, stage, len))
                })();
                drop(space);
                match staged {
                    Ok((dst, stage, len)) => {
                        staged_batch.push((
                            dst,
                            item.local_rel.as_str(),
                            item.expected_local,
                            stage,
                            len,
                            expected_digest,
                        ));
                        if staged_batch.len() >= handle_budget {
                            flush_batch(&mut staged_batch)?;
                        }
                    }
                    Err(e)
                        if policy.continue_on_error
                            && !progress.stopping()
                            && !crate::platform::is_disk_full_error(&e) =>
                    {
                        issues.record_failed_rel(
                            &item.local_rel,
                            format!("跳过写入 {}：{e:#}", item.local_rel),
                        );
                        progress.items_done.fetch_add(1, Relaxed);
                    }
                    Err(e) => return Err(e),
                }
            }
            flush_batch(&mut staged_batch)
        };
        let lanes = BatchLanes {
            limit: cap,
            other: sibling,
        };
        let stream_res = if policy.continue_on_error {
            session.stream_get_small_files_resilient(
                remote_root,
                &wire_items,
                lanes,
                &gp,
                &on_item_err,
                &on_ready,
            )
        } else {
            session.stream_get_small_files(remote_root, &wire_items, lanes, &gp, &on_ready)
        };
        if let Some(err) = small_fatal.into_inner().unwrap_or_else(|e| e.into_inner()) {
            return Err(err);
        }
        stream_res?;
        // Final local volume durability barrier once after all brand-new small files finish!
        flush_local_volume(local_dir)?;
        Ok((done_files.load(Relaxed), done_bytes.load(Relaxed)))
    };

    let run_large = |large: &[LargeDownloadItem],
                     cap: usize,
                     sibling: usize|
     -> Result<(u64, u64)> {
        if large.is_empty() {
            return Ok((0, 0));
        }
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let supports_syncfs = crate::fs_ops::supports_volume_syncfs(local_dir);
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let root_dev = {
            use std::os::unix::fs::MetadataExt;
            fs::metadata(local_dir).ok().map(|m| m.dev())
        };
        // Sort largest-first + Greedy LPT bin packing into per-lane pipelined FetchOpen buckets
        // (eliminates tail stragglers, per-file FetchOpen RTTs, and synchronous fsync stalls!).
        let mut order: Vec<usize> = (0..large.len()).collect();
        order.sort_unstable_by_key(|&i| std::cmp::Reverse(large[i].size));
        let width = cap.min(large.len()).max(1);
        let total_lanes = width + sibling;
        let mut buckets: Vec<Vec<&LargeDownloadItem>> = (0..width).map(|_| Vec::new()).collect();
        let mut bucket_loads = vec![0u64; width];
        for idx in order {
            let item = &large[idx];
            let best = bucket_loads
                .iter()
                .enumerate()
                .min_by_key(|&(_, &load)| load)
                .map(|(i, _)| i)
                .unwrap_or(0);
            buckets[best].push(item);
            bucket_loads[best] = bucket_loads[best].saturating_add(item.size);
        }
        let done_files = std::sync::atomic::AtomicU64::new(0);
        let done_bytes = std::sync::atomic::AtomicU64::new(0);
        std::thread::scope(|scope| -> Result<()> {
            let mut handles = Vec::with_capacity(buckets.len());
            for bucket in buckets {
                if bucket.is_empty() {
                    continue;
                }
                let done_f = &done_files;
                let done_b = &done_bytes;
                handles.push(
                    std::thread::Builder::new()
                        .name("peer-mob-dl".into())
                        .spawn_scoped(scope, move || -> Result<()> {
                            let gp = crate::host::GroupAbortProgress::new(progress.as_ref(), abort);
                            let verified_dirs = std::sync::Mutex::new(HashSet::<String>::new());
                            let specs: Vec<PipelinedDownloadSpec> = bucket
                                .iter()
                                .map(|it| PipelinedDownloadSpec {
                                    rel_path: it.remote_rel.clone(),
                                    source: DownloadSource::Preview(it.expected_remote.clone()),
                                    expected_file_id: it.expected_remote.file_id,
                                })
                                .collect();
                            struct StagedDownloadWriter {
                                dst: PathBuf,
                                tmp: StageFile,
                            }
                            impl Write for StagedDownloadWriter {
                                fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                                    self.tmp.write(buf)
                                }
                                fn flush(&mut self) -> std::io::Result<()> {
                                    self.tmp.flush()
                                }
                            }
                            let open_writer = |i: usize| {
                                let item = bucket[i];
                                progress.set_current(
                                    item.local_rel
                                        .rsplit('/')
                                        .next()
                                        .unwrap_or(&item.local_rel)
                                        .to_owned(),
                                );
                                let dst = {
                                    let mut guard =
                                        verified_dirs.lock().unwrap_or_else(|e| e.into_inner());
                                    ensure_parent_nofollow_cached(
                                        local_dir,
                                        &item.local_rel,
                                        &mut guard,
                                    )?
                                };
                                let tmp = StageFile::in_dir(dst.parent().context("缺少父目录")?)?;
                                prepare_nocache_before_io(tmp.as_file());
                                if item.size >= 256 * 1024 {
                                    crate::platform::preallocate_file(tmp.as_file(), item.size);
                                }
                                Ok(StagedDownloadWriter { dst, tmp })
                            };
                            let on_ready =
                                |i: usize,
                                 StagedDownloadWriter { dst, mut tmp }: StagedDownloadWriter,
                                 digest: [u8; 16],
                                 meta: crate::client::DownloadedFileMeta| {
                                    let item = bucket[i];
                                    tmp.flush()?;
                                    apply_modified(tmp.as_file(), meta.mtime_sec, meta.mtime_nsec)?;
                                    apply_unix_mode(tmp.as_file(), meta.mode)?;
                                    crate::platform::sync_file_durable(tmp.as_file(), true)?;
                                    if policy.verify {
                                        crate::fs_ops::verify_file_stage_until(
                                            tmp.as_file_mut(),
                                            item.size,
                                            digest,
                                            || gp.stopping(),
                                        )?;
                                    } else {
                                        drop_page_cache(tmp.as_file());
                                    }
                                    let stage = PeerStage::seal(tmp, item.size)?;
                                    #[cfg(any(target_os = "linux", target_os = "android"))]
                                    let sync_parent = {
                                        use std::os::unix::fs::MetadataExt;
                                        let on_root_dev = Some(stage.metadata().dev()) == root_dev;
                                        !supports_syncfs || !on_root_dev
                                    };
                                    #[cfg(all(
                                        unix,
                                        not(any(target_os = "linux", target_os = "android"))
                                    ))]
                                    let sync_parent = true;
                                    #[cfg(not(unix))]
                                    let sync_parent = false;
                                    persist_downloaded_stage_with_policy_ex(
                                        stage,
                                        local_dir,
                                        &dst,
                                        &item.local_rel,
                                        item.expected_local,
                                        policy,
                                        host,
                                        &progress.cancel,
                                        sync_parent,
                                    )?;
                                    host.on_file_published(&dst);
                                    done_f.fetch_add(1, Relaxed);
                                    done_b.fetch_add(item.size, Relaxed);
                                    progress.items_done.fetch_add(1, Relaxed);
                                    Ok(())
                                };
                            let lane_res = if policy.continue_on_error {
                                session.get_large_files_pipelined_resilient(
                                    remote_root,
                                    &specs,
                                    total_lanes,
                                    &gp,
                                    open_writer,
                                    on_ready,
                                    |i, err| {
                                        if is_fatal_remote_msg(&err) {
                                            record_first_err(
                                                abort,
                                                root_err,
                                                anyhow::anyhow!(
                                                    "下载 {} 失败：{err}",
                                                    bucket[i].local_rel
                                                ),
                                            );
                                        } else {
                                            issues.record_failed_rel(
                                                &bucket[i].local_rel,
                                                format!("跳过下载 {}：{err}", bucket[i].local_rel),
                                            );
                                            progress.items_done.fetch_add(1, Relaxed);
                                        }
                                    },
                                )
                            } else {
                                session.get_large_files_pipelined(
                                    remote_root,
                                    &specs,
                                    total_lanes,
                                    &gp,
                                    open_writer,
                                    on_ready,
                                )
                            };
                            if let Err(e) = lane_res {
                                record_first_err(abort, root_err, e);
                            }
                            Ok(())
                        })?,
                );
            }
            for h in handles {
                h.join()
                    .map_err(|_| anyhow::anyhow!("大文件下载线程中断"))??;
            }
            Ok(())
        })?;
        if abort.load(std::sync::atomic::Ordering::Acquire) {
            bail!("大文件下载已中止");
        }
        #[cfg(any(target_os = "linux", target_os = "android"))]
        if supports_syncfs && done_files.load(Relaxed) > 0 {
            flush_local_volume(local_dir)?;
        }
        Ok((done_files.load(Relaxed), done_bytes.load(Relaxed)))
    };

    if !small.is_empty() && !large.is_empty() && lane_cap >= 2 {
        let small_lanes = (lane_cap / 2).max(1);
        let large_lanes = lane_cap.saturating_sub(small_lanes).min(large.len()).max(1);
        let (sr, lr) = std::thread::scope(|s| {
            let sh = s.spawn(|| {
                let r = run_small(small, small_lanes, other_lanes + large_lanes);
                if let Err(e) = r {
                    record_first_err(abort, root_err, e);
                    return Err(anyhow::anyhow!("小文件下载已中止"));
                }
                r
            });
            let lh = s.spawn(|| {
                let r = run_large(large, large_lanes, other_lanes + small_lanes);
                if let Err(e) = r {
                    record_first_err(abort, root_err, e);
                    return Err(anyhow::anyhow!("大文件下载已中止"));
                }
                r
            });
            (
                sh.join()
                    .map_err(|_| anyhow::anyhow!("小文件下载线程中断"))
                    .and_then(|r| r),
                lh.join()
                    .map_err(|_| anyhow::anyhow!("大文件下载线程中断"))
                    .and_then(|r| r),
            )
        });
        let (sf, sb) = sr?;
        let (lf, lb) = lr?;
        summary.files_transferred += sf + lf;
        summary.bytes_transferred += sb + lb;
    } else {
        if !small.is_empty() {
            let (sf, sb) = run_small(small, lane_cap, other_lanes)?;
            summary.files_transferred += sf;
            summary.bytes_transferred += sb;
        }
        if !large.is_empty() {
            let (lf, lb) = run_large(large, lane_cap, other_lanes)?;
            summary.files_transferred += lf;
            summary.bytes_transferred += lb;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn collect_walked_entries_for_upload(
    entries: Vec<RawLocalEntry>,
    remote_existing: &HashMap<String, FileExpectation>,
    key_of: &impl Fn(&str) -> String,
    case_insensitive: bool,
    overwrite: bool,
    remote_dirs: &mut Vec<String>,
    small_files: &mut Vec<UploadFile>,
    large_files: &mut Vec<UploadFile>,
    total_bytes: &mut u64,
    next_op: &mut u32,
) -> Result<()> {
    let mut seen_keys: HashMap<String, String> = HashMap::new();
    for e in entries {
        if case_insensitive {
            let k = key_of(&e.rel);
            if let Some(prev) = seen_keys.insert(k, e.rel.clone()) {
                bail!(
                    "待发送目录内存在大小写同名冲突：「{prev}」与「{}」，目标设备不区分大小写，请先重命名后再发送",
                    e.rel
                );
            }
        }
        if e.is_dir {
            remote_dirs.push(e.rel);
        } else {
            let target = if overwrite {
                remote_existing.get(&key_of(&e.rel)).cloned()
            } else {
                None
            };
            let item = UploadFile {
                op_id: *next_op,
                rel: e.rel,
                path: e.abs,
                source: FileExpectation {
                    size: e.size,
                    mtime_sec: e.mtime_sec,
                    mtime_nsec: e.mtime_nsec,
                    file_id: e.file_id,
                    hash: None,
                },
                target,
                staged: false,
            };
            *next_op += 1;
            *total_bytes = total_bytes.saturating_add(e.size);
            if e.size <= SMALL_FILE_THRESHOLD {
                small_files.push(item);
            } else {
                large_files.push(item);
            }
        }
    }
    Ok(())
}

fn scan_remote_sub_map(
    session: &PeerSession,
    remote_root: &str,
    sub_path: &str,
    key_of: &impl Fn(&str) -> String,
    progress: &dyn TransferProgress,
    out: &mut HashMap<String, FileExpectation>,
) -> Result<()> {
    let req = ScanTreeReq {
        root_path: remote_root.to_owned(),
        filters: unfiltered(),
        link_mode: LinkMode::Exclude,
        need_file_id: true,
        sub_path: sub_path.to_owned(),
        non_recursive: false,
    };
    let scanned: HashMap<String, FileExpectation> = session.scan_tree(
        &req,
        progress,
        |acc: &mut HashMap<String, FileExpectation>, batches| {
            for b in batches {
                for e in b.entries {
                    let rel = if b.rel_path.is_empty() {
                        e.name
                    } else {
                        format!("{}/{}", b.rel_path, e.name)
                    };
                    if e.flags & SCAN_FLAG_SCAN_ERROR != 0 {
                        continue;
                    }
                    if e.flags & (SCAN_FLAG_DIR | SCAN_FLAG_SYMLINK) != 0 {
                        continue;
                    }
                    acc.insert(
                        key_of(&rel),
                        FileExpectation {
                            size: e.size,
                            mtime_sec: e.mtime_sec,
                            mtime_nsec: e.mtime_nsec,
                            file_id: e.file_id,
                            hash: None,
                        },
                    );
                }
            }
            Ok(())
        },
    )?;
    out.extend(scanned);
    Ok(())
}

/// Safely create every directory component under `root` for `rel_dir` while verifying
/// via `symlink_metadata` that no intermediate directory is a symbolic link.
fn create_dir_all_nofollow(root: &Path, rel_dir: &str) -> Result<PathBuf> {
    ensure!(!rel_dir.is_empty(), "无效的相对目录路径：{rel_dir}");
    let mut cur = root.to_path_buf();
    for seg in rel_dir.split('/') {
        ensure!(
            sfs_protocol::types::valid_name(seg),
            "无效的相对目录路径：{rel_dir}"
        );
        cur.push(seg);
        match fs::symlink_metadata(&cur) {
            Ok(m) => {
                ensure!(
                    !m.file_type().is_symlink() && m.is_dir(),
                    "本地路径不是普通目录或包含符号链接：{}",
                    cur.display()
                );
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => match fs::create_dir(&cur) {
                Ok(()) => {}
                Err(e2) if e2.kind() == std::io::ErrorKind::AlreadyExists => {
                    let m = fs::symlink_metadata(&cur)?;
                    ensure!(
                        !m.file_type().is_symlink() && m.is_dir(),
                        "本地路径不是普通目录或包含符号链接：{}",
                        cur.display()
                    );
                }
                Err(e2) => return Err(e2.into()),
            },
            Err(e) => return Err(e.into()),
        }
    }
    Ok(cur)
}

/// Safely resolve `rel` under `local_dir`, caching verified parent directories to avoid
/// repeating ancestor `symlink_metadata` syscalls across thousands of files in the same folder.
fn ensure_parent_nofollow_cached(
    local_dir: &Path,
    rel: &str,
    verified_dirs: &mut HashSet<String>,
) -> Result<PathBuf> {
    let dst = join_safe_rel(local_dir, rel)?;
    if let Some((parent_rel, _)) = rel.rsplit_once('/')
        && !verified_dirs.contains(parent_rel)
    {
        create_dir_all_nofollow(local_dir, parent_rel)?;
        verified_dirs.insert(parent_rel.to_owned());
    }
    if let Ok(m) = fs::symlink_metadata(&dst) {
        ensure!(
            !m.file_type().is_symlink(),
            "拒绝覆写本地符号链接：{}",
            dst.display()
        );
    }
    Ok(dst)
}

struct RawLocalEntry {
    rel: String,
    abs: PathBuf,
    is_dir: bool,
    size: u64,
    mtime_sec: i64,
    mtime_nsec: u32,
    file_id: u64,
}

fn walk_local_dir_parallel(
    dir: &Path,
    prefix: &str,
    skip_lock_file: bool,
    progress: &dyn TransferProgress,
    issues: &IssueCollector,
) -> Result<Vec<RawLocalEntry>> {
    progress.check()?;
    let rd = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) => {
            issues.record(format!("跳过不可读目录 {}：{e}", dir.display()));
            return Ok(Vec::new());
        }
    };
    let mut raw: Vec<(fs::DirEntry, String)> = Vec::new();
    for entry in rd {
        progress.check()?;
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                issues.record(format!("跳过目录项 {}：{e}", dir.display()));
                continue;
            }
        };
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if name.eq_ignore_ascii_case(".shadowfilesync")
            || (skip_lock_file && crate::fs_ops::is_internal_lock_name(&name))
        {
            continue;
        }
        if let Ok(ft) = entry.file_type()
            && ft.is_symlink()
        {
            continue;
        }
        raw.push((entry, name));
    }
    let stat_one =
        |(entry, name): (fs::DirEntry, String)| -> Result<Option<(RawLocalEntry, bool)>> {
            progress.check()?;
            let rel = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            let meta = match entry.metadata() {
                Ok(m) => m,
                Err(e) => {
                    issues.record(format!("跳过不可读项目 {rel}：{e}"));
                    return Ok(None);
                }
            };
            if meta.file_type().is_symlink() {
                return Ok(None);
            }
            let (sec, nsec) = meta
                .modified()
                .ok()
                .map(system_time_to_sec_nsec)
                .unwrap_or((0, 0));
            let path = entry.path();
            if meta.is_dir() {
                Ok(Some((
                    RawLocalEntry {
                        rel,
                        abs: path,
                        is_dir: true,
                        size: 0,
                        mtime_sec: sec,
                        mtime_nsec: nsec,
                        file_id: meta_file_id(&meta),
                    },
                    true,
                )))
            } else if meta.is_file() {
                Ok(Some((
                    RawLocalEntry {
                        rel,
                        abs: path,
                        is_dir: false,
                        size: meta.len(),
                        mtime_sec: sec,
                        mtime_nsec: nsec,
                        file_id: meta_file_id(&meta),
                    },
                    false,
                )))
            } else {
                Ok(None)
            }
        };
    // Parallelize wide directories (e.g. Android DCIM/Camera with 20k photos!) as well as subdirs.
    let par_threshold = if cfg!(target_os = "android") { 64 } else { 256 };
    let stated: Vec<Option<(RawLocalEntry, bool)>> = if raw.len() > par_threshold {
        use rayon::prelude::*;
        raw.into_par_iter()
            .map(stat_one)
            .collect::<Result<Vec<_>>>()?
    } else {
        raw.into_iter().map(stat_one).collect::<Result<Vec<_>>>()?
    };
    let mut out = Vec::with_capacity(stated.len());
    let mut subdirs: Vec<(PathBuf, String)> = Vec::new();
    for item in stated.into_iter().flatten() {
        let (entry, is_dir) = item;
        if is_dir {
            subdirs.push((entry.abs.clone(), entry.rel.clone()));
        }
        out.push(entry);
    }
    if subdirs.len() >= 2 {
        use rayon::prelude::*;
        let nested: Result<Vec<Vec<RawLocalEntry>>> = subdirs
            .into_par_iter()
            .map(|(sub_path, sub_rel)| {
                walk_local_dir_parallel(&sub_path, &sub_rel, skip_lock_file, progress, issues)
            })
            .collect();
        for chunk in nested? {
            out.extend(chunk);
        }
    } else {
        for (sub_path, sub_rel) in subdirs {
            out.extend(walk_local_dir_parallel(
                &sub_path,
                &sub_rel,
                skip_lock_file,
                progress,
                issues,
            )?);
        }
    }
    Ok(out)
}

struct LocalIgnoreEntry {
    dir_rel: String,
    name: &'static str,
    format: IgnoreFormat,
    sha256: [u8; 32],
    bytes: Vec<u8>,
}

#[derive(Default)]
struct CollectedLocalIgnores {
    cache_tagged_dirs: Vec<String>,
    ignore_files: Vec<LocalIgnoreEntry>,
}

struct RemoteRuleCandidate {
    dir_rel: String,
    name: &'static str,
    format: Option<IgnoreFormat>,
    sha256: Option<[u8; 32]>,
    size: u64,
}

fn apply_two_sided_ignores(
    left_map: &mut BTreeMap<String, SyncLocalEntry>,
    right_map: &mut BTreeMap<String, SyncLocalEntry>,
    left_tree: &IgnoreRuleTree,
    right_tree: &IgnoreRuleTree,
) {
    if left_tree.is_empty() && right_tree.is_empty() {
        return;
    }
    // Drop both `ExcludedPrune` and `ExcludedDescend` entries symmetrically from both sides
    // (matching Desktop `src/engine/mod.rs:2125-2145`). Excluded-but-descended directories are
    // never emitted as sync rows; re-included children remain in the maps and rely on implicit
    // parent creation when synced.
    let filter_one = |map: &mut BTreeMap<String, SyncLocalEntry>| {
        map.retain(|_, e| {
            let lm = left_tree.classify_with_ancestors(&e.rel, e.is_dir);
            let rm = right_tree.classify_with_ancestors(&e.rel, e.is_dir);
            lm == IgnoreMatch::None && rm == IgnoreMatch::None
        });
    };
    filter_one(left_map);
    filter_one(right_map);
}

/// Memory-efficient parallel local walker for `preview_dir_sync`: avoids storing 200k discarded
/// `PathBuf`s by streaming `SyncLocalEntry` batches directly into the destination `BTreeMap`,
/// prunes excluded / `.gitignore` / `CACHEDIR.TAG` subtrees BEFORE stat'ing them, and updates
/// live scan counters on `SimpleProgress`.
#[allow(clippy::too_many_arguments)]
fn walk_local_sync_into_map(
    root_dir: &Path,
    prefix: &str,
    norm_key: &(impl Fn(&str) -> String + Sync),
    filter: Option<&SyncFilterMatcher>,
    enabled_ignores: &EnabledIgnores,
    collected_ignores: &std::sync::Mutex<CollectedLocalIgnores>,
    case_insensitive: bool,
    is_right_side: bool,
    out: &mut BTreeMap<String, SyncLocalEntry>,
    progress: &SimpleProgress,
    abort: &std::sync::atomic::AtomicBool,
    unreadable_prefixes: &std::sync::Mutex<HashSet<String>>,
    unreadable_keys: &std::sync::Mutex<HashSet<String>>,
    issues: &IssueCollector,
) -> Result<()> {
    let (tx, rx) = crossbeam_channel::bounded::<Result<Vec<SyncLocalEntry>>>(64);
    let walk_err: std::sync::Mutex<Option<anyhow::Error>> = std::sync::Mutex::new(None);
    let dir_counter = AtomicU64::new(0);
    #[allow(clippy::too_many_arguments)]
    fn task<'s, F: Fn(&str) -> String + Sync>(
        scope: &rayon::Scope<'s>,
        dir: PathBuf,
        prefix: String,
        norm_key: &'s F,
        filter: Option<&'s SyncFilterMatcher>,
        enabled_ignores: &'s EnabledIgnores,
        collected_ignores: &'s std::sync::Mutex<CollectedLocalIgnores>,
        local_layer: Option<Arc<WalkIgnoreLayer>>,
        case_insensitive: bool,
        is_right_side: bool,
        dir_counter: &'s AtomicU64,
        progress: &'s SimpleProgress,
        abort: &'s std::sync::atomic::AtomicBool,
        unreadable_prefixes: &'s std::sync::Mutex<HashSet<String>>,
        unreadable_keys: &'s std::sync::Mutex<HashSet<String>>,
        issues: &'s IssueCollector,
        tx: &'s crossbeam_channel::Sender<Result<Vec<SyncLocalEntry>>>,
    ) {
        let gp = crate::host::GroupAbortProgress::new(progress, abort);
        if let Err(e) = gp.check() {
            let _ = tx.send(Err(e));
            return;
        }
        let protect_dir = |reason: String| -> bool {
            if prefix.is_empty() {
                let _ = tx.send(Err(anyhow::anyhow!("{reason}")));
            } else {
                let key = norm_key(&prefix);
                unreadable_prefixes
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .insert(key.clone());
                unreadable_keys
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .insert(key);
                issues.record(reason);
            }
            true
        };
        // O(1) symlink-safe CACHEDIR.TAG check before reading any directory entries!
        if enabled_ignores.cache_tag {
            match check_cache_tag_in_dir(&dir) {
                CacheTagCheck::Valid => {
                    collected_ignores
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .cache_tagged_dirs
                        .push(prefix);
                    return;
                }
                CacheTagCheck::ReadError(reason) => {
                    let loc = if prefix.is_empty() {
                        dir.display().to_string()
                    } else {
                        prefix.clone()
                    };
                    protect_dir(format!("本地目录 {loc} 的 CACHEDIR.TAG 不可读：{reason}"));
                    return;
                }
                CacheTagCheck::AbsentOrInvalid => {}
            }
        }

        let tick = dir_counter.fetch_add(1, Relaxed);
        if tick.is_multiple_of(16) && !prefix.is_empty() {
            progress.set_current(prefix.clone());
        }

        let rd = match fs::read_dir(&dir) {
            Ok(rd) => rd,
            Err(e) => {
                if prefix.is_empty() {
                    let _ = tx.send(Err(e.into()));
                } else {
                    protect_dir(format!("本地跳过不可读目录 {prefix}：{e}"));
                }
                return;
            }
        };
        let mut raw: Vec<(fs::DirEntry, String, Option<fs::FileType>)> = Vec::new();
        let mut dir_ignore_hits: Vec<(&'static str, IgnoreFormat, PathBuf)> = Vec::new();
        for entry in rd {
            if let Err(e) = gp.check() {
                let _ = tx.send(Err(e));
                return;
            }
            let entry = match entry {
                Ok(e) => e,
                Err(e) => {
                    if prefix.is_empty() {
                        let _ = tx.send(Err(anyhow::Error::new(e)
                            .context(format!("无法完整读取本地根目录：{}", dir.display()))));
                        return;
                    }
                    let key = norm_key(&prefix);
                    unreadable_prefixes
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .insert(key);
                    issues.record(format!("本地读取目录项失败 {}：{e}", dir.display()));
                    continue;
                }
            };
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if crate::fs_ops::is_internal_sync_name(&name) {
                continue;
            }
            let ft = entry.file_type().ok();
            if ft.as_ref().is_some_and(fs::FileType::is_symlink) {
                continue;
            }
            if !enabled_ignores.specs.is_empty()
                && ft.as_ref().is_none_or(fs::FileType::is_file)
                && let Some((spec_name, format)) = enabled_ignores.lookup_ignore(&name)
            {
                dir_ignore_hits.push((spec_name, format, entry.path()));
            }
            raw.push((entry, name, ft));
        }

        // Compile any ignore files found in this directory immediately and link them onto
        // `local_layer` so ancestor + root ignore rules are ALWAYS preserved during pruning!
        let cur_layer: Option<Arc<WalkIgnoreLayer>> = if !dir_ignore_hits.is_empty() {
            let mut new_entries = Vec::new();
            let mut compiled_files: Vec<Arc<CompiledIgnoreFile>> = Vec::new();
            for (spec_name, format, path) in dir_ignore_hits {
                let opened = crate::platform::open_read_with_meta(&path);
                let (file, meta) = match opened {
                    Ok(pair) => pair,
                    Err(e) => {
                        protect_dir(format!(
                            "本地忽略文件 {}/{} 不可读，已保护该目录：{e:#}",
                            prefix, spec_name
                        ));
                        return;
                    }
                };
                if !meta.is_file() {
                    continue;
                }
                if meta.len() > MAX_IGNORE_FILE_BYTES {
                    protect_dir(format!(
                        "本地忽略文件 {}/{} 超过 2 MiB 限制，已保护该目录",
                        prefix, spec_name
                    ));
                    return;
                }
                let mut bytes = Vec::with_capacity(meta.len().min(MAX_IGNORE_FILE_BYTES) as usize);
                use std::io::Read;
                if let Err(e) = file.take(MAX_IGNORE_FILE_BYTES + 1).read_to_end(&mut bytes) {
                    protect_dir(format!(
                        "读取本地忽略文件 {}/{} 失败，已保护该目录：{e}",
                        prefix, spec_name
                    ));
                    return;
                }
                if bytes.len() as u64 > MAX_IGNORE_FILE_BYTES {
                    protect_dir(format!(
                        "本地忽略文件 {}/{} 超过 2 MiB 限制，已保护该目录",
                        prefix, spec_name
                    ));
                    return;
                }
                match CompiledIgnoreFile::compile(&prefix, spec_name, format, &bytes) {
                    Ok(compiled) => {
                        let sha: [u8; 32] = Sha256::digest(&bytes).into();
                        compiled_files.push(Arc::new(compiled));
                        new_entries.push((spec_name, format, sha, bytes));
                    }
                    Err(e) => {
                        protect_dir(format!(
                            "本地忽略文件 {}/{} 解析失败，已保护该目录：{e:#}",
                            prefix, spec_name
                        ));
                        return;
                    }
                }
            }
            if new_entries.is_empty() {
                local_layer
            } else {
                {
                    let mut g = collected_ignores.lock().unwrap_or_else(|p| p.into_inner());
                    for (spec_name, format, sha, bytes) in new_entries {
                        g.ignore_files.push(LocalIgnoreEntry {
                            dir_rel: prefix.clone(),
                            name: spec_name,
                            format,
                            sha256: sha,
                            bytes,
                        });
                    }
                }
                Some(WalkIgnoreLayer::extend(
                    local_layer,
                    compiled_files,
                    case_insensitive,
                ))
            }
        } else {
            local_layer
        };

        let cur_layer_ref = cur_layer.as_deref();
        let gp_ref = &gp;
        let stat_one = |(entry, name, ft): (fs::DirEntry, String, Option<fs::FileType>)| -> Result<Option<(SyncLocalEntry, Option<PathBuf>)>> {
            gp_ref.check()?;
            let rel = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            // Fast pre-stat pruning for directories using `d_type`: avoids expensive Android FUSE
            // `lstat` calls on `node_modules/`, `target/`, `.git/`, and `.gitignore`'d subtrees!
            if ft.as_ref().is_some_and(fs::FileType::is_dir) {
                if let Some(f) = filter
                    && f.is_dir_excluded(&rel)
                {
                    return Ok(None);
                }
                if let Some(layer) = cur_layer_ref
                    && layer.should_prune_dir(&rel)
                {
                    return Ok(None);
                }
            }
            let meta = match entry.metadata() {
                Ok(m) => m,
                Err(e) => {
                    let key = norm_key(&rel);
                    unreadable_prefixes
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .insert(key.clone());
                    unreadable_keys
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .insert(key);
                    issues.record(format!("本地跳过不可读项目 {rel}：{e}"));
                    return Ok(None);
                }
            };
            if meta.file_type().is_symlink() {
                return Ok(None);
            }
            let (sec, nsec) = meta
                .modified()
                .ok()
                .map(system_time_to_sec_nsec)
                .unwrap_or((0, 0));
            if meta.is_dir() {
                if let Some(f) = filter
                    && f.is_dir_excluded(&rel)
                {
                    return Ok(None);
                }
                if let Some(layer) = cur_layer_ref
                    && layer.should_prune_dir(&rel)
                {
                    return Ok(None);
                }
                Ok(Some((
                    SyncLocalEntry {
                        rel,
                        is_dir: true,
                        size: 0,
                        mtime_sec: sec,
                        mtime_nsec: nsec,
                        file_id: meta_file_id(&meta),
                    },
                    Some(entry.path()),
                )))
            } else if meta.is_file() {
                let size = meta.len();
                if let Some(f) = filter
                    && !f.accepts_file(&rel, size, sec)
                {
                    return Ok(None);
                }
                Ok(Some((
                    SyncLocalEntry {
                        rel,
                        is_dir: false,
                        size,
                        mtime_sec: sec,
                        mtime_nsec: nsec,
                        file_id: meta_file_id(&meta),
                    },
                    None,
                )))
            } else {
                Ok(None)
            }
        };
        let par_threshold = if cfg!(target_os = "android") { 64 } else { 256 };
        let stated = if raw.len() > par_threshold {
            use rayon::prelude::*;
            raw.into_par_iter()
                .map(stat_one)
                .collect::<Result<Vec<_>>>()
        } else {
            raw.into_iter().map(stat_one).collect::<Result<Vec<_>>>()
        };
        let stated = match stated {
            Ok(v) => v,
            Err(e) => {
                let _ = tx.send(Err(e));
                return;
            }
        };
        let mut batch = Vec::with_capacity(stated.len());
        let mut subdirs: Vec<(PathBuf, String)> = Vec::new();
        for (entry, sub_abs) in stated.into_iter().flatten() {
            if let Some(abs) = sub_abs {
                subdirs.push((abs, entry.rel.clone()));
            }
            batch.push(entry);
        }
        let scanned_n = batch.len() as u64;
        if scanned_n > 0 {
            if is_right_side {
                progress.remote_scanned.fetch_add(scanned_n, Relaxed);
            } else {
                progress.local_scanned.fetch_add(scanned_n, Relaxed);
            }
            if tx.send(Ok(batch)).is_err() {
                return;
            }
        }
        for (sub_path, sub_rel) in subdirs {
            if gp.check().is_err() {
                return;
            }
            let child_layer = cur_layer.clone();
            scope.spawn(move |s| {
                task(
                    s,
                    sub_path,
                    sub_rel,
                    norm_key,
                    filter,
                    enabled_ignores,
                    collected_ignores,
                    child_layer,
                    case_insensitive,
                    is_right_side,
                    dir_counter,
                    progress,
                    abort,
                    unreadable_prefixes,
                    unreadable_keys,
                    issues,
                    tx,
                )
            });
        }
    }

    let root_buf = root_dir.to_path_buf();
    let prefix_str = prefix.to_owned();
    let dir_counter_ref = &dir_counter;
    std::thread::scope(|outer| {
        let tx_walk = tx.clone();
        outer.spawn(move || {
            let run_walk = || {
                rayon::scope(|s| {
                    task(
                        s,
                        root_buf,
                        prefix_str,
                        norm_key,
                        filter,
                        enabled_ignores,
                        collected_ignores,
                        None,
                        case_insensitive,
                        is_right_side,
                        dir_counter_ref,
                        progress,
                        abort,
                        unreadable_prefixes,
                        unreadable_keys,
                        issues,
                        &tx_walk,
                    )
                });
            };
            // On Android shared storage (FUSE), cap walker concurrency at 4 threads to avoid
            // FUSE daemon lock contention that degrades throughput when all 8 cores hammer stat().
            if cfg!(target_os = "android") {
                if let Ok(pool) = rayon::ThreadPoolBuilder::new()
                    .num_threads(4)
                    .thread_name(|i| format!("sfs-walk-{i}"))
                    .build()
                {
                    pool.install(run_walk);
                } else {
                    run_walk();
                }
            } else {
                run_walk();
            }
            drop(tx_walk);
        });
        drop(tx);
        for msg in rx {
            match msg {
                Ok(batch) => {
                    for e in batch {
                        let key = norm_key(&e.rel);
                        if let Some(prev) = out.get(&key) {
                            *walk_err.lock().unwrap_or_else(|p| p.into_inner()) = Some(
                                anyhow::anyhow!(
                                    "本地目录存在大小写同名冲突：「{}」与「{}」，目标文件系统不区分大小写，请先重命名后再同步",
                                    prev.rel,
                                    e.rel
                                ),
                            );
                            return;
                        }
                        out.insert(key, e);
                    }
                }
                Err(e) => {
                    *walk_err.lock().unwrap_or_else(|p| p.into_inner()) = Some(e);
                    return;
                }
            }
        }
    });
    if let Some(e) = walk_err.into_inner().unwrap_or_else(|p| p.into_inner()) {
        return Err(e);
    }
    Ok(())
}

#[derive(Clone)]
struct SyncLocalEntry {
    rel: String,
    is_dir: bool,
    size: u64,
    mtime_sec: i64,
    mtime_nsec: u32,
    file_id: u64,
}

fn join_safe_rel(root: &Path, rel: &str) -> Result<PathBuf> {
    ensure!(!rel.is_empty(), "相对路径不能为空");
    let mut out = root.to_path_buf();
    for part in rel.split('/') {
        ensure!(
            sfs_protocol::types::valid_name(part),
            "非法相对路径段：{part}"
        );
        out.push(part);
    }
    Ok(out)
}

/// Resolve `rel` under `root` while verifying that every existing intermediate parent directory
/// is a real directory (NOT a symlink), memoizing checked directories in `verified_dirs`.
/// Unlike `ensure_parent_nofollow_cached`, this never creates missing directories.
fn verify_existing_parents_nofollow_cached(
    root: &Path,
    rel: &str,
    verified_dirs: &mut HashSet<String>,
) -> Result<PathBuf> {
    ensure!(!rel.is_empty(), "相对路径不能为空");
    let mut parts = rel.split('/').peekable();
    let mut cur = root.to_path_buf();
    let mut prefix = String::new();
    while let Some(part) = parts.next() {
        ensure!(
            sfs_protocol::types::valid_name(part),
            "非法相对路径段：{part}"
        );
        cur.push(part);
        if parts.peek().is_some() {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(part);
            if !verified_dirs.contains(&prefix) {
                match fs::symlink_metadata(&cur) {
                    Ok(m) => {
                        ensure!(
                            m.is_dir() && !m.file_type().is_symlink(),
                            "中间路径不是真实目录（拒绝符号链接穿越）：{}",
                            cur.display()
                        );
                        verified_dirs.insert(prefix.clone());
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => {
                        return Err(e).with_context(|| format!("无法访问路径：{}", cur.display()));
                    }
                }
            }
        }
    }
    Ok(cur)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quick_receive_brand_new_small_file_defers_syncfs_to_end_barrier() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("brand_new.bin");
        let existing = tmp.path().join("already_there.bin");
        fs::write(&existing, b"old").unwrap();
        let must_match = Some(LocalExpectation::MustMatch {
            size: 3,
            mtime_sec: 0,
            mtime_nsec: 0,
            file_id: 0,
        });

        // When deferring brand-new small files is allowed (Linux/Android/macOS):
        // brand-new skips full per-file sync, overwrites flush before replace.
        assert!(!small_download_needs_flush(false, true, None, &missing));
        assert!(small_download_needs_flush(false, true, None, &existing));
        assert!(!small_download_needs_flush(
            false,
            true,
            Some(LocalExpectation::MustBeAbsent),
            &missing
        ));
        assert!(small_download_needs_flush(
            false, true, must_match, &existing
        ));

        // When deferring brand-new small files is disallowed (Windows):
        // ALL small files (including brand-new) flush durably before publish.
        assert!(small_download_needs_flush(false, false, None, &missing));
        assert!(small_download_needs_flush(false, false, None, &existing));
        assert!(small_download_needs_flush(
            false,
            false,
            Some(LocalExpectation::MustBeAbsent),
            &missing
        ));
        assert!(small_download_needs_flush(
            false, false, must_match, &existing
        ));

        // Verify mode ALWAYS flushes durably before read-back verification.
        for allow_defer in [true, false] {
            assert!(small_download_needs_flush(
                true,
                allow_defer,
                None,
                &missing
            ));
            assert!(small_download_needs_flush(
                true,
                allow_defer,
                None,
                &existing
            ));
            assert!(small_download_needs_flush(
                true,
                allow_defer,
                Some(LocalExpectation::MustBeAbsent),
                &missing
            ));
            assert!(small_download_needs_flush(
                true,
                allow_defer,
                must_match,
                &existing
            ));
        }
    }

    #[test]
    fn local_scan_and_filters_skip_internal_sync_files_in_mirror_mode() {
        let tmp = tempfile::tempdir().unwrap();
        let left = tmp.path().join("left");
        let right = tmp.path().join("right");
        fs::create_dir_all(left.join("sub")).unwrap();
        fs::create_dir_all(right.join("sub")).unwrap();

        let internal_names = [
            "sync.ffs_db",
            ".sync.ffs_db",
            "foo.ffs_tmp",
            ".shadow-abc.sfs_tmp",
            "sync.ffs_lock",
            "sub/SYNC.FFS_DB",
            "sub/bar.SFS_TMP",
        ];

        // Put internal sync files on left (must never be copied to right) and different ones on
        // right (must never be scheduled for Mirror deletion).
        fs::write(left.join("keep.txt"), b"hello").unwrap();
        fs::write(right.join("keep.txt"), b"hello").unwrap();
        for rel in &internal_names {
            fs::write(left.join(rel), b"left-internal").unwrap();
        }
        for rel in [
            "sync.ffs_db",
            ".sync.ffs_db",
            "foo.ffs_tmp",
            ".shadow-abc.sfs_tmp",
            "sync.ffs_lock",
            "sub/extra.ffs_tmp",
        ] {
            fs::write(right.join(rel), b"right-internal").unwrap();
        }

        // Verify SyncFilterMatcher and PortableScanFilter enforce internal sync exclusion even
        // when no user filter rules are configured.
        let empty_filters = Filters {
            groups: [false; sfs_protocol::types::GROUPS.len()],
            ..Filters::default()
        };
        let matcher = SyncFilterMatcher::from_filters(&empty_filters, false);
        for rel in &internal_names {
            assert!(
                !matcher.accepts_file(rel, 10, 0),
                "SyncFilterMatcher must reject internal sync file {rel}"
            );
        }
        assert!(matcher.is_dir_excluded(".shadowfilesync"));
        assert!(matcher.is_dir_excluded("sub/.shadowfilesync"));
        assert!(matcher.is_dir_excluded("staging.sfs_tmp"));
        let scan_filter = crate::ignore_engine::PortableScanFilter::new(&empty_filters);
        assert!(crate::host::ScanFilter::prune(
            &scan_filter,
            Path::new(".shadowfilesync")
        ));
        assert!(crate::host::ScanFilter::prune(
            &scan_filter,
            Path::new("sub/tmp.ffs_tmp")
        ));

        // Mirror Left -> Right: internal files on left must not be copied, internal files on right
        // must not be deleted.
        let opts = SyncOptions::basic(SyncDirectionMode::MirrorUpload);
        let prog = SimpleProgress::new();
        let preview =
            preview_local_dir_sync_with_options(&left, &right, opts, None, &prog).unwrap();
        assert!(
            preview.items.is_empty(),
            "internal sync files must never be copied or Mirror-deleted, got: {:?}",
            preview
                .items
                .iter()
                .map(|i| (&i.rel_path, i.action))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn prune_local_versions_style_file_handles_normal_dotfile_and_long_fallback() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        fs::create_dir_all(root.join("notes")).unwrap();
        let policy = SecurityPolicy::new(tmp.path().join("sdata"), AccessScope::FullAccess, false);
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let host = crate::host::DefaultPeerHost;

        let long_name = format!("{}.txt", "a".repeat(240));
        let stamps = [
            "2026-01-01 100000",
            "2026-01-01 110000",
            "2026-01-01 120000",
            "2026-01-01 130000",
        ];

        for (i, stamp) in stamps.iter().enumerate() {
            for rel in ["notes/todo.md", ".env", long_name.as_str()] {
                let target = root.join(rel);
                fs::write(&target, format!("v{i}").as_bytes()).unwrap();
                let moved = archive_or_trash_file(
                    &policy,
                    &root,
                    &target,
                    rel,
                    Deletion::Versions,
                    "",
                    Style::File,
                    stamp,
                    &host,
                    &cancel,
                    &|| Ok(()),
                )
                .unwrap();
                assert!(moved);
            }
        }

        let archived = vec![
            (root.clone(), "notes/todo.md".to_owned()),
            (root.clone(), ".env".to_owned()),
            (root.clone(), long_name.clone()),
        ];
        prune_local_versions_batch(&archived, Style::File, 2).unwrap();

        let files_root = root.join(".shadowfilesync/versions/.shadowfilesync/files");
        let todo_versions: Vec<String> = fs::read_dir(files_root.join("notes"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(
            todo_versions.len(),
            2,
            "todo.md versions: {todo_versions:?}"
        );
        assert!(
            todo_versions
                .iter()
                .any(|n| n == "todo.md 2026-01-01 120000.md")
        );
        assert!(
            todo_versions
                .iter()
                .any(|n| n == "todo.md 2026-01-01 130000.md")
        );

        let env_versions: Vec<String> = fs::read_dir(&files_root)
            .unwrap()
            .filter_map(|e| {
                let e = e.unwrap();
                e.file_type()
                    .unwrap()
                    .is_file()
                    .then(|| e.file_name().into_string().unwrap())
            })
            .collect();
        assert_eq!(env_versions.len(), 2, ".env versions: {env_versions:?}");
        assert!(
            env_versions
                .iter()
                .any(|n| n == ".env 2026-01-01 120000.env")
        );
        assert!(
            env_versions
                .iter()
                .any(|n| n == ".env 2026-01-01 130000.env")
        );

        let versions_root = root.join(".shadowfilesync/versions");
        assert!(
            !versions_root
                .join("2026-01-01 100000")
                .join(&long_name)
                .exists()
        );
        assert!(
            !versions_root
                .join("2026-01-01 110000")
                .join(&long_name)
                .exists()
        );
        assert!(
            versions_root
                .join("2026-01-01 120000")
                .join(&long_name)
                .exists()
        );
        assert!(
            versions_root
                .join("2026-01-01 130000")
                .join(&long_name)
                .exists()
        );
    }

    #[test]
    fn apply_two_sided_ignores_drops_excluded_descend_dirs_symmetrically() {
        let mut left_tree = IgnoreRuleTree::new(false);
        left_tree
            .add_ignore_bytes(
                "",
                ".dockerignore",
                IgnoreFormat::Docker,
                b"build/\n!build/keep.txt\n",
            )
            .unwrap();
        let right_tree = IgnoreRuleTree::new(false);

        let mk = |rel: &str, is_dir: bool| SyncLocalEntry {
            rel: rel.into(),
            is_dir,
            size: if is_dir { 0 } else { 4 },
            mtime_sec: 100,
            mtime_nsec: 0,
            file_id: 0,
        };

        let mut left_map = BTreeMap::new();
        left_map.insert("build".into(), mk("build", true));
        left_map.insert("build/ignored.o".into(), mk("build/ignored.o", false));

        let mut right_map = BTreeMap::new();
        right_map.insert("build".into(), mk("build", true));
        right_map.insert("build/keep.txt".into(), mk("build/keep.txt", false));
        right_map.insert("build/ignored.o".into(), mk("build/ignored.o", false));

        apply_two_sided_ignores(&mut left_map, &mut right_map, &left_tree, &right_tree);

        assert!(
            !left_map.contains_key("build") && !right_map.contains_key("build"),
            "ExcludedDescend dir `build` must be dropped from both sides"
        );
        assert!(!left_map.contains_key("build/ignored.o"));
        assert!(!right_map.contains_key("build/ignored.o"));
        assert!(
            right_map.contains_key("build/keep.txt"),
            "re-included child must survive for syncing with implicit parent creation"
        );
    }

    struct FallbackRecycleHost {
        recycle_calls: std::sync::atomic::AtomicUsize,
        fail_disk_full: bool,
    }

    impl PeerHost for FallbackRecycleHost {
        fn supports_recycle_bin(&self) -> bool {
            true
        }

        fn recycle_file(&self, path: &Path) -> Result<()> {
            self.recycle_calls.fetch_add(1, Relaxed);
            if self.fail_disk_full {
                return Err(std::io::Error::from(std::io::ErrorKind::StorageFull).into());
            }
            fs::remove_file(path)?;
            Ok(())
        }
    }

    fn has_sfs_tmp_entries(dir: &Path) -> bool {
        fs::read_dir(dir).is_ok_and(|entries| {
            entries.flatten().any(|e| {
                e.file_name()
                    .to_str()
                    .is_some_and(|n| n.ends_with(".sfs_tmp"))
            })
        })
    }

    fn expect_matching(path: &Path) -> LocalExpectation {
        let meta = fs::symlink_metadata(path).unwrap();
        let (mtime_sec, mtime_nsec) = system_time_to_sec_nsec(meta.modified().unwrap());
        LocalExpectation::MustMatch {
            size: meta.len(),
            mtime_sec,
            mtime_nsec,
            file_id: meta_file_id(&meta),
        }
    }

    #[test]
    fn persist_downloaded_stage_with_policy_rolls_back_on_versions_and_recycle_fallback_failures() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        let stage_dir = tmp.path().join("stage_dir");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&stage_dir).unwrap();

        let rel = "doc.txt";
        let dst = root.join(rel);
        fs::write(&dst, b"current-dst").unwrap();
        let prior_archive = root.join(".shadowfilesync/versions").join(rel);
        fs::create_dir_all(prior_archive.parent().unwrap()).unwrap();
        fs::write(&prior_archive, b"prior-archive").unwrap();

        let cancel = std::sync::atomic::AtomicBool::new(false);
        let versions_policy = SyncExecPolicy {
            deletion: Deletion::Versions,
            version_style: Style::Replace,
            version_retain: 3,
            timestamp_tag: "2026-01-01 120000".into(),
            verify: false,
            continue_on_error: false,
            archived_rels: Arc::default(),
            skipped_dir_dels: Arc::default(),
            published_mtimes: Arc::default(),
        };
        let recycle_policy = SyncExecPolicy {
            deletion: Deletion::Recycle,
            version_style: Style::Replace,
            version_retain: 0,
            timestamp_tag: "2026-01-01 120000".into(),
            verify: false,
            continue_on_error: false,
            archived_rels: Arc::default(),
            skipped_dir_dels: Arc::default(),
            published_mtimes: Arc::default(),
        };
        let host = FallbackRecycleHost {
            recycle_calls: std::sync::atomic::AtomicUsize::new(0),
            fail_disk_full: false,
        };

        // 1. Tampered stage must fail `stage.check()?` before mutating `dst` or prior archive.
        for pol in [&versions_policy, &recycle_policy] {
            let mut st = StageFile::in_dir(&stage_dir).unwrap();
            st.as_file_mut().write_all(b"new-version").unwrap();
            let mut stage = PeerStage::seal(st, 11).unwrap();
            stage.file_mut().write_all(b"!").unwrap();
            let err = persist_downloaded_stage_with_policy(
                stage,
                &root,
                &dst,
                rel,
                Some(expect_matching(&dst)),
                pol,
                &host,
                &cancel,
            )
            .unwrap_err();
            assert!(!err.to_string().is_empty());
            assert_eq!(fs::read(&dst).unwrap(), b"current-dst");
            assert_eq!(fs::read(&prior_archive).unwrap(), b"prior-archive");
            assert_eq!(host.recycle_calls.load(Relaxed), 0);
            assert!(!has_sfs_tmp_entries(&root));
            assert!(!has_sfs_tmp_entries(prior_archive.parent().unwrap()));
        }

        // 2. Genuine `stage.persist` failure after `stage.check()` succeeds (Unix non-root):
        //    locking `stage_dir` to 0o555 lets `stage.check()` pass (`+x`) while making
        //    `rename_noreplace(stage -> dst)` fail with EACCES so rollback runs!
        #[cfg(unix)]
        if unsafe { libc::geteuid() } != 0 {
            use std::os::unix::fs::PermissionsExt;
            struct RestoreDirMode(PathBuf);
            impl Drop for RestoreDirMode {
                fn drop(&mut self) {
                    let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
                }
            }

            // 2a. Deletion::Versions (Style::Replace) rolls back both `dst` and prior archive.
            let mut st_v = StageFile::in_dir(&stage_dir).unwrap();
            st_v.as_file_mut().write_all(b"new-version").unwrap();
            let stage_v = PeerStage::seal(st_v, 11).unwrap();

            let mut st_r = StageFile::in_dir(&stage_dir).unwrap();
            st_r.as_file_mut().write_all(b"new-version").unwrap();
            let stage_r = PeerStage::seal(st_r, 11).unwrap();

            fs::set_permissions(&stage_dir, fs::Permissions::from_mode(0o555)).unwrap();
            let _guard = RestoreDirMode(stage_dir.clone());

            stage_v.check().unwrap();
            assert!(
                persist_downloaded_stage_with_policy(
                    stage_v,
                    &root,
                    &dst,
                    rel,
                    Some(expect_matching(&dst)),
                    &versions_policy,
                    &host,
                    &cancel,
                )
                .is_err()
            );
            assert_eq!(fs::read(&dst).unwrap(), b"current-dst");
            assert_eq!(fs::read(&prior_archive).unwrap(), b"prior-archive");
            assert!(versions_policy.archived_rels.lock().unwrap().is_empty());
            assert!(!has_sfs_tmp_entries(&root));
            assert!(!has_sfs_tmp_entries(prior_archive.parent().unwrap()));

            // 2b. Deletion::Recycle fallback rolls back `dst`, skips `recycle_file`, cleans temp dir.
            stage_r.check().unwrap();
            assert!(
                persist_downloaded_stage_with_policy(
                    stage_r,
                    &root,
                    &dst,
                    rel,
                    Some(expect_matching(&dst)),
                    &recycle_policy,
                    &host,
                    &cancel,
                )
                .is_err()
            );
            assert_eq!(fs::read(&dst).unwrap(), b"current-dst");
            assert_eq!(host.recycle_calls.load(Relaxed), 0);
            assert!(!has_sfs_tmp_entries(&root));
            drop(_guard);
        }

        // 3. Happy-path Deletion::Recycle fallback commits `dst`, calls `recycle_file` once,
        //    and cleans up the temporary sibling directory.
        let mut st_ok = StageFile::in_dir(&stage_dir).unwrap();
        st_ok.as_file_mut().write_all(b"committed-ok").unwrap();
        let stage_ok = PeerStage::seal(st_ok, 12).unwrap();
        persist_downloaded_stage_with_policy(
            stage_ok,
            &root,
            &dst,
            rel,
            Some(expect_matching(&dst)),
            &recycle_policy,
            &host,
            &cancel,
        )
        .unwrap();
        assert_eq!(fs::read(&dst).unwrap(), b"committed-ok");
        assert_eq!(host.recycle_calls.load(Relaxed), 1);
        assert!(!has_sfs_tmp_entries(&root));
    }

    #[test]
    fn local_dir_sync_deletion_propagates_disk_full_even_with_continue_on_error() {
        let tmp = tempfile::tempdir().unwrap();
        let left = tmp.path().join("left");
        let right = tmp.path().join("right");
        fs::create_dir_all(&left).unwrap();
        fs::create_dir_all(&right).unwrap();
        fs::write(right.join("stale.txt"), b"to-delete").unwrap();

        let mut opts = SyncOptions::basic(SyncDirectionMode::MirrorUpload);
        opts.deletion = Deletion::Recycle;
        opts.continue_on_error = true;

        let prog = SimpleProgress::new();
        let preview =
            preview_local_dir_sync_with_options(&left, &right, opts, None, &prog).unwrap();
        let host = FallbackRecycleHost {
            recycle_calls: std::sync::atomic::AtomicUsize::new(0),
            fail_disk_full: true,
        };
        let err = execute_local_dir_sync_with_options(&preview, &host, None, &prog).unwrap_err();
        assert!(
            crate::platform::is_disk_full_error(&err),
            "expected disk-full error to propagate instead of being swallowed: {err:#}"
        );
    }

    fn make_pattern_bytes(len: usize, seed: u64) -> Vec<u8> {
        let mut out = vec![0u8; len];
        let mut state = seed ^ 0x9E37_79B9_7F4A_7C15;
        let (chunks, rem) = out.as_chunks_mut::<8>();
        for c in chunks {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            *c = state.to_le_bytes();
        }
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        rem.copy_from_slice(&state.to_le_bytes()[..rem.len()]);
        out
    }

    #[test]
    fn preallocate_local_stage_preserves_zero_logical_eof() {
        let tmp = tempfile::tempdir().unwrap();
        let stage = StageFile::in_dir(tmp.path()).unwrap();
        crate::platform::preallocate_file(stage.as_file(), 1024 * 1024);
        assert_eq!(
            stage.as_file().metadata().unwrap().len(),
            0,
            "preallocation must not extend logical file size before data is written"
        );
    }

    #[test]
    fn local_dir_sync_10mib_file_unverified_and_verified_exact_bytes() {
        let tmp = tempfile::tempdir().unwrap();
        let left = tmp.path().join("left");
        let right_fast = tmp.path().join("right_fast");
        let right_verified = tmp.path().join("right_verified");
        fs::create_dir_all(&left).unwrap();
        fs::create_dir_all(&right_fast).unwrap();
        fs::create_dir_all(&right_verified).unwrap();

        // 10 MiB + 777 bytes: exercises non-chunk-aligned tails for both 4 MiB copy_file_range
        // and 1 MiB decoupled 2-thread producer-consumer pipeline.
        let payload = make_pattern_bytes(10 * 1024 * 1024 + 777, 0xA1B2_C3D4);
        let expected_len = payload.len() as u64;
        fs::write(left.join("large_payload.bin"), &payload).unwrap();

        let host = crate::host::DefaultPeerHost;

        // 1. verify = false: exercises preallocate_local_stage + kernel zero-copy on Linux/Android.
        {
            let mut opts = SyncOptions::basic(SyncDirectionMode::MirrorUpload);
            opts.verify = false;
            opts.continue_on_error = false;
            let prog = SimpleProgress::new();
            let preview =
                preview_local_dir_sync_with_options(&left, &right_fast, opts, None, &prog).unwrap();
            let summary =
                execute_local_dir_sync_with_options(&preview, &host, None, &prog).unwrap();
            assert_eq!(summary.files_transferred, 1);
            assert_eq!(summary.bytes_transferred, expected_len);
            assert_eq!(summary.skipped_count, 0);
            assert!(summary.warnings.is_empty(), "{:?}", summary.warnings);
            assert_eq!(prog.bytes.load(Relaxed), expected_len);
            assert_eq!(
                fs::read(right_fast.join("large_payload.bin")).unwrap(),
                payload
            );
            assert!(!has_sfs_tmp_entries(&right_fast));
        }

        // 2. verify = true: exercises preallocate_local_stage + decoupled 2-thread pipeline
        //    + on-the-fly XXH3-128 hashing + post-sync durable read-back verification.
        {
            let mut opts = SyncOptions::basic(SyncDirectionMode::MirrorUpload);
            opts.verify = true;
            opts.continue_on_error = false;
            let prog = SimpleProgress::new();
            let preview =
                preview_local_dir_sync_with_options(&left, &right_verified, opts, None, &prog)
                    .unwrap();
            let summary =
                execute_local_dir_sync_with_options(&preview, &host, None, &prog).unwrap();
            assert_eq!(summary.files_transferred, 1);
            assert_eq!(summary.bytes_transferred, expected_len);
            assert_eq!(summary.skipped_count, 0);
            assert!(summary.warnings.is_empty(), "{:?}", summary.warnings);
            assert_eq!(prog.bytes.load(Relaxed), expected_len);
            assert_eq!(
                fs::read(right_verified.join("large_payload.bin")).unwrap(),
                payload
            );
            assert!(!has_sfs_tmp_entries(&right_verified));
        }
    }

    struct CancelAfterFirstPublishHost {
        progress: Arc<SimpleProgress>,
    }

    impl PeerHost for CancelAfterFirstPublishHost {
        fn on_file_published(&self, _path: &Path) {
            self.progress.cancel.store(true, Relaxed);
        }
    }

    #[test]
    fn local_dir_sync_mixed_small_and_large_overwrite_and_cancellation() {
        let tmp = tempfile::tempdir().unwrap();
        let left = tmp.path().join("left");
        let right = tmp.path().join("right");
        fs::create_dir_all(&left).unwrap();
        fs::create_dir_all(&right).unwrap();

        let small_v1 = b"small-v1-content".to_vec();
        let medium_v1 = make_pattern_bytes(700 * 1024 + 33, 11);
        let large_v1 = make_pattern_bytes(9 * 1024 * 1024 + 123, 22);
        fs::write(left.join("empty.bin"), b"").unwrap();
        fs::write(left.join("small.txt"), &small_v1).unwrap();
        fs::write(left.join("medium.bin"), &medium_v1).unwrap();
        fs::write(left.join("large.bin"), &large_v1).unwrap();
        for i in 0..4 {
            fs::write(
                left.join(format!("tiny_{i}.txt")),
                format!("tiny-payload-{i}"),
            )
            .unwrap();
        }

        let host = crate::host::DefaultPeerHost;

        // Pass 1: initial sync of mixed empty + small + medium + large files (`verify = false`).
        let mut opts = SyncOptions::basic(SyncDirectionMode::MirrorUpload);
        opts.verify = false;
        opts.continue_on_error = false;
        let prog = SimpleProgress::new();
        let preview =
            preview_local_dir_sync_with_options(&left, &right, opts.clone(), None, &prog).unwrap();
        let summary = execute_local_dir_sync_with_options(&preview, &host, None, &prog).unwrap();
        assert_eq!(summary.files_transferred, 8);
        assert_eq!(summary.skipped_count, 0);
        assert!(summary.warnings.is_empty(), "{:?}", summary.warnings);
        assert_eq!(fs::read(right.join("empty.bin")).unwrap(), b"");
        assert_eq!(fs::read(right.join("small.txt")).unwrap(), small_v1);
        assert_eq!(fs::read(right.join("medium.bin")).unwrap(), medium_v1);
        assert_eq!(fs::read(right.join("large.bin")).unwrap(), large_v1);
        assert!(!has_sfs_tmp_entries(&right));

        // Pass 2: overwrite mixed small + medium + large files (`verify = true`), advancing mtime.
        let small_v2 = b"small-v2-overwritten-payload".to_vec();
        let medium_v2 = make_pattern_bytes(720 * 1024 + 7, 33);
        let large_v2 = make_pattern_bytes(9 * 1024 * 1024 + 456, 44);
        let newer_sec = chrono::Utc::now().timestamp() + 30;
        for (name, data) in [
            ("small.txt", small_v2.as_slice()),
            ("medium.bin", medium_v2.as_slice()),
            ("large.bin", large_v2.as_slice()),
        ] {
            let p = left.join(name);
            fs::write(&p, data).unwrap();
            let f = fs::File::options().write(true).open(&p).unwrap();
            apply_modified(&f, newer_sec, 0).unwrap();
        }

        let mut opts_v2 = SyncOptions::basic(SyncDirectionMode::MirrorUpload);
        opts_v2.verify = true;
        opts_v2.continue_on_error = false;
        let prog_v2 = SimpleProgress::new();
        let preview_v2 =
            preview_local_dir_sync_with_options(&left, &right, opts_v2, None, &prog_v2).unwrap();
        assert_eq!(preview_v2.upload_count, 3);
        let summary_v2 =
            execute_local_dir_sync_with_options(&preview_v2, &host, None, &prog_v2).unwrap();
        assert_eq!(summary_v2.files_transferred, 3);
        assert_eq!(summary_v2.skipped_count, 0);
        assert!(summary_v2.warnings.is_empty(), "{:?}", summary_v2.warnings);
        assert_eq!(fs::read(right.join("small.txt")).unwrap(), small_v2);
        assert_eq!(fs::read(right.join("medium.bin")).unwrap(), medium_v2);
        assert_eq!(fs::read(right.join("large.bin")).unwrap(), large_v2);
        assert_eq!(
            fs::read(right.join("tiny_0.txt")).unwrap(),
            b"tiny-payload-0"
        );
        assert!(!has_sfs_tmp_entries(&right));

        // Pass 3: cancellation tests (pre-cancelled and deterministic mid-sync cancellation).
        let right_cancel = tmp.path().join("right_cancel");
        fs::create_dir_all(&right_cancel).unwrap();
        let mut opts_cancel = SyncOptions::basic(SyncDirectionMode::MirrorUpload);
        opts_cancel.verify = true;
        opts_cancel.continue_on_error = true;

        let prog_pre = SimpleProgress::new();
        let preview_cancel = preview_local_dir_sync_with_options(
            &left,
            &right_cancel,
            opts_cancel.clone(),
            None,
            &prog_pre,
        )
        .unwrap();
        prog_pre.cancel.store(true, Relaxed);
        assert!(
            execute_local_dir_sync_with_options(&preview_cancel, &host, None, &prog_pre).is_err()
        );
        assert_eq!(prog_pre.bytes.load(Relaxed), 0);
        assert!(fs::read_dir(&right_cancel).unwrap().next().is_none());

        // Mid-sync cancellation across parallel workers (small + large verified files):
        let left_mid = tmp.path().join("left_mid");
        let right_mid = tmp.path().join("right_mid");
        fs::create_dir_all(&left_mid).unwrap();
        fs::create_dir_all(&right_mid).unwrap();
        let big_a = make_pattern_bytes(9 * 1024 * 1024 + 17, 55);
        let big_b = make_pattern_bytes(9 * 1024 * 1024 + 29, 66);
        let small_c = b"quick-trigger".to_vec();
        fs::write(left_mid.join("00_trigger.txt"), &small_c).unwrap();
        fs::write(left_mid.join("01_big_a.bin"), &big_a).unwrap();
        fs::write(left_mid.join("02_big_b.bin"), &big_b).unwrap();
        for i in 3..8 {
            fs::write(left_mid.join(format!("{i:02}_small.txt")), b"extra").unwrap();
        }

        let prog_mid = SimpleProgress::new();
        let preview_mid = preview_local_dir_sync_with_options(
            &left_mid,
            &right_mid,
            opts_cancel,
            None,
            &prog_mid,
        )
        .unwrap();
        let cancel_host = CancelAfterFirstPublishHost {
            progress: Arc::clone(&prog_mid),
        };
        assert!(
            execute_local_dir_sync_with_options(&preview_mid, &cancel_host, None, &prog_mid)
                .is_err()
        );
        assert!(
            !has_sfs_tmp_entries(&right_mid),
            "cancelled sync must clean up all .sfs_tmp stage files"
        );
        // Any file that managed to publish before cancel must be 100% byte-intact.
        for entry in fs::read_dir(&right_mid).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name();
            assert_eq!(
                fs::read(entry.path()).unwrap(),
                fs::read(left_mid.join(&name)).unwrap(),
                "published file {} must never be partial or corrupted",
                name.to_string_lossy()
            );
        }
    }

    #[test]
    fn copy_large_pipelined_handles_truncation_and_cancellation_without_hanging() {
        let tmp = tempfile::tempdir().unwrap();
        let src_path = tmp.path().join("short_src.bin");
        let dst_path = tmp.path().join("dst.bin");
        let actual = make_pattern_bytes(2 * 1024 * 1024 + 99, 77);
        fs::write(&src_path, &actual).unwrap();

        // 1. Source shorter than expected `remaining` must detect truncation cleanly without hang.
        {
            let mut src = fs::File::open(&src_path).unwrap();
            let mut dst = fs::File::create(&dst_path).unwrap();
            let mut remaining = 9 * 1024 * 1024u64;
            let mut copied = 0u64;
            let mut hasher = Some(XxHash3_128::new());
            let prog = SimpleProgress::new();
            let abort = std::sync::atomic::AtomicBool::new(false);
            let err = copy_large_pipelined(
                &mut src,
                &mut dst,
                "short_src.bin",
                &mut remaining,
                &mut copied,
                &mut hasher,
                &prog,
                &abort,
            )
            .unwrap_err();
            assert!(
                err.to_string().contains("被截断"),
                "expected truncation error, got: {err:#}"
            );
            assert_eq!(copied, prog.bytes.load(Relaxed));
        }

        // 2. Abort flag stops pipeline immediately without leaking reader thread.
        {
            let mut src = fs::File::open(&src_path).unwrap();
            let mut dst = fs::File::create(&dst_path).unwrap();
            let mut remaining = 9 * 1024 * 1024u64;
            let mut copied = 0u64;
            let mut hasher = Some(XxHash3_128::new());
            let prog = SimpleProgress::new();
            let abort = std::sync::atomic::AtomicBool::new(true);
            let err = copy_large_pipelined(
                &mut src,
                &mut dst,
                "short_src.bin",
                &mut remaining,
                &mut copied,
                &mut hasher,
                &prog,
                &abort,
            )
            .unwrap_err();
            assert!(err.to_string().contains("已取消"), "got: {err:#}");
            assert_eq!(copied, 0);
            assert_eq!(prog.bytes.load(Relaxed), 0);
        }

        // 3. Source larger than expected `remaining` (grew mid-copy) must fail EOF probe cleanly.
        for expected_len in [2 * 1024 * 1024u64, 1024 * 1024 + 37] {
            let mut src = fs::File::open(&src_path).unwrap();
            let mut dst = fs::File::create(&dst_path).unwrap();
            let mut remaining = expected_len;
            let mut copied = 0u64;
            let mut hasher = Some(XxHash3_128::new());
            let prog = SimpleProgress::new();
            let abort = std::sync::atomic::AtomicBool::new(false);
            let err = copy_large_pipelined(
                &mut src,
                &mut dst,
                "short_src.bin",
                &mut remaining,
                &mut copied,
                &mut hasher,
                &prog,
                &abort,
            )
            .unwrap_err();
            assert!(
                err.to_string().contains("变大"),
                "expected source-growth error for expected_len={expected_len}, got: {err:#}"
            );
            assert_eq!(copied, prog.bytes.load(Relaxed));
        }

        // 4. Exact-size pipelined copy succeeds with matching bytes and XXH3-128 hash.
        {
            let mut src = fs::File::open(&src_path).unwrap();
            let mut dst = fs::File::create(&dst_path).unwrap();
            let mut remaining = actual.len() as u64;
            let mut copied = 0u64;
            let mut hasher = Some(XxHash3_128::new());
            let prog = SimpleProgress::new();
            let abort = std::sync::atomic::AtomicBool::new(false);
            let ran = copy_large_pipelined(
                &mut src,
                &mut dst,
                "short_src.bin",
                &mut remaining,
                &mut copied,
                &mut hasher,
                &prog,
                &abort,
            )
            .unwrap();
            assert!(ran);
            assert_eq!(remaining, 0);
            assert_eq!(copied, actual.len() as u64);
            assert_eq!(prog.bytes.load(Relaxed), actual.len() as u64);
            assert_eq!(
                hasher.unwrap().finish_128().to_le_bytes(),
                XxHash3_128::oneshot(&actual).to_le_bytes()
            );
            assert_eq!(fs::read(&dst_path).unwrap(), actual);
        }
    }

    #[test]
    fn flush_local_volume_and_deferred_parent_persist_work() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        fs::create_dir_all(&root).unwrap();

        let mut st = StageFile::in_dir(&root).unwrap();
        st.as_file_mut().write_all(b"brand-new").unwrap();
        let stage = PeerStage::seal(st, 9).unwrap();
        let dst = root.join("new.txt");
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let policy = SyncExecPolicy {
            deletion: Deletion::Permanent,
            version_style: Style::Replace,
            version_retain: 0,
            timestamp_tag: "2026-01-01 120000".into(),
            verify: false,
            continue_on_error: false,
            archived_rels: Arc::default(),
            skipped_dir_dels: Arc::default(),
            published_mtimes: Arc::default(),
        };
        persist_downloaded_stage_with_policy_ex(
            stage,
            &root,
            &dst,
            "new.txt",
            Some(LocalExpectation::MustBeAbsent),
            &policy,
            &crate::host::DefaultPeerHost,
            &cancel,
            false,
        )
        .unwrap();
        assert_eq!(fs::read(&dst).unwrap(), b"brand-new");

        let mut st2 = StageFile::in_dir(&root).unwrap();
        st2.as_file_mut().write_all(b"synced-parent").unwrap();
        let stage2 = PeerStage::seal(st2, 13).unwrap();
        let dst2 = root.join("synced.txt");
        persist_downloaded_stage_with_policy_ex(
            stage2,
            &root,
            &dst2,
            "synced.txt",
            Some(LocalExpectation::MustBeAbsent),
            &policy,
            &crate::host::DefaultPeerHost,
            &cancel,
            true,
        )
        .unwrap();
        assert_eq!(fs::read(&dst2).unwrap(), b"synced-parent");

        // Versioned overwrite with sync_parent = true & false threads through archive_and_commit.
        let version_policy = SyncExecPolicy {
            deletion: Deletion::Versions,
            version_style: Style::Folder,
            version_retain: 0,
            timestamp_tag: "2026-01-01 120000".into(),
            verify: false,
            continue_on_error: false,
            archived_rels: Arc::default(),
            skipped_dir_dels: Arc::default(),
            published_mtimes: Arc::default(),
        };
        let meta = fs::symlink_metadata(&dst2).unwrap();
        let (sec, nsec) = system_time_to_sec_nsec(meta.modified().unwrap());
        let mut st3 = StageFile::in_dir(&root).unwrap();
        st3.as_file_mut().write_all(b"v2-versioned").unwrap();
        let stage3 = PeerStage::seal(st3, 12).unwrap();
        persist_downloaded_stage_with_policy_ex(
            stage3,
            &root,
            &dst2,
            "synced.txt",
            Some(LocalExpectation::MustMatch {
                size: meta.len(),
                mtime_sec: sec,
                mtime_nsec: nsec,
                file_id: meta_file_id(&meta),
            }),
            &version_policy,
            &crate::host::DefaultPeerHost,
            &cancel,
            true,
        )
        .unwrap();
        assert_eq!(fs::read(&dst2).unwrap(), b"v2-versioned");
        assert_eq!(
            fs::read(root.join(".shadowfilesync/versions/2026-01-01 120000/synced.txt")).unwrap(),
            b"synced-parent"
        );

        let replace_policy = SyncExecPolicy {
            deletion: Deletion::Versions,
            version_style: Style::Replace,
            version_retain: 0,
            timestamp_tag: String::new(),
            verify: false,
            continue_on_error: false,
            archived_rels: Arc::default(),
            skipped_dir_dels: Arc::default(),
            published_mtimes: Arc::default(),
        };
        let meta2 = fs::symlink_metadata(&dst2).unwrap();
        let (sec2, nsec2) = system_time_to_sec_nsec(meta2.modified().unwrap());
        let mut st4 = StageFile::in_dir(&root).unwrap();
        st4.as_file_mut().write_all(b"v3-replace").unwrap();
        let stage4 = PeerStage::seal(st4, 10).unwrap();
        persist_downloaded_stage_with_policy_ex(
            stage4,
            &root,
            &dst2,
            "synced.txt",
            Some(LocalExpectation::MustMatch {
                size: meta2.len(),
                mtime_sec: sec2,
                mtime_nsec: nsec2,
                file_id: meta_file_id(&meta2),
            }),
            &replace_policy,
            &crate::host::DefaultPeerHost,
            &cancel,
            false,
        )
        .unwrap();
        assert_eq!(fs::read(&dst2).unwrap(), b"v3-replace");
        assert_eq!(
            fs::read(root.join(".shadowfilesync/versions/latest/synced.txt")).unwrap(),
            b"v2-versioned"
        );

        flush_local_volume(&root).unwrap();
        #[cfg(unix)]
        assert!(flush_local_volume(&root.join("missing-dir")).is_err());
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn small_download_full_sync_forces_fsync_on_fuse_and_nested_submounts() {
        // Trusted volume on root dev, non-verify overwrite uses fast fdatasync.
        assert!(!small_download_full_sync(true, true, false));
        // Untrusted FUSE volume (Linux or Android) forces full fsync.
        assert!(small_download_full_sync(false, true, false));
        // Nested submount (stage_dev != root_dev) forces full fsync.
        assert!(small_download_full_sync(true, false, false));
        assert!(small_download_full_sync(false, false, false));
        // Verified mode forces full fsync on Linux and preserves fdatasync on native Android.
        assert_eq!(
            small_download_full_sync(true, true, true),
            cfg!(target_os = "linux")
        );
    }
}
