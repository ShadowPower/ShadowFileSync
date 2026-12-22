//! Remote archives use FreeFileSync's timestamp grammar. A recognized
//! filename authorizes browsing only. Retention requires a verified receipt.
use super::*;
use std::sync::Arc;

const BASE: &str = ".shadowfilesync/versions";
// Reserved path components never occur in synchronized paths. Keeping
// timestamped files here disambiguates source folders named "latest" or
// formatted like a run timestamp. Older unprefixed names remain readable.
const FILES: &str = ".shadowfilesync/files";

pub(crate) fn remote_archive(rel: &Path, style: Style, stamp: &str) -> Result<PathBuf> {
    let base = Path::new(BASE);
    Ok(match style {
        Style::Folder => base.join(stamp).join(rel),
        Style::File => {
            let name = rel
                .file_name()
                .and_then(|n| n.to_str())
                .context("文件名无效")?;
            let ext = name.rfind('.').map_or("", |i| &name[i..]);
            let stamped = format!("{name} {stamp}{ext}");
            if stamped.len() > 255 {
                base.join(stamp).join(rel)
            } else {
                base.join(FILES).join(rel.with_file_name(stamped))
            }
        }
        Style::Replace => base.join("latest").join(rel),
    })
}

pub(super) fn decode_with_label(path: &Path, stamp: &Stamp) -> Option<(Saved, String)> {
    let path = path.strip_prefix(BASE).ok()?;
    let first = path.components().next()?.as_os_str().to_str()?;
    let tail: PathBuf = path.components().skip(1).collect();
    let scoped = path.strip_prefix(".shadowfilesync").ok().and_then(|inner| {
        let rel: PathBuf = inner.components().skip(1).collect();
        (inner == replace_path(&rel, true)).then_some(rel)
    });
    let (rel, time, style, label) = if let Some(rel) = scoped {
        (
            rel,
            DateTime::<Local>::from(stamp.modified),
            Style::Replace,
            String::new(),
        )
    } else if !tail.as_os_str().is_empty() && first == "latest" {
        (
            tail,
            DateTime::<Local>::from(stamp.modified),
            Style::Replace,
            String::new(),
        )
    } else if let Some((date, at)) = legacy::timestamp_parts(first) {
        (
            tail,
            at,
            Style::Folder,
            date.format("%Y-%m-%d %H%M%S").to_string(),
        )
    } else {
        let path = path.strip_prefix(FILES).unwrap_or(path);
        let (name, date, time) = legacy::stamped_name_parts(path.file_name()?.to_str()?)?;
        (
            path.with_file_name(name),
            time,
            Style::File,
            date.format("%Y-%m-%d %H%M%S").to_string(),
        )
    };
    if rel.as_os_str().is_empty()
        || !rel
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
        || rel.ancestors().any(filter::internal)
        || stamp.dir
        || stamp.link_target().is_some_and(|id| {
            stamp
                .hash
                .is_some_and(|hash| hash != transfer::digest(id.as_bytes()))
        })
    {
        return None;
    }
    let time = stamp
        .extra()
        .archived_utc
        .and_then(|secs| chrono::DateTime::from_timestamp(secs, 0))
        .map(DateTime::<Local>::from)
        .unwrap_or(time);
    Some((
        Saved {
            metadata: Default::default(),
            linked_parent: None,
            rel,
            time,
            style,
            file: stamp.clone(),
            scoped: false,
            pid: 0,
        },
        label,
    ))
}

pub(super) fn decode(path: &Path, stamp: &Stamp) -> Option<Saved> {
    decode_with_label(path, stamp).map(|(saved, _)| saved)
}

pub(super) fn list(
    phrase: &str,
    direct: bool,
    side: usize,
    at: crate::paths::Instant,
    p: &Progress,
    out: &mut Vec<Version>,
) -> Result<()> {
    let mut server = remote::Remote::new(remote::Address::at(phrase, at)?);
    server.direct = direct
        && !matches!(
            server.address.protocol,
            remote::Protocol::Ftp | remote::Protocol::Mtp | remote::Protocol::Peer
        );
    let server = Arc::new(server);
    let base = Path::new(BASE);
    if !server.archive_parents(&base.join("entry"))? {
        return Ok(());
    }
    let mut pending = vec![base.to_owned()];
    while let Some(dir) = pending.pop() {
        p.check()?;
        ensure!(dir.components().count() <= 256, "远程历史目录过深");
        for (name, file) in server.list(&dir, p)? {
            p.check()?;
            let Some(file) = file else { continue };
            let path = dir.join(name);
            if file.dir {
                pending.push(path);
            } else if let Some(saved) = decode(&path, &file) {
                out.push(Version {
                    origin: Origin::Remote(server.clone(), path),
                    saved,
                    side,
                });
            }
        }
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn server_archive_names() {
    let temp = tempfile::NamedTempFile::new().unwrap();
    let stamp = Stamp::read(&temp.as_file().metadata().unwrap()).unwrap();
    let parse = |path: &str| decode(&Path::new(BASE).join(path), &stamp).map(|v| v.rel);
    for path in [
        "latest/docs/a.txt",
        "2024-02-29 101102/docs/a.txt",
        "docs/a.txt 2024-02-29 101102.txt",
    ] {
        assert_eq!(parse(path), Some("docs/a.txt".into()));
    }
    let scoped = Path::new(BASE).join(".shadowfilesync/latest-2/docs/a.txt");
    let entry = decode(&scoped, &stamp).unwrap();
    assert_eq!(entry.style, Style::Replace);
    assert_eq!(entry.rel, Path::new("docs/a.txt"));
    let long = format!("{}.txt", "文".repeat(80));
    let dest = remote_archive(Path::new(&long), Style::File, "2025-02-28 020304").unwrap();
    let entry = decode(&dest, &stamp).unwrap();
    assert_eq!(entry.style, Style::Folder);
    assert_eq!(entry.rel, Path::new(&long));
    for rel in [
        "latest/a.txt",
        "2024-02-29 101102/.env",
        "docs/测试.大 文件",
    ] {
        let dest = remote_archive(Path::new(rel), Style::File, "2025-02-28 020304").unwrap();
        let entry = decode(&dest, &stamp).unwrap();
        assert_eq!(entry.style, Style::File);
        assert_eq!(entry.rel, Path::new(rel));
    }
    for path in [
        "latest/../a",
        "latest/.shadowfilesync/a",
        "2023-02-29 101102/a",
        "a 2024-02-29 101102.exe",
        "latest/sync.ffs_db",
    ] {
        assert!(parse(path).is_none(), "{path}");
    }
}

// Use one READDIR pass for runs of sibling SFTP receipts. A listing is
// only a positive hint for regular files. Misses, links and unexpected
// metadata use the original per-path check. Deletions always perform a
// fresh parent, file, digest and writer check in Retention::remote.
#[derive(Default)]
struct ReceiptListing {
    files: HashMap<String, Option<Stamp>>,
}

impl ReceiptListing {
    fn new(entries: Vec<(String, Option<Stamp>)>) -> Self {
        let mut files = HashMap::with_capacity(entries.len());
        for (name, stamp) in entries {
            if files.insert(name, stamp).is_some() {
                return Self::default();
            }
        }
        Self { files }
    }

    fn matches(&mut self, path: &Path, expected: &Stamp) -> bool {
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            return false;
        };
        !expected.dir
            && expected.extra().link.is_none()
            && expected.document.is_none()
            && self.files.remove(name).flatten().is_some_and(|actual| {
                actual.extra().link.is_none()
                    && actual.same(expected)
                    && actual.extra().drive_revision == expected.extra().drive_revision
            })
    }
}

fn removed_version(dirs: &mut shared::EmptyDirs, path: &Path) {
    let base = Path::new(BASE);
    let files = base.join(FILES);
    dirs.removed(
        if path.starts_with(&files) {
            &files
        } else {
            base
        },
        path,
    );
}

impl remote::Remote {
    // Server-only archives have no local index. Inspect the original layout
    // one component at a time, stopping at the first file/directory mismatch.
    pub(in crate::engine) fn replace_archive(&self, rel: &Path) -> Result<PathBuf> {
        let base = Path::new(BASE);
        let plain = base.join(replace_path(rel, false));
        let mut path = base.join("latest");
        for part in rel.components() {
            path.push(part);
            let Some(meta) = self.stat(&path)? else { break };
            if meta.dir == (path == plain) {
                return Ok(base.join(".shadowfilesync").join(replace_path(rel, true)));
            }
        }
        Ok(plain)
    }

    pub(in crate::engine) fn archive_parents(&self, path: &Path) -> Result<bool> {
        let mut dir = PathBuf::new();
        for component in path.parent().context("无效的远程存档路径")?.components() {
            dir.push(component);
            let Some(meta) = self.stat(&dir)? else {
                return Ok(false);
            };
            ensure!(meta.dir, "远程版本目录已被替换");
        }
        Ok(true)
    }
    pub(in crate::engine) fn retention_index(&self, data: &Path) -> Result<PathBuf> {
        let id = transfer::key(&(self.address.key(), self.address.uri()))?;
        Ok(data.join("versions").join(format!("remote-{id}.json")))
    }
    /// Check the existence of a whole window before counting versions. The
    /// metadata check is not authorization to delete: the receiver reopens
    /// and hashes every expired file immediately before removing it.
    fn trim_peer_versions(
        &self,
        cleanup: &Retention,
        candidates: Vec<(PathBuf, Saved)>,
        keep: &mut Vec<(PathBuf, Stamp)>,
        limits: &mut Limits<'_>,
        dirs: &mut shared::EmptyDirs,
    ) -> Result<()> {
        use crate::peer::protocol::{BatchValidateReq, ValidateItemReq};
        let peer = self.peer.as_ref().unwrap();
        let session = peer.session()?;
        let p = cleanup.p;
        let mut rest = candidates.into_iter();
        while rest.len() > 0 {
            p.check()?;
            let mut bytes = 0usize;
            let n = rest
                .as_slice()
                .iter()
                .take(4096)
                .take_while(|(path, _)| {
                    bytes += path.as_os_str().len();
                    bytes <= 2 * 1024 * 1024
                })
                .count()
                .max(1);
            let window = &rest.as_slice()[..n];
            let mut req = BatchValidateReq {
                root_path: peer.root_wire.clone(),
                items: Vec::with_capacity(n),
            };
            for (index, (path, item)) in window.iter().enumerate() {
                let stamp = &item.file;
                let (sec, nsec) = crate::peer::fs_ops::system_time_to_sec_nsec(stamp.modified);
                req.items.push(ValidateItemReq {
                    op_id: index as u32,
                    rel_path: remote::peer::rel_to_wire(path)?,
                    expect_exists: true,
                    expect_dir: false,
                    expect_symlink: false,
                    expect_size: stamp.size,
                    expect_mtime_sec: sec,
                    expect_mtime_nsec: nsec,
                    seconds_only: stamp.seconds_only,
                    expected_file_id: stamp.file_id.map_or(0, |id| id.get()),
                    expected_hash: None,
                });
            }
            let mut matches = vec![true; n];
            for mismatch in session.batch_validate(&req, false)?.mismatches {
                *matches
                    .get_mut(mismatch.op_id as usize)
                    .context("无效的版本预检确认")? = false;
            }
            let mut expired = Vec::new();
            for ((path, item), matched) in rest.by_ref().take(n).zip(matches) {
                if !matched
                    && (!self.archive_parents(&path)?
                        || !self.stat(&path)?.is_some_and(|m| m.same(&item.file)))
                {
                    continue;
                }
                if limits.excess(&item) {
                    expired.push((path, item.file));
                } else {
                    keep.push((path, item.file));
                }
            }
            // Bound the hash work in one RPC. Only a confirmed prefix may
            // be dropped from the catalog after a partial failure.
            let mut pending = expired.as_slice();
            while !pending.is_empty() {
                p.check()?;
                self.check_writer()?;
                let mut total = 0u64;
                let len = pending
                    .iter()
                    .take(1024)
                    .take_while(|(_, s)| {
                        total = total.saturating_add(s.size);
                        total <= 128 * 1024 * 1024
                    })
                    .count()
                    .max(1);
                let removed = peer.remove_versions(
                    pending[..len]
                        .iter()
                        .map(|(path, stamp)| (path.as_path(), Some(stamp))),
                )?;
                for (path, _) in &pending[..removed] {
                    removed_version(dirs, path);
                }
                pending = &pending[removed..];
                if removed < len {
                    let (path, stamp) = &pending[0];
                    if cleanup.remote(self, self, path, stamp)? {
                        removed_version(dirs, path);
                    } else {
                        keep.push((path.clone(), stamp.clone()));
                    }
                    pending = &pending[1..];
                }
            }
        }
        Ok(())
    }

    pub(super) fn finish_versions(&self, cleanup: &Retention, success: bool) -> Result<()> {
        let plan = cleanup.plan;
        let pair = cleanup.pair;
        let p = cleanup.p;
        let portable = plan.job.portable_history && plan.pairs[pair].tracked;
        let rule = plan.job.protection_for(pair);
        let data = &plan.data;
        let mut added = std::mem::take(&mut *self.archived.lock_ok());
        let trim = success && plan.trim_versions(pair);
        let portable =
            portable && rule.deletion == Deletion::Versions && rule.style != Style::Replace;
        let file = self.retention_index(data)?;
        let pending = shared::Pending::new(&file);
        if added.is_empty() && !trim && !(portable && success && pending.exists()?) {
            return Ok(());
        }
        let mut receipts: Vec<(PathBuf, Stamp)> = if apply::metadata(&file)?.is_some() {
            serde_json::from_reader(std::io::BufReader::new(read_nofollow(&file)?))?
        } else {
            Vec::new()
        };
        if !added.is_empty() {
            // A same-second archive can reuse a name freed by retention
            // (00 -> 01 -> 00). Order by receipt time, never by that hole.
            if self.peer.is_some() {
                let mut latest = HashMap::<PathBuf, i64>::new();
                for (path, stamp) in &receipts {
                    if let Some(time) = stamp.extra().archived_utc
                        && time >= plan.at.timestamp()
                        && let Some(entry) = decode(path, stamp)
                    {
                        latest
                            .entry(entry.rel)
                            .and_modify(|v| *v = (*v).max(time))
                            .or_insert(time);
                    }
                }
                if !latest.is_empty() {
                    for (path, stamp) in &mut added {
                        if let Some(entry) = decode(path, stamp)
                            && let Some(&last) = latest.get(&entry.rel)
                            && last >= entry.time.timestamp()
                        {
                            stamp.extra_mut().archived_utc = Some(last.saturating_add(1));
                        }
                    }
                }
            }
            let paths: std::collections::HashSet<_> = added
                .iter()
                .map(|(path, _)| shared::wire_key(path))
                .collect();
            receipts.retain(|(path, _)| !paths.contains(&shared::wire_key(path)));
            receipts.extend(added);
            // Preserve committed receipts before any fallible network read.
            write_json(&file, &receipts)?;
            if portable {
                pending.mark()?;
            }
        }
        let mut shared = if portable && success {
            let (catalog, others) = shared::Catalog::load(self, p)?;
            let seen = others
                .iter()
                .map(|(path, stamp)| (shared::wire_key(path), stamp))
                .collect::<HashMap<_, _>>();
            for (path, stamp) in &receipts {
                if let Some(other) = seen.get(&shared::wire_key(path)) {
                    ensure!(
                        stamp.same_receipt(other),
                        "本机和共享版本{}不一致：{}",
                        if stamp.document.is_some() {
                            "标识"
                        } else {
                            "摘要"
                        },
                        path.display()
                    );
                }
            }
            receipts.retain(|(path, _)| !seen.contains_key(&shared::wire_key(path)));
            receipts.extend(others);
            Some(catalog)
        } else {
            None
        };
        if let Some(catalog) = &mut shared {
            catalog.save(&receipts, p)?;
            pending.clear()?;
        }
        if !trim {
            return Ok(());
        }
        let mut candidates = Vec::new();
        let mut keep = Vec::new();
        for (path, stamp) in receipts {
            let Some(entry) = decode(&path, &stamp) else {
                continue;
            };
            if stamp.extra().link.is_some() && !self.direct
                || stamp.document.is_some() && !self.address.documents
            {
                // A later job may have disabled direct link handling.
                keep.push((path, stamp));
                continue;
            }
            if entry.style == Style::Replace || !stamp.verified_receipt() {
                continue;
            }
            candidates.push((path, entry));
        }
        candidates.sort_by_key(|(_, item)| std::cmp::Reverse(item.time));
        let mut limits = Limits::new(rule, Local::now());
        let mut dirs = shared::EmptyDirs::default();
        if self.peer.is_some()
            && candidates.iter().all(|(_, s)| {
                s.file.hash.is_some()
                    && s.file.extra().link.is_none()
                    && s.file.extra().drive_revision.is_none()
                    && !s.file.seconds_only
            })
        {
            self.trim_peer_versions(
                cleanup,
                std::mem::take(&mut candidates),
                &mut keep,
                &mut limits,
                &mut dirs,
            )?;
        }
        let mut candidates = candidates.into_iter();
        let mut current_dir = None;
        let mut listing = ReceiptListing::default();
        while let Some((path, item)) = candidates.next() {
            p.check()?;
            if self.address.protocol == remote::Protocol::Sftp
                && current_dir.as_deref() != path.parent()
            {
                const MIN_SIBLINGS: usize = 16;
                current_dir = path.parent().map(Path::to_owned);
                listing = ReceiptListing::default();
                if let Some(dir) = &current_dir
                    && let Some(next) = candidates.as_slice().get(..MIN_SIBLINGS - 1)
                    && next.iter().all(|(other, _)| other.parent() == Some(dir))
                    && self.archive_parents(&path)?
                {
                    // Some SFTP accounts allow lstat but not READDIR.
                    if let Ok(entries) = self.list_for_scan(dir, p) {
                        listing = ReceiptListing::new(entries);
                    }
                    p.check()?;
                }
            }
            if !listing.matches(&path, &item.file)
                && (!self.archive_parents(&path)?
                    || !self.stat(&path)?.is_some_and(|meta| {
                        meta.same(&item.file)
                            && meta.extra().drive_revision == item.file.extra().drive_revision
                    }))
            {
                continue;
            }
            if limits.excess(&item) {
                // A removal can trigger an interactive wait. Do not reuse
                // any directory observations after it.
                listing = ReceiptListing::default();
                if !cleanup.remote(self, self, &path, &item.file)? {
                    keep.push((path, item.file));
                    continue;
                }
                removed_version(&mut dirs, &path);
            } else {
                keep.push((path, item.file));
            }
        }
        if let Some(catalog) = &mut shared {
            catalog.save(&keep, p)?;
        }
        write_json(&file, &keep)?;
        dirs.prune(shared::Vault::Remote(self), p)
    }
}

#[test]
fn receipt_listing_is_exact_single_use_and_rejects_ambiguity() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let stamp = Stamp::read(&tmp.as_file().metadata().unwrap()).unwrap();
    let entry = ("file.txt".to_owned(), Some(stamp.clone()));
    let mut files = ReceiptListing::new(vec![entry.clone()]);
    assert!(!files.matches(Path::new("File.txt"), &stamp));
    assert!(files.matches(Path::new("file.txt"), &stamp));
    assert!(!files.matches(Path::new("file.txt"), &stamp));
    let mut dup = ReceiptListing::new(vec![entry.clone(), entry.clone()]);
    assert!(!dup.matches(Path::new("file.txt"), &stamp));
    let mut files = ReceiptListing::new(vec![entry]);
    let mut changed = stamp;
    changed.size += 1;
    assert!(!files.matches(Path::new("file.txt"), &changed));
}
