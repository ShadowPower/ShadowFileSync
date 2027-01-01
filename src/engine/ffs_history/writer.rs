//! Optional paired baseline for moving a job between installations. Build
//! both v11 containers before publishing either. Unrelated sessions are opaque.
use super::*;
use flate2::{Compression, write::ZlibEncoder};
use std::collections::BTreeMap;

fn blob(dst: &mut Vec<u8>, bytes: &[u8]) -> Result<()> {
    dst.extend(u32::try_from(bytes.len())?.to_le_bytes());
    dst.extend(bytes);
    Ok(())
}

#[derive(Default)]
struct Folder<'a> {
    files: Vec<(&'a str, &'a [Stamp; 2])>,
    links: Vec<(&'a str, &'a [Stamp; 2])>,
    dirs: BTreeMap<&'a str, usize>,
}

fn ensure_dir<'a>(
    dir_path: &'a Path,
    rel: &Path,
    folders: &mut Vec<Folder<'a>>,
    dir_ids: &mut HashMap<&'a Path, usize>,
    seen: &mut std::collections::HashSet<(usize, String)>,
) -> Result<usize> {
    if let Some(&id) = dir_ids.get(dir_path) {
        return Ok(id);
    }
    let mut missing: Vec<&'a Path> = Vec::new();
    let mut cur = dir_path;
    let mut dir = loop {
        if let Some(&id) = dir_ids.get(cur) {
            break id;
        }
        missing.push(cur);
        cur = cur.parent().context("历史路径无效")?;
    };
    for path in missing.into_iter().rev() {
        let Some(part) = path.file_name() else {
            bail!("路径不能写入 FreeFileSync 历史：{}", rel.display());
        };
        let name = part.to_str().context("历史路径必须是 UTF-8")?;
        ensure!(
            !name.is_empty() && !matches!(name, "." | "..") && !name.contains(['/', '\\', '\0']),
            "路径不能写入 FreeFileSync 历史：{}",
            rel.display()
        );
        dir = if let Some(&id) = folders[dir].dirs.get(name) {
            id
        } else {
            let key = names::canonical(name);
            ensure!(
                seen.insert((dir, key)),
                "同步历史中存在大小写冲突的重复目录：{}",
                rel.display()
            );
            let id = folders.len();
            folders[dir].dirs.insert(name, id);
            folders.push(Folder::default());
            id
        };
        dir_ids.insert(path, dir);
    }
    Ok(dir)
}

fn tree<'a>(history: &'a History, p: &Progress) -> Result<Vec<Folder<'a>>> {
    let estimated_dirs = (history.len() / 8).clamp(16, 65536);
    let mut folders = Vec::with_capacity(estimated_dirs);
    folders.push(Folder::default());
    let mut dir_ids: HashMap<&'a Path, usize> = HashMap::with_capacity(estimated_dirs);
    dir_ids.insert(Path::new(""), 0);
    let mut seen = std::collections::HashSet::new();
    let mut path_budget = EXPANDED_LIMIT;
    for (rel, stamps) in history {
        path_budget = path_budget
            .checked_sub(rel.as_os_str().len() as u64)
            .context("历史路径总长度过大")?;
        p.check()?;
        ensure!(
            !rel.as_os_str().is_empty() && !rel.is_absolute(),
            "历史路径无效"
        );
        if stamps[0].dir {
            ensure_dir(rel.as_path(), rel, &mut folders, &mut dir_ids, &mut seen)?;
        } else {
            let parent = rel.parent().context("历史路径无效")?;
            let dir = ensure_dir(parent, rel, &mut folders, &mut dir_ids, &mut seen)?;
            let Some(part) = rel.file_name() else {
                bail!("路径不能写入 FreeFileSync 历史：{}", rel.display());
            };
            let name = part.to_str().context("历史路径必须是 UTF-8")?;
            ensure!(
                !name.is_empty()
                    && !matches!(name, "." | "..")
                    && !name.contains(['/', '\\', '\0']),
                "路径不能写入 FreeFileSync 历史：{}",
                rel.display()
            );
            if stamps[0].foreign_link || stamps[0].extra().link.is_some() {
                folders[dir].links.push((name, stamps));
            } else {
                folders[dir].files.push((name, stamps));
            }
        }
    }
    Ok(folders)
}

#[derive(Default)]
struct Columns {
    names: Vec<u8>,
    times: Vec<u8>,
    ids: Vec<u8>,
    sizes: Vec<u8>,
    hashes: [Vec<u8>; 2],
    indices: [u32; 2],
    counts: Vec<u8>,
    comparisons: Vec<u8>,
    items: usize,
}

impl Columns {
    fn name(&mut self, name: &str) -> Result<()> {
        self.items += 1;
        ensure!(self.items <= MAX_ITEMS, "配对历史超过记录数上限");
        self.names.extend(name.as_bytes());
        self.names.push(0);
        Ok(())
    }

    fn entry(&mut self, pair: &[Stamp; 2], link: bool, method: Compare) -> Result<()> {
        let [left, right] = pair;
        let shared_hash = left.hash.filter(|_| left.hash == right.hash);
        let digest = if link {
            if left.foreign_link && right.foreign_link {
                shared_hash
            } else {
                left.extra()
                    .link
                    .as_ref()
                    .filter(|_| left.extra().link == right.extra().link)
                    .map(links::Link::history_digest)
            }
        } else {
            shared_hash.filter(|_| pair.iter().all(|stamp| stamp.document.is_none()))
        };
        let i = usize::from(link);
        if let Some(hash) = digest {
            if self.hashes[i].is_empty() {
                // Reserve 16 leading placeholder bytes for bindings(base)[i]
                // so save() can overwrite them in place without a splice memmove.
                self.hashes[i].extend_from_slice(&[0u8; 16]);
            }
            self.hashes[i].extend_from_slice(&self.indices[i].to_le_bytes());
            self.hashes[i].extend_from_slice(&hash);
        }
        self.indices[i] += 1;
        let content = left.compared_content && right.compared_content
            || digest.is_some()
            || (!link && shared_hash.is_some());
        // Never promote a size-only comparison to a content comparison.
        let kind: u32 = if content {
            1
        } else if !link && method == Compare::Size {
            2
        } else {
            0
        };
        self.comparisons.extend(kind.to_le_bytes());
        if !link {
            ensure!(left.size == right.size, "同步历史中的文件大小不一致");
            self.sizes.extend(left.size.to_le_bytes());
            for stamp in pair {
                self.ids
                    .extend(stamp.file_id.map_or(0, |id| id.get()).to_le_bytes());
            }
        }
        for stamp in pair {
            let seconds = timestamp::seconds(stamp.modified);
            self.times.extend(seconds.to_le_bytes());
        }
        Ok(())
    }

    fn encode(
        mut folders: Vec<Folder<'_>>,
        method: Compare,
        p: &Progress,
    ) -> Result<(Vec<u8>, [Vec<u8>; 2])> {
        let dir_count = folders.len();
        let mut file_count = 0usize;
        let mut link_count = 0usize;
        for f in &folders {
            file_count += f.files.len();
            link_count += f.links.len();
        }
        let total_entries = file_count + link_count;
        let mut cols = Self {
            names: Vec::with_capacity((total_entries + dir_count).saturating_mul(16)),
            times: Vec::with_capacity(total_entries.saturating_mul(16)),
            ids: Vec::with_capacity(file_count.saturating_mul(16)),
            sizes: Vec::with_capacity(file_count.saturating_mul(8)),
            hashes: [Vec::new(), Vec::new()],
            indices: [0; 2],
            counts: Vec::with_capacity(dir_count.saturating_mul(12)),
            comparisons: Vec::with_capacity(total_entries.saturating_mul(4)),
            items: 0,
        };
        let mut stack = vec![(0, None)];
        while let Some((i, name)) = stack.pop() {
            p.check()?;
            if let Some(name) = name {
                cols.name(name)?;
            }
            let folder = &mut folders[i];
            for (entries, link) in [(&mut folder.files, false), (&mut folder.links, true)] {
                entries.sort_unstable_by_key(|e| e.0);
                cols.counts
                    .extend(u32::try_from(entries.len())?.to_le_bytes());
                for &(name, pair) in entries.iter() {
                    p.check()?;
                    ensure!(
                        !folder.dirs.contains_key(name),
                        "文件和目录的历史名称重复：{name}"
                    );
                    cols.name(name)?;
                    cols.entry(pair, link, method)?;
                }
            }
            cols.counts
                .extend(u32::try_from(folder.dirs.len())?.to_le_bytes());
            stack.extend(
                folder
                    .dirs
                    .iter()
                    .rev()
                    .map(|(&name, &index)| (index, Some(name))),
            );
        }
        drop(folders);
        let fields = [
            cols.names,
            cols.times,
            cols.ids,
            cols.sizes,
            cols.counts,
            cols.comparisons,
        ];
        ensure!(
            fields.iter().map(|v| v.len() as u64).sum::<u64>() <= EXPANDED_LIMIT,
            "配对历史数据过大"
        );
        let parts: Result<Vec<_>> = fields
            .into_par_iter()
            .map(|field| -> Result<_> {
                if field.is_empty() {
                    return Ok(Vec::new());
                }
                let mut encoder = ZlibEncoder::new(
                    (field.len() as u64).to_le_bytes().to_vec(),
                    Compression::fast(),
                );
                for chunk in field.chunks(1024 * 1024) {
                    p.check()?;
                    encoder.write_all(chunk)?;
                }
                Ok(encoder.finish()?)
            })
            .collect();
        let parts = parts?;
        let payload_len: usize = parts.iter().map(|part| 4 + part.len()).sum();
        let mut payload = Vec::with_capacity(payload_len);
        for part in parts {
            blob(&mut payload, &part)?;
        }
        Ok((payload, cols.hashes))
    }
}

fn container(
    old: Option<&[u8]>,
    replaced: Option<&[u8]>,
    key: &[u8],
    lead: bool,
    stream: &[u8],
    extra: &[(Vec<u8>, Vec<u8>)],
) -> Result<Vec<u8>> {
    let mut entries = old.map(sessions).transpose()?.unwrap_or_default();
    if let Some(id) = replaced {
        ensure!(entries.remove(id).is_some(), "历史会话已改变");
    }
    // FreeFileSync preserves unrelated sessions when rotating the main
    // key. Collect only our own orphaned tables on the next publication.
    let stale: Vec<_> = entries
        .iter()
        .filter_map(|(&id, &(flag, data))| {
            let parent = HASH_PREFIXES
                .iter()
                .find_map(|prefix| id.strip_prefix(*prefix))?;
            (flag
                && parent.len() == 16
                && data.len() > 16
                && (data.len() - 16).is_multiple_of(20)
                && !entries.contains_key(parent))
            .then_some(id)
        })
        .collect();
    for id in stale {
        entries.remove(id);
    }
    for (id, data) in extra {
        ensure!(
            entries.insert(id, (true, data)).is_none(),
            "历史摘要会话重复"
        );
    }
    ensure!(
        entries.len() < 65536 && !entries.contains_key(key),
        "历史会话过多或标识重复"
    );
    let total_size: usize = 13
        + 4
        + 4
        + 4
        + entries
            .iter()
            .map(|(id, (_, data))| 4 + id.len() + 1 + 4 + data.len())
            .sum::<usize>()
        + (4 + key.len() + 1 + 4 + stream.len());
    let mut bytes = Vec::with_capacity(total_size);
    bytes.extend_from_slice(b"FreeFileSync\0");
    bytes.extend_from_slice(&11u32.to_le_bytes());
    bytes.extend_from_slice(&((entries.len() + 1) as u32).to_le_bytes());
    for (id, (is_lead, data)) in entries.into_iter().chain([(key, (lead, stream))]) {
        blob(&mut bytes, id)?;
        bytes.push(u8::from(is_lead));
        blob(&mut bytes, data)?;
    }
    bytes.extend_from_slice(&crc32fast::hash(&bytes).to_le_bytes());
    ensure!(bytes.len() as u64 <= FILE_LIMIT, "配对历史文件过大");
    Ok(bytes)
}

fn stage(path: &Path, data: &[u8]) -> Result<transfer::StageFile> {
    let mut file = transfer::stage(path)?;
    file.write_all(data)?;
    crate::safety::sync_file_durable(file.as_file())?;
    Ok(file)
}

enum Pending<'a> {
    Local {
        file: &'a Database,
        staged: transfer::StageFile,
        backup: Option<transfer::StageFile>,
        digest: Digest,
    },
    Remote(RemoteStage<'a>),
}
struct RemoteStage<'a> {
    server: &'a remote::Remote,
    file: &'a Database,
    staged: PathBuf,
    saved: Stamp,
    uploaded: bool,
}
impl Drop for RemoteStage<'_> {
    fn drop(&mut self) {
        if self.uploaded {
            let _ = self.server.remove_file(&self.staged);
        }
    }
}
enum Published<'a> {
    Local {
        path: &'a Path,
        digest: Digest,
        backup: Option<transfer::StageFile>,
    },
    Remote {
        server: &'a remote::Remote,
        path: &'a Path,
        digest: Digest,
        backup: Option<PathBuf>,
    },
}
impl Published<'_> {
    fn finish(self) -> Result<()> {
        if let Self::Remote {
            server,
            backup: Some(path),
            ..
        } = self
        {
            server
                .remove_file(&path)
                .with_context(|| format!("配对历史已提交，旧副本清理失败：{}", path.display()))?;
        }
        Ok(())
    }
    fn rollback(self) -> Result<()> {
        match self {
            Self::Local {
                path,
                digest,
                backup,
            } => {
                let recovery = backup
                    .map(|file| {
                        file.verify_name()?;
                        Ok::<_, anyhow::Error>(file.into_inner().keep()?.1)
                    })
                    .transpose()?;
                ensure!(
                    read_db(path, &Progress::default(), None)? == digest,
                    "首侧数据库又被修改，保留备份 {recovery:?}"
                );
                if let Some(saved) = recovery {
                    fs::rename(&saved, path).with_context(|| {
                        format!("恢复历史失败，原数据库保留在 {}", saved.display())
                    })?;
                } else {
                    fs::remove_file(path)?;
                }
                crate::safety::sync_parent_dir_checked(path)?;
            }
            Self::Remote {
                server,
                path,
                digest,
                backup,
            } => {
                server.check_writer()?;
                let (actual, revision) = read_remote(server, &Progress::default(), None)?;
                ensure!(
                    actual.as_deref() == Some(path) && revision == Some(digest),
                    "远程数据库已改变，保留备份 {backup:?}"
                );
                server.remove_file(path)?;
                if let Some(saved) = backup {
                    server.restore_backup(&saved, path, || server.check_writer())?;
                }
            }
        }
        Ok(())
    }
}

impl<'a> Pending<'a> {
    fn publish(self) -> Result<Published<'a>> {
        match self {
            Self::Local {
                file,
                staged,
                backup,
                digest,
            } => {
                staged.verify_name()?;
                let staged = apply::Staged::capture(staged)?;
                staged.publish(&file.path, file.revision.is_some())?;
                let published = Published::Local {
                    path: &file.path,
                    digest,
                    backup,
                };
                if let Err(err) = crate::safety::sync_parent_dir_checked(&file.path) {
                    if let Err(rollback) = published.rollback() {
                        return Err(err).context(format!("无法回滚本地配对历史：{rollback:#}"));
                    }
                    return Err(err);
                }
                Ok(published)
            }
            Self::Remote(mut stage) => {
                let server = stage.server;
                server.check_writer()?;
                let path = &stage.file.path;
                let backup = if let Some(digest) = stage.file.revision {
                    let backup = PathBuf::from(remote::temporary_name()?);
                    server.backup_revision(path, &backup, digest)?;
                    Some(backup)
                } else {
                    None
                };
                if let Err(e) = server
                    .publish_verified(&stage.staged, path, &stage.saved, || server.check_writer())
                {
                    if let Some(old) = &backup {
                        server
                            .restore_backup(old, path, || server.check_writer())
                            .with_context(|| {
                                format!("恢复远程历史失败，原数据库保留在 {}", old.display())
                            })?;
                    }
                    return Err(e);
                }
                stage.uploaded = false;
                Ok(Published::Remote {
                    server,
                    path,
                    digest: stage.saved.hash.context("缺少配对历史摘要")?,
                    backup,
                })
            }
        }
    }
}
impl Source {
    fn prepare(
        &self,
        side: usize,
        key: &[u8],
        stream: &[u8],
        extra: &[(Vec<u8>, Vec<u8>)],
        p: &Progress,
    ) -> Result<Pending<'_>> {
        let file = &self.files[side];
        let mut old = Vec::new();
        file.check(p, Some(&mut old))?;
        let bytes = container(
            file.revision.map(|_| old.as_slice()),
            self.common.as_deref(),
            key,
            side == 0,
            stream,
            extra,
        )?;
        if let Some(server) = &file.server {
            drop(old);
            server.check_writer()?;
            let staged = PathBuf::from(remote::temporary_name()?);
            if let Some(peer) = &server.peer {
                let saved = peer.write_record(&staged, &bytes, None, p)?;
                return Ok(Pending::Remote(RemoteStage {
                    server,
                    file,
                    staged,
                    saved,
                    uploaded: true,
                }));
            }
            ensure!(server.stat(&staged)?.is_none(), "远程临时路径已占用");
            let digest = transfer::digest(&bytes);
            let mut stage = RemoteStage {
                server,
                file,
                staged,
                saved: remote::remote_stamp(false, bytes.len() as u64, SystemTime::now()),
                uploaded: true,
            };
            stage.saved.hash = Some(digest);
            if let Err(error) = server.send_stream(
                &stage.staged,
                &mut bytes.as_slice(),
                &stage.saved,
                p,
                &AtomicU64::new(0),
            ) {
                stage.uploaded = remote::Remote::should_cleanup_stage(&error);
                return Err(error);
            }
            stage.saved = server.verify_stage(&stage.staged, &stage.saved, digest, true, p)?;
            return Ok(Pending::Remote(stage));
        }
        let staged = stage(&file.path, &bytes)?;
        let backup = if side == 0 && file.revision.is_some() {
            Some(stage(&file.path, &old)?)
        } else {
            None
        };
        if file.revision.is_some() {
            let meta = fs::symlink_metadata(&file.path)?;
            ensure!(meta.is_file() && !special(&meta), "共享同步数据库已被替换");
            let permissions = meta.permissions();
            staged.as_file().set_permissions(permissions.clone())?;
            if let Some(copy) = &backup {
                copy.as_file().set_permissions(permissions)?;
            }
        }
        Ok(Pending::Local {
            file,
            staged,
            digest: transfer::digest(&bytes),
            backup,
        })
    }

    pub(in crate::engine) fn save(
        &self,
        snapshot: &History,
        method: Compare,
        writers: &dir_lock::Writers,
        p: &Progress,
    ) -> Result<Digest> {
        let (payload, hashes) = Columns::encode(tree(snapshot, p)?, method, p)?;
        let (a, b) = payload.split_at(payload.len() / 2);
        let streams = [a, b].map(|half| {
            let mut bytes = Vec::with_capacity(4 + half.len());
            bytes.extend_from_slice(&6u32.to_le_bytes());
            bytes.extend_from_slice(half);
            bytes
        });
        drop(payload);
        let mut key = [0u8; 16];
        getrandom::fill(&mut key).context("无法生成配对历史标识")?;
        let base = token(&key, &streams[0], &streams[1]);
        let revision = shared_token(
            base,
            hashes
                .each_ref()
                .map(|v| if v.len() > 16 { &v[16..] } else { &[][..] }),
        );
        let bound = bindings(base);
        let mut extra = Vec::new();
        for (i, mut table) in hashes.into_iter().enumerate() {
            if table.len() > 16 {
                table[..16].copy_from_slice(&bound[i]);
                extra.push(([HASH_PREFIXES[i], &key].concat(), table));
            }
        }
        let (left, right) = rayon::join(
            || self.prepare(0, &key, &streams[0], &extra, p),
            || self.prepare(1, &key, &streams[1], &[], p),
        );
        let (left, right) = (left?, right?);
        self.verify(p)?;
        writers.verify()?;
        p.check()?;
        // Once the first side commits, finish the pair even if cancelled.
        let first = left.publish()?;
        match right.publish() {
            Ok(second) => {
                // Both databases already contain the new session. Return its
                // token even when the server refuses to discard a backup.
                for side in [first, second] {
                    if let Err(error) = side.finish() {
                        p.cleanup_warnings
                            .lock()
                            .unwrap()
                            .push(format!("{error:#}"));
                    }
                }
            }
            Err(error) => {
                first
                    .rollback()
                    .context("第二侧写入失败，第一侧回滚未完成")?;
                return Err(error).context("第二侧历史写入失败，已还原第一侧");
            }
        }
        Ok(revision)
    }
}

#[test]
fn canonical_siblings_are_unique_within_each_parent() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = Stamp::read(&tmp.path().metadata().unwrap()).unwrap();
    let p = Progress::default();
    let mut history = History::new();
    for name in ["a/Café/one", "a/Café/two", "b/CAFÉ"] {
        history.insert(PathBuf::from(name), [dir.clone(), dir.clone()]);
    }
    assert_eq!(tree(&history, &p).unwrap().len(), 7);
    for name in ["a/CAFÉ", "a/Cafe\u{301}", "a/ Café "] {
        let path = PathBuf::from(name);
        history.insert(path.clone(), [dir.clone(), dir.clone()]);
        assert!(tree(&history, &p).is_err());
        history.remove(&path);
    }
}
