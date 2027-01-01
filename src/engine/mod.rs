#[cfg(any(windows, target_os = "macos"))]
mod activity;
mod apply;
mod copy_to;
mod decisions;
#[cfg(windows)]
mod snapshot;
pub use decisions::{Decision, FileIssue, IssueKind};
mod dir_lock;
pub use copy_to::CopyTo;
mod ffs_history;
mod file_id;
#[cfg(windows)]
pub(crate) fn source_file_id(path: &Path, file: Option<&File>) -> Option<std::num::NonZeroU64> {
    match file {
        Some(handle) => file_id::handle(handle),
        None => file_id::exact_at(path),
    }
}
mod filter;
pub(crate) use filter::PeerFilter;
mod follow;
mod history;
mod links;
#[cfg(any(target_os = "macos", all(test, target_os = "linux")))]
mod macos_scan;
mod manual;
pub(crate) mod remote;
pub use manual::{EditMode, EditRequest, Edits};
mod masks;
mod moves;
mod names;
mod native;
mod parallel;
mod permissions;
mod preflight;
pub(crate) use preflight::check_ffs_lock;
mod progress;
pub(crate) mod recycle;
pub(crate) use progress::FileTask;
mod retry;
pub(crate) mod roots;
mod selection;
pub use selection::{Selection, SelectionBackup};
mod timestamp;
mod transfer;
#[cfg(windows)]
pub(crate) use transfer::clear_readonly;
pub(crate) use transfer::peer_hash;
pub mod versions;
pub mod watch;
use crate::storage::{Policy, Workers};
use file_id::FileId;
use transfer::{Digest, fingerprint};

use crate::model::{Compare, Direction, Job, LinkMode, Mode};
use crate::safety::{MutexExt, open_read_nofollow as read_nofollow};
use anyhow::{Context, Result, bail, ensure};
use filter::{Layer, Rules};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fs::{self, File, Metadata},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
    time::{Duration, SystemTime},
};

#[repr(align(128))]
#[derive(Default)]
struct CachePad;

struct ActiveTracking(AtomicBool);

impl Default for ActiveTracking {
    fn default() -> Self {
        Self(AtomicBool::new(true))
    }
}

#[derive(Clone, Default)]
pub struct ScanSideMeta {
    pub label: String,
    pub peer_device: Option<(
        crate::peer::identity::PeerOs,
        crate::peer::identity::DeviceForm,
    )>,
}

#[repr(C)]
#[derive(Default)]
pub struct Progress {
    #[cfg(windows)]
    snapshots: snapshot::Cache,
    decisions: decisions::Decisions,
    pub cancel: AtomicBool,
    paused: AtomicBool,
    wait_epoch: AtomicU64,
    lock_lost: std::sync::Arc<AtomicBool>,
    held_writers: std::sync::Arc<AtomicU64>,
    phase: std::sync::atomic::AtomicU8,
    pub waiting: AtomicU64,
    pub polling: AtomicBool,
    pub checking_root: std::sync::Mutex<Option<String>>,
    pub lock_wait: std::sync::Mutex<Option<String>>,
    pub offline: std::sync::Mutex<Option<String>>,
    track_active: ActiveTracking,
    active: std::sync::Mutex<progress::ActiveFiles>,
    pub retries: AtomicU64,
    pub skipped_conflicts: AtomicU64,
    pub difference_count: AtomicU64,
    pub cleanup_warnings: std::sync::Mutex<Vec<String>>,
    pub identity_warnings: std::sync::Mutex<Vec<String>>,
    pub omitted_streams: std::sync::Mutex<Vec<String>>,
    pub file_errors: std::sync::Mutex<std::collections::BTreeMap<(usize, PathBuf), String>>,
    _pad_read: CachePad,
    pub read: AtomicU64,
    _pad_verified: CachePad,
    pub verified: AtomicU64,
    _pad_scanned: CachePad,
    pub scanned: AtomicU64,
    pub left_scanned: AtomicU64,
    pub right_scanned: AtomicU64,
    warm_left_scanned: AtomicU64,
    warm_right_scanned: AtomicU64,
    scan_dir_tick: [AtomicU64; 2],
    scan_active: AtomicBool,
    pass_generation: AtomicU64,
    scan_current: std::sync::Mutex<[String; 2]>,
    scan_sides: std::sync::Mutex<[ScanSideMeta; 2]>,
    _pad_done: CachePad,
    pub done: AtomicU64,
    _pad_bytes: CachePad,
    pub bytes: AtomicU64,
    _pad_native_bytes: CachePad,
    pub native_bytes: AtomicU64,
}
#[derive(Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum Phase {
    #[default]
    Scanning,
    Preflight,
    Transferring,
    Saving,
    Rechecking,
}

impl Progress {
    // A refused cleanup does not undo an acknowledged publication.
    fn cleanup(&self, path: &Path, result: Result<()>) {
        if let Err(error) = result {
            self.cleanup_warnings.lock_ok().push(format!(
                "已提交，旧副本清理失败，请检查 {}：{error:#}",
                path.display()
            ));
        }
    }
    pub fn warning_count(&self) -> u64 {
        self.skipped_conflicts.load(Relaxed)
            + self.difference_count.load(Relaxed)
            + self.omitted_streams.lock_ok().len() as u64
            + self.cleanup_warnings.lock_ok().len() as u64
            + self.identity_warnings.lock_ok().len() as u64
    }
    pub fn has_warnings(&self, browse_only: bool) -> bool {
        self.warning_count() > 0 || browse_only
    }
    pub fn start_pass(&self) {
        self.reset_decisions();
        *self.cleanup_warnings.lock_ok() = Vec::new();
        *self.identity_warnings.lock_ok() = Vec::new();
        *self.omitted_streams.lock_ok() = Vec::new();
        self.file_errors.lock_ok().clear();
        self.lock_lost.store(false, Relaxed);
        for counter in [
            &self.read,
            &self.scanned,
            &self.left_scanned,
            &self.right_scanned,
            &self.warm_left_scanned,
            &self.warm_right_scanned,
            &self.scan_dir_tick[0],
            &self.scan_dir_tick[1],
            &self.verified,
            &self.done,
            &self.retries,
            &self.skipped_conflicts,
            &self.difference_count,
            &self.bytes,
            &self.native_bytes,
        ] {
            counter.store(0, Relaxed);
        }
        self.scan_active.store(false, Relaxed);
        self.pass_generation.fetch_add(1, Relaxed);
        *self.scan_current.lock_ok() = [String::new(), String::new()];
        *self.scan_sides.lock_ok() = Default::default();
        self.set_phase(Phase::Scanning);
    }

    /// Reset scan counters for a follow-up recheck pass while preserving
    /// completed item counts and publication warnings from the preceding edit/copy.
    pub fn start_recheck(&self) {
        self.reset_decisions();
        self.file_errors.lock_ok().clear();
        self.lock_lost.store(false, Relaxed);
        for counter in [
            &self.read,
            &self.scanned,
            &self.left_scanned,
            &self.right_scanned,
            &self.warm_left_scanned,
            &self.warm_right_scanned,
            &self.scan_dir_tick[0],
            &self.scan_dir_tick[1],
            &self.verified,
            &self.retries,
            &self.skipped_conflicts,
            &self.difference_count,
            &self.bytes,
            &self.native_bytes,
        ] {
            counter.store(0, Relaxed);
        }
        self.scan_active.store(false, Relaxed);
        self.pass_generation.fetch_add(1, Relaxed);
        *self.scan_current.lock_ok() = [String::new(), String::new()];
        *self.scan_sides.lock_ok() = Default::default();
        self.set_phase(Phase::Rechecking);
    }

    pub fn add_side_scanned(&self, side: usize, count: u64) {
        if count == 0 {
            return;
        }
        if side == 0 {
            self.left_scanned.fetch_add(count, Relaxed);
        } else {
            self.right_scanned.fetch_add(count, Relaxed);
        }
    }

    pub fn add_warm_scanned(&self, side: usize, count: u64) {
        if count == 0 {
            return;
        }
        if side == 0 {
            self.warm_left_scanned.fetch_add(count, Relaxed);
        } else {
            self.warm_right_scanned.fetch_add(count, Relaxed);
        }
    }

    pub fn side_scanned(&self, side: usize) -> u64 {
        if side == 0 {
            self.left_scanned
                .load(Relaxed)
                .max(self.warm_left_scanned.load(Relaxed))
        } else {
            self.right_scanned
                .load(Relaxed)
                .max(self.warm_right_scanned.load(Relaxed))
        }
    }

    pub fn set_scan_current(&self, side: usize, path: impl Into<String>) {
        if side < 2
            && let Ok(mut guard) = self.scan_current.try_lock()
        {
            guard[side] = path.into();
        }
    }

    pub(crate) fn note_scan_dir(&self, side: usize, rel: &Path) {
        if side < 2
            && !rel.as_os_str().is_empty()
            && self.scan_dir_tick[side]
                .fetch_add(1, Relaxed)
                .is_multiple_of(16)
            && let Ok(mut guard) = self.scan_current.try_lock()
        {
            guard[side] = rel.to_string_lossy().into_owned();
        }
    }

    pub fn scan_current(&self) -> [String; 2] {
        self.scan_current.lock_ok().clone()
    }

    pub fn set_scan_sides(&self, left: ScanSideMeta, right: ScanSideMeta) {
        *self.scan_sides.lock_ok() = [left, right];
        self.scan_active.store(true, Relaxed);
    }

    pub fn scan_sides(&self) -> [ScanSideMeta; 2] {
        self.scan_sides.lock_ok().clone()
    }

    pub fn scan_active(&self) -> bool {
        self.scan_active.load(Relaxed)
    }

    pub fn pass_generation(&self) -> u64 {
        self.pass_generation.load(Relaxed)
    }

    pub(crate) fn set_phase(&self, phase: Phase) {
        if !matches!(phase, Phase::Scanning | Phase::Rechecking) {
            self.scan_active.store(false, Relaxed);
        }
        self.phase.store(phase as u8, Relaxed);
    }
    pub fn phase(&self) -> Phase {
        match self.phase.load(Relaxed) {
            1 => Phase::Preflight,
            2 => Phase::Transferring,
            3 => Phase::Saving,
            4 => Phase::Rechecking,
            _ => Phase::Scanning,
        }
    }
    pub fn wait_epoch(&self) -> u64 {
        self.wait_epoch.load(std::sync::atomic::Ordering::Acquire)
    }
    pub fn bump_wait_epoch(&self) {
        self.wait_epoch
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    }
    pub fn paused(&self) -> bool {
        self.paused.load(std::sync::atomic::Ordering::Acquire)
    }
    pub fn toggle_pause(&self) {
        self.paused
            .fetch_xor(true, std::sync::atomic::Ordering::AcqRel);
        self.bump_wait_epoch();
    }
    pub(crate) fn waiting_for_input(&self) -> bool {
        self.paused()
            || self
                .decisions
                .asking
                .load(std::sync::atomic::Ordering::Acquire)
    }
    pub(crate) fn stopping(&self) -> bool {
        self.cancel.load(Relaxed) || self.lock_lost.load(Relaxed)
    }
    pub(crate) fn check(&self) -> Result<()> {
        // Wait only at safe boundaries. A paused job keeps its writer
        // locks and can be cancelled without having to resume it first.
        let mut waited = false;
        while self.waiting_for_input() && !self.stopping() {
            waited = true;
            std::thread::sleep(Duration::from_millis(50));
        }
        if waited {
            self.bump_wait_epoch();
        }
        ensure!(
            !self.lock_lost.load(Relaxed),
            crate::i18n::tr("写入目录锁丢失或无法续期，已停止同步。请重新比较")
        );
        ensure!(!self.cancel.load(Relaxed), crate::i18n::tr("操作已取消"));
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum DriveDocument {
    Document,
    Spreadsheet,
    Presentation,
    Drawing,
    Form,
}

// Unlike a move fingerprint, an archive receipt must identify the exact
// Drive object and the server version returned by the final rename.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct DriveRevision {
    id: String,
    version: std::num::NonZeroU64,
}

// Keep the on-disk layout independent of the in-memory scan representation.
// Content comparisons still store their digest inline, even for large trees.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "StoredStamp", into = "StoredStamp")]
pub struct Stamp {
    document: Option<DriveDocument>,
    pub dir: bool,
    pub size: u64,
    pub modified: SystemTime,
    file_id: FileId,
    hash: Option<Digest>,
    seconds_only: bool,
    foreign_link: bool,
    compared_content: bool,
    extra: Option<Box<StampExtra>>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct StampExtra {
    // Directories and multiply linked files still have an identity for this
    // preview. Never use it to infer a move or persist it in history.
    preview_id: FileId,
    drive_revision: Option<DriveRevision>,
    link: Option<links::Link>,
    archived_utc: Option<i64>,
    // Exact wire (sec, nsec) preserved when host `SystemTime` loses sub-100ns precision
    // (e.g. Windows controller talking to Linux/macOS/Android nanosecond filesystems).
    raw_mtime: Option<(i64, u32)>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct StoredStamp {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    document: Option<DriveDocument>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    drive_revision: Option<DriveRevision>,
    pub dir: bool,
    pub size: u64,
    #[serde(with = "timestamp")]
    pub modified: SystemTime,
    // Local to one side of a pair. An ID is a hint for locating moved
    // files, never evidence that two files contain the same bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    file_id: FileId,
    hash: Option<Digest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    link: Option<links::Link>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    seconds_only: bool,
    // FreeFileSync stores a link timestamp, without its target text.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    foreign_link: bool,
    // Imported content baselines have no digest. Keep their comparison
    // strength even when this entry is excluded from a later run.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    compared_content: bool,
    // Exact UTC archive timestamp (seconds since Unix epoch) for remote version
    // retention, avoiding timezone-naive local wall-clock ordering bugs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    archived_utc: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    raw_mtime: Option<(i64, u32)>,
}

impl From<StoredStamp> for Stamp {
    fn from(s: StoredStamp) -> Self {
        let extra = (s.drive_revision.is_some()
            || s.link.is_some()
            || s.archived_utc.is_some()
            || s.raw_mtime.is_some())
        .then(|| {
            Box::new(StampExtra {
                preview_id: None,
                drive_revision: s.drive_revision,
                link: s.link,
                archived_utc: s.archived_utc,
                raw_mtime: s.raw_mtime,
            })
        });
        Self {
            document: s.document,
            dir: s.dir,
            size: s.size,
            modified: s.modified,
            file_id: s.file_id,
            hash: s.hash,
            seconds_only: s.seconds_only,
            foreign_link: s.foreign_link,
            compared_content: s.compared_content,
            extra,
        }
    }
}
impl From<Stamp> for StoredStamp {
    fn from(s: Stamp) -> Self {
        let extra = s.extra.map(|e| *e).unwrap_or_default();
        Self {
            document: s.document,
            drive_revision: extra.drive_revision,
            dir: s.dir,
            size: s.size,
            modified: s.modified,
            file_id: s.file_id,
            hash: s.hash,
            link: extra.link,
            seconds_only: s.seconds_only,
            foreign_link: s.foreign_link,
            compared_content: s.compared_content,
            archived_utc: extra.archived_utc,
            raw_mtime: extra.raw_mtime,
        }
    }
}

impl Stamp {
    fn extra(&self) -> &StampExtra {
        self.extra.as_deref().unwrap_or(&StampExtra {
            preview_id: None,
            drive_revision: None,
            link: None,
            archived_utc: None,
            raw_mtime: None,
        })
    }
    fn extra_mut(&mut self) -> &mut StampExtra {
        self.extra.get_or_insert_with(Default::default)
    }
    pub(in crate::engine) fn wire_mtime(&self) -> (i64, u32) {
        self.extra()
            .raw_mtime
            .unwrap_or_else(|| crate::peer::fs_ops::system_time_to_sec_nsec(self.modified))
    }
    pub(in crate::engine) fn set_wire_mtime(&mut self, sec: i64, nsec: u32) {
        if crate::peer::fs_ops::system_time_to_sec_nsec(self.modified) != (sec, nsec) {
            self.extra_mut().raw_mtime = Some((sec, nsec));
        } else if let Some(extra) = self.extra.as_mut() {
            extra.raw_mtime = None;
        }
    }
    pub fn document_label(&self) -> Option<&'static str> {
        Some(match self.document? {
            DriveDocument::Document => "文档",
            DriveDocument::Spreadsheet => "表格",
            DriveDocument::Presentation => "演示文稿",
            DriveDocument::Drawing => "绘图",
            DriveDocument::Form => "表单",
        })
    }
    pub fn local_time(&self) -> Option<chrono::DateTime<chrono::Local>> {
        chrono::DateTime::from_timestamp(timestamp::seconds(self.modified), 0)
            .map(|t| t.with_timezone(&chrono::Local))
    }
    fn read(m: &Metadata) -> Result<Self> {
        let stamp = Self::local(m.is_dir(), m.len(), m.modified()?, file_id::metadata(m));
        #[cfg(unix)]
        if stamp.file_id.is_none() && (m.is_file() || m.is_dir()) {
            use std::os::unix::fs::MetadataExt;
            return Ok(stamp.with_preview_id(std::num::NonZeroU64::new(m.ino())));
        }
        Ok(stamp)
    }
    fn with_preview_id(mut self, id: FileId) -> Self {
        if id.is_some() {
            self.extra_mut().preview_id = id;
        }
        self
    }
    fn local(dir: bool, size: u64, modified: SystemTime, file_id: FileId) -> Self {
        Self {
            dir,
            size: if dir { 0 } else { size },
            modified,
            file_id,
            hash: None,
            extra: None,
            seconds_only: false,
            document: None,
            foreign_link: false,
            compared_content: false,
        }
    }
    fn matches_history(&self, old: &Self) -> bool {
        self.matches_history_with(old, Self::same_time)
    }
    fn matches_history_with(
        &self,
        old: &Self,
        same_time: impl FnOnce(&Self, &Self) -> bool,
    ) -> bool {
        if old.foreign_link
            && let Some(hash) = old.hash
        {
            return self
                .extra()
                .link
                .as_ref()
                .is_some_and(|link| link.history_digest() == hash);
        }
        // FreeFileSync v11 keeps file IDs, seconds and size but no MIME.
        // Only infer a missing document type for the same Drive object.
        // Never relax type checks during publication or on the other side.
        if self.document.is_some() {
            if self.file_id.is_none() || self.file_id != old.file_id {
                return false;
            }
            if old.document.is_none() && old.seconds_only && old.hash.is_none() {
                let mut typed = old.clone();
                typed.document = self.document;
                return self.same_with(&typed, same_time);
            }
        }
        self.same_with(old, same_time)
    }
    fn same_time(&self, other: &Self) -> bool {
        if self.seconds_only || other.seconds_only {
            timestamp::seconds(self.modified) == timestamp::seconds(other.modified)
        } else {
            self.modified == other.modified && self.extra().raw_mtime == other.extra().raw_mtime
        }
    }
    fn same(&self, other: &Self) -> bool {
        self.same_with(other, Self::same_time)
    }
    fn same_with(&self, other: &Self, same_time: impl FnOnce(&Self, &Self) -> bool) -> bool {
        if self.document != other.document {
            return false;
        }
        if self.foreign_link || other.foreign_link {
            if !(self.extra().link.is_some() || self.foreign_link)
                || !(other.extra().link.is_some() || other.foreign_link)
            {
                return false;
            }
        } else if self.extra().link.is_some() || other.extra().link.is_some() {
            return self.extra().link == other.extra().link;
        }
        if self.dir || other.dir {
            return self.dir == other.dir;
        }
        self.size == other.size
            && same_time(self, other)
            && (self.hash.is_none() || other.hash.is_none() || self.hash == other.hash)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Diff {
    OnlyLeft,
    OnlyRight,
    NewLeft,
    NewRight,
    Different,
    Type,
    Moved,
    Rename,
    Ambiguous,
    Equal,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Action {
    ToRight,
    ToLeft,
    DeleteLeft,
    DeleteRight,
    Skip,
    Conflict,
}
impl Action {
    pub fn label(self) -> &'static str {
        match self {
            Self::ToRight => "复制到右侧",
            Self::ToLeft => "复制到左侧",
            Self::DeleteLeft => "删除左侧",
            Self::DeleteRight => "删除右侧",
            Self::Skip => "跳过",
            Self::Conflict => "冲突",
        }
    }
    pub fn target(self) -> Option<usize> {
        match self {
            Self::ToRight | Self::DeleteRight => Some(1),
            Self::ToLeft | Self::DeleteLeft => Some(0),
            _ => None,
        }
    }
    pub fn deletes(self) -> bool {
        matches!(self, Self::DeleteLeft | Self::DeleteRight)
    }
}

// Most rows use the same spelling on both sides and in history.
#[derive(Default)]
struct RowNames {
    alternate: Option<(usize, PathBuf)>,
    previous: Option<Box<Path>>,
}
impl RowNames {
    fn right(path: PathBuf) -> Box<Self> {
        Box::new(Self {
            alternate: Some((1, path)),
            previous: None,
        })
    }
}

pub struct Row {
    pub browse_only: bool,
    route: follow::Route,
    pub pair: usize,
    pub rel: PathBuf,
    names: Option<Box<RowNames>>,
    pub sides: [Option<Stamp>; 2],
    pub diff: Diff,
    pub action: Action,
    pub suggested: Action,
    pub selected: bool,
    pub omitted: bool,
    pub included_by_user: bool,
    pub can_delete: bool,
}
impl Row {
    fn alternate(&self) -> Option<&(usize, PathBuf)> {
        self.names.as_ref()?.alternate.as_ref()
    }
    fn previous(&self) -> Option<&Path> {
        self.names.as_ref()?.previous.as_deref()
    }
    pub fn path(&self, side: usize) -> &Path {
        match self.alternate() {
            Some((s, path)) if *s == side => path,
            _ => &self.rel,
        }
    }
    pub fn locked(&self) -> bool {
        matches!(self.diff, Diff::Type | Diff::Ambiguous)
    }
    pub fn moves_only(&self) -> bool {
        matches!(self.diff, Diff::Moved | Diff::Rename)
    }
    pub fn label(&self, action: Action) -> &'static str {
        if self.browse_only && action == Action::Skip {
            return "单侧浏览";
        }
        if action.deletes() && self.follows_leaf(action.target().unwrap()) {
            return if action == Action::DeleteLeft {
                "仅删除左侧链接"
            } else {
                "仅删除右侧链接"
            };
        }
        match (self.diff, action) {
            (Diff::Moved, Action::ToRight) => "移动右侧文件",
            (Diff::Moved, Action::ToLeft) => "移动左侧文件",
            (Diff::Rename, Action::ToRight) => "更改右侧名称",
            (Diff::Rename, Action::ToLeft) => "更改左侧名称",
            (Diff::Ambiguous, Action::Conflict) => "名称冲突，请先处理重名项目",
            (_, Action::ToRight) if self.changes_name() => "复制并更改右侧名称",
            (_, Action::ToLeft) if self.changes_name() => "复制并更改左侧名称",
            _ => action.label(),
        }
    }
    pub fn path_label(&self) -> String {
        if self.diff == Diff::Moved || self.changes_name() {
            let Some(side) = self.action.target().or(self.suggested.target()) else {
                return format!("{} ↔ {}", self.path(0).display(), self.path(1).display());
            };
            format!(
                "{} → {}",
                self.path(side).display(),
                self.path(1 - side).display()
            )
        } else {
            self.rel.display().to_string()
        }
    }

    pub fn active(&self) -> bool {
        !self.omitted && self.selected && self.action.target().is_some()
    }
    pub fn is_dir(&self) -> bool {
        self.sides.iter().flatten().any(|s| s.dir)
    }
    fn protect_incomplete_scan(&mut self) {
        self.can_delete = false;
        if self.action.deletes() || self.moves_only() {
            self.suggested = Action::Skip;
            self.choose(Action::Skip);
        }
    }
    pub fn choose(&mut self, action: Action) {
        let valid = match action {
            Action::ToRight | Action::DeleteLeft => self.sides[0].is_some(),
            Action::ToLeft | Action::DeleteRight => self.sides[1].is_some(),
            Action::Skip | Action::Conflict => true,
        };
        if !valid
            || self.browse_only
            || (action.deletes() && !self.can_delete)
            || (self.locked() && action.target().is_some())
        {
            return;
        }
        self.selected = action.target().is_some();
        self.action = action;
    }
    pub fn directional(&self, dir: Direction) -> Action {
        use Action::*;
        match dir {
            Direction::Left if self.sides[1].is_some() => ToLeft,
            Direction::Right if self.sides[0].is_some() => ToRight,
            Direction::Left => DeleteLeft,
            Direction::Right => DeleteRight,
            Direction::Skip => Skip,
            Direction::Review => Conflict,
        }
    }
    fn content_hash(&self, state: &PairState, side: usize, p: &Progress) -> Result<Digest> {
        let stamp = self.sides[side].as_ref().unwrap();
        let size = stamp.size;
        if let Some(remote) = state.server(side) {
            if let Some(peer) = &remote.peer
                && stamp.extra().link.is_none()
            {
                return peer.hash_file(self.path(side), stamp, p);
            }
            return remote.download(self.path(side), &mut std::io::sink(), size, p);
        }
        let path = self.physical(state, side, false);
        transfer::fingerprint_sized(&path, size, p, self.policy(state).buffer)
            .with_context(|| path.display().to_string())
    }
    fn close_time(&self, job: &Job, l: &Stamp, r: &Stamp) -> bool {
        // FreeFileSync compares integer UTC seconds, even on volumes with
        // finer timestamps. Keep full precision for preflight and local jobs.
        let delta = if job.migration.is_some() || l.seconds_only || r.seconds_only {
            Duration::from_secs(
                timestamp::seconds(l.modified).abs_diff(timestamp::seconds(r.modified)),
            )
        } else {
            l.modified
                .duration_since(r.modified)
                .unwrap_or_else(|e| e.duration())
        };
        let tolerance = Duration::from_secs(job.tolerance.into());
        let local = &job.pairs[self.pair].local;
        let (shift, extra) = if local.shift_minutes.is_some() || !local.additional_shifts.is_empty()
        {
            (
                local.shift_minutes.unwrap_or(job.shift_minutes),
                &local.additional_shifts,
            )
        } else {
            (job.shift_minutes, &job.additional_shifts)
        };
        delta <= tolerance
            || std::iter::once(&shift)
                .chain(extra)
                .any(|&v| v > 0 && delta.abs_diff(Duration::from_secs(v as u64 * 60)) <= tolerance)
    }
    fn link_time(&self, job: &Job) -> bool {
        job.migration.is_some() && job.compare_for(self.pair) == Compare::Time
    }
    fn compatible(&self, job: &Job, [left, right]: &[Stamp; 2]) -> bool {
        if left.foreign_link || right.foreign_link {
            return left.foreign_link
                && right.foreign_link
                && ((left.compared_content && right.compared_content)
                    || (job.compare_for(self.pair) == Compare::Time
                        && self.close_time(job, left, right)));
        }
        if left.extra().link.is_some() || right.extra().link.is_some() {
            return left.extra().link.is_some()
                && right.extra().link.is_some()
                && (left.extra().link == right.extra().link
                    || (self.link_time(job) && self.close_time(job, left, right)));
        }
        if left.dir && right.dir {
            return true;
        }
        let verified = left.compared_content && right.compared_content
            || left.hash.is_some() && left.hash == right.hash;
        match job.compare_for(self.pair) {
            Compare::Size => true,
            Compare::Time => verified || self.close_time(job, left, right),
            Compare::Content => verified,
        }
    }
    fn classify(
        &mut self,
        job: &Job,
        before: Option<&[Stamp; 2]>,
        baseline: bool,
        latest: SystemTime,
    ) {
        use Action::*;
        use Diff::*;
        use Direction::{Left, Right};
        self.diff = match &self.sides {
            [Some(_), None] => OnlyLeft,
            [None, Some(_)] => OnlyRight,
            [Some(l), Some(r)]
                if l.dir != r.dir
                    || l.document != r.document
                    || l.extra().link.is_some() != r.extra().link.is_some() =>
            {
                Type
            }
            [Some(l), Some(r)] if l.extra().link.is_some() && !self.link_time(job) => {
                if l.extra().link == r.extra().link {
                    Equal
                } else {
                    Different
                }
            }
            [Some(l), Some(_)] if l.dir => Equal,
            [Some(l), Some(r)] => {
                let close = self.close_time(job, l, r);
                let equal = l.size == r.size
                    && match job.compare_for(self.pair) {
                        Compare::Time => {
                            close
                                || (l.hash.is_some()
                                    && l.hash == r.hash
                                    && timestamp::seconds(l.modified)
                                        == timestamp::seconds(r.modified))
                        }
                        Compare::Size => true,
                        Compare::Content => l.hash.is_some() && l.hash == r.hash,
                    };
                if equal {
                    Equal
                } else if close
                    || job.compare_for(self.pair) != Compare::Time
                    || [l.modified, r.modified]
                        .iter()
                        .any(|t| *t < SystemTime::UNIX_EPOCH || *t > latest)
                {
                    Different
                } else if l.modified > r.modified {
                    NewLeft
                } else {
                    NewRight
                }
            }
            _ => unreachable!(),
        };
        if self.diff == Equal && self.changes_name() {
            self.diff = Rename;
        }
        let action = match (self.diff, job.mode_for(self.pair)) {
            (Equal, _) => Skip,
            (Type, _) => Conflict,
            (_, Mode::Mirror) => self.directional(Right),
            (_, Mode::Reverse) => self.directional(Left),
            (d, Mode::Custom) => {
                let index = if d == Rename { Different } else { d };
                self.directional(
                    job.pairs[self.pair].local.custom.unwrap_or(job.custom)[index as usize],
                )
            }
            // A weaker previous comparison cannot authorize changing or
            // deleting the only surviving copy under a stricter policy.
            _ if before.is_some_and(|old| !self.compatible(job, old)) => Conflict,
            (diff, _) => {
                let rules = job.changes_for(self.pair).unwrap().0;
                if !baseline {
                    let dir = match diff {
                        OnlyLeft => Some(rules[0][0]),
                        OnlyRight => Some(rules[1][0]),
                        NewLeft => Some(rules[0][1]),
                        NewRight => Some(rules[1][1]),
                        _ if rules[0][1] == rules[1][1] => Some(rules[0][1]),
                        _ => None,
                    };
                    dir.map_or(Conflict, |d| self.directional(d))
                } else {
                    let change = |i: usize| match (&self.sides[i], before) {
                        (None, None) => None,
                        (None, Some(_)) => Some(rules[i][2]),
                        (Some(_), None) => Some(rules[i][0]),
                        (Some(now), Some(old))
                            if !now.matches_history_with(&old[i], |a, b| {
                                if a.document.is_some()
                                    || b.document.is_some()
                                    || (job.compare_for(self.pair) == Compare::Content
                                        && (a.hash.is_none() || b.hash.is_none()))
                                {
                                    a.same_time(b)
                                } else {
                                    self.close_time(job, a, b)
                                }
                            }) || (now.extra().link.is_some()
                                && self.link_time(job)
                                && !self.close_time(job, now, &old[i]))
                                || !names::same_leaf(self.path(i), self.old_name()) =>
                        {
                            Some(rules[i][1])
                        }
                        _ => None,
                    };
                    match (change(0), change(1)) {
                        (Some(a), Some(b)) if a != b => Conflict,
                        (Some(dir), _) | (_, Some(dir)) => self.directional(dir),
                        _ => Conflict,
                    }
                }
            }
        };
        self.suggested = action;
        self.choose(action);
    }
}

// Verification needs the revision only. Preserve the length check even
// when the file grows after the caller inspected it.
fn digest_file(path: &Path, expected: u64, p: &Progress) -> Result<Digest> {
    let mut file = read_nofollow(path)?;
    let mut hash = twox_hash::XxHash3_128::new();
    let mut buffer = vec![0u8; expected.min(256 * 1024) as usize];
    let mut remaining = expected;
    while remaining != 0 {
        p.check()?;
        let n = remaining.min(buffer.len() as u64) as usize;
        file.read_exact(&mut buffer[..n])?;
        hash.write(&buffer[..n]);
        remaining -= n as u64;
    }
    ensure!(file.read(&mut [0])? == 0, "读取期间历史文件长度改变");
    Ok(hash.finish_128().to_le_bytes())
}

type History = HashMap<PathBuf, [Stamp; 2]>;
pub(crate) struct PairState {
    archive_workers: Option<usize>,
    anchors: [roots::Anchor; 2],
    pub(crate) roots: [PathBuf; 2],
    pub(crate) empty_side: Option<usize>,
    history: History,
    deferred: History,
    failed_updates: std::collections::BTreeSet<String>,
    file: PathBuf,
    tracked: bool,
    reversed_history: bool,
    plain_history: bool,
    revision: Option<Digest>,
    foreign: Option<ffs_history::Source>,
    policy: Policy,
}
impl PairState {
    fn imported_history(&self) -> bool {
        self.foreign.as_ref().is_some_and(|db| db.imported)
    }
}
pub struct Excluded {
    scan_error: bool,
    descended: bool,
    pub pair: usize,
    pub path: PathBuf,
    pub reason: std::sync::Arc<str>,
    pub can_include: bool,
}
impl Excluded {
    pub fn display_path(&self) -> &Path {
        if self.path.as_os_str().is_empty() {
            Path::new(".")
        } else {
            &self.path
        }
    }
}
// A file-only filter still traverses these folders. A successful write
// below a previously missing folder establishes its two-way baseline.
struct SkippedDir {
    pair: usize,
    path: PathBuf,
    missing: Option<usize>,
}

pub struct Plan {
    vaults: versions::Vaults,
    external_targets: std::sync::Arc<follow::Targets>,
    // The user-selected target can be below the directory we lock.
    copy_destination: Option<Box<roots::Anchor>>,
    limited: bool,
    pub job: Job,
    pub rows: Vec<Row>,
    pub excluded: Vec<Excluded>,
    skipped_dirs: Vec<SkippedDir>,
    pub(crate) pairs: Vec<PairState>,
    pub(crate) at: crate::paths::Instant,
    data: PathBuf,
}
/// Approximate the fixed work of opening, checking and publishing each entry
/// in byte units for lane balancing and time estimates. Never count it as I/O.
pub(crate) const ITEM_COST_BYTES: u64 = 48 * 1024;

#[derive(Default, Clone, Copy)]
pub struct Totals {
    pub count: usize,
    pub bytes: u64,
    pub remove: usize,
    pub moved: usize,
    pub replace: usize,
    pub right: usize,
    pub left: usize,
    pub conflicts: usize,
    pub omitted: usize,
}
impl Totals {
    pub fn calculate(rows: &[Row]) -> Self {
        let mut sum = Totals::default();
        for r in rows {
            if r.omitted {
                sum.omitted += 1;
                continue;
            }
            if r.action == Action::Conflict {
                sum.conflicts += 1
            }
            if !r.active() {
                continue;
            }
            sum.count += 1;
            if r.action.deletes() {
                sum.remove += 1;
                continue;
            }
            let target = r.action.target().unwrap();
            if target == 0 {
                sum.left += 1
            } else {
                sum.right += 1
            }
            if r.moves_only() {
                sum.moved += 1;
                continue;
            }
            if r.sides[target].is_some() && !r.is_dir() {
                sum.replace += 1
            }
            sum.bytes = sum
                .bytes
                .saturating_add(r.sides[1 - target].as_ref().unwrap().size);
        }
        sum
    }
}

#[derive(Default)]
pub(crate) struct PlanWarnings {
    pub differences: Vec<String>,
    pub recycle: Vec<String>,
}
impl PlanWarnings {
    pub fn count(&self) -> usize {
        self.differences.len() + self.recycle.len()
    }
}

impl Plan {
    // Use only capabilities known at preview time. Never interpret a permission,
    // transport or runtime trash failure as authorization to unlink the file.
    pub(crate) fn target_protection(&self, pair: usize, side: usize) -> &crate::model::Protection {
        use crate::model::{Deletion, Protection};
        static PERMANENT: std::sync::LazyLock<Protection> =
            std::sync::LazyLock::new(|| Protection {
                deletion: Deletion::Permanent,
                ..Default::default()
            });
        let rule = self.job.protection_for(pair);
        if rule.deletion != Deletion::Recycle {
            return rule;
        }
        let state = &self.pairs[pair];
        let supported = match state.server(side) {
            Some(server) => server.can_recycle(),
            None => !(cfg!(windows) && state.policy.network_volume[side]),
        };
        if supported { rule } else { &PERMANENT }
    }

    pub(crate) fn protection_summary(&self, pair: usize) -> String {
        use crate::i18n::tr;
        let [left, right] =
            [0, 1].map(|side| tr(self.target_protection(pair, side).deletion.label()));
        if left == right {
            return left.into();
        }
        format!("{} · {left} / {} · {right}", tr("左"), tr("右"))
    }

    // FreeFileSync base/synchronization.cpp::significantDifferenceDetected.
    // Work with logical operations per pair, including inactive comparison
    // rows in the denominator. A detected move folds two rows into one here.
    pub(crate) fn warnings(&self) -> PlanWarnings {
        #[derive(Default)]
        struct Counts {
            rows: usize,
            created: [usize; 2],
            deleted: usize,
            updated_or_conflicted: bool,
            discarded: [usize; 2],
        }
        let mut counts: Vec<_> = self.pairs.iter().map(|_| Counts::default()).collect();
        for row in &self.rows {
            let c = &mut counts[row.pair];
            c.rows += 1 + usize::from(row.diff == Diff::Moved);
            if row.omitted {
                continue;
            }
            if row.action == Action::Conflict {
                c.updated_or_conflicted = true;
            }
            if !row.active() {
                continue;
            }
            let side = row.action.target().unwrap();
            if row.sides[side].is_some() && !row.moves_only() && !row.is_dir() {
                c.discarded[side] += 1;
            }
            if row.action.deletes() {
                c.deleted += 1;
            } else if row.moves_only() || row.sides[side].is_some() {
                c.updated_or_conflicted = true;
            } else {
                c.created[side] += 1;
            }
        }
        let mut warnings = PlanWarnings::default();
        for (i, c) in counts.into_iter().enumerate() {
            if self.job.protection_for(i).deletion == crate::model::Deletion::Recycle {
                for (side, count) in c.discarded.into_iter().enumerate() {
                    if count != 0
                        && self.target_protection(i, side).deletion
                            == crate::model::Deletion::Permanent
                    {
                        let direction = crate::i18n::tr(["左", "右"][side]);
                        warnings.recycle.push(crate::i18n::tf(
                            "第 {0} 组{1}侧不支持回收站，将永久删除 {2} 个被覆盖或删除的文件。",
                            &[&(i + 1), &direction, &count],
                        ));
                    }
                }
            }
            let created = c.created.iter().sum::<usize>();
            let changed = created + c.deleted;
            let initial = c.created.contains(&0) && c.deleted == 0 && !c.updated_or_conflicted;
            if initial || changed < 10 || changed <= c.rows / 2 {
                continue;
            }
            let [left, right] = &self.pairs[i].roots;
            warnings.differences.push(crate::i18n::tf(
                "第 {0} 组差异过大，共 {1} 项，新增 {2} 项，删除 {3} 项。请核对目录  {4} ↔ {5}",
                &[
                    &(i + 1),
                    &c.rows,
                    &created,
                    &c.deleted,
                    &left.display(),
                    &right.display(),
                ],
            ));
        }
        warnings
    }

    pub fn stop_for_difference(&self) -> bool {
        self.job.stop_on_difference && !self.warnings().differences.is_empty()
    }

    /// Discard the old rows, histories and connections before allocating
    /// their replacements. A manual operation invalidates the whole preview.
    pub(crate) fn recompare(self, progress: &Progress) -> Result<Self> {
        fn inputs(plan: Plan) -> (Job, PathBuf) {
            (plan.job, plan.data)
        }
        let (job, data) = inputs(self);
        progress.start_recheck();
        compare(job, &data, progress)
    }

    pub fn data_dir(&self) -> &Path {
        &self.data
    }
    #[cfg(test)]
    pub fn protect_restored(&mut self, path: &Path) {
        self.protect_recovery(&[path.to_owned()]);
    }
    pub fn protect_recovery(&mut self, paths: &[PathBuf]) {
        let protected: std::collections::HashSet<_> =
            paths.iter().flat_map(|path| path.ancestors()).collect();
        for row in &mut self.rows {
            if let Some(t) = row.action.target()
                && protected.contains(self.pairs[row.pair].roots[t].join(row.path(t)).as_path())
            {
                row.selected = false;
            }
        }
    }
    pub fn imported_history(&self, index: usize) -> bool {
        self.pairs[index].imported_history()
    }
    pub fn policy(&self, index: usize) -> Policy {
        self.pairs[index].policy
    }
}

fn special(meta: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return true;
        }
    }
    !(meta.is_dir() || meta.is_file())
}

// Let small directories use folder-level parallelism. For a wide directory
// keep readdir sequential and share only independent, no-follow stat calls
// across the existing bounded pool. Commit results in enumeration order.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn batch_metadata(
    mut entries: fs::ReadDir,
    progress: &Progress,
    network: bool,
    mut visit: impl FnMut(std::ffi::OsString, std::io::Result<Metadata>) -> Result<()>,
) -> Result<()> {
    // A single stat on an SMB mount can take a full RTT. Dispatch the
    // first page immediately there, including ordinary source folders.
    for entry in entries.by_ref().take(if network { 0 } else { 512 }) {
        progress.check()?;
        let entry = entry?;
        visit(entry.file_name(), entry.metadata())?;
    }
    const BATCH: usize = 2048;
    let mut batch = Vec::new();
    let mut results = Vec::new();
    loop {
        progress.check()?;
        for entry in entries.by_ref().take(if network { 256 } else { BATCH }) {
            progress.check()?;
            batch.push(entry?);
        }
        if batch.is_empty() {
            return Ok(());
        }
        batch
            .par_iter()
            .with_min_len(if network { 1 } else { 128 })
            .map(|entry| progress.check().map(|()| entry.metadata()))
            .collect_into_vec(&mut results);
        for (entry, metadata) in batch.drain(..).zip(results.drain(..)) {
            progress.check()?;
            visit(entry.file_name(), metadata?)?;
        }
    }
}

struct Scanner<'a> {
    cache: follow::ScanCache,
    job: &'a Job,
    state: &'a PairState,
    pairs: &'a [PairState],
    pair: usize,
    rules: &'a Rules,
    progress: &'a Progress,
    latest: SystemTime,
    index: names::Index<'a>,
    data: &'a Path,
    excluded: &'a std::sync::Mutex<Vec<Excluded>>,
    skipped_dirs: std::sync::Mutex<Vec<SkippedDir>>,
    subset: Option<&'a selection::Subset>,
}
#[derive(Default)]
struct Folder {
    tag_only: bool,
    left: PathBuf,
    right: Option<PathBuf>,
    exists: [bool; 2],
    layer: Layer,
    route: follow::Route,
}

#[derive(Default)]
struct FolderScan {
    rows: Vec<Row>,
    children: Vec<Folder>,
    pruned: Option<PathBuf>,
}
impl FolderScan {
    fn prune(path: PathBuf) -> Self {
        Self {
            pruned: Some(path),
            ..Default::default()
        }
    }
}

type SideHashEntry = Result<(Digest, Option<[u8; 32]>)>;
type SideHashMap = HashMap<usize, SideHashEntry>;

impl Scanner<'_> {
    // Bound stack use independently of the folder depth while letting workers
    // steal child folders immediately without a per-depth barrier.
    fn walk(&self) -> Result<Vec<Row>> {
        let rows_chunks: std::sync::Mutex<Vec<Vec<Row>>> = std::sync::Mutex::new(Vec::new());
        let pruned_set: std::sync::Mutex<std::collections::HashSet<PathBuf>> =
            std::sync::Mutex::new(std::collections::HashSet::new());
        let first_error: std::sync::Mutex<Option<anyhow::Error>> = std::sync::Mutex::new(None);
        let failed = AtomicBool::new(false);

        fn spawn_folder<'scope, 'a>(
            scope: &rayon::Scope<'scope>,
            scanner: &'scope Scanner<'a>,
            folder: Folder,
            rows_chunks: &'scope std::sync::Mutex<Vec<Vec<Row>>>,
            pruned_set: &'scope std::sync::Mutex<std::collections::HashSet<PathBuf>>,
            first_error: &'scope std::sync::Mutex<Option<anyhow::Error>>,
            failed: &'scope AtomicBool,
        ) {
            if failed.load(Relaxed) {
                return;
            }
            let scan = match scanner.scan_folder(folder) {
                Ok(scan) => scan,
                Err(err) => {
                    failed.store(true, Relaxed);
                    let mut slot = first_error.lock_ok();
                    if slot.is_none() {
                        *slot = Some(err);
                    }
                    return;
                }
            };
            if let Some(path) = scan.pruned {
                pruned_set.lock_ok().insert(path);
                return;
            }
            if !scan.rows.is_empty() {
                rows_chunks.lock_ok().push(scan.rows);
            }
            if failed.load(Relaxed) {
                return;
            }
            for child in scan.children {
                scope.spawn(move |s| {
                    spawn_folder(
                        s,
                        scanner,
                        child,
                        rows_chunks,
                        pruned_set,
                        first_error,
                        failed,
                    );
                });
            }
        }

        // Warm the local OS dentry/inode cache concurrently while a remote Peer ScanTree runs
        // over the network, respecting exclude rules & CACHEDIR.TAG and exiting immediately as
        // soon as `done` or cancellation/lock-loss flips so it never adds latency.
        fn warm_local_dentry_cache(
            root: &Path,
            data_dir: &Path,
            rules: &filter::Rules,
            side: usize,
            done: &std::sync::atomic::AtomicBool,
            progress: &Progress,
        ) {
            struct WarmCtx<'s> {
                data_dir: &'s Path,
                data_canon: PathBuf,
                rules: &'s filter::Rules,
                side: usize,
                dir_tick: AtomicU64,
                done: &'s std::sync::atomic::AtomicBool,
                progress: &'s Progress,
            }
            let ctx = WarmCtx {
                data_dir,
                data_canon: fs::canonicalize(data_dir).unwrap_or_else(|_| data_dir.to_path_buf()),
                rules,
                side,
                dir_tick: AtomicU64::new(0),
                done,
                progress,
            };
            fn walk<'s>(
                scope: &rayon::Scope<'s>,
                dir: PathBuf,
                rel: PathBuf,
                ctx: &'s WarmCtx<'s>,
            ) {
                if ctx.done.load(std::sync::atomic::Ordering::Acquire) || ctx.progress.stopping() {
                    return;
                }
                if ctx.rules.check_tags && filter::has_valid_cache_tag(&dir) {
                    return;
                }
                let tick = ctx.dir_tick.fetch_add(1, Relaxed);
                if tick.is_multiple_of(16) && !rel.as_os_str().is_empty() {
                    ctx.progress
                        .set_scan_current(ctx.side, rel.to_string_lossy().into_owned());
                }
                let Ok(rd) = fs::read_dir(&dir) else {
                    return;
                };
                let mut seen = 0u64;
                for entry in rd.flatten() {
                    if ctx.done.load(std::sync::atomic::Ordering::Acquire)
                        || ctx.progress.stopping()
                    {
                        break;
                    }
                    let name = entry.file_name();
                    if name.eq_ignore_ascii_case(".shadowfilesync") {
                        continue;
                    }
                    let Ok(meta) = entry.metadata() else {
                        continue;
                    };
                    if meta.file_type().is_symlink() || special(&meta) {
                        continue;
                    }
                    seen += 1;
                    if meta.is_dir() {
                        let sub = entry.path();
                        if sub == ctx.data_dir || sub == ctx.data_canon {
                            continue;
                        }
                        let sub_rel = if rel.as_os_str().is_empty() {
                            PathBuf::from(&name)
                        } else {
                            rel.join(&name)
                        };
                        if ctx.rules.excludes_dir(&sub_rel) {
                            continue;
                        }
                        scope.spawn(move |s| walk(s, sub, sub_rel, ctx));
                    }
                }
                if seen > 0 {
                    ctx.progress.add_warm_scanned(ctx.side, seen);
                }
            }
            rayon::scope(|s| walk(s, root.to_path_buf(), PathBuf::new(), &ctx));
        }

        let side_meta = |side: usize| -> ScanSideMeta {
            if let Some(peer) = self.state.server(side).and_then(|s| s.peer.as_ref())
                && let Ok(sess) = peer.session()
            {
                return ScanSideMeta {
                    label: sess.device_name.clone(),
                    peer_device: Some((sess.os, sess.form)),
                };
            }
            ScanSideMeta::default()
        };
        self.progress.set_scan_sides(side_meta(0), side_meta(1));

        let root = Folder {
            exists: [self.state.exists(0), self.state.exists(1)],
            ..Default::default()
        };
        // Pre-fetch entire Peer directory tree in ONE streaming compressed ScanTree RPC
        // so every `list_for_scan()` during `rayon::scope` is a zero-RTT RAM lookup.
        struct PeerScanGuard<'g>(&'g PairState);
        impl Drop for PeerScanGuard<'_> {
            fn drop(&mut self) {
                for side in 0..2 {
                    if let Some(peer) = self.0.server(side).and_then(|s| s.peer.as_ref()) {
                        peer.clear_scan_cache();
                    }
                }
            }
        }
        let _peer_guard = PeerScanGuard(self.state);
        let peer0 = self
            .state
            .exists(0)
            .then(|| self.state.server(0).and_then(|s| s.peer.as_ref()))
            .flatten();
        let peer1 = self
            .state
            .exists(1)
            .then(|| self.state.server(1).and_then(|s| s.peer.as_ref()))
            .flatten();
        let link_mode = self.job.links_for(self.pair);
        match (peer0, peer1) {
            (Some(p0), Some(p1)) => {
                // Peer <-> Peer: run both remote ScanTrees concurrently!
                let (r0, r1) = rayon::join(
                    || p0.prefetch_scan_tree(&self.job.filters, link_mode, 0, self.progress),
                    || p1.prefetch_scan_tree(&self.job.filters, link_mode, 1, self.progress),
                );
                r0?;
                r1?;
            }
            (Some(peer), None) | (None, Some(peer)) => {
                let peer_side = usize::from(peer0.is_none());
                let local_side = 1 - peer_side;
                let local_root = self
                    .state
                    .exists(local_side)
                    .then_some(self.state.roots[local_side].as_path());
                if let Some(lroot) = local_root
                    && self.subset.is_none()
                    && self.state.server(local_side).is_none()
                    && !self.state.policy.network_volume[local_side]
                    && matches!(
                        [self.state.policy.left, self.state.policy.right][local_side],
                        crate::storage::Medium::Ssd
                            | crate::storage::Medium::Nvme
                            | crate::storage::Medium::Ram
                    )
                {
                    // Local <-> Peer: warm OS dentry/inode cache on the local side concurrently
                    // with the remote ScanTree, stopping immediately as soon as remote finishes!
                    let done = std::sync::atomic::AtomicBool::new(false);
                    let (remote_res, ()) = rayon::join(
                        || {
                            let r = peer.prefetch_scan_tree(
                                &self.job.filters,
                                link_mode,
                                peer_side,
                                self.progress,
                            );
                            done.store(true, std::sync::atomic::Ordering::Release);
                            r
                        },
                        || {
                            warm_local_dentry_cache(
                                lroot,
                                self.data,
                                self.rules,
                                local_side,
                                &done,
                                self.progress,
                            )
                        },
                    );
                    remote_res?;
                } else {
                    peer.prefetch_scan_tree(
                        &self.job.filters,
                        link_mode,
                        peer_side,
                        self.progress,
                    )?;
                }
            }
            (None, None) => {}
        }
        rayon::scope(|s| {
            spawn_folder(
                s,
                self,
                root,
                &rows_chunks,
                &pruned_set,
                &first_error,
                &failed,
            );
        });
        if let Some(err) = first_error.into_inner().unwrap_or_else(|e| e.into_inner()) {
            return Err(err);
        }
        let mut chunks = rows_chunks
            .into_inner()
            .unwrap_or_else(|e| e.into_inner())
            .into_iter();
        // Reuse the first non-empty folder, including a large root listing.
        let mut rows = chunks.next().unwrap_or_default();
        rows.reserve_exact(chunks.as_slice().iter().map(Vec::len).sum());
        for mut chunk in chunks {
            rows.append(&mut chunk);
        }
        if self.peer_content_mode() {
            // Batch only the files that need hashes. Sparse timestamp
            // mismatches in a large tree should share the same request.
            let wide = (0..2).any(|side| {
                self.state
                    .server(side)
                    .and_then(|r| r.peer.as_ref())
                    .is_some_and(|peer| peer.session().is_ok_and(|s| s.long_link()))
            });
            let limit = if wide { 16_384 } else { 4096 };
            let mut candidates = Vec::new();
            let mut bytes = 0;
            for idx in 0..rows.len() {
                let row = &rows[idx];
                if self.needs_peer_hash(row) {
                    bytes += row.path(0).as_os_str().len() + row.path(1).as_os_str().len();
                    candidates.push(idx);
                    // Bound escaped JSON path bytes, even for deep trees.
                    if candidates.len() == limit || bytes >= 2 * 1024 * 1024 {
                        self.batch_hash_peer_content(&mut rows, &candidates)?;
                        candidates.clear();
                        bytes = 0;
                    }
                }
            }
            if !candidates.is_empty() {
                self.batch_hash_peer_content(&mut rows, &candidates)?;
            }
        }
        let pruned = pruned_set.into_inner().unwrap_or_else(|e| e.into_inner());
        // The parent already emitted a row for each tagged directory.
        // A rename would move excluded descendants too, and deleting their
        // parent would leave a permanent, unfulfillable mirror operation.
        if !pruned.is_empty()
            || rows
                .iter()
                .any(|row| row.is_dir() && (row.diff == Diff::Rename || row.action.deletes()))
        {
            let excluded = self.excluded.lock_ok();
            let parents: std::collections::HashSet<_> = excluded
                .iter()
                .flat_map(|e| e.path.ancestors().skip(1))
                .map(names::key)
                .collect();
            rows.retain(|row| {
                if !row.is_dir() {
                    return true;
                }
                let changes_parent = row.diff == Diff::Rename || row.action.deletes();
                !(pruned.contains(&row.rel)
                    || changes_parent && parents.contains(&names::key(&row.rel)))
            });
        }
        Ok(rows)
    }

    fn local_stamp(&self, path: &Path, m: &Metadata, mode: LinkMode) -> Result<Option<Stamp>> {
        if path == self.data
            || (special(m) && !(mode != LinkMode::Exclude && links::supported(path, m)?))
        {
            return Ok(None);
        }
        Stamp::read_entry(path, m).map(Some)
    }

    fn scan_folder(&self, folder: Folder) -> Result<FolderScan> {
        let rel = [
            folder.left.as_path(),
            folder.right.as_deref().unwrap_or(&folder.left),
        ];
        let route = folder.route;
        let exists = folder.exists;
        let tag_only = folder.tag_only;
        self.progress.check()?;
        let mode = self.job.links_for(self.pair);
        let dirs: [PathBuf; 2] =
            std::array::from_fn(|i| route.path(&self.state.roots[i], i, rel[i]));
        let list_side = |i: usize,
                         on_item: &mut dyn FnMut(std::ffi::OsString, Option<Stamp>),
                         on_bad: &mut dyn FnMut(std::ffi::OsString, anyhow::Error)|
         -> Result<()> {
            let path = &dirs[i];
            if let Some(remote) = self.state.server(i) {
                if let Some(peer) = &remote.peer {
                    for item in peer.list_scan_items_cached_or_rpc(rel[i], self.progress)? {
                        match item {
                            remote::peer::PeerScanItem::Entry(name, stamp) => {
                                if !tag_only || name == filter::CACHE_TAG {
                                    on_item(name.into(), stamp);
                                }
                            }
                            remote::peer::PeerScanItem::Error(name, reason) => {
                                if !tag_only || name == filter::CACHE_TAG {
                                    on_bad(name.into(), std::io::Error::other(reason).into());
                                }
                            }
                        }
                    }
                    return Ok(());
                }
                for (name, stamp) in remote.list_for_scan(rel[i], self.progress)? {
                    if !tag_only || name == filter::CACHE_TAG {
                        on_item(name.into(), stamp);
                    }
                }
                return Ok(());
            }
            let data_name = (self.data.parent() == Some(path.as_path()))
                .then(|| self.data.file_name())
                .flatten();
            #[cfg(windows)]
            // A mirror or a manual deletion also needs preview identities,
            // even when this job does not track moves.
            let listing = if tag_only {
                None
            } else {
                let local = !route.redirected(i)
                    && !self.state.policy.network_volume[i]
                    && *self.cache.local_drive[i]
                        .get_or_init(|| file_id::local_drive(&self.state.roots[i]));
                let listing = file_id::directory(path, self.progress, local);
                self.progress.check()?;
                if let Some(file_id::Directory {
                    entries,
                    plain: true,
                }) = listing
                {
                    for (name, item) in entries {
                        self.progress.check()?;
                        let stamp =
                            (data_name != Some(name.as_os_str())).then(|| item.stamp(path, &name));
                        on_item(name, stamp);
                    }
                    return Ok(());
                }
                listing
            };
            #[cfg(target_os = "macos")]
            if !tag_only && !self.state.policy.network_volume[i] {
                let batch = macos_scan::directory(path, self.progress);
                self.progress.check()?;
                if let Some(entries) = batch {
                    for (name, stamp) in entries {
                        self.progress.check()?;
                        let visible = data_name != Some(name.as_os_str());
                        on_item(name, visible.then_some(stamp));
                    }
                    return Ok(());
                }
            }
            #[cfg(any(windows, target_os = "macos"))]
            let mut listed = std::collections::HashSet::new();
            let mut visit =
                |name: std::ffi::OsString, metadata: std::io::Result<Metadata>| -> Result<()> {
                    #[cfg(any(windows, target_os = "macos"))]
                    ensure!(
                        !name.is_empty() && listed.insert(name.clone()),
                        "目录返回空名称或重复项目，无法确认目录清单：{}",
                        path.display()
                    );
                    let stamp = metadata.map_err(anyhow::Error::from).and_then(|m| {
                        if data_name.is_some_and(|d| d == name.as_os_str()) {
                            return Ok(None);
                        }
                        if !special(&m) {
                            Stamp::read(&m).map(Some)
                        } else if mode != LinkMode::Exclude {
                            let full = path.join(&name);
                            if links::supported(&full, &m)? {
                                Stamp::read_entry(&full, &m).map(Some)
                            } else {
                                Ok(None)
                            }
                        } else {
                            Ok(None)
                        }
                    });
                    match stamp {
                        Ok(stamp) => {
                            #[cfg(windows)]
                            let stamp = stamp.map(|mut s| {
                                if s.dir {
                                    let id = listing
                                        .as_ref()
                                        .and_then(|v| v.entries.get(&name)?.id)
                                        .or_else(|| file_id::dir_at(&path.join(&name)));
                                    s = s.with_preview_id(id);
                                } else if s.extra().link.is_none() {
                                    // A share may support ID queries on handles but
                                    // return no ID for some or all directory entries.
                                    s.file_id = listing
                                        .as_ref()
                                        .and_then(|v| v.entries.get(&name)?.id)
                                        .or_else(|| file_id::exact_at(&path.join(&name)));
                                }
                                s
                            });
                            on_item(name, stamp);
                        }
                        Err(e) if decisions::io_failure(&e) => on_bad(name, e),
                        Err(e) => {
                            return Err(e).with_context(|| path.join(&name).display().to_string());
                        }
                    }
                    Ok(())
                };
            let entries =
                fs::read_dir(path).with_context(|| format!("无法读取 {}", path.display()))?;
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            if !tag_only && self.state.policy.workers > 1 {
                use crate::storage::Medium;
                let policy = self.state.policy;
                let network = policy.network_volume[i];
                let fast_local = cfg!(target_os = "linux")
                    && matches!(
                        [policy.left, policy.right][i],
                        Medium::Ssd | Medium::Nvme | Medium::Ram
                    );
                if network || fast_local {
                    return batch_metadata(entries, self.progress, network, visit);
                }
            }
            for entry in entries {
                self.progress.check()?;
                let entry = entry?;
                let name = entry.file_name();
                if !tag_only || name == filter::CACHE_TAG {
                    visit(name, entry.metadata())?;
                }
            }
            Ok(())
        };
        let parallel_sides = exists == [true, true]
            && (self.state.policy.parallel_reads(1024 * 1024)
                || (self.state.policy.workers > 1
                    && (self.state.remote() || self.state.policy.network_volume.contains(&true))));
        let Some((mut entries, unreadable)) = self.read_step(rel[0], "读取目录", || {
            let mut unreadable = Vec::new();
            let mut entries = names::Entries::default();
            if parallel_sides {
                // Build the left index while the right listing is in flight.
                // Both stay local to this attempt until both reads succeed.
                let (left, right) = rayon::join(
                    || {
                        list_side(
                            0,
                            &mut |name, stamp| entries.add(name, 0, stamp),
                            &mut |name, err| unreadable.push((0, name, err)),
                        )
                    },
                    || -> Result<_> {
                        let mut items = Vec::new();
                        let mut bad = Vec::new();
                        list_side(
                            1,
                            &mut |name, stamp| items.push((name, stamp)),
                            &mut |name, err| bad.push((1, name, err)),
                        )?;
                        Ok((items, bad))
                    },
                );
                left?;
                let (r_items, r_bad) = right?;
                for (name, stamp) in r_items {
                    entries.add(name, 1, stamp);
                }
                unreadable.extend(r_bad);
            } else {
                for (i, &present) in exists.iter().enumerate() {
                    if !present {
                        continue;
                    }
                    list_side(
                        i,
                        &mut |name, stamp| entries.add(name, i, stamp),
                        &mut |name, err| unreadable.push((i, name, err)),
                    )?;
                }
            }
            Ok((entries, unreadable))
        })?
        else {
            return Ok(FolderScan::default());
        };
        // Like afs/native.cpp, distinguish a failed item lookup from an
        // incomplete directory listing. Never retry using cached DirEntry
        // metadata or a Windows file ID from the previous enumeration.
        for (i, name, error) in unreadable {
            let sub = rel[0].join(&name);
            let side_sub = rel[i].join(&name);
            let path = dirs[i].join(&name);
            let mut first = Some(error);
            let marker = self.rules.check_tags && name == filter::CACHE_TAG;
            let (item, action) = if marker {
                (rel[0], "读取 CACHEDIR.TAG 属性")
            } else {
                (sub.as_path(), "读取项目属性")
            };
            let stamp = self.read_step(item, action, || {
                if let Some(e) = first.take() {
                    return Err(e).with_context(|| path.display().to_string());
                }
                if let Some(remote) = self.state.server(i) {
                    match remote.stat(&side_sub)? {
                        Some(st) if mode == LinkMode::Exclude && st.extra().link.is_some() => {
                            Ok(None)
                        }
                        Some(st) => Ok(Some(st)),
                        None => Err(std::io::Error::from(std::io::ErrorKind::NotFound).into()),
                    }
                } else {
                    self.local_stamp(&path, &fs::symlink_metadata(&path)?, mode)
                }
            })?;
            match stamp {
                Some(s) => entries.add(name, i, s),
                None if marker => return Ok(FolderScan::prune(folder.left)),
                None => entries.unreadable(name),
            }
        }
        if self.rules.check_tags && self.skip_cache_dir(&dirs, rel, &entries)? {
            return Ok(FolderScan::prune(folder.left));
        }
        if folder.tag_only {
            return Ok(FolderScan::default());
        }
        let layer = self.rules.layer(
            folder.layer,
            &dirs,
            rel,
            &entries,
            self.state,
            self.progress,
        )?;
        let capacity = self
            .subset
            .map_or(entries.len(), |s| entries.len().min(s.files.len()));
        let mut rows = Vec::with_capacity(capacity);
        let mut children = Vec::new();
        let mut skipped = Vec::new();
        // Share recurring labels within a folder. Never keep a process-wide
        // cache of user-provided ignore patterns or per-file errors.
        let mut reasons = std::collections::HashSet::<std::sync::Arc<str>>::new();
        let mut share_reason = |text: &str| {
            if let Some(reason) = reasons.get(text) {
                return reason.clone();
            }
            let reason = std::sync::Arc::<str>::from(text);
            if reasons.len() < 64 {
                reasons.insert(reason.clone());
            }
            reason
        };
        let mut local_scanned = 0u64;
        let mut side_counts = [0u64; 2];
        let peer_prefetched = [
            self.state.server(0).and_then(|s| s.peer.as_ref()).is_some(),
            self.state.server(1).and_then(|s| s.peer.as_ref()).is_some(),
        ];
        let different_parents = rel[0] != rel[1];
        'items: for item in entries.items() {
            self.progress.check()?;
            let right = (different_parents || item.right.is_some())
                .then(|| rel[1].join(item.right.as_ref().unwrap_or(&item.name)));
            let sub = if rel[0].as_os_str().is_empty() {
                PathBuf::from(item.name)
            } else {
                rel[0].join(item.name)
            };
            if self.subset.is_some_and(|only| !only.visits(&sub)) {
                continue;
            }
            if item.special.contains(&true) {
                skipped.push(Excluded {
                    scan_error: false,
                    descended: false,
                    pair: self.pair,
                    path: sub,
                    reason: share_reason("链接、特殊文件或应用数据"),
                    can_include: false,
                });
                continue;
            }
            let mut sides = item.sides;
            let reason = |sides: &[Option<Stamp>; 2]| {
                self.rules
                    .path_reason(&layer, [&sub, right.as_deref().unwrap_or(&sub)], sides)
            };
            let mut excluded = reason(&sides)?;
            let mut route = route.clone();
            let follows_drive = |i| self.state.server(i).filter(|r| r.address.shortcuts);
            if !item.ambiguous
                && sides.iter().enumerate().any(|(i, side)| {
                    side.as_ref().is_some_and(|s| s.extra().link.is_some())
                        && (mode == LinkMode::Follow || follows_drive(i).is_some())
                })
            {
                // Filters may distinguish files and directories. A link which
                // is excluded as both must never resolve a broken target.
                let possible_dir = || {
                    let mut dirs = sides.clone();
                    for stamp in dirs
                        .iter_mut()
                        .flatten()
                        .filter(|s| s.extra().link.is_some())
                    {
                        stamp.dir = true;
                    }
                    reason(&dirs).map(|r| r.is_none_or(|block| block.descend))
                };
                if excluded.is_none() || possible_dir()? {
                    if mode == LinkMode::Follow {
                        // A failure on the second side must not leave the first
                        // side resolved without its route on the next attempt.
                        let mut retry = false;
                        let Some((next, resolved)) =
                            self.read_step(&sub, "跟随符号链接", || {
                                let mut resolved = sides.clone();
                                let next = self.follow(
                                    &route,
                                    [&sub, right.as_deref().unwrap_or(&sub)],
                                    &mut resolved,
                                    std::mem::replace(&mut retry, true),
                                )?;
                                Ok((next, resolved))
                            })?
                        else {
                            continue;
                        };
                        route = next;
                        sides = resolved;
                    } else {
                        for (i, side) in sides.iter_mut().enumerate() {
                            let Some(target) = side.as_ref().and_then(Stamp::link_target) else {
                                continue;
                            };
                            let Some(remote) = follows_drive(i) else {
                                continue;
                            };
                            let path = if i == 1 {
                                right.as_deref().unwrap_or(&sub)
                            } else {
                                &sub
                            };
                            let mut retry = false;
                            match self.read_step(&sub, "读取 Drive 快捷方式", || {
                                let check = std::mem::replace(&mut retry, true);
                                remote.scan_shortcut(target, check.then_some(path))
                            })? {
                                None => continue 'items,
                                Some(None) => {
                                    skipped.push(Excluded {
                                        scan_error: false,
                                        descended: false,
                                        pair: self.pair,
                                        path: sub,
                                        reason: share_reason("未启用或不支持的 Drive 快捷方式目标"),
                                        can_include: false,
                                    });
                                    continue 'items;
                                }
                                Some(stamp) => *side = stamp,
                            }
                        }
                    }
                    excluded = reason(&sides)?;
                }
            }
            if let Some(block) = excluded {
                // Docker can re-include a child of a directory that is itself
                // excluded. Never create, rename or delete that directory row.
                let descended =
                    block.descend && !item.ambiguous && sides.iter().flatten().all(|m| m.dir);
                if descended {
                    if self.job.allow_external_links && mode == LinkMode::Follow {
                        route.collect_external(
                            &self.cache,
                            self.state,
                            [&sub, right.as_deref().unwrap_or(&sub)],
                        );
                    }
                    children.push(Folder {
                        tag_only: false,
                        left: sub.clone(),
                        right,
                        exists: sides.each_ref().map(Option::is_some),
                        route,
                        layer: layer.clone(),
                    });
                }
                let reason = block.reason;
                skipped.push(Excluded {
                    scan_error: false,
                    descended,
                    pair: self.pair,
                    path: sub,
                    reason: share_reason(&reason),
                    can_include: false,
                });
                continue;
            }
            if self.job.allow_external_links && mode == LinkMode::Follow {
                route.collect_external(
                    &self.cache,
                    self.state,
                    [&sub, right.as_deref().unwrap_or(&sub)],
                );
            }
            let file = !item.ambiguous && !sides.iter().flatten().any(|m| m.dir);
            if let Some(reason) = self.rules.limit_reason(&sides)
                && !(file && self.subset.is_some_and(|only| only.files.contains(&sub)))
            {
                skipped.push(Excluded {
                    scan_error: false,
                    descended: false,
                    pair: self.pair,
                    path: sub,
                    reason: share_reason(&reason),
                    can_include: file,
                });
                continue;
            }
            if sub.to_str().is_none() || right.as_ref().is_some_and(|p| p.to_str().is_none()) {
                let bad = if sub.to_str().is_none() {
                    &sub
                } else {
                    right.as_deref().unwrap_or(&sub)
                };
                if self
                    .read_step(&sub, "验证路径编码", || -> Result<()> {
                        Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            format!("路径不是有效的 UTF-8：{}", bad.display()),
                        )
                        .into())
                    })?
                    .is_none()
                {
                    continue 'items;
                }
            }
            for (i, side) in sides.iter_mut().enumerate() {
                let Some(stamp) = side.as_ref().filter(|s| s.extra().link.is_some()) else {
                    continue;
                };
                let Some(server) = self
                    .state
                    .server(i)
                    .filter(|s| s.address.protocol == remote::Protocol::Sftp)
                else {
                    continue;
                };
                let path = if i == 1 {
                    right.as_deref().unwrap_or(&sub)
                } else {
                    &sub
                };
                let Some(actual) = self.read_step(&sub, "读取 SFTP 链接", || {
                    server.scan_link(path, stamp.modified)
                })?
                else {
                    continue 'items;
                };
                *side = Some(actual);
            }
            local_scanned += 1;
            if sides[0].is_some() && !peer_prefetched[0] {
                side_counts[0] += 1;
            }
            if sides[1].is_some() && !peer_prefetched[1] {
                side_counts[1] += 1;
            }
            let dirs = sides.each_ref().map(|s| s.as_ref().is_some_and(|m| m.dir));
            // When a directory faces a file, look only for a cache tag on
            // the directory side. Never enumerate descendants as sync rows.
            let type_conflict = dirs.contains(&true) && sides.iter().flatten().any(|s| !s.dir);
            if !item.ambiguous && dirs.contains(&true) && (!type_conflict || self.rules.check_tags)
            {
                children.push(Folder {
                    tag_only: type_conflict,
                    left: sub.clone(),
                    right: right.clone(),
                    exists: dirs,
                    route: route.clone(),
                    layer: layer.clone(),
                });
                if !type_conflict
                    && (!self.rules.allows_dir(&sub)
                        || right
                            .as_ref()
                            .is_some_and(|path| !self.rules.allows_dir(path)))
                {
                    if self.state.tracked {
                        let mut skipped = self.skipped_dirs.lock_ok();
                        let missing = dirs.iter().position(|&present| !present);
                        for path in std::iter::once(sub).chain(right) {
                            skipped.push(SkippedDir {
                                pair: self.pair,
                                path,
                                missing,
                            });
                        }
                    }
                    continue;
                }
            }
            if self
                .subset
                .is_some_and(|only| !file || !only.files.contains(&sub))
            {
                continue;
            }
            rows.push(Row {
                browse_only: self.state.empty_side.is_some(),
                route,
                pair: self.pair,
                included_by_user: self.subset.is_some(),
                rel: sub,
                names: right.map(RowNames::right),
                sides,
                diff: if item.ambiguous {
                    Diff::Ambiguous
                } else {
                    Diff::Equal
                },
                action: Action::Skip,
                suggested: Action::Skip,
                selected: false,
                omitted: false,
                can_delete: self.state.exists(0) && self.state.exists(1),
            });
        }
        // Excluded entries also counted towards the directory reservation.
        // Avoid retaining a mostly empty allocation until all scans finish.
        if rows.capacity() > 256 && rows.len() < rows.capacity() / 2 {
            rows.shrink_to_fit();
        }
        if local_scanned != 0 {
            self.progress.scanned.fetch_add(local_scanned, Relaxed);
        }
        for (side, count) in side_counts.into_iter().enumerate() {
            if count != 0 {
                self.progress.add_side_scanned(side, count);
                self.progress.note_scan_dir(side, rel[side]);
            }
        }
        if !skipped.is_empty() {
            let mut excluded = self.excluded.lock_ok();
            if excluded.is_empty() {
                *excluded = skipped;
            } else {
                excluded.append(&mut skipped);
            }
        }
        let peer_content = self.peer_content_mode();
        let compare_content = self.job.compare_for(self.pair) == Compare::Content;
        // Metadata-only classification does no file I/O. Let parallel
        // directory traversal handle small folders without per-row tasks.
        let grain = if compare_content { 1 } else { 128 };
        let work = rows.par_iter_mut().with_min_len(grain);
        work.try_for_each(|row| -> Result<()> {
            self.progress.check()?;
            if row.diff == Diff::Ambiguous {
                row.suggested = Action::Conflict;
                row.choose(Action::Conflict);
                return Ok(());
            }
            if row.browse_only {
                row.diff = if row.sides[0].is_some() {
                    Diff::OnlyLeft
                } else {
                    Diff::OnlyRight
                };
                return Ok(());
            }
            if peer_content && self.needs_peer_hash(row) {
                return Ok(());
            }
            let before = self.index.previous(self.state, row)?;
            let comparable = matches!(&row.sides,[Some(l),Some(r)] if l.size==r.size);
            if compare_content
                && !row.is_dir()
                && !row.sides.iter().flatten().any(|v| v.extra().link.is_some())
            {
                let policy = row.policy(self.state);
                let compute = |side| row.content_hash(self.state, side, self.progress);
                let Some(hashes) = self.read_step(&row.rel, "读取文件", || {
                    let hashes = if self.job.exact_content && comparable {
                        transfer::exact_row([row, row], self.state, policy, self.progress)?
                            .map(Some)
                    } else if let [Some(l), Some(r)] = &row.sides
                        && policy.parallel_reads(l.size.min(r.size))
                    {
                        let (left, right) = rayon::join(|| compute(0), || compute(1));
                        [Some(left?), Some(right?)]
                    } else {
                        let mut values = [None; 2];
                        for (side, item) in row.sides.iter().enumerate() {
                            if item.is_some() {
                                values[side] = Some(compute(side)?);
                            }
                        }
                        values
                    };
                    Ok(hashes)
                })?
                else {
                    // Keep the failed entry's metadata until move matching.
                    // Its readable peer must not become an independent copy.
                    row.omitted = true;
                    row.diff = match row.sides {
                        [Some(_), None] => Diff::OnlyLeft,
                        [None, Some(_)] => Diff::OnlyRight,
                        _ => row.diff,
                    };
                    return Ok(());
                };
                for (side, hash) in row.sides.iter_mut().zip(hashes) {
                    if let Some(stamp) = side {
                        stamp.hash = hash;
                    }
                }
            }
            row.suggest(self.job, self.state, before, self.latest);
            if row.follows_links() && row.under_unpaired_link() {
                row.can_delete = false;
                if row.action.deletes() {
                    row.suggested = Action::Skip;
                    row.choose(Action::Skip);
                }
            }
            Ok(())
        })?;
        Ok(FolderScan {
            rows,
            children,
            pruned: None,
        })
    }

    fn needs_peer_hash(&self, row: &Row) -> bool {
        if row.browse_only
            || row.omitted
            || row.diff == Diff::Ambiguous
            || row.is_dir()
            || row.sides.iter().flatten().any(|s| s.extra().link.is_some())
        {
            return false;
        }
        if self.job.compare_for(self.pair) == Compare::Time {
            // A file may have crossed a filesystem with lower timestamp precision.
            // Do not round preflight timestamps or hide a real same-second edit.
            return matches!(&row.sides, [Some(l), Some(r)] if l.size == r.size
                && timestamp::seconds(l.modified) == timestamp::seconds(r.modified)
                && !row.close_time(self.job, l, r));
        }
        // A single-sided or differently sized file can still be removed
        // or overwritten. Its digest protects the preview at apply time.
        true
    }

    fn peer_content_mode(&self) -> bool {
        if self.job.compare_for(self.pair) == Compare::Size {
            return false;
        }
        let has_peer = self.state.server(0).is_some_and(|s| s.peer.is_some())
            || self.state.server(1).is_some_and(|s| s.peer.is_some());
        if !has_peer {
            return false;
        }
        // In exact_content mode, fall back to byte-by-byte `exact_row` when paired with a non-Peer
        // remote (SFTP/WebDAV/Drive/MTP) because non-Peer remotes don't provide a remote SHA-256.
        if (self.job.exact_content || self.job.compare_for(self.pair) == Compare::Time)
            && (self.state.server(0).is_some_and(|s| s.peer.is_none())
                || self.state.server(1).is_some_and(|s| s.peer.is_none()))
        {
            return false;
        }
        true
    }

    /// Compute content hashes in parallel: remote Peer computes xxHash3_128 (+ optional SHA-256)
    /// locally via `BatchHash` RPC (16 bytes/file on the wire) while local side hashes with rayon.
    fn hash_sides(
        &self,
        rows: &[Row],
        candidates: &[usize],
        dual: bool,
    ) -> Result<[SideHashMap; 2]> {
        let compute_side = |side: usize| -> Result<SideHashMap> {
            let mut out = HashMap::new();
            if let Some(peer) = self.state.server(side).and_then(|s| s.peer.as_ref()) {
                let sess = peer.session()?;
                let mut req_items = Vec::new();
                for &idx in candidates {
                    if let Some(st) = &rows[idx].sides[side] {
                        let (sec, nsec) = st.wire_mtime();
                        req_items.push(crate::peer::protocol::HashItemReq {
                            item_id: u32::try_from(idx)?,
                            rel_path: remote::peer::rel_to_wire(rows[idx].path(side))?,
                            expected_file_id: st.file_id.map_or(0, |id| id.get()),
                            expected_size: st.size,
                            expected_mtime_sec: sec,
                            expected_mtime_nsec: nsec,
                        });
                    }
                }
                if !req_items.is_empty() {
                    self.progress.check()?;
                    let resp = sess.batch_hash(
                        &crate::peer::protocol::BatchHashReq {
                            root_path: peer.root_wire.clone(),
                            items: req_items,
                            dual_hash: dual,
                        },
                        self.progress,
                    )?;
                    out.reserve(resp.len());
                    for item in resp {
                        let idx = item.item_id as usize;
                        if item.ok {
                            out.insert(idx, Ok((item.xxh3_128, item.sha256)));
                        } else if let Some(io_msg) = item.error.strip_prefix("ERR_IO:") {
                            out.insert(idx, Err(std::io::Error::other(io_msg.trim()).into()));
                        } else {
                            out.insert(idx, Err(anyhow::anyhow!("{}", item.error)));
                        }
                    }
                }
            } else {
                let pairs: Vec<(usize, SideHashEntry)> = candidates
                    .par_iter()
                    .filter_map(|&idx| {
                        let stamp = rows[idx].sides[side].as_ref()?;
                        let res = (|| -> SideHashEntry {
                            if dual
                                && self.state.server(side).is_none()
                                && !rows[idx].follows_links()
                            {
                                let path = rows[idx].physical(self.state, side, false);
                                let mut f = read_nofollow(&path)?;
                                let result = peer_hash(&mut f, stamp.size, true, |n| {
                                    if n > 0 {
                                        self.progress.read.fetch_add(n, Relaxed);
                                    }
                                    self.progress.check()
                                })
                                .with_context(|| {
                                    format!("本地文件内容校验失败：{}", path.display())
                                })?;
                                rows[idx].validate_side(self.state, side, self.progress, false)?;
                                Ok(result)
                            } else {
                                let d = rows[idx].content_hash(self.state, side, self.progress)?;
                                Ok((d, None))
                            }
                        })();
                        Some((idx, res))
                    })
                    .collect();
                out.reserve(pairs.len());
                for (idx, r) in pairs {
                    out.insert(idx, r);
                }
            }
            Ok(out)
        };

        let (left_res, right_res) = rayon::join(|| compute_side(0), || compute_side(1));
        Ok([left_res?, right_res?])
    }

    fn batch_hash_peer_content(&self, rows: &mut [Row], candidates: &[usize]) -> Result<()> {
        let dual = self.job.exact_content || self.job.compare_for(self.pair) == Compare::Time;
        let [mut left_map, mut right_map] = self.hash_sides(rows, candidates, dual)?;
        for &idx in candidates {
            let row = &mut rows[idx];
            let l = left_map.remove(&idx);
            let r = right_map.remove(&idx);
            let first_err = match (l, r) {
                (Some(Err(e)), _) => {
                    Some(e.context(format!("读取左侧文件失败 {}", row.rel.display())))
                }
                (_, Some(Err(e))) => {
                    Some(e.context(format!("读取右侧文件失败 {}", row.rel.display())))
                }
                (l_ok, r_ok) => {
                    if let Some(Ok((lh, _))) = &l_ok
                        && let Some(st) = &mut row.sides[0]
                    {
                        st.hash = Some(*lh);
                    }
                    if let Some(Ok((rh, _))) = &r_ok
                        && let Some(st) = &mut row.sides[1]
                    {
                        st.hash = Some(*rh);
                    }
                    if dual
                        && let (Some(Ok((lh, Some(ls)))), Some(Ok((rh, Some(rs))))) = (&l_ok, &r_ok)
                        && lh == rh
                    {
                        ensure!(ls == rs, "内容不同但摘要相同，已停止比较");
                    }
                    None
                }
            };
            if let Some(err) = first_err {
                let mut first = Some(err);
                let comparable = matches!(&row.sides, [Some(l), Some(r)] if l.size == r.size);
                let policy = row.policy(self.state);
                let compute = |side| row.content_hash(self.state, side, self.progress);
                let Some(hashes) = self.read_step(&row.rel, "读取文件", || {
                    if let Some(e) = first.take() {
                        return Err(e);
                    }
                    let hashes = if self.job.exact_content && comparable {
                        transfer::exact_row([row, row], self.state, policy, self.progress)?
                            .map(Some)
                    } else if let [Some(l), Some(r)] = &row.sides
                        && policy.parallel_reads(l.size.min(r.size))
                    {
                        let (left, right) = rayon::join(|| compute(0), || compute(1));
                        [Some(left?), Some(right?)]
                    } else {
                        let mut values = [None; 2];
                        for (side, item) in row.sides.iter().enumerate() {
                            if item.is_some() {
                                values[side] = Some(compute(side)?);
                            }
                        }
                        values
                    };
                    Ok(hashes)
                })?
                else {
                    row.omitted = true;
                    row.diff = match row.sides {
                        [Some(_), None] => Diff::OnlyLeft,
                        [None, Some(_)] => Diff::OnlyRight,
                        _ => row.diff,
                    };
                    continue;
                };
                for (side, hash) in row.sides.iter_mut().zip(hashes) {
                    if let Some(stamp) = side {
                        stamp.hash = hash;
                    }
                }
            }
            let before = self.index.previous(self.state, row)?;
            row.suggest(self.job, self.state, before, self.latest);
            if row.follows_links() && row.under_unpaired_link() {
                row.can_delete = false;
                if row.action.deletes() {
                    row.suggested = Action::Skip;
                    row.choose(Action::Skip);
                }
            }
        }
        Ok(())
    }
}

pub fn compare(job: Job, data: &Path, progress: &Progress) -> Result<Plan> {
    compare_at(job, data, progress, chrono::Local::now())
}
pub(crate) fn compare_at(
    job: Job,
    data: &Path,
    progress: &Progress,
    at: crate::paths::Instant,
) -> Result<Plan> {
    #[cfg(any(windows, target_os = "macos"))]
    let _activity = activity::begin();
    if progress.phase() == Phase::Saving {
        progress.scanned.store(0, Relaxed);
        progress.left_scanned.store(0, Relaxed);
        progress.right_scanned.store(0, Relaxed);
        progress.warm_left_scanned.store(0, Relaxed);
        progress.warm_right_scanned.store(0, Relaxed);
        progress.scan_dir_tick[0].store(0, Relaxed);
        progress.scan_dir_tick[1].store(0, Relaxed);
        progress.scan_active.store(false, Relaxed);
        progress.pass_generation.fetch_add(1, Relaxed);
        *progress.scan_current.lock_ok() = [String::new(), String::new()];
        *progress.scan_sides.lock_ok() = Default::default();
        progress.read.store(0, Relaxed);
        progress.set_phase(Phase::Rechecking);
    }
    let result = if job.retry_count == 0 {
        scan(job, data, progress, at)
    } else {
        let scanned = progress.scanned.load(Relaxed);
        let left_scanned = progress.left_scanned.load(Relaxed);
        let right_scanned = progress.right_scanned.load(Relaxed);
        retry::run(&job, progress, || {
            progress.scanned.store(scanned, Relaxed);
            progress.left_scanned.store(left_scanned, Relaxed);
            progress.right_scanned.store(right_scanned, Relaxed);
            progress.warm_left_scanned.store(0, Relaxed);
            progress.warm_right_scanned.store(0, Relaxed);
            progress.scan_dir_tick[0].store(0, Relaxed);
            progress.scan_dir_tick[1].store(0, Relaxed);
            progress.scan_active.store(false, Relaxed);
            *progress.scan_current.lock_ok() = [String::new(), String::new()];
            *progress.scan_sides.lock_ok() = Default::default();
            scan(job.clone(), data, progress, at)
        })
    };
    // Worker arenas can retain freed pairing buffers across passes. Reclaim
    // whole free pages once the workers and all temporary indexes are gone.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    if result
        .as_ref()
        .map_or(true, |plan| plan.rows.len() + plan.excluded.len() >= 16384)
    {
        release_scan_memory();
    }
    result
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub(crate) fn release_scan_memory() {
    // SAFETY: glibc's thread-safe allocator operation takes only a padding size.
    unsafe {
        libc::malloc_trim(0);
    }
}

fn scan(job: Job, data: &Path, progress: &Progress, at: crate::paths::Instant) -> Result<Plan> {
    progress.check()?;
    permissions::supported(job.metadata)?;
    ensure!(!job.pairs.is_empty(), crate::i18n::tr("请添加文件夹对"));
    let data = data.canonicalize().unwrap_or_else(|_| data.to_owned());
    let mut pairs = Vec::new();
    let mut devices = crate::storage::Devices::default();
    let mut probes = roots::ProbeCache::default();
    let mut seen: Vec<(PathBuf, bool, roots::Anchor)> = Vec::new();
    let browse = job.browse_only();
    ensure!(
        browse || !job.pairs.iter().any(|pair| pair.empty_side().is_some()),
        crate::i18n::tr("不能混合单侧浏览和双侧同步，请补全文件夹对或分开比较")
    );
    for (index, pair) in job.pairs.iter().enumerate() {
        let remote = remote::is_remote(&pair.left) || remote::is_remote(&pair.right);
        if remote {
            remote::validate_documents([&pair.left, &pair.right], job.compare_for(index))?;
            ensure!(
                (job.links_for(index) == LinkMode::Exclude
                    || job.links_for(index) == LinkMode::Direct
                        && remote::direct_links([&pair.left, &pair.right]))
                    && job.metadata == Default::default(),
                crate::i18n::tr(
                    "远程任务请关闭权限和扩展属性复制。保留链接支持 SFTP 之间、Unix 本地目录与 SFTP 之间，或两个未跟随快捷方式的 Drive 目录之间"
                )
            );
        }
    }
    let local_roots = roots::probe::local(&job, at, progress)?;
    for (index, pair) in job.pairs.iter().enumerate() {
        let remote = remote::is_remote(&pair.left) || remote::is_remote(&pair.right);
        let portable = !browse && job.portable_history && job.changes_for(index).is_some();
        let mut resolve = |path: &str, source: bool| -> Result<_> {
            ensure!(
                !path.trim().is_empty(),
                crate::i18n::tr("请选择左右两侧文件夹")
            );
            let (root, mut anchor) = match local_roots.get(path) {
                Some(root) => root.clone(),
                None => roots::Anchor::sync_endpoint(path, at, progress)?,
            };
            if job.links_for(index) == LinkMode::Direct
                && let Some(server) = &mut anchor.server
            {
                std::sync::Arc::get_mut(server)
                    .context(crate::i18n::tr("远程连接已被共用"))?
                    .direct = true;
            }
            ensure!(
                !root.starts_with(&data),
                crate::i18n::tf("不可用的目录：{0}", &[&path])
            );
            ensure!(
                !source || root == anchor.path(),
                crate::i18n::tf("来源目录不存在：{0}", &[&path])
            );
            ensure!(
                !root
                    .components()
                    .any(|s| s.as_os_str().eq_ignore_ascii_case(".shadowfilesync")),
                crate::i18n::tr("不能同步版本存档目录")
            );
            for (old, reader, original) in &seen {
                if *reader && source && !portable && old == &root {
                    continue;
                }
                if roots::overlap(old, &root)
                    || anchor.cached_overlap(&root, original, old, &mut probes)
                {
                    bail!(crate::i18n::tf("目录不能相同或相互嵌套：{0}", &[&path]))
                }
            }
            seen.push((root.clone(), source && !portable, anchor.clone()));
            Ok((root, anchor))
        };
        if let Some(empty) = pair.empty_side() {
            // Both anchors refer to the sole real volume for I/O tuning.
            // Never resolve a blank path against the working directory.
            let path = if empty == 0 { &pair.right } else { &pair.left };
            let (root, anchor) = resolve(path, true)?;
            let policy = if remote {
                Policy::for_roots(&root, &root, &pair.local.io)
            } else {
                devices.policy(&root, &root, &pair.local.io)
            };
            pairs.push(PairState {
                archive_workers: None,
                empty_side: Some(empty),
                roots: [root.clone(), root],
                anchors: [anchor.clone(), anchor],
                tracked: false,
                policy,
                revision: None,
                reversed_history: false,
                plain_history: false,
                foreign: None,
                history: History::new(),
                deferred: History::new(),
                failed_updates: Default::default(),
                file: PathBuf::new(),
            });
            continue;
        }
        let mode = job.mode_for(index);
        let (left, a) = resolve(&pair.left, matches!(mode, Mode::Mirror | Mode::Update))?;
        let (right, b) = resolve(&pair.right, mode == Mode::Reverse)?;
        let absent = left != a.path() || right != b.path();
        ensure!(
            left == a.path() || right == b.path(),
            crate::i18n::tr("两侧目录均不存在，请检查路径和设备连接")
        );
        ensure!(
            !absent || !matches!(mode, Mode::Changes | Mode::Custom),
            crate::i18n::tr("自定义方向需要两侧目录均存在，请检查设备连接")
        );
        let roots = [left, right];
        let anchors = [a, b];
        let tracked = job.changes_for(index).is_some();
        let (file, reversed_history) = if tracked {
            history::location(&data, &roots)?
        } else {
            (PathBuf::new(), false)
        };
        let mut snapshot = history::Snapshot::default();
        let revision = if tracked && let Some(meta) = apply::metadata(&file)? {
            ensure!(
                !absent,
                crate::i18n::tr(
                    "已有同步历史，但其中一侧目录缺失。请检查挂载或手动重新建立目标目录"
                )
            );
            let raw = history::read_file(&file, meta.len())?;
            snapshot = history::Snapshot::read(&raw)?;
            snapshot.orient(reversed_history);
            Some(transfer::digest(&raw))
        } else {
            None
        };
        let plain_history = revision.is_some()
            && snapshot.shared.is_none()
            && !snapshot.shared_pending
            && snapshot.failed_updates.is_empty()
            && snapshot.deferred.is_empty()
            && !portable;
        let foreign = if portable
            || (tracked && !absent && revision.is_none() && job.read_ffs_history)
        {
            let (shared, mut source) =
                ffs_history::load(&roots, &anchors, progress, snapshot.shared, portable).context(
                    crate::i18n::tr("读取 FreeFileSync 同步历史失败，请检查两侧数据库及历史设置"),
                )?;
            ensure!(
                !snapshot.shared_pending || source.token == snapshot.shared,
                crate::i18n::tr(
                    "上次同步有未写回的历史，另一端也更新了数据库。请核对两侧内容及同步方向"
                )
            );
            source.pending = snapshot.shared_pending;
            if let Some(history) = shared {
                ensure!(
                    revision.is_none() || snapshot.shared.is_some(),
                    crate::i18n::tr(
                        "本机已存在独立同步历史，且目录中存在未关联的 FreeFileSync 数据库。请先核对两侧内容并清理旧数据库或本机历史后再启用便携历史"
                    )
                );
                snapshot.synced = history;
                snapshot.deferred.clear();
                snapshot.failed_updates.clear();
            }
            (portable || source.imported).then_some(source)
        } else {
            None
        };
        let history = snapshot.synced;
        let deferred = snapshot.deferred;
        let policy = if remote {
            Policy::for_roots(&roots[0], &roots[1], &pair.local.io)
        } else {
            devices.policy(anchors[0].path(), anchors[1].path(), &pair.local.io)
        };
        pairs.push(PairState {
            archive_workers: None,
            empty_side: None,
            policy,
            anchors,
            roots,
            history,
            deferred,
            failed_updates: snapshot.failed_updates,
            file,
            tracked,
            reversed_history,
            plain_history,
            revision,
            foreign,
        });
    }
    drop(probes);
    drop(seen);
    parallel::configure(&job, &mut pairs, &mut devices, at);
    let mut rows = Vec::new();
    let mut excluded = Vec::new();
    let mut skipped_dirs = Vec::new();
    let global = Rules::global(&job, at)?;
    let mut workers = Workers::new(job.background_priority);
    let mut external_targets = follow::Targets::new();
    let scans = parallel::run(
        &job,
        &pairs,
        &mut workers,
        &pairs,
        |index, state| (index, state.policy),
        |offset, group| {
            group
                .par_iter()
                .enumerate()
                .map(|(index, state)| -> Result<_> {
                    let pair = offset + index;
                    let mut rules = global.clone();
                    let excluded = std::sync::Mutex::new(Vec::new());
                    rules.set_pair(&job, pair, at)?;
                    let scanner = Scanner {
                        cache: Default::default(),
                        job: &job,
                        state,
                        pairs: &pairs,
                        pair,
                        rules: &rules,
                        index: names::Index::default(),
                        progress,
                        data: &data,
                        latest: SystemTime::from(at) + Duration::from_secs(365 * 86400),
                        excluded: &excluded,
                        skipped_dirs: Default::default(),
                        subset: None,
                    };
                    let mut found = scanner.walk()?;
                    if !browse {
                        let incomplete = excluded.lock_ok().iter().any(|e| e.scan_error);
                        if !incomplete || found.iter().any(|row| row.omitted) {
                            moves::identify(&mut found, &scanner, incomplete)?;
                        }
                    }
                    let failed: std::collections::HashSet<_> = excluded
                        .lock_ok()
                        .iter()
                        .filter(|e| e.scan_error)
                        .map(|e| names::key(&e.path))
                        .collect();
                    if !failed.is_empty() {
                        found.retain(|r| !r.omitted && !failed.contains(&names::key(&r.rel)));
                    }

                    let targets = scanner.cache.targets.into_inner().unwrap();
                    let dirs = scanner.skipped_dirs.into_inner().unwrap();
                    Ok((found, excluded.into_inner().unwrap(), dirs, targets))
                })
                .collect::<Result<Vec<_>>>()
        },
    )?;
    // Size the combined arrays once, keeping the first nonempty allocation.
    let (row_count, excluded_count) = scans
        .iter()
        .flatten()
        .fold((0, 0), |(rows, excluded), (found, omitted, _, _)| {
            (rows + found.len(), excluded + omitted.len())
        });
    for results in scans {
        for (mut found, mut omitted, dirs, targets) in results {
            skipped_dirs.extend(dirs);
            // Reuse a single pair's allocations, including large flat listings.
            if rows.is_empty() {
                rows = found;
                if !rows.is_empty() {
                    rows.reserve_exact(row_count - rows.len());
                }
            } else {
                rows.append(&mut found);
            }
            if excluded.is_empty() {
                excluded = omitted;
                if !excluded.is_empty() {
                    excluded.reserve_exact(excluded_count - excluded.len());
                }
            } else {
                excluded.append(&mut omitted);
            }
            if external_targets.is_empty() {
                external_targets = targets;
                continue;
            }
            for (path, target) in targets {
                if let Some(old) = external_targets.get_mut(&path) {
                    ensure!(
                        old.directory == target.directory,
                        "链接目标已改变：{}",
                        path.display()
                    );
                    old.sources.extend(target.sources);
                } else {
                    external_targets.insert(path, target);
                }
            }
        }
    }
    progress.check()?;
    // Do the initial sort off the UI thread. Filtering preserves this order.
    // Path order is component-wise. For a flat listing of normal names,
    // component order is exactly OsStr order, including non-UTF-8 names.
    if rows.len() >= 512
        && rows
            .iter()
            .all(|r| r.rel.file_name() == Some(r.rel.as_os_str()))
    {
        rows.par_sort_unstable_by(|a, b| {
            (a.pair, a.rel.as_os_str()).cmp(&(b.pair, b.rel.as_os_str()))
        });
    } else {
        rows.par_sort_unstable_by(|a, b| a.pair.cmp(&b.pair).then_with(|| a.rel.cmp(&b.rel)));
    }
    excluded.par_sort_unstable_by(|a, b| a.pair.cmp(&b.pair).then_with(|| a.path.cmp(&b.path)));
    for target in external_targets.values_mut() {
        // Scans finish in parallel. Stable ordering avoids needless resubscriptions.
        target.sources.sort_unstable();
        target.sources.dedup();
    }
    if !external_targets.is_empty() && job.log.enabled {
        let dir = crate::run_log::directory(&job, std::slice::from_ref(&job), &data, at)?;
        ensure!(
            !external_targets
                .iter()
                .any(|(path, target)| target.directory && dir.starts_with(path)),
            "日志目录不能位于跟随链接的目标目录中：{}",
            dir.display()
        );
    }
    let mut plan = Plan {
        vaults: versions::Vaults::inspect(&job, &pairs, at, progress)?,
        external_targets: external_targets.into(),
        copy_destination: None,
        limited: false,
        at,
        job,
        rows,
        pairs,
        excluded,
        skipped_dirs,
        data,
    };
    reconcile_parent_deletes(&mut plan.rows);
    if plan.scan_errors() != 0 {
        plan.register_errors(progress);
        for row in &mut plan.rows {
            row.protect_incomplete_scan();
        }
    }
    Ok(plan)
}

#[cfg(test)]
mod tests;

pub fn validate_filters(filters: &crate::model::Filters) -> Result<()> {
    Rules::new(filters, SystemTime::now()).map(|_| ())
}

// A directory scheduled for deletion on one side cannot coexist with active
// descendant creations on the opposite side (e.g., Right deleted `sub/` while
// Left created `sub/new.txt` in Two-Way sync). Flip the parent directory from
// deletion to creation on the target side so Phase 1 creates it cleanly and
// Phase 3 never crashes validating the already-created directory.
fn reconcile_parent_deletes(rows: &mut [Row]) {
    if !rows.iter().any(|row| row.action.deletes() && row.is_dir()) {
        return;
    }
    let mut created_ancestors = std::collections::HashSet::new();
    for row in rows.iter() {
        if !row.active() || row.action.deletes() {
            continue;
        }
        let Some(t) = row.action.target() else {
            continue;
        };
        let dest = if row.diff == Diff::Moved {
            row.path(1 - t)
        } else {
            row.path(t)
        };
        for anc in dest.ancestors().skip(1) {
            if anc.as_os_str().is_empty() {
                break;
            }
            created_ancestors.insert((row.pair, t, names::key(anc)));
        }
    }
    if created_ancestors.is_empty() {
        return;
    }
    for row in rows.iter_mut() {
        if !row.is_dir() || !row.action.deletes() {
            continue;
        }
        let Some(del_side) = row.action.target() else {
            continue;
        };
        let keep_side = 1 - del_side;
        if row.sides[keep_side].is_none()
            && created_ancestors.contains(&(row.pair, keep_side, names::key(row.path(del_side))))
        {
            let replacement = if keep_side == 1 {
                Action::ToRight
            } else {
                Action::ToLeft
            };
            row.suggested = replacement;
            row.choose(replacement);
        }
    }
}
