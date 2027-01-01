//! Keep logical names for pairing, filters and history. Every followed hop
//! binds a logical prefix to a physical destination for this preview only.
//! A directory shares its immutable route with all of its children.
use super::*;
use std::sync::{Arc, Mutex};

// An externally linked file needs a watch on its parent for atomic
// replacement, but unrelated siblings must not trigger a full comparison.
pub(super) type Targets = std::collections::BTreeMap<PathBuf, Target>;

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Target {
    pub directory: bool,
    // Keep the original link text so an offline target can be distinguished
    // from a link the user actually removed or redirected.
    pub sources: Vec<(PathBuf, PathBuf)>,
}

impl Target {
    pub fn watch_root<'a>(&self, path: &'a Path) -> &'a Path {
        if self.directory {
            path
        } else {
            path.parent().unwrap()
        }
    }
}

#[cfg(unix)]
type Volumes = [Option<u64>; 2];
#[cfg(not(unix))]
type Volumes = [PathBuf; 2];

#[derive(Default)]
pub(super) struct ScanCache {
    pub(super) targets: Mutex<Targets>,
    #[cfg(windows)]
    pub(super) local_drive: [std::sync::OnceLock<bool>; 2],
    policies: Mutex<HashMap<Volumes, Policy>>,
}

#[cfg(unix)]
type Identity = (u64, u64);
#[cfg(windows)]
#[derive(PartialEq, Eq)]
struct Identity {
    handle: same_file::Handle,
    wide: Option<(u64, [u8; 16])>,
}
#[cfg(not(any(unix, windows)))]
type Identity = same_file::Handle;

fn identity(_path: &Path, _meta: &Metadata) -> Result<Identity> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok((_meta.dev(), _meta.ino()))
    }
    #[cfg(windows)]
    {
        let handle = same_file::Handle::from_path(_path)?;
        Ok(Identity {
            wide: file_id::wide(handle.as_file()),
            handle,
        })
    }
    #[cfg(not(any(unix, windows)))]
    {
        Ok(same_file::Handle::from_path(_path)?)
    }
}

struct Hop {
    parent: Option<Arc<Hop>>,
    prefix: PathBuf,
    link: Stamp,
    target: PathBuf,
    id: Identity,
    directory: bool,
    external: bool,
    // A directory link without a matching directory on the opposite side
    // may disappear as a unit. Its children must never be purged first.
    unpaired: bool,
}

impl Hop {
    fn ancestors(&self) -> impl Iterator<Item = &Self> {
        std::iter::successors(Some(self), |v| v.parent.as_deref())
    }

    fn verify(&self, root: &Path, p: &Progress) -> Result<()> {
        if let Some(parent) = &self.parent {
            parent.verify(root, p)?;
        }
        let (base, rel) = location(root, &self.prefix, self.parent.as_deref());
        apply::validate(base, rel, Some(&self.link), p, false, 0)?;
        let link = base.join(rel);
        #[cfg(target_os = "macos")]
        crate::storage::check_mount(&self.target)?;
        let meta = fs::symlink_metadata(&self.target)?;
        ensure!(
            !special(&meta)
                && link.canonicalize()? == self.target
                && identity(&self.target, &meta)? == self.id,
            "链接目标已改变，请重新比较：{}",
            link.display()
        );
        Ok(())
    }
}

fn location<'a>(root: &'a Path, path: &'a Path, hop: Option<&'a Hop>) -> (&'a Path, &'a Path) {
    let Some(hop) = hop else { return (root, path) };
    if path == hop.prefix {
        if let (Some(parent), Some(name)) = (hop.target.parent(), hop.target.file_name()) {
            return (parent, Path::new(name));
        }
        return (&hop.target, Path::new(""));
    }
    (
        &hop.target,
        path.strip_prefix(&hop.prefix).unwrap_or(Path::new("")),
    )
}

struct Routes {
    sides: [Option<Arc<Hop>>; 2],
    policy: Policy,
}

#[derive(Clone, Default)]
pub(super) struct Route(Option<Arc<Routes>>);

impl Route {
    fn hop(&self, i: usize) -> Option<&Hop> {
        self.0.as_ref()?.sides[i].as_deref()
    }

    #[cfg(windows)]
    pub(super) fn redirected(&self, side: usize) -> bool {
        self.hop(side).is_some()
    }

    pub(super) fn path(&self, root: &Path, i: usize, rel: &Path) -> PathBuf {
        let (base, suffix) = location(root, rel, self.hop(i));
        base.join(suffix)
    }

    pub(super) fn collect_external(&self, cache: &ScanCache, state: &PairState, paths: [&Path; 2]) {
        for (i, path) in paths.into_iter().enumerate() {
            if let Some(h) = self.hop(i)
                && h.external
                && h.prefix == path
            {
                let link = state.roots[i].join(path);
                let text = PathBuf::from(h.link.link_target().unwrap());
                cache
                    .targets
                    .lock_ok()
                    .entry(h.target.clone())
                    .or_insert_with(|| Target {
                        directory: h.directory,
                        sources: Vec::with_capacity(1),
                    })
                    .sources
                    .push((link, text));
            }
        }
    }

    pub(super) fn for_export(&self, side: usize, policy: Policy) -> Self {
        Self(
            self.0
                .as_ref()
                .filter(|r| r.sides[side].is_some())
                .map(|r| {
                    Arc::new(Routes {
                        sides: [r.sides[side].clone(), None],
                        policy,
                    })
                }),
        )
    }
}

impl Scanner<'_> {
    pub(super) fn follow(
        &self,
        route: &Route,
        paths: [&Path; 2],
        sides: &mut [Option<Stamp>; 2],
        retry: bool,
    ) -> Result<Route> {
        let mut hops = route
            .0
            .as_ref()
            .map(|r| r.sides.clone())
            .unwrap_or_default();
        for i in 0..2 {
            let Some(stamp) = sides[i].as_ref().filter(|m| m.extra().link.is_some()) else {
                continue;
            };
            let root = &self.state.roots[i];
            if retry {
                if let Some(parent) = route.hop(i) {
                    parent.verify(root, self.progress)?;
                }
                let (base, rel) = location(root, paths[i], route.hop(i));
                apply::validate(base, rel, Some(stamp), self.progress, false, 0)?;
            }
            let path = route.path(root, i, paths[i]);
            let target = path.canonicalize().map_err(|err| {
                use std::io::ErrorKind;
                // Treat a link loop or invalid path as a traversal failure.
                match err.kind() {
                    #[cfg(windows)]
                    ErrorKind::NotADirectory | ErrorKind::IsADirectory => anyhow::Error::from(err)
                        .context(format!("链接类型与目标不一致：{}", path.display())),
                    ErrorKind::NotFound
                    | ErrorKind::PermissionDenied
                    | ErrorKind::TimedOut
                    | ErrorKind::Interrupted
                    | ErrorKind::NotConnected
                    | ErrorKind::NetworkUnreachable
                    | ErrorKind::ResourceBusy
                    | ErrorKind::StaleNetworkFileHandle => anyhow::Error::from(err)
                        .context(format!("无法读取链接目标：{}", path.display())),
                    _ => anyhow::anyhow!(
                        "无法跟随符号链接，请检查断链或循环：{}：{err}",
                        path.display()
                    ),
                }
            })?;
            ensure!(
                target.to_str().is_some(),
                "链接目标不是 UTF-8：{}",
                path.display()
            );
            ensure!(
                target.parent().is_some() && target.file_name().is_some(),
                "不能跟随指向卷根目录的符号链接：{} → {}",
                path.display(),
                target.display()
            );
            let external = !target.starts_with(root);
            ensure!(
                !target.starts_with(self.data)
                    && !self.data.starts_with(&target)
                    && !target.ancestors().any(filter::internal),
                "链接目标与内部数据重叠：{}",
                target.display()
            );
            ensure!(
                !external || self.job.allow_external_links,
                "链接指向同步目录外：{} → {}。请在比较设置中允许外部链接访问，或使用 --allow-external-links",
                path.display(),
                target.display()
            );
            ensure!(
                !external
                    || self
                        .pairs
                        .iter()
                        .flat_map(|s| s.anchors.iter().zip(&s.roots))
                        .all(|(anchor, r)| {
                            !roots::overlap(&target, r)
                                && !target.ancestors().any(|anc| anchor.same_path(anc))
                                && !r.ancestors().any(|anc| {
                                    same_file::is_same_file(anc, &target).unwrap_or(false)
                                })
                        }),
                "链接目标与其他同步目录重叠：{} → {}",
                path.display(),
                target.display()
            );
            #[cfg(target_os = "macos")]
            crate::storage::check_mount(&target)?;
            let meta = fs::symlink_metadata(&target)?;
            #[cfg(windows)]
            if stamp.extra().link.as_ref().unwrap().directory != meta.is_dir() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!(
                        "链接类型与目标不一致：{} → {}",
                        path.display(),
                        target.display()
                    ),
                )
                .into());
            }
            ensure!(!special(&meta), "链接指向特殊文件：{}", target.display());
            let id = identity(&target, &meta)?;
            let parent = hops[i].take();
            if meta.is_dir() {
                let mut ancestors = parent.iter().flat_map(|p| p.ancestors());
                ensure!(
                    !path.starts_with(&target)
                        && !ancestors.any(|h| {
                            let (base, rel) = location(root, &h.prefix, h.parent.as_deref());
                            h.id == id
                                || h.target.starts_with(&target)
                                || base.join(rel).starts_with(&target)
                        }),
                    "目录链接形成循环：{} → {}",
                    path.display(),
                    target.display()
                );
            }
            ensure!(
                parent.iter().flat_map(|p| p.ancestors()).count() < 40,
                "符号链接层级过深：{}",
                path.display()
            );
            hops[i] = Some(Arc::new(Hop {
                prefix: paths[i].to_owned(),
                parent,
                target,
                id,
                directory: meta.is_dir(),
                external,
                unpaired: meta.is_dir() && sides[1 - i].is_none(),
                link: stamp.clone(),
            }));
            sides[i] = Some(Stamp::read(&meta)?);
        }
        let [left, right] = std::array::from_fn(|i| {
            hops[i].as_ref().map_or_else(
                || self.state.anchors[i].path(),
                |h| {
                    if h.directory {
                        &h.target
                    } else {
                        h.target.parent().unwrap_or(&h.target)
                    }
                },
            )
        });
        #[cfg(unix)]
        let key = hops.each_ref().map(|h| h.as_ref().map(|link| link.id.0));
        #[cfg(not(unix))]
        let key = [left.to_owned(), right.to_owned()];
        let policy =
            *self.cache.policies.lock_ok().entry(key).or_insert_with(|| {
                Policy::for_roots(left, right, &self.job.pairs[self.pair].local.io)
            });
        Ok(Route(Some(Arc::new(Routes {
            sides: hops,
            policy,
        }))))
    }
}

impl Row {
    pub fn follows_links(&self) -> bool {
        self.route.0.is_some()
    }

    pub fn follows_leaf(&self, i: usize) -> bool {
        self.route.hop(i).is_some_and(|h| h.prefix == self.path(i))
    }

    pub fn followed_path(&self, i: usize) -> Option<PathBuf> {
        let hop = self.route.hop(i)?;
        let (base, rel) = location(Path::new(""), self.path(i), Some(hop));
        Some(base.join(rel))
    }

    pub(super) fn under_unpaired_link(&self) -> bool {
        (0..2).any(|i| {
            self.route.hop(i).is_some_and(|h| {
                h.ancestors()
                    .any(|a| a.unpaired && a.prefix != self.path(i))
            })
        })
    }

    fn effective_hop(&self, i: usize, entry: bool) -> Option<&Hop> {
        let h = self.route.hop(i)?;
        if entry && h.prefix == self.path(i) {
            h.parent.as_deref()
        } else {
            Some(h)
        }
    }

    pub(super) fn location<'a>(
        &'a self,
        root: &'a Path,
        i: usize,
        entry: bool,
    ) -> (&'a Path, &'a Path) {
        location(root, self.path(i), self.effective_hop(i, entry))
    }

    pub(super) fn physical(&self, state: &PairState, i: usize, entry: bool) -> PathBuf {
        let (root, rel) = self.location(&state.roots[i], i, entry);
        root.join(rel)
    }

    pub(super) fn entry_stamp(&self, i: usize) -> &Stamp {
        if let Some(hop) = self.route.hop(i).filter(|h| h.prefix == self.path(i)) {
            return &hop.link;
        }
        self.sides[i].as_ref().unwrap()
    }

    pub(super) fn policy(&self, state: &PairState) -> Policy {
        self.route.0.as_ref().map_or(state.policy, |r| r.policy)
    }

    pub(super) fn verify_hop(&self, root: &Path, i: usize, p: &Progress) -> Result<()> {
        if let Some(hop) = self.route.hop(i) {
            hop.verify(root, p)
                .with_context(|| format!("请重新比较链接：{}", self.path(i).display()))?;
        }
        Ok(())
    }

    pub(super) fn validate_side(
        &self,
        state: &PairState,
        i: usize,
        p: &Progress,
        hash: bool,
    ) -> Result<()> {
        if let Some(remote) = state.server(i) {
            return remote.validate(self.path(i), self.sides[i].as_ref(), hash, p);
        }
        self.verify_hop(&state.roots[i], i, p)?;
        let (root, rel) = self.location(&state.roots[i], i, false);
        apply::validate_preview(
            root,
            rel,
            self.sides[i].as_ref(),
            p,
            hash,
            self.policy(state).buffer,
        )
    }

    pub fn link_ancestor(&self, i: usize) -> Option<&Path> {
        self.effective_hop(i, true)?
            .ancestors()
            .last()
            .map(|h| h.prefix.as_path())
    }

    pub(super) fn crosses_link(&self, i: usize, ancestor: &Path) -> bool {
        self.effective_hop(i, true)
            .is_some_and(|h| h.prefix.starts_with(ancestor))
    }

    pub(super) fn volume_root(&self, i: usize, entry: bool) -> Option<&Path> {
        let hop = self.effective_hop(i, entry)?;
        if hop.directory {
            Some(&hop.target)
        } else {
            hop.target.parent()
        }
    }

    pub(super) fn external_root(&self, i: usize, entry: bool) -> Option<&Path> {
        self.effective_hop(i, entry).filter(|h| h.external)?;
        self.volume_root(i, entry)
    }
}

impl Plan {
    // If several logical paths reach the same file, even a one-way mirror
    // can otherwise overwrite one of its own inputs (or a skipped file).
    pub(super) fn check_link_writes(&self, actions: &[&Row], p: &Progress) -> Result<()> {
        if actions.is_empty() || !self.rows.iter().any(Row::follows_links) {
            return Ok(());
        }
        let mut writes = HashMap::new();
        let mut write_ids: HashMap<ObjectKey, (usize, usize, &Path)> = HashMap::new();
        let mut removed_links = std::collections::HashSet::new();
        let mut verified = std::collections::HashSet::new();
        for &row in actions {
            p.check()?;
            let t = row.action.target().unwrap();
            let state = &self.pairs[row.pair];
            for (i, root) in state.roots.iter().enumerate() {
                if let Some(hop) = row.route.hop(i)
                    && verified.insert(std::ptr::from_ref(hop))
                {
                    hop.verify(root, p)?;
                }
            }
            let entry = row.action.deletes() || row.moves_only();
            if row.action.deletes() && row.follows_leaf(t) && row.is_dir() {
                removed_links.insert((row.pair, t, row.path(t)));
            }
            let path = row.physical(state, t, entry);
            let owner = (row.pair, t, row.path(t));
            let mut reserve = |path: PathBuf, follow_leaf: bool| -> Result<()> {
                let key = write_key(&path);
                ensure!(
                    writes.insert(key, owner).is_none_or(|prev| prev == owner),
                    "多个操作写入同一路径，请核对符号链接：{}",
                    path.display()
                );
                if let Some(id) = object_key(&path, follow_leaf) {
                    ensure!(
                        write_ids.insert(id, owner).is_none_or(|prev| prev == owner),
                        "多个操作写入同一物理对象，请核对符号链接或挂载别名：{}",
                        path.display()
                    );
                }
                Ok(())
            };
            reserve(path, !entry)?;
            if row.diff == Diff::Moved {
                reserve(state.roots[t].join(row.path(1 - t)), true)?;
            } else if row.changes_name() {
                reserve(
                    row.physical(state, t, true)
                        .with_file_name(row.path(1 - t).file_name().unwrap()),
                    false,
                )?;
            }
        }
        let mut checked_hops = std::collections::HashSet::new();
        for row in &self.rows {
            p.check()?;
            let state = &self.pairs[row.pair];
            for side in 0..2 {
                if row.sides[side].is_none() {
                    continue;
                }
                let path = row.physical(state, side, false);
                let same =
                    |owner: &(usize, usize, &Path)| *owner == (row.pair, side, row.path(side));
                #[cfg(not(any(windows, target_os = "macos")))]
                let path_hit = writes.get(path.as_path());
                #[cfg(any(windows, target_os = "macos"))]
                let path_hit = writes.get(&write_key(&path));
                ensure!(
                    path_hit.is_none_or(same),
                    "写入会影响另一条路径，请核对链接或排除重复项：{}",
                    path.display()
                );
                if !write_ids.is_empty()
                    && let Some(id) = object_key(&path, true)
                {
                    ensure!(
                        write_ids.get(&id).is_none_or(same),
                        "写入会影响另一条路径，请核对链接或挂载别名：{}",
                        path.display()
                    );
                }
                if let Some(hop) = row.route.hop(side) {
                    if row.active() || row.action == Action::Conflict {
                        ensure!(
                            !hop.ancestors().any(|h| h.prefix != row.path(side)
                                && removed_links.contains(&(row.pair, side, h.prefix.as_path()))),
                            "目录链接下还有待处理的项目，请先取消删除链接：{}",
                            row.path(side).display()
                        );
                    }
                    // A rename or deletion of an ancestor would also change
                    // where the link points, possibly breaking it altogether.
                    // Each unique Hop shares the same target; check its ancestors once.
                    if checked_hops.insert(std::ptr::from_ref(hop)) {
                        for ancestor in hop.target.ancestors().skip(1) {
                            #[cfg(not(any(windows, target_os = "macos")))]
                            let ancestor_hit = writes.contains_key(ancestor);
                            #[cfg(any(windows, target_os = "macos"))]
                            let ancestor_hit = writes.contains_key(&write_key(ancestor));
                            ensure!(
                                !ancestor_hit,
                                "链接目标的上级目录也将改变，请分开同步：{}",
                                ancestor.display()
                            );
                            if !write_ids.is_empty()
                                && let Some(id) = object_key(ancestor, true)
                            {
                                ensure!(
                                    !write_ids.contains_key(&id),
                                    "链接目标的上级目录也将改变，请分开同步：{}",
                                    ancestor.display()
                                );
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }

    pub fn external_writes(&self) -> std::collections::BTreeSet<&Path> {
        if self.external_targets.is_empty() {
            return Default::default();
        }
        self.rows
            .iter()
            .filter(|r| r.active())
            .filter_map(|r| {
                r.external_root(
                    r.action.target().unwrap(),
                    r.action.deletes() || r.moves_only(),
                )
            })
            .collect()
    }
}

#[cfg(unix)]
type ObjectKey = (u64, u64);

#[cfg(windows)]
type ObjectKey = (u64, [u8; 16]);

#[cfg(not(any(unix, windows)))]
type ObjectKey = ();

fn object_key(path: &Path, follow_leaf: bool) -> Option<ObjectKey> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = if follow_leaf {
            fs::metadata(path).ok()?
        } else {
            fs::symlink_metadata(path).ok()?
        };
        Some((meta.dev(), meta.ino()))
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
        };
        let mut flags = FILE_FLAG_BACKUP_SEMANTICS;
        if !follow_leaf {
            flags |= FILE_FLAG_OPEN_REPARSE_POINT;
        }
        let file = File::options()
            .access_mode(FILE_READ_ATTRIBUTES)
            .custom_flags(flags)
            .open(path)
            .ok()?;
        file_id::wide(&file)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (path, follow_leaf);
        None
    }
}

#[cfg(any(windows, target_os = "macos"))]
fn write_key(path: &Path) -> String {
    names::key(path)
}

#[cfg(not(any(windows, target_os = "macos")))]
fn write_key(path: &Path) -> PathBuf {
    path.to_owned()
}

#[cfg(windows)]
#[test]
fn followed_identity_checks_high_bits_and_volume() {
    let root = tempfile::tempdir().unwrap();
    let read = |volume, high| {
        let mut id = identity(root.path(), &fs::metadata(root.path()).unwrap()).unwrap();
        let mut bytes = [1; 16];
        bytes[15] = high;
        id.wide = Some((volume, bytes));
        id
    };
    assert!(read(1, 2) == read(1, 2));
    assert!(read(1, 2) != read(1, 3));
    assert!(read(1, 2) != read(2, 2));
}
