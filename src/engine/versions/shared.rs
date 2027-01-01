//! Retention receipts shared by portable jobs. Only consider timestamped
//! files and direct links inside the reserved version tree. Recheck the actual
//! file including its digest or Drive object revision before removal.
use super::*;
use std::io::Read as _;

const INDEX: &str = crate::peer::protocol::PEER_CATALOG;
const LIMIT: u64 = 64 * 1024 * 1024;
type Receipts = Vec<(PathBuf, Stamp)>;

// Local only. A committed version may outlive a failed shared-catalog
// publication. Retry on a full run even without limits or new operations.
pub(super) struct Pending(PathBuf);
impl Pending {
    pub fn new(index: &Path) -> Self {
        Self(index.with_extension("pending"))
    }
    pub fn exists(&self) -> Result<bool> {
        Ok(self.0.try_exists()?)
    }
    pub fn mark(&self) -> Result<()> {
        write_json(&self.0, &true)
    }
    pub fn clear(&self) -> Result<()> {
        match fs::remove_file(&self.0) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
            _ => Ok(()),
        }
    }
}

fn payload(server: &remote::Remote, path: &Path, p: &Progress) -> Result<Option<Vec<u8>>> {
    if let Some(peer) = &server.peer
        && path == Path::new(INDEX)
    {
        let mut bytes = Vec::new();
        return Ok(peer
            .session()?
            .read_record(&peer.root_wire, true, Some(&mut bytes), p)?
            .map(|_| bytes));
    }
    if !server.archive_parents(path)? {
        return Ok(None);
    }
    let Some(stamp) = server.stat(path)? else {
        ensure!(
            !server
                .list(path.parent().unwrap(), p)?
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case("retention-v1.json")),
            "无法读取远程保留记录"
        );
        return Ok(None);
    };
    ensure!(
        !stamp.dir && stamp.extra().link.is_none() && stamp.size <= LIMIT,
        "无效或过大的远程保留记录"
    );
    let mut bytes = Vec::new();
    server.download(path, &mut bytes, stamp.size, p)?;
    server.validate(path, Some(&stamp), false, p)?;
    Ok(Some(bytes))
}

fn portable_path(text: &str) -> bool {
    text.split('/').all(|s| {
        !matches!(s, "" | "." | "..")
            && !s.contains(['\\', ':'])
            && !s.chars().any(char::is_control)
    })
}

// Normalize path separators to `/` without folding case so case-variant
// archive entries on case-sensitive filesystems/SFTP remain distinct.
pub(super) fn wire_key(path: &Path) -> String {
    let text = path.to_string_lossy();
    #[cfg(windows)]
    if text.contains('\\') {
        return text.replace('\\', "/");
    }
    text.into_owned()
}

fn decode(raw: &[u8], custom: bool) -> Result<Receipts> {
    let mut seen = std::collections::HashSet::new();
    let mut records = Vec::new();
    for (text, stamp) in serde_json::from_slice::<Vec<(String, Stamp)>>(raw)? {
        ensure!(portable_path(&text), "版本记录路径无效");
        let path: PathBuf = text.split('/').collect();
        if custom {
            let saved = legacy::native(&path, stamp.clone()).context("跨端版本路径无效")?;
            ensure!(
                saved.style != Style::Replace
                    && stamp.verified_receipt()
                    && seen.insert(wire_key(&path)),
                "跨端保留记录含重复或无效版本"
            );
            records.push((path, stamp));
            continue;
        }
        let (saved, label) =
            server::decode_with_label(&path, &stamp).context("远程保留记录含无效版本")?;
        ensure!(
            saved.style != Style::Replace
                && stamp.verified_receipt()
                && seen.insert(wire_key(&path))
                && server::remote_archive(&saved.rel, saved.style, &label)? == path,
            "远程保留记录含重复或无效版本"
        );
        records.push((path, stamp));
    }
    Ok(records)
}

pub(super) enum Vault<'a> {
    Local(&'a Path, &'a dir_lock::Writers),
    Remote(&'a remote::Remote),
}
impl Vault<'_> {
    fn read(&self, path: &Path, p: &Progress) -> Result<Option<Vec<u8>>> {
        match self {
            Self::Remote(server) => {
                server.check_writer()?;
                payload(server, path, p)
            }
            Self::Local(root, writers) => {
                writers.verify()?;
                if !check_parents(root, path, false)? {
                    return Ok(None);
                }
                let abs = root.join(path);
                let Some(meta) = leaf_metadata(&abs, false)? else {
                    return Ok(None);
                };
                ensure!(meta.is_file() && meta.len() <= LIMIT, "版本保留记录无效");
                let mut bytes = Vec::new();
                let file = read_nofollow(&abs)?;
                let opened = file.metadata()?;
                ensure!(
                    opened.is_file() && !special(&opened) && opened.len() == meta.len(),
                    "版本保留记录已被替换"
                );
                std::io::Read::take(file, LIMIT + 1).read_to_end(&mut bytes)?;
                ensure!(
                    bytes.len() as u64 == meta.len(),
                    "版本保留记录读取期间发生变化"
                );
                Ok(Some(bytes))
            }
        }
    }
}

pub(super) struct Catalog<'a> {
    vault: Vault<'a>,
    path: PathBuf,
    revision: Option<Digest>,
}
impl<'a> Catalog<'a> {
    pub fn load(server: &'a remote::Remote, p: &Progress) -> Result<(Self, Receipts)> {
        Self::open(Vault::Remote(server), PathBuf::from(INDEX), p)
    }
    pub fn open(vault: Vault<'a>, path: PathBuf, p: &Progress) -> Result<(Self, Receipts)> {
        let raw = vault.read(&path, p)?;
        let records = raw
            .as_deref()
            .map(|bytes| decode(bytes, path != Path::new(INDEX)))
            .transpose()?
            .unwrap_or_default();
        if !matches!(&vault, Vault::Remote(r) if r.address.protocol == remote::Protocol::Drive) {
            ensure!(
                records.iter().all(|(_, s)| s.document.is_none()),
                "非 Drive 目录中存在在线文档保留记录"
            );
        }
        Ok((
            Self {
                vault,
                path,
                revision: raw.as_deref().map(transfer::digest),
            },
            records,
        ))
    }
    // Local and bridged stores use the same UTC timestamp and PID naming.
    // Keep local-only metadata for known entries. Never infer ownership
    // from directory scans or share an unverified legacy entry.
    pub fn merge_native(
        vault: Vault<'a>,
        path: PathBuf,
        all: &mut Vec<Saved>,
        p: &Progress,
    ) -> Result<Self> {
        let (mut catalog, others) = Self::open(vault, path, p)?;
        let mut known = HashMap::new();
        for (index, saved) in all.iter().enumerate() {
            known.insert(wire_key(&saved.archived()?), index);
        }
        for (path, stamp) in others {
            if let Some(&index) = known.get(&wire_key(&path)) {
                ensure!(
                    all[index].file.same_receipt(&stamp),
                    "本机和共享版本{}不一致：{}",
                    if stamp.document.is_some() {
                        "标识"
                    } else {
                        "摘要"
                    },
                    path.display()
                );
            } else {
                all.push(legacy::native(&path, stamp).context("保留记录无效")?);
            }
        }
        catalog.save_native(all, p)?;
        Ok(catalog)
    }
    pub fn save_native(&mut self, entries: &[Saved], p: &Progress) -> Result<()> {
        let records = entries
            .iter()
            .filter(|s| {
                s.style != Style::Replace
                    && s.linked_parent.is_none()
                    && s.file.verified_receipt()
                    && s.rel.to_str().is_some_and(|name| {
                        portable_path(&name.replace(std::path::MAIN_SEPARATOR, "/"))
                    })
            })
            .map(|s| Ok((s.archived()?, s.file.clone())))
            .collect::<Result<Vec<_>>>()?;
        self.save(&records, p)
    }
    pub fn save(&mut self, records: &Receipts, p: &Progress) -> Result<()> {
        let path = &self.path;
        let bytes = serde_json::to_vec(
            &records
                .iter()
                .filter_map(|(path, stamp)| {
                    let name = path.to_str()?.replace(std::path::MAIN_SEPARATOR, "/");
                    portable_path(&name).then_some((name, stamp))
                })
                .collect::<Vec<_>>(),
        )?;
        ensure!(bytes.len() as u64 <= LIMIT, "远程保留记录过大");
        decode(&bytes, path != Path::new(INDEX))?;
        let digest = transfer::digest(&bytes);
        if Some(digest) == self.revision || (self.revision.is_none() && records.is_empty()) {
            return Ok(());
        }
        let server = match &self.vault {
            Vault::Remote(server) => *server,
            Vault::Local(root, writers) => {
                writers.verify()?;
                check_parents(root, path, true)?;
                let abs = root.join(path);
                let mut staged = transfer::stage(&abs)?;
                std::io::Write::write_all(&mut staged, &bytes)?;
                crate::safety::sync_file_durable(staged.as_file())?;
                ensure!(
                    self.vault.read(path, p)?.as_deref().map(transfer::digest) == self.revision,
                    "另一设备已修改保留记录"
                );
                p.check()?;
                apply::Staged::capture(staged)?.publish(&abs, self.revision.is_some())?;
                crate::safety::sync_parent_dir_checked(&abs)?;
                self.revision = Some(digest);
                return Ok(());
            }
        };
        if let Some(peer) = &server.peer
            && path == Path::new(INDEX)
        {
            server.check_writer()?;
            peer.write_record(path, &bytes, self.revision, p)?;
            self.revision = Some(digest);
            return Ok(());
        }
        let temp = path.with_file_name(remote::temporary_name()?);
        let stamp = remote::remote_stamp(false, bytes.len() as u64, SystemTime::now());
        server.check_writer()?;
        server.ensure_dir(path.parent().unwrap())?;
        let result = (|| {
            server.send_stream(&temp, &mut bytes.as_slice(), &stamp, p, &AtomicU64::new(0))?;
            let saved = server.verify_stage(&temp, &stamp, digest, true, p)?;
            ensure!(
                payload(server, path, p)?.as_deref().map(transfer::digest) == self.revision,
                "另一设备已修改远程保留记录"
            );
            server.check_writer()?;
            p.check()?;
            let previous = if let Some(previous_digest) = self.revision {
                let old = path.with_file_name(remote::temporary_name()?);
                server.backup_revision(path, &old, previous_digest)?;
                Some(old)
            } else {
                None
            };
            if let Err(e) = server.publish_verified(&temp, path, &saved, || server.check_writer()) {
                if let Some(old) = previous {
                    server.restore_backup(&old, path, || server.check_writer())?;
                }
                return Err(e);
            }
            self.revision = Some(digest);
            if let Some(old) = previous {
                server.check_writer()?;
                p.cleanup(&old, server.remove_file(&old));
            }
            Ok(())
        })();
        if result
            .as_ref()
            .is_err_and(remote::Remote::should_cleanup_stage)
        {
            let _ = server.remove_file(&temp);
        }
        result
    }
}

#[test]
fn retention_rejects_escapes_duplicates_and_unverified_files() {
    let decode = |raw: &[u8]| decode(raw, false);
    let mut stamp = remote::remote_stamp(false, 1, SystemTime::now());
    let path = ".shadowfilesync/versions/2025-04-01 020304/test";
    let records = |paths: &[&str], stamp: &Stamp| {
        serde_json::to_vec(&paths.iter().map(|s| (s, stamp)).collect::<Vec<_>>()).unwrap()
    };
    assert!(decode(&records(&[path], &stamp)).is_err());
    stamp.hash = Some(transfer::digest(b"a"));
    assert!(decode(&records(&[path], &stamp)).is_ok());
    assert!(decode(&records(&[path, path], &stamp)).is_err());
    // Distinct case-variant archive paths in the same second must not collide.
    let upper = ".shadowfilesync/versions/2025-04-01 020304/Readme.txt";
    let lower = ".shadowfilesync/versions/2025-04-01 020304/readme.txt";
    assert_eq!(decode(&records(&[upper, lower], &stamp)).unwrap().len(), 2);
    assert_eq!(
        self::decode(
            &records(
                &[
                    "20250401-020304-000000000-42/Readme.txt",
                    "20250401-020304-000000000-42/readme.txt",
                ],
                &stamp
            ),
            true
        )
        .unwrap()
        .len(),
        2
    );
    for bad in [
        "../test",
        "latest/file",
        "2025-04-01 020304/../file",
        "2025-04-01 020304/sync.ffs_db",
    ] {
        assert!(
            decode(&records(
                &[&format!(".shadowfilesync/versions/{bad}")],
                &stamp
            ))
            .is_err()
        );
    }
}

#[test]
fn workspace_receipts_round_trip_in_both_archive_layouts() {
    let mut stamp = remote::remote_stamp(false, 0, SystemTime::now());
    stamp.document = Some(DriveDocument::Document);
    stamp.seconds_only = false;
    stamp.file_id = remote::remote_fingerprint("marker");
    stamp.extra_mut().drive_revision = Some(DriveRevision {
        id: "marker".into(),
        version: 9.try_into().unwrap(),
    });
    for (custom, path) in [
        (false, ".shadowfilesync/versions/2025-04-01 020304/test"),
        (true, "20250401-020304-000000000-42/test"),
    ] {
        let read = |item: &Stamp| decode(&serde_json::to_vec(&[(path, item)]).unwrap(), custom);
        let decoded = read(&stamp).unwrap();
        assert!(decoded[0].1.same_receipt(&stamp));
        let mut bad = stamp.clone();
        bad.hash = Some(transfer::digest(b""));
        assert!(read(&bad).is_err());
        bad = stamp.clone();
        bad.extra_mut().drive_revision.as_mut().unwrap().id = "other".into();
        assert!(read(&bad).is_err());
        bad.extra_mut().drive_revision = None;
        assert!(read(&bad).is_err());
        bad = stamp.clone();
        bad.document = None;
        assert!(read(&bad).is_err());
    }
}

// Like versioning.cpp's empty-folder pass, process each child before its
// parent. Only consider branches from which a verified version was removed.
// A timestamp-like directory name alone is not an ownership record.
#[derive(Default)]
pub(super) struct EmptyDirs(std::collections::BTreeSet<PathBuf>);

impl EmptyDirs {
    pub fn removed(&mut self, base: &Path, file: &Path) {
        for dir in file.ancestors().skip(1) {
            if dir == base || !dir.starts_with(base) || !self.0.insert(dir.to_owned()) {
                break;
            }
        }
    }

    pub fn prune(self, vault: Vault<'_>, p: &Progress) -> Result<()> {
        let mut dirs = self.0.into_iter().rev().peekable();
        while let Some(dir) = dirs.next() {
            if let Vault::Remote(server) = vault
                && let Some(peer) = &server.peer
            {
                p.check()?;
                server.check_writer()?;
                let mut batch = vec![dir];
                let mut bytes = 0;
                while batch.len() < 512
                    && let Some(next) = dirs.peek()
                {
                    bytes += next.as_os_str().len();
                    if bytes > 1024 * 1024 {
                        break;
                    }
                    batch.push(dirs.next().unwrap());
                }
                let count = peer.remove_versions(batch.iter().map(|p| (p.as_path(), None)))?;
                for path in &batch[count..] {
                    p.check()?;
                    server.check_writer()?;
                    if server.archive_parents(path)?
                        && let Some(stamp) = server.stat(path)?.filter(|s| s.dir)
                        && server.list(path, p)?.is_empty()
                    {
                        p.cleanup(path, server.remove_checked(path, &stamp, p));
                    }
                }
                continue;
            }
            p.check()?;
            match vault {
                Vault::Local(root, writers) => {
                    writers.verify()?;
                    if check_parents(root, &dir, false)? {
                        let path = root.join(dir);
                        if apply::metadata(&path)?.is_some_and(|m| m.is_dir())
                            && let Err(e) = fs::remove_dir(&path)
                            && !matches!(
                                e.kind(),
                                std::io::ErrorKind::NotFound
                                    | std::io::ErrorKind::DirectoryNotEmpty
                            )
                        {
                            p.cleanup(&path, Err(e.into()));
                        }
                    }
                }
                Vault::Remote(server) => {
                    server.check_writer()?;
                    let result = (|| {
                        if !server.archive_parents(&dir)? {
                            return Ok(());
                        }
                        let Some(folder) = server
                            .stat(&dir)?
                            .filter(|m| m.dir && m.extra().link.is_none())
                        else {
                            return Ok(());
                        };
                        if server.address.protocol == remote::Protocol::Drive {
                            return server.retire_empty_archive(&dir, p);
                        }
                        if server.list(&dir, p)?.is_empty() {
                            p.check()?;
                            server.check_writer()?;
                            server.remove_checked(&dir, &folder, p)?;
                        }
                        Ok(())
                    })();
                    if result.is_err() {
                        p.check()?;
                        server.check_writer()?;
                        p.cleanup(&dir, result);
                    }
                }
            }
        }
        Ok(())
    }
}
