//! An absent destination has a real ancestor and a missing suffix. Bind the
//! preview to that ancestor until the user approves creation of the suffix.
pub(super) mod probe;
#[cfg(windows)]
mod share;
use super::*;
use std::collections::HashSet;
use std::io::ErrorKind;
use std::path::Component;

// On Windows and macOS shares the client can resolve case or Unicode
// aliases even when the server stores distinct spellings (afs/native.cpp).
// Compare components without changing the paths passed to the filesystem.
pub(crate) fn overlap(a: &Path, b: &Path) -> bool {
    #[cfg(windows)]
    {
        component_overlap(a, b) || share::overlap(a, b)
    }
    #[cfg(target_os = "macos")]
    {
        component_overlap(a, b)
            || crate::storage::smb_path(a).is_some_and(|left| {
                crate::storage::smb_path(b).is_some_and(|right| component_overlap(&left, &right))
            })
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    component_overlap(a, b)
}

fn component_overlap_icase(a: &Path, b: &Path) -> bool {
    a.components().zip(b.components()).all(|(x, y)| {
        x == y
            || match (x.as_os_str().to_str(), y.as_os_str().to_str()) {
                (Some(x), Some(y)) => names::key(Path::new(x)) == names::key(Path::new(y)),
                _ => false,
            }
    })
}

#[cfg(target_os = "linux")]
fn is_potentially_case_insensitive(dir: &Path) -> Option<bool> {
    let stat = rustix::fs::statfs(dir).ok()?;
    const MSDOS_SUPER_MAGIC: u64 = 0x4d44;
    const EXFAT_SUPER_MAGIC: u64 = 0x2011_bab0;
    const NTFS_SB_MAGIC: u64 = 0x5346_544e;
    const NTFS3_SUPER_MAGIC: u64 = 0x7366_746e;
    const SMB_SUPER_MAGIC: u64 = 0x517b;
    const CIFS_SUPER_MAGIC: u64 = 0xff53_4d42;
    const SMB2_SUPER_MAGIC: u64 = 0xfe53_4d42;
    const FUSE_SUPER_MAGIC: u64 = 0x6573_5546;
    #[allow(clippy::unnecessary_cast)]
    let f_type = (stat.f_type as u64) & 0xFFFF_FFFF;
    Some(matches!(
        f_type,
        MSDOS_SUPER_MAGIC
            | EXFAT_SUPER_MAGIC
            | NTFS_SB_MAGIC
            | NTFS3_SUPER_MAGIC
            | SMB_SUPER_MAGIC
            | CIFS_SUPER_MAGIC
            | SMB2_SUPER_MAGIC
            | FUSE_SUPER_MAGIC
    ))
}

fn component_overlap(a: &Path, b: &Path) -> bool {
    if a.starts_with(b) || b.starts_with(a) {
        return true;
    }
    if !cfg!(any(windows, target_os = "macos")) && !(remote::is_path(a) && remote::is_path(b)) {
        return false;
    }
    component_overlap_icase(a, b)
}

#[derive(Clone, PartialEq, Eq)]
pub(super) enum RemoteIdentity {
    Drive(std::sync::Arc<remote::DrivePath>),
    Peer((String, Option<(u64, u64)>)),
}

impl RemoteIdentity {
    pub(super) fn is_stable(&self) -> bool {
        match self {
            Self::Drive(_) => true,
            Self::Peer((_, id)) => id.is_some(),
        }
    }
}

#[derive(Clone)]
pub(crate) struct Anchor {
    existing: PathBuf,
    identity: Option<std::sync::Arc<same_file::Handle>>,
    // same-file uses the legacy 64-bit index. ReFS may share those
    // low bits between two different objects on the same volume.
    #[cfg(windows)]
    wide: Option<(u64, [u8; 16])>,
    drive: Option<std::sync::Arc<remote::DrivePath>>,
    peer_ancestor: Option<(String, Option<(u64, u64)>)>,
    pub(crate) server: Option<std::sync::Arc<remote::Remote>>,
}

// Only reuse successful probes while comparing roots in one scan. Keep
// identifiers instead of handles so a large job cannot exhaust descriptors.
#[derive(Default)]
pub(super) struct ProbeCache {
    #[cfg(target_os = "linux")]
    icase: HashMap<PathBuf, bool>,
    #[cfg(unix)]
    ancestors: HashMap<PathBuf, (u64, u64)>,
    #[cfg(windows)]
    ancestors: HashMap<PathBuf, (u64, [u8; 16])>,
}

impl ProbeCache {
    #[cfg(target_os = "linux")]
    fn icase(&mut self, path: &Path) -> bool {
        if let Some(value) = self.icase.get(path) {
            return *value;
        }
        let Some(value) = is_potentially_case_insensitive(path) else {
            return false;
        };
        self.icase.insert(path.to_owned(), value);
        value
    }

    #[cfg(unix)]
    fn same(&mut self, root: &Anchor, path: &Path) -> bool {
        let Some(identity) = &root.identity else {
            return false;
        };
        let expected = (identity.dev(), identity.ino());
        if let Some(id) = self.ancestors.get(path) {
            return *id == expected;
        }
        let Ok(handle) = same_file::Handle::from_path(path) else {
            return false;
        };
        let id = (handle.dev(), handle.ino());
        self.ancestors.insert(path.to_owned(), id);
        id == expected
    }

    #[cfg(windows)]
    fn same(&mut self, root: &Anchor, path: &Path) -> bool {
        if let Some(expected) = root.wide {
            if let Some(id) = self.ancestors.get(path) {
                return *id == expected;
            }
            let Ok(handle) = same_file::Handle::from_path(path) else {
                return false;
            };
            if let Some(id) = file_id::wide(handle.as_file()) {
                self.ancestors.insert(path.to_owned(), id);
                return id == expected;
            }
            return root.identity.as_deref() == Some(&handle);
        }
        root.same_path(path)
    }

    #[cfg(not(any(unix, windows)))]
    fn same(&mut self, root: &Anchor, path: &Path) -> bool {
        root.same_path(path)
    }
}

impl Anchor {
    pub fn endpoint(text: &str, at: crate::paths::Instant) -> Result<(PathBuf, Self)> {
        if !remote::is_remote(text) {
            return Self::locate(text, at);
        }
        let address = remote::Address::at(text, at)?;
        let existing = PathBuf::from(address.uri());
        Ok((
            existing.clone(),
            Self {
                existing,
                identity: None,
                drive: None,
                peer_ancestor: None,
                #[cfg(windows)]
                wide: None,
                server: Some(std::sync::Arc::new(remote::Remote::new(address))),
            },
        ))
    }
    // A mapped share or second mount may have an unrelated spelling.
    // If both existing ancestors are the same object, or one existing
    // directory is an ancestor of the other through an alternate mount,
    // compare the relative suffixes. Independent siblings can share an
    // ancestor and its lock.
    pub(crate) fn alias_overlap(&self, root: &Path, other: &Self, peer: &Path) -> bool {
        self.cached_overlap(root, other, peer, &mut ProbeCache::default())
    }
    pub(super) fn cached_overlap(
        &self,
        root: &Path,
        other: &Self,
        peer: &Path,
        cache: &mut ProbeCache,
    ) -> bool {
        if self.identity.is_some() && other.identity.is_some() {
            #[cfg(target_os = "linux")]
            let icase = cache.icase(&self.existing) || cache.icase(&other.existing);
            #[cfg(not(target_os = "linux"))]
            let icase = false;
            let suffix_overlap = |left: &Path, right: &Path| {
                if icase {
                    component_overlap_icase(left, right)
                } else {
                    component_overlap(left, right)
                }
            };
            if icase && self.existing == other.existing {
                return match (
                    root.strip_prefix(self.path()),
                    peer.strip_prefix(other.path()),
                ) {
                    (Ok(left), Ok(right)) => component_overlap_icase(left, right),
                    _ => true,
                };
            }
            if self.existing != other.existing && self.same_directory(other) {
                return match (
                    root.strip_prefix(self.path()),
                    peer.strip_prefix(other.path()),
                ) {
                    (Ok(left), Ok(right)) => suffix_overlap(left, right),
                    _ => true,
                };
            }
            for anc in other.existing.ancestors().skip(1) {
                if anc != self.existing && cache.same(self, anc) {
                    return match (root.strip_prefix(self.path()), peer.strip_prefix(anc)) {
                        (Ok(left), Ok(right)) => suffix_overlap(left, right),
                        _ => true,
                    };
                }
            }
            for anc in self.existing.ancestors().skip(1) {
                if anc != other.existing && cache.same(other, anc) {
                    return match (root.strip_prefix(anc), peer.strip_prefix(other.path())) {
                        (Ok(left), Ok(right)) => suffix_overlap(left, right),
                        _ => true,
                    };
                }
            }
        }
        matches!((&self.drive, &other.drive), (Some(a),Some(b)) if a.overlaps(b))
    }
    pub(super) fn same_path(&self, path: &Path) -> bool {
        let Some(identity) = &self.identity else {
            return false;
        };
        let Ok(handle) = same_file::Handle::from_path(path) else {
            return false;
        };
        #[cfg(windows)]
        if let (Some(left), Some(right)) = (self.wide, file_id::wide(handle.as_file())) {
            return left == right;
        }
        handle == **identity
    }
    pub(super) fn same_drive_base(&self, other: &Self) -> bool {
        match (&self.drive, &other.drive) {
            (Some(path), Some(base)) => path.has_base(base),
            (None, None) => true,
            _ => false,
        }
    }
    pub(super) fn verify_drive(&self, p: &Progress) -> Result<()> {
        if let (Some(path), Some(server)) = (&self.drive, &self.server) {
            let folder =
                remote::Address::parse(self.existing.to_str().context("Drive 路径无效")?)?.folder;
            ensure!(
                path.has_base(&server.drive_path(&folder, PathBuf::new(), p)?),
                "Drive 目录已改变，请重新比较"
            );
        }
        Ok(())
    }
    pub(super) fn for_access(
        text: &str,
        at: crate::paths::Instant,
        p: &Progress,
    ) -> Result<(PathBuf, Self)> {
        if remote::is_remote(text)
            && matches!(
                remote::Address::at(text, at)?.protocol,
                remote::Protocol::Drive | remote::Protocol::Peer
            )
        {
            return Self::sync_endpoint(text, at, p);
        }
        Self::endpoint(text, at)
    }
    pub fn sync_endpoint(
        text: &str,
        at: crate::paths::Instant,
        p: &Progress,
    ) -> Result<(PathBuf, Self)> {
        let (root, mut anchor) = Self::endpoint(text, at)?;
        if let Some(server) = &anchor.server {
            let folder = Path::new(&server.address.folder);
            ensure!(
                !folder.ancestors().any(filter::internal),
                "不能同步远程内部目录"
            );
            let mut missing = PathBuf::new();
            let mut existing = server.address.folder.clone();
            if server.address.folder != "/" || server.peer.is_some() {
                p.check()?;
                let is_dir = if let Some(peer) = &server.peer {
                    let root = peer.probe()?;
                    anchor.peer_ancestor = Some((root.existing_ancestor.clone(), root.ancestor_id));
                    root.exists.then_some(root.is_dir)
                } else {
                    server.stat(Path::new(""))?.map(|item| item.dir)
                };
                match is_dir {
                    Some(is_dir) => ensure!(is_dir, "远程根路径不是目录"),
                    None => {
                        let (parent, suffix) = remote::destination(server.address.clone(), p)?;
                        ensure!(
                            !suffix.as_os_str().is_empty(),
                            "远程根目录状态已改变，请重新比较"
                        );
                        anchor.existing = parent.uri().into();
                        existing = parent.folder;
                        missing = suffix;
                    }
                }
            }
            if server.address.protocol == remote::Protocol::Drive {
                anchor.drive = Some(std::sync::Arc::new(
                    server.drive_path(&existing, missing, p)?,
                ));
            }
        }
        Ok((root, anchor))
    }
    pub fn locate(text: &str, at: crate::paths::Instant) -> Result<(PathBuf, Self)> {
        let mut path = std::path::absolute(crate::paths::resolve(text, at)?)?;
        #[cfg(target_os = "macos")]
        crate::storage::check_mount(&path)?;
        let mut suffix = Vec::new();
        loop {
            match fs::symlink_metadata(&path) {
                Ok(_) => break,
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    let Some(Component::Normal(part)) = path.components().next_back() else {
                        bail!("缺少有效的上级目录：{text}");
                    };
                    suffix.push(part.to_owned());
                    ensure!(path.pop(), "找不到有效的卷：{text}");
                }
                Err(e) => return Err(e).with_context(|| format!("无法访问 {}", path.display())),
            }
        }
        let existing = path
            .canonicalize()
            .with_context(|| format!("无法打开 {}", path.display()))?;
        ensure!(existing.is_dir(), "路径不是目录：{}", existing.display());
        let mut root = existing.clone();
        root.extend(suffix.into_iter().rev());
        #[cfg(target_os = "macos")]
        crate::storage::check_mount(&root)?;
        Ok((root, Self::local(existing)?))
    }

    // Already resolved local paths must not be expanded as user input again.
    pub(super) fn local(existing: PathBuf) -> Result<Self> {
        let identity = std::sync::Arc::new(same_file::Handle::from_path(&existing)?);
        Ok(Self {
            existing,
            #[cfg(windows)]
            wide: file_id::wide(identity.as_file()),
            identity: Some(identity),
            server: None,
            drive: None,
            peer_ancestor: None,
        })
    }
    pub fn path(&self) -> &Path {
        &self.existing
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn unix_dev_ino(&self) -> Option<(u64, u64)> {
        let identity = self.identity.as_ref()?;
        Some((identity.dev(), identity.ino()))
    }
    #[cfg(unix)]
    pub(super) fn watch_identity(&self) -> Option<watch::Identity> {
        let identity = self.identity.as_ref()?;
        let meta = identity.as_file().metadata().ok()?;
        use std::os::unix::fs::MetadataExt;
        (meta.ino() != 0).then(|| (meta.dev(), meta.ino(), meta.created().ok()))
    }
    #[cfg(windows)]
    pub(super) fn watch_identity(&self) -> Option<watch::Identity> {
        if let Some(wide) = self.wide {
            return Some(wide);
        }
        let identity = self.identity.as_ref()?;
        watch::windows_handle_identity(identity.as_file())
            .ok()
            .flatten()
    }
    pub(super) fn remote_identity(&self) -> Option<RemoteIdentity> {
        if let Some(drive) = &self.drive {
            return Some(RemoteIdentity::Drive(std::sync::Arc::clone(drive)));
        }
        if let Some(peer) = &self.peer_ancestor {
            return Some(RemoteIdentity::Peer(peer.clone()));
        }
        None
    }
    pub fn same(&self, other: &Self) -> bool {
        #[cfg(windows)]
        if self.wide != other.wide {
            return false;
        }
        self.existing == other.existing
            && self.identity == other.identity
            && self.drive == other.drive
            && self.peer_ancestor == other.peer_ancestor
    }
    pub fn same_directory(&self, other: &Self) -> bool {
        #[cfg(windows)]
        if let (Some(left), Some(right)) = (self.wide, other.wide) {
            return left == right;
        }
        self.identity.is_some() && self.identity == other.identity
    }
    pub(super) fn verify_local(&self) -> Result<()> {
        if let Some(identity) = &self.identity {
            let dir = self.path();
            #[cfg(target_os = "macos")]
            crate::storage::check_mount(dir)?;
            let current = same_file::Handle::from_path(dir)?;
            #[cfg(windows)]
            ensure!(
                file_id::wide(current.as_file()) == self.wide,
                "目录或卷标识已改变：{}",
                dir.display()
            );
            ensure!(
                apply::metadata(dir)?.is_some_and(|m| m.is_dir())
                    && dir.canonicalize()? == dir
                    && current == **identity,
                "比较后目录或挂载卷已改变：{}",
                dir.display()
            );
        }
        Ok(())
    }
    fn create(
        &self,
        root: &Path,
        source: &Path,
        options: crate::model::MetadataOptions,
        pending: &mut permissions::Directories,
    ) -> Result<()> {
        let mut here = self.existing.clone();
        for part in root.strip_prefix(&self.existing)?.components() {
            ensure!(matches!(part, Component::Normal(_)), "目标路径已改变");
            here.push(part);
            if here == root {
                permissions::directory(source, root, options, pending)
                    .with_context(|| format!("无法创建目标目录 {}", root.display()))?;
                break;
            }
            match fs::create_dir(&here) {
                Ok(()) => (),
                Err(e) if e.kind() == ErrorKind::AlreadyExists && here != root => {
                    // On Linux case-insensitive mounts (FAT32/exFAT/NTFS/SMB),
                    // canonicalize() preserves the queried case; verify the real
                    // directory entry has the exact spelling rather than aliasing
                    // another pair's newly created root.
                    #[cfg(target_os = "linux")]
                    if let (Some(parent), Some(expected)) = (here.parent(), here.file_name()) {
                        let exact = fs::read_dir(parent)?
                            .filter_map(std::result::Result::ok)
                            .any(|entry| entry.file_name() == expected);
                        ensure!(exact, "目标目录与已有目录大小写冲突：{}", here.display());
                    }
                }
                Err(e) => {
                    return Err(e).with_context(|| format!("无法创建目录 {}", here.display()));
                }
            }
            ensure!(
                apply::metadata(&here)?.is_some_and(|m| m.is_dir()) && here.canonicalize()? == here,
                "目标目录已改变：{}",
                here.display()
            );
        }
        Ok(())
    }
}

impl PairState {
    pub fn server(&self, side: usize) -> Option<&remote::Remote> {
        self.anchors[side].server.as_deref()
    }
    pub fn remote(&self) -> bool {
        self.anchors.iter().any(|a| a.server.is_some())
    }
    pub fn exists(&self, i: usize) -> bool {
        self.empty_side != Some(i) && self.roots[i] == self.anchors[i].path()
    }
}
impl Plan {
    pub(super) fn root_excluded(&self, pair: usize) -> bool {
        let first = self.excluded.partition_point(|e| e.pair < pair);
        self.excluded
            .get(first)
            .is_some_and(|e| e.pair == pair && e.path.as_os_str().is_empty())
    }

    // Preserve the meaning of deselecting all files. An empty source
    // directory can still be mirrored to an empty new destination.
    pub(super) fn wants_root(&self, pair: usize) -> bool {
        let start = self.rows.partition_point(|r| r.pair < pair);
        let stop = self.rows.partition_point(|r| r.pair <= pair);
        (start == stop && !self.limited && !self.root_excluded(pair))
            || self.rows[start..stop].iter().any(Row::active)
    }
    fn missing_roots(&self) -> impl Iterator<Item = (usize, usize)> + '_ {
        self.pairs.iter().enumerate().filter_map(|(pair, state)| {
            if state.empty_side.is_some() {
                return None;
            }
            let i = (0..2).find(|&side| !state.exists(side))?;
            self.wants_root(pair).then_some((pair, i))
        })
    }
    pub fn new_targets(&self) -> impl Iterator<Item = &Path> {
        self.missing_roots()
            .map(|(pair, side)| self.pairs[pair].roots[side].as_path())
    }
    pub fn new_vaults(&self) -> impl Iterator<Item = &Path> {
        self.vaults.missing(&self.rows)
    }
    pub fn new_roots(&self) -> impl Iterator<Item = &Path> {
        self.new_targets().chain(self.new_vaults())
    }
    pub(super) fn create_roots(
        &self,
        p: &Progress,
        pending: &mut permissions::Directories,
        leases: &mut Vec<remote::Lease>,
        parents: &mut remote::CreatedParents,
    ) -> Result<HashSet<usize>> {
        let mut created = HashSet::new();
        // A tagged root must not acquire writer locks, publish a shared
        // baseline or run idle version retention, even for an empty plan.
        let mut skipped: HashSet<_> = (0..self.pairs.len())
            .filter(|&i| self.root_excluded(i))
            .collect();
        for (pair, side) in self.missing_roots() {
            let state = &self.pairs[pair];
            let anchor = &state.anchors[side];
            let root = state.roots[side].as_path();
            let source = &state.roots[1 - side];
            if !created.insert(root) {
                continue;
            }
            p.check()?;
            // An external copy may combine unrelated source folders. Its
            // container uses normal creation permissions, not either root's.
            let options = if self.copy_destination.is_some() {
                Default::default()
            } else {
                self.job.metadata
            };
            let mut creation = remote::RootCreation::default();
            // Like checkBaseFolderStatus in FreeFileSync, a failed target
            // creation can omit the entire pair. Never accept a newly
            // appeared root on retry, or reuse a replaced mount point.
            loop {
                let result = retry::run(&self.job, p, || {
                    for endpoint in &state.anchors {
                        endpoint.verify_local()?;
                    }
                    if let Some(server) = &anchor.server {
                        anchor.verify_drive(p)?;
                        leases.push(creation.resume(
                            server,
                            anchor.path(),
                            parents,
                            self.job.lock_directories,
                            p,
                        )?);
                        Ok(())
                    } else {
                        anchor.create(root, source, options, pending)
                    }
                });
                let Err(error) = result else { break };
                // Multiple Ctrl+T sources may share the same destination.
                if self.copy_destination.is_some() {
                    return Err(error);
                }
                if !self.retry_or_skip(p, pair, root, "创建目标根目录", error, true)? {
                    skipped.insert(pair);
                    break;
                }
            }
            if skipped.contains(&pair) || anchor.server.is_some() {
                continue;
            }
            ensure!(
                apply::metadata(root)?.is_some_and(|m| m.is_dir()) && root.canonicalize()? == root,
                "目标目录已改变：{}",
                root.display()
            );
        }
        Ok(skipped)
    }
}

#[test]
fn aliases_of_existing_ancestors_compare_their_missing_suffixes() {
    let tmp = tempfile::tempdir().unwrap();
    let real = tmp.path().canonicalize().unwrap();
    let first = Anchor::local(real.clone()).unwrap();
    // Model two mounts using separate handles to the same directory.
    let mut second = Anchor::local(real.clone()).unwrap();
    second.existing = real.with_file_name("other-mount");
    let alias = second.path();
    assert!(first.alias_overlap(&real, &second, alias));
    assert!(first.alias_overlap(&real, &second, &alias.join("child")));
    assert!(first.alias_overlap(&real.join("reports"), &second, &alias.join("reports/sub")));
    assert!(!first.alias_overlap(&real.join("one"), &second, &alias.join("two")));
    #[cfg(windows)]
    if let Some((volume, mut id)) = first.wide {
        id[15] ^= 1;
        second.wide = Some((volume, id));
        assert!(!first.alias_overlap(&real, &second, second.path()));
    }
}

#[cfg(unix)]
#[test]
fn aliases_detect_subdirectory_under_second_mount() {
    let tmp = tempfile::tempdir().unwrap();
    let real = tmp.path().canonicalize().unwrap().join("data");
    let sub = real.join("sub");
    fs::create_dir_all(&sub).unwrap();
    let alias = tmp.path().canonicalize().unwrap().join("alias");
    std::os::unix::fs::symlink(&real, &alias).unwrap();
    let alias_sub = alias.join("sub");
    let first = Anchor::local(real.clone()).unwrap();
    let second = Anchor::local(alias_sub.clone()).unwrap();
    assert!(first.alias_overlap(&real, &second, &alias_sub));
    assert!(second.alias_overlap(&alias_sub, &first, &real));
    assert!(!first.alias_overlap(&real.join("other"), &second, &alias_sub));
}

#[cfg(any(unix, windows))]
#[test]
fn cached_ancestor_probes_compare_each_root_and_retry_missing_paths() {
    let tmp = tempfile::tempdir().unwrap();
    let first = Anchor::local(tmp.path().canonicalize().unwrap()).unwrap();
    let child = first.path().join("new");
    let mut cache = ProbeCache::default();
    assert!(!cache.same(&first, &child));
    fs::create_dir(&child).unwrap();
    let second = Anchor::local(child.clone()).unwrap();
    assert!(cache.same(&second, &child));
    assert!(!cache.same(&first, &child));
    assert!(cache.same(&second, &child));
    #[cfg(windows)]
    if let Some((volume, mut id)) = second.wide {
        let mut second = second;
        id[15] ^= 1;
        second.wide = Some((volume, id));
        assert!(!cache.same(&second, &child));
        second.wide = None;
        assert!(cache.same(&second, &child));
    }
}
