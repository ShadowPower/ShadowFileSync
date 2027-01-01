//! Portable jobs can share verified receipts. Never infer ownership
//! from a filename in a (possibly shared) backup directory.
mod bridge;
mod legacy;
mod retention;
mod server;
mod shared;
mod vault;
use super::apply::{check_parents, leaf_metadata, validate};
use super::*;
use crate::model::{Deletion, Protection, Style, write_json};
use chrono::{DateTime, Local};
pub use legacy::legacy_versions;
use retention::Retention;
pub(crate) use server::remote_archive;
use std::path::Component;
use std::sync::Mutex;
pub(super) use vault::Vaults;

#[derive(Clone, Serialize, Deserialize)]
struct Saved {
    #[serde(default)]
    metadata: crate::model::MetadataOptions,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    linked_parent: Option<PathBuf>,
    rel: PathBuf,
    file: Stamp,
    time: DateTime<Local>,
    style: Style,
    pid: u32,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    scoped: bool,
}
// Keep legacy latest/<path> receipts in place. If a previous file is now
// a directory (or vice versa), separate new receipts by component count.
// Equal-depth files can never be each other's parent.
#[derive(Default)]
struct ReplaceLayout {
    files: HashMap<String, bool>,
    dirs: std::collections::HashSet<String>,
}

impl ReplaceLayout {
    fn register(&mut self, item: &Saved) {
        if item.style != Style::Replace {
            return;
        }
        let key = names::key(&item.rel);
        if !item.scoped {
            self.dirs.extend(
                Path::new(&key)
                    .ancestors()
                    .skip(1)
                    .filter(|p| !p.as_os_str().is_empty())
                    .map(|p| p.to_str().unwrap().to_owned()),
            );
        }
        self.files.insert(key, item.scoped);
    }

    fn scoped(&self, rel: &Path) -> bool {
        let key = names::key(rel);
        self.files.get(&key).copied().unwrap_or_else(|| {
            self.dirs.contains(&key)
                || Path::new(&key)
                    .ancestors()
                    .skip(1)
                    .any(|p| self.files.get(p.to_str().unwrap()) == Some(&false))
        })
    }
}

pub(crate) fn replace_path(rel: &Path, scoped: bool) -> PathBuf {
    if scoped {
        PathBuf::from(format!("latest-{}", rel.components().count())).join(rel)
    } else {
        Path::new("latest").join(rel)
    }
}

impl Saved {
    fn choose_layout(&mut self, layout: &ReplaceLayout) -> Result<()> {
        match self.style {
            Style::Replace => self.scoped = layout.scoped(&self.rel),
            // Keep the complete original name in a timestamped folder when
            // the suffix would exceed the common 255-byte component limit.
            Style::File if self.archived()?.file_name().unwrap().len() > 255 => {
                self.style = Style::Folder;
            }
            _ => (),
        }
        Ok(())
    }

    fn archived(&self) -> Result<PathBuf> {
        ensure!(!self.rel.as_os_str().is_empty() && self.rel.components().all(|c| matches!(c, Component::Normal(s) if !s.eq_ignore_ascii_case(".shadowfilesync"))), "历史版本索引含无效路径");
        let tag = format!(
            "{}-{}",
            self.time.to_utc().format("%Y%m%d-%H%M%S-%f"),
            self.pid
        );
        Ok(match self.style {
            Style::Folder => PathBuf::from(tag).join(&self.rel),
            Style::Replace => replace_path(&self.rel, self.scoped),
            Style::File => {
                let mut name = self.rel.file_name().unwrap().to_owned();
                name.push(format!(" {tag}"));
                if let Some(ext) = self.rel.extension() {
                    name.push(".");
                    name.push(ext);
                }
                Path::new("files").join(self.rel.with_file_name(name))
            }
        })
    }
}

#[derive(Clone)]
struct Location {
    root: PathBuf,
    base: PathBuf,
    prefix: PathBuf,
    index: PathBuf,
}

fn store_index(data: &Path, root: &Path, base: &Path, bridge: bool) -> Result<PathBuf> {
    let key = transfer::key(&(root, base))?;
    let prefix = if bridge { "bridge-" } else { "" };
    Ok(data.join("versions").join(format!("{prefix}{key}.json")))
}

impl Location {
    fn open(
        root: &Path,
        config: &Protection,
        data: &Path,
        at: crate::paths::Instant,
    ) -> Result<Self> {
        config.validate()?;
        let root = root.canonicalize()?;
        let mut prefix = PathBuf::from(".shadowfilesync");
        let base = if config.folder.is_empty() {
            root.clone()
        } else {
            let resolved = crate::paths::resolve(&config.folder, at)?;
            ensure!(resolved.is_absolute(), "版本目录需使用绝对路径");
            let base = resolved
                .canonicalize()
                .context("无法打开版本目录，请选择现有目录")?;
            let data = data.canonicalize().unwrap_or_else(|_| data.to_owned());
            ensure!(
                base.is_dir() && !roots::overlap(&base, &root) && !roots::overlap(&base, &data),
                "版本目录不能与同步目录或应用数据目录重叠"
            );
            let id = transfer::key(&root)?;
            prefix.push(&id[..24]);
            base
        };
        prefix.push("versions");
        let index = store_index(data, &root, &base, false)?;
        Ok(Self {
            root,
            base,
            prefix,
            index,
        })
    }
    fn load(&self) -> Result<Vec<Saved>> {
        if apply::metadata(&self.index)?.is_none() {
            return Ok(Vec::new());
        }
        let items: Vec<Saved> =
            serde_json::from_reader(std::io::BufReader::new(read_nofollow(&self.index)?))
                .context("无法读取历史版本索引")?;
        for item in &items {
            item.archived()?;
        }
        Ok(items)
    }
    fn rel(&self, entry: &Saved) -> Result<PathBuf> {
        Ok(self.prefix.join(entry.archived()?))
    }
    fn valid(&self, item: &Saved) -> Result<bool> {
        let rel = self.rel(item)?;
        if !check_parents(&self.base, &rel, false)? {
            return Ok(false);
        }
        let path = self.base.join(rel);
        let Some(m) = leaf_metadata(&path, item.file.extra().link.is_some())? else {
            return Ok(false);
        };
        Ok(Stamp::read_entry(&path, &m)?.same(&item.file))
    }
}

#[cfg(target_os = "linux")]
pub(in crate::engine) fn is_syncfs_trusted_magic(f_type: u64) -> bool {
    const FUSE_SUPER_MAGIC: u64 = 0x6573_5546;
    const CIFS_SUPER_MAGIC: u64 = 0xff53_4d42;
    const SMB2_SUPER_MAGIC: u64 = 0xfe53_4d42;
    const SMB_SUPER_MAGIC: u64 = 0x517b;
    const V9FS_MAGIC: u64 = 0x0102_1997;
    !matches!(
        f_type & 0xFFFF_FFFF,
        FUSE_SUPER_MAGIC | CIFS_SUPER_MAGIC | SMB2_SUPER_MAGIC | SMB_SUPER_MAGIC | V9FS_MAGIC
    )
}

#[cfg(target_os = "linux")]
pub(in crate::engine) fn is_syncfs_trusted_fd(dir: &File) -> bool {
    rustix::fs::fstatfs(dir).is_ok_and(|st| {
        #[allow(clippy::unnecessary_cast)]
        let magic = (st.f_type as u64) & 0xFFFF_FFFF;
        is_syncfs_trusted_magic(magic)
    })
}

#[cfg(target_os = "linux")]
fn is_syncfs_trusted_dir(path: &Path) -> bool {
    use std::os::unix::fs::OpenOptionsExt;
    File::options()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
        .ok()
        .is_some_and(|dir| is_syncfs_trusted_fd(&dir))
}

pub(super) enum Removal {
    Moved(PathBuf),
    Copied(PathBuf),
    Discarded,
}

struct ArchiveParents {
    cache: apply::CheckedParents,
    last_wait_epoch: u64,
    last_failed: u64,
    last_retries: u64,
    generation: u64,
}

impl ArchiveParents {
    fn new() -> Self {
        Self {
            cache: apply::CheckedParents::new(0).with_progress_baseline(0, 0),
            last_wait_epoch: u64::MAX,
            last_failed: u64::MAX,
            last_retries: u64::MAX,
            generation: 0,
        }
    }

    fn refresh_if_stale(&mut self, p: &Progress) -> bool {
        let refreshed = self.cache.refresh_if_stale(
            p,
            &mut self.last_wait_epoch,
            &mut self.last_failed,
            &mut self.last_retries,
        );
        if refreshed {
            self.generation = self.generation.wrapping_add(1);
        }
        refreshed
    }

    fn invalidate(&mut self) {
        self.cache.clear();
        self.generation = self.generation.wrapping_add(1);
    }

    fn try_note_verified(
        &mut self,
        p: &Progress,
        captured_gen: u64,
        base: &Path,
        backup: &Path,
    ) -> bool {
        let refreshed = self.refresh_if_stale(p);
        if !refreshed && self.generation == captured_gen && self.cache.is_fresh(p) {
            self.cache.note_verified_parents(base, backup);
            return true;
        }
        false
    }
}

pub(super) struct Store {
    metadata: crate::model::MetadataOptions,
    loc: Location,
    rule: Protection,
    time: DateTime<Local>,
    policy: Policy,
    #[cfg(target_os = "linux")]
    syncfs_trusted: bool,
    added: Mutex<Vec<Saved>>,
    retired: Mutex<Vec<(PathBuf, PathBuf)>>,
    // Previous Style::Replace backup parked to a temp name until the new live
    // file is published (or restored if live publication fails and rolls back).
    displaced: Mutex<HashMap<PathBuf, (PathBuf, PathBuf, Stamp)>>,
    checked_parents: Mutex<Box<ArchiveParents>>,
    layout: ReplaceLayout,
    latest: HashMap<PathBuf, Stamp>,
    latest_by_key: HashMap<String, Vec<PathBuf>>,
    portable: bool,
}

fn unique_local_entry(dir: &Path, target_key: &str) -> Result<Option<std::ffi::OsString>> {
    let mut matched = None;
    for entry in fs::read_dir(dir)? {
        let file_name = entry?.file_name();
        if let Some(name) = file_name.to_str()
            && names::canonical(name) == target_key
        {
            if matched.is_some() {
                return Ok(None);
            }
            matched = Some(file_name);
        }
    }
    Ok(matched)
}

pub(super) fn same_alias_components<F>(
    base: &Path,
    old_rel: &Path,
    new_rel: &Path,
    mut unique_entry: F,
) -> Result<bool>
where
    F: FnMut(&Path, &str) -> Result<Option<std::ffi::OsString>>,
{
    if old_rel == new_rel || old_rel.components().count() != new_rel.components().count() {
        return Ok(false);
    }
    let mut dir = base.to_path_buf();
    let mut saw_diff = false;
    for (c_old, c_new) in old_rel.components().zip(new_rel.components()) {
        if c_old == c_new {
            dir.push(c_old);
            continue;
        }
        let (Component::Normal(old_os), Component::Normal(new_os)) = (c_old, c_new) else {
            return Ok(false);
        };
        let (Some(old_name), Some(new_name)) = (old_os.to_str(), new_os.to_str()) else {
            return Ok(false);
        };
        let target_key = names::canonical(old_name);
        if names::canonical(new_name) != target_key {
            return Ok(false);
        }
        let Some(actual) = unique_entry(&dir, &target_key)? else {
            return Ok(false);
        };
        saw_diff = true;
        dir.push(actual);
    }
    Ok(saw_diff)
}

// Verify that two differently cased relative paths under `base` resolve to
// the exact same filesystem object through case-insensitive directory entries,
// rather than two distinct entries (including hard links) on a case-sensitive
// filesystem.
pub(super) fn same_local_alias(base: &Path, old_rel: &Path, new_rel: &Path) -> Result<bool> {
    if old_rel == new_rel || old_rel.components().count() != new_rel.components().count() {
        return Ok(false);
    }
    if !check_parents(base, old_rel, false)? || !check_parents(base, new_rel, false)? {
        return Ok(false);
    }
    let old_abs = base.join(old_rel);
    let new_abs = base.join(new_rel);
    let (Ok(m_old), Ok(m_new)) = (
        fs::symlink_metadata(&old_abs),
        fs::symlink_metadata(&new_abs),
    ) else {
        return Ok(false);
    };
    #[cfg(unix)]
    let same_entry = {
        use std::os::unix::fs::MetadataExt;
        m_old.dev() == m_new.dev() && m_old.ino() == m_new.ino()
    };
    #[cfg(windows)]
    let same_entry = if m_old.is_symlink() || m_new.is_symlink() {
        m_old.is_symlink()
            && m_new.is_symlink()
            && Stamp::read_entry(&old_abs, &m_old)
                .ok()
                .zip(Stamp::read_entry(&new_abs, &m_new).ok())
                .is_some_and(|(a, b)| a.same(&b) && a.file_id == b.file_id)
    } else {
        same_file::is_same_file(&old_abs, &new_abs).unwrap_or(false)
    };
    if !same_entry {
        return Ok(false);
    }
    same_alias_components(base, old_rel, new_rel, unique_local_entry)
}

fn has_limits(rule: &Protection) -> bool {
    rule.style != Style::Replace && (rule.days != 0 || rule.max_count != 0)
}

impl Plan {
    // synchronization.cpp inserts a versionLimitFolder only inside
    // getCUD(folderPairStat) > 0. Native jobs also support idle cleanup.
    pub(super) fn trim_versions(&self, pair: usize) -> bool {
        let rule = self.job.protection_for(pair);
        if self.limited || rule.deletion != Deletion::Versions || !has_limits(rule) {
            return false;
        }
        if self.job.migration.is_none() {
            return true;
        }
        let start = self.rows.partition_point(|r| r.pair < pair);
        self.rows[start..]
            .iter()
            .take_while(|r| r.pair == pair)
            .any(Row::active)
    }
}

// FreeFileSync versioning.cpp measures age from local midnight in
// 24-hour intervals, including across daylight saving transitions.
// Feed only existing, registered versions, newest first, per source path.
struct Limits<'a> {
    rule: &'a Protection,
    cutoff: Option<i64>,
    counts: HashMap<PathBuf, u32>,
}

impl<'a> Limits<'a> {
    fn new<T: chrono::TimeZone>(rule: &'a Protection, now: DateTime<T>) -> Self {
        let cutoff = if rule.days == 0 {
            None
        } else {
            let midnight = now.date_naive().and_time(chrono::NaiveTime::MIN);
            legacy::resolve_local(&now.timezone(), midnight)
                .map(|t| t.timestamp() - i64::from(rule.days) * 86_400)
        };
        Self {
            rule,
            cutoff,
            counts: HashMap::new(),
        }
    }

    fn excess(&mut self, item: &Saved) -> bool {
        let count = self.counts.entry(item.rel.clone()).or_default();
        *count += 1;
        (self.rule.max_count > 0 && *count > self.rule.max_count)
            || (*count > self.rule.min_count
                && self.cutoff.is_some_and(|cut| item.time.timestamp() < cut))
    }
}

#[test]
fn version_cutoff_is_inclusive_and_uses_elapsed_days_across_clock_changes() {
    let mut rule = Protection {
        days: 1,
        min_count: 1,
        max_count: 2,
        ..Default::default()
    };
    let file = tempfile::NamedTempFile::new().unwrap();
    let mut item = Saved {
        rel: "a".into(),
        file: Stamp::read(&file.as_file().metadata().unwrap()).unwrap(),
        metadata: Default::default(),
        linked_parent: None,
        style: Style::Folder,
        time: Local::now(),
        scoped: false,
        pid: 0,
    };
    let parse = |s| DateTime::parse_from_rfc3339(s).unwrap();
    for (today, boundary) in [
        ("2026-03-09T12:00:00-04:00", "2026-03-07T23:00:00-05:00"),
        ("2026-11-02T12:00:00-05:00", "2026-11-01T01:00:00-04:00"),
    ] {
        let mut limits = Limits::new(&rule, parse(today));
        item.time = parse(boundary).with_timezone(&Local);
        item.rel = "a".into();
        assert!(!limits.excess(&item));
        assert!(!limits.excess(&item));
        assert!(limits.excess(&item));
        item.rel = "b".into();
        item.time -= chrono::Duration::seconds(1);
        assert!(!limits.excess(&item));
        assert!(limits.excess(&item));
    }
    rule.days = u32::MAX;
    assert!(!Limits::new(&rule, Local::now()).excess(&item));
}

#[test]
fn same_local_alias_verifies_every_differing_component() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    let dir = base.join("Dir");
    fs::create_dir(&dir).unwrap();
    let upper = dir.join("Foo.txt");
    let lower = dir.join("foo.txt");
    fs::write(&upper, "data").unwrap();
    match fs::hard_link(&upper, &lower) {
        Ok(()) => {
            assert!(
                !same_local_alias(&base, Path::new("Dir/Foo.txt"), Path::new("Dir/foo.txt"))
                    .unwrap()
            );
            // First differing component (`Dir` vs `dir`) has 1 match, while the deeper
            // differing component has 2 hard-linked case variants (`Foo.txt`, `foo.txt`).
            assert!(
                !same_alias_components(
                    &base,
                    Path::new("Dir/Foo.txt"),
                    Path::new("dir/foo.txt"),
                    |parent, key| {
                        if parent == base {
                            Ok((key == "DIR").then(|| std::ffi::OsString::from("Dir")))
                        } else {
                            unique_local_entry(parent, key)
                        }
                    },
                )
                .unwrap()
            );
            fs::remove_file(&lower).unwrap();
            assert!(
                same_alias_components(
                    &base,
                    Path::new("Dir/Foo.txt"),
                    Path::new("dir/foo.txt"),
                    |parent, key| {
                        if parent == base {
                            Ok((key == "DIR").then(|| std::ffi::OsString::from("Dir")))
                        } else {
                            unique_local_entry(parent, key)
                        }
                    },
                )
                .unwrap()
            );
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => panic!("unexpected hard_link error: {e}"),
    }

    // Platform-independent verification of multi-component differing paths.
    let lookup = |parent: &Path, key: &str| -> Result<Option<std::ffi::OsString>> {
        let entries: &[&str] = if parent == Path::new("") {
            &["Dir"]
        } else if parent == Path::new("Dir") {
            &["Foo.txt", "foo.txt"]
        } else {
            &[]
        };
        let mut matched = None;
        for &name in entries {
            if names::canonical(name) == key {
                if matched.is_some() {
                    return Ok(None);
                }
                matched = Some(std::ffi::OsString::from(name));
            }
        }
        Ok(matched)
    };
    assert!(
        !same_alias_components(
            Path::new(""),
            Path::new("Dir/Foo.txt"),
            Path::new("dir/foo.txt"),
            lookup,
        )
        .unwrap()
    );
    assert!(
        !same_alias_components(
            Path::new(""),
            Path::new("Dir/Foo.txt"),
            Path::new("Dir/Foo.txt"),
            lookup,
        )
        .unwrap()
    );
    assert!(
        !same_alias_components(
            Path::new(""),
            Path::new("Dir/Foo.txt"),
            Path::new("dir/Other.txt"),
            lookup,
        )
        .unwrap()
    );
    assert!(
        !same_alias_components(
            Path::new(""),
            Path::new("Dir/Foo.txt"),
            Path::new("dir/sub/foo.txt"),
            lookup,
        )
        .unwrap()
    );
}

// A side with no pending writes can still own expired versions. Include
// it in the ordered writer set only if it has a local index to process.
pub(super) fn existing_retention_root(plan: &Plan, pair: usize, side: usize) -> Result<bool> {
    let rule = plan.job.protection_for(pair);
    let state = &plan.pairs[pair];
    if !plan.trim_versions(pair)
        || !rule.folder.is_empty()
        || !state.exists(side)
        || state.server(side).is_some()
    {
        return Ok(false);
    }
    let loc = Location::open(&state.roots[side], rule, &plan.data, plan.at)?;
    Ok(apply::metadata(&loc.index)?.is_some())
}

impl Store {
    pub fn base(&self) -> &Path {
        &self.loc.base
    }
    #[cfg(unix)]
    fn needs_moved_dir_sync(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            !self.syncfs_trusted
        }
        #[cfg(not(target_os = "linux"))]
        {
            true
        }
    }
    pub fn new(plan: &Plan, pair: usize, side: usize, time: DateTime<Local>) -> Result<Self> {
        let root = &plan.pairs[pair].roots[side];
        let rule = plan.job.protection_for(pair).clone();
        let loc = Location::open(root, &rule, &plan.data, plan.at)?;
        if !rule.folder.is_empty() {
            for other in plan
                .pairs
                .iter()
                .flat_map(|p| &p.roots)
                .chain(plan.external_targets.keys())
                .filter(|path| !path.as_os_str().is_empty())
            {
                ensure!(
                    !roots::overlap(&loc.base, other),
                    "自定义版本目录与同步任务重叠"
                );
            }
        }
        let mut layout = ReplaceLayout::default();
        let mut latest = HashMap::new();
        let mut latest_by_key: HashMap<String, Vec<PathBuf>> = HashMap::new();
        if rule.style == Style::Replace {
            for entry in loc.load()? {
                if entry.style == Style::Replace {
                    layout.register(&entry);
                    let key = names::key(&entry.rel);
                    let list = latest_by_key.entry(key).or_default();
                    if !list.contains(&entry.rel) {
                        list.push(entry.rel.clone());
                    }
                    latest.insert(entry.rel, entry.file);
                }
            }
        }
        let policy = if rule.folder.is_empty() {
            plan.policy(pair)
        } else {
            Policy::for_roots(root, &loc.base, &Default::default())
        };
        #[cfg(target_os = "linux")]
        let syncfs_trusted = is_syncfs_trusted_dir(&loc.base);
        Ok(Self {
            metadata: plan.job.metadata,
            loc,
            rule,
            time,
            policy,
            #[cfg(target_os = "linux")]
            syncfs_trusted,
            added: Mutex::default(),
            retired: Mutex::default(),
            displaced: Mutex::default(),
            checked_parents: Mutex::new(Box::new(ArchiveParents::new())),
            latest,
            layout,
            latest_by_key,
            portable: plan.job.portable_history
                && plan.pairs[pair].tracked
                && plan.job.protection_for(pair).style != Style::Replace,
        })
    }

    fn case_alias_old(&self, rel: &Path, backup: &Path) -> Result<Option<(PathBuf, &Stamp)>> {
        let Some(candidates) = self.latest_by_key.get(&names::key(rel)) else {
            return Ok(None);
        };
        for old_rel in candidates {
            if old_rel == rel {
                continue;
            }
            let old_backup = self
                .loc
                .prefix
                .join(replace_path(old_rel, self.layout.scoped(old_rel)));
            if same_local_alias(&self.loc.base, &old_backup, backup)?
                && let Some(stamp) = self.latest.get(old_rel)
            {
                return Ok(Some((old_rel.clone(), stamp)));
            }
        }
        Ok(None)
    }

    fn ensure_archive_parents(&self, backup: &Path, p: &Progress) -> Result<()> {
        p.check()?;
        let captured_gen = {
            let mut guard = self.checked_parents.lock_ok();
            guard.refresh_if_stale(p);
            if guard.cache.is_fresh(p) && guard.cache.lookup(&self.loc.base, backup) == Some(true) {
                return Ok(());
            }
            guard.generation
        };
        check_parents(&self.loc.base, backup, true)?;
        let mut guard = self.checked_parents.lock_ok();
        guard.try_note_verified(p, captured_gen, &self.loc.base, backup);
        Ok(())
    }

    pub fn archive(
        &self,
        rel: &Path,
        source: (&Path, &Path),
        linked_parent: Option<&Path>,
        stamp: &Stamp,
        p: &Progress,
    ) -> Result<Removal> {
        self.archive_with_hooks(rel, source, linked_parent, stamp, p, || {}, || {})
    }

    #[allow(clippy::too_many_arguments)]
    fn archive_with_hooks(
        &self,
        rel: &Path,
        source: (&Path, &Path),
        linked_parent: Option<&Path>,
        stamp: &Stamp,
        p: &Progress,
        after_portable_hash: impl FnOnce(),
        after_replace_validate: impl FnOnce(),
    ) -> Result<Removal> {
        let mut saved = Saved {
            metadata: self.metadata,
            linked_parent: linked_parent.map(Path::to_owned),
            rel: rel.to_owned(),
            file: stamp.clone(),
            style: self.rule.style,
            time: self.time,
            scoped: false,
            pid: std::process::id(),
        };
        saved.choose_layout(&self.layout)?;
        let backup = self.loc.rel(&saved)?;
        self.ensure_archive_parents(&backup, p)?;
        let dst = self.loc.base.join(&backup);
        let src = source.0.join(source.1);
        if self.portable && linked_parent.is_none() && saved.file.hash.is_none() {
            saved.file.hash = Some(match stamp.link_target() {
                Some(text) => transfer::digest(text.as_bytes()),
                None => fingerprint(&src, p, self.policy.buffer)?,
            });
            validate(
                source.0,
                source.1,
                Some(stamp),
                p,
                false,
                self.policy.buffer,
            )?;
            after_portable_hash();
            self.ensure_archive_parents(&backup, p)?;
        }
        let mut replaced_rel = None;
        let old = if saved.style == Style::Replace {
            if let Some(exact) = self.latest.get(rel) {
                Some(exact)
            } else if fs::symlink_metadata(&dst).is_ok() {
                self.case_alias_old(rel, &backup)?.map(|(old_rel, stamp)| {
                    replaced_rel = Some(old_rel);
                    stamp
                })
            } else {
                None
            }
        } else {
            None
        };
        let old = if let Some(meta) =
            leaf_metadata(&dst, old.is_some_and(|f| f.extra().link.is_some()))?
        {
            ensure!(
                old.is_some(),
                "存档位置存在未经登记的文件：{}",
                dst.display()
            );
            validate(&self.loc.base, &backup, old, p, true, self.policy.buffer)?;
            // Bind the parked entry to this filesystem object. A receipt's
            // original file ID may describe a different volume.
            let mut current = Stamp::read_entry(&dst, &meta)?;
            #[cfg(windows)]
            if current.extra().link.is_none() {
                current.file_id = file_id::at(&dst);
            }
            current.hash = old.and_then(|v| v.hash);
            Some(current)
        } else {
            None
        };
        p.check()?;
        let parked = if let Some(old_stamp) = old {
            let mut bytes = [0u8; 8];
            getrandom::fill(&mut bytes).context("无法生成临时备份名")?;
            let hex = bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
            let old_dst = if let Some(old_rel) = &replaced_rel {
                self.loc.base.join(
                    self.loc
                        .prefix
                        .join(replace_path(old_rel, self.layout.scoped(old_rel))),
                )
            } else {
                dst.clone()
            };
            // Reading the previous archive may have taken a long time.
            apply::validate_preview(source.0, source.1, Some(stamp), p, true, self.policy.buffer)?;
            after_replace_validate();
            self.ensure_archive_parents(&backup, p)?;
            let temp = dst.with_file_name(format!(".shadow-old-{hex}.sfs_tmp"));
            moves::rename(&dst, &temp)
                .with_context(|| format!("无法暂存旧历史版本：{}", dst.display()))?;
            Some((temp, old_dst, old_stamp))
        } else {
            self.ensure_archive_parents(&backup, p)?;
            None
        };
        let restore_parked = |parked: &Option<(PathBuf, PathBuf, Stamp)>| {
            if let Some((temp, old_dst, stamp)) = parked {
                verify_parked(
                    &self.loc.base,
                    temp,
                    stamp,
                    self.policy.buffer,
                    &Progress::default(),
                )?;
                moves::rename(temp, old_dst)?;
            }
            Ok::<_, anyhow::Error>(())
        };
        let archive_result: Result<Removal> = (|| {
            // Renaming a hard link leaves the archive writable through its peers.
            // Use the verified copy path and keep the live name until commit.
            if stamp.link_target().is_some() || moves::single_local_link(&src)? {
                match links::publish_entry(&src, &dst, None, p) {
                    Ok(()) => return Ok(Removal::Moved(dst.clone())),
                    Err(e)
                        if e.downcast_ref::<std::io::Error>()
                            .is_some_and(|io| io.kind() == std::io::ErrorKind::CrossesDevices) => {}
                    Err(e) => {
                        return Err(e)
                            .with_context(|| format!("无法保留历史版本：{}", dst.display()));
                    }
                }
            }
            if let Some(link) = &stamp.extra().link {
                let tmp = link.stage(&dst, stamp.modified)?;
                permissions::link(&src, &tmp.path, self.metadata)?;
                saved.file.modified = tmp.modified;
                validate(
                    source.0,
                    source.1,
                    Some(stamp),
                    p,
                    false,
                    self.policy.buffer,
                )?;
                self.ensure_archive_parents(&backup, p)?;
                tmp.check(link)?;
                tmp.publish(&dst, None, p)?;
            } else {
                let mut tmp = transfer::stage(&dst)?;
                let options = transfer::Options {
                    verify: true,
                    flush: true,
                    metadata: self.metadata,
                };
                transfer::copy(&src, &mut tmp, stamp, self.policy, options, p)?;
                validate(
                    source.0,
                    source.1,
                    Some(stamp),
                    p,
                    false,
                    self.policy.buffer,
                )?;
                self.ensure_archive_parents(&backup, p)?;
                let tmp = apply::Staged::capture_copy(tmp, stamp.modified)?;
                saved.file.modified = tmp.time;
                tmp.publish(&dst, false)?;
            }
            // Keep the live entry intact until an atomic replacement
            // succeeds. A cross-device rename cannot restore it on error.
            Ok(Removal::Copied(dst.clone()))
        })();
        let removal = match archive_result {
            Ok(r) => r,
            Err(e) => {
                self.checked_parents.lock_ok().invalidate();
                if let Err(restore) = restore_parked(&parked) {
                    return Err(e).context(format!("无法恢复旧历史版本：{restore:#}"));
                }
                return Err(e);
            }
        };
        if let Some((temp, old_dst, old_stamp)) = parked {
            self.displaced
                .lock_ok()
                .insert(rel.to_owned(), (temp, old_dst, old_stamp));
        }
        if let Some(old_rel) = replaced_rel {
            self.retired.lock_ok().push((rel.to_owned(), old_rel));
        }
        self.added.lock_ok().push(saved);
        Ok(removal)
    }

    fn finish(
        self,
        committed: bool,
        full_run: bool,
        cleanup: &Retention,
        writers: &dir_lock::Writers,
    ) -> Result<()> {
        let p = cleanup.p;
        let new = self.added.into_inner().unwrap();
        let trim = full_run && cleanup.plan.trim_versions(cleanup.pair);
        let pending = shared::Pending::new(&self.loc.index);
        if new.is_empty() && !trim && !(full_run && self.portable && pending.exists()?) {
            return Ok(());
        }
        let mut all = self.loc.load()?;
        if self.rule.style == Style::Replace {
            let mut updated: std::collections::HashSet<_> = new.iter().map(|r| &r.rel).collect();
            let retired = self.retired.into_inner().unwrap();
            updated.extend(retired.iter().map(|(_, old)| old));
            all.retain(|e| e.style != Style::Replace || !updated.contains(&e.rel));
        }
        if !new.is_empty() {
            all.extend(new);
            write_json(&self.loc.index, &all)?;
            if self.portable {
                pending.mark()?;
            }
        }
        // Keep prior backups until both publication and index persistence
        // succeed. A replacement at the temporary name belongs to its writer.
        for (_, (temp, _, stamp)) in self.displaced.into_inner().unwrap() {
            if committed {
                let remove = || -> Result<()> {
                    verify_parked(&self.loc.base, &temp, &stamp, self.policy.buffer, p)?;
                    writers.verify()?;
                    stamp.unlink(&temp)
                };
                p.cleanup(&temp, remove());
            } else {
                p.cleanup_warnings.lock_ok().push(format!(
                    "同步未完整提交，旧历史版本保留在 {}",
                    temp.display()
                ));
            }
        }
        // Share new timestamped receipts before limits are configured.
        // Another installation may enable retention on a later clean run.
        if !full_run || (!trim && !self.portable) {
            return Ok(());
        }
        let local_len = all.len();
        let mut catalog = if self.portable {
            // A mounted root can also be accessed as a remote URI. Keep
            // local naming separate from the remote FFS-style ledger.
            let path = self.loc.prefix.with_file_name("retention-native-v1.json");
            Some(shared::Catalog::merge_native(
                shared::Vault::Local(&self.loc.base, writers),
                path,
                &mut all,
                p,
            )?)
        } else {
            None
        };
        if catalog.is_some() {
            pending.clear()?;
        }
        if !trim {
            return Ok(());
        }
        all.sort_unstable_by_key(|v| std::cmp::Reverse(v.time));
        let mut limits = Limits::new(&self.rule, Local::now());
        let mut keep = Vec::new();
        let mut changed = false;
        let mut dirs = shared::EmptyDirs::default();
        for item in all {
            p.check()?;
            if item.style == Style::Replace {
                keep.push(item);
                continue;
            }
            if !self.loc.valid(&item)? {
                changed = true;
                continue;
            }
            if limits.excess(&item) {
                let backup = self.loc.rel(&item)?;
                if !cleanup.local(
                    &self.loc.base,
                    &backup,
                    &item.file,
                    writers,
                    self.policy.buffer,
                )? {
                    keep.push(item);
                    continue;
                }
                dirs.removed(&self.loc.prefix, &backup);
                changed = true;
            } else {
                keep.push(item)
            }
        }
        if let Some(catalog) = &mut catalog {
            catalog.save_native(&keep, p)?;
        }
        if changed || local_len != keep.len() {
            write_json(&self.loc.index, &keep)?;
        }
        dirs.prune(shared::Vault::Local(&self.loc.base, writers), p)
    }
}

#[cfg(unix)]
fn collect_archive_dirs(
    out: &mut std::collections::HashSet<PathBuf>,
    archived: &Path,
    base: &Path,
) {
    for ancestor in archived.ancestors().skip(1) {
        if !ancestor.starts_with(base) {
            break;
        }
        out.insert(ancestor.to_owned());
        if ancestor == base {
            break;
        }
    }
}

pub(super) struct Archives {
    stores: HashMap<(usize, usize), Store>,
    bridges: HashMap<(usize, usize), bridge::Bridge>,
    #[cfg(all(test, unix))]
    test_bridge_dirs: Vec<(PathBuf, PathBuf)>,
    guards: HashMap<PathBuf, bridge::Guard>,
}
impl Archives {
    pub fn prepare(
        plan: &Plan,
        actions: &[&Row],
        skipped: &std::collections::HashSet<usize>,
        parents: &mut remote::CreatedParents,
        p: &Progress,
    ) -> Result<Self> {
        let mut bridges = HashMap::new();
        let mut guards = HashMap::new();
        let mut stores = HashMap::new();
        let unused = plan
            .vaults
            .prepare(plan, actions, skipped, &mut guards, parents, p)?;
        let now = Local::now();
        let bases = plan.vaults.bases();
        for i in 0..plan.pairs.len() {
            if skipped.contains(&i) || unused.contains(&i) {
                continue;
            }
            let rule = plan.job.protection_for(i);
            rule.validate()?;
            if rule.deletion != Deletion::Versions {
                continue;
            }
            for side in 0..2 {
                if !plan.pairs[i].exists(side)
                    || (rule.folder.is_empty() && plan.pairs[i].server(side).is_some())
                {
                    continue;
                }
                let bridge = !rule.folder.is_empty()
                    && (plan.pairs[i].server(side).is_some() || remote::is_remote(&rule.folder));
                let retry_registration = || -> Result<bool> {
                    let state = &plan.pairs[i];
                    if plan.limited
                        || !plan.job.portable_history
                        || !state.tracked
                        || rule.style == Style::Replace
                        || !state.exists(1 - side)
                    {
                        return Ok(false);
                    }
                    let root = &state.roots[side];
                    let base = bases.get(&i).copied().unwrap_or(root);
                    shared::Pending::new(&store_index(&plan.data, root, base, bridge)?).exists()
                };
                let shared_root = plan
                    .pairs
                    .iter()
                    .filter(|pair| pair.roots.contains(&plan.pairs[i].roots[side]))
                    .count()
                    > 1;
                if (!shared_root && plan.trim_versions(i))
                    || actions
                        .iter()
                        .any(|r| r.pair == i && vault::archives(r, side))
                    || (!shared_root && retry_registration()?)
                {
                    if bridge {
                        let b = bridge::Bridge::open(
                            &plan.job,
                            (i, side),
                            &plan.data,
                            plan.at,
                            now,
                            None,
                            p,
                        )?;
                        for path in plan.external_targets.keys() {
                            ensure!(!roots::overlap(path, b.root()), "版本目录与链接目标重叠");
                        }
                        for row in actions.iter().filter(|r| {
                            r.pair == i
                                && r.action.target() == Some(side)
                                && !r.moves_only()
                                && r.sides[side].is_some()
                        }) {
                            ensure!(
                                !row.follows_links()
                                    && (row.entry_stamp(side).extra().link.is_none()
                                        || b.supports_links()),
                                "仅支持直接链接存档，两端需同为 Drive、同为 SFTP 或为 Unix 本地与 SFTP"
                            );
                        }
                        if let std::collections::hash_map::Entry::Vacant(entry) =
                            guards.entry(b.root().to_owned())
                        {
                            entry.insert(b.lock(plan.job.lock_directories, p)?);
                        }
                        bridges.insert((i, side), b);
                    } else {
                        let store = Store::new(plan, i, side, now)?;
                        if plan.job.lock_directories
                            && !rule.folder.is_empty()
                            && let std::collections::hash_map::Entry::Vacant(entry) =
                                guards.entry(store.loc.base.clone())
                        {
                            entry.insert(bridge::Guard::Local(dir_lock::Writers::hold(
                                [&store.loc.base],
                                p,
                            )?));
                        }
                        stores.insert((i, side), store);
                    }
                }
            }
        }
        Ok(Self {
            stores,
            bridges,
            #[cfg(all(test, unix))]
            test_bridge_dirs: Vec::new(),
            guards,
        })
    }
    pub fn verify(&self) -> Result<()> {
        for guard in self.guards.values() {
            guard.verify()?;
        }
        Ok(())
    }
    pub fn external(&self, row: &Row) -> bool {
        self.bridges
            .contains_key(&(row.pair, row.action.target().unwrap()))
    }
    pub fn local_base(&self, i: usize, t: usize) -> Option<&Path> {
        self.stores
            .get(&(i, t))
            .map(Store::base)
            .or_else(|| self.bridges.get(&(i, t))?.local_base())
    }
    #[cfg(unix)]
    pub(super) fn touched_local_dirs(&self) -> Vec<PathBuf> {
        let mut dirs = std::collections::HashSet::new();
        for store in self.stores.values() {
            for saved in store.added.lock_ok().iter() {
                if let Ok(rel) = store.loc.rel(saved) {
                    let archived = store.loc.base.join(rel);
                    collect_archive_dirs(&mut dirs, &archived, &store.loc.base);
                }
            }
            for (temp, old_dst, _) in store.displaced.lock_ok().values() {
                collect_archive_dirs(&mut dirs, temp, &store.loc.base);
                collect_archive_dirs(&mut dirs, old_dst, &store.loc.base);
            }
        }
        for bridge in self.bridges.values() {
            bridge.touched_local_dirs(&mut dirs);
        }
        #[cfg(test)]
        for (base, archived) in &self.test_bridge_dirs {
            collect_archive_dirs(&mut dirs, archived, base);
        }
        dirs.into_iter().collect()
    }
    #[cfg(all(test, unix))]
    pub(super) fn record_test_bridge_archive(
        &mut self,
        _pair: usize,
        _side: usize,
        base: PathBuf,
        archived: PathBuf,
    ) {
        self.test_bridge_dirs.push((base, archived));
    }
    pub fn backup(&self, plan: &Plan, row: &Row, p: &Progress) -> Result<()> {
        let t = row.action.target().unwrap();
        let bridge = &self.bridges[&(row.pair, t)];
        if let Some(server) = plan.pairs[row.pair].server(t) {
            server.check_writer()?;
        }
        bridge.archive(
            row.path(t),
            row.sides[t].as_ref().unwrap(),
            &self.guards[bridge.root()],
            p,
        )?;
        if let Err(err) = plan.validate(row, p, true) {
            let _ = bridge.rollback_entry(
                row.path(t),
                row.sides[t].as_ref().unwrap(),
                &self.guards[bridge.root()],
                p,
            );
            return Err(err);
        }
        Ok(())
    }

    pub fn rollback_backup(&self, _plan: &Plan, row: &Row, p: &Progress) -> Result<()> {
        let t = row.action.target().unwrap();
        if let Some(bridge) = self.bridges.get(&(row.pair, t)) {
            bridge.rollback_entry(
                row.path(t),
                row.sides[t].as_ref().unwrap(),
                &self.guards[bridge.root()],
                p,
            )?;
        }
        Ok(())
    }
    #[allow(clippy::too_many_arguments)]
    pub fn finish(
        self,
        committed: bool,
        full_run: bool,
        p: &Progress,
        plan: &Plan,
        workers: &mut Workers,
        writers: &dir_lock::Writers,
        remote: std::collections::HashSet<(usize, usize)>,
    ) -> Result<()> {
        let Some(&(first, _)) = self
            .stores
            .keys()
            .chain(self.bridges.keys())
            .chain(&remote)
            .next()
        else {
            return Ok(());
        };
        let mut policy = plan.policy(first);
        // Registration must still run for every store after a peer fails.
        // Never let retention and index writes race inside a shared vault.
        enum Catalog {
            Local(usize, Store),
            Cross(usize, bridge::Bridge),
            Remote(usize, usize),
        }
        let mut groups = HashMap::<PathBuf, Vec<_>>::new();
        for ((pair, _), store) in self.stores {
            groups
                .entry(store.base().to_owned())
                .or_default()
                .push(Catalog::Local(pair, store));
        }
        for ((pair, _), bridge) in self.bridges {
            groups
                .entry(bridge.root().to_owned())
                .or_default()
                .push(Catalog::Cross(pair, bridge));
        }
        for (pair, side) in remote {
            groups
                .entry(plan.pairs[pair].roots[side].clone())
                .or_default()
                .push(Catalog::Remote(pair, side));
        }
        impl Catalog {
            fn pair(&self) -> usize {
                match self {
                    Self::Local(i, _) | Self::Cross(i, _) | Self::Remote(i, _) => *i,
                }
            }
        }
        let mut devices = crate::storage::Devices::default();
        let single = groups.len() == 1;
        let roots = groups
            .into_iter()
            .map(|(base, items)| {
                let key = if single {
                    None
                } else {
                    match &items[0] {
                        Catalog::Local(..) => devices.scheduling_key(&base),
                        Catalog::Cross(_, b) => b.device_key(&mut devices),
                        Catalog::Remote(pair, side) => {
                            parallel::key(&plan.pairs[*pair].anchors[*side], &mut devices)
                        }
                    }
                };
                let limit = items
                    .iter()
                    .map(|item| {
                        let i = item.pair();
                        let n = plan.policy(i).workers;
                        plan.pairs[i].archive_workers.map_or(n, |cap| n.min(cap))
                    })
                    .min()
                    .unwrap();
                (key, limit, items)
            })
            .collect();
        let lanes = parallel::catalog_lanes(roots);
        policy.workers = lanes.len().min(32);
        let finish = |group: Vec<Catalog>| {
            let mut errors = vec![];
            for item in group {
                let pair = item.pair();
                let result = match item {
                    Catalog::Local(pair, store) => {
                        let guard = match self.guards.get(store.base()) {
                            Some(bridge::Guard::Local(local)) => local,
                            _ => writers,
                        };
                        store.finish(committed, full_run, &Retention { plan, pair, p }, guard)
                    }
                    Catalog::Remote(pair, side) => plan.pairs[pair]
                        .server(side)
                        .unwrap()
                        .finish_versions(&Retention { plan, pair, p }, full_run),
                    Catalog::Cross(pair, b) => {
                        let guard = &self.guards[b.root()];
                        b.finish(guard, committed, full_run, &Retention { plan, pair, p })
                    }
                };
                if let Err(error) = result {
                    errors.push((pair, error));
                }
            }
            errors
        };
        let mut errors = if policy.workers > 1
            && let Ok(pool) = workers.for_policy(policy)
        {
            pool.install(|| {
                lanes
                    .into_par_iter()
                    .flat_map_iter(finish)
                    .collect::<Vec<_>>()
            })
        } else {
            lanes.into_iter().flat_map(finish).collect()
        };
        errors.sort_by_key(|(pair, _)| *pair);
        apply::finish_errors(
            errors
                .into_iter()
                .map(|(pair, error)| error.context(format!("第 {} 组版本目录", pair + 1))),
        )?;
        if full_run && p.decisions.failed.load(Relaxed) {
            let errors = p.file_errors.lock_ok();
            let detail = errors
                .values()
                .next()
                .map(String::as_str)
                .unwrap_or_default();
            bail!("部分过期版本未清理，已保留相关记录。{detail}");
        }
        Ok(())
    }
    pub fn remove(&self, plan: &Plan, row: &Row, p: &Progress) -> Result<Removal> {
        let side = row.action.target().unwrap();
        let entry = row.action.deletes();
        let source = row.location(&plan.pairs[row.pair].roots[side], side, entry);
        let path = source.0.join(source.1);
        let stamp = if entry {
            row.entry_stamp(side)
        } else {
            row.sides[side].as_ref().unwrap()
        };
        match plan.target_protection(row.pair, side).deletion {
            Deletion::Versions => {
                let store = &self.stores[&(row.pair, side)];
                let removal =
                    store.archive(row.path(side), source, row.link_ancestor(side), stamp, p)?;
                #[cfg(unix)]
                if store.needs_moved_dir_sync()
                    && let Removal::Moved(archived) = &removal
                    && let Err(err) = crate::safety::sync_parent_dir_checked(archived)
                {
                    if let Err(rollback) = self.rollback(plan, row, archived, &path) {
                        return Err(err).context(format!("无法回滚本地存档：{rollback:#}"));
                    }
                    return Err(err);
                }
                if let Removal::Copied(archived) = &removal {
                    let check = (|| -> Result<()> {
                        if let Some(guard) = self.guards.get(store.base()) {
                            guard.verify()?;
                        }
                        crate::safety::sync_parent_dir_checked(archived)?;
                        plan.pairs[row.pair].anchors[side].verify_local()?;
                        // The other side can reappear during a cross-volume copy.
                        plan.validate(row, p, true)?;
                        if entry {
                            stamp.unlink(&path)?;
                        }
                        Ok(())
                    })();
                    if let Err(err) = check {
                        if let Err(rollback) = self.rollback_copied(plan, row) {
                            return Err(err).context(format!("无法回滚跨卷存档：{rollback:#}"));
                        }
                        return Err(err);
                    }
                }
                return Ok(removal);
            }
            Deletion::Recycle => crate::engine::recycle::file(&path)
                .with_context(|| format!("无法移至系统回收站：{}", path.display()))?,
            Deletion::Permanent => stamp
                .unlink(&path)
                .with_context(|| format!("无法删除：{}", path.display()))?,
        }
        Ok(Removal::Discarded)
    }

    pub fn rollback(&self, plan: &Plan, row: &Row, old: &Path, dst: &Path) -> Result<()> {
        let side = row.action.target().unwrap();
        let state = &plan.pairs[row.pair];
        let store = &self.stores[&(row.pair, side)];
        store.checked_parents.lock_ok().invalidate();
        if let Some(guard) = self.guards.get(store.base()) {
            guard.verify()?;
        }
        state.anchors[side].verify_local()?;
        let rel = row.path(side);
        let stamp = store
            .added
            .lock()
            .unwrap()
            .iter()
            .find(|item| item.rel == rel)
            .context("找不到待回滚的版本记录")?
            .file
            .clone();
        // Rollback remains possible after the user cancels. Validate the
        // backup and both parent chains, then restore without overwriting.
        let progress = Progress::default();
        validate(
            store.base(),
            old.strip_prefix(store.base())?,
            Some(&stamp),
            &progress,
            true,
            store.policy.buffer,
        )?;
        let (root, path) = row.location(&state.roots[side], side, row.action.deletes());
        ensure!(
            check_parents(root, path, false)? && root.join(path) == dst,
            "回滚位置已改变"
        );
        moves::rename(old, dst)?;
        store.added.lock_ok().retain(|item| item.rel != rel);
        store
            .retired
            .lock_ok()
            .retain(|(new_rel, _)| new_rel != rel);
        store.restore_displaced(rel)?;
        Ok(())
    }

    pub fn rollback_copied(&self, plan: &Plan, row: &Row) -> Result<()> {
        let side = row.action.target().unwrap();
        let Some(store) = self.stores.get(&(row.pair, side)) else {
            return Ok(());
        };
        store.checked_parents.lock_ok().invalidate();
        let rel = row.path(side);
        let has_displaced = store.displaced.lock_ok().contains_key(rel);
        // For timestamped styles (Folder/File), keep a cross-device copy if live
        // publication fails (preserves existing behavior). For Style::Replace,
        // always roll back the uncommitted latest/<rel> copy so retries and prior
        // backups stay consistent.
        if !has_displaced && store.rule.style != Style::Replace {
            return Ok(());
        }
        if let Some(guard) = self.guards.get(store.base()) {
            guard.verify()?;
        }
        let target_saved = {
            let added = store.added.lock_ok();
            added.iter().rev().find(|item| item.rel == rel).cloned()
        };
        if let Some(saved) = &target_saved {
            let backup = store.loc.rel(saved)?;
            let dst = store.loc.base.join(&backup);
            let progress = Progress::default();
            // Do not remove the last known good copy after a failed
            // publication. A timestamp match alone is insufficient here.
            let state = &plan.pairs[row.pair];
            state.anchors[side].verify_local()?;
            row.validate_side(state, side, &progress, true)?;
            let mut expected = saved.file.clone();
            if expected.extra().link.is_none() {
                let live = row.physical(state, side, row.action.deletes());
                let hash = fingerprint(&live, &progress, store.policy.buffer)?;
                ensure!(
                    expected.hash.is_none_or(|h| h == hash),
                    "原件内容已改变，已保留存档"
                );
                expected.hash = Some(hash);
            }
            validate(
                store.base(),
                &backup,
                Some(&expected),
                &progress,
                true,
                store.policy.buffer,
            )?;
            row.validate_side(state, side, &progress, false)?;
            if let Some(guard) = self.guards.get(store.base()) {
                guard.verify()?;
            }
            saved
                .file
                .unlink(&dst)
                .with_context(|| format!("无法清理未提交的新版本：{}", dst.display()))?;
        }
        // Only mutate `added`/`retired` after unlink succeeded.
        {
            let mut added = store.added.lock_ok();
            if let Some(pos) = added.iter().rposition(|item| item.rel == rel) {
                added.remove(pos);
            }
        }
        store
            .retired
            .lock_ok()
            .retain(|(new_rel, _)| new_rel != rel);
        store.restore_displaced(rel)?;
        Ok(())
    }
}

fn verify_parked(
    base: &Path,
    temp: &Path,
    stamp: &Stamp,
    buffer: usize,
    p: &Progress,
) -> Result<()> {
    apply::validate_preview(base, temp.strip_prefix(base)?, Some(stamp), p, true, buffer)
}

impl Store {
    fn restore_displaced(&self, rel: &Path) -> Result<()> {
        let entry = self.displaced.lock_ok().get(rel).cloned();
        if let Some((temp, dst, stamp)) = entry {
            verify_parked(
                self.base(),
                &temp,
                &stamp,
                self.policy.buffer,
                &Progress::default(),
            )?;
            moves::rename(&temp, &dst)
                .with_context(|| format!("无法恢复旧历史版本：{}", dst.display()))?;
            self.displaced.lock_ok().remove(rel);
        }
        Ok(())
    }
}

#[derive(Clone)]
enum Origin {
    Bridge(std::sync::Arc<bridge::Bridge>, PathBuf),
    Local(std::sync::Arc<Location>, Option<legacy::Source>),
    Remote(std::sync::Arc<remote::Remote>, PathBuf),
}
#[derive(Clone)]
pub struct Version {
    origin: Origin,
    saved: Saved,
    pub side: usize,
}
impl Version {
    pub fn name(&self) -> &Path {
        &self.saved.rel
    }
    pub fn size(&self) -> u64 {
        self.saved.file.size
    }
    pub fn kind(&self) -> Option<&'static str> {
        if self.saved.file.dir {
            Some("空目录")
        } else if self.saved.file.extra().link.is_some() {
            Some("符号链接")
        } else {
            self.saved.file.document_label()
        }
    }
    pub fn time(&self) -> String {
        self.saved.time.format("%Y-%m-%d %H:%M:%S").to_string()
    }
    pub fn directory(&self) -> Option<PathBuf> {
        if let Origin::Bridge(b, path) = &self.origin {
            return b.local_base()?.join(path).parent().map(Path::to_owned);
        }
        let Origin::Local(loc, legacy) = &self.origin else {
            return None;
        };
        let rel = match legacy {
            Some(source) => source.rel.clone(),
            None => loc.rel(&self.saved).ok()?,
        };
        Some(loc.base.join(rel).parent()?.to_owned())
    }
    /// A folder is scoped to the same archive, side and run. Replacement
    /// archives have no common run timestamp, only one entry per path.
    pub fn folder_group(&self, all: &[Self]) -> Vec<Self> {
        let Some(parent) = self.name().parent() else {
            return vec![self.clone()];
        };
        all.iter()
            .filter(|other| {
                self.side == other.side
                    && other.name().starts_with(parent)
                    && self.saved.style == other.saved.style
                    && (self.saved.style == Style::Replace
                        || (self.saved.time == other.saved.time
                            && self.saved.pid == other.saved.pid))
                    && self.same_store(other)
            })
            .cloned()
            .collect()
    }

    // All origins stay alive throughout grouping. Match Arc identity, even
    // when two independent archive sessions have the same on-disk path.
    fn store_key(&self) -> (std::mem::Discriminant<Origin>, *const ()) {
        let ptr = match &self.origin {
            Origin::Bridge(a, _) => std::sync::Arc::as_ptr(a).cast(),
            Origin::Remote(a, _) => std::sync::Arc::as_ptr(a).cast(),
            Origin::Local(a, _) => std::sync::Arc::as_ptr(a).cast(),
        };
        (std::mem::discriminant(&self.origin), ptr)
    }

    fn same_store(&self, other: &Self) -> bool {
        self.store_key() == other.store_key()
    }

    #[cfg(test)]
    pub fn restore(&self, data: &Path, p: &Progress) -> Result<PathBuf> {
        Ok(Self::restore_group(std::slice::from_ref(self), data, p)?.remove(0))
    }

    pub(super) fn restore_batches<'a>(
        items: &'a [Self],
        p: &Progress,
    ) -> Result<Vec<Vec<&'a Self>>> {
        #[derive(Default)]
        struct Store<'a> {
            occurrences: HashMap<&'a Path, usize>,
            indices: Vec<usize>,
        }
        let mut stores = HashMap::new();
        let mut batches = Vec::new();
        for item in items {
            p.check()?;
            let store = stores
                .entry(item.store_key())
                .or_insert_with(Store::default);
            // The kth occurrence belongs in this store's kth batch.
            // Create batches lazily to preserve cross-store ordering.
            let count = store.occurrences.entry(item.name()).or_default();
            if *count == store.indices.len() {
                store.indices.push(batches.len());
                batches.push(Vec::new());
            }
            batches[store.indices[*count]].push(item);
            *count += 1;
        }
        Ok(batches)
    }

    pub fn restore_batch(items: &[Self], data: &Path, p: &Progress) -> Result<Vec<PathBuf>> {
        ensure!(!items.is_empty(), "没有选择版本");
        p.set_phase(Phase::Transferring);
        let mut restored = Vec::with_capacity(items.len());
        for batch in Self::restore_batches(items, p)? {
            p.check()?;
            restored.extend(Self::restore_refs(&batch, data, p)?);
        }
        Ok(restored)
    }

    #[cfg(test)]
    pub fn restore_group(items: &[Self], data: &Path, p: &Progress) -> Result<Vec<PathBuf>> {
        Self::restore_refs(&items.iter().collect::<Vec<_>>(), data, p)
    }

    fn restore_refs(items: &[&Self], data: &Path, p: &Progress) -> Result<Vec<PathBuf>> {
        let first = items.first().context("没有选择版本")?;
        let mut seen = std::collections::HashSet::new();
        for item in items {
            p.check()?;
            ensure!(
                first.same_store(item) && seen.insert(item.name()),
                "恢复来源或目标路径冲突"
            );
            permissions::supported(item.saved.metadata)?;
        }
        let _lock = apply::local_lock(data)?;
        #[cfg(any(windows, target_os = "macos"))]
        let _activity = activity::begin();
        let mut paths = Vec::with_capacity(items.len());
        let mut run = |item: &Self, result: Result<PathBuf>| -> Result<()> {
            paths.push(result.with_context(|| {
                format!(
                    "已恢复 {} 项，恢复失败：{}",
                    paths.len(),
                    item.name().display()
                )
            })?);
            p.done.fetch_add(1, Relaxed);
            Ok(())
        };
        match &first.origin {
            Origin::Bridge(b, _) => {
                let guard = b.restore_lock(p)?;
                for item in items {
                    p.check()?;
                    let Origin::Bridge(_, path) = &item.origin else {
                        unreachable!()
                    };
                    run(item, b.restore(&item.saved, path, &guard, p))?;
                }
            }
            Origin::Remote(server, _) => {
                server.wait_root(p)?;
                let _lease = remote::Lease::hold(server.clone(), p)?;
                for item in items {
                    p.check()?;
                    let Origin::Remote(_, path) = &item.origin else {
                        unreachable!()
                    };
                    run(
                        item,
                        server.restore_version(path, &item.saved.file, item.name(), p),
                    )?;
                }
            }
            Origin::Local(loc, _) => {
                let writer = dir_lock::Writers::hold([&loc.root], p)?;
                let policy = Policy::for_roots(&loc.base, &loc.root, &Default::default());
                for item in items {
                    p.check()?;
                    writer.verify()?;
                    run(item, item.restore_local(&writer, policy, p))?;
                }
            }
        }
        Ok(paths)
    }

    fn restore_local(
        &self,
        writer: &dir_lock::Writers,
        policy: Policy,
        p: &Progress,
    ) -> Result<PathBuf> {
        let Origin::Local(loc, legacy) = &self.origin else {
            unreachable!()
        };
        let rel = match legacy {
            Some(source) => source.rel.clone(),
            None => loc.rel(&self.saved)?,
        };
        if let Some(source) = legacy {
            check_parents(&loc.base, &rel, false)?;
            source.verify(loc, &self.saved)?;
        }
        let src = loc.base.join(&rel);
        validate(
            &loc.base,
            &rel,
            Some(&self.saved.file),
            p,
            true,
            policy.buffer,
        )?;
        // Restoring through a directory link could now reach a different
        // volume. Place this recovery in a sibling folder inside the root.
        let recovered;
        let output = if let Some(prefix) = &self.saved.linked_parent {
            let suffix = self.saved.rel.strip_prefix(prefix)?;
            ensure!(
                !suffix.as_os_str().is_empty()
                    && prefix
                        .components()
                        .all(|c| matches!(c, Component::Normal(_))),
                "历史中的链接路径无效"
            );
            let mut name = prefix.file_name().context("历史缺少链接名称")?.to_owned();
            name.push(format!(
                " (恢复 {})",
                Local::now().format("%Y%m%d-%H%M%S-%f")
            ));
            let folder = prefix.with_file_name(name);
            check_parents(&loc.root, &folder, true)?;
            fs::create_dir(loc.root.join(&folder))?;
            recovered = folder.join(suffix);
            &recovered
        } else {
            &self.saved.rel
        };
        check_parents(&loc.root, output, true)?;
        let mut target = loc.root.join(output);
        if leaf_metadata(&target, true)?.is_some() {
            let mut name = target
                .file_stem()
                .or_else(|| target.file_name())
                .context("恢复目标缺少文件名")?
                .to_owned();
            name.push(format!(
                " (恢复 {})",
                Local::now().format("%Y%m%d-%H%M%S-%f")
            ));
            if let Some(ext) = target.extension() {
                name.push(".");
                name.push(ext)
            }
            target.set_file_name(name);
        }
        if self.saved.file.dir {
            legacy
                .as_ref()
                .context("缺少空目录来源")?
                .verify(loc, &self.saved)?;
            p.check()?;
            writer.verify()?;
            fs::create_dir(&target)?;
            return Ok(target);
        }
        if let Some(link) = &self.saved.file.extra().link {
            let tmp = link.stage(&target, self.saved.file.modified)?;
            permissions::link(&src, &tmp.path, self.saved.metadata)?;
            validate(
                &loc.base,
                &rel,
                Some(&self.saved.file),
                p,
                false,
                policy.buffer,
            )?;
            check_parents(&loc.root, output, false)?;
            writer.verify()?;
            tmp.check(link)?;
            tmp.publish(&target, None, p)?;
            return Ok(target);
        }
        let mut tmp = transfer::stage(&target)?;
        let options = transfer::Options {
            verify: true,
            flush: true,
            metadata: self.saved.metadata,
        };
        transfer::copy(&src, &mut tmp, &self.saved.file, policy, options, p)?;
        validate(
            &loc.base,
            &rel,
            Some(&self.saved.file),
            p,
            false,
            policy.buffer,
        )?;
        check_parents(&loc.root, output, false)?;
        writer.verify()?;
        if let Some(source) = legacy {
            source.verify(loc, &self.saved)?;
        }
        let tmp = apply::Staged::capture_copy(tmp, self.saved.file.modified)?;
        tmp.publish(&target, false)?;
        Ok(target)
    }
}
#[cfg(test)]
pub fn list(job: &Job, pair: usize, data: &Path) -> Result<Vec<Version>> {
    list_with_progress(job, pair, data, &Progress::default())
}
pub fn list_with_progress(
    job: &Job,
    pair: usize,
    data: &Path,
    p: &Progress,
) -> Result<Vec<Version>> {
    let paths = &job.pairs[pair];
    let at = Local::now();
    let mut versions = Vec::new();
    for (side, path) in [&paths.left, &paths.right].into_iter().enumerate() {
        p.check()?;
        if path.is_empty() {
            continue;
        }
        let folder = &job.protection_for(pair).folder;
        if !folder.is_empty() && (remote::is_remote(folder) || remote::is_remote(path)) {
            std::sync::Arc::new(bridge::Bridge::open(
                job,
                (pair, side),
                data,
                at,
                at,
                None,
                p,
            )?)
            .list(side, p, &mut versions, None)?;
            continue;
        }
        if remote::is_remote(path) {
            server::list(
                path,
                job.links_for(pair) == LinkMode::Direct,
                side,
                at,
                p,
                &mut versions,
            )?;
            continue;
        }
        let loc = std::sync::Arc::new(Location::open(
            &crate::paths::resolve(path, at)?,
            job.protection_for(pair),
            data,
            at,
        )?);
        let mut known = std::collections::HashSet::new();
        for saved in loc.load()? {
            p.check()?;
            known.insert(loc.rel(&saved)?);
            if loc.valid(&saved)? {
                versions.push(Version {
                    origin: Origin::Local(loc.clone(), None),
                    saved,
                    side,
                })
            }
        }
        legacy::discover(&loc, side, job.links_for(pair), &known, p, &mut versions)?;
    }
    versions.sort_unstable_by(|a, b| {
        b.saved
            .time
            .cmp(&a.saved.time)
            .then_with(|| a.name().cmp(b.name()))
    });
    Ok(versions)
}

#[test]
fn replace_cleanup_waits_for_a_successful_commit_and_protects_other_writers() {
    for case in ["normal", "failed", "index", "replaced"] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let left = root.join("left");
        let right = root.join("right");
        fs::create_dir(&left).unwrap();
        fs::create_dir(&right).unwrap();
        let mut job = Job::default();
        job.pairs[0].left = left.display().to_string();
        job.pairs[0].right = right.display().to_string();
        job.protection.deletion = Deletion::Versions;
        job.protection.style = Style::Replace;
        let p = Progress::default();
        let plan = compare(job, &root.join("data"), &p).unwrap();
        let store = Store::new(&plan, 0, 1, Local::now()).unwrap();
        let rel = PathBuf::from("report");
        let latest = right.join(".shadowfilesync/versions/latest/report");
        fs::create_dir_all(latest.parent().unwrap()).unwrap();
        let parked = latest.with_file_name(".shadow-old-test.sfs_tmp");
        fs::write(&parked, b"old").unwrap();
        let mut stamp = Stamp::read(&parked.metadata().unwrap()).unwrap();
        stamp.hash = Some(transfer::digest(b"old"));
        store
            .displaced
            .lock_ok()
            .insert(rel.clone(), (parked.clone(), latest.clone(), stamp.clone()));
        fs::write(&latest, b"new").unwrap();
        store.added.lock_ok().push(Saved {
            rel,
            file: Stamp::read(&latest.metadata().unwrap()).unwrap(),
            time: Local::now(),
            scoped: false,
            pid: 1,
            style: Style::Replace,
            metadata: Default::default(),
            linked_parent: None,
        });
        if case == "index" {
            fs::create_dir_all(&store.loc.index).unwrap();
        }
        if case == "replaced" {
            fs::rename(&parked, right.join("previous")).unwrap();
            fs::write(&parked, b"abc").unwrap();
            File::options()
                .write(true)
                .open(&parked)
                .unwrap()
                .set_modified(stamp.modified)
                .unwrap();
        }
        let result = store.finish(
            case != "failed",
            case != "failed",
            &Retention {
                plan: &plan,
                pair: 0,
                p: &p,
            },
            &dir_lock::Writers::default(),
        );
        assert_eq!(result.is_err(), case == "index", "{case}: {result:?}");
        assert_eq!(fs::read(&latest).unwrap(), b"new");
        match case {
            "normal" => assert!(!parked.exists()),
            "replaced" => assert_eq!(fs::read(&parked).unwrap(), b"abc"),
            _ => assert_eq!(fs::read(&parked).unwrap(), b"old"),
        }
    }
}

#[cfg(unix)]
#[test]
fn archives_untrusted_moved_sync_and_touched_local_dirs() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let left = root.join("left");
    let right = root.join("right");
    fs::create_dir_all(left.join("sub")).unwrap();
    fs::create_dir_all(right.join("sub")).unwrap();
    fs::write(left.join("sub/file.txt"), b"updated-content").unwrap();
    fs::write(right.join("sub/file.txt"), b"old").unwrap();

    let mut job = Job {
        mode: Mode::Mirror,
        ..Default::default()
    };
    job.pairs[0].left = left.display().to_string();
    job.pairs[0].right = right.display().to_string();
    job.protection.deletion = Deletion::Versions;
    job.protection.style = Style::Folder;

    let p = Progress::default();
    let plan = compare(job, &root.join("data"), &p).unwrap();
    let row = plan
        .rows
        .iter()
        .find(|r| r.rel == Path::new("sub/file.txt"))
        .unwrap();
    let archives = Archives::prepare(
        &plan,
        &[row],
        &std::collections::HashSet::new(),
        &mut remote::CreatedParents::default(),
        &p,
    )
    .unwrap();
    #[cfg(target_os = "linux")]
    let mut archives = archives;

    #[cfg(target_os = "linux")]
    {
        let store = archives.stores.get_mut(&(0, 1)).unwrap();
        store.syncfs_trusted = true;
        assert!(!store.needs_moved_dir_sync());
        store.syncfs_trusted = false;
        assert!(store.needs_moved_dir_sync());
    }
    #[cfg(not(target_os = "linux"))]
    assert!(archives.stores[&(0, 1)].needs_moved_dir_sync());

    let Removal::Moved(archived) = archives.remove(&plan, row, &p).unwrap() else {
        panic!("expected same-filesystem move archive");
    };
    let touched: std::collections::HashSet<PathBuf> =
        archives.touched_local_dirs().into_iter().collect();
    for ancestor in archived.ancestors().skip(1) {
        if !ancestor.starts_with(&right) {
            break;
        }
        assert!(
            touched.contains(ancestor),
            "missing touched archive dir: {}",
            ancestor.display()
        );
        if ancestor == right {
            break;
        }
    }
}

#[test]
fn store_archive_checked_parents_caches_siblings_and_invalidates_after_wait_epoch() {
    for style in [Style::Folder, Style::Replace] {
        let tmp = tempfile::tempdir().unwrap();
        let left = tmp.path().join("left");
        let right = tmp.path().join("right");
        let vault = tmp.path().join("vault");
        let data = tmp.path().join("data");
        fs::create_dir(&left).unwrap();
        fs::create_dir_all(right.join("a/b")).unwrap();
        fs::create_dir(&vault).unwrap();
        for i in 0..6 {
            fs::write(right.join(format!("a/b/f_{i}.txt")), format!("old-{i}")).unwrap();
        }

        let mut job = Job {
            mode: Mode::Mirror,
            ..Default::default()
        };
        job.pairs[0].left = left.display().to_string();
        job.pairs[0].right = right.display().to_string();
        job.protection.deletion = Deletion::Versions;
        job.protection.style = style;
        job.protection.folder = vault.display().to_string();

        let p = Progress::default();
        let plan = compare(job.clone(), &data, &p).unwrap();
        plan.apply(&p).unwrap();
        let archived = list(&job, 0, &data).unwrap();
        assert_eq!(archived.len(), 6);
    }

    // Pause/resume (`wait_epoch` bump) must invalidate `Store::checked_parents` so a
    // symlink-swapped archive directory is immediately caught on the next `Store::archive`.
    #[cfg(unix)]
    {
        let tmp = tempfile::tempdir().unwrap();
        let left = tmp.path().join("left");
        let right = tmp.path().join("right");
        let vault = tmp.path().join("vault");
        let outside = tmp.path().join("outside");
        let data = tmp.path().join("data");
        fs::create_dir(&left).unwrap();
        fs::create_dir_all(right.join("sub")).unwrap();
        fs::create_dir(&vault).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(right.join("sub/f0.txt"), "v0").unwrap();
        fs::write(right.join("sub/f1.txt"), "v1").unwrap();

        let mut job = Job {
            mode: Mode::Mirror,
            ..Default::default()
        };
        job.pairs[0].left = left.display().to_string();
        job.pairs[0].right = right.display().to_string();
        job.protection.deletion = Deletion::Versions;
        job.protection.style = Style::Replace;
        job.protection.folder = vault.display().to_string();

        let p = Progress::default();
        let plan = compare(job, &data, &p).unwrap();
        let row0 = plan
            .rows
            .iter()
            .find(|r| r.rel == Path::new("sub/f0.txt"))
            .unwrap();
        let row1 = plan
            .rows
            .iter()
            .find(|r| r.rel == Path::new("sub/f1.txt"))
            .unwrap();
        let archives = Archives::prepare(
            &plan,
            &[row0, row1],
            &std::collections::HashSet::new(),
            &mut remote::CreatedParents::default(),
            &p,
        )
        .unwrap();

        let Removal::Moved(first_archived) = archives.remove(&plan, row0, &p).unwrap() else {
            panic!("expected same-fs move");
        };
        let sub_archive_dir = first_archived.parent().unwrap().to_owned();
        assert!(sub_archive_dir.is_dir());

        // Simulate pause/resume and swap the cached archive parent dir with a symlink.
        p.toggle_pause();
        fs::remove_dir_all(&sub_archive_dir).unwrap();
        std::os::unix::fs::symlink(&outside, &sub_archive_dir).unwrap();
        p.toggle_pause();

        let err = archives
            .remove(&plan, row1, &p)
            .err()
            .expect("symlinked archive parent must be rejected after wait_epoch bump");
        assert!(
            format!("{err:#}").contains("链接") || format!("{err:#}").contains("父目录"),
            "unexpected error: {err:#}"
        );
        assert!(right.join("sub/f1.txt").exists());
        assert!(fs::read_dir(&outside).unwrap().next().is_none());
    }
}

#[test]
fn archive_parents_generation_blocks_stale_repopulation_after_rollback_or_pause() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let left = root.join("left");
    let right = root.join("right");
    let vault = root.join("vault");
    let data = root.join("data");
    fs::create_dir(&left).unwrap();
    fs::create_dir_all(right.join("sub")).unwrap();
    fs::create_dir_all(vault.join("a/b")).unwrap();
    fs::write(right.join("sub/f0.txt"), "v0").unwrap();

    let p = Progress::default();
    let mut parents = ArchiveParents::new();
    let backup = Path::new("a/b/file.txt");

    // 1. Pre-rollback race: Worker A captures `gen_before_rollback`, releases lock for
    // `check_parents`, then `invalidate()` runs (e.g. `Archives::rollback`), without
    // changing `wait_epoch`/`failed`/`retries`. Worker A must NOT repopulate the cache.
    parents.refresh_if_stale(&p);
    let gen_before_rollback = parents.generation;
    parents.invalidate();
    assert_ne!(parents.generation, gen_before_rollback);
    assert!(!parents.try_note_verified(&p, gen_before_rollback, &vault, backup));
    assert_eq!(parents.cache.lookup(&vault, backup), None);

    // 2. Pre-pause race: Worker A captures `gen_before_pause`, pause/resume occurs, and
    // Worker B calls `refresh_if_stale(&p)` (catching up `last_wait_epoch` to current).
    // Worker A's stale `gen_before_pause` must NOT repopulate the freshly refreshed cache.
    let gen_before_pause = parents.generation;
    p.toggle_pause();
    p.toggle_pause();
    assert!(parents.refresh_if_stale(&p));
    assert_ne!(parents.generation, gen_before_pause);
    assert!(!parents.try_note_verified(&p, gen_before_pause, &vault, backup));
    assert_eq!(parents.cache.lookup(&vault, backup), None);

    // 3. Matching generation with fresh progress succeeds and caches the verified parents.
    let gen_fresh = parents.generation;
    assert!(parents.try_note_verified(&p, gen_fresh, &vault, backup));
    assert_eq!(parents.cache.lookup(&vault, backup), Some(true));

    // 4. End-to-end check: `Archives::rollback` clears cache AND advances generation.
    let mut job = Job {
        mode: Mode::Mirror,
        ..Default::default()
    };
    job.pairs[0].left = left.display().to_string();
    job.pairs[0].right = right.display().to_string();
    job.protection.deletion = Deletion::Versions;
    job.protection.style = Style::Replace;
    job.protection.folder = vault.display().to_string();

    let plan = compare(job, &data, &p).unwrap();
    let row0 = plan
        .rows
        .iter()
        .find(|r| r.rel == Path::new("sub/f0.txt"))
        .unwrap();
    let archives = Archives::prepare(
        &plan,
        &[row0],
        &std::collections::HashSet::new(),
        &mut remote::CreatedParents::default(),
        &p,
    )
    .unwrap();
    let Removal::Moved(archived) = archives.remove(&plan, row0, &p).unwrap() else {
        panic!("expected same-fs move");
    };
    let store = &archives.stores[&(0, 1)];
    let (gen_before, cached_rel) = {
        let guard = store.checked_parents.lock_ok();
        let rel = archived.strip_prefix(store.base()).unwrap().to_owned();
        assert_eq!(guard.cache.lookup(store.base(), &rel), Some(true));
        (guard.generation, rel)
    };
    archives
        .rollback(&plan, row0, &archived, &right.join("sub/f0.txt"))
        .unwrap();
    {
        let mut guard = store.checked_parents.lock_ok();
        assert_ne!(guard.generation, gen_before);
        assert_eq!(guard.cache.lookup(store.base(), &cached_rel), None);
        assert!(!guard.try_note_verified(&p, gen_before, store.base(), &cached_rel));
        assert_eq!(guard.cache.lookup(store.base(), &cached_rel), None);
    }

    // 5. While paused (`waiting_for_input() == true`), `ArchiveParents` must neither
    //    serve cached hits nor populate new entries.
    {
        let mut guard = store.checked_parents.lock_ok();
        guard.refresh_if_stale(&p);
        let gen_ok = guard.generation;
        assert!(guard.try_note_verified(&p, gen_ok, store.base(), &cached_rel));
        assert_eq!(guard.cache.lookup(store.base(), &cached_rel), Some(true));

        p.toggle_pause();
        assert!(p.waiting_for_input());
        assert!(guard.refresh_if_stale(&p));
        let gen_paused = guard.generation;
        assert_eq!(guard.cache.lookup(store.base(), &cached_rel), None);
        assert!(!guard.try_note_verified(&p, gen_paused, store.base(), &cached_rel));
        assert_eq!(guard.cache.lookup(store.base(), &cached_rel), None);
        p.toggle_pause();
    }

    // 6. `Store::archive` failure invalidates `checked_parents` (clears cache and bumps
    //    generation) before returning `Err`.
    {
        // Re-populate cache for `cached_rel` first.
        {
            let mut guard = store.checked_parents.lock_ok();
            guard.refresh_if_stale(&p);
            let gen_ok = guard.generation;
            assert!(guard.try_note_verified(&p, gen_ok, store.base(), &cached_rel));
            assert_eq!(guard.cache.lookup(store.base(), &cached_rel), Some(true));
        }
        let gen_before_err = store.checked_parents.lock_ok().generation;
        // Remove the source file so `archive_result` fails inside `Store::archive`.
        fs::remove_file(right.join("sub/f0.txt")).unwrap();
        let stamp = row0.sides[1].as_ref().unwrap();
        assert!(
            store
                .archive(
                    Path::new("sub/f0.txt"),
                    (&right, Path::new("sub/f0.txt")),
                    None,
                    stamp,
                    &p,
                )
                .is_err()
        );
        let guard = store.checked_parents.lock_ok();
        assert_ne!(guard.generation, gen_before_err);
        assert_eq!(guard.cache.lookup(store.base(), &cached_rel), None);
    }
}

#[cfg(unix)]
#[test]
fn store_archive_rechecks_parents_after_pause_during_portable_hash_and_replace_validate() {
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();

    // Case 1: `portable_history` + `Style::Folder` — pause/symlink swap during `fingerprint`.
    {
        let left = root.join("p_left");
        let right = root.join("p_right");
        let vault = root.join("p_vault");
        let outside = root.join("p_outside");
        let data = root.join("p_data");
        fs::create_dir(&left).unwrap();
        fs::create_dir_all(right.join("sub")).unwrap();
        fs::create_dir(&vault).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(right.join("sub/doc.txt"), "portable-payload").unwrap();

        let mut job = Job {
            mode: Mode::TwoWay,
            portable_history: true,
            ..Default::default()
        };
        job.pairs[0].left = left.display().to_string();
        job.pairs[0].right = right.display().to_string();
        job.protection.deletion = Deletion::Versions;
        job.protection.style = Style::Folder;
        job.protection.folder = vault.display().to_string();

        let p = Progress::default();
        // Establish baseline so `tracked` is true and `portable` activates on next deletion.
        compare(job.clone(), &data, &p).unwrap().apply(&p).unwrap();
        fs::remove_file(left.join("sub/doc.txt")).unwrap();

        let plan = compare(job, &data, &p).unwrap();
        let row = plan
            .rows
            .iter()
            .find(|r| r.rel == Path::new("sub/doc.txt"))
            .unwrap();
        let archives = Archives::prepare(
            &plan,
            &[row],
            &std::collections::HashSet::new(),
            &mut remote::CreatedParents::default(),
            &p,
        )
        .unwrap();
        let store = &archives.stores[&(0, 1)];
        assert!(store.portable);
        let stamp = row.sides[1].as_ref().unwrap();
        assert!(stamp.hash.is_none());

        let versions_root = store.loc.base.join(&store.loc.prefix);
        let mut hook_ran = false;
        let err = store
            .archive_with_hooks(
                Path::new("sub/doc.txt"),
                (&right, Path::new("sub/doc.txt")),
                None,
                stamp,
                &p,
                || {
                    hook_ran = true;
                    // Locate the created timestamp folder inside `versions_root` and replace its
                    // `sub` directory with a symlink pointing outside the vault, then bump
                    // wait_epoch to simulate a pause during `fingerprint`.
                    let stamp_dir = fs::read_dir(&versions_root)
                        .unwrap()
                        .map(|e| e.unwrap().path())
                        .find(|path| path.join("sub").is_dir())
                        .expect("archive parent directory created before fingerprint");
                    let sub_dir = stamp_dir.join("sub");
                    fs::remove_dir(&sub_dir).unwrap();
                    symlink(&outside, &sub_dir).unwrap();
                    p.bump_wait_epoch();
                },
                || {},
            )
            .err()
            .expect("expected error after portable hash pause");
        assert!(hook_ran);
        assert!(
            format!("{err:#}").contains("链接"),
            "expected symlink rejection after portable hash pause, got: {err:#}"
        );
        assert_eq!(
            fs::read_dir(&outside).unwrap().count(),
            0,
            "outside directory must not receive archived files"
        );
        assert_eq!(
            fs::read_to_string(right.join("sub/doc.txt")).unwrap(),
            "portable-payload",
            "source file must remain untouched"
        );
    }

    // Case 2: `Style::Replace` — pause/symlink swap during `validate_preview` before parking old.
    {
        let left = root.join("r_left");
        let right = root.join("r_right");
        let vault = root.join("r_vault");
        let outside = root.join("r_outside");
        let data = root.join("r_data");
        fs::create_dir(&left).unwrap();
        fs::create_dir_all(right.join("sub")).unwrap();
        fs::create_dir(&vault).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(right.join("sub/doc.txt"), "v1-archived").unwrap();

        let mut job = Job {
            mode: Mode::Mirror,
            ..Default::default()
        };
        job.pairs[0].left = left.display().to_string();
        job.pairs[0].right = right.display().to_string();
        job.protection.deletion = Deletion::Versions;
        job.protection.style = Style::Replace;
        job.protection.folder = vault.display().to_string();

        let p = Progress::default();
        // First mirror deletes `right/sub/doc.txt` into the vault's `latest/sub/doc.txt` so
        // `old.is_some()` on the next replacement.
        compare(job.clone(), &data, &p).unwrap().apply(&p).unwrap();

        // Recreate `right/sub/doc.txt` with v2 content so next archive replaces existing v1 in vault.
        fs::create_dir_all(right.join("sub")).unwrap();
        fs::write(right.join("sub/doc.txt"), "v2-live").unwrap();
        let plan = compare(job, &data, &p).unwrap();
        let row = plan
            .rows
            .iter()
            .find(|r| r.rel == Path::new("sub/doc.txt"))
            .unwrap();
        let archives = Archives::prepare(
            &plan,
            &[row],
            &std::collections::HashSet::new(),
            &mut remote::CreatedParents::default(),
            &p,
        )
        .unwrap();
        let store = &archives.stores[&(0, 1)];
        let stamp = row.sides[1].as_ref().unwrap();
        let latest_sub = store.loc.base.join(&store.loc.prefix).join("latest/sub");
        assert_eq!(
            fs::read_to_string(latest_sub.join("doc.txt")).unwrap(),
            "v1-archived"
        );

        let moved_sub = root.join("r_moved_sub");
        let mut hook_ran = false;
        let err = store
            .archive_with_hooks(
                Path::new("sub/doc.txt"),
                (&right, Path::new("sub/doc.txt")),
                None,
                stamp,
                &p,
                || {},
                || {
                    hook_ran = true;
                    // Swap `latest/sub` to a symlink pointing outside the vault, then bump
                    // wait_epoch to simulate a pause during `validate_preview`.
                    fs::rename(&latest_sub, &moved_sub).unwrap();
                    symlink(&outside, &latest_sub).unwrap();
                    p.bump_wait_epoch();
                },
            )
            .err()
            .expect("expected error after validate_preview pause");
        assert!(hook_ran);
        assert!(
            format!("{err:#}").contains("链接"),
            "expected symlink rejection after validate_preview pause, got: {err:#}"
        );
        assert_eq!(
            fs::read_dir(&outside).unwrap().count(),
            0,
            "outside directory must not receive parked or archived files"
        );
        assert_eq!(
            fs::read_to_string(right.join("sub/doc.txt")).unwrap(),
            "v2-live",
            "live source file must remain untouched"
        );
        assert_eq!(
            fs::read_to_string(moved_sub.join("doc.txt")).unwrap(),
            "v1-archived",
            "original archived version must remain untouched"
        );
    }
}
