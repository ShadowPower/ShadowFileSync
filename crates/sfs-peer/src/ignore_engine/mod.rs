//! Portable ignore-file (`.gitignore`, `.ignore`, `.rgignore`, `.dockerignore`, `.npmignore`,
//! `.prettierignore`, `.eslintignore`) and `CACHEDIR.TAG` filtering engine shared across Android,
//! standalone peers, and cross-device sync previews.
mod docker;
mod javascript;
mod npm;
mod prettier;

use crate::host::ScanFilter;
use crate::platform::open_read_with_meta;
use crate::sync_config::SyncFilterMatcher;
use anyhow::{Context, Result};
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use sfs_protocol::types::{Filters, IGNORE_FILES, IgnoreFormat, canonical_name};
use sha2::{Digest as _, Sha256};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::Path;
use std::sync::Arc;

/// Cache Directory Tagging Specification 1.0 marker filename.
pub const CACHE_TAG: &str = "CACHEDIR.TAG";
/// Exact 43-byte prefix required by Cache Directory Tagging Specification 1.0.
pub const CACHE_SIGNATURE: &[u8; 43] = b"Signature: 8a477f597d28d172789f06886806bc55";
/// Maximum size of a single ignore file read during scan/sync (2 MiB, matching desktop).
pub const MAX_IGNORE_FILE_BYTES: u64 = 2 * 1024 * 1024;

pub fn cache_signature_sha256() -> [u8; 32] {
    Sha256::digest(CACHE_SIGNATURE).into()
}

pub fn is_valid_cache_tag_bytes(bytes: &[u8]) -> bool {
    bytes.len() >= CACHE_SIGNATURE.len() && &bytes[..CACHE_SIGNATURE.len()] == CACHE_SIGNATURE
}

/// Result of inspecting `dir/CACHEDIR.TAG`.
pub enum CacheTagCheck {
    AbsentOrInvalid,
    Valid,
    ReadError(String),
}

/// Symlink-safe check for a valid `CACHEDIR.TAG` file directly inside `dir`.
pub fn check_cache_tag_in_dir(dir: &Path) -> CacheTagCheck {
    let path = dir.join(CACHE_TAG);
    let meta = match fs::symlink_metadata(&path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return CacheTagCheck::AbsentOrInvalid;
        }
        Err(e) => return CacheTagCheck::ReadError(format!("无法读取 CACHEDIR.TAG 属性：{e}")),
    };
    if !meta.file_type().is_file() || meta.len() < CACHE_SIGNATURE.len() as u64 {
        return CacheTagCheck::AbsentOrInvalid;
    }
    let (mut f, opened) = match open_read_with_meta(&path) {
        Ok(pair) => pair,
        Err(e) => return CacheTagCheck::ReadError(format!("无法读取 CACHEDIR.TAG：{e:#}")),
    };
    if !opened.is_file() || opened.len() < CACHE_SIGNATURE.len() as u64 {
        return CacheTagCheck::AbsentOrInvalid;
    }
    let mut header = [0u8; CACHE_SIGNATURE.len()];
    match f.read_exact(&mut header) {
        Ok(()) => {
            if &header == CACHE_SIGNATURE {
                CacheTagCheck::Valid
            } else {
                CacheTagCheck::AbsentOrInvalid
            }
        }
        Err(e) => CacheTagCheck::ReadError(format!("读取 CACHEDIR.TAG 内容失败：{e}")),
    }
}

#[allow(dead_code)]
pub(super) enum Decision<'a> {
    None,
    Include,
    Exclude(Cow<'a, str>),
    /// Directory itself is ignored, but a descendant negation rule may re-include files inside it.
    Descend(&'a str),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IgnoreMatch {
    /// Not excluded by any ignore rule.
    None,
    /// Excluded; if this is a directory, its entire subtree can be pruned safely.
    ExcludedPrune,
    /// Directory itself is excluded, but a negation rule might re-include descendants.
    ExcludedDescend,
}

enum Matcher {
    Git(gix_ignore::Search),
    Rg(Gitignore),
    Docker(docker::Rules),
    Npm(npm::Rules),
    NodeIgnore(prettier::Rules),
}

pub struct CompiledIgnoreFile {
    name: &'static str,
    format: IgnoreFormat,
    /// Normalized slash-separated directory prefix relative to sync root (`""` for root).
    base_rel: String,
    /// Pre-split canonicalized segments of `base_rel` for fast case-insensitive/NFC prefix matching.
    base_canon_segments: Vec<String>,
    matcher: Matcher,
}

impl CompiledIgnoreFile {
    pub fn compile(
        base_rel: &str,
        name: &'static str,
        format: IgnoreFormat,
        bytes: &[u8],
    ) -> Result<Self> {
        let text = std::str::from_utf8(bytes)
            .with_context(|| format!("忽略文件 {name} 不是有效 UTF-8"))?
            .trim_start_matches('\u{feff}');
        let matcher = match format {
            IgnoreFormat::Git => {
                let mut search = gix_ignore::Search::default();
                search.add_patterns_buffer(text.as_bytes(), name, None, Default::default())?;
                Matcher::Git(search)
            }
            IgnoreFormat::Ignore | IgnoreFormat::Ripgrep => {
                let mut builder = GitignoreBuilder::new(".");
                for (i, line) in text.lines().enumerate() {
                    builder
                        .add_line(None, line)
                        .with_context(|| format!("{name} 第 {} 行无效", i + 1))?;
                }
                Matcher::Rg(builder.build()?)
            }
            IgnoreFormat::Docker => Matcher::Docker(docker::Rules::compile(text)?),
            IgnoreFormat::Npm => Matcher::Npm(npm::Rules::compile(text)?),
            IgnoreFormat::Prettier | IgnoreFormat::Eslint => {
                Matcher::NodeIgnore(prettier::Rules::compile(text)?)
            }
        };
        let norm_base = base_rel.trim_matches('/').replace('\\', "/");
        let base_canon_segments = if norm_base.is_empty() {
            Vec::new()
        } else {
            norm_base.split('/').map(canonical_name).collect()
        };
        Ok(Self {
            name,
            format,
            base_rel: norm_base,
            base_canon_segments,
            matcher,
        })
    }

    fn relative_to_base<'a>(&self, rel: &'a str, case_insensitive: bool) -> Option<&'a str> {
        let rel = rel.trim_matches('/');
        if self.base_rel.is_empty() {
            return Some(rel);
        }
        if let Some(rest) = rel.strip_prefix(self.base_rel.as_str()) {
            return if rest.is_empty() {
                Some("")
            } else {
                rest.strip_prefix('/')
            };
        }
        if !case_insensitive {
            return None;
        }
        // Cross-OS case-insensitive / NFC segment comparison while preserving original slice casing.
        let mut rest = rel;
        for expected in &self.base_canon_segments {
            let (seg, tail) = match rest.split_once('/') {
                Some((s, t)) => (s, t),
                None => return (canonical_name(rest) == *expected).then_some(""),
            };
            if canonical_name(seg) != *expected {
                return None;
            }
            rest = tail;
        }
        Some(rest)
    }

    fn decide(&self, rel: &str, is_dir: bool, case_insensitive: bool) -> Decision<'_> {
        let Some(sub) = self.relative_to_base(rel, case_insensitive) else {
            return Decision::None;
        };
        if sub.is_empty() {
            return Decision::None;
        }
        match &self.matcher {
            Matcher::Git(search) => {
                use gix_ignore::glob::pattern::Case;
                match search.pattern_matching_relative_path(
                    sub.into(),
                    Some(is_dir),
                    Case::Sensitive,
                ) {
                    None => Decision::None,
                    Some(m) if m.pattern.is_negative() => Decision::Include,
                    Some(m) => Decision::Exclude(m.pattern.to_string().into()),
                }
            }
            Matcher::Rg(rules) => match rules.matched(Path::new(sub), is_dir) {
                ignore::Match::None => Decision::None,
                ignore::Match::Whitelist(_) => Decision::Include,
                ignore::Match::Ignore(glob) => Decision::Exclude(glob.original().into()),
            },
            Matcher::Docker(rules) => rules.decision(sub, is_dir),
            Matcher::Npm(rules) => rules.decision(sub, is_dir).unwrap_or(Decision::None),
            Matcher::NodeIgnore(rules) => rules.decision(sub, is_dir),
        }
    }
}

/// Enabled ignore-file lookup derived from `Filters`.
#[derive(Clone, Debug)]
pub struct EnabledIgnores {
    pub specs: Vec<(&'static str, IgnoreFormat)>,
    pub cache_tag: bool,
}

impl EnabledIgnores {
    pub fn from_filters(filters: &Filters) -> Self {
        let specs = IGNORE_FILES
            .iter()
            .zip(filters.ignores)
            .filter_map(|(&spec, enabled)| enabled.then_some(spec))
            .collect();
        Self {
            specs,
            cache_tag: filters.cache_tag,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.specs.is_empty() && !self.cache_tag
    }

    pub fn lookup_ignore(&self, name: &str) -> Option<(&'static str, IgnoreFormat)> {
        self.specs.iter().copied().find(|&(n, _)| n == name)
    }
}

/// Parent-linked persistent ignore layer used during directory walks so child ignore files
/// inherit all ancestor/root ignore rules (matching ripgrep `.rgignore > .ignore > .gitignore`
/// precedence and `Decision::Descend` semantics without ever dropping parent layers).
pub struct WalkIgnoreLayer {
    parent: Option<Arc<WalkIgnoreLayer>>,
    files: Vec<Arc<CompiledIgnoreFile>>,
    case_insensitive: bool,
}

impl WalkIgnoreLayer {
    pub fn extend(
        parent: Option<Arc<WalkIgnoreLayer>>,
        files: Vec<Arc<CompiledIgnoreFile>>,
        case_insensitive: bool,
    ) -> Arc<Self> {
        Arc::new(Self {
            parent,
            files,
            case_insensitive,
        })
    }

    /// Returns `true` ONLY when `rel` (a directory) can be safely pruned (its entire subtree is
    /// excluded and no negation rule can re-include a descendant).
    pub fn should_prune_dir(&self, rel: &str) -> bool {
        let mut current = Some(self);
        let mut priority = 0u8;
        let mut ripgrep_excluded = false;
        let mut decided: Vec<&str> = Vec::new();
        while let Some(node) = current {
            current = node.parent.as_deref();
            for file in node.files.iter().rev() {
                let rank: u8 = match file.format {
                    IgnoreFormat::Ripgrep => 3,
                    IgnoreFormat::Ignore => 2,
                    IgnoreFormat::Git => 1,
                    _ => 0,
                };
                if rank != 0 && rank <= priority {
                    continue;
                }
                if rank == 0 && decided.contains(&file.name) {
                    continue;
                }
                match file.decide(rel, true, self.case_insensitive) {
                    Decision::None => continue,
                    Decision::Descend(_) => {
                        // Independent format needs descent; record decided for this format only
                        // so parent rules of the same format don't override it, while other
                        // formats and ripgrep exclusions can still prune.
                        if rank == 0 {
                            decided.push(file.name);
                        }
                    }
                    Decision::Exclude(_) if rank == 0 => return true,
                    Decision::Exclude(_) => {
                        ripgrep_excluded = true;
                        priority = rank;
                    }
                    Decision::Include if rank != 0 => {
                        ripgrep_excluded = false;
                        priority = rank;
                    }
                    Decision::Include => {
                        decided.push(file.name);
                    }
                }
            }
        }
        ripgrep_excluded
    }
}

fn canonicalize_dir_key<'a>(dir_rel: &'a str, case_insensitive: bool) -> Cow<'a, str> {
    let trimmed = dir_rel.trim_matches('/');
    if !case_insensitive && !trimmed.contains('\\') {
        return Cow::Borrowed(trimmed);
    }
    let clean = trimmed.replace('\\', "/");
    if !case_insensitive {
        return Cow::Owned(clean);
    }
    if clean.is_empty() {
        return Cow::Borrowed("");
    }
    Cow::Owned(
        clean
            .split('/')
            .map(canonical_name)
            .collect::<Vec<_>>()
            .join("/"),
    )
}

/// Hierarchical ignore-rule & `CACHEDIR.TAG` tree for one side.
#[derive(Default)]
pub struct IgnoreRuleTree {
    /// Canonical directory relative path (`""` for root, `"a/b"` for subdir) -> compiled ignore files.
    by_dir: HashMap<String, Vec<Arc<CompiledIgnoreFile>>>,
    /// Canonical directory relative paths that contain a valid `CACHEDIR.TAG`.
    cache_tagged_dirs: HashSet<String>,
    case_insensitive: bool,
    root_only_ignores: bool,
}

impl IgnoreRuleTree {
    pub fn new(case_insensitive: bool) -> Self {
        Self {
            by_dir: HashMap::new(),
            cache_tagged_dirs: HashSet::new(),
            case_insensitive,
            root_only_ignores: true,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.by_dir.is_empty() && self.cache_tagged_dirs.is_empty()
    }

    fn norm_dir<'a>(&self, dir_rel: &'a str) -> Cow<'a, str> {
        canonicalize_dir_key(dir_rel, self.case_insensitive)
    }

    pub fn mark_cache_tagged_dir(&mut self, dir_rel: &str) {
        self.cache_tagged_dirs
            .insert(self.norm_dir(dir_rel).into_owned());
    }

    pub fn add_ignore_bytes(
        &mut self,
        dir_rel: &str,
        name: &'static str,
        format: IgnoreFormat,
        bytes: &[u8],
    ) -> Result<()> {
        let base_norm = dir_rel.trim_matches('/').replace('\\', "/");
        let compiled = CompiledIgnoreFile::compile(&base_norm, name, format, bytes)?;
        let key = self.norm_dir(&base_norm).into_owned();
        if !key.is_empty() {
            self.root_only_ignores = false;
        }
        self.by_dir.entry(key).or_default().push(Arc::new(compiled));
        Ok(())
    }

    /// Returns `true` if `rel` itself (or any ancestor directory, including root `""`) is tagged
    /// with a valid `CACHEDIR.TAG`.
    pub fn is_in_cache_tagged_dir(&self, rel: &str) -> bool {
        if self.cache_tagged_dirs.is_empty() {
            return false;
        }
        if self.cache_tagged_dirs.contains("") {
            return true;
        }
        let clean = self.norm_dir(rel);
        if clean.is_empty() {
            return false;
        }
        if self.cache_tagged_dirs.contains(clean.as_ref()) {
            return true;
        }
        let mut cur = clean.as_ref();
        while let Some((parent, _)) = cur.rsplit_once('/') {
            if self.cache_tagged_dirs.contains(parent) {
                return true;
            }
            cur = parent;
        }
        false
    }

    /// Evaluate ignore files along `rel`'s ancestor chain from nearest directory up to root,
    /// matching Desktop's ripgrep precedence (`.rgignore` > `.ignore` > `.gitignore`) and
    /// independent format semantics (`.dockerignore`, `.npmignore`, `.prettierignore`, `.eslintignore`).
    pub fn match_ignore(&self, rel: &str, is_dir: bool) -> IgnoreMatch {
        if self.by_dir.is_empty() {
            return IgnoreMatch::None;
        }
        let clean_rel: Cow<'_, str> = if rel.contains('\\') {
            Cow::Owned(rel.trim_matches('/').replace('\\', "/"))
        } else {
            Cow::Borrowed(rel.trim_matches('/'))
        };
        if clean_rel.is_empty() {
            return IgnoreMatch::None;
        }

        let mut priority = 0u8;
        let mut ripgrep_excluded = false;
        let mut descend = false;
        let mut decided: Vec<&str> = Vec::new();

        let eval_files = |files: &[Arc<CompiledIgnoreFile>],
                          priority: &mut u8,
                          ripgrep_excluded: &mut bool,
                          descend: &mut bool,
                          decided: &mut Vec<&'static str>|
         -> bool {
            for file in files.iter().rev() {
                let rank: u8 = match file.format {
                    IgnoreFormat::Ripgrep => 3,
                    IgnoreFormat::Ignore => 2,
                    IgnoreFormat::Git => 1,
                    _ => 0,
                };
                if rank != 0 && rank <= *priority {
                    continue;
                }
                if rank == 0 && decided.contains(&file.name) {
                    continue;
                }
                match file.decide(&clean_rel, is_dir, self.case_insensitive) {
                    Decision::None => continue,
                    Decision::Descend(_) => {
                        if rank == 0 {
                            decided.push(file.name);
                        }
                        *descend = true;
                    }
                    Decision::Exclude(_) if rank == 0 => {
                        return true;
                    }
                    Decision::Exclude(_) => {
                        *ripgrep_excluded = true;
                        *priority = rank;
                    }
                    Decision::Include if rank != 0 => {
                        *ripgrep_excluded = false;
                        *priority = rank;
                    }
                    Decision::Include => {
                        decided.push(file.name);
                    }
                }
            }
            false
        };

        if self.root_only_ignores {
            if let Some(files) = self.by_dir.get("")
                && eval_files(
                    files,
                    &mut priority,
                    &mut ripgrep_excluded,
                    &mut descend,
                    &mut decided,
                )
            {
                return IgnoreMatch::ExcludedPrune;
            }
        } else {
            // Walk parent directories from nearest up to root "" without allocating Vec<String>.
            let parent_slice = match clean_rel.rsplit_once('/') {
                Some((p, _)) => p,
                None => "",
            };
            let norm_parent = self.norm_dir(parent_slice);
            let mut cur = norm_parent.as_ref();
            loop {
                if let Some(files) = self.by_dir.get(cur)
                    && eval_files(
                        files,
                        &mut priority,
                        &mut ripgrep_excluded,
                        &mut descend,
                        &mut decided,
                    )
                {
                    return IgnoreMatch::ExcludedPrune;
                }
                if cur.is_empty() {
                    break;
                }
                cur = match cur.rsplit_once('/') {
                    Some((p, _)) => p,
                    None => "",
                };
            }
        }

        if ripgrep_excluded {
            IgnoreMatch::ExcludedPrune
        } else if descend {
            IgnoreMatch::ExcludedDescend
        } else {
            IgnoreMatch::None
        }
    }

    /// Evaluate `rel` including all of its ancestor directories (top-down), matching Git/ripgrep/
    /// Prettier semantics where an ignored parent directory (e.g. `build/`) excludes every
    /// descendant (`build/app.exe`) unless an independent format marks `ExcludedDescend`.
    pub fn classify_with_ancestors(&self, rel: &str, is_dir: bool) -> IgnoreMatch {
        if self.is_in_cache_tagged_dir(rel) {
            return IgnoreMatch::ExcludedPrune;
        }
        if self.by_dir.is_empty() {
            return IgnoreMatch::None;
        }
        let clean: Cow<'_, str> = if rel.contains('\\') {
            Cow::Owned(rel.trim_matches('/').replace('\\', "/"))
        } else {
            Cow::Borrowed(rel.trim_matches('/'))
        };
        if clean.is_empty() {
            return IgnoreMatch::None;
        }
        // Check ancestor directory prefixes top-down (`"a"`, `"a/b"`, ...).
        for (idx, b) in clean.as_bytes().iter().enumerate() {
            if *b == b'/' {
                let anc = &clean[..idx];
                if self.match_ignore(anc, true) == IgnoreMatch::ExcludedPrune {
                    return IgnoreMatch::ExcludedPrune;
                }
            }
        }
        self.match_ignore(&clean, is_dir)
    }

    /// Returns `true` if `rel` is excluded either by `CACHEDIR.TAG`, by an excluded ancestor
    /// directory, or by any active ignore file.
    pub fn is_excluded(&self, rel: &str, is_dir: bool) -> bool {
        match self.classify_with_ancestors(rel, is_dir) {
            IgnoreMatch::None => false,
            IgnoreMatch::ExcludedPrune => true,
            IgnoreMatch::ExcludedDescend => !is_dir,
        }
    }
}

/// Server-side streaming `ScanFilter` implementation used by `DefaultPeerHost` (Android & tests)
/// so remote `ScanTree` prunes excluded, `.gitignore`'d, and `CACHEDIR.TAG` directories at scan time.
#[derive(Clone)]
pub struct PortableScanFilter {
    static_matcher: Arc<SyncFilterMatcher>,
    enabled: Arc<EnabledIgnores>,
    layer: Option<Arc<WalkIgnoreLayer>>,
    case_insensitive: bool,
    cached: bool,
}

impl PortableScanFilter {
    pub fn new(filters: &Filters) -> Self {
        // Keep server-side scan pruning case-sensitive (matching Desktop `PeerFilter`) so a
        // case-sensitive macOS APFS or Android internal-storage volume can never over-prune
        // relative to a case-sensitive controller and cause false Mirror deletions!
        let case_insensitive = false;
        Self {
            static_matcher: Arc::new(SyncFilterMatcher::from_filters(filters, case_insensitive)),
            enabled: Arc::new(EnabledIgnores::from_filters(filters)),
            layer: None,
            case_insensitive,
            cached: false,
        }
    }

    fn is_ignored_dir(&self, rel: &str) -> bool {
        if self.cached {
            return true;
        }
        if rel.split('/').any(crate::fs_ops::is_internal_sync_name) {
            return true;
        }
        if self.static_matcher.is_dir_excluded(rel) {
            return true;
        }
        self.layer.as_ref().is_some_and(|l| l.should_prune_dir(rel))
    }
}

impl ScanFilter for PortableScanFilter {
    fn clone_box(&self) -> Box<dyn ScanFilter> {
        Box::new(self.clone())
    }

    fn read_limit(&self, name: &str, size: u64) -> Option<usize> {
        if name == CACHE_TAG && self.enabled.cache_tag && size >= CACHE_SIGNATURE.len() as u64 {
            Some(CACHE_SIGNATURE.len())
        } else if size <= MAX_IGNORE_FILE_BYTES && self.enabled.lookup_ignore(name).is_some() {
            Some(size as usize)
        } else {
            None
        }
    }

    fn add(&mut self, base: &Path, name: &str, bytes: &[u8]) {
        if name == CACHE_TAG {
            if is_valid_cache_tag_bytes(bytes) {
                self.cached = true;
            }
            return;
        }
        let Some((spec_name, format)) = self.enabled.lookup_ignore(name) else {
            return;
        };
        let base_rel = base.to_string_lossy().replace('\\', "/");
        if let Ok(compiled) = CompiledIgnoreFile::compile(&base_rel, spec_name, format, bytes) {
            self.layer = Some(WalkIgnoreLayer::extend(
                self.layer.clone(),
                vec![Arc::new(compiled)],
                self.case_insensitive,
            ));
        }
    }

    fn prune(&self, rel: &Path) -> bool {
        if self.cached {
            return true;
        }
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        self.is_ignored_dir(rel_str.trim_matches('/'))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gitignore_rgignore_dockerignore_and_cache_tag_work_end_to_end() {
        let mut tree = IgnoreRuleTree::new(false);
        tree.add_ignore_bytes(
            "",
            ".gitignore",
            IgnoreFormat::Git,
            b"*.log\nbuild/\n!important.log\n",
        )
        .unwrap();
        tree.add_ignore_bytes("", ".rgignore", IgnoreFormat::Ripgrep, b"!build/\n*.tmp\n")
            .unwrap();
        tree.add_ignore_bytes(
            "",
            ".dockerignore",
            IgnoreFormat::Docker,
            b"secrets/**\n!secrets/public.txt\n",
        )
        .unwrap();
        tree.mark_cache_tagged_dir("app/cache");

        assert!(tree.is_excluded("debug.log", false));
        assert!(!tree.is_excluded("important.log", false));
        // .rgignore overrides .gitignore for build/
        assert!(!tree.is_excluded("build", true));
        assert!(!tree.is_excluded("build/out.txt", false));
        assert!(tree.is_excluded("scratch.tmp", false));
        // .dockerignore excludes secrets/private.key but re-includes secrets/public.txt
        assert!(tree.is_excluded("secrets/private.key", false));
        assert!(!tree.is_excluded("secrets/public.txt", false));
        // CACHEDIR.TAG protects the tagged dir and all descendants
        assert!(tree.is_excluded("app/cache", true));
        assert!(tree.is_excluded("app/cache/data.bin", false));
        assert!(!tree.is_excluded("app/main.rs", false));
    }

    #[test]
    fn ancestor_directory_ignore_excludes_descendant_files_and_case_insensitive_nested_base() {
        let mut tree = IgnoreRuleTree::new(true);
        tree.add_ignore_bytes("App", ".gitignore", IgnoreFormat::Git, b"build/\n*.bak\n")
            .unwrap();

        // Different casing on opposite side ("app" vs "App") must still match!
        assert!(tree.is_excluded("app/build", true));
        assert!(tree.is_excluded("app/build/output.bin", false));
        assert!(tree.is_excluded("app/build/nested/file.o", false));
        assert!(tree.is_excluded("app/note.bak", false));
        assert!(!tree.is_excluded("app/src/main.rs", false));
    }
}
