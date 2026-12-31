//! Fallback when native recursive watches exhaust the OS quota. Keep only
//! a fingerprint of the trigger set, never a second copy of the file index.
//! The fingerprint schedules a normal comparison. It cannot authorize writes.
use super::*;
use twox_hash::XxHash3_128;

const MAX_TRACKED_PATHS: usize = 8192;

#[derive(Default)]
struct Snapshot {
    count: usize,
    sum: u128,
    tracked: Option<std::collections::HashMap<PathBuf, u128>>,
}

impl PartialEq for Snapshot {
    fn eq(&self, other: &Self) -> bool {
        self.count == other.count && self.sum == other.sum
    }
}
impl Eq for Snapshot {}

impl Snapshot {
    fn new() -> Self {
        Self {
            count: 0,
            sum: 0,
            tracked: Some(std::collections::HashMap::new()),
        }
    }

    fn diff(
        &self,
        prev: &Self,
        fallback_root: Option<&Path>,
        ignore: Option<(&Path, &str)>,
    ) -> Option<(PathBuf, &'static str)> {
        if self == prev {
            return None;
        }
        let skipped = |path: &Path, action: &str| {
            ignore.is_some_and(|(ig_path, ig_action)| path == ig_path && action == ig_action)
        };
        if let (Some(curr), Some(old)) = (&self.tracked, &prev.tracked) {
            for (path, hash) in curr {
                match old.get(path) {
                    None if !skipped(path, "Create") => return Some((path.clone(), "Create")),
                    Some(prev_hash) if prev_hash != hash && !skipped(path, "Update") => {
                        return Some((path.clone(), "Update"));
                    }
                    _ => (),
                }
            }
            for path in old.keys() {
                if !curr.contains_key(path) && !skipped(path, "Delete") {
                    return Some((path.clone(), "Delete"));
                }
            }
            return None;
        }
        // In coarse mode (`tracked` overflowed MAX_TRACKED_PATHS), we only know
        // that *something* changed (`self != prev`), never which path changed.
        // Never suppress `fallback_root` via `ignore`, or concurrent edits made
        // during command execution would be silently dropped.
        fallback_root.map(|root| (root.to_path_buf(), "Update"))
    }

    fn record(&mut self, path: &Path, meta: &Metadata) -> Result<()> {
        let mut h = XxHash3_128::default();
        let name = path.as_os_str().as_encoded_bytes();
        h.write(&name.len().to_le_bytes());
        h.write(name);
        h.write(&[
            meta.is_dir() as u8,
            meta.is_symlink() as u8,
            meta.permissions().readonly() as u8,
        ]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            h.write(&meta.dev().to_le_bytes());
            h.write(&meta.ino().to_le_bytes());
            h.write(&meta.mode().to_le_bytes());
            if !meta.is_dir() {
                h.write(&meta.ctime().to_le_bytes());
                h.write(&meta.ctime_nsec().to_le_bytes());
            }
        }
        // Internal lock and history writes also change the containing
        // folder's time. Hash its entries instead of its modification time.
        if !meta.is_dir() {
            h.write(&meta.len().to_le_bytes());
            let time = meta.modified()?.duration_since(SystemTime::UNIX_EPOCH);
            h.write(&[time.is_err() as u8]);
            h.write(
                &time
                    .unwrap_or_else(|e| e.duration())
                    .as_nanos()
                    .to_le_bytes(),
            );
        }
        let digest = h.finish_128();
        self.count += 1;
        // read_dir does not guarantee an order.
        self.sum = self.sum.wrapping_add(digest);
        if let Some(map) = &mut self.tracked {
            if map.len() >= MAX_TRACKED_PATHS {
                self.tracked = None;
            } else {
                map.insert(path.to_path_buf(), digest);
            }
        }
        Ok(())
    }

    fn scan(paths: &Paths, data: &Path, p: &Progress) -> Result<Self> {
        let mut snapshot = Self::new();
        let mut pending: Vec<(PathBuf, bool)> = paths
            .roots
            .iter()
            .cloned()
            .map(|root| (root, true))
            .collect();
        while let Some((dir, is_root)) = pending.pop() {
            p.check()?;
            if dir.starts_with(data) {
                continue;
            }
            let Some(meta) = entry(&dir, is_root)? else {
                continue;
            };
            if !meta.is_dir() || special(&meta) {
                continue;
            }
            let entries = match fs::read_dir(&dir) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) if !is_root && e.kind() == std::io::ErrorKind::PermissionDenied => continue,
                result => result.with_context(|| format!("无法轮询目录 {}", dir.display()))?,
            };
            for e in entries {
                p.check()?;
                let path = match e {
                    Ok(item) => item.path(),
                    Err(e)
                        if !is_root
                            && matches!(
                                e.kind(),
                                std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
                            ) =>
                    {
                        continue;
                    }
                    Err(e) => return Err(e.into()),
                };
                if path.starts_with(data) || filter::internal(&path) {
                    continue;
                }
                let Some(meta) = entry(&path, false)? else {
                    continue;
                };
                snapshot.record(&path, &meta)?;
                if meta.is_dir() && !special(&meta) {
                    pending.push((path, false));
                }
            }
        }
        // Follow mode subscribes to individual external files, not their siblings.
        for path in &paths.files {
            p.check()?;
            if !path.starts_with(data)
                && !filter::internal(path)
                && let Some(meta) = entry(path, true)?
            {
                snapshot.record(path, &meta)?;
            }
        }
        Ok(snapshot)
    }
}

fn entry(path: &Path, strict: bool) -> Result<Option<Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(m) => Ok(Some(m)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) if !strict && e.kind() == std::io::ErrorKind::PermissionDenied => Ok(None),
        Err(e) => Err(e).with_context(|| format!("无法轮询 {}", path.display())),
    }
}

pub(super) struct Poll {
    paths: Paths,
    snapshot: Snapshot,
    next: Instant,
}

impl Poll {
    pub fn new(paths: Paths, data: &Path, p: &Progress) -> Result<Self> {
        let snapshot = Snapshot::scan(&paths, data, p)?;
        Ok(Self {
            paths,
            snapshot,
            next: Instant::now(),
        })
    }

    pub fn reset_snapshot(&mut self, data: &Path, p: &Progress) -> Result<()> {
        let now = Instant::now();
        self.snapshot = Snapshot::scan(&self.paths, data, p)?;
        self.next = Instant::now() + Duration::from_secs(1).max(now.elapsed() * 2);
        Ok(())
    }

    pub fn changed(
        &mut self,
        data: &Path,
        p: &Progress,
        timeout: Duration,
    ) -> Result<Option<(PathBuf, &'static str)>> {
        self.changed_ignoring(data, p, timeout, None)
    }

    pub fn changed_ignoring(
        &mut self,
        data: &Path,
        p: &Progress,
        timeout: Duration,
        ignore: Option<(&Path, &str)>,
    ) -> Result<Option<(PathBuf, &'static str)>> {
        std::thread::sleep(timeout.min(self.next.saturating_duration_since(Instant::now())));
        // At the end of a quiet interval take a fresh sample before allowing
        // sync. For a large tree, reserve idle time between scans.
        let now = Instant::now();
        if now < self.next && !timeout.is_zero() {
            return Ok(None);
        }
        p.check()?;
        let current = Snapshot::scan(&self.paths, data, p)?;
        self.next = Instant::now() + Duration::from_secs(1).max(now.elapsed() * 2);
        let event = current.diff(
            &self.snapshot,
            self.paths.roots.first().map(PathBuf::as_path),
            ignore,
        );
        self.snapshot = current;
        Ok(event)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::UNIX_EPOCH;

    #[test]
    fn trigger_snapshot_tracks_sizes_earlier_times_and_deletions_but_skips_internal_data() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("trigger");
        let data = root.join("profile");
        let other = tmp.path().join("external");
        fs::create_dir_all(root.join("folder")).unwrap();
        fs::create_dir_all(&other).unwrap();
        let external = other.join("track");
        fs::write(&external, "first").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&other, root.join("alias")).unwrap();
        let p = Progress::default();
        let mut poll = Poll::new(
            Paths {
                roots: [root.clone()].into(),
                files: [external.clone()].into(),
            },
            &data,
            &p,
        )
        .unwrap();
        let mut changed = || poll.changed(&data, &p, Duration::ZERO).unwrap().is_some();
        fs::create_dir_all(&data).unwrap();
        fs::write(data.join("tasks.json"), "{}").unwrap();
        fs::create_dir_all(root.join("folder/.shadowfilesync")).unwrap();
        fs::write(root.join("folder/.shadowfilesync/internal"), "internal").unwrap();
        fs::write(root.join("folder/sync.ffs_lock"), "lock").unwrap();
        fs::write(other.join("sibling"), "unrelated").unwrap();
        assert!(!changed());
        fs::write(external, "second version").unwrap();
        assert!(changed());
        let item = root.join("folder/a");
        fs::write(&item, "one").unwrap();
        assert!(changed());
        let time = fs::metadata(&item).unwrap().modified().unwrap();
        let file = File::options().write(true).open(&item).unwrap();
        file.set_len(4).unwrap();
        file.set_modified(time).unwrap();
        assert!(changed());
        file.set_modified(UNIX_EPOCH + Duration::from_secs(1_700_000_000))
            .unwrap();
        assert!(changed());
        drop(file);
        fs::rename(&item, root.join("folder/b")).unwrap();
        assert!(changed());
        fs::remove_file(root.join("folder/b")).unwrap();
        assert!(changed());
        assert!(!changed());
        p.cancel.store(true, Relaxed);
        assert!(poll.changed(&data, &p, Duration::ZERO).is_err());
    }

    #[test]
    fn poll_changed_ignoring_skips_self_repeat_without_hiding_other_edits() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        let data = tmp.path().join("data");
        fs::create_dir_all(&root).unwrap();
        let a = root.join("a.txt");
        let b = root.join("b.txt");
        fs::write(&a, "v1").unwrap();
        fs::write(&b, "v1").unwrap();
        let p = Progress::default();
        let mut poll = Poll::new(
            Paths {
                roots: [root].into(),
                files: Default::default(),
            },
            &data,
            &p,
        )
        .unwrap();
        // Mutate both A (command's own trigger) and B (concurrent user edit).
        fs::write(&a, "v2_longer").unwrap();
        fs::write(&b, "v2_longer").unwrap();
        let ev = poll
            .changed_ignoring(&data, &p, Duration::ZERO, Some((&a, "Update")))
            .unwrap();
        assert_eq!(ev, Some((b, "Update")));
        // Mutating only A again is cleanly ignored.
        fs::write(&a, "v3_even_longer").unwrap();
        let ev2 = poll
            .changed_ignoring(&data, &p, Duration::ZERO, Some((&a, "Update")))
            .unwrap();
        assert_eq!(ev2, None);
    }

    #[test]
    fn coarse_snapshot_diff_does_not_suppress_fallback_root_via_ignore() {
        let root = Path::new("/tmp/large-watched-root");
        let prev = Snapshot {
            count: MAX_TRACKED_PATHS + 1,
            sum: 100,
            tracked: None,
        };
        let same = Snapshot {
            count: MAX_TRACKED_PATHS + 1,
            sum: 100,
            tracked: None,
        };
        let changed = Snapshot {
            count: MAX_TRACKED_PATHS + 1,
            sum: 200,
            tracked: None,
        };
        // Unchanged coarse snapshots still produce no event.
        assert_eq!(same.diff(&prev, Some(root), Some((root, "Update"))), None);
        // Any change in coarse mode must NOT be swallowed by `ignore = Some((root, "Update"))`.
        assert_eq!(
            changed.diff(&prev, Some(root), Some((root, "Update"))),
            Some((root.to_path_buf(), "Update"))
        );
    }
}
