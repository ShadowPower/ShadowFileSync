//! Engine-side Peer protocol adapter bridging `Remote` / `Scanner` / `apply` with `crate::peer::client::PeerSession`.
//! Provides:
//! - One-shot streaming tree pre-scan cache (`ScanTree` -> O(1) RAM lookup during `Scanner::walk`)
//! - Parallel remote content hashing (`BatchHash` -> 16 bytes/file instead of downloading files)
//! - Native remote OS locking (`AcquireLock` / `ReleaseLock`)
//! - Fast batch operations (preflight, mkdir, small-file PackFrame streams, large-file delta/resume, move, delete, flush)
use super::*;
use crate::peer::client::{PeerSession, UploadFile};
use crate::peer::fs_ops;
use crate::peer::protocol::*;
use crate::safety::MutexExt;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

pub const SMALL_FILE_THRESHOLD: u64 = 2 * 1024 * 1024; // 2 MiB

type ScanDirResult = std::result::Result<Vec<(String, Option<Stamp>)>, String>;
type ScanTreeMap = HashMap<String, ScanDirResult>;

pub(crate) struct PeerRemote {
    pub(crate) device_id: String,
    pub(crate) root_wire: String,
    session: OnceLock<Arc<PeerSession>>,
    probe: OnceLock<ProbeRootResp>,
    /// Pre-fetched directory tree from a single `ScanTree` streaming RPC.
    /// Key = normalized relative dir path ("" for root, "a/b" for subdir).
    /// Stores `Err(msg)` when the remote peer could not read the directory or an entry inside it.
    scan_cache: Mutex<Option<ScanTreeMap>>,
    /// Active remote OS lock ID acquired via `AcquireLock`.
    pub(crate) lock_id: Mutex<Option<u64>>,
}

impl From<&Stamp> for FileExpectation {
    fn from(stamp: &Stamp) -> Self {
        let (mtime_sec, mtime_nsec) = fs_ops::system_time_to_sec_nsec(stamp.modified);
        Self {
            size: stamp.size,
            mtime_sec,
            mtime_nsec,
            file_id: stamp.file_id.map_or(0, |v| v.get()),
            hash: stamp.hash,
        }
    }
}

impl PeerRemote {
    pub fn new(address: &Address) -> Self {
        Self {
            device_id: address.host.clone(),
            root_wire: address.folder.clone(),
            session: OnceLock::new(),
            probe: OnceLock::new(),
            scan_cache: Mutex::new(None),
            lock_id: Mutex::new(None),
        }
    }

    pub fn session(&self) -> Result<Arc<PeerSession>> {
        if let Some(s) = self.session.get() {
            ensure!(
                s.alive.load(Relaxed),
                "与远程设备（{}）的连接已断开，请重新联机",
                s.device_name
            );
            return Ok(s.clone());
        }
        let s = crate::peer::get_active_session(&self.device_id).ok_or_else(|| {
            anyhow::anyhow!(
                "远程设备（{}）尚未联机，请先进入「设备联机」界面连接该设备",
                crate::peer::identity::short_id(&self.device_id)
            )
        })?;
        let _ = self.session.set(s.clone());
        Ok(s)
    }

    pub fn probe(&self) -> Result<&ProbeRootResp> {
        if let Some(p) = self.probe.get() {
            return Ok(p);
        }
        let sess = self.session()?;
        let info = sess.probe_root(&self.root_wire)?;
        let _ = self.probe.set(info);
        Ok(self.probe.get().unwrap())
    }

    pub fn preferred_lanes(&self) -> usize {
        match self
            .probe()
            .map(|p| p.medium)
            .unwrap_or(crate::storage::Medium::Ssd)
        {
            crate::storage::Medium::Hdd => 2,
            crate::storage::Medium::Ssd => 4,
            crate::storage::Medium::Nvme | crate::storage::Medium::Ram => 6,
            _ => 4,
        }
    }

    /// Pre-scan the entire remote directory tree in ONE streaming `ScanTree` RPC and cache it
    /// in RAM so `Scanner::walk()` performs zero per-directory network round trips.
    pub fn prefetch_scan_tree(
        &self,
        filters: &crate::model::Filters,
        link_mode: LinkMode,
        progress: &Progress,
    ) -> Result<()> {
        let sess = self.session()?;
        let req = ScanTreeReq {
            root_path: self.root_wire.clone(),
            filters: filters.clone(),
            link_mode,
            need_file_id: true,
            sub_path: String::new(),
            non_recursive: false,
        };
        let tree = sess.scan_tree(&req, progress, |tree: &mut ScanTreeMap, batches| {
            for batch in batches {
                let mut items = Vec::with_capacity(batch.entries.len());
                let mut scan_err: Option<String> = None;
                for entry in batch.entries {
                    if entry.flags & SCAN_FLAG_SCAN_ERROR != 0 {
                        // Never silently drop a failed entry in a directory with readable siblings:
                        // mark the directory as failed so Mirror/TwoWay can never delete opposite-side
                        // files based on a partial listing.
                        let reason = entry
                            .reason
                            .unwrap_or_else(|| "远程读取目录或文件失败".into());
                        if scan_err.is_none() {
                            scan_err = Some(if entry.name.is_empty() {
                                reason
                            } else {
                                format!("{}：{reason}", entry.name)
                            });
                        }
                        continue;
                    }
                    let stamp = scan_entry_to_stamp(&entry);
                    items.push((entry.name, stamp));
                }
                // Merge chunks for wide directories (flushed in 2,048-entry chunks)
                match tree.entry(batch.rel_path) {
                    std::collections::hash_map::Entry::Vacant(v) => {
                        if let Some(err) = scan_err {
                            v.insert(Err(err));
                        } else {
                            v.insert(Ok(items));
                        }
                    }
                    std::collections::hash_map::Entry::Occupied(mut o) => {
                        if let Some(err) = scan_err {
                            if o.get().is_ok() {
                                let _ = o.insert(Err(err));
                            }
                        } else if let Ok(existing) = o.get_mut() {
                            existing.extend(items);
                        }
                    }
                }
            }
            Ok(())
        })?;
        *self.scan_cache.lock_ok() = Some(tree);
        Ok(())
    }

    pub fn clear_scan_cache(&self) {
        *self.scan_cache.lock_ok() = None;
    }

    pub fn list_cached_or_rpc(
        &self,
        rel: &Path,
        p: &Progress,
    ) -> Result<Vec<(String, Option<Stamp>)>> {
        p.check()?;
        let rel_wire = rel_to_wire(rel)?;
        {
            // Consume each directory once. A retry or a directory pruned on the
            // server must get a fresh listing, never an invented empty directory.
            if let Some(tree) = self.scan_cache.lock_ok().as_mut()
                && let Some(items) = tree.remove(&rel_wire)
            {
                return items.map_err(anyhow::Error::msg);
            }
        }
        // Fallback for standalone engine listings outside a prefetched scan: stream via
        // non-recursive `ScanTree` using `sub_path` (so `resolve_rel` rejects TOCTOU symlinks)
        // and drain through `FLAG_EOS` so scan errors never leave unread chunks on the control stream.
        let sess = self.session()?;
        let req = ScanTreeReq {
            root_path: self.root_wire.clone(),
            filters: crate::model::Filters::default(),
            link_mode: LinkMode::Exclude,
            need_file_id: true,
            sub_path: rel_wire,
            non_recursive: true,
        };
        let (out, first_err) = sess.scan_tree(
            &req,
            p,
            |(out, first_err): &mut (Vec<_>, Option<String>), batches| {
                for batch in batches {
                    for entry in batch.entries {
                        if entry.flags & SCAN_FLAG_SCAN_ERROR != 0 {
                            if first_err.is_none() {
                                let reason = entry
                                    .reason
                                    .unwrap_or_else(|| "远程读取目录或文件失败".into());
                                *first_err = Some(if entry.name.is_empty() {
                                    reason
                                } else {
                                    format!("{}：{reason}", entry.name)
                                });
                            }
                            continue;
                        }
                        if first_err.is_none() {
                            let stamp = scan_entry_to_stamp(&entry);
                            out.push((entry.name, stamp));
                        }
                    }
                }
                Ok(())
            },
        )?;
        if let Some(err) = first_err {
            bail!("{err}");
        }
        Ok(out)
    }

    pub fn stat(&self, rel: &Path) -> Result<Option<Stamp>> {
        let sess = self.session()?;
        let rel_wire = rel_to_wire(rel)?;
        let resp = sess.stat_path(&self.root_wire, &rel_wire)?;
        if !resp.exists {
            return Ok(None);
        }
        let modified = fs_ops::sec_nsec_to_system_time(resp.mtime_sec, resp.mtime_nsec);
        let mut st = Stamp::local(
            resp.is_dir,
            resp.size,
            modified,
            std::num::NonZeroU64::new(resp.file_id),
        );
        if resp.is_symlink {
            if let Some(target) = resp.link_target.filter(|t| !t.is_empty()) {
                st.extra_mut().link = Some(links::Link {
                    text: target,
                    directory: resp.is_dir,
                });
            } else {
                bail!("不支持操作远程符号链接");
            }
        }
        Ok(Some(st))
    }

    pub fn mkdir(&self, rel: &Path) -> Result<()> {
        let sess = self.session()?;
        let rel_wire = rel_to_wire(rel)?;
        let outcomes = sess.batch_mkdir(&BatchMkdirReq {
            root_path: self.root_wire.clone(),
            rel_dirs: vec![(0, rel_wire)],
        })?;
        if let Some(o) = outcomes.first() {
            ensure!(o.ok, "{}", o.error);
        }
        Ok(())
    }

    pub fn mkdir_exclusive(&self, rel: &Path) -> Result<()> {
        let sess = self.session()?;
        let rel_wire = rel_to_wire(rel)?;
        ensure!(!rel_wire.is_empty(), "远程目录名不能为空");
        let (parent_wire, name) = match rel_wire.rsplit_once('/') {
            Some((p, leaf)) => (join_wire(&self.root_wire, p), leaf),
            None => (self.root_wire.clone(), rel_wire.as_str()),
        };
        let _ = sess.mkdir(&parent_wire, name)?;
        Ok(())
    }

    pub fn remove_one(
        &self,
        rel: &Path,
        expected: Option<&Stamp>,
        deletion: crate::model::Deletion,
        version_folder: &str,
        version_style: crate::model::Style,
        timestamp_tag: &str,
    ) -> Result<()> {
        let sess = self.session()?;
        let rel_wire = rel_to_wire(rel)?;
        let current;
        let stamp = if let Some(stamp) = expected {
            stamp
        } else {
            current = self.stat(rel)?.context("远程文件已消失")?;
            ensure!(!current.dir, "不能将目录作为文件删除");
            &current
        };
        let (sec, nsec) = fs_ops::system_time_to_sec_nsec(stamp.modified);
        let outcomes = sess.batch_delete(&BatchDeleteReq {
            root_path: self.root_wire.clone(),
            deletion,
            version_folder: version_folder.to_owned(),
            version_style,
            timestamp_tag: timestamp_tag.to_owned(),
            items: vec![BatchDeleteItem {
                op_id: 0,
                rel_path: rel_wire,
                is_dir: stamp.dir,
                expected_size: stamp.size,
                expected_mtime_sec: sec,
                expected_mtime_nsec: nsec,
                expected_file_id: stamp.file_id.map_or(0, |v| v.get()),
                expected_hash: stamp.hash,
            }],
        })?;
        if let Some(o) = outcomes.first() {
            ensure!(o.ok, "{}", o.error);
            ensure!(!o.skipped, "远程目录非空，无法删除");
        }
        Ok(())
    }

    pub fn rename_one(&self, from: &Path, to: &Path, expected: Option<&Stamp>) -> Result<()> {
        let sess = self.session()?;
        let from_wire = rel_to_wire(from)?;
        let to_wire = rel_to_wire(to)?;
        let outcomes = sess.batch_move(&BatchMoveReq {
            root_path: self.root_wire.clone(),
            items: vec![BatchMoveItem {
                op_id: 0,
                from_rel: from_wire,
                to_rel: to_wire,
                is_dir: expected.is_some_and(|s| s.dir),
                expected: expected.filter(|s| !s.dir).map(FileExpectation::from),
            }],
        })?;
        if let Some(o) = outcomes.first() {
            ensure!(o.ok, "{}", o.error);
        }
        Ok(())
    }

    pub fn download_to_writer(
        &self,
        rel: &Path,
        dst: &mut impl Write,
        expected_size: u64,
        p: &Progress,
    ) -> Result<Digest> {
        let sess = self.session()?;
        let rel_wire = rel_to_wire(rel)?;
        Ok(sess
            .get_file_to_writer(&self.root_wire, &rel_wire, dst, expected_size, p)?
            .0)
    }

    pub fn download_checked(
        &self,
        rel: &Path,
        dst: &mut fs::File,
        stamp: &Stamp,
        p: &Progress,
    ) -> Result<Digest> {
        let (digest, meta) = self.session()?.get_file_to_writer(
            &self.root_wire,
            &rel_to_wire(rel)?,
            dst,
            stamp.size,
            p,
        )?;
        ensure!(
            fs_ops::system_time_to_sec_nsec(stamp.modified) == (meta.mtime_sec, meta.mtime_nsec)
                && (meta.file_id == 0 || stamp.file_id.is_none_or(|id| id.get() == meta.file_id)),
            "远程来源文件已改变，请重新比较"
        );
        fs_ops::apply_unix_mode(dst, meta.mode)?;
        Ok(digest)
    }

    pub fn hash_file(&self, rel: &Path, stamp: &Stamp, p: &Progress) -> Result<Digest> {
        let (sec, nsec) = fs_ops::system_time_to_sec_nsec(stamp.modified);
        let results = self.session()?.batch_hash(
            &BatchHashReq {
                root_path: self.root_wire.clone(),
                dual_hash: false,
                items: vec![HashItemReq {
                    item_id: 0,
                    rel_path: rel_to_wire(rel)?,
                    expected_size: stamp.size,
                    expected_mtime_sec: sec,
                    expected_mtime_nsec: nsec,
                }],
            },
            p,
        )?;
        let result = &results[0];
        ensure!(result.ok, "{}", result.error);
        Ok(result.xxh3_128)
    }

    pub fn upload_path(
        &self,
        rel: &Path,
        path: &Path,
        stamp: &Stamp,
        staged: bool,
        p: &Progress,
    ) -> Result<Digest> {
        let file = UploadFile {
            op_id: 0,
            rel: rel_to_wire(rel)?,
            path: path.to_owned(),
            source: stamp.into(),
            target: None,
            staged,
        };
        let token = super::temporary_name()?;
        let (outcome, digest) = self.session()?.put_large_file(
            &self.root_wire,
            &file,
            crate::model::Deletion::Permanent,
            "",
            crate::model::Style::Folder,
            "",
            &token,
            false,
            p,
        )?;
        ensure!(outcome.ok, "{}", outcome.error);
        Ok(digest)
    }

    pub fn upload_stream_single(
        &self,
        rel: &Path,
        file: &mut (dyn Read + Send),
        stamp: &Stamp,
        p: &Progress,
        _counter: &AtomicU64,
    ) -> Result<Digest> {
        // Non-seekable remote sources need a private rewindable stage for retries.
        let mut tmp = tempfile::NamedTempFile::new()?;
        let mut buf = vec![0u8; stamp.size.clamp(1, 256 * 1024) as usize];
        let mut remaining = stamp.size;
        while remaining > 0 {
            p.check()?;
            let n = remaining.min(buf.len() as u64) as usize;
            file.read_exact(&mut buf[..n])?;
            tmp.write_all(&buf[..n])?;
            remaining -= n as u64;
        }
        ensure!(file.read(&mut [0])? == 0, "上传期间文件大小改变");
        tmp.flush()?;
        self.upload_path(rel, tmp.path(), stamp, true, p)
    }

    pub fn acquire_lock(&self) -> Result<()> {
        let sess = self.session()?;
        let id = sess.acquire_lock(&self.root_wire)?;
        *self.lock_id.lock_ok() = Some(id);
        Ok(())
    }

    pub fn release_lock(&self) {
        if let Some(id) = self.lock_id.lock_ok().take()
            && let Ok(sess) = self.session()
        {
            sess.release_lock(id);
        }
    }

    pub fn check_root(&self) -> Result<()> {
        let before = self.probe()?;
        let current = self.session()?.probe_root(&self.root_wire)?;
        ensure!(
            current.is_dir
                && (!before.exists
                    || (current.existing_ancestor == before.existing_ancestor
                        && current.ancestor_id == before.ancestor_id)),
            "远程根目录或挂载卷已改变，请重新比较：{}",
            self.root_wire
        );
        Ok(())
    }

    pub fn check_lock(&self) -> Result<()> {
        self.session()?;
        ensure!(
            self.lock_id.lock_ok().is_some(),
            "联机目录写入锁未取得或已释放"
        );
        Ok(())
    }

    pub fn flush(&self) -> Result<()> {
        let sess = self.session()?;
        sess.flush_volumes(vec![self.root_wire.clone()])
    }
}

pub(crate) fn rel_to_wire(rel: &Path) -> Result<String> {
    let mut parts = Vec::new();
    for c in rel.components() {
        match c {
            std::path::Component::Normal(s) => {
                parts.push(s.to_str().context("路径包含非 UTF-8 字符")?);
            }
            std::path::Component::CurDir => {}
            _ => bail!("非法相对路径：{}", rel.display()),
        }
    }
    Ok(parts.join("/"))
}

fn join_wire(root: &str, rel: &str) -> String {
    if rel.is_empty() {
        root.to_owned()
    } else if root.ends_with('/') {
        format!("{root}{rel}")
    } else {
        format!("{root}/{rel}")
    }
}

fn scan_entry_to_stamp(e: &ScanEntry) -> Option<Stamp> {
    if e.flags & SCAN_FLAG_SPECIAL != 0 {
        return None;
    }
    let modified = fs_ops::sec_nsec_to_system_time(e.mtime_sec, e.mtime_nsec);
    if e.flags & SCAN_FLAG_SYMLINK != 0 {
        let target = e.link_target.as_deref().filter(|t| !t.is_empty())?;
        let mut st = Stamp::local(false, 0, modified, None);
        st.extra_mut().link = Some(links::Link {
            text: target.to_owned(),
            directory: e.flags & SCAN_FLAG_SYMLINK_DIR != 0,
        });
        return Some(st);
    }
    let is_dir = e.flags & SCAN_FLAG_DIR != 0;
    Some(Stamp::local(
        is_dir,
        if is_dir { 0 } else { e.size },
        modified,
        std::num::NonZeroU64::new(e.file_id),
    ))
}
