use super::*;
use crate::model::{Deletion, Protection, Style};
use std::sync::Arc;

pub(in crate::engine) fn random_name() -> Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).context("无法生成临时名称")?;
    Ok(format!(
        ".shadow-{:032x}.sfs_tmp",
        u128::from_le_bytes(bytes)
    ))
}

impl Client {
    pub(super) fn mkdir(&mut self, path: impl AsRef<str>) -> Result<()> {
        let path = path.as_ref();
        match self {
            Self::Ftp(c) => c.mkdir(path)?,
            Self::Sftp(c) => c.mkdir(Path::new(path), 0o755)?,
            Self::Drive(c) => c.mkdir(path)?,
            Self::Mtp(c) => c.create_dir(path)?,
        }
        Ok(())
    }
    pub(super) fn rmdir(&mut self, path: impl AsRef<str>) -> Result<()> {
        let path = path.as_ref();
        match self {
            Self::Ftp(c) => c.rmdir(path)?,
            Self::Sftp(c) => c.rmdir(Path::new(path))?,
            Self::Drive(c) => c.remove(path, true, None)?,
            Self::Mtp(c) => c.remove_dir(path)?,
        }
        Ok(())
    }
    fn rm(&mut self, path: &str) -> Result<()> {
        match self {
            Self::Ftp(c) => c.rm(path)?,
            Self::Sftp(c) => c.unlink(Path::new(path))?,
            Self::Drive(c) => c.remove(path, false, None)?,
            Self::Mtp(c) => c.remove_file(path)?,
        }
        Ok(())
    }
    pub(super) fn rename(&mut self, src: &str, dst: &str) -> Result<()> {
        match self {
            Self::Ftp(c) => c.rename(src, dst)?,
            Self::Sftp(c) => c.rename(
                Path::new(src),
                Path::new(dst),
                Some(ssh2::RenameFlags::empty()),
            )?,
            Self::Drive(c) => c.rename(src, dst)?,
            Self::Mtp(c) => c.rename(src, dst)?,
        }
        Ok(())
    }
}

impl Remote {
    pub fn stat(&self, rel: &Path) -> Result<Option<Stamp>> {
        self.stat_with_cache(rel, true)
    }

    pub(super) fn stat_fresh(&self, rel: &Path) -> Result<Option<Stamp>> {
        self.stat_with_cache(rel, false)
    }

    fn stat_with_cache(&self, rel: &Path, allow_cache: bool) -> Result<Option<Stamp>> {
        let path = self.path(rel)?;
        self.with(|ftp| {
            let ftp = match ftp {
                Client::Ftp(c) => c,
                Client::Sftp(c) => return sftp::stat(c, &path, self.direct),
                Client::Drive(c) => {
                    return if allow_cache {
                        c.stat(&path)
                    } else {
                        c.stat_fresh(&path)
                    };
                }
                Client::Mtp(c) => return c.stat(&path),
            };
            let line = match ftp.mlst(Some(&path)) {
                Ok(line) => line,
                Err(suppaftp::FtpError::UnexpectedResponse(r))
                    if r.status == Status::FileUnavailable =>
                {
                    return Ok(None);
                }
                Err(e) => return Err(e).context("无法复查远程文件，服务器需支持 MLST"),
            };
            Ok(Some(parse_mlst_line(&line)?))
        })
    }

    pub(super) fn invalidate_verified_dir(&self, rel: &Path) {
        let mut dirs = self.verified_dirs.write_ok();
        if !dirs.is_empty() {
            dirs.retain(|p| !p.starts_with(rel));
        }
    }

    // lstat only protects the last component. A directory replaced by a
    // link during a retry can otherwise redirect a rename or a deletion.
    fn sftp_parents(&self, rel: &Path) -> Result<bool> {
        if self.address.protocol != Protocol::Sftp {
            return Ok(true);
        }
        let Some(parent) = rel.parent().filter(|p| !p.as_os_str().is_empty()) else {
            return Ok(true);
        };
        let mut checks = Vec::new();
        let mut dir = PathBuf::new();
        for part in parent.components() {
            dir.push(part);
            checks.push((dir.clone(), self.path(&dir)?));
        }
        self.with(|client| {
            let Client::Sftp(c) = client else {
                bail!("SFTP 协议不一致");
            };
            for (dir, path) in &checks {
                let Some(meta) = sftp::stat(c, path, self.direct)? else {
                    return Ok(false);
                };
                ensure!(
                    meta.dir && meta.extra().link.is_none(),
                    "SFTP 父目录已改变：{}",
                    dir.display()
                );
            }
            Ok(true)
        })
    }

    pub(in crate::engine) fn scan_link(&self, path: &Path, modified: SystemTime) -> Result<Stamp> {
        ensure!(self.sftp_parents(path)?, "SFTP 链接父目录已消失");
        let actual = self.stat(path)?.context("SFTP 链接已消失")?;
        ensure!(
            actual.extra().link.is_some() && actual.modified == modified,
            "读取期间 SFTP 链接已改变"
        );
        Ok(actual)
    }

    pub fn validate(
        &self,
        rel: &Path,
        expected: Option<&Stamp>,
        hash: bool,
        p: &Progress,
    ) -> Result<()> {
        p.check()?;
        let actual = if self.sftp_parents(rel)? {
            self.stat_fresh(rel)?
        } else {
            None
        };
        ensure!(
            match (&actual, expected) {
                (Some(a), Some(b)) if self.address.protocol == Protocol::Drive =>
                    a.matches_drive(b),
                (Some(a), Some(b)) =>
                    a.same(b) && a.extra().drive_revision == b.extra().drive_revision,
                (None, None) => true,
                _ => false,
            },
            "远程文件已改变，请重新比较：{}",
            rel.display()
        );
        if hash
            && let Some(stamp) = expected
            && let Some(digest) = stamp.hash
        {
            let actual = match stamp.link_target() {
                Some(id) => transfer::digest(id.as_bytes()),
                None => self.download(rel, &mut std::io::sink(), stamp.size, p)?,
            };
            ensure!(actual == digest, "远程文件内容已改变");
        }
        Ok(())
    }

    pub fn ensure_dir(&self, rel: &Path) -> Result<()> {
        if rel.as_os_str().is_empty() || self.verified_dirs.read_ok().contains(rel) {
            return Ok(());
        }
        let mut dir = PathBuf::new();
        let mut newly_verified = Vec::new();
        for part in rel.components() {
            dir.push(part);
            if self.verified_dirs.read_ok().contains(&dir) {
                continue;
            }
            if let Some(meta) = self.stat(&dir)? {
                ensure!(meta.dir, "远程父路径不是目录");
                newly_verified.push(dir.clone());
                continue;
            }
            let path = self.path(&dir)?;
            if let Err(e) = self.with(|ftp| ftp.mkdir(&path))
                && !self.stat(&dir)?.is_some_and(|v| v.dir)
            {
                if let Some(parent) = dir.parent()
                    && !parent.as_os_str().is_empty()
                {
                    self.invalidate_verified_dir(parent);
                }
                return Err(e);
            }
            newly_verified.push(dir.clone());
        }
        if !newly_verified.is_empty() {
            self.verified_dirs.write_ok().extend(newly_verified);
        }
        Ok(())
    }

    pub fn rename(&self, from: &Path, to: &Path) -> Result<()> {
        self.rename_checked(from, to, None)
    }
    fn rename_checked(&self, from: &Path, to: &Path, saved: Option<&Stamp>) -> Result<()> {
        ensure!(
            self.sftp_parents(from)? && (from.parent() == to.parent() || self.sftp_parents(to)?),
            "SFTP 移动路径的父目录已消失"
        );
        let src = self.path(from)?;
        let dst = self.path(to)?;
        let spelling =
            from != to && from.parent() == to.parent() && names::key(from) == names::key(to);
        if let Some(existing) = self.stat_fresh(to)? {
            // On case-insensitive servers both lookups may resolve to
            // the same entry. Never replace a second directory entry.
            ensure!(
                spelling
                    && self.address.protocol != Protocol::Drive
                    && self.stat_fresh(from)?.as_ref() == Some(&existing),
                "远程目标已存在：{dst}"
            );
            self.check_exact_spelling(from, &Progress::default())?;
        } else if self.address.protocol == Protocol::Ftp {
            // MLST 550 can mean permission denied. RNTO may still replace
            // the visible target. For case-only moves expect just the source.
            if spelling {
                self.check_exact_spelling(from, &Progress::default())?;
            } else {
                self.check_listing_absent(to, &Progress::default())?;
            }
        }
        // Some SFTP servers rewrite relative links on cross-folder
        // rename. Reject a changed target and put the original back.
        let expected = if self.direct
            && self.address.protocol == Protocol::Sftp
            && from.parent() != to.parent()
        {
            self.stat(from)?
                .and_then(|stamp| stamp.extra.and_then(|e| e.link))
        } else {
            None
        };
        if let Err(err) = self
            .with(|client| match client {
                Client::Drive(d) => d.rename_bound(&src, &dst, saved).map(|_| ()),
                _ => client.rename(&src, &dst),
            })
            .with_context(|| format!("远程改名失败，{src} → {dst}"))
        {
            self.invalidate_verified_dir(from);
            self.invalidate_verified_dir(to);
            if let Some(parent) = to.parent()
                && !parent.as_os_str().is_empty()
            {
                self.invalidate_verified_dir(parent);
            }
            return Err(err);
        }
        self.invalidate_verified_dir(from);
        self.invalidate_verified_dir(to);
        if spelling {
            // Some servers acknowledge RNTO without changing the spelling.
            self.check_exact_spelling(to, &Progress::default())?;
        }
        if let Some(link) = expected {
            let actual = self.stat(to)?.context("移动后 SFTP 链接不存在")?;
            if actual.extra().link.as_ref() != Some(&link) {
                ensure!(
                    actual.extra().link.is_some() && self.stat(from)?.is_none(),
                    "移动后 SFTP 链接发生变化，请检查 {dst}"
                );
                self.with(|ftp| ftp.rename(&dst, &src))
                    .context("SFTP 链接回滚失败")?;
                ensure!(
                    self.stat(from)?.and_then(|s| s.extra.and_then(|e| e.link)) == Some(link),
                    "SFTP 链接回滚后目标已改变"
                );
                bail!("服务器更改了相对链接目标，已还原原链接");
            }
        }
        Ok(())
    }

    // FTP MLST can return the same 550 for a missing name and a denied
    // lookup. Never overwrite a visible entry while undoing a failed RNTO.
    pub(in crate::engine) fn confirm_absent(&self, path: &Path, p: &Progress) -> Result<()> {
        ensure!(
            self.stat_fresh(path)?.is_none(),
            "远程路径仍存在：{}",
            path.display()
        );
        if self.address.protocol == Protocol::Ftp {
            self.check_listing_absent(path, p)?;
        }
        Ok(())
    }

    fn check_listing_absent(&self, path: &Path, p: &Progress) -> Result<()> {
        let key = names::key(Path::new(path.file_name().context("远程文件名无效")?));
        let entries = self.list(path.parent().context("远程父目录无效")?, p)?;
        ensure!(
            !entries
                .iter()
                .any(|(name, _)| names::key(Path::new(name)) == key),
            "无法确认远程文件是否仍存在：{}",
            path.display()
        );
        Ok(())
    }

    // A case-only rename leaves one entry with the original comparison
    // key. Require exactly the new spelling, including on FTP where an
    // MLST 550 alone cannot establish that the old name disappeared.
    fn confirm_renamed(&self, from: &Path, to: &Path, p: &Progress) -> Result<()> {
        if from.parent() != to.parent() || names::key(from) != names::key(to) {
            return self.confirm_absent(from, p);
        }
        ensure!(from != to, "远程原名称与目标相同");
        if let Some(original) = self.stat_fresh(from)? {
            ensure!(
                self.address.protocol != Protocol::Drive
                    && self.stat_fresh(to)?.as_ref() == Some(&original),
                "远程原名称仍存在"
            );
        }
        self.check_exact_spelling(to, p)
    }

    fn check_exact_spelling(&self, to: &Path, p: &Progress) -> Result<()> {
        let parent = to.parent().context("远程路径缺少父目录")?;
        let leaf = to.file_name().context("远程名称无效")?;
        let key = names::key(Path::new(leaf));
        let entries = self.list_for_scan(parent, p)?;
        let mut matches = entries
            .iter()
            .filter(|(name, _)| names::key(Path::new(name)) == key);
        ensure!(
            matches
                .next()
                .is_some_and(|(name, meta)| meta.is_some() && std::ffi::OsStr::new(name) == leaf)
                && matches.next().is_none(),
            "无法确认远程新名称：{}",
            to.display()
        );
        Ok(())
    }

    // A connection can fail after the server performed the rename. Do not
    // issue the operation twice. Reconnect and require a disappeared stage,
    // matching destination content and continued ownership of the lock.
    pub(in crate::engine) fn publish_verified(
        &self,
        from: &Path,
        to: &Path,
        saved: &Stamp,
        verify_lock: impl Fn() -> Result<()>,
    ) -> Result<()> {
        verify_lock()?;
        let Err(error) = self.rename_checked(from, to, Some(saved)) else {
            return Ok(());
        };
        let verify = || -> Result<()> {
            let p = Progress::default();
            if saved.dir {
                bail!("目录改名后连接中断，无法可靠确认远程目录身份");
            }
            verify_lock()?;
            self.confirm_renamed(from, to, &p)?;
            let check_hash = saved.hash.is_some() || saved.extra().link.is_some();
            self.validate(to, Some(saved), check_hash, &p)?;
            self.validate(to, Some(saved), false, &p)?;
            self.confirm_renamed(from, to, &p)?;
            verify_lock()
        };
        verify().map_err(|reason| error.context(format!("无法确认远程提交：{reason:#}")))
    }

    pub(in crate::engine) fn backup_revision(
        &self,
        path: &Path,
        backup: &Path,
        digest: Digest,
    ) -> Result<()> {
        let mut stamp = self.stat(path)?.context("远程记录已消失")?;
        ensure!(
            !stamp.dir && stamp.extra().link.is_none(),
            "远程记录已被替换"
        );
        stamp.hash = Some(digest);
        self.publish_verified(path, backup, &stamp, || self.check_writer())
    }

    pub(in crate::engine) fn restore_backup(
        &self,
        from: &Path,
        to: &Path,
        verify_lock: impl Fn() -> Result<()>,
    ) -> Result<()> {
        verify_lock()?;
        self.confirm_absent(to, &Progress::default())?;
        verify_lock()?;
        self.rename(from, to)
    }

    pub(in crate::engine) fn remove_file(&self, rel: &Path) -> Result<()> {
        ensure!(self.sftp_parents(rel)?, "SFTP 删除路径的父目录已消失");
        let path = self.path(rel)?;
        let res = self.with(|ftp| ftp.rm(&path));
        if res.is_err()
            && let Some(parent) = rel.parent()
            && !parent.as_os_str().is_empty()
        {
            self.invalidate_verified_dir(parent);
        }
        res
    }
    // A lost FTP or SFTP deletion reply is ambiguous. Only reconcile a transport
    // failure, never a negative server reply or a recycle/archive request.
    pub(in crate::engine) fn remove_checked(
        &self,
        rel: &Path,
        expected: &Stamp,
        p: &Progress,
    ) -> Result<()> {
        let dir = expected.dir;
        ensure!(self.sftp_parents(rel)?, "SFTP 删除路径的父目录已消失");
        let path = self.path(rel)?;
        let result = self.with(|client| {
            if let Client::Drive(d) = client {
                d.remove_bound(&path, dir, None, Some(expected))
            } else if dir {
                client.rmdir(&path)
            } else {
                client.rm(&path)
            }
        });
        if dir {
            self.invalidate_verified_dir(rel);
        }
        if let Err(error) = result {
            if !dir
                && let Some(parent) = rel.parent()
                && !parent.as_os_str().is_empty()
            {
                self.invalidate_verified_dir(parent);
            }
            let interrupted = matches!(
                error.downcast_ref::<suppaftp::FtpError>(),
                Some(suppaftp::FtpError::ConnectionError(_) | suppaftp::FtpError::BadResponse)
            ) || error
                .downcast_ref::<ssh2::Error>()
                .is_some_and(retry::sftp_interrupted);
            if interrupted
                && self.check_writer().is_ok()
                && self.sftp_parents(rel)?
                && self.confirm_absent(rel, p).is_ok()
            {
                if self.address.protocol == Protocol::Sftp {
                    // NO_SUCH_PATH also covers a missing ancestor. Require
                    // the original parent chain and a second, independent
                    // directory lookup before acknowledging a lost reply.
                    self.check_listing_absent(rel, p)?;
                    ensure!(self.sftp_parents(rel)?, "SFTP 删除路径的父目录已消失");
                }
                return self.check_writer();
            }
            return Err(error);
        }
        Ok(())
    }
    pub fn can_recycle(&self) -> bool {
        self.address.protocol == Protocol::Drive
    }
    fn recycle(&self, rel: &Path, original: &Path, expected: Option<&Stamp>) -> Result<()> {
        let path = self.path(rel)?;
        let name = original
            .file_name()
            .and_then(|v| v.to_str())
            .context("回收文件名称无效")?;
        self.with(|client| {
            let Client::Drive(d) = client else {
                bail!("此远程服务器不支持回收站")
            };
            d.remove_bound(&path, false, Some(name), expected)
        })
    }
    pub fn check_rule(&self, rule: &Protection) -> Result<()> {
        match rule.deletion {
            Deletion::Permanent => Ok(()),
            Deletion::Recycle if self.can_recycle() => Ok(()),
            Deletion::Recycle => bail!("远程服务器不支持系统回收站，请选择保留历史版本或永久删除"),
            Deletion::Versions => rule.validate(),
        }
    }
    // The final rename can change the document revision. Register the
    // updated stamp only after the entire replacement has committed.
    fn prepare_archive(
        &self,
        rel: &Path,
        stamp: &Stamp,
        rule: &Protection,
        portable: bool,
        p: &Progress,
    ) -> Result<(Stamp, bool)> {
        if rule.style == Style::Replace || (!portable && rule.days == 0 && rule.max_count == 0) {
            return Ok((stamp.clone(), false));
        }
        if stamp.document.is_some() {
            ensure!(
                self.address.documents && stamp.verified_receipt(),
                "Drive 缺少在线文档的版本标识"
            );
            self.validate(rel, Some(stamp), false, p)?;
            self.check_writer()?;
            return Ok((stamp.clone(), true));
        }
        let mut saved = stamp.clone();
        if saved.hash.is_none() {
            saved.hash = Some(match stamp.link_target() {
                Some(id) => transfer::digest(id.as_bytes()),
                None => self.download(rel, &mut std::io::sink(), stamp.size, p)?,
            });
        }
        self.validate(rel, Some(stamp), false, p)?;
        self.check_writer()?;
        Ok((saved, true))
    }
    fn archive(
        &self,
        rel: &Path,
        rule: &Protection,
        at: crate::paths::Instant,
        saved: &mut Stamp,
    ) -> Result<(PathBuf, Option<PathBuf>)> {
        self.check_rule(rule)?;
        ensure!(rule.folder.is_empty(), "未准备自定义版本目录");
        let mut offset = 0;
        let (backup, chosen_at) = loop {
            let at = at + chrono::Duration::seconds(offset);
            let stamp = at.format("%Y-%m-%d %H%M%S").to_string();
            if rule.style == Style::Replace {
                break (self.replace_archive(rel)?, at);
            }
            let backup = versions::remote_archive(rel, rule.style, &stamp)?;
            if self.stat(&backup)?.is_none() {
                break (backup, at);
            }
            offset += 1;
            ensure!(offset < 3600, "找不到可用的 远程版本名称");
        };
        saved.extra_mut().archived_utc = Some(chosen_at.timestamp());
        self.ensure_dir(backup.parent().unwrap())?;
        if rule.style == Style::Replace
            && let Some(existing) = self.stat(&backup)?
        {
            ensure!(
                !existing.dir,
                "远程历史版本位置存在同名目录，已停止覆盖：{}",
                backup.display()
            );
            let old = backup.with_file_name(random_name()?);
            self.rename(&backup, &old)?;
            if let Err(e) = self.publish_saved(rel, &backup, saved, || self.check_writer()) {
                self.restore_backup(&old, &backup, || self.check_writer())?;
                return Err(e);
            }
            return Ok((backup, Some(old)));
        }
        self.publish_saved(rel, &backup, saved, || self.check_writer())?;
        Ok((backup, None))
    }
    pub fn delete(
        &self,
        rel: &Path,
        stamp: &Stamp,
        rule: &Protection,
        at: crate::paths::Instant,
        portable: bool,
        p: &Progress,
    ) -> Result<bool> {
        self.check_writer()?;
        if stamp.dir {
            if !self.list(rel, p)?.is_empty() {
                return Ok(false);
            }
            self.remove_checked(rel, stamp, p)?;
        } else {
            self.check_rule(rule)?;
            if rule.deletion == Deletion::Versions {
                let (mut saved, retain) = self.prepare_archive(rel, stamp, rule, portable, p)?;
                let (path, old) = self.archive(rel, rule, at, &mut saved)?;
                if retain {
                    self.archived.lock_ok().push((path, saved));
                }
                if let Some(previous) = old {
                    self.check_writer()?;
                    p.cleanup(&previous, self.remove_file(&previous));
                }
            } else if rule.deletion == Deletion::Recycle {
                self.recycle(rel, rel, Some(stamp))?;
            } else {
                self.remove_checked(rel, stamp, p)?;
            }
        }
        Ok(true)
    }
    pub(in crate::engine) fn should_cleanup_stage(error: &anyhow::Error) -> bool {
        !error.is::<mtp::StageOccupied>() && !error.is::<sftp::UnownedStage>()
    }

    pub(in crate::engine) fn send_stream(
        &self,
        staging: &Path,
        file: &mut (dyn Read + Send),
        stamp: &Stamp,
        p: &Progress,
        counter: &AtomicU64,
    ) -> Result<Digest> {
        let temp = self.path(staging)?;
        let res = self.with(|ftp| {
            let (n, hash) = match ftp {
                Client::Sftp(c) => sftp::upload(c, &temp, file, stamp, p, counter)?,
                Client::Drive(c) => c.upload(&temp, file, stamp, p, counter)?,
                Client::Mtp(c) => c.upload(&temp, file, stamp, p, counter)?,
                Client::Ftp(ftp) => {
                    let mut out = ftp.put_with_stream(&temp)?;
                    let (n, hash) = pump(file, &mut out, stamp.size, p, counter)?;
                    ftp.finalize_put_stream(out)?;
                    let date = DateTime::<Utc>::from(stamp.modified).format("%Y%m%d%H%M%S");
                    ftp.custom_command(
                        format!("MFMT {date} {temp}"),
                        &[
                            Status::File,
                            Status::CommandOk,
                            Status::RequestedFileActionOk,
                        ],
                    )
                    .context("服务器无法保留修改时间，需要 MFMT 支持")?;
                    (n, hash)
                }
            };
            ensure!(
                n == stamp.size && stamp.hash.is_none_or(|h| h == hash),
                "远程上传时来源文件已改变"
            );
            Ok(hash)
        });
        if res.is_err()
            && let Some(parent) = staging.parent()
            && !parent.as_os_str().is_empty()
        {
            self.invalidate_verified_dir(parent);
        }
        res
    }
    pub(in crate::engine) fn verify_stage(
        &self,
        staging: &Path,
        stamp: &Stamp,
        hash: Digest,
        verify: bool,
        p: &Progress,
    ) -> Result<Stamp> {
        let mut saved = self.stat(staging)?.context("远程上传后找不到临时文件")?;
        let time_ok = self.address.protocol == Protocol::Mtp
            || timestamp::seconds(saved.modified) == timestamp::seconds(stamp.modified);
        ensure!(
            !saved.dir && saved.extra().link.is_none() && saved.size == stamp.size && time_ok,
            "远程暂存文件大小或修改时间不一致"
        );
        if verify {
            let _verify = p.verifying();
            ensure!(
                self.download(staging, &mut std::io::sink(), stamp.size, p)? == hash,
                "远程写后校验失败"
            );
            p.verified.fetch_add(stamp.size, Relaxed);
        }
        saved.hash = Some(hash);
        Ok(saved)
    }

    // SFTP servers may re-create a symlink even on a same-directory
    // rename. Save the actual timestamp for the next v11 history reader.
    pub(in crate::engine) fn published_link_time(
        &self,
        target: &Path,
        saved: &Stamp,
    ) -> Result<Option<SystemTime>> {
        if self.address.protocol != Protocol::Sftp || saved.extra().link.is_none() {
            return Ok(None);
        }
        let actual = self.stat(target)?.context("提交后 SFTP 链接已消失")?;
        ensure!(
            actual.extra().link == saved.extra().link,
            "提交后 SFTP 链接目标已改变"
        );
        self.check_writer()?;
        Ok(Some(actual.modified))
    }

    pub(in crate::engine) fn stage_link(
        &self,
        source: Option<&Remote>,
        from: &Path,
        staging: &Path,
        stamp: &Stamp,
    ) -> Result<Stamp> {
        let target = stamp.link_target().context("缺少快捷方式目标")?;
        let path = self.path(staging)?;
        ensure!(self.direct, "远程连接未启用保留链接");
        if self.address.protocol == Protocol::Drive {
            return self.stage_drive_shortcut(
                source.context("缺少 Drive 快捷方式来源")?,
                from,
                &path,
                stamp,
            );
        }
        if let Err(err) = self.with(|client| {
            let Client::Sftp(s) = client else {
                bail!("此协议无法创建符号链接")
            };
            sftp::create_link(s, &path, target, &self.sftp_symlink_first)
        }) {
            if let Some(parent) = staging.parent()
                && !parent.as_os_str().is_empty()
            {
                self.invalidate_verified_dir(parent);
            }
            return Err(err.context(sftp::UnownedStage));
        }
        let saved = self.stat(staging)?.context("远程链接未创建")?;
        ensure!(
            saved.extra().link == stamp.extra().link,
            "远程链接目标不一致"
        );
        Ok(saved)
    }
    pub(in crate::engine) fn restore_version(
        &self,
        source: &Path,
        stamp: &Stamp,
        rel: &Path,
        p: &Progress,
    ) -> Result<PathBuf> {
        self.check_writer()?;
        ensure!(self.archive_parents(source)?, "远程存档目录已改变");
        self.validate(source, Some(stamp), false, p)?;
        let mut target = rel.to_owned();
        if self.stat(rel)?.is_some() {
            let mut name = rel.file_stem().context("恢复文件名无效")?.to_owned();
            name.push(format!(
                " (恢复 {})",
                chrono::Local::now().format("%Y%m%d-%H%M%S-%f")
            ));
            if let Some(ext) = rel.extension() {
                name.push(".");
                name.push(ext);
            }
            target.set_file_name(name);
        }
        self.ensure_dir(target.parent().unwrap())?;
        let staging = rel.with_file_name(random_name()?);
        let result = (|| {
            if stamp.extra().link.is_some() {
                let saved = self.stage_link(Some(self), source, &staging, stamp)?;
                self.validate(source, Some(stamp), false, p)?;
                self.check_writer()?;
                p.check()?;
                self.publish_verified(&staging, &target, &saved, || self.check_writer())?;
                return Ok(PathBuf::from(self.address.uri()).join(target));
            }
            let mut saved = if self.address.protocol == Protocol::Drive {
                // Drive cannot stream Workspace documents. files.copy
                // validates the returned ID, MIME type, size and timestamp.
                self.stage_drive_copy(self, source, &staging, stamp, stamp.document.is_none(), p)?
            } else {
                let hash = self.read_stream_with_progress(source, p, |file| {
                    self.send_stream(&staging, file, stamp, p, &p.bytes)
                })?;
                self.verify_stage(&staging, stamp, hash, true, p)?
            };
            let mut expected = stamp.clone();
            expected.hash = saved.hash;
            self.validate(source, Some(&expected), true, p)?;
            self.check_writer()?;
            p.check()?;
            self.publish_saved(&staging, &target, &mut saved, || self.check_writer())?;
            Ok(PathBuf::from(self.address.uri()).join(target))
        })();
        if result.as_ref().is_err_and(Self::should_cleanup_stage) {
            let _ = self.remove_file(&staging);
        }
        result
    }
    fn stage_upload(
        &self,
        plan: &Plan,
        row: &Row,
        p: &Progress,
        src: &Path,
    ) -> Result<(PathBuf, Stamp)> {
        let t = row.action.target().unwrap();
        let state = &plan.pairs[row.pair];
        let stamp = row.sides[1 - t].as_ref().unwrap();
        let rel = row.path(t);
        self.ensure_dir(rel.parent().unwrap())?;
        let staging = rel.with_file_name(random_name()?);
        let result: Result<Stamp> = (|| {
            let saved = if stamp.extra().link.is_some() {
                self.stage_link(state.server(1 - t), row.path(1 - t), &staging, stamp)?
            } else if let Some(source) = state.server(1 - t)
                && self.can_copy_drive(source)
            {
                let saved = self.stage_drive_copy(
                    source,
                    row.path(1 - t),
                    &staging,
                    stamp,
                    plan.job.verify,
                    p,
                )?;
                p.bytes.fetch_add(saved.size, Relaxed);
                p.native_bytes.fetch_add(saved.size, Relaxed);
                saved
            } else {
                let send = |file: &mut (dyn Read + Send)| {
                    self.send_stream(&staging, file, stamp, p, &p.bytes)
                };
                let hash = if let Some(remote) = state.server(1 - t) {
                    remote.read_stream_with_progress(row.path(1 - t), p, send)?
                } else {
                    send(
                        &mut crate::safety::open_read_nofollow(src)
                            .context(transfer::SourceRead)?,
                    )?
                };
                self.verify_stage(&staging, stamp, hash, plan.job.verify, p)?
            };
            row.validate_side(state, 1 - t, p, false)?;
            row.validate_side(state, t, p, true)?;
            p.check()?;
            Ok(saved)
        })();
        if result.as_ref().is_err_and(Self::should_cleanup_stage) {
            let _ = self.remove_file(&staging);
        }
        Ok((staging, result?))
    }
    pub(in crate::engine) fn upload(
        &self,
        plan: &Plan,
        row: &Row,
        archives: &versions::Archives,
        p: &Progress,
    ) -> Result<Option<Stamp>> {
        let t = row.action.target().unwrap();
        let rel = row.path(t);
        let rule = plan.job.protection_for(row.pair);
        // Only replay staging. A lost response to RNTO or DELE cannot tell us
        // whether the server already committed the change.
        let staged = plan.file_step(row, p, |retrying| {
            let mut first = !retrying;
            retry::run(&plan.job, p, || {
                plan.validate(row, p, !first)?;
                first = false;
                plan.stage_source(row, p, |src| self.stage_upload(plan, row, p, src))
            })
        })?;
        let Some((staging, mut saved)) = staged else {
            return Ok(None);
        };
        let result = (|| {
            p.check()?;
            self.check_writer()?;
            let mut receipt = None;
            let external = archives.external(row);
            let old = if let Some(stamp) = &row.sides[t] {
                if rule.deletion == Deletion::Versions && !external {
                    let (mut saved, retain) = self.prepare_archive(
                        rel,
                        stamp,
                        rule,
                        plan.job.portable_history && plan.pairs[row.pair].tracked,
                        p,
                    )?;
                    let previous = self.archive(rel, rule, plan.at, &mut saved)?;
                    receipt = retain.then_some(saved);
                    Some(previous)
                } else {
                    self.check_rule(rule)?;
                    if external {
                        archives.backup(plan, row, p)?;
                        self.check_writer()?;
                    }
                    let backup = rel.with_file_name(random_name()?);
                    self.publish_saved(rel, &backup, &mut stamp.clone(), || self.check_writer())?;
                    Some((backup, None))
                }
            } else {
                None
            };
            let target = rel.with_file_name(row.path(1 - t).file_name().unwrap());
            if let Err(err) =
                self.publish_saved(&staging, &target, &mut saved, || self.check_writer())
            {
                if let Some((old, previous)) = old {
                    if target != rel {
                        self.confirm_absent(&target, &Progress::default())
                            .with_context(|| {
                                format!(
                                    "远程回滚失败，新文件可能已提交，原件保存在 {}",
                                    old.display()
                                )
                            })?;
                    }
                    self.restore_backup(&old, rel, || self.check_writer())
                        .with_context(|| format!("远程回滚失败，原件保存在 {}", old.display()))?;
                    if let Some(previous) = previous {
                        self.restore_backup(&previous, &old, || self.check_writer())
                            .with_context(|| {
                                format!("远程历史版本保存在 {}", previous.display())
                            })?;
                    }
                }
                if external {
                    let _ = archives.rollback_backup(plan, row, p);
                }
                return Err(err);
            }
            if let Some(time) = self.published_link_time(&target, &saved)? {
                saved.modified = time;
            }
            if let (Some((path, _)), Some(entry)) = (&old, receipt) {
                self.archived.lock_ok().push((path.clone(), entry));
            }
            if let Some((old, _)) = &old
                && rule.deletion == Deletion::Recycle
            {
                self.check_writer()?;
                p.cleanup(old, self.recycle(old, rel, None));
            }
            if let Some((old, previous)) = old
                && let Some(cleanup) = previous
                    .or_else(|| (external || rule.deletion == Deletion::Permanent).then_some(old))
            {
                self.check_writer()?;
                p.cleanup(&cleanup, self.remove_file(&cleanup));
            }
            Ok(Some(saved))
        })();
        if result.as_ref().is_err_and(Self::should_cleanup_stage) {
            let _ = self.remove_file(&staging);
        }
        result
    }
}

impl Snapshot {
    pub(crate) fn editable(&self) -> bool {
        !self.server.address.shortcuts && !self.stamp.dir && self.stamp.document.is_none()
    }
    pub(crate) fn write_back(&self, local: &Path, p: &Progress) -> Result<bool> {
        ensure!(self.editable(), "此远程连接为只读");
        let parent = local.parent().context("编辑目录无效")?;
        ensure!(
            parent.canonicalize()? == parent
                && self.copy_root.as_deref() == Some(&same_file::Handle::from_path(parent)?),
            "编辑副本目录已被替换"
        );
        let expected = self.stamp.hash.context("没有远程原件摘要")?;
        let meta = apply::metadata(local)?.context("编辑副本已删除，远程文件保持不变")?;
        ensure!(meta.is_file(), "编辑副本不是普通文件");
        #[cfg(unix)]
        ensure!(
            std::os::unix::fs::MetadataExt::nlink(&meta) == 1,
            "编辑副本不能是硬链接"
        );
        #[cfg(windows)]
        ensure!(file_id::single(local)?, "编辑副本不能是硬链接或重解析点");
        let mut stamp = Stamp::read(&meta)?;
        let hash = fingerprint(local, p, 256 * 1024)?;
        if expected == hash {
            return Ok(false);
        }
        stamp.hash = Some(hash);
        let server = Arc::new(Remote::new(self.server.address.clone()));
        if let Some(location) = self.server.drive_location.get() {
            server.drive_location.get_or_init(|| location.clone());
        }
        server.wait_root(p)?;
        let lease = Lease::hold(server.clone(), p)?;
        let rel = &self.rel;
        server.validate(rel, Some(&self.stamp), true, p)?;
        let stage = rel.with_file_name(random_name()?);
        let result = (|| {
            let mut file = read_nofollow(local)?;
            server.send_stream(&stage, &mut file, &stamp, p, &p.bytes)?;
            let saved = server.verify_stage(&stage, &stamp, hash, true, p)?;
            apply::validate(
                local.parent().unwrap(),
                Path::new(local.file_name().unwrap()),
                Some(&stamp),
                p,
                true,
                256 * 1024,
            )?;
            server.validate(rel, Some(&self.stamp), true, p)?;
            lease.verify()?;
            p.check()?;
            let rule = Protection {
                deletion: Deletion::Versions,
                style: Style::Folder,
                ..Default::default()
            };
            let (old, _) =
                server.archive(rel, &rule, chrono::Local::now(), &mut self.stamp.clone())?;
            if let Err(error) = server.publish_verified(&stage, rel, &saved, || lease.verify()) {
                server
                    .restore_backup(&old, rel, || lease.verify())
                    .with_context(|| format!("远程回滚失败，原件保存在 {}", old.display()))?;
                return Err(error);
            }
            Ok(true)
        })();
        if result.as_ref().is_err_and(Remote::should_cleanup_stage) {
            let _ = server.remove_file(&stage);
        }
        result
    }
}
