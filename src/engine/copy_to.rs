//! Build a short-lived, one-directional plan for a manual copy.
//! The original job, manual edits and synchronization database are untouched.
use super::*;
use crate::model::{Deletion, Pair, Protection};
use std::collections::HashSet;

#[derive(Clone)]
pub struct CopyTo {
    pub destination: String,
    pub side: usize,
    pub mixed: std::sync::Arc<HashMap<usize, usize>>,
    pub allowed: std::sync::Arc<HashMap<usize, [bool; 2]>>,
    pub relative: bool,
    pub overwrite: bool,
}

impl Default for CopyTo {
    fn default() -> Self {
        Self {
            destination: String::new(),
            side: 0,
            mixed: Default::default(),
            allowed: Default::default(),
            relative: true,
            overwrite: false,
        }
    }
}

impl CopyTo {
    pub const MIXED: usize = 2;

    pub const BOTH: usize = 3;
    fn sources(&self, id: usize) -> impl Iterator<Item = usize> + '_ {
        let allowed = self.allowed.get(&id).copied().unwrap_or([true, true]);
        (0..2).filter(move |&side| {
            allowed[side]
                && (self.side == Self::BOTH
                    || self.side == side
                    || self.side == Self::MIXED && self.mixed.get(&id) == Some(&side))
        })
    }
}

impl Plan {
    // A directly selected child takes precedence over a selected ancestor.
    // Otherwise inherit the nearest selected directory's source side.
    pub fn selected_sources(
        &self,
        ids: &[usize],
        marked: &HashSet<usize>,
        chosen: &HashMap<usize, usize>,
        preferred: usize,
    ) -> HashMap<usize, usize> {
        let mut sources = HashMap::new();
        let mut dirs = HashMap::new();
        for &id in ids.iter().filter(|id| marked.contains(id)) {
            let row = &self.rows[id];
            let preferred = chosen.get(&id).copied().unwrap_or(preferred);
            let side = if row.sides[preferred].is_some() {
                preferred
            } else {
                1 - preferred
            };
            if row.sides[side].as_ref().is_some_and(|s| s.dir) {
                // Both spellings refer to the same paired directory.
                for i in 0..2 {
                    dirs.insert((row.pair, i, row.path(i)), side);
                }
            }
            sources.insert(id, side);
        }
        if !dirs.is_empty() {
            for &id in ids.iter().filter(|id| !marked.contains(id)) {
                let row = &self.rows[id];
                for side in 0..2 {
                    if row.sides[side].is_some()
                        && row
                            .path(side)
                            .ancestors()
                            .skip(1)
                            .find_map(|a| dirs.get(&(row.pair, side, a)))
                            == Some(&side)
                    {
                        sources.insert(id, side);
                        break;
                    }
                }
            }
        }
        sources
    }

    pub fn copy_selection(&self, ids: &HashSet<usize>) -> Vec<usize> {
        let mut dirs = HashSet::new();
        for &id in ids {
            if let Some(row) = self.rows.get(id) {
                for side in 0..2 {
                    if row.sides[side].as_ref().is_some_and(|s| s.dir) {
                        dirs.insert((row.pair, side, row.path(side)));
                    }
                }
            }
        }
        self.rows
            .iter()
            .enumerate()
            .filter_map(|(id, row)| {
                let hit = ids.contains(&id)
                    || (!dirs.is_empty()
                        && (0..2).any(|side| {
                            row.sides[side].is_some()
                                && row
                                    .path(side)
                                    .ancestors()
                                    .skip(1)
                                    .any(|a| dirs.contains(&(row.pair, side, a)))
                        }));
                (hit && !row.omitted && row.diff != Diff::Ambiguous).then_some(id)
            })
            .collect()
    }

    /// Per-side eligibility for rows included via directory descent so a moved
    /// file whose other side lies outside the selected folder is not copied
    /// from the unselected side when switching source modes.
    pub fn selected_sides(
        &self,
        ids: &[usize],
        marked: &HashSet<usize>,
    ) -> HashMap<usize, [bool; 2]> {
        let mut dirs = HashSet::new();
        for &id in marked {
            if let Some(row) = self.rows.get(id) {
                for side in 0..2 {
                    if row.sides[side].as_ref().is_some_and(|s| s.dir) {
                        dirs.insert((row.pair, side, row.path(side)));
                    }
                }
            }
        }
        if dirs.is_empty() {
            return HashMap::new();
        }
        let mut allowed = HashMap::new();
        for &id in ids.iter().filter(|id| !marked.contains(id)) {
            let row = &self.rows[id];
            let mask = std::array::from_fn(|side| {
                row.sides[side].is_some()
                    && row
                        .path(side)
                        .ancestors()
                        .skip(1)
                        .any(|a| dirs.contains(&(row.pair, side, a)))
            });
            if mask != [true, true] {
                allowed.insert(id, mask);
            }
        }
        allowed
    }

    pub fn copy_totals(&self, ids: &[usize], request: &CopyTo) -> Totals {
        let mut totals = Totals::default();
        for &id in ids {
            for side in request.sources(id) {
                let Some(stamp) = &self.rows[id].sides[side] else {
                    continue;
                };
                totals.count += 1;
                totals.bytes += stamp.size;
            }
        }
        totals
    }

    #[cfg(test)]
    pub fn copy_to(&self, ids: &[usize], request: &CopyTo, p: &Progress) -> Result<Totals> {
        self.copy_selected(ids, request, p).0
    }

    // Report the refresh requirement from the exact destination used for
    // copying. A second macro expansion or symlink lookup can disagree.
    pub fn copy_selected(
        &self,
        ids: &[usize],
        request: &CopyTo,
        p: &Progress,
    ) -> (Result<Totals>, bool) {
        match self.prepare_copy(ids, request, p) {
            Ok((export, refresh)) => (export.apply(p), refresh),
            Err(error) => (Err(error), false),
        }
    }

    pub(super) fn prepare_copy(
        &self,
        ids: &[usize],
        request: &CopyTo,
        p: &Progress,
    ) -> Result<(Plan, bool)> {
        p.check()?;
        p.set_phase(Phase::Preflight);
        ensure!(
            request.side <= CopyTo::BOTH && !ids.is_empty(),
            crate::i18n::tr("请选择要复制的项目")
        );
        let at = chrono::Local::now();
        ensure!(
            !request.destination.trim().is_empty(),
            crate::i18n::tr("请选择复制目标")
        );
        // Type conflicts hide the whole directory subtree. Scan errors also
        // remove descendants from the preview. Neither should look like a
        // successful folder copy, even when the other side is readable.
        let mut incomplete = HashMap::new();
        for error in self.excluded.iter().filter(|e| e.scan_error) {
            p.check()?;
            for parent in error.path.ancestors() {
                incomplete
                    .entry((error.pair, names::key(parent)))
                    .or_insert(error);
            }
        }
        // Ambiguous entries are intentionally absent from copy_selection.
        // A parent export must not silently claim to have copied them.
        let mut ambiguous = HashSet::new();
        for row in self
            .rows
            .iter()
            .filter(|r| r.diff == Diff::Ambiguous && !r.omitted)
        {
            p.check()?;
            for side in 0..2 {
                if row.sides[side].is_some() {
                    for parent in row.path(side).ancestors().skip(1) {
                        ambiguous.insert((row.pair, side, parent));
                    }
                }
            }
        }
        for &id in ids {
            p.check()?;
            let row = self.rows.get(id).context("复制选择已失效，请重新选择")?;
            for side in request.sources(id) {
                if row.sides[side].as_ref().is_some_and(|s| s.dir) {
                    ensure!(
                        row.diff != Diff::Type,
                        "目录存在类型冲突，未扫描其内容，请单侧浏览后再复制：{}",
                        row.path(side).display()
                    );
                    ensure!(
                        !ambiguous.contains(&(row.pair, side, row.path(side))),
                        "目录包含重名冲突，无法完整复制：{}",
                        row.path(side).display()
                    );
                    if !incomplete.is_empty()
                        && let Some(error) = incomplete.get(&(row.pair, names::key(&row.rel)))
                    {
                        bail!(
                            "目录扫描不完整，未开始复制：{}：{}",
                            error.path.display(),
                            error.reason
                        );
                    }
                }
            }
        }
        let (dst, anchor) = roots::Anchor::for_access(&request.destination, at, p)?;

        ensure!(
            !roots::overlap(&dst, &self.data)
                && !dst.ancestors().any(filter::internal)
                && !self.vaults.paths().any(|v| roots::overlap(&dst, v)),
            crate::i18n::tr("复制目标不能与应用数据或版本目录重叠")
        );
        let mut peer = None;
        for (pair_id, pair) in self.pairs.iter().enumerate() {
            for (side, root) in pair.roots.iter().enumerate() {
                if pair.empty_side == Some(side) {
                    continue;
                }
                // Bind the export to the original synchronization root.
                // A lock under a child folder is invisible to another writer
                // locking the root. Treat that child as an output prefix.
                if let Ok(suffix) = dst.strip_prefix(root) {
                    peer = Some((pair_id, side, suffix));
                    continue;
                }
                ensure!(
                    !roots::overlap(&dst, root)
                        && !pair.anchors[side].alias_overlap(root, &anchor, &dst),
                    "复制目标与同步目录重叠：{}",
                    root.display()
                );
            }
        }
        for path in self.external_targets.keys() {
            ensure!(
                !roots::overlap(&dst, path),
                "复制目标与链接目标重叠：{}",
                path.display()
            );
        }
        // A target inside a source root is safe only in a separate
        // subtree. Check the actual selected side and followed targets.
        if peer.is_some() {
            for &id in ids {
                p.check()?;
                let row = &self.rows[id];
                let state = &self.pairs[row.pair];
                for side in request.sources(id).filter(|&i| row.sides[i].is_some()) {
                    if dst.starts_with(&state.roots[side]) {
                        ensure!(
                            !roots::overlap(&dst, &state.roots[side].join(row.path(side))),
                            "复制目标与选中来源重叠：{}",
                            row.path(side).display()
                        );
                    }
                    if row.follows_links() {
                        ensure!(
                            !roots::overlap(&dst, &row.physical(state, side, false)),
                            "复制目标与链接来源重叠"
                        );
                    }
                }
            }
        }
        // Re-use the normal ignore-file preflight before exporting rows.
        if let Some(fresh) = self.recheck_ignores(p)? {
            for &id in ids {
                let row = &self.rows[id];
                if request.sources(id).any(|s| row.sides[s].is_some()) {
                    fresh.check_visible(row)?;
                }
            }
        }
        // FreeFileSync algorithm.cpp creates missing parents for each
        // selected item. Keep the missing suffix on the output side of
        // each row, so no remote mkdir happens before full preflight.
        let (destination, prefix, base, mut target_anchor) =
            if let Some((pair, side, suffix)) = peer {
                let state = &self.pairs[pair];
                let root = &state.roots[side];
                let destination = if let Some(server) = &anchor.server {
                    let mut address = server.address.clone();
                    address
                        .folder
                        .clone_from(&state.server(side).context("目标协议已改变")?.address.folder);
                    address.phrase()
                } else {
                    root.to_str().context("目标路径不是 UTF-8")?.to_owned()
                };
                let (base, current) = roots::Anchor::sync_endpoint(&destination, at, p)?;
                ensure!(
                    base == *root && state.anchors[side].same(&current),
                    "复制目标根目录已改变，请重新比较"
                );
                (destination, suffix.to_owned(), base, current)
            } else {
                let (destination, prefix) = if let Some(server) = &anchor.server {
                    let (address, suffix) = remote::destination(server.address.clone(), p)?;
                    (address.phrase(), suffix)
                } else {
                    (request.destination.clone(), PathBuf::new())
                };
                let (base, current) = roots::Anchor::for_access(&destination, at, p)?;
                ensure!(
                    anchor.server.is_some() && anchor.same_drive_base(&current)
                        || (base == dst && anchor.same(&current)),
                    "复制目标已改变"
                );
                (destination, prefix, base, current)
            };
        let missing = base != target_anchor.path();
        if let Some(server) = &mut target_anchor.server
            && ids.iter().any(|&id| {
                request.sources(id).any(|side| {
                    self.rows[id].sides[side]
                        .as_ref()
                        .is_some_and(|s| s.extra().link.is_some())
                })
            })
        {
            std::sync::Arc::get_mut(server)
                .context("复制连接已共用")?
                .direct = true;
        }
        let mut job = Job {
            name: "复制到".into(),
            pairs: Vec::new(),
            mode: Mode::Mirror,
            protection: Protection {
                deletion: Deletion::Permanent,
                ..Default::default()
            },
            verify: self.job.verify,
            copy_locked: self.job.copy_locked,
            background_priority: self.job.background_priority,
            metadata: self.job.metadata,
            retry_count: self.job.retry_count,
            retry_delay: self.job.retry_delay,
            lock_directories: self.job.lock_directories,
            ..Default::default()
        };
        let mut pairs = Vec::new();
        let mut rows = Vec::with_capacity(ids.len());
        let mut groups = HashMap::new();
        let mut targets = Destinations::default();
        // Keep each selected directory's spelling, including when a child
        // is taken from the opposite side. Key by real paths, not folded
        // names, so unrelated collisions still fail in reserve().
        let mut spellings = HashMap::new();
        if request.side == CopyTo::MIXED && request.relative {
            for &id in ids {
                p.check()?;
                let row = &self.rows[id];
                if let Some(&side) = request.mixed.get(&id)
                    && side < 2
                    && row.sides[side].as_ref().is_some_and(|s| s.dir)
                    && row.path(0).file_name() != row.path(1).file_name()
                {
                    spellings.insert(
                        (row.pair, 1 - side, row.path(1 - side)),
                        row.path(side).file_name().unwrap(),
                    );
                }
            }
        }
        for (id, side) in ids
            .iter()
            .flat_map(|&id| request.sources(id).map(move |side| (id, side)))
        {
            p.check()?;
            let original = &self.rows[id];
            ensure!(
                !original.omitted && original.diff != Diff::Ambiguous,
                "选择中含临时排除项或重名冲突"
            );
            let Some(stamp) = &original.sides[side] else {
                continue;
            };
            let s = &self.pairs[original.pair];
            if stamp.document.is_some() {
                ensure!(
                    matches!((s.server(side), &target_anchor.server), (Some(source), Some(target))
                    if target.can_copy_drive(source) && target.address.documents && !target.address.shortcuts),
                    "在线文档需要复制到已启用在线文档的同一 Drive 账号"
                );
                ensure!(!job.verify, "Google 在线文档不支持逐字节写后校验");
            }
            if stamp.extra().link.is_some() {
                let supported = match (s.server(side), &target_anchor.server) {
                    (None, None) => true,
                    (Some(source), Some(target)) => {
                        source.direct
                            && target.direct
                            && !target.address.shortcuts
                            && source.address.protocol == target.address.protocol
                    }
                    (Some(source), None) => {
                        cfg!(unix)
                            && source.direct
                            && source.address.protocol == remote::Protocol::Sftp
                    }
                    (None, Some(target)) => {
                        cfg!(unix)
                            && target.direct
                            && target.address.protocol == remote::Protocol::Sftp
                    }
                };
                ensure!(supported, "链接目标格式不兼容，无法保留链接");
            }
            let source = original.path(side);
            let mut mixed_path = PathBuf::new();
            let output = if !spellings.is_empty() {
                let mut parts = Vec::new();
                for part in source.ancestors() {
                    let Some(name) = part.file_name() else { break };
                    parts.push(
                        spellings
                            .get(&(original.pair, side, part))
                            .copied()
                            .unwrap_or(name),
                    );
                }
                mixed_path.extend(parts.into_iter().rev());
                mixed_path.as_path()
            } else if request.relative {
                source
            } else {
                Path::new(source.file_name().unwrap())
            };
            let output = if request.side == CopyTo::BOTH {
                prefix.join(["Left", "Right"][side]).join(output)
            } else {
                prefix.join(output)
            };
            if !targets.reserve(&output, stamp.dir)? {
                continue;
            }
            let group = if let Some(&i) = groups.get(&(original.pair, side)) {
                i
            } else {
                let input = &self.job.pairs[original.pair];
                let phrase = if side == 0 { &input.left } else { &input.right };
                let (root, src_anchor) = roots::Anchor::for_access(phrase, self.at, p)?;
                ensure!(
                    s.anchors[side].same(&src_anchor) && root == s.roots[side],
                    "来源目录已改变，请重新比较"
                );
                let mut pair = Pair {
                    left: if let Some(server) = &src_anchor.server {
                        server.address.phrase()
                    } else {
                        root.to_str().context("来源路径不是 UTF-8")?.to_owned()
                    },
                    right: destination.clone(),
                    ..Default::default()
                };
                let io = &input.local.io;
                pair.local.io.left = if side == 0 { io.left } else { io.right };
                pair.local.io.workers = if io.workers > 0 {
                    io.workers
                } else {
                    io.device_workers[side]
                };
                pair.local.io.buffer_kib = io.buffer_kib;
                pair.local.io.buffered_only = io.buffered_only;
                pair.local.io.per_file_flush = io.per_file_flush;
                let policy = Policy::for_roots(&root, &dst, &pair.local.io);
                let idx = pairs.len();
                job.pairs.push(pair);
                pairs.push(PairState {
                    archive_workers: None,
                    empty_side: None,
                    roots: [root, base.clone()],
                    anchors: [s.anchors[side].clone(), target_anchor.clone()],
                    tracked: false,
                    reversed_history: false,
                    revision: None,
                    history: History::new(),
                    deferred: Default::default(),
                    failed_updates: Default::default(),
                    plain_history: false,
                    file: PathBuf::new(),
                    foreign: None,
                    policy,
                });
                groups.insert((original.pair, side), idx);
                idx
            };
            let path = base.join(&output);
            let previous = if missing {
                None
            } else if let Some(server) = &target_anchor.server {
                if server.archive_parents(&output)? {
                    server.stat(&output)?
                } else {
                    None
                }
            } else if apply::check_parents(&base, &output, false)? {
                // Only a direct-link source can replace another link.
                // Record the target text for the normal pre-commit check.
                apply::leaf_metadata(&path, stamp.extra().link.is_some())?
                    .as_ref()
                    .map(|meta| Stamp::read_entry(&path, meta))
                    .transpose()?
            } else {
                None
            };
            if let Some(existing) = &previous
                && !(existing.dir && stamp.dir)
            {
                ensure!(
                    !existing.dir
                        && !stamp.dir
                        && existing.document == stamp.document
                        && existing.extra().link.is_some() == stamp.extra().link.is_some(),
                    "目标存在类型冲突：{}",
                    path.display()
                );
                ensure!(
                    request.overwrite,
                    "目标已存在，未开始复制：{}",
                    path.display()
                );
            }
            rows.push(Row {
                browse_only: false,
                route: original.route.for_export(side, pairs[group].policy),
                pair: group,
                rel: source.to_owned(),
                names: (source != output).then(|| RowNames::right(output)),
                diff: if previous.is_none() {
                    Diff::OnlyLeft
                } else {
                    Diff::Different
                },
                sides: [Some(stamp.clone()), previous],
                selected: true,
                action: Action::ToRight,
                suggested: Action::ToRight,
                omitted: false,
                included_by_user: false,
                can_delete: false,
            });
        }
        ensure!(!rows.is_empty(), "没有可复制的文件或目录");
        // Mixed selections may alternate between the same two groups.
        // wants_root() uses partition_point over rows in pair order.
        rows.sort_by_key(|row| row.pair);
        let export = Plan {
            vaults: Default::default(),
            external_targets: Default::default(),
            rows,
            pairs,
            job,
            at,
            data: self.data.clone(),
            excluded: Vec::new(),
            skipped_dirs: Vec::new(),
            limited: true,
            copy_destination: Some(Box::new(anchor)),
        };
        Ok((export, peer.is_some()))
    }
}

// A destination file may neither be another file's ancestor nor alias it.
// This check covers collisions across folder pairs and flattened selections.
#[derive(Default)]
struct Destinations {
    files: HashSet<String>,
    directories: HashMap<String, PathBuf>,
}
impl Destinations {
    fn reserve(&mut self, rel: &Path, dir: bool) -> Result<bool> {
        let duplicate_dir = dir && self.directories.contains_key(&names::key(rel));
        for part in rel.ancestors().take_while(|p| !p.as_os_str().is_empty()) {
            let key = names::key(part);
            ensure!(
                !self.files.contains(&key),
                "复制目标重名：{}",
                part.display()
            );
            if part == rel && !dir {
                ensure!(
                    !self.directories.contains_key(&key),
                    "复制目标类型冲突：{}",
                    part.display()
                );
                self.files.insert(key);
            } else {
                let prior = self
                    .directories
                    .entry(key)
                    .or_insert_with(|| part.to_owned());
                ensure!(prior == part, "复制目标目录拼写冲突：{}", part.display());
            }
        }
        Ok(!duplicate_dir)
    }
}
