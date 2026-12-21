//! Engine-side Peer protocol adapter bridging `Remote` / `Scanner` / `apply` with `crate::peer::client::PeerSession`.
//! Provides:
//! - One-shot streaming tree pre-scan cache (`ScanTree` -> O(1) RAM lookup during `Scanner::walk`)
//! - Parallel remote content hashing (`BatchHash` -> 16 bytes/file instead of downloading files)
//! - Native remote OS locking (`AcquireLock` / `ReleaseLock`)
//! - Fast batch operations (preflight, mkdir, small-file PackFrame streams, large-file delta/resume, move, delete, flush)
use super::*;
use crate::peer::client::PeerSession;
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
        let mut tree: ScanTreeMap = HashMap::new();
        sess.scan_tree(&req, progress, |batches| {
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
                progress.scanned.fetch_add(items.len() as u64, Relaxed);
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
            let guard = self.scan_cache.lock_ok();
            if let Some(tree) = guard.as_ref() {
                return match tree.get(&rel_wire) {
                    Some(Ok(items)) => Ok(items.clone()),
                    Some(Err(msg)) => bail!("{msg}"),
                    None => Ok(Vec::new()),
                };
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
        let mut out = Vec::new();
        let mut first_err: Option<String> = None;
        sess.scan_tree(&req, p, |batches| {
            for batch in batches {
                for entry in batch.entries {
                    if entry.flags & SCAN_FLAG_SCAN_ERROR != 0 {
                        if first_err.is_none() {
                            let reason = entry
                                .reason
                                .unwrap_or_else(|| "远程读取目录或文件失败".into());
                            first_err = Some(if entry.name.is_empty() {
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
        })?;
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
        is_dir: bool,
        deletion: crate::model::Deletion,
        version_folder: &str,
        version_style: crate::model::Style,
        timestamp_tag: &str,
    ) -> Result<()> {
        let sess = self.session()?;
        let rel_wire = rel_to_wire(rel)?;
        let outcomes = sess.batch_delete(&BatchDeleteReq {
            root_path: self.root_wire.clone(),
            deletion,
            version_folder: version_folder.to_owned(),
            version_style,
            timestamp_tag: timestamp_tag.to_owned(),
            items: vec![BatchDeleteItem {
                op_id: 0,
                rel_path: rel_wire,
                is_dir,
                expected_size: 0,
                expected_mtime_sec: 0,
                expected_mtime_nsec: 0,
            }],
        })?;
        if let Some(o) = outcomes.first() {
            ensure!(o.ok, "{}", o.error);
            ensure!(!o.skipped, "远程目录非空，无法删除");
        }
        Ok(())
    }

    pub fn rename_one(&self, from: &Path, to: &Path, is_dir: bool) -> Result<()> {
        let sess = self.session()?;
        let from_wire = rel_to_wire(from)?;
        let to_wire = rel_to_wire(to)?;
        let outcomes = sess.batch_move(&BatchMoveReq {
            root_path: self.root_wire.clone(),
            items: vec![BatchMoveItem {
                op_id: 0,
                from_rel: from_wire,
                to_rel: to_wire,
                is_dir,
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
        sess.get_file_to_writer(&self.root_wire, &rel_wire, dst, expected_size, p)
    }

    pub fn upload_stream_single(
        &self,
        rel: &Path,
        file: &mut (dyn Read + Send),
        stamp: &Stamp,
        p: &Progress,
        counter: &AtomicU64,
    ) -> Result<Digest> {
        // Stage to a small temp file or buffer so PeerSession::put_large_file / stream_put can run
        let sess = self.session()?;
        let rel_wire = rel_to_wire(rel)?;
        let (sec, nsec) = fs_ops::system_time_to_sec_nsec(stamp.modified);

        if stamp.size <= SMALL_FILE_THRESHOLD {
            let mut data = Vec::with_capacity(stamp.size as usize);
            let mut buf = [0u8; 64 * 1024];
            let mut limited = file.take(stamp.size + 1);
            loop {
                p.check()?;
                let n = limited.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                data.extend_from_slice(&buf[..n]);
            }
            // Note: `stream_put_small_files` updates `p.bytes` once transmitted; avoid double counting.
            let _ = counter;
            ensure!(data.len() as u64 == stamp.size, "上传期间文件大小改变");
            let digest = transfer::digest(&data);
            ensure!(
                stamp.hash.is_none_or(|expected| expected == digest),
                "上传期间文件内容改变"
            );
            let tmp_dir = tempfile::tempdir()?;
            let tmp_path = tmp_dir.path().join("upload.bin");
            fs::write(&tmp_path, &data)?;
            let err_slot: Mutex<Option<String>> = Mutex::new(None);
            sess.stream_put_small_files(
                &self.root_wire,
                &[(0, rel_wire, tmp_path, stamp.size, sec, nsec)],
                true,
                crate::model::Deletion::Permanent,
                "",
                crate::model::Style::Folder,
                "",
                1,
                p,
                &|acks| {
                    for a in acks {
                        if !a.ok {
                            *err_slot.lock_ok() = Some(a.error);
                        }
                    }
                },
            )?;
            if let Some(e) = err_slot.into_inner().unwrap_or_else(|e| e.into_inner()) {
                bail!("{e}");
            }
            return Ok(digest);
        }

        // Large stream fallback: stage to local temp file then put_large_file
        let mut tmp = tempfile::NamedTempFile::new()?;
        let mut hasher = twox_hash::XxHash3_128::new();
        let mut buf = vec![0u8; 256 * 1024];
        let mut total = 0u64;
        loop {
            p.check()?;
            let n = file.read(&mut buf)?;
            if n == 0 {
                break;
            }
            tmp.write_all(&buf[..n])?;
            hasher.write(&buf[..n]);
            total += n as u64;
        }
        tmp.flush()?;
        ensure!(total == stamp.size, "上传期间文件大小改变");
        let digest = hasher.finish_128().to_le_bytes();
        ensure!(
            stamp.hash.is_none_or(|expected| expected == digest),
            "上传期间文件内容改变"
        );
        let outcome = sess.put_large_file(
            &self.root_wire,
            &rel_wire,
            tmp.path(),
            stamp.size,
            sec,
            nsec,
            true,
            crate::model::Deletion::Permanent,
            "",
            crate::model::Style::Folder,
            "",
            "",
            p,
        )?;
        ensure!(outcome.ok, "{}", outcome.error);
        Ok(digest)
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

    pub fn check_lock(&self) -> Result<()> {
        let sess = self.session()?;
        ensure!(sess.alive.load(Relaxed), "与远程设备的联机已断开");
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
