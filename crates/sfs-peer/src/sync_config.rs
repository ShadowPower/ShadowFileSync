//! Desktop-parity synchronization options, portable filter matching, and two-way sync history DB.
//!
//! Used by mobile/cross-platform directory synchronization (both offline local-to-local and online
//! device-to-device) without touching desktop's `src/engine/` implementation.
use crate::transfer::SyncDirectionMode;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sfs_protocol::types::{Deletion, Filters, GROUPS, Style};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use twox_hash::XxHash3_128;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SyncCompareMode {
    /// Compare file modification time (within tolerance) and byte size.
    #[default]
    TimeSize,
    /// Compare byte size only (ignores timestamp drift across devices/FAT32).
    Size,
    /// Compare exact content digests (xxHash3-128) for same-size files.
    Content,
}

fn default_true() -> bool {
    true
}

fn default_deletion() -> Deletion {
    Deletion::Permanent
}

/// Complete desktop-parity synchronization configuration for local and remote directory sync.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SyncOptions {
    pub mode: SyncDirectionMode,
    pub compare: SyncCompareMode,
    /// Explicit timestamp tolerance in seconds (`0` = automatic 1–2s based on filesystem capabilities).
    pub tolerance_sec: u32,
    pub filters: Filters,
    #[serde(default = "default_deletion")]
    pub deletion: Deletion,
    pub version_style: Style,
    /// Number of archived versions to retain per file (`0` = unlimited).
    pub version_retain: u32,
    /// Verify written content digest after every copied/uploaded/downloaded file.
    pub verify: bool,
    /// Skip individual permission-denied / locked / vanished items instead of aborting the whole sync.
    #[serde(default = "default_true")]
    pub continue_on_error: bool,
    /// Maintain per-pair sync history so Two-Way mode detects deletions and simultaneous-edit conflicts.
    #[serde(default = "default_true")]
    pub use_history: bool,
}

impl Default for SyncOptions {
    fn default() -> Self {
        Self {
            mode: SyncDirectionMode::TwoWay,
            compare: SyncCompareMode::TimeSize,
            tolerance_sec: 0,
            filters: Filters {
                groups: [false; GROUPS.len()],
                ..Filters::default()
            },
            deletion: Deletion::Permanent,
            version_style: Style::Folder,
            version_retain: 0,
            verify: false,
            continue_on_error: true,
            use_history: true,
        }
    }
}

impl SyncOptions {
    /// Minimal legacy defaults matching pre-wizard `preview_dir_sync` / `preview_local_dir_sync`.
    pub fn basic(mode: SyncDirectionMode) -> Self {
        Self {
            mode,
            compare: SyncCompareMode::TimeSize,
            tolerance_sec: 0,
            filters: Filters {
                groups: [false; GROUPS.len()],
                ..Filters::default()
            },
            deletion: Deletion::Permanent,
            version_style: Style::Folder,
            version_retain: 0,
            verify: false,
            continue_on_error: true,
            use_history: false,
        }
    }
}

// --- Compiled Glob & Filter Matcher (zero per-file heap allocations, full Desktop parity) ---

/// Fast portable filter matching Desktop's `Filters` (preset exclude groups, include/exclude globs
/// with `*`, `**`, `?`, `[abc]`, and `!` negations, min/max KB size limits, and recent-days).
#[derive(Clone, Debug)]
pub struct SyncFilterMatcher {
    preset_excludes: Option<ignore::gitignore::Gitignore>,
    user_excludes: Option<ignore::gitignore::Gitignore>,
    includes: Option<ignore::gitignore::Gitignore>,
    has_exclude_negations: bool,
    min_bytes: Option<u64>,
    max_bytes: Option<u64>,
    min_mtime_sec: Option<i64>,
}

impl SyncFilterMatcher {
    pub fn from_filters(filters: &Filters, case_insensitive: bool) -> Self {
        let mut preset_builder = ignore::gitignore::GitignoreBuilder::new(".");
        let _ = preset_builder.case_insensitive(case_insensitive);
        let mut has_preset = false;
        for (idx, enabled) in filters.groups.iter().enumerate() {
            if *enabled && let Some((_, _, patterns)) = GROUPS.get(idx) {
                for line in patterns.lines() {
                    let trimmed = line.trim();
                    if trimmed.is_empty() || trimmed.starts_with('#') {
                        continue;
                    }
                    if preset_builder.add_line(None, trimmed).is_ok() {
                        has_preset = true;
                    }
                }
            }
        }
        let preset_excludes = if has_preset {
            preset_builder.build().ok()
        } else {
            None
        };

        let mut ex_builder = ignore::gitignore::GitignoreBuilder::new(".");
        let _ = ex_builder.case_insensitive(case_insensitive);
        let mut has_ex = false;
        let mut has_exclude_negations = false;
        for pat in split_user_patterns(&filters.exclude) {
            let norm = pat.replace('\\', "/");
            if norm.starts_with('!') {
                has_exclude_negations = true;
            }
            if ex_builder.add_line(None, &norm).is_ok() {
                has_ex = true;
            }
        }
        let user_excludes = if has_ex {
            ex_builder.build().ok()
        } else {
            None
        };

        let mut in_builder = ignore::gitignore::GitignoreBuilder::new(".");
        let _ = in_builder.case_insensitive(case_insensitive);
        let mut has_in = false;
        for pat in split_user_patterns(&filters.include) {
            let norm = pat.replace('\\', "/");
            if in_builder.add_line(None, &norm).is_ok() {
                has_in = true;
            }
        }
        let includes = if has_in {
            in_builder.build().ok()
        } else {
            None
        };

        let min_bytes = (filters.min_kb > 0).then(|| filters.min_kb.saturating_mul(1024));
        let max_bytes = (filters.max_kb > 0).then(|| filters.max_kb.saturating_mul(1024));
        let min_mtime_sec = if filters.days > 0 {
            let now_sec = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            Some(now_sec.saturating_sub(i64::from(filters.days) * 86_400))
        } else {
            None
        };
        Self {
            preset_excludes,
            user_excludes,
            includes,
            has_exclude_negations,
            min_bytes,
            max_bytes,
            min_mtime_sec,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.preset_excludes.is_none()
            && self.user_excludes.is_none()
            && self.includes.is_none()
            && self.min_bytes.is_none()
            && self.max_bytes.is_none()
            && self.min_mtime_sec.is_none()
    }

    pub fn has_file_only_restrictions(&self) -> bool {
        self.includes.is_some()
            || self.min_bytes.is_some()
            || self.max_bytes.is_some()
            || self.min_mtime_sec.is_some()
    }

    /// Returns `true` if user exclude patterns contain `!` negations (meaning user-excluded
    /// directories must descend instead of pruning children that may be re-included).
    pub fn has_exclude_negations(&self) -> bool {
        self.has_exclude_negations
    }

    /// Returns `true` if the directory `rel` and its entire subtree can be safely pruned.
    pub fn is_dir_excluded(&self, rel: &str) -> bool {
        let p = Path::new(rel);
        // Preset groups (e.g. `node_modules/`, `.git/`, `target/`) can always be pruned fast
        // unless user negations exist (in which case we check preset in `accepts_file`).
        if let Some(preset) = &self.preset_excludes
            && preset.matched_path_or_any_parents(p, true).is_ignore()
        {
            return true;
        }
        if self.has_exclude_negations {
            return false;
        }
        let Some(ex) = &self.user_excludes else {
            return false;
        };
        ex.matched_path_or_any_parents(p, true).is_ignore()
    }

    /// Returns `true` if the file `rel` with `size` and `mtime_sec` passes all include/exclude/size/time filters.
    pub fn accepts_file(&self, rel: &str, size: u64, mtime_sec: i64) -> bool {
        let p = Path::new(rel);
        if let Some(preset) = &self.preset_excludes
            && preset.matched_path_or_any_parents(p, false).is_ignore()
        {
            return false;
        }
        if let Some(ex) = &self.user_excludes {
            let excluded = if self.has_exclude_negations {
                // Bottom-up nearest-match evaluation: leaf file first, then nearest ancestor dir
                // up to root, so `"build/\n!build/keep/"` accepts `build/keep/app.txt` while
                // still rejecting `build/other.txt`.
                let mut res = match ex.matched(p, false) {
                    ignore::Match::Ignore(_) => Some(true),
                    ignore::Match::Whitelist(_) => Some(false),
                    ignore::Match::None => None,
                };
                if res.is_none() {
                    let mut cur = rel;
                    while let Some((parent, _)) = cur.rsplit_once('/') {
                        match ex.matched(Path::new(parent), true) {
                            ignore::Match::Ignore(_) => {
                                res = Some(true);
                                break;
                            }
                            ignore::Match::Whitelist(_) => {
                                res = Some(false);
                                break;
                            }
                            ignore::Match::None => cur = parent,
                        }
                    }
                }
                res.unwrap_or(false)
            } else {
                ex.matched_path_or_any_parents(p, false).is_ignore()
            };
            if excluded {
                return false;
            }
        }
        if let Some(inc) = &self.includes {
            // Check exact leaf match first (supporting `docs/, !docs/secret.txt`), then fall back
            // to ancestor directory match so directory includes like `docs/` or `docs` accept
            // all files inside `docs/`.
            let included = match inc.matched(p, false) {
                ignore::Match::Ignore(_) => true,
                ignore::Match::Whitelist(_) => false,
                ignore::Match::None => inc.matched_path_or_any_parents(p, false).is_ignore(),
            };
            if !included {
                return false;
            }
        }
        if let Some(min) = self.min_bytes
            && size < min
        {
            return false;
        }
        if let Some(max) = self.max_bytes
            && size > max
        {
            return false;
        }
        if let Some(cutoff) = self.min_mtime_sec
            && mtime_sec < cutoff
        {
            return false;
        }
        true
    }
}

fn split_user_patterns(raw: &str) -> impl Iterator<Item = &str> {
    raw.split(['\n', '\r', ';', ','])
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.starts_with('#'))
}

// --- Two-Way Sync History Database ---

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryStamp {
    pub is_dir: bool,
    pub size: u64,
    pub mtime_sec: i64,
    pub mtime_nsec: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryPairEntry {
    pub left: HistoryStamp,
    pub right: HistoryStamp,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SyncHistoryDb {
    pub version: u32,
    pub entries: HashMap<String, HistoryPairEntry>,
}

impl SyncHistoryDb {
    pub const CURRENT_VERSION: u32 = 1;

    pub fn pair_file_path(history_dir: &Path, scope_id: &str, left_root: &str, right_root: &str) -> PathBuf {
        let mut hasher = XxHash3_128::new();
        hasher.write(scope_id.as_bytes());
        hasher.write(b"\0");
        hasher.write(left_root.as_bytes());
        hasher.write(b"\0");
        hasher.write(right_root.as_bytes());
        let hash = hasher.finish_128();
        history_dir.join(format!("pair-{hash:032x}.json"))
    }

    pub fn load(path: &Path) -> Self {
        let Ok(raw) = fs::read_to_string(path) else {
            return Self {
                version: Self::CURRENT_VERSION,
                entries: HashMap::new(),
            };
        };
        serde_json::from_str(&raw).unwrap_or_else(|_| Self {
            version: Self::CURRENT_VERSION,
            entries: HashMap::new(),
        })
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("创建同步历史目录失败：{}", parent.display()))?;
        }
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
        serde_json::to_writer(&mut tmp, self)?;
        tmp.as_file().sync_all().ok();
        tmp.persist(path)
            .map_err(|e| anyhow::anyhow!("保存同步历史失败：{}", e.error))?;
        Ok(())
    }

    pub fn stamp_matches(saved: &HistoryStamp, size: u64, mtime_sec: i64, is_dir: bool, tol_sec: i64) -> bool {
        if saved.is_dir != is_dir {
            return false;
        }
        if is_dir {
            return true;
        }
        saved.size == size && saved.mtime_sec.abs_diff(mtime_sec) <= tol_sec.max(0) as u64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filter_matcher_handles_preset_groups_globs_size_and_days() {
        let mut filters = Filters {
            groups: [false; GROUPS.len()],
            ..Filters::default()
        };
        filters.groups[0] = true; // System temp files (.DS_Store, Thumbs.db, *.swp)
        filters.groups[2] = true; // Web & Node (node_modules/)
        filters.exclude = "*.bak, secret/".into();
        filters.include = "*.txt; *.md".into();
        filters.min_kb = 1; // >= 1024 bytes

        let m = SyncFilterMatcher::from_filters(&filters, true);
        assert!(m.is_dir_excluded("node_modules"));
        assert!(m.is_dir_excluded("web/Node_Modules"));
        assert!(m.is_dir_excluded("secret"));
        assert!(!m.is_dir_excluded("docs"));

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        assert!(m.accepts_file("docs/readme.md", 2048, now));
        assert!(!m.accepts_file("docs/readme.md", 512, now)); // below min_kb
        assert!(!m.accepts_file("docs/photo.jpg", 4096, now)); // doesn't match include
        assert!(!m.accepts_file("docs/notes.bak", 4096, now)); // excluded
        assert!(!m.accepts_file("node_modules/pkg/readme.md", 4096, now)); // excluded dir ancestor
        assert!(!m.accepts_file(".DS_Store", 4096, now)); // preset group 0
    }

    #[test]
    fn sync_history_db_persists_atomically() {
        let tmp = tempfile::tempdir().unwrap();
        let path = SyncHistoryDb::pair_file_path(tmp.path(), "__local__", "/a", "/b");
        let mut db = SyncHistoryDb::load(&path);
        assert!(db.entries.is_empty());
        db.entries.insert(
            "doc.txt".into(),
            HistoryPairEntry {
                left: HistoryStamp {
                    is_dir: false,
                    size: 100,
                    mtime_sec: 1_700_000_000,
                    mtime_nsec: 0,
                },
                right: HistoryStamp {
                    is_dir: false,
                    size: 100,
                    mtime_sec: 1_700_000_000,
                    mtime_nsec: 0,
                },
            },
        );
        db.save(&path).unwrap();
        let reloaded = SyncHistoryDb::load(&path);
        assert_eq!(reloaded.entries.len(), 1);
        assert!(SyncHistoryDb::stamp_matches(
            &reloaded.entries["doc.txt"].left,
            100,
            1_700_000_001,
            false,
            2
        ));
    }
}
