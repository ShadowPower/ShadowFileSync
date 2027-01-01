//! Custom version stores where at least one endpoint is remote. Copy and
//! verify the archive before allowing the normal destination commit.
use super::*;
use std::sync::Arc;

struct Endpoint {
    anchor: Box<roots::Anchor>,
    direct: bool,
    root: PathBuf,
    server: Option<Arc<remote::Remote>>,
}

pub(super) enum Guard {
    Local(dir_lock::Writers),
    Server(remote::Lease),
}
impl Guard {
    pub(super) fn verify(&self) -> Result<()> {
        match self {
            Self::Local(w) => w.verify(),
            Self::Server(w) => w.verify(),
        }
    }
}

impl Endpoint {
    fn open(text: &str, at: crate::paths::Instant, direct: bool, p: &Progress) -> Result<Self> {
        let (root, mut anchor) = roots::Anchor::for_access(text, at, p)?;
        if direct && let Some(server) = &mut anchor.server {
            Arc::get_mut(server).context("存档服务器已共用")?.direct = true;
        }
        ensure!(anchor.path() == root, "版本目录或恢复目标不存在：{text}");
        Ok(Self {
            direct,
            root,
            server: anchor.server.clone(),
            anchor: Box::new(anchor),
        })
    }
    fn id(&self) -> Result<String> {
        transfer::key(&self.root)
    }
    fn verify(&self) -> Result<()> {
        self.anchor.verify_local()
    }
    fn hold(&self, lock_directories: bool, p: &Progress) -> Result<Guard> {
        self.verify()?;
        self.anchor.verify_drive(p)?;
        if let Some(server) = &self.server {
            if lock_directories {
                server.wait_root(p)?;
                Ok(Guard::Server(remote::Lease::hold(server.clone(), p)?))
            } else {
                Ok(Guard::Server(remote::Lease::unlocked(server.clone(), p)))
            }
        } else if lock_directories {
            Ok(Guard::Local(dir_lock::Writers::hold([&self.root], p)?))
        } else {
            Ok(Guard::Local(dir_lock::Writers::default()))
        }
    }
    fn stat(&self, path: &Path) -> Result<Option<Stamp>> {
        self.verify()?;
        if let Some(server) = &self.server {
            if !server.archive_parents(path)? {
                return Ok(None);
            }
            server.stat(path)
        } else {
            if !check_parents(&self.root, path, false)? {
                return Ok(None);
            }
            let abs = self.root.join(path);
            leaf_metadata(&abs, self.direct)?
                .map(|m| Stamp::read_entry(&abs, &m))
                .transpose()
        }
    }
    fn validate(&self, path: &Path, stamp: &Stamp, p: &Progress) -> Result<()> {
        self.verify()?;
        ensure!(
            !stamp.dir && (stamp.extra().link.is_none() || self.direct),
            "存档端不支持该链接类型"
        );
        if let Some(server) = &self.server {
            ensure!(server.archive_parents(path)?, "远程父目录已改变");
            server.validate(path, Some(stamp), true, p)
        } else {
            validate(&self.root, path, Some(stamp), p, true, 1024 * 1024)
        }
    }
    fn remove_verified(
        &self,
        path: &Path,
        stamp: &Stamp,
        guard: &Guard,
        p: &Progress,
    ) -> Result<()> {
        guard.verify()?;
        self.validate(path, stamp, p)?;
        guard.verify()?;
        if let Some(server) = &self.server {
            server.remove_checked(path, stamp, p)
        } else {
            stamp.unlink(&self.root.join(path))
        }
    }

    fn cleanup_displaced(&self, path: &Path, stamp: &Stamp, guard: &Guard, p: &Progress) {
        p.cleanup(
            &self.root.join(path),
            self.remove_verified(path, stamp, guard, p),
        );
    }

    fn verify_empty(&self, path: &Path, expected: &Stamp, p: &Progress) -> Result<()> {
        let check = || -> Result<()> {
            p.check()?;
            self.anchor.verify_drive(p)?;
            let current = self.stat(path)?.context("存档目录已消失")?;
            ensure!(
                current.dir
                    && current.extra().link.is_none()
                    && current.file_id == expected.file_id
                    && current.modified == expected.modified,
                "存档目录已改变，请重新读取"
            );
            Ok(())
        };
        check()?;
        let empty = if let Some(server) = &self.server {
            server.list(path, p)?.is_empty()
        } else {
            fs::read_dir(self.root.join(path))?
                .next()
                .transpose()?
                .is_none()
        };
        ensure!(empty, "存档目录已非空，请重新读取");
        check()
    }
    fn accepts_documents_from(&self, source: &Self) -> bool {
        matches!((&self.server,&source.server), (Some(to),Some(from)) if to.address.can_archive_documents(&from.address))
    }
    fn check_old(&self, path: &Path, old: Option<&Stamp>, p: &Progress) -> Result<bool> {
        if self.stat(path)?.is_none() {
            return Ok(false);
        }
        let old = old
            .filter(|s| s.verified_receipt())
            .context("存档或恢复位置存在未经登记的文件")?;
        self.validate(path, old, p)?;
        Ok(true)
    }
    fn copy_from(
        &self,
        source: &Endpoint,
        file: &Saved,
        dest: &Path,
        old: Option<&Stamp>,
        guard: &Guard,
        p: &Progress,
    ) -> Result<(Stamp, Option<(PathBuf, Stamp)>)> {
        let from = &file.rel;
        let stamp = &file.file;
        if stamp.document.is_some() {
            ensure!(
                self.accepts_documents_from(source) && stamp.verified_receipt(),
                "在线文档存档和恢复需要同账号 Drive、文档版本号，并在两端启用在线文档"
            );
        }
        source.validate(from, stamp, p)?;
        self.verify()?;
        guard.verify()?;
        let check = |hash: Option<Digest>| -> Result<bool> {
            let mut expected = stamp.clone();
            ensure!(
                hash.is_none() == stamp.document.is_some()
                    && expected.hash.is_none_or(|v| Some(v) == hash),
                "存档来源内容改变"
            );
            expected.hash = hash;
            source.validate(from, &expected, p)?;
            let replace = self.check_old(dest, old, p)?;
            p.check()?;
            guard.verify()?;
            Ok(replace)
        };
        let (hash, revision, displaced) = if let Some(server) = &self.server {
            server.ensure_dir(dest.parent().unwrap())?;
            let stage_once = || -> Result<(PathBuf, Option<Digest>, Stamp)> {
                let temp = dest.with_file_name(remote::temporary_name()?);
                let staged = (|| {
                    let send = |reader: &mut (dyn Read + Send)| {
                        server.send_stream(&temp, reader, stamp, p, &p.read)
                    };
                    let (hash, saved) = if let Some(text) = stamp.link_target() {
                        (
                            Some(transfer::digest(text.as_bytes())),
                            server.stage_link(source.server.as_deref(), from, &temp, stamp)?,
                        )
                    } else if let Some(src) = &source.server
                        && server.can_copy_drive(src)
                    {
                        let saved = server.stage_drive_copy(
                            src,
                            from,
                            &temp,
                            stamp,
                            stamp.document.is_none(),
                            p,
                        )?;
                        ensure!(saved.verified_receipt(), "缺少 Drive 校验摘要或版本号");
                        (saved.hash, saved)
                    } else {
                        let digest = if let Some(src) = &source.server {
                            src.read_for_transfer(server, from, stamp.size, p, send)?
                        } else {
                            send(&mut read_nofollow(&source.root.join(from))?)?
                        };
                        (
                            Some(digest),
                            server.verify_stage(&temp, stamp, digest, true, p)?,
                        )
                    };
                    Ok((hash, saved))
                })();
                match staged {
                    Ok((hash, saved)) => Ok((temp, hash, saved)),
                    Err(err) => {
                        if remote::Remote::should_cleanup_stage(&err) {
                            let _ = server.remove_file(&temp);
                        }
                        Err(err)
                    }
                }
            };
            let (temp, hash, mut saved) = match stage_once() {
                Ok(staged) => staged,
                Err(err) if retry::is_drive_auth_refreshed(&err) => {
                    p.check()?;
                    stage_once()?
                }
                Err(err) => return Err(err),
            };
            let published = (|| {
                let previous = if check(hash)? {
                    let backup = dest.with_file_name(remote::temporary_name()?);
                    let mut parked = old.context("旧版本记录缺失")?.clone();
                    server.publish_saved(dest, &backup, &mut parked, || guard.verify())?;
                    Some((backup, parked))
                } else {
                    None
                };
                if let Err(e) = server.publish_saved(&temp, dest, &mut saved, || guard.verify()) {
                    if let Some((previous, stamp)) = previous {
                        self.validate(&previous, &stamp, p)?;
                        server
                            .restore_backup(&previous, dest, || guard.verify())
                            .with_context(|| {
                                format!("存档回滚失败，旧版本保存在 {}", previous.display())
                            })?;
                    }
                    return Err(e);
                }
                Ok((hash, saved.extra.and_then(|e| e.drive_revision), previous))
            })();
            if published
                .as_ref()
                .is_err_and(remote::Remote::should_cleanup_stage)
            {
                let _ = server.remove_file(&temp);
            }
            published?
        } else if let Some(link) = &stamp.extra().link {
            ensure!(self.direct && cfg!(unix), "此平台不能无损保存 SFTP 链接");
            let hash = transfer::digest(link.text.as_bytes());
            check_parents(&self.root, dest, true)?;
            let abs = self.root.join(dest);
            let staged = link.stage(&abs, stamp.modified)?;
            let replace = check(Some(hash))?;
            check_parents(&self.root, dest, false)?;
            staged.check(link)?;
            let parked = if replace && old.is_some() {
                let mut bytes = [0u8; 8];
                getrandom::fill(&mut bytes).context("无法生成临时备份名")?;
                let hex = bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
                let parked_rel = dest.with_file_name(format!(".shadow-old-{hex}.sfs_tmp"));
                let parked_abs = self.root.join(&parked_rel);
                moves::rename(&abs, &parked_abs)?;
                if let Err(err) = staged.publish(&abs, None, p) {
                    moves::rename(&parked_abs, &abs).with_context(|| {
                        format!("存档回滚失败，旧版本保存在 {}", parked_abs.display())
                    })?;
                    return Err(err);
                }
                Some((parked_rel, old.context("旧版本记录缺失")?.clone()))
            } else {
                staged.publish(&abs, old.filter(|_| replace), p)?;
                None
            };
            (Some(hash), None, parked)
        } else {
            let src = source.server.as_ref().context("跨端存档缺少服务器")?;
            check_parents(&self.root, dest, true)?;
            let abs = self.root.join(dest);
            let mut tmp = transfer::stage(&abs)?;
            let hash = src.download(from, &mut tmp, stamp.size, p)?;
            tmp.as_file().set_modified(stamp.modified)?;
            crate::safety::sync_file_durable(tmp.as_file())?;
            transfer::drop_page_cache(tmp.as_file());
            ensure!(
                fingerprint(tmp.path(), p, 1024 * 1024)? == hash,
                "本地暂存文件校验失败"
            );
            let staged = apply::Staged::capture_copy(tmp, stamp.modified)?;
            let replace = check(Some(hash))?;
            check_parents(&self.root, dest, false)?;
            let parked = if replace && old.is_some() {
                let mut bytes = [0u8; 8];
                getrandom::fill(&mut bytes).context("无法生成临时备份名")?;
                let hex = bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
                let parked_rel = dest.with_file_name(format!(".shadow-old-{hex}.sfs_tmp"));
                let parked_abs = self.root.join(&parked_rel);
                moves::rename(&abs, &parked_abs)?;
                if let Err(err) = staged.publish(&abs, false) {
                    moves::rename(&parked_abs, &abs).with_context(|| {
                        format!("存档回滚失败，旧版本保存在 {}", parked_abs.display())
                    })?;
                    return Err(err);
                }
                Some((parked_rel, old.context("旧版本记录缺失")?.clone()))
            } else {
                staged.publish(&abs, replace)?;
                None
            };
            (Some(hash), None, parked)
        };
        self.finalize_copy_from(dest, stamp, hash, revision, displaced, guard, p)
    }

    #[allow(clippy::too_many_arguments)]
    fn finalize_copy_from(
        &self,
        dest: &Path,
        stamp: &Stamp,
        hash: Option<Digest>,
        revision: Option<DriveRevision>,
        displaced: Option<(PathBuf, Stamp)>,
        guard: &Guard,
        p: &Progress,
    ) -> Result<(Stamp, Option<(PathBuf, Stamp)>)> {
        let verified = (|| -> Result<Stamp> {
            let is_mtp = self
                .server
                .as_ref()
                .is_some_and(|s| s.address.protocol == remote::Protocol::Mtp);
            let mut result = self.stat(dest)?.context("无法复查已保存版本")?;
            ensure!(
                result.size == stamp.size
                    && result.document == stamp.document
                    && result.extra().drive_revision == revision
                    && result.extra().link == stamp.extra().link
                    && (stamp.extra().link.is_some()
                        || is_mtp
                        || timestamp::seconds(result.modified)
                            == timestamp::seconds(stamp.modified)),
                "存档文件大小或时间不一致"
            );
            result.hash = hash;
            self.validate(dest, &result, p)?;
            Ok(result)
        })();
        match verified {
            Ok(result) => Ok((result, displaced)),
            Err(err) => {
                if let Some((parked, old_stamp)) = displaced {
                    let restored = (|| -> Result<()> {
                        guard.verify()?;
                        self.validate(&parked, &old_stamp, p)?;
                        guard.verify()?;
                        if let Some(server) = &self.server {
                            server.restore_backup(&parked, dest, || guard.verify())?;
                        } else {
                            moves::rename(&self.root.join(&parked), &self.root.join(dest))?;
                        }
                        Ok(())
                    })();
                    if restored.is_err() {
                        let kept = self.root.join(&parked);
                        p.cleanup_warnings
                            .lock_ok()
                            .push(format!("存档校验失败，旧历史版本保留在 {}", kept.display()));
                        return Err(err).with_context(|| {
                            format!(
                                "存档校验失败且无法恢复旧版本，旧版本保存在 {}",
                                kept.display()
                            )
                        });
                    }
                }
                Err(err)
            }
        }
    }
}

pub(super) struct Bridge {
    target: Endpoint,
    vault: Endpoint,
    prefix: PathBuf,
    index: PathBuf,
    initial: Vec<Saved>,
    layout: ReplaceLayout,
    portable: bool,
    added: Mutex<Vec<Saved>>,
    retired: Mutex<Vec<PathBuf>>,
    displaced: Mutex<HashMap<PathBuf, (PathBuf, PathBuf, Stamp)>>,
    time: DateTime<Local>,
    rule: Protection,
}
impl Bridge {
    pub(super) fn open(
        job: &Job,
        (pair, side): (usize, usize),
        data: &Path,
        at: crate::paths::Instant,
        time: DateTime<Local>,
        legacy: Option<&str>,
        p: &Progress,
    ) -> Result<Self> {
        let rule = match legacy {
            None => job.protection_for(pair).clone(),
            Some(folder) => Protection {
                deletion: Deletion::Versions,
                folder: folder.to_owned(),
                ..Default::default()
            },
        };
        rule.validate()?;
        let paths = &job.pairs[pair];
        let path = [&paths.left, &paths.right][side];
        let direct = job.links_for(pair) == LinkMode::Direct
            && remote::direct_links([path.as_str(), rule.folder.as_str()]);
        let target = Endpoint::open(path, at, direct, p)?;
        let vault = Endpoint::open(&rule.folder, at, direct, p)?;
        let base = &vault.root;
        let data = data.canonicalize().unwrap_or_else(|_| data.to_owned());
        ensure!(
            !roots::overlap(base, &data) && !roots::overlap(&target.root, &data),
            "版本目录与应用数据重叠"
        );
        for text in job
            .pairs
            .iter()
            .flat_map(|x| [&x.left, &x.right])
            .filter(|t| !t.is_empty())
        {
            let (root, anchor) = if text == path {
                (target.root.clone(), target.anchor.as_ref().clone())
            } else if vault
                .server
                .as_ref()
                .is_some_and(|s| s.address.protocol == remote::Protocol::Drive)
            {
                roots::Anchor::for_access(text, at, p)?
            } else {
                roots::Anchor::endpoint(text, at)?
            };
            ensure!(
                !roots::overlap(base, &root) && !vault.anchor.alias_overlap(base, &anchor, &root),
                "自定义版本目录与同步任务重叠"
            );
        }
        let id = target.id()?;
        let prefix = Path::new(".shadowfilesync")
            .join(&id[..24])
            .join("versions");
        let index = store_index(&data, &target.root, base, true)?;
        let initial: Vec<Saved> = if legacy.is_none() && apply::metadata(&index)?.is_some() {
            serde_json::from_reader(std::io::BufReader::new(read_nofollow(&index)?))?
        } else {
            vec![]
        };
        let mut layout = ReplaceLayout::default();
        for item in &initial {
            layout.register(item);
            item.archived()?;
            ensure!(
                !item.rel.ancestors().any(filter::internal) && item.file.verified_receipt(),
                "跨端存档索引无效"
            );
        }
        Ok(Self {
            target,
            vault,
            prefix,
            index,
            initial,
            layout,
            portable: job.portable_history && job.changes_for(pair).is_some(),
            added: Mutex::default(),
            retired: Mutex::default(),
            displaced: Mutex::default(),
            time,
            rule,
        })
    }
    pub(super) fn supports_links(&self) -> bool {
        self.vault.direct
    }
    pub(super) fn device_key(&self, devices: &mut crate::storage::Devices) -> Option<String> {
        parallel::key(&self.vault.anchor, devices)
    }
    pub(super) fn root(&self) -> &Path {
        &self.vault.root
    }
    pub(super) fn local_base(&self) -> Option<&Path> {
        self.vault.server.is_none().then_some(self.root())
    }
    #[cfg(unix)]
    pub(super) fn touched_local_dirs(&self, out: &mut std::collections::HashSet<PathBuf>) {
        let Some(base) = self.local_base() else {
            return;
        };
        for saved in self.added.lock_ok().iter() {
            if let Ok(rel) = saved.archived() {
                let archived = base.join(&self.prefix).join(rel);
                collect_archive_dirs(out, &archived, base);
            }
        }
        for (parked, old_path, _) in self.displaced.lock_ok().values() {
            collect_archive_dirs(out, &base.join(parked), base);
            collect_archive_dirs(out, &base.join(old_path), base);
        }
    }
    pub(super) fn lock(&self, lock_directories: bool, p: &Progress) -> Result<Guard> {
        self.vault.hold(lock_directories, p)
    }
    fn case_alias_old(
        &self,
        rel: &Path,
        dest: &Path,
        current: &Stamp,
        p: &Progress,
    ) -> Result<Option<&Saved>> {
        let key = names::key(rel);
        for candidate in self
            .initial
            .iter()
            .filter(|e| e.style == Style::Replace && e.rel != rel && names::key(&e.rel) == key)
        {
            let old_path = self.prefix.join(candidate.archived()?);
            if let Some(server) = &self.vault.server {
                let Some(old_stat) = self.vault.stat(&old_path)? else {
                    continue;
                };
                if !old_stat.same(current)
                    || old_stat.file_id != current.file_id
                    || old_stat.extra().drive_revision != current.extra().drive_revision
                {
                    continue;
                }
                if same_alias_components(Path::new(""), &old_path, dest, |dir, target_key| {
                    let mut matched = None;
                    for (name, _) in server.list(dir, p)? {
                        if names::canonical(&name) == target_key {
                            if matched.is_some() {
                                return Ok(None);
                            }
                            matched = Some(std::ffi::OsString::from(name));
                        }
                    }
                    Ok(matched)
                })? {
                    return Ok(Some(candidate));
                }
            } else if same_local_alias(&self.vault.root, &old_path, dest)? {
                return Ok(Some(candidate));
            }
        }
        Ok(None)
    }
    pub(super) fn archive(
        &self,
        rel: &Path,
        stamp: &Stamp,
        guard: &Guard,
        p: &Progress,
    ) -> Result<()> {
        let mut saved = Saved {
            metadata: Default::default(),
            linked_parent: None,
            rel: rel.to_owned(),
            file: stamp.clone(),
            time: self.time,
            style: self.rule.style,
            scoped: false,
            pid: std::process::id(),
        };
        saved.choose_layout(&self.layout)?;
        let path = self.prefix.join(saved.archived()?);
        let mut replaced_rel = None;
        let old = if saved.style == Style::Replace {
            if let Some(exact) = self
                .initial
                .iter()
                .find(|e| e.style == Style::Replace && e.rel == rel)
            {
                Some(exact)
            } else if let Some(current) = self.vault.stat(&path)? {
                self.case_alias_old(rel, &path, &current, p)?
                    .inspect(|entry| {
                        replaced_rel = Some(entry.rel.clone());
                    })
            } else {
                None
            }
        } else {
            None
        };
        let (copied, displaced) =
            self.vault
                .copy_from(&self.target, &saved, &path, old.map(|e| &e.file), guard, p)?;
        saved.file = copied;
        let old_path = if let Some(old_rel) = &replaced_rel {
            self.prefix
                .join(replace_path(old_rel, self.layout.scoped(old_rel)))
        } else {
            path.clone()
        };
        if let Some((parked, old_stamp)) = displaced {
            self.displaced
                .lock_ok()
                .insert(rel.to_owned(), (parked, old_path, old_stamp));
        }
        let mut expected = stamp.clone();
        expected.hash = saved.file.hash;
        if let Some(old_rel) = replaced_rel {
            self.retired.lock_ok().push(old_rel);
        }
        self.added.lock_ok().push(saved);
        let verified = (|| -> Result<()> {
            if self.vault.server.is_none() {
                crate::safety::sync_parent_dir_checked(&self.vault.root.join(&path))?;
            }
            self.target.validate(rel, &expected, p)?;
            guard.verify()?;
            p.check()?;
            Ok(())
        })();
        if let Err(err) = verified {
            let _ = self.rollback_entry(rel, stamp, guard, p);
            return Err(err);
        }
        Ok(())
    }
    pub(super) fn rollback_entry(
        &self,
        rel: &Path,
        live: &Stamp,
        guard: &Guard,
        p: &Progress,
    ) -> Result<()> {
        // Never keep the mutex across I/O or re-lock it inside an if-let body.
        let displaced = self.displaced.lock_ok().get(rel).cloned();
        if displaced.is_none() && self.rule.style != Style::Replace {
            return Ok(());
        }
        guard.verify()?;
        if let Some((parked, _, stamp)) = &displaced {
            self.vault.validate(parked, stamp, p)?;
        }
        let saved = {
            let added = self.added.lock_ok();
            added.iter().rev().find(|item| item.rel == rel).cloned()
        };
        if let Some(saved) = &saved {
            let dest = self.prefix.join(saved.archived()?);
            // A lost reply can mean that the live file was already removed.
            // Never discard its only verified copy on an ambiguous failure.
            let mut expected = live.clone();
            expected.hash = saved.file.hash;
            self.target
                .validate(rel, &expected, p)
                .context("无法确认原件仍完整，已保留存档")?;
            self.vault.remove_verified(&dest, &saved.file, guard, p)?;
        }
        {
            let mut added = self.added.lock_ok();
            if let Some(pos) = added.iter().rposition(|item| item.rel == rel) {
                added.remove(pos);
            }
        }
        if let Some((parked, old_path, stamp)) = displaced {
            self.vault.validate(&parked, &stamp, p)?;
            guard.verify()?;
            if let Some(server) = &self.vault.server {
                server.restore_backup(&parked, &old_path, || guard.verify())?;
            } else {
                moves::rename(
                    &self.vault.root.join(&parked),
                    &self.vault.root.join(&old_path),
                )?;
            }
            self.displaced.lock_ok().remove(rel);
            self.retired.lock_ok().retain(|old_rel| {
                self.prefix
                    .join(replace_path(old_rel, self.layout.scoped(old_rel)))
                    != old_path
            });
        }
        Ok(())
    }
    pub(super) fn finish(
        self,
        guard: &Guard,
        committed: bool,
        full_run: bool,
        cleanup: &Retention,
    ) -> Result<()> {
        let p = cleanup.p;
        let links = self.supports_links();
        let documents = self.vault.accepts_documents_from(&self.target);
        let mut all: Vec<Saved> = if apply::metadata(&self.index)?.is_some() {
            serde_json::from_reader(std::io::BufReader::new(read_nofollow(&self.index)?))?
        } else {
            self.initial
        };
        let added = self.added.into_inner().unwrap();
        let pending = shared::Pending::new(&self.index);
        let portable = self.portable && self.rule.style != Style::Replace;
        if !added.is_empty() {
            let mut updated: std::collections::HashSet<_> = added
                .iter()
                .filter(|e| e.style == Style::Replace)
                .map(|e| &e.rel)
                .collect();
            let retired = self.retired.into_inner().unwrap();
            updated.extend(retired.iter());
            all.retain(|e| e.style != Style::Replace || !updated.contains(&e.rel));
            all.extend(added);
            write_json(&self.index, &all)?;
            if portable {
                pending.mark()?;
            }
        }
        // Do not retire the previous version before the new index is durable.
        for (_, (parked, _, old_stamp)) in self.displaced.into_inner().unwrap() {
            if committed {
                self.vault.cleanup_displaced(&parked, &old_stamp, guard, p);
            } else {
                p.cleanup_warnings.lock_ok().push(format!(
                    "同步未完整提交，旧历史版本保留在 {}",
                    self.vault.root.join(parked).display()
                ));
            }
        }
        let trim = cleanup.plan.trim_versions(cleanup.pair);
        if !full_run || (!trim && !(portable && pending.exists()?)) {
            return Ok(());
        }
        let local_len = all.len();
        let vault = || {
            // Several pairs can share a vault. Use the connection that owns
            // the lease, even if another pair acquired it first.
            match guard {
                Guard::Local(w) => shared::Vault::Local(&self.vault.root, w),
                Guard::Server(lease) => shared::Vault::Remote(lease.server()),
            }
        };
        let mut catalog = if self.portable {
            Some(shared::Catalog::merge_native(
                vault(),
                self.prefix.with_file_name("retention-v1.json"),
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
        all.sort_by_key(|e| std::cmp::Reverse(e.time));
        let mut keep = Vec::new();
        let mut limits = Limits::new(&self.rule, Local::now());
        let len = all.len();
        let mut dirs = shared::EmptyDirs::default();
        for item in all {
            p.check()?;
            if item.style == Style::Replace
                || (item.file.extra().link.is_some() && !links)
                || (item.file.document.is_some() && !documents)
            {
                keep.push(item);
                continue;
            }
            let path = self.prefix.join(item.archived()?);
            if !self.vault.stat(&path)?.is_some_and(|m| {
                m.same(&item.file) && m.extra().drive_revision == item.file.extra().drive_revision
            }) {
                continue;
            }
            if limits.excess(&item) {
                self.vault.verify()?;
                let removed = match guard {
                    Guard::Local(w) => {
                        cleanup.local(&self.vault.root, &path, &item.file, w, 1024 * 1024)?
                    }
                    Guard::Server(lease) => cleanup.remote(
                        self.vault.server.as_ref().context("缺少远程版本目录")?,
                        lease.server(),
                        &path,
                        &item.file,
                    )?,
                };
                if !removed {
                    keep.push(item);
                    continue;
                }
                dirs.removed(&self.prefix, &path);
            } else {
                keep.push(item)
            }
        }
        if let Some(catalog) = &mut catalog {
            catalog.save_native(&keep, p)?;
        }
        if local_len != len || len != keep.len() {
            write_json(&self.index, &keep)?;
        }
        dirs.prune(vault(), p)
    }
    pub(super) fn list(
        self: Arc<Self>,
        side: usize,
        p: &Progress,
        out: &mut Vec<Version>,
        legacy: Option<bool>,
    ) -> Result<()> {
        let documents = self.target.accepts_documents_from(&self.vault);
        let mut known = std::collections::HashSet::new();
        let mut add = |saved, path| {
            out.push(Version {
                origin: Origin::Bridge(self.clone(), path),
                side,
                saved,
            })
        };
        for item in &self.initial {
            p.check()?;
            if item.file.extra().link.is_some() && !self.supports_links()
                || item.file.document.is_some() && !documents
            {
                continue;
            }
            let path = self.prefix.join(item.archived()?);
            if self.vault.stat(&path)?.is_some_and(|m| {
                m.same(&item.file) && m.extra().drive_revision == item.file.extra().drive_revision
            }) {
                add(item.clone(), path.clone());
            }
            known.insert(path);
        }
        let start = if legacy.is_some() {
            PathBuf::new()
        } else {
            self.prefix.clone()
        };
        let mut pending = vec![(start, None)];
        while let Some((dir, directory)) = pending.pop() {
            p.check()?;
            ensure!(dir.components().count() <= 256, "存档层次过深");
            let mut visit = |path: PathBuf, stamp: Stamp| {
                if filter::internal(&path)
                    || known.contains(&path)
                    || stamp.document.is_some() && !documents
                {
                    return;
                }
                if stamp.dir {
                    pending.push((path, Some(stamp)))
                } else if let Some(item) = match legacy {
                    Some(replace) => legacy::entry(&path, stamp, replace),
                    None => legacy::native(path.strip_prefix(&self.prefix).unwrap(), stamp),
                } {
                    add(item, path);
                }
            };
            // Inspect the unfiltered listing. An excluded link or internal
            // file also makes the directory non-empty.
            let empty;
            if let Some(server) = &self.vault.server {
                if !server.archive_parents(&dir.join("entry"))? {
                    continue;
                }
                let entries = server.list(&dir, p)?;
                empty = entries.is_empty();
                for (name, item) in entries {
                    if let Some(stamp) = item {
                        visit(dir.join(name), stamp);
                    }
                }
            } else if check_parents(self.root(), &dir.join("entry"), false)? {
                let mut entries = fs::read_dir(self.root().join(&dir))?.peekable();
                empty = entries.peek().is_none();
                for item in entries {
                    p.check()?;
                    let entry = item?;
                    let meta = entry.metadata()?;
                    if !special(&meta) || (self.vault.direct && meta.is_symlink()) {
                        visit(
                            dir.join(entry.file_name()),
                            Stamp::read_entry(&entry.path(), &meta)?,
                        );
                    }
                }
            } else {
                continue;
            }
            if empty
                && let (Some(replace), Some(stamp)) = (legacy, directory)
                && let Some(saved) = legacy::entry(&dir, stamp, replace)
                && saved.style != Style::File
            {
                add(saved, dir);
            }
        }
        Ok(())
    }
    pub(super) fn restore_lock(&self, p: &Progress) -> Result<Guard> {
        self.target.hold(true, p)
    }
    pub(super) fn restore(
        &self,
        item: &Saved,
        path: &Path,
        guard: &Guard,
        p: &Progress,
    ) -> Result<PathBuf> {
        let mut from = item.clone();
        from.rel = path.to_owned();
        let mut dest = item.rel.clone();
        if self.target.stat(&dest)?.is_some() {
            let mut name = dest.file_stem().context("无效文件名")?.to_owned();
            name.push(format!(
                " (恢复 {})",
                Local::now().format("%Y%m%d-%H%M%S-%f")
            ));
            if let Some(ext) = dest.extension() {
                name.push(".");
                name.push(ext);
            }
            dest.set_file_name(name);
        }
        if item.file.dir {
            self.vault.verify_empty(path, &item.file, p)?;
            guard.verify()?;
            if let Some(server) = &self.target.server {
                server.ensure_dir(dest.parent().context("缺少恢复目录的父路径")?)?;
            } else {
                check_parents(&self.target.root, &dest, true)?;
            }
            self.vault.verify_empty(path, &item.file, p)?;
            guard.verify()?;
            p.check()?;
            if let Some(server) = &self.target.server {
                server.restore_empty_dir(&dest, p)?;
            } else {
                self.target.verify()?;
                ensure!(
                    check_parents(&self.target.root, &dest, false)?,
                    "恢复目录的父路径已消失"
                );
                fs::create_dir(self.target.root.join(&dest))?;
            }
        } else {
            self.target
                .copy_from(&self.vault, &from, &dest, None, guard, p)?;
        }
        Ok(self.target.root.join(dest))
    }
}

#[test]
fn workspace_custom_archive_copies_rechecks_and_restores_document() {
    use serde_json::json;
    let time = Local::now();
    let endpoint = |script| {
        let (server, worker) = remote::workspace_server(script);
        let (root, mut anchor) =
            roots::Anchor::endpoint("gdrive:/user@example.org:team|documents", time).unwrap();
        anchor.server = Some(Arc::new(server));
        (
            Endpoint {
                direct: false,
                root,
                server: anchor.server.clone(),
                anchor: Box::new(anchor),
            },
            worker,
        )
    };
    let list = |files: serde_json::Value| {
        (
            "/files?",
            json!({"incompleteSearch":false,"files":files}).to_string(),
        )
    };
    let source = remote::workspace_entry("original", "report");
    let stage = remote::workspace_entry("copied", "__TEMP__");
    let mut published = remote::workspace_entry("copied", "archive");
    published["version"] = json!("10");
    let (src, reader) = endpoint(vec![list(json!([source])); 4]);
    let (dst, writer) = endpoint(vec![
        list(json!([])),
        (
            "POST /drive/v3/files/original/copy?",
            json!({"id":"copied","version":"9"}).to_string(),
        ),
        list(json!([stage])),
        list(json!([])),
        list(json!([stage])),
        list(json!([])),
        ("GET /drive/v3/files/copied?", stage.to_string()),
        ("PATCH /drive/v3/files/copied?", published.to_string()),
        list(json!([published])),
        list(json!([published])),
    ]);
    let p = Progress::default();
    let guard = Guard::Local(dir_lock::Writers::hold(std::iter::empty::<&PathBuf>(), &p).unwrap());
    let rel = PathBuf::from("report");
    let file = src.stat(&rel).unwrap().unwrap();
    let item = Saved {
        rel,
        file,
        time,
        style: Style::Folder,
        scoped: false,
        pid: 1,
        metadata: Default::default(),
        linked_parent: None,
    };
    let (result, _) = dst
        .copy_from(&src, &item, Path::new("archive"), None, &guard, &p)
        .unwrap();
    assert!(result.verified_receipt());
    let revision = result.extra().drive_revision.as_ref().unwrap();
    assert_eq!(revision.id, "copied");
    assert_eq!(revision.version.get(), 10);
    reader.join().unwrap();
    writer.join().unwrap();

    // Verify remote staging retries once with a fresh temp path on Drive 401 refresh.
    let (src_retry, reader_retry) = endpoint(vec![list(json!([source])); 5]);
    let (dst_server, writer_retry) = remote::workspace_auth_server(
        vec![
            // Attempt 1: destination check ok, POST /copy hits 401 -> refreshes token, cleans up temp1 (not found).
            (
                "GET /drive/v3/files?",
                "stale",
                json!({"incompleteSearch":false,"files":[]}).to_string(),
            ),
            (
                "POST /drive/v3/files/original/copy?",
                "stale",
                "unauthorized".into(),
            ),
            (
                "GET /drive/v3/files?",
                "fresh",
                json!({"incompleteSearch":false,"files":[]}).to_string(),
            ),
            // Attempt 2: fresh temp2 -> destination + POST /copy + verify + publish succeed!
            (
                "GET /drive/v3/files?",
                "fresh",
                json!({"incompleteSearch":false,"files":[]}).to_string(),
            ),
            (
                "POST /drive/v3/files/original/copy?",
                "fresh",
                json!({"id":"copied","version":"9"}).to_string(),
            ),
            (
                "GET /drive/v3/files?",
                "fresh",
                json!({"incompleteSearch":false,"files":[stage]}).to_string(),
            ),
            (
                "GET /drive/v3/files?",
                "fresh",
                json!({"incompleteSearch":false,"files":[]}).to_string(),
            ),
            (
                "GET /drive/v3/files?",
                "fresh",
                json!({"incompleteSearch":false,"files":[stage]}).to_string(),
            ),
            (
                "GET /drive/v3/files?",
                "fresh",
                json!({"incompleteSearch":false,"files":[]}).to_string(),
            ),
            ("GET /drive/v3/files/copied?", "fresh", stage.to_string()),
            (
                "PATCH /drive/v3/files/copied?",
                "fresh",
                published.to_string(),
            ),
            (
                "GET /drive/v3/files?",
                "fresh",
                json!({"incompleteSearch":false,"files":[published]}).to_string(),
            ),
            (
                "GET /drive/v3/files?",
                "fresh",
                json!({"incompleteSearch":false,"files":[published]}).to_string(),
            ),
        ],
        3,
    );
    let (root_retry, mut anchor_retry) =
        roots::Anchor::endpoint("gdrive:/user@example.org:team|documents", time).unwrap();
    anchor_retry.server = Some(dst_server);
    let dst_retry = Endpoint {
        direct: false,
        root: root_retry,
        server: anchor_retry.server.clone(),
        anchor: Box::new(anchor_retry),
    };
    let file_retry = src_retry.stat(&item.rel).unwrap().unwrap();
    let item_retry = Saved {
        file: file_retry,
        ..item.clone()
    };
    let (res_retry, _) = dst_retry
        .copy_from(
            &src_retry,
            &item_retry,
            Path::new("archive"),
            None,
            &guard,
            &p,
        )
        .unwrap();
    assert!(res_retry.verified_receipt());
    reader_retry.join().unwrap();
    let copy_names = writer_retry.join().unwrap();
    assert_eq!(copy_names.len(), 2);
    assert_ne!(
        copy_names[0], copy_names[1],
        "retry must generate a fresh temp staging name"
    );

    let (vault, reader) = endpoint(vec![list(json!([published])); 3]);
    let stage = remote::workspace_entry("restored", "__TEMP__");
    let mut restored = remote::workspace_entry("restored", "report");
    restored["version"] = json!("12");
    let (target, writer) = endpoint(vec![
        list(json!([])),
        list(json!([])),
        (
            "POST /drive/v3/files/copied/copy?",
            json!({"id":"restored","version":"9"}).to_string(),
        ),
        list(json!([stage])),
        list(json!([])),
        list(json!([stage])),
        list(json!([])),
        ("GET /drive/v3/files/restored?", stage.to_string()),
        ("PATCH /drive/v3/files/restored?", restored.to_string()),
        list(json!([restored])),
        list(json!([restored])),
    ]);
    let bridge = Bridge {
        target,
        vault,
        prefix: Default::default(),
        index: Default::default(),
        initial: vec![],
        layout: Default::default(),
        portable: true,
        added: Mutex::default(),
        retired: Mutex::default(),
        displaced: Mutex::default(),
        time,
        rule: Default::default(),
    };
    let saved = Saved {
        file: result,
        ..item
    };
    let dest = bridge
        .restore(&saved, Path::new("archive"), &guard, &p)
        .unwrap();
    assert_eq!(dest, bridge.target.root.join("report"));
    reader.join().unwrap();
    writer.join().unwrap();
}

#[test]
fn drive_legacy_empty_folder_rejects_replacement_and_excluded_children() {
    use serde_json::json;
    let listing = |files| {
        (
            "/files?",
            json!({"incompleteSearch": false, "files": files}).to_string(),
        )
    };
    let mut folder = remote::workspace_entry("original", "empty");
    folder["mimeType"] = json!("application/vnd.google-apps.folder");
    let mut other = folder.clone();
    other["id"] = json!("replaced");
    let mut hidden = remote::workspace_entry("child", "excluded");
    hidden["parents"] = json!(["original"]);
    hidden["mimeType"] = json!("application/vnd.google-apps.shortcut");
    for case in ["empty", "replaced", "hidden"] {
        let mut script = vec![listing(json!([folder])); 3];
        if case == "hidden" {
            script.push(listing(json!([hidden])));
        } else {
            script.push(listing(json!([])));
            script.push(listing(if case == "replaced" {
                json!([other])
            } else {
                json!([folder])
            }));
        }
        let (server, worker) = remote::workspace_server(script);
        let (root, mut anchor) =
            roots::Anchor::endpoint("gdrive:/user@example.org:team|documents", Local::now())
                .unwrap();
        anchor.server = Some(Arc::new(server));
        let source = Endpoint {
            root,
            direct: false,
            server: anchor.server.clone(),
            anchor: Box::new(anchor),
        };
        let path = Path::new("empty");
        let folder_stamp = source.stat(path).unwrap().unwrap();
        let result = source.verify_empty(path, &folder_stamp, &Progress::default());
        assert_eq!(result.is_ok(), case == "empty", "{case}: {result:?}");
        worker.join().unwrap();
    }
}

#[cfg(test)]
fn rollback_fixture() -> (tempfile::TempDir, Bridge, PathBuf, PathBuf) {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let live = root.join("live");
    let vault = root.join("vault");
    fs::create_dir(&live).unwrap();
    fs::create_dir(&vault).unwrap();
    let mut job = Job::default();
    job.pairs[0].right = live.display().to_string();
    job.protection.deletion = Deletion::Versions;
    job.protection.folder = vault.display().to_string();
    job.protection.style = Style::Replace;
    let now = Local::now();
    let bridge = Bridge::open(
        &job,
        (0, 1),
        &root.join("data"),
        now,
        now,
        None,
        &Progress::default(),
    )
    .unwrap();
    let rel = PathBuf::from("entry");
    let latest = bridge.prefix.join("latest/entry");
    let parked = latest.with_file_name(".shadow-old-test.sfs_tmp");
    fs::create_dir_all(vault.join(latest.parent().unwrap())).unwrap();
    fs::write(live.join(&rel), b"current").unwrap();
    fs::write(vault.join(&parked), b"earlier").unwrap();
    fs::copy(live.join(&rel), vault.join(&latest)).unwrap();
    let mut old = bridge.vault.stat(&parked).unwrap().unwrap();
    old.hash = Some(transfer::digest(b"earlier"));
    let mut file = bridge.vault.stat(&latest).unwrap().unwrap();
    file.hash = Some(transfer::digest(b"current"));
    bridge.added.lock_ok().push(Saved {
        rel: rel.clone(),
        file,
        time: now,
        style: Style::Replace,
        scoped: false,
        pid: 1,
        metadata: Default::default(),
        linked_parent: None,
    });
    bridge
        .displaced
        .lock_ok()
        .insert(rel, (parked.clone(), latest.clone(), old));
    (temp, bridge, vault.join(latest), vault.join(parked))
}

#[test]
fn bridge_rollback_restores_previous_latest_without_relocking_map() {
    let (_temp, bridge, latest, parked) = rollback_fixture();
    let guard = Guard::Local(dir_lock::Writers::default());
    let live = bridge.target.stat(Path::new("entry")).unwrap().unwrap();
    bridge
        .rollback_entry(Path::new("entry"), &live, &guard, &Progress::default())
        .unwrap();
    assert_eq!(fs::read(latest).unwrap(), b"earlier");
    assert!(!parked.exists());
    assert!(bridge.displaced.lock_ok().is_empty());
}

#[test]
fn bridge_rollback_preserves_only_copy_and_changed_archives() {
    for change in ["missing", "live", "latest", "parked"] {
        let (_temp, bridge, latest, parked) = rollback_fixture();
        let rel = Path::new("entry");
        let live = bridge.target.stat(rel).unwrap().unwrap();
        let source = bridge.target.root.join(rel);
        if change == "missing" {
            fs::remove_file(&source).unwrap();
        } else {
            let path = match change {
                "live" => &source,
                "latest" => &latest,
                _ => &parked,
            };
            let modified = path.metadata().unwrap().modified().unwrap();
            fs::write(path, b"changed").unwrap();
            File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(modified)
                .unwrap();
        }
        let guard = Guard::Local(dir_lock::Writers::default());
        assert!(
            bridge
                .rollback_entry(rel, &live, &guard, &Progress::default())
                .is_err(),
            "{change}"
        );
        assert_eq!(
            fs::read(latest).unwrap(),
            if change == "latest" {
                b"changed"
            } else {
                b"current"
            }
        );
        assert_eq!(
            fs::read(parked).unwrap(),
            if change == "parked" {
                b"changed"
            } else {
                b"earlier"
            }
        );
        assert_eq!(bridge.added.lock_ok().len(), 1);
    }
}

#[test]
fn bridge_cleanup_never_unlinks_changed_parked_file() {
    let (_temp, bridge, _, parked) = rollback_fixture();
    fs::write(&parked, b"another writer").unwrap();
    let p = Progress::default();
    let (path, _, stamp) = bridge
        .displaced
        .lock_ok()
        .remove(Path::new("entry"))
        .unwrap();
    bridge.vault.cleanup_displaced(
        &path,
        &stamp,
        &Guard::Local(dir_lock::Writers::default()),
        &p,
    );
    assert_eq!(fs::read(parked).unwrap(), b"another writer");
    assert_eq!(p.cleanup_warnings.lock_ok().len(), 1);
}

#[test]
fn copy_from_post_publish_verification_failure_restores_or_records_displaced() {
    // Case 1: published file vanishes on post-publish stat -> parked old version is restored cleanly.
    let (_temp, bridge, latest, parked) = rollback_fixture();
    let rel_latest = latest.strip_prefix(&bridge.vault.root).unwrap().to_owned();
    let rel_parked = parked.strip_prefix(&bridge.vault.root).unwrap().to_owned();
    let mut old_stamp = bridge.vault.stat(&rel_parked).unwrap().unwrap();
    old_stamp.hash = Some(transfer::digest(b"earlier"));
    let expected_new = bridge.vault.stat(&rel_latest).unwrap().unwrap();
    fs::remove_file(&latest).unwrap();

    let p = Progress::default();
    let guard = Guard::Local(dir_lock::Writers::default());
    let err = bridge
        .vault
        .finalize_copy_from(
            &rel_latest,
            &expected_new,
            Some(transfer::digest(b"current")),
            None,
            Some((rel_parked.clone(), old_stamp.clone())),
            &guard,
            &p,
        )
        .unwrap_err();
    assert!(format!("{err:#}").contains("无法复查已保存版本"), "{err:#}");
    assert_eq!(fs::read(&latest).unwrap(), b"earlier");
    assert!(
        !parked.exists(),
        "parked backup must be restored, not leaked"
    );
    assert!(p.cleanup_warnings.lock_ok().is_empty());

    // Case 2: published file has mismatched content so restore cannot overwrite dest ->
    // parked backup path is surfaced in both error context and cleanup_warnings.
    let (_temp2, bridge2, latest2, parked2) = rollback_fixture();
    let rel_latest2 = latest2
        .strip_prefix(&bridge2.vault.root)
        .unwrap()
        .to_owned();
    let rel_parked2 = parked2
        .strip_prefix(&bridge2.vault.root)
        .unwrap()
        .to_owned();
    let mut old_stamp2 = bridge2.vault.stat(&rel_parked2).unwrap().unwrap();
    old_stamp2.hash = Some(transfer::digest(b"earlier"));
    let expected_new2 = bridge2.vault.stat(&rel_latest2).unwrap().unwrap();
    fs::write(&latest2, b"corrupted-size").unwrap();

    let p2 = Progress::default();
    let err2 = bridge2
        .vault
        .finalize_copy_from(
            &rel_latest2,
            &expected_new2,
            Some(transfer::digest(b"current")),
            None,
            Some((rel_parked2, old_stamp2)),
            &guard,
            &p2,
        )
        .unwrap_err();
    let msg = format!("{err2:#}");
    assert!(
        msg.contains("旧版本保存在") && msg.contains(".shadow-old-test.sfs_tmp"),
        "expected parked path in error: {msg}"
    );
    assert!(parked2.exists());
    let warnings = p2.cleanup_warnings.lock_ok();
    assert_eq!(warnings.len(), 1);
    assert!(warnings[0].contains(".shadow-old-test.sfs_tmp"));
}

#[cfg(unix)]
#[test]
fn bridge_touched_local_dirs_walks_added_and_displaced_and_skips_remote_vault() {
    let (_temp, mut bridge, latest, parked) = rollback_fixture();
    let base = bridge.local_base().unwrap().to_owned();

    // Add a nested folder-style archive entry and a displaced entry in a distinct subdir.
    let mut nested = bridge.added.lock_ok()[0].clone();
    nested.rel = PathBuf::from("sub/deep/report.txt");
    nested.style = Style::Folder;
    let nested_archived = base.join(&bridge.prefix).join(nested.archived().unwrap());
    bridge.added.lock_ok().push(nested);

    let alt_old = bridge.prefix.join("latest-2/alt/dir/entry");
    let alt_parked = bridge
        .prefix
        .join("latest-2/park/dir/.shadow-old-alt.sfs_tmp");
    let stamp = bridge.displaced.lock_ok()[Path::new("entry")].2.clone();
    bridge.displaced.lock_ok().insert(
        PathBuf::from("alt/dir/entry"),
        (alt_parked.clone(), alt_old.clone(), stamp),
    );

    let mut direct = std::collections::HashSet::new();
    bridge.touched_local_dirs(&mut direct);

    for expected_file in [
        latest.as_path(),
        parked.as_path(),
        nested_archived.as_path(),
        &base.join(&alt_old),
        &base.join(&alt_parked),
    ] {
        assert!(!direct.contains(expected_file));
        for ancestor in expected_file.ancestors().skip(1) {
            if !ancestor.starts_with(&base) {
                break;
            }
            assert!(
                direct.contains(ancestor),
                "missing touched bridge dir: {}",
                ancestor.display()
            );
            if ancestor == base {
                break;
            }
        }
    }
    if let Some(above_base) = base.parent() {
        assert!(!direct.contains(above_base));
    }

    // Remote vault must not emit any local directories.
    let (server, worker) = remote::workspace_server(vec![]);
    bridge.vault.server = Some(Arc::new(server));
    let mut remote_dirs = std::collections::HashSet::new();
    bridge.touched_local_dirs(&mut remote_dirs);
    assert!(remote_dirs.is_empty());

    // Restore local vault and confirm Archives::touched_local_dirs queries self.bridges directly.
    bridge.vault.server = None;
    let archives = Archives {
        stores: HashMap::new(),
        bridges: HashMap::from([((0, 1), bridge)]),
        test_bridge_dirs: Vec::new(),
        guards: HashMap::new(),
    };
    let via_archives: std::collections::HashSet<PathBuf> =
        archives.touched_local_dirs().into_iter().collect();
    assert_eq!(via_archives, direct);
    worker.join().unwrap();
}
