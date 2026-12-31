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

// Concurrent FTP publications in one directory must each check MLST and
// also rule out a visible but inaccessible target. Join a group *before*
// starting MLST. Detach it before issuing MLSD so a subsequent operation
// can never authorize a rename using an earlier directory listing.
type Listing = std::sync::OnceLock<Result<HashSet<String>, String>>;
#[derive(Default)]
pub(super) struct FtpListings(Mutex<HashMap<PathBuf, Arc<Listing>>>);

struct FtpCheck<'a> {
    listings: &'a FtpListings,
    parent: &'a Path,
    batch: Arc<Listing>,
}

impl FtpListings {
    fn register<'a>(&'a self, parent: &'a Path) -> FtpCheck<'a> {
        let batch = self
            .0
            .lock_ok()
            .entry(parent.to_owned())
            .or_default()
            .clone();
        FtpCheck {
            listings: self,
            parent,
            batch,
        }
    }
}

impl FtpCheck<'_> {
    fn detach(&self) {
        let mut groups = self.listings.0.lock_ok();
        if groups
            .get(self.parent)
            .is_some_and(|g| Arc::ptr_eq(g, &self.batch))
        {
            groups.remove(self.parent);
        }
    }

    fn absent(
        &self,
        path: &Path,
        list: impl FnOnce() -> Result<Vec<(String, Option<Stamp>)>>,
    ) -> Result<()> {
        let key = names::key(Path::new(path.file_name().context("远程文件名无效")?));
        let entries = self.batch.get_or_init(|| {
            self.detach();
            list()
                .map(|entries| {
                    entries
                        .into_iter()
                        .map(|(name, _)| names::key(Path::new(&name)))
                        .collect()
                })
                .map_err(|e| format!("{e:#}"))
        });
        let entries = entries.as_ref().map_err(|e| anyhow::anyhow!("{e}"))?;
        ensure!(
            !entries.contains(&key),
            "无法确认远程文件是否仍存在：{}",
            path.display()
        );
        Ok(())
    }
}

impl Drop for FtpCheck<'_> {
    fn drop(&mut self) {
        // A positive stat or an interrupted connection may skip MLSD.
        if self.batch.get().is_none() {
            self.detach();
        }
    }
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
        if let Some(peer) = &self.peer {
            return peer.stat(rel);
        }
        let path = self.path(rel)?;
        self.with_retry(|ftp| {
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
        // Components sort together. Most invalidations name a file and
        // should not walk the entire tree of verified ancestor directories.
        while let Some(first) = dirs
            .range::<Path, _>((std::ops::Bound::Included(rel), std::ops::Bound::Unbounded))
            .next()
            && first.starts_with(rel)
        {
            let path = first.clone();
            dirs.remove(&path);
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

    fn checked_digest(
        &self,
        rel: &Path,
        expected: &Stamp,
        stage: bool,
        p: &Progress,
    ) -> Result<(Stamp, Digest)> {
        let path = self.path(rel)?;
        self.with_retry(|client| match client {
            Client::Drive(drive) => drive.digest_checked(&path, expected, stage, p),
            Client::Sftp(channel) => {
                let stamp = sftp::stat(channel, &path, false)?.context("SFTP 文件已不存在")?;
                ensure!(
                    !stamp.dir
                        && stamp.size == expected.size
                        && if stage {
                            timestamp::seconds(stamp.modified)
                                == timestamp::seconds(expected.modified)
                        } else {
                            self.matches_metadata(Some(&stamp), Some(expected))
                        },
                    "SFTP 文件大小或修改时间已改变，请重新比较"
                );
                let mut file = channel.open_read(Path::new(&path))?;
                let (size, digest) =
                    sftp::pump_stream(&mut file, &mut std::io::sink(), stamp.size, p, &p.read)?;
                ensure!(size == stamp.size, "远程文件大小与预览不一致，请重新比较");
                Ok((stamp, digest))
            }
            _ => unreachable!(),
        })
    }

    pub fn validate(
        &self,
        rel: &Path,
        expected: Option<&Stamp>,
        hash: bool,
        p: &Progress,
    ) -> Result<()> {
        p.check()?;
        if hash
            && matches!(self.address.protocol, Protocol::Drive | Protocol::Sftp)
            && let Some(stamp) = expected
            && stamp.link_target().is_none()
            && let Some(digest) = stamp.hash
        {
            ensure!(self.sftp_parents(rel)?, "SFTP 父目录已消失");
            let (_, actual) = self.checked_digest(rel, stamp, false, p)?;
            ensure!(actual == digest, "远程文件内容已改变");
            return Ok(());
        }
        let actual = if self.sftp_parents(rel)? {
            self.stat_fresh(rel)?
        } else {
            None
        };
        ensure!(
            self.matches_metadata(actual.as_ref(), expected),
            "远程文件已改变，请重新比较：{}",
            rel.display()
        );
        if hash {
            self.validate_contents(rel, expected, p)?;
        }
        Ok(())
    }

    fn matches_metadata(&self, actual: Option<&Stamp>, expected: Option<&Stamp>) -> bool {
        match (actual, expected) {
            (Some(a), Some(b)) if self.address.protocol == Protocol::Drive => a.matches_drive(b),
            (Some(a), Some(b)) => {
                (self.peer.is_none() || b.file_id.is_none() || a.file_id == b.file_id)
                    && a.same(b)
                    && a.extra().drive_revision == b.extra().drive_revision
            }
            (None, None) => true,
            _ => false,
        }
    }

    // Use a new listing for sibling checks in the first read-only pass.
    // Keep only matching row indices. Misses, listing errors and retries use
    // the individual path check. A missing FTP name always needs MLST too.
    pub(in crate::engine) fn preflight_files(
        &self,
        rows: &[&Row],
        side: usize,
        p: &Progress,
    ) -> Result<Vec<usize>> {
        let ftp = self.address.protocol == Protocol::Ftp;
        let sftp = self.address.protocol == Protocol::Sftp;
        if !ftp && !sftp && (self.address.protocol != Protocol::Drive || self.address.shortcuts) {
            return Ok(Vec::new());
        }
        let mut groups = HashMap::<&Path, Vec<usize>>::new();
        for (idx, row) in rows.iter().enumerate() {
            if !row.is_dir()
                && !row.follows_links()
                && !row.moves_only()
                && (!ftp && !sftp
                    || row.sides[side]
                        .as_ref()
                        .is_some_and(|stamp| stamp.extra().link.is_none()))
                && let Some(parent) = row.path(side).parent()
            {
                groups.entry(parent).or_default().push(idx);
            }
        }
        groups
            .into_par_iter()
            .filter(|(_, ids)| ids.len() >= if ftp { 8 } else { 4 })
            .map(|(parent, ids)| -> Result<Vec<usize>> {
                p.check()?;
                let listed = if ftp {
                    self.list(parent, p)
                } else if sftp {
                    // Check every ancestor without following links before
                    // using the attributes returned by SSH_FXP_READDIR.
                    if !self.sftp_parents(rows[ids[0]].path(side)).unwrap_or(false) {
                        return Ok(Vec::new());
                    }
                    self.list_for_scan(parent, p)
                } else {
                    let path = self.path(parent)?;
                    self.with_retry(|client| {
                        let Client::Drive(drive) = client else {
                            unreachable!()
                        };
                        drive.preflight_children(&path, p)
                    })
                };
                let Ok(entries) = listed else {
                    p.check()?;
                    return Ok(Vec::new());
                };
                let mut by_name = HashMap::with_capacity(entries.len());
                for (name, stamp) in entries {
                    if by_name.insert(name, stamp).is_some() {
                        return Ok(Vec::new());
                    }
                }
                Ok(ids
                    .into_iter()
                    .filter(|&i| {
                        let row = rows[i];
                        let Some(name) = row.path(side).file_name().and_then(|s| s.to_str()) else {
                            return false;
                        };
                        match by_name.get(name) {
                            Some(Some(stamp)) => {
                                self.matches_metadata(Some(stamp), row.sides[side].as_ref())
                            }
                            None => !ftp && !sftp && row.sides[side].is_none(),
                            Some(None) => false,
                        }
                    })
                    .collect())
            })
            .try_reduce(Vec::new, |mut a, mut b| {
                a.append(&mut b);
                Ok(a)
            })
    }

    pub(super) fn download_digest(&self, rel: &Path, limit: u64, p: &Progress) -> Result<Digest> {
        match self.download(rel, &mut std::io::sink(), limit, p) {
            Err(err) if retry::is_drive_auth_refreshed(&err) => {
                p.check()?;
                self.download(rel, &mut std::io::sink(), limit, p)
            }
            other => other,
        }
    }

    pub(in crate::engine) fn validate_contents(
        &self,
        rel: &Path,
        expected: Option<&Stamp>,
        p: &Progress,
    ) -> Result<()> {
        p.check()?;
        if let Some(stamp) = expected
            && let Some(digest) = stamp.hash
        {
            let actual = match stamp.link_target() {
                Some(id) => transfer::digest(id.as_bytes()),
                None => match &self.peer {
                    Some(peer) => peer.hash_file(rel, stamp, p)?,
                    None => self.download_digest(rel, stamp.size, p)?,
                },
            };
            ensure!(actual == digest, "远程文件内容已改变");
        }
        Ok(())
    }

    pub fn ensure_dir(&self, rel: &Path) -> Result<()> {
        if let Some(peer) = &self.peer {
            if rel.as_os_str().is_empty() || self.verified_dirs.read_ok().contains(rel) {
                return Ok(());
            }
            peer.mkdir(rel)?;
            self.verified_dirs.write_ok().insert(rel.to_owned());
            return Ok(());
        }
        if rel.as_os_str().is_empty() || self.verified_dirs.read_ok().contains(rel) {
            return Ok(());
        }
        let mut dir = PathBuf::new();
        for part in rel.components() {
            dir.push(part);
            if self.verified_dirs.read_ok().contains(&dir) {
                continue;
            }
            // Only siblings that need the same missing component wait.
            // A failed mkdir is never cached and has no effect on other paths.
            let gate = self
                .creating
                .lock_ok()
                .entry(dir.clone())
                .or_default()
                .clone();
            let _guard = gate.lock_ok();
            let result = self.ensure_component(&dir);
            let mut pending = self.creating.lock_ok();
            drop(_guard);
            if Arc::strong_count(&gate) == 2 {
                pending.remove(&dir);
            }
            drop(gate);
            drop(pending);
            result?;
        }
        Ok(())
    }

    fn ensure_component(&self, dir: &Path) -> Result<()> {
        if self.verified_dirs.read_ok().contains(dir) {
            return Ok(());
        }
        if let Some(meta) = self.stat(dir)? {
            ensure!(meta.dir, "远程父路径不是目录");
        } else {
            let path = self.path(dir)?;
            if let Err(e) = self.with_retry(|ftp| ftp.mkdir(&path))
                && !self.stat(dir)?.is_some_and(|v| v.dir)
            {
                if let Some(parent) = dir.parent()
                    && !parent.as_os_str().is_empty()
                {
                    self.invalidate_verified_dir(parent);
                }
                return Err(e);
            }
        }
        self.verified_dirs.write_ok().insert(dir.to_owned());
        Ok(())
    }
}

#[derive(Debug)]
struct RenameSent(anyhow::Error);

impl std::fmt::Display for RenameSent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("远程改名请求已发送")
    }
}
impl std::error::Error for RenameSent {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.0.as_ref())
    }
}

fn is_ambiguous_rename_error(error: &anyhow::Error) -> bool {
    if !error.chain().any(|cause| cause.is::<RenameSent>()) {
        return false;
    }
    if retry::is_drive_auth_refreshed(error) {
        return false;
    }
    retry::drive_io_failure(error)
        || error.chain().any(|cause| {
            matches!(
                cause.downcast_ref::<suppaftp::FtpError>(),
                Some(suppaftp::FtpError::ConnectionError(_) | suppaftp::FtpError::BadResponse)
            ) || cause
                .downcast_ref::<ssh2::Error>()
                .is_some_and(retry::sftp_interrupted)
                || cause.downcast_ref::<std::io::Error>().is_some()
        })
}

impl Remote {
    pub fn rename(&self, from: &Path, to: &Path) -> Result<()> {
        self.rename_checked(from, to, None, &Progress::default())
    }
    fn rename_checked(
        &self,
        from: &Path,
        to: &Path,
        saved: Option<&Stamp>,
        p: &Progress,
    ) -> Result<()> {
        if let Some(peer) = &self.peer {
            let res = peer.rename_one(from, to, saved);
            self.invalidate_verified_dir(from);
            self.invalidate_verified_dir(to);
            return res;
        }
        ensure!(
            self.sftp_parents(from)? && (from.parent() == to.parent() || self.sftp_parents(to)?),
            "SFTP 移动路径的父目录已消失"
        );
        let src = self.path(from)?;
        let dst = self.path(to)?;
        let spelling =
            from != to && from.parent() == to.parent() && names::key(from) == names::key(to);
        let listing = if self.address.protocol == Protocol::Ftp && !spelling {
            Some(
                self.ftp_listings
                    .register(to.parent().context("远程父目录无效")?),
            )
        } else {
            None
        };
        if let Some(existing) = self.stat_fresh(to)? {
            // On case-insensitive servers both lookups may resolve to
            // the same entry. Never replace a second directory entry.
            ensure!(
                spelling
                    && self.address.protocol != Protocol::Drive
                    && self.stat_fresh(from)?.as_ref() == Some(&existing),
                "远程目标已存在：{dst}"
            );
            self.check_exact_spelling(from, p)?;
        } else if self.address.protocol == Protocol::Ftp {
            // MLST 550 can mean permission denied. RNTO may still replace
            // the visible target. For case-only moves expect just the source.
            if spelling {
                self.check_exact_spelling(from, p)?;
            } else if let Some(check) = listing {
                check.absent(to, || self.list(check.parent, p))?;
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
        let rename_res = self.with_retry(|client| match client {
            Client::Drive(d) => d.rename_bound(&src, &dst, saved).map(|_| ()),
            Client::Sftp(c) if spelling => {
                // SFTP v3 SSH_FXP_RENAME forbids overwriting an existing target, so
                // case-only renames (foo -> Foo) on case-insensitive servers (macOS,
                // Windows Win32-OpenSSH, SMB) fail with FX_FAILURE / FX_FILE_ALREADY_EXISTS.
                // Fall back to a 2-step temp-hop in the same directory when that happens.
                match c.rename(
                    Path::new(&src),
                    Path::new(&dst),
                    Some(ssh2::RenameFlags::empty()),
                ) {
                    Ok(()) => Ok(()),
                    Err(e) if matches!(e.code(), ssh2::ErrorCode::SFTP(4 | 11)) => {
                        let tmp_rel = from.with_file_name(random_name()?);
                        let tmp = self.path(&tmp_rel)?;
                        c.rename(
                            Path::new(&src),
                            Path::new(&tmp),
                            Some(ssh2::RenameFlags::empty()),
                        )?;
                        if let Err(err2) = c.rename(
                            Path::new(&tmp),
                            Path::new(&dst),
                            Some(ssh2::RenameFlags::empty()),
                        ) {
                            let _ = c.rename(
                                Path::new(&tmp),
                                Path::new(&src),
                                Some(ssh2::RenameFlags::empty()),
                            );
                            return Err(err2.into());
                        }
                        Ok(())
                    }
                    Err(e) => Err(e.into()),
                }
            }
            _ => client.rename(&src, &dst),
        });
        if let Err(err) = rename_res
            .map_err(|e| anyhow::Error::new(RenameSent(e)))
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
            self.check_exact_spelling(to, p)?;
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
    // issue the operation twice. Only reconcile ambiguous transport errors
    // (never pre-flight rejections); reconnect and require a disappeared stage,
    // matching destination content, Drive stage re-registration, and continued lock ownership.
    pub(in crate::engine) fn publish_verified(
        &self,
        from: &Path,
        to: &Path,
        saved: &Stamp,
        verify_lock: impl Fn() -> Result<()>,
    ) -> Result<()> {
        self.publish_verified_with_progress(from, to, saved, verify_lock, &Progress::default())
    }

    pub(in crate::engine) fn publish_verified_with_progress(
        &self,
        from: &Path,
        to: &Path,
        saved: &Stamp,
        verify_lock: impl Fn() -> Result<()>,
        p: &Progress,
    ) -> Result<()> {
        verify_lock()?;
        let Err(error) = self.rename_checked(from, to, Some(saved), p) else {
            return Ok(());
        };
        if !is_ambiguous_rename_error(&error) {
            return Err(error);
        }
        let verify = || -> Result<()> {
            p.check()?;
            if saved.dir {
                bail!("目录改名后连接中断，无法可靠确认远程目录身份");
            }
            verify_lock()?;
            self.confirm_renamed(from, to, p)?;
            let check_hash = saved.hash.is_some() || saved.extra().link.is_some();
            self.validate(to, Some(saved), check_hash, p)?;
            self.validate(to, Some(saved), false, p)?;
            self.confirm_renamed(from, to, p)?;
            verify_lock()?;
            if self.address.protocol == Protocol::Drive {
                let dst = self.path(to)?;
                self.with_retry(|client| {
                    let Client::Drive(d) = client else {
                        return Ok(());
                    };
                    d.record_recovered_stage(&dst)
                })?;
            }
            Ok(())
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
        if let Some(peer) = &self.peer {
            return peer.remove_one(rel, None, Deletion::Permanent, "", Style::Folder, "");
        }
        ensure!(self.sftp_parents(rel)?, "SFTP 删除路径的父目录已消失");
        let path = self.path(rel)?;
        let res = self.with_retry(|ftp| ftp.rm(&path));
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
        if let Some(peer) = &self.peer {
            let res = peer.remove_one(
                rel,
                Some(expected),
                Deletion::Permanent,
                "",
                Style::Folder,
                "",
            );
            if expected.dir {
                self.invalidate_verified_dir(rel);
            }
            return res;
        }
        let dir = expected.dir;
        ensure!(self.sftp_parents(rel)?, "SFTP 删除路径的父目录已消失");
        let path = self.path(rel)?;
        let result = self.with_retry(|client| {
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
            || self.peer.as_ref().is_some_and(|peer| peer.can_recycle())
    }
    fn recycle(&self, rel: &Path, original: &Path, expected: Option<&Stamp>) -> Result<()> {
        if let Some(peer) = &self.peer {
            return peer.remove_one(rel, expected, Deletion::Recycle, "", Style::Folder, "");
        }
        let path = self.path(rel)?;
        let name = original
            .file_name()
            .and_then(|v| v.to_str())
            .context("回收文件名称无效")?;
        self.with_retry(|client| {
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
                None => match &self.peer {
                    Some(peer) => peer.hash_file(rel, stamp, p)?,
                    None => self.download_digest(rel, stamp.size, p)?,
                },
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
        p: &Progress,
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
            self.publish_verified_with_progress(
                &backup,
                &old,
                &existing,
                || self.check_writer(),
                p,
            )?;
            if let Err(e) =
                self.publish_saved_with_progress(rel, &backup, saved, || self.check_writer(), p)
            {
                self.restore_backup(&old, &backup, || self.check_writer())
                    .with_context(|| {
                        format!(
                            "远程历史版本提交失败（{e:#}），回滚失败，原版本保存在 {}",
                            old.display()
                        )
                    })?;
                return Err(e);
            }
            return Ok((backup, Some(old)));
        }
        self.publish_saved_with_progress(rel, &backup, saved, || self.check_writer(), p)?;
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
                let (path, old) = self.archive(rel, rule, at, &mut saved, p)?;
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
        if let Some(peer) = &self.peer {
            return peer.upload_stream_single(staging, file, stamp, p, counter);
        }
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
        if verify && matches!(self.address.protocol, Protocol::Drive | Protocol::Sftp) {
            let _verify = p.verifying();
            let (mut saved, stored) = self.checked_digest(staging, stamp, true, p)?;
            ensure!(stored == hash, "远程写后校验失败");
            p.verified.fetch_add(stamp.size, Relaxed);
            saved.hash = Some(hash);
            return Ok(saved);
        }
        let mut saved = self.stat(staging)?.context("远程上传后找不到临时文件")?;
        let time_ok = if self.address.protocol == Protocol::Mtp {
            true
        } else if let Some(peer) = &self.peer {
            let probe = peer.probe()?;
            if probe.os.is_mobile() || !probe.capabilities.supports_set_mtime {
                true
            } else if probe.mtime_granularity_ns >= 1_000_000_000 {
                timestamp::seconds(saved.modified).abs_diff(timestamp::seconds(stamp.modified)) <= 2
            } else {
                timestamp::seconds(saved.modified) == timestamp::seconds(stamp.modified)
            }
        } else {
            timestamp::seconds(saved.modified) == timestamp::seconds(stamp.modified)
        };
        ensure!(
            !saved.dir && saved.extra().link.is_none() && saved.size == stamp.size && time_ok,
            "远程暂存文件大小或修改时间不一致"
        );
        if verify {
            let _verify = p.verifying();
            let stored = match &self.peer {
                Some(peer) => peer.hash_file(staging, &saved, p)?,
                None => self.download_digest(staging, stamp.size, p)?,
            };
            ensure!(stored == hash, "远程写后校验失败");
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
        let occupied = match self.stat(rel) {
            Ok(Some(_)) => true,
            Ok(None) => {
                // On FTP (or case-insensitive servers), a case-colliding sibling
                // would reject publication after wasting a full upload. Check upfront.
                if let Some(parent) = rel.parent()
                    && let Some(leaf) = rel.file_name()
                    && let Ok(entries) = self.list_for_scan(parent, p)
                {
                    let key = names::key(Path::new(leaf));
                    entries
                        .iter()
                        .any(|(name, _)| names::key(Path::new(name)) == key)
                } else {
                    false
                }
            }
            Err(_) => {
                // `stat()` errors when `rel` is occupied by a non-regular entry
                // (e.g. symlink or Google Doc with documents disabled). Confirm via
                // parent listing; if occupied, restore under a conflict-free name.
                if let Some(parent) = rel.parent()
                    && let Some(leaf) = rel.file_name()
                    && let Ok(entries) = self.list_for_scan(parent, p)
                {
                    let key = names::key(Path::new(leaf));
                    entries
                        .iter()
                        .any(|(name, _)| names::key(Path::new(name)) == key)
                } else {
                    false
                }
            }
        };
        if occupied {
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
        let attempt = || -> Result<PathBuf> {
            let staging = rel.with_file_name(random_name()?);
            let result = (|| {
                if stamp.extra().link.is_some() {
                    let saved = self.stage_link(Some(self), source, &staging, stamp)?;
                    self.validate(source, Some(stamp), false, p)?;
                    self.check_writer()?;
                    p.check()?;
                    self.publish_verified_with_progress(
                        &staging,
                        &target,
                        &saved,
                        || self.check_writer(),
                        p,
                    )?;
                    return Ok(PathBuf::from(self.address.uri()).join(&target));
                }
                let mut saved = if self.address.protocol == Protocol::Drive {
                    // Drive cannot stream Workspace documents. files.copy
                    // validates the returned ID, MIME type, size and timestamp.
                    self.stage_drive_copy(
                        self,
                        source,
                        &staging,
                        stamp,
                        stamp.document.is_none(),
                        p,
                    )?
                } else {
                    let hash = self.read_for_transfer(self, source, stamp.size, p, |file| {
                        self.send_stream(&staging, file, stamp, p, &p.bytes)
                    })?;
                    self.verify_stage(&staging, stamp, hash, true, p)?
                };
                let mut expected = stamp.clone();
                expected.hash = saved.hash;
                self.validate(source, Some(&expected), true, p)?;
                self.check_writer()?;
                p.check()?;
                self.publish_saved_with_progress(
                    &staging,
                    &target,
                    &mut saved,
                    || self.check_writer(),
                    p,
                )?;
                Ok(PathBuf::from(self.address.uri()).join(&target))
            })();
            if result.as_ref().is_err_and(Self::should_cleanup_stage) {
                let _ = self.remove_file(&staging);
            }
            result
        };
        match attempt() {
            Err(err) if retry::is_drive_auth_refreshed(&err) => {
                p.check()?;
                attempt()
            }
            other => other,
        }
    }
    fn stage_upload(
        &self,
        plan: &Plan,
        row: &Row,
        p: &Progress,
        src: &Path,
    ) -> Result<(PathBuf, Stamp)> {
        if let Err(error) = self.check_writer() {
            p.lock_lost.store(true, Relaxed);
            return Err(error);
        }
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
                    if let (Some(src_peer), Some(dst_peer)) = (&remote.peer, &self.peer) {
                        // Peer <-> Peer: stage once in local temp instead of double-staging!
                        let mut tmp = tempfile::NamedTempFile::new()?;
                        let hash = src_peer.download_checked(
                            row.path(1 - t),
                            tmp.as_file_mut(),
                            stamp,
                            4,
                            p,
                        )?;
                        tmp.flush()?;
                        let uploaded =
                            dst_peer.upload_path(&staging, tmp.path(), stamp, true, p)?;
                        ensure!(uploaded == hash, "联机中转校验摘要不一致");
                        hash
                    } else {
                        remote.read_for_transfer(self, row.path(1 - t), stamp.size, p, send)?
                    }
                } else if let Some(peer) = &self.peer
                    && !plan.job.copy_locked
                {
                    // Keep the real source mode and avoid duplicating a large
                    // local file on disk for interactive and versioned uploads.
                    peer.upload_path(&staging, src, stamp, false, p)?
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
        let rule = plan.target_protection(row.pair, t);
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
            let mut external_backed_up = false;
            let mut recycle_park_dir: Option<PathBuf> = None;
            let old = if let Some(stamp) = &row.sides[t] {
                if rule.deletion == Deletion::Versions && !external {
                    let (mut saved, retain) = self.prepare_archive(
                        rel,
                        stamp,
                        rule,
                        plan.job.portable_history && plan.pairs[row.pair].tracked,
                        p,
                    )?;
                    let previous = self.archive(rel, rule, plan.at, &mut saved, p)?;
                    receipt = retain.then_some(saved);
                    Some(previous)
                } else {
                    self.check_rule(rule)?;
                    if external {
                        archives.backup(plan, row, p)?;
                        external_backed_up = true;
                    }
                    let park_res = (|| -> Result<(PathBuf, Option<PathBuf>)> {
                        if external {
                            self.check_writer()?;
                        }
                        if let Some(peer) = &self.peer
                            && rule.deletion == Deletion::Recycle
                        {
                            // Park under a temporary directory so recycling keeps the
                            // original filename in the remote OS recycle bin.
                            let park_dir = rel.with_file_name(random_name()?);
                            let name = rel.file_name().context("远程文件缺少文件名")?;
                            peer.mkdir_exclusive(&park_dir)?;
                            let backup = park_dir.join(name);
                            if let Err(err) = self.publish_saved_with_progress(
                                rel,
                                &backup,
                                &mut stamp.clone(),
                                || self.check_writer(),
                                p,
                            ) {
                                let _ = peer.remove_empty_dir(&park_dir);
                                return Err(err);
                            }
                            return Ok((backup, Some(park_dir)));
                        }
                        let backup = rel.with_file_name(random_name()?);
                        self.publish_saved_with_progress(
                            rel,
                            &backup,
                            &mut stamp.clone(),
                            || self.check_writer(),
                            p,
                        )?;
                        Ok((backup, None))
                    })();
                    let (backup, park_dir) = match park_res {
                        Ok(res) => res,
                        Err(err) => {
                            if external_backed_up {
                                let _ = archives.rollback_backup(plan, row, p);
                            }
                            return Err(err);
                        }
                    };
                    recycle_park_dir = park_dir;
                    Some((backup, None))
                }
            } else {
                None
            };
            let target = rel.with_file_name(row.path(1 - t).file_name().unwrap());
            if let Err(err) = self.publish_saved_with_progress(
                &staging,
                &target,
                &mut saved,
                || self.check_writer(),
                p,
            ) {
                if let Some((old, previous)) = old {
                    if target != rel {
                        self.confirm_absent(&target, p).with_context(|| {
                            format!(
                                "远程回滚失败，新文件可能已提交，原件保存在 {}",
                                old.display()
                            )
                        })?;
                    }
                    self.restore_backup(&old, rel, || self.check_writer())
                        .with_context(|| format!("远程回滚失败，原件保存在 {}", old.display()))?;
                    if let (Some(peer), Some(dir)) = (&self.peer, &recycle_park_dir) {
                        let _ = peer.remove_empty_dir(dir);
                    }
                    if let Some(previous) = previous {
                        self.restore_backup(&previous, &old, || self.check_writer())
                            .with_context(|| {
                                format!("远程历史版本保存在 {}", previous.display())
                            })?;
                    }
                }
                if external_backed_up {
                    let _ = archives.rollback_backup(plan, row, p);
                }
                return Err(err);
            }
            // The new file is already committed at `target`: always record the
            // archive receipt and attempt post-commit cleanup even if a follow-up
            // check fails, so sync history and retention stay consistent.
            if let (Some((path, _)), Some(entry)) = (&old, receipt) {
                self.archived.lock_ok().push((path.clone(), entry));
            }
            match self.published_link_time(&target, &saved) {
                Ok(Some(time)) => saved.modified = time,
                Ok(None) => (),
                Err(err) => p.cleanup(&target, Err(err)),
            }
            if let Some((old, _)) = &old
                && rule.deletion == Deletion::Recycle
            {
                let res = self.check_writer().and_then(|()| {
                    self.recycle(old, rel, None)?;
                    if let (Some(peer), Some(dir)) = (&self.peer, &recycle_park_dir) {
                        let _ = peer.remove_empty_dir(dir);
                    }
                    Ok(())
                });
                p.cleanup(old, res);
            }
            if let Some((old, previous)) = old
                && let Some(cleanup) = previous
                    .or_else(|| (external || rule.deletion == Deletion::Permanent).then_some(old))
            {
                p.cleanup(
                    &cleanup,
                    self.check_writer()
                        .and_then(|()| self.remove_file(&cleanup)),
                );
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
        if self.server.address.shortcuts
            || self.stamp.dir
            || self.stamp.document.is_some()
            || self.stamp.extra().link.is_some()
        {
            return false;
        }
        if let Some(peer) = &self.server.peer {
            let Ok(session) = peer.session() else {
                return false;
            };
            if session.read_only.load(Relaxed) {
                return false;
            }
        }
        true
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
        let stage_once = || -> Result<(PathBuf, Stamp)> {
            let stage = rel.with_file_name(random_name()?);
            let staged = (|| -> Result<Stamp> {
                let mut file = read_nofollow(local)?;
                server.send_stream(&stage, &mut file, &stamp, p, &p.bytes)?;
                server.verify_stage(&stage, &stamp, hash, true, p)
            })();
            match staged {
                Ok(saved) => Ok((stage, saved)),
                Err(err) => {
                    if Remote::should_cleanup_stage(&err) {
                        let _ = server.remove_file(&stage);
                    }
                    Err(err)
                }
            }
        };
        let (stage, saved) = match stage_once() {
            Err(err) if retry::is_drive_auth_refreshed(&err) => {
                p.check()?;
                stage_once()?
            }
            other => other?,
        };
        let result = (|| {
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
                server.archive(rel, &rule, chrono::Local::now(), &mut self.stamp.clone(), p)?;
            if let Err(error) =
                server.publish_verified_with_progress(&stage, rel, &saved, || lease.verify(), p)
            {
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

#[test]
fn ftp_rename_candidates_share_only_a_listing_started_after_registration() {
    let groups = FtpListings::default();
    let root = Path::new("folder");
    let a = groups.register(root);
    let b = groups.register(root);
    let next = std::cell::OnceCell::new();
    a.absent(Path::new("folder/a"), || {
        next.get_or_init(|| groups.register(root));
        Ok(vec![("B".to_owned(), None)])
    })
    .unwrap();
    assert!(
        b.absent(Path::new("folder/b"), || panic!("duplicate MLSD"))
            .is_err()
    );
    assert!(
        next.get()
            .unwrap()
            .absent(Path::new("folder/a"), || { Ok(vec![("a".into(), None)]) })
            .is_err()
    );
    drop(groups.register(root));
    assert!(groups.0.lock_ok().is_empty());
}

#[test]
fn directory_cache_invalidation_preserves_unrelated_prefixes() {
    let server = Remote::new(Address::default());
    server
        .verified_dirs
        .write_ok()
        .extend(["a", "a/b", "a/b/c", "a/b2", "other"].map(PathBuf::from));
    server.invalidate_verified_dir(Path::new("a/b"));
    let dirs = server.verified_dirs.read_ok();
    assert_eq!(dirs.len(), 3);
    assert!(dirs.contains(Path::new("a/b2")) && dirs.contains(Path::new("other")));
}

#[test]
fn drive_auth_refreshed_is_never_an_ambiguous_rename_error() {
    let auth_err = anyhow::Error::new(RenameSent(anyhow::Error::new(retry::DriveAuthRefreshed(
        anyhow::Error::new(ureq::Error::StatusCode(401)),
    ))))
    .context("远程改名失败");
    assert!(!is_ambiguous_rename_error(&auth_err));

    let transient_err =
        anyhow::Error::new(RenameSent(anyhow::Error::new(ureq::Error::StatusCode(503))))
            .context("远程改名失败");
    assert!(is_ambiguous_rename_error(&transient_err));
}
