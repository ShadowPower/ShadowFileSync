//! Each side has its own hierarchy of ignore files. A match protects both
//! sides of the pair, including when a mirror would otherwise delete a file.
mod docker;
mod ignore_file;
mod javascript;
mod npm;
mod prettier;
#[cfg(test)]
mod tests;
use crate::model::{Filters, GROUPS, IGNORE_FILES};
use crate::safety::MutexExt;
use anyhow::{Context, Result, ensure};
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use ignore_file::{Block, File, Spec};
use sha2::{Digest as _, Sha256};
use std::{
    io::Read,
    path::{Path, PathBuf},
    time::SystemTime,
};

use super::{Excluded, Scanner, Stamp, masks::Imported, names::Entries};

// Cache Directory Tagging Specification 1.0. Only the first 43 bytes
// identify a tag. The rest need not be UTF-8 or even start with a newline.
pub(super) const CACHE_TAG: &str = "CACHEDIR.TAG";
const CACHE_SIGNATURE: &[u8; 43] = b"Signature: 8a477f597d28d172789f06886806bc55";

pub(super) fn has_valid_cache_tag(dir: &Path) -> bool {
    let path = dir.join(CACHE_TAG);
    let Ok(mut file) = super::read_nofollow(&path) else {
        return false;
    };
    let Ok(meta) = file.metadata() else {
        return false;
    };
    if !meta.is_file() || super::special(&meta) || meta.len() < CACHE_SIGNATURE.len() as u64 {
        return false;
    }
    let mut header = [0; CACHE_SIGNATURE.len()];
    file.read_exact(&mut header).is_ok() && &header == CACHE_SIGNATURE
}

impl Scanner<'_> {
    pub(super) fn skip_cache_dir(
        &self,
        dirs: &[PathBuf; 2],
        rel: [&Path; 2],
        entries: &Entries,
    ) -> Result<bool> {
        for (side, size) in entries.cache_tag_sizes.into_iter().enumerate() {
            if size < CACHE_SIGNATURE.len() as u64 {
                continue;
            }
            let valid = self.read_step(rel[0], "读取 CACHEDIR.TAG", || {
                let mut header = [0; CACHE_SIGNATURE.len()];
                if let Some(remote) = self.state.server(side) {
                    if let Some(digest) = remote
                        .peer
                        .as_ref()
                        .and_then(|peer| peer.rule_hash(&rel[side].join(CACHE_TAG)))
                    {
                        return Ok(<[u8; 32]>::from(Sha256::digest(CACHE_SIGNATURE)) == digest);
                    }
                    remote.read_marker_prefix(
                        rel[side],
                        CACHE_TAG,
                        size,
                        &mut header,
                        self.progress,
                    )?;
                } else {
                    let path = dirs[side].join(CACHE_TAG);
                    let mut file = super::read_nofollow(&path)
                        .with_context(|| format!("无法打开 {}", path.display()))?;
                    let meta = file.metadata()?;
                    ensure!(
                        meta.is_file() && !super::special(&meta),
                        "缓存标记类型已改变：{}",
                        path.display()
                    );
                    file.read_exact(&mut header)?;
                }
                Ok(&header == CACHE_SIGNATURE)
            })?;
            match valid {
                Some(false) => continue,
                None => return Ok(true), // read_step recorded the skipped directory.
                Some(true) => {
                    let label = if side == 0 { "左" } else { "右" };
                    self.excluded.lock_ok().push(Excluded {
                        scan_error: false,
                        descended: false,
                        pair: self.pair,
                        path: rel[0].to_owned(),
                        reason: format!("{label}侧 CACHEDIR.TAG 缓存目录").into(),
                        can_include: false,
                    });
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
}

#[derive(Clone)]
pub(super) struct Rules {
    exclude: Gitignore,
    include: Gitignore,
    names: Vec<Spec>,
    pub check_tags: bool,
    now: SystemTime,
    filters: Filters,
    pub imported: Vec<Imported>,
}

#[derive(Clone, Default)]
pub(super) struct Layer(Option<std::sync::Arc<IgnoreFiles>>);

struct IgnoreFiles {
    parent: Layer,
    files: [Vec<std::sync::Arc<File>>; 2],
    has_files: [bool; 2],
    both_identical: bool,
}

/// Remote walks keep directory entries visible. Pruning only avoids a
/// speculative listing of their children. The controller still applies both
/// rule trees, including name collisions and exceptions from either side.
#[derive(Clone)]
pub(crate) struct PeerFilter {
    rules: std::sync::Arc<Rules>,
    layer: Layer,
    cached: bool,
}

impl PeerFilter {
    pub fn new(filters: &Filters) -> Result<Self> {
        Ok(Self {
            rules: std::sync::Arc::new(Rules::new(filters, SystemTime::now())?),
            layer: Layer::default(),
            cached: false,
        })
    }
    pub fn read_limit(&self, name: &str, size: u64) -> Option<usize> {
        if name == CACHE_TAG && self.rules.check_tags && size >= CACHE_SIGNATURE.len() as u64 {
            Some(CACHE_SIGNATURE.len())
        } else if size <= 2 * 1024 * 1024 && self.rules.names.iter().any(|s| s.name == name) {
            Some(size as usize)
        } else {
            None
        }
    }
    pub fn add(&mut self, base: &Path, name: &str, bytes: &[u8]) {
        if name == CACHE_TAG {
            self.cached = bytes == CACHE_SIGNATURE;
        } else if let Some(spec) = self.rules.names.iter().find(|s| s.name == name)
            && let Ok(file) = spec.compile(base, bytes)
        {
            self.layer = Layer(Some(std::sync::Arc::new(IgnoreFiles {
                parent: self.layer.clone(),
                files: [vec![std::sync::Arc::new(file)], Vec::new()],
                has_files: [true, false],
                both_identical: false,
            })));
        }
    }
    pub fn prune(&self, path: &Path) -> bool {
        self.cached
            || internal(path)
            || self.rules.exclude.matched(path, true).is_ignore()
            || self
                .layer
                .reason(path, true, 0)
                .is_ok_and(|b| b.is_some_and(|b| !b.descend))
    }
}

fn patterns(lines: &str, groups: &[bool]) -> Result<Gitignore> {
    let mut builder = GitignoreBuilder::new(".");
    builder.allow_unclosed_class(false);
    for (i, ((_, _, rules), enabled)) in GROUPS.iter().zip(groups).enumerate() {
        if *enabled {
            // Windows system names vary by volume. Keep user globs case-sensitive.
            builder.case_insensitive(i == 0)?;
            for line in rules.lines() {
                builder.add_line(None, line)?;
            }
        }
    }
    builder.case_insensitive(false)?;
    for line in lines.lines() {
        builder.add_line(None, line)?;
    }
    Ok(builder.build()?)
}
impl Rules {
    pub fn new(f: &Filters, now: SystemTime) -> Result<Self> {
        ensure!(f.max_kb == 0 || f.min_kb <= f.max_kb, "大小下限超过上限");
        ensure!(
            f.legacy_ignores.is_empty(),
            "{} {}",
            crate::i18n::tr("旧任务含不支持的忽略文件，请在过滤设置中核对并移除。"),
            f.legacy_ignores
        );
        let names = IGNORE_FILES
            .into_iter()
            .zip(f.ignores)
            .filter(|(_, enabled)| *enabled)
            .map(|((name, syntax), _)| Spec::new(name, syntax))
            .collect();
        Ok(Self {
            imported: Vec::new(),
            exclude: patterns(&f.exclude, &f.groups)?,
            include: patterns(&f.include, &[])?,
            names,
            check_tags: f.cache_tag,
            now,
            filters: f.clone(),
        })
    }

    // Matchers contain compiled regular expressions. Compile global filters
    // once per pass and discard only the preceding pair's extra conditions.
    pub fn global(job: &super::Job, at: crate::paths::Instant) -> Result<Self> {
        let mut rules = Self::new(&job.filters, at.into())?;
        if let Some(masks) = job.global_filter() {
            rules.imported.push(Imported::compile(masks, at)?);
        }
        Ok(rules)
    }
    pub fn set_pair(
        &mut self,
        job: &super::Job,
        pair: usize,
        at: crate::paths::Instant,
    ) -> Result<()> {
        self.imported
            .truncate(usize::from(job.global_filter().is_some()));
        let local = &job.pairs[pair].local;
        for masks in local.masks.iter().chain(&local.extra_masks) {
            self.imported.push(Imported::compile(masks, at)?);
        }
        Ok(())
    }

    pub fn layer(
        &self,
        parent: Layer,
        dirs: &[std::path::PathBuf; 2],
        paths: [&Path; 2],
        entries: &Entries,
        state: &super::PairState,
        progress: &super::Progress,
    ) -> Result<Layer> {
        let mut files: [Vec<std::sync::Arc<File>>; 2] = [Vec::new(), Vec::new()];
        let same_paths = paths[0] == paths[1];
        for spec in &self.names {
            let name = spec.name;
            let first = usize::from(state.server(0).is_some_and(|r| r.peer.is_some()));
            let mut loaded: Option<(Vec<u8>, std::sync::Arc<File>)> = None;
            for side in [first, 1 - first] {
                // A followed Drive alias can itself supply the rules. Resolve
                // it before filtering siblings and abort on a missing target.
                let follow = state
                    .server(side)
                    .is_some_and(|remote| remote.address.shortcuts);
                if let Some(listed) =
                    entries.ignore_file_key(name, &spec.canonical_key, side, follow)?
                {
                    let rel = paths[side];
                    let file = rel.join(name);
                    let mut bytes = Vec::new();
                    if let Some(peer) = state.server(side).and_then(|r| r.peer.as_ref())
                        && let Some(hash) = peer.rule_hash(&file)
                    {
                        if let Some((data, compiled)) = &loaded
                            && data.len() as u64 == listed.size
                            && <[u8; 32]>::from(Sha256::digest(data)) == hash
                        {
                            files[side].push(compiled.clone());
                            continue;
                        }
                        let local = state
                            .server(1 - side)
                            .is_none()
                            .then_some(state.roots[1 - side].as_path());
                        bytes = peer.rule_bytes(&file, listed, hash, local, progress)?;
                    } else if let Some(remote) = state.server(side) {
                        let stamp = remote.stat(&file)?.context("远程忽略文件已改变")?;
                        if listed.extra().link.is_some() && stamp.dir {
                            continue;
                        }
                        ensure!(
                            !stamp.dir && stamp.extra().link.is_none(),
                            "远程忽略文件类型已改变"
                        );
                        ensure!(stamp.size <= 16 * 1024 * 1024, "远程忽略文件过大");
                        bytes.reserve(stamp.size as usize);
                        remote.download(&file, &mut bytes, stamp.size, progress)?;
                    } else {
                        let path = dirs[side].join(name);
                        let input = super::read_nofollow(&path)
                            .with_context(|| format!("无法打开 {}", path.display()))?;
                        let meta = input.metadata()?;
                        ensure!(
                            meta.is_file() && !super::special(&meta),
                            "忽略文件类型已改变：{}",
                            path.display()
                        );
                        input.take(16 * 1024 * 1024 + 1).read_to_end(&mut bytes)?;
                        ensure!(
                            bytes.len() <= 16 * 1024 * 1024,
                            "忽略文件过大：{}",
                            path.display()
                        );
                    }
                    if side != first
                        && same_paths
                        && let Some((ref left_bytes, ref left_compiled)) = loaded
                        && *left_bytes == bytes
                    {
                        files[side].push(std::sync::Arc::clone(left_compiled));
                        continue;
                    }
                    let compiled =
                        std::sync::Arc::new(spec.compile(rel, &bytes).with_context(|| {
                            format!(
                                "无法解析{}侧 {}",
                                if side == 0 { "左" } else { "右" },
                                file.display()
                            )
                        })?);
                    if side == first && same_paths {
                        loaded = Some((bytes, std::sync::Arc::clone(&compiled)));
                    }
                    files[side].push(compiled);
                }
            }
        }
        if files.iter().all(Vec::is_empty) {
            Ok(parent)
        } else {
            let has_files = [
                !files[0].is_empty() || parent.has_files(0),
                !files[1].is_empty() || parent.has_files(1),
            ];
            let both_identical = parent.both_identical()
                && files[0].len() == files[1].len()
                && files[0]
                    .iter()
                    .zip(&files[1])
                    .all(|(a, b)| std::sync::Arc::ptr_eq(a, b));
            Ok(Layer(Some(std::sync::Arc::new(IgnoreFiles {
                parent,
                files,
                has_files,
                both_identical,
            }))))
        }
    }

    pub(super) fn excludes_dir(&self, rel: &Path) -> bool {
        if internal(rel) {
            return true;
        }
        if !self.imported.is_empty() {
            let norm = super::masks::normalize(rel);
            if self
                .imported
                .iter()
                .any(|rule| rule.excluded_normalized(&norm, true))
            {
                return true;
            }
        }
        self.exclude.matched(rel, true).is_ignore()
    }

    pub fn allows_dir(&self, rel: &Path) -> bool {
        self.filters.days == 0
            && self.filters.min_kb == 0
            && self.filters.max_kb == 0
            && (self.include.is_empty()
                || self
                    .include
                    .matched_path_or_any_parents(rel, true)
                    .is_ignore())
            && (self.imported.is_empty() || {
                if self.imported.iter().any(Imported::has_limits) {
                    false
                } else {
                    let norm = super::masks::normalize(rel);
                    self.imported
                        .iter()
                        .all(|rule| rule.allows_dir_normalized(&norm))
                }
            })
    }

    pub fn path_reason(
        &self,
        layer: &Layer,
        paths: [&Path; 2],
        sides: &[Option<Stamp>; 2],
    ) -> Result<Option<Block>> {
        let both_identical = layer.both_identical();
        let mut visit = None;
        for (i, rel) in paths.into_iter().enumerate() {
            if i == 1 && (std::ptr::eq(paths[0], rel) || paths[0] == rel) {
                break;
            }
            if internal(rel) {
                return Ok(Some(Block::prune("内部数据或暂存文件")));
            }
            let norm = (!self.imported.is_empty()).then(|| super::masks::normalize(rel));
            for is_dir in [false, true] {
                if !sides.iter().flatten().any(|m| m.dir == is_dir) {
                    continue;
                }
                if let Some(norm) = &norm
                    && self
                        .imported
                        .iter()
                        .any(|rule| rule.excluded_normalized(norm, is_dir))
                {
                    return Ok(Some(Block::prune("FreeFileSync 路径过滤规则")));
                }
                if let ignore::Match::Ignore(glob) = self.exclude.matched(rel, is_dir) {
                    return Ok(Some(Block::prune(format!(
                        "排除规则   {}",
                        glob.original()
                    ))));
                }
                for side in 0..2 {
                    if let Some(block) = layer.reason(rel, is_dir, side)? {
                        if !block.descend {
                            return Ok(Some(block));
                        }
                        visit = Some(block);
                    }
                    if side == 0 && both_identical {
                        break;
                    }
                }
                if !is_dir
                    && !self.include.is_empty()
                    && !self
                        .include
                        .matched_path_or_any_parents(rel, false)
                        .is_ignore()
                {
                    return Ok(Some(Block::prune("未匹配包含规则")));
                }
            }
        }
        Ok(visit)
    }

    pub fn limit_reason(&self, sides: &[Option<Stamp>; 2]) -> Option<String> {
        if self.imported.is_empty()
            && self.filters.days == 0
            && self.filters.min_kb == 0
            && self.filters.max_kb == 0
        {
            return None;
        }
        // One side must satisfy all imported limits. A native limit
        // protects the pair when either side fails it.
        if !self.imported.is_empty()
            && !sides.iter().flatten().any(|m| m.dir)
            && !sides
                .iter()
                .flatten()
                .any(|m| self.imported.iter().all(|rule| rule.matches_limits(m)))
        {
            return Some("两侧均未满足 FreeFileSync 大小和日期条件".into());
        }
        for m in sides.iter().flatten().filter(|m| !m.dir) {
            let f = &self.filters;
            if m.extra().link.is_none()
                && (m.size < f.min_kb.saturating_mul(1024)
                    || (f.max_kb != 0 && m.size > f.max_kb.saturating_mul(1024)))
            {
                return Some("超出文件大小范围".into());
            }
            if f.days != 0
                && self
                    .now
                    .duration_since(m.modified)
                    .unwrap_or_default()
                    .as_secs()
                    > f.days as u64 * 86400
            {
                return Some("超出修改日期范围".into());
            }
        }
        None
    }
}

pub(super) fn internal(rel: &Path) -> bool {
    rel.file_name()
        .is_some_and(|s| s.eq_ignore_ascii_case(".shadowfilesync"))
        || rel.extension().is_some_and(|s| {
            ["ffs_db", "ffs_lock", "ffs_tmp", "sfs_tmp"]
                .iter()
                .any(|ext| s.eq_ignore_ascii_case(ext))
        })
}
