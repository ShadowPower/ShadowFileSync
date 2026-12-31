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
    excludes: Option<ignore::gitignore::Gitignore>,
    includes: Option<ignore::gitignore::Gitignore>,
    has_exclude_negations: bool,
    min_bytes: Option<u64>,
    max_bytes: Option<u64>,
    min_mtime_sec: Option<i64>,
}

impl SyncFilterMatcher {
    pub fn from_filters(filters: &Filters, case_insensitive: bool) -> Self {
        let mut ex_builder = ignore::gitignore::GitignoreBuilder::new(".");
        ex_builder.allow_unclosed_class(false);
        let mut has_ex = false;
        for (idx, enabled) in filters.groups.iter().enumerate() {
            if *enabled && let Some((_, _, patterns)) = GROUPS.get(idx) {
                // Match Desktop `patterns()`: OS system names (group 0) vary in case across
                // volumes, so keep group 0 case-insensitive while honoring `case_insensitive`
                // for other groups and user globs.
                let _ = ex_builder.case_insensitive(case_insensitive || idx == 0);
                for line in patterns.lines() {
                    let trimmed = line.trim();
                    if trimmed.is_empty() || trimmed.starts_with('#') {
                        continue;
                    }
                    if ex_builder.add_line(None, line).is_ok() {
                        has_ex = true;
                    }
                }
            }
        }
        let _ = ex_builder.case_insensitive(case_insensitive);
        let mut has_exclude_negations = false;
        for line in split_user_patterns(&filters.exclude) {
            if line.starts_with('!') {
                has_exclude_negations = true;
            }
            if ex_builder.add_line(None, line).is_ok() {
                has_ex = true;
            }
        }
        let excludes = if has_ex {
            ex_builder.build().ok()
        } else {
            None
        };

        let mut in_builder = ignore::gitignore::GitignoreBuilder::new(".");
        in_builder.allow_unclosed_class(false);
        let _ = in_builder.case_insensitive(case_insensitive);
        let mut has_in = false;
        for line in split_user_patterns(&filters.include) {
            if in_builder.add_line(None, line).is_ok() {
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
            excludes,
            includes,
            has_exclude_negations,
            min_bytes,
            max_bytes,
            min_mtime_sec,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.excludes.is_none()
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

    /// Returns `true` if user exclude patterns contain `!` negations (meaning excluded
    /// directories must descend instead of pruning children that may be re-included).
    pub fn has_exclude_negations(&self) -> bool {
        self.has_exclude_negations
    }

    fn is_any_ancestor_dir_excluded(ex: &ignore::gitignore::Gitignore, rel: &str) -> bool {
        let mut idx = 0;
        while let Some(pos) = rel[idx..].find('/') {
            let slash = idx + pos;
            if slash > 0 && ex.matched(Path::new(&rel[..slash]), true).is_ignore() {
                return true;
            }
            idx = slash + 1;
        }
        false
    }

    /// Returns `true` if the directory `rel` and its entire subtree can be safely pruned.
    ///
    /// Evaluates the unified `excludes` `Gitignore` top-down across ancestor directories and `rel`
    /// itself (matching Desktop `Dir::prune` + `Rules::path_reason`): a `Match::Whitelist` (e.g.
    /// `!dist/` overriding preset `dist/`) returns `false` while other excluded directories like
    /// `build/`, `target/`, and `node_modules/` remain pruned.
    pub fn is_dir_excluded(&self, rel: &str) -> bool {
        let clean = rel.trim_matches('/');
        if clean.is_empty() {
            return false;
        }
        if clean.split('/').any(crate::fs_ops::is_internal_sync_name) {
            return true;
        }
        let Some(ex) = &self.excludes else {
            return false;
        };
        Self::is_any_ancestor_dir_excluded(ex, clean)
            || ex.matched(Path::new(clean), true).is_ignore()
    }

    /// Returns `true` if the file `rel` with `size` and `mtime_sec` passes all include/exclude/size/time filters.
    pub fn accepts_file(&self, rel: &str, size: u64, mtime_sec: i64) -> bool {
        let clean = rel.trim_start_matches('/');
        if clean.split('/').any(crate::fs_ops::is_internal_sync_name) {
            return false;
        }
        let p = Path::new(clean);
        if let Some(ex) = &self.excludes {
            // Evaluate ancestor directories top-down before the leaf file so directory excludes
            // (including later rules like `!secret/keep.txt\nsecret/`) match Desktop's
            // `Rules::path_reason` and top-down traversal 100%.
            if Self::is_any_ancestor_dir_excluded(ex, clean) || ex.matched(p, false).is_ignore() {
                return false;
            }
        }
        if let Some(inc) = &self.includes {
            // Check exact leaf match first (supporting `docs/\n!docs/secret.txt`), then fall back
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
    raw.lines().filter(|line| {
        let trimmed = line.trim();
        !trimmed.is_empty() && !trimmed.starts_with('#')
    })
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

    pub fn pair_file_path(
        history_dir: &Path,
        scope_id: &str,
        left_root: &str,
        right_root: &str,
    ) -> PathBuf {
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

    pub fn stamp_matches(
        saved: &HistoryStamp,
        size: u64,
        mtime_sec: i64,
        is_dir: bool,
        tol_sec: i64,
    ) -> bool {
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
        filters.exclude = "*.bak\nsecret/".into();
        filters.include = "*.txt\n*.md".into();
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
    fn filter_matcher_supports_brace_globs_literal_commas_preset_negation_and_os_icase() {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;

        // 1. Brace globs `*.{tmp,bak}` in exclude and include must not be split on `,`.
        let mut brace_filters = Filters {
            groups: [false; GROUPS.len()],
            ..Filters::default()
        };
        brace_filters.exclude = "*.{tmp,bak}\nreports,2026/".into();
        brace_filters.include = "*.{txt,md}\nnotes,final/".into();
        let m_brace = SyncFilterMatcher::from_filters(&brace_filters, false);
        assert!(m_brace.is_dir_excluded("reports,2026"));
        assert!(!m_brace.is_dir_excluded("reports"));
        assert!(!m_brace.is_dir_excluded("2026"));
        assert!(!m_brace.accepts_file("reports,2026/a.txt", 10, now));
        assert!(m_brace.accepts_file("notes,final/a.bin", 10, now));
        assert!(m_brace.accepts_file("docs/readme.md", 10, now));
        assert!(m_brace.accepts_file("docs/readme.txt", 10, now));
        assert!(!m_brace.accepts_file("docs/cache.tmp", 10, now));
        assert!(!m_brace.accepts_file("docs/cache.bak", 10, now));
        assert!(!m_brace.accepts_file("docs/image.png", 10, now));

        // 2. User `!dist/` negation overrides enabled preset group 4 (`dist/`, `build/`, `target/`)
        //    while `build/`, `target/`, and `node_modules/` (group 2) remain pruned!
        let mut neg_filters = Filters {
            groups: [false; GROUPS.len()],
            ..Filters::default()
        };
        neg_filters.groups[2] = true; // Web & Node: node_modules/
        neg_filters.groups[4] = true; // Build outputs: target/, build/, dist/
        neg_filters.exclude = "!dist/".into();
        let m_neg = SyncFilterMatcher::from_filters(&neg_filters, false);
        assert!(m_neg.has_exclude_negations());
        assert!(!m_neg.is_dir_excluded("dist"));
        assert!(!m_neg.is_dir_excluded("dist/sub"));
        assert!(m_neg.is_dir_excluded("build"));
        assert!(m_neg.is_dir_excluded("build/nested"));
        assert!(m_neg.is_dir_excluded("target"));
        assert!(m_neg.is_dir_excluded("node_modules"));
        assert!(m_neg.accepts_file("dist/bundle.js", 10, now));
        assert!(m_neg.accepts_file("dist/sub/app.css", 10, now));
        assert!(!m_neg.accepts_file("build/out.o", 10, now));
        assert!(!m_neg.accepts_file("target/debug/bin", 10, now));
        assert!(!m_neg.accepts_file("node_modules/pkg/index.js", 10, now));

        // PortableScanFilter must not prune `dist` when `!dist/` overrides preset group 4,
        // while still pruning `build`, `target`, and `node_modules`.
        let scan_filter = crate::ignore_engine::PortableScanFilter::new(&neg_filters);
        assert!(!crate::host::ScanFilter::prune(
            &scan_filter,
            Path::new("dist")
        ));
        assert!(crate::host::ScanFilter::prune(
            &scan_filter,
            Path::new("build")
        ));
        assert!(crate::host::ScanFilter::prune(
            &scan_filter,
            Path::new("target")
        ));
        assert!(crate::host::ScanFilter::prune(
            &scan_filter,
            Path::new("node_modules")
        ));

        // 2b. Later directory exclude (`!secret/keep.txt\nsecret/`) must exclude `secret/keep.txt`
        //     top-down (matching Desktop `Rules::path_reason` and top-down pruning).
        let mut dir_override_filters = Filters {
            groups: [false; GROUPS.len()],
            ..Filters::default()
        };
        dir_override_filters.exclude = "!secret/keep.txt\nsecret/".into();
        let m_dir_override = SyncFilterMatcher::from_filters(&dir_override_filters, false);
        assert!(m_dir_override.is_dir_excluded("secret"));
        assert!(m_dir_override.is_dir_excluded("secret/sub"));
        assert!(!m_dir_override.accepts_file("secret/keep.txt", 10, now));
        assert!(!m_dir_override.accepts_file("secret/other.txt", 10, now));
        assert!(m_dir_override.accepts_file("public/keep.txt", 10, now));

        // And wildcard file negation inside an unpruned dir (`secret/*\n!secret/keep.txt`) works!
        let mut file_neg_filters = Filters {
            groups: [false; GROUPS.len()],
            ..Filters::default()
        };
        file_neg_filters.exclude = "secret/*\n!secret/keep.txt".into();
        let m_file_neg = SyncFilterMatcher::from_filters(&file_neg_filters, false);
        assert!(!m_file_neg.is_dir_excluded("secret"));
        assert!(m_file_neg.accepts_file("secret/keep.txt", 10, now));
        assert!(!m_file_neg.accepts_file("secret/other.txt", 10, now));

        // 3. OS preset group 0 is always case-insensitive even when `case_insensitive == false`,
        //    while user exclude rules remain case-sensitive.
        let mut os_filters = Filters {
            groups: [false; GROUPS.len()],
            ..Filters::default()
        };
        os_filters.groups[0] = true;
        os_filters.exclude = "secret/\n*.TMP".into();
        let m_os = SyncFilterMatcher::from_filters(&os_filters, false);
        assert!(!m_os.accepts_file(".ds_store", 10, now));
        assert!(!m_os.accepts_file("THUMBS.DB", 10, now));
        assert!(!m_os.accepts_file("Desktop.INI", 10, now));
        assert!(m_os.is_dir_excluded("#recycle"));
        assert!(m_os.is_dir_excluded("secret"));
        assert!(!m_os.is_dir_excluded("Secret"));
        assert!(m_os.accepts_file("Secret/doc.txt", 10, now));
        assert!(!m_os.accepts_file("a.TMP", 10, now));
        assert!(m_os.accepts_file("a.tmp", 10, now));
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
