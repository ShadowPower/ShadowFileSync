//! Engine-side Peer protocol adapter bridging `Remote` / `Scanner` / `apply` with `crate::peer::client::PeerSession`.
//! Provides:
//! - One-shot streaming tree pre-scan cache (`ScanTree` -> O(1) RAM lookup during `Scanner::walk`)
//! - Parallel remote content hashing (`BatchHash` -> 16 bytes/file instead of downloading files)
//! - Native remote OS locking (`AcquireLock` / `ReleaseLock`)
//! - Fast batch operations (preflight, mkdir, small-file streams, large-file delta/resume, move, delete, flush)
use super::*;
use crate::model::Deletion;
use crate::peer::client::{BatchLanes, PeerSession, UploadFile};
use crate::peer::fs_ops;
use crate::peer::protocol::*;
use crate::safety::MutexExt;
use sha2::{Digest as _, Sha256};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

pub const SMALL_FILE_THRESHOLD: u64 = 2 * 1024 * 1024; // 2 MiB

// Recycling invokes a system service per file. Keep requests short enough
// for progress, cancellation and the control connection timeout.
pub(in crate::engine) fn delete_limit(deletion: Deletion) -> usize {
    if deletion == Deletion::Recycle {
        128
    } else {
        4096
    }
}

pub(in crate::engine) fn delete_item(
    op_id: u32,
    rel_path: String,
    stamp: &Stamp,
) -> BatchDeleteItem {
    let (sec, nsec) = stamp.wire_mtime();
    BatchDeleteItem {
        op_id,
        rel_path,
        is_dir: stamp.dir,
        expected_size: stamp.size,
        expected_mtime_sec: sec,
        expected_mtime_nsec: nsec,
        expected_file_id: stamp.file_id.map_or(0, |v| v.get()),
        expected_hash: stamp.hash,
    }
}

pub(in crate::engine) fn validate_item(
    op_id: u32,
    rel: &Path,
    stamp: Option<&Stamp>,
) -> Result<ValidateItemReq> {
    let (sec, nsec) = stamp.map(Stamp::wire_mtime).unwrap_or((0, 0));
    Ok(ValidateItemReq {
        expected_hash: stamp.and_then(|s| s.hash),
        expected_file_id: stamp.and_then(|s| s.file_id).map_or(0, |v| v.get()),
        op_id,
        rel_path: rel_to_wire(rel)?,
        expect_exists: stamp.is_some(),
        expect_dir: stamp.is_some_and(|s| s.dir),
        expect_size: stamp.map_or(0, |s| s.size),
        expect_mtime_sec: sec,
        expect_mtime_nsec: nsec,
        seconds_only: stamp.is_some_and(|s| s.seconds_only),
        expect_symlink: stamp.is_some_and(|s| s.extra().link.is_some()),
    })
}

pub(in crate::engine) enum PeerScanItem {
    Entry(String, Option<Stamp>),
    Error(String, String),
}

type ScanDirResult = std::result::Result<Vec<PeerScanItem>, String>;
type ScanTreeMap = HashMap<String, ScanDirResult>;

#[derive(Default)]
struct RuleCache {
    pending: Vec<([u8; 32], String, u64, u64)>,
    contents: HashMap<[u8; 32], Vec<u8>>,
    bytes: usize,
}

pub(crate) struct PeerRemote {
    pub(crate) device_id: String,
    pub(crate) root_wire: String,
    session: OnceLock<Arc<PeerSession>>,
    probe: OnceLock<ProbeRootResp>,
    /// Pre-fetched directory tree from a single `ScanTree` streaming RPC.
    /// Key = normalized relative dir path ("" for root, "a/b" for subdir).
    /// Stores `Err(msg)` when the remote peer could not read the directory or an entry inside it.
    scan_cache: Mutex<Option<ScanTreeMap>>,
    last_link_mode: Mutex<LinkMode>,
    rule_hashes: Mutex<HashMap<PathBuf, [u8; 32]>>,
    rules: Mutex<RuleCache>,
    /// Active remote OS lock ID acquired via `AcquireLock`.
    pub(crate) lock_id: Mutex<Option<u64>>,
    /// Shared sync progress lock-loss flag so non-batch Peer RPC `ERR_LOCK` failures
    /// trip `p.lock_lost` immediately and abort `file_step` instead of prompting Retry/Skip.
    lock_lost: Mutex<Option<Arc<AtomicBool>>>,
}

/// Wrap genuine remote OS filesystem I/O errors (tagged `"ERR_IO:"` by the peer) as
/// `std::io::Error` while the session is alive so `decisions::io_failure()` allows Desktop
/// Retry/Skip on real read/stat I/O errors without masking symlink/policy/integrity failures.
fn classify_remote_fs_error(sess: &PeerSession, err: anyhow::Error) -> anyhow::Error {
    if sess.is_alive() {
        let msg = format!("{err:#}");
        if let Some(rest) = msg.strip_prefix("ERR_IO:")
            && (msg.ends_with("(ERR_STAT)")
                || msg.ends_with("(ERR_READ)")
                || msg.ends_with("(ERR_FETCH)")
                || msg.ends_with("(ERR_HASH)"))
        {
            return std::io::Error::other(rest.trim()).into();
        }
    }
    err
}

impl From<&Stamp> for FileExpectation {
    fn from(stamp: &Stamp) -> Self {
        let (mtime_sec, mtime_nsec) = stamp.wire_mtime();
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
            last_link_mode: Mutex::new(LinkMode::Exclude),
            rule_hashes: Mutex::default(),
            rules: Mutex::default(),
            lock_id: Mutex::new(None),
            lock_lost: Mutex::new(None),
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

    // Read only the initial probe. Checking the policy must never issue an RPC.
    pub(super) fn can_recycle(&self) -> bool {
        self.probe.get().is_none_or(|root| {
            root.capabilities.supports_trash
                && !(root.os == crate::peer::identity::PeerOs::Windows
                    && root.medium == crate::storage::Medium::Network)
        })
    }

    pub(in crate::engine) fn coarse_mtime(&self) -> bool {
        self.probe
            .get()
            .is_some_and(|root| root.mtime_granularity_ns >= 1_000_000_000)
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
        side: usize,
        progress: &Progress,
    ) -> Result<()> {
        *self.last_link_mode.lock_ok() = link_mode;
        let sess = self.session()?;
        let req = ScanTreeReq {
            root_path: self.root_wire.clone(),
            filters: filters.clone(),
            link_mode,
            need_file_id: true,
            sub_path: String::new(),
            non_recursive: false,
        };
        let coarse = self.coarse_mtime();
        let mut dir_tick: u64 = 0;
        let (tree, hashes) = sess.scan_tree(
            &req,
            progress,
            |(tree, hashes): &mut (ScanTreeMap, HashMap<PathBuf, [u8; 32]>), batches| {
                for batch in batches {
                    dir_tick += 1;
                    progress.add_side_scanned(side, batch.entries.len() as u64);
                    if dir_tick % 16 == 1 && !batch.rel_path.is_empty() {
                        progress.set_scan_current(side, batch.rel_path.clone());
                    }
                    for (name, hash) in batch.rules {
                        ensure!(
                            hashes
                                .insert(Path::new(&batch.rel_path).join(name), hash)
                                .is_none(),
                            "远程扫描返回重复的忽略文件"
                        );
                    }
                    let mut items = Vec::with_capacity(batch.entries.len());
                    let mut dir_err: Option<String> = None;
                    for entry in batch.entries {
                        if entry.flags & SCAN_FLAG_SCAN_ERROR != 0 {
                            let reason = entry
                                .reason
                                .unwrap_or_else(|| "远程读取目录或文件失败".into());
                            if entry.name.is_empty() {
                                // Whole directory failed `read_dir`: mark the directory failed so
                                // Mirror/TwoWay can never delete opposite-side files from a partial list.
                                if dir_err.is_none() {
                                    dir_err = Some(reason);
                                }
                            } else {
                                // Individual child failed `metadata`: preserve readable siblings and
                                // report ONLY this child to `Scanner::on_bad` so root-level unreadable
                                // files never abort the entire directory!
                                items.push(PeerScanItem::Error(entry.name, reason));
                            }
                            continue;
                        }
                        let stamp = scan_entry_to_stamp(&entry, coarse);
                        items.push(PeerScanItem::Entry(entry.name, stamp));
                    }
                    // Merge chunks for wide directories (flushed in 2,048-entry chunks)
                    match tree.entry(batch.rel_path) {
                        std::collections::hash_map::Entry::Vacant(v) => {
                            if let Some(err) = dir_err {
                                v.insert(Err(err));
                            } else {
                                v.insert(Ok(items));
                            }
                        }
                        std::collections::hash_map::Entry::Occupied(mut o) => {
                            if let Some(err) = dir_err {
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
            },
        )?;
        // Queue each distinct rule once. Don't request file contents at
        // all when both sides have matching hashes.
        let mut seen = HashSet::new();
        let mut rules = RuleCache::default();
        for (path, hash) in &hashes {
            if path.file_name().is_some_and(|s| s == filter::CACHE_TAG) || seen.contains(hash) {
                continue;
            }
            let Some(parent) = path.parent() else {
                continue;
            };
            let Ok(dir) = rel_to_wire(parent) else {
                continue;
            };
            let Some(Ok(entries)) = tree.get(&dir) else {
                continue;
            };
            let Some(stamp) = entries.iter().find_map(|item| match item {
                PeerScanItem::Entry(name, Some(stamp))
                    if Some(std::ffi::OsStr::new(name)) == path.file_name() =>
                {
                    Some(stamp)
                }
                _ => None,
            }) else {
                continue;
            };
            if stamp.size <= SMALL_FILE_THRESHOLD && !stamp.dir && stamp.extra().link.is_none() {
                rules.pending.push((
                    *hash,
                    rel_to_wire(path)?,
                    stamp.size,
                    stamp.file_id.map_or(0, |id| id.get()),
                ));
                seen.insert(*hash);
            }
        }
        *self.rule_hashes.lock_ok() = hashes;
        *self.rules.lock_ok() = rules;
        *self.scan_cache.lock_ok() = Some(tree);
        Ok(())
    }

    pub fn rule_hash(&self, path: &Path) -> Option<[u8; 32]> {
        self.rule_hashes.lock_ok().get(path).copied()
    }

    // A cache miss fetches one bounded group over an existing small-file
    // lane. Discard all values on leaving the scan, including error exits.
    pub fn rule_bytes(
        &self,
        path: &Path,
        listed: &Stamp,
        hash: [u8; 32],
        local: Option<&Path>,
        p: &Progress,
    ) -> Result<Vec<u8>> {
        const BUDGET: usize = 8 * 1024 * 1024;
        ensure!(listed.size <= SMALL_FILE_THRESHOLD, "远程忽略文件过大");
        let mut cache = self.rules.lock_ok();
        if let Some(bytes) = cache.contents.get(&hash) {
            return Ok(bytes.clone());
        }
        let mut batch = vec![(
            0,
            rel_to_wire(path)?,
            listed.size,
            listed.file_id.map_or(0, |id| id.get()),
        )];
        let mut hashes = vec![hash];
        let mut bytes = listed.size as usize;
        let mut checked = 0usize;
        while batch.len() < 512
            && checked < BUDGET
            && let Some((other, name, size, id)) = cache.pending.pop()
        {
            if other == hash || cache.contents.contains_key(&other) {
                continue;
            }
            if bytes + size as usize > BUDGET {
                cache.pending.push((other, name, size, id));
                break;
            }
            // One remote-only rule should not cause the other, identical
            // rules in a checkout to be fetched as collateral prefetches.
            checked += size as usize + name.len();
            p.check()?;
            if let Some(root) = local
                && local_rule_matches(root, Path::new(&name), size, other).unwrap_or(false)
            {
                continue;
            }
            batch.push((batch.len() as u32, name, size, id));
            hashes.push(other);
            bytes += size as usize;
        }
        if cache.bytes + bytes > BUDGET || cache.contents.len() + batch.len() > 4096 {
            cache.contents.clear();
            cache.bytes = 0;
        }
        let received = Mutex::new(Vec::new());
        let fetch = self.session()?.stream_get_small_files(
            &self.root_wire,
            &batch,
            BatchLanes::only(1),
            p,
            &|files| {
                for (_space, f) in files {
                    let digest: [u8; 32] = Sha256::digest(f.data()).into();
                    ensure!(
                        digest == hashes[f.op_id as usize],
                        "远程忽略文件已改变，请重新比较"
                    );
                    received.lock_ok().push((digest, f.data().to_vec()));
                }
                Ok(())
            },
        );
        for (digest, data) in received.into_inner().unwrap() {
            cache.bytes += data.len();
            cache.contents.insert(digest, data);
        }
        if let Some(bytes) = cache.contents.get(&hash) {
            return Ok(bytes.clone());
        }
        if batch.len() == 1 {
            fetch?;
        }
        // Speculative siblings can disappear, even in excluded directories.
        // Retry only the requested file, never trust changed rules.
        p.check()?;
        let mut data = Vec::new();
        self.download_to_writer(path, &mut data, listed.size, p)?;
        ensure!(
            <[u8; 32]>::from(Sha256::digest(&data)) == hash,
            "远程忽略文件已改变，请重新比较"
        );
        Ok(data)
    }

    pub fn clear_scan_cache(&self) {
        *self.rule_hashes.lock_ok() = HashMap::new();
        *self.rules.lock_ok() = RuleCache::default();
        *self.scan_cache.lock_ok() = None;
    }

    pub(in crate::engine) fn list_scan_items_cached_or_rpc(
        &self,
        rel: &Path,
        p: &Progress,
    ) -> Result<Vec<PeerScanItem>> {
        p.check()?;
        let rel_wire = rel_to_wire(rel)?;
        {
            // Consume each directory once. A retry or a directory pruned on the
            // server must get a fresh listing, never an invented empty directory.
            if let Some(tree) = self.scan_cache.lock_ok().as_mut()
                && let Some(items) = tree.remove(&rel_wire)
            {
                // Wrap scan errors as `std::io::Error` so `decisions::io_failure()` recognizes
                // them and `Scanner::read_step` can skip unreadable subdirectories cleanly!
                return items.map_err(|msg| std::io::Error::other(msg).into());
            }
        }
        // Fallback for standalone engine listings outside a prefetched scan: stream via
        // non-recursive `ScanTree` using `sub_path` (so `resolve_rel` rejects TOCTOU symlinks)
        // and drain through `FLAG_EOS` so scan errors never leave unread chunks on the control stream.
        let sess = self.session()?;
        let link_mode = *self.last_link_mode.lock_ok();
        let req = ScanTreeReq {
            root_path: self.root_wire.clone(),
            filters: crate::model::Filters::default(),
            link_mode,
            need_file_id: true,
            sub_path: rel_wire,
            non_recursive: true,
        };
        let coarse = self.coarse_mtime();
        let (out, dir_err) = sess.scan_tree(
            &req,
            p,
            |(out, dir_err): &mut (Vec<PeerScanItem>, Option<String>), batches| {
                for batch in batches {
                    for entry in batch.entries {
                        if entry.flags & SCAN_FLAG_SCAN_ERROR != 0 {
                            let reason = entry
                                .reason
                                .unwrap_or_else(|| "远程读取目录或文件失败".into());
                            if entry.name.is_empty() {
                                if dir_err.is_none() {
                                    *dir_err = Some(reason);
                                }
                            } else if dir_err.is_none() {
                                out.push(PeerScanItem::Error(entry.name, reason));
                            }
                            continue;
                        }
                        if dir_err.is_none() {
                            let stamp = scan_entry_to_stamp(&entry, coarse);
                            out.push(PeerScanItem::Entry(entry.name, stamp));
                        }
                    }
                }
                Ok(())
            },
        )?;
        if let Some(err) = dir_err {
            return Err(std::io::Error::other(err).into());
        }
        Ok(out)
    }

    pub fn list_cached_or_rpc(
        &self,
        rel: &Path,
        p: &Progress,
    ) -> Result<Vec<(String, Option<Stamp>)>> {
        let items = self.list_scan_items_cached_or_rpc(rel, p)?;
        let mut out = Vec::with_capacity(items.len());
        for item in items {
            match item {
                PeerScanItem::Entry(name, stamp) => out.push((name, stamp)),
                PeerScanItem::Error(name, reason) => {
                    return Err(std::io::Error::other(format!("{name}：{reason}")).into());
                }
            }
        }
        Ok(out)
    }

    pub(in crate::engine) fn validate_delete_batch(
        &self,
        items: Vec<ValidateItemReq>,
    ) -> Result<()> {
        let request = BatchValidateReq {
            root_path: self.root_wire.clone(),
            items,
        };
        let result = self.session()?.batch_validate(&request, false)?;
        if let Some(m) = result.mismatches.first() {
            let item = request
                .items
                .get(m.op_id as usize)
                .context("远程校验编号无效")?;
            bail!("{}：{}", m.reason, item.rel_path);
        }
        Ok(())
    }

    pub fn stat(&self, rel: &Path) -> Result<Option<Stamp>> {
        let sess = self.session()?;
        let rel_wire = rel_to_wire(rel)?;
        let resp = sess
            .stat_path(&self.root_wire, &rel_wire)
            .map_err(|e| classify_remote_fs_error(&sess, e))?;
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
        st.set_wire_mtime(resp.mtime_sec, resp.mtime_nsec);
        if self.coarse_mtime() {
            st.seconds_only = true;
        }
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

    pub(in crate::engine) fn invalidate_lock(&self) {
        *self.lock_id.lock_ok() = None;
        if let Some(flag) = self.lock_lost.lock_ok().as_ref() {
            flag.store(true, Relaxed);
        }
    }

    fn invalidate_lock_if_needed(&self, msg: &str) {
        if msg.contains("ERR_LOCK:") || msg.contains("(ERR_LOCK)") {
            self.invalidate_lock();
        }
    }

    fn check_rpc_lock_err<T>(&self, res: Result<T>) -> Result<T> {
        if let Err(ref e) = res {
            let msg = format!("{e:#}");
            self.invalidate_lock_if_needed(&msg);
        }
        res
    }

    pub fn mkdir(&self, rel: &Path) -> Result<()> {
        let sess = self.session()?;
        let rel_wire = rel_to_wire(rel)?;
        let outcomes = self.check_rpc_lock_err(sess.batch_mkdir(&BatchMkdirReq {
            require_absent: false,
            continue_on_error: false,
            root_path: self.root_wire.clone(),
            rel_dirs: vec![(0, rel_wire)],
        }))?;
        if let Some(o) = outcomes.first() {
            if !o.ok {
                self.invalidate_lock_if_needed(&o.error);
            }
            ensure!(o.ok, "{}", o.error);
        }
        Ok(())
    }

    pub fn mkdir_exclusive(&self, rel: &Path) -> Result<()> {
        let sess = self.session()?;
        let rel_wire = rel_to_wire(rel)?;
        ensure!(!rel_wire.is_empty(), "远程目录名不能为空");
        let outcomes = self.check_rpc_lock_err(sess.batch_mkdir(&BatchMkdirReq {
            root_path: self.root_wire.clone(),
            rel_dirs: vec![(0, rel_wire)],
            require_absent: true,
            continue_on_error: false,
        }))?;
        let outcome = outcomes.first().context("远程目录创建缺少返回结果")?;
        if !outcome.ok {
            self.invalidate_lock_if_needed(&outcome.error);
            bail!("{}", outcome.error);
        }
        Ok(())
    }

    /// Expired files require a verified receipt. Empty directories can
    /// only be removed by rmdir, which skips nonempty directories.
    pub(in crate::engine) fn remove_versions<'a>(
        &self,
        entries: impl Iterator<Item = (&'a Path, Option<&'a Stamp>)>,
    ) -> Result<usize> {
        let mut items = Vec::new();
        for (op, (path, stamp)) in entries.enumerate() {
            ensure!(
                stamp.is_none_or(|s| s.hash.is_some() && s.verified_receipt()),
                "缺少版本摘要"
            );
            let (sec, nsec) = stamp.map(Stamp::wire_mtime).unwrap_or_default();
            items.push(BatchDeleteItem {
                op_id: op as u32,
                rel_path: rel_to_wire(path)?,
                is_dir: stamp.is_none(),
                expected_size: stamp.map_or(0, |s| s.size),
                expected_mtime_sec: sec,
                expected_mtime_nsec: nsec,
                expected_file_id: stamp.and_then(|s| s.file_id).map_or(0, |id| id.get()),
                expected_hash: stamp.and_then(|s| s.hash),
            });
        }
        let response = self.check_rpc_lock_err(self.session()?.batch_delete(&BatchDeleteReq {
            root_path: self.root_wire.clone(),
            items,
            retain: false,
            continue_on_error: false,
            deletion: crate::model::Deletion::Permanent,
            version_folder: String::new(),
            version_style: Default::default(),
            timestamp_tag: String::new(),
        }))?;
        if let Some(failed) = response.iter().find(|r| !r.ok) {
            self.invalidate_lock_if_needed(&failed.error);
        }
        Ok(response.iter().take_while(|r| r.ok).count())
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
        let outcomes = self.check_rpc_lock_err(sess.batch_delete(&BatchDeleteReq {
            retain: false,
            continue_on_error: false,
            root_path: self.root_wire.clone(),
            deletion,
            version_folder: version_folder.to_owned(),
            version_style,
            timestamp_tag: timestamp_tag.to_owned(),
            items: vec![delete_item(0, rel_wire, stamp)],
        }))?;
        if let Some(o) = outcomes.first() {
            if !o.ok {
                self.invalidate_lock_if_needed(&o.error);
            }
            ensure!(o.ok, "{}", o.error);
            ensure!(!o.skipped, "远程目录非空，无法删除");
        }
        Ok(())
    }

    pub fn remove_empty_dir(&self, rel: &Path) -> Result<()> {
        let dir = Stamp::local(true, 0, SystemTime::UNIX_EPOCH, None);
        self.remove_one(
            rel,
            Some(&dir),
            crate::model::Deletion::Permanent,
            "",
            crate::model::Style::Folder,
            "",
        )
    }

    pub fn rename_one(&self, from: &Path, to: &Path, expected: Option<&Stamp>) -> Result<()> {
        let sess = self.session()?;
        let from_wire = rel_to_wire(from)?;
        let to_wire = rel_to_wire(to)?;
        let outcomes = self.check_rpc_lock_err(sess.batch_move(&BatchMoveReq {
            root_path: self.root_wire.clone(),
            items: vec![BatchMoveItem {
                op_id: 0,
                from_rel: from_wire,
                to_rel: to_wire,
                is_dir: expected.is_some_and(|s| s.dir),
                expected: expected.filter(|s| !s.dir).map(FileExpectation::from),
            }],
        }))?;
        if let Some(o) = outcomes.first() {
            if !o.ok {
                self.invalidate_lock_if_needed(&o.error);
            }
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
        self.download_to_writer_with_progress(rel, dst, expected_size, 4, p)
    }

    pub fn download_to_writer_with_progress(
        &self,
        rel: &Path,
        dst: &mut impl Write,
        expected_size: u64,
        lanes: usize,
        p: &dyn sfs_peer::host::TransferProgress,
    ) -> Result<Digest> {
        let sess = self.session()?;
        let rel_wire = rel_to_wire(rel)?;
        Ok(sess
            .get_file_to_writer(
                &self.root_wire,
                &rel_wire,
                dst,
                DownloadSource::Size(expected_size),
                lanes,
                p,
            )
            .map_err(|e| classify_remote_fs_error(&sess, e))?
            .0)
    }

    pub fn download_checked(
        &self,
        rel: &Path,
        dst: &mut fs::File,
        stamp: &Stamp,
        lanes: usize,
        p: &dyn sfs_peer::host::TransferProgress,
    ) -> Result<Digest> {
        sfs_peer::platform::preallocate_file(dst, stamp.size);
        let (digest, meta) = self.session()?.get_file_to_writer(
            &self.root_wire,
            &rel_to_wire(rel)?,
            dst,
            DownloadSource::Preview(stamp.into()),
            lanes,
            p,
        )?;
        fs_ops::apply_unix_mode(dst, meta.mode)?;
        Ok(digest)
    }

    pub fn hash_file(&self, rel: &Path, stamp: &Stamp, p: &Progress) -> Result<Digest> {
        let (sec, nsec) = stamp.wire_mtime();
        let results = self.session()?.batch_hash(
            &BatchHashReq {
                root_path: self.root_wire.clone(),
                dual_hash: false,
                items: vec![HashItemReq {
                    expected_file_id: stamp.file_id.map_or(0, |id| id.get()),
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
        if !result.ok {
            if let Some(io_msg) = result.error.strip_prefix("ERR_IO:") {
                return Err(std::io::Error::other(io_msg.trim()).into());
            }
            bail!("{}", result.error);
        }
        Ok(result.xxh3_128)
    }

    // Publish a checked metadata file in one transfer. The receiver verifies
    // its private stage and rechecks the previous digest before replacing it.
    pub(in crate::engine) fn write_record(
        &self,
        rel: &Path,
        bytes: &[u8],
        previous: Option<Digest>,
        p: &Progress,
    ) -> Result<Stamp> {
        let target = if let Some(hash) = previous {
            let stamp = self.stat(rel)?.context("远程记录已消失")?;
            ensure!(
                !stamp.dir && stamp.extra().link.is_none(),
                "远程记录已被替换"
            );
            Some(FileExpectation {
                hash: Some(hash),
                ..FileExpectation::from(&stamp)
            })
        } else {
            None
        };
        let mut tmp = tempfile::NamedTempFile::new()?;
        tmp.write_all(bytes)?;
        tmp.flush()?;
        let digest = transfer::digest(bytes);
        let mut saved = remote_stamp(false, bytes.len() as u64, SystemTime::now());
        saved.hash = Some(digest);
        let file = UploadFile {
            op_id: 0,
            rel: rel_to_wire(rel)?,
            path: tmp.path().to_owned(),
            staged: true,
            source: FileExpectation::from(&saved),
            target,
        };
        let (outcome, _) = self.check_rpc_lock_err(self.session()?.put_large_file(
            &self.root_wire,
            &file,
            crate::model::Deletion::Permanent,
            "",
            crate::model::Style::Folder,
            "",
            false,
            1,
            &temporary_name()?,
            true,
            p,
        ))?;
        if !outcome.ok {
            self.invalidate_lock_if_needed(&outcome.error);
        }
        ensure!(outcome.ok, "{}", outcome.error);
        saved.modified = fs_ops::sec_nsec_to_system_time(
            outcome.published_mtime_sec,
            outcome.published_mtime_nsec,
        );
        saved.set_wire_mtime(outcome.published_mtime_sec, outcome.published_mtime_nsec);
        saved.file_id = std::num::NonZeroU64::new(outcome.published_file_id);
        p.verified.fetch_add(saved.size, Relaxed);
        Ok(saved)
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
        let (outcome, digest) = self.check_rpc_lock_err(self.session()?.put_large_file(
            &self.root_wire,
            &file,
            crate::model::Deletion::Permanent,
            "",
            crate::model::Style::Folder,
            "",
            false,
            4,
            &token,
            false,
            p,
        ))?;
        if !outcome.ok {
            self.invalidate_lock_if_needed(&outcome.error);
        }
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

    pub fn acquire_lock(&self, lock_lost: Arc<AtomicBool>) -> Result<()> {
        let sess = self.session()?;
        let id = sess.acquire_lock(&self.root_wire)?;
        *self.lock_id.lock_ok() = Some(id);
        *self.lock_lost.lock_ok() = Some(lock_lost);
        Ok(())
    }

    pub fn release_lock(&self) {
        *self.lock_lost.lock_ok() = None;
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

// A hint for speculative batching only. The normal scanner independently
// checks and parses the actual local rule when it visits the directory.
fn local_rule_matches(root: &Path, rel: &Path, size: u64, digest: [u8; 32]) -> Result<bool> {
    if !rel
        .components()
        .all(|p| matches!(p, std::path::Component::Normal(_)))
        || rel.ancestors().any(filter::internal)
        || !apply::check_parents(root, rel, false)?
    {
        return Ok(false);
    }
    let path = root.join(rel);
    let meta = fs::symlink_metadata(&path)?;
    if !meta.is_file() || special(&meta) || meta.len() != size {
        return Ok(false);
    }
    let mut input = read_nofollow(&path)?;
    let mut bytes = vec![0; size as usize];
    input.read_exact(&mut bytes)?;
    Ok(<[u8; 32]>::from(Sha256::digest(&bytes)) == digest)
}

pub(crate) fn rel_to_wire(rel: &Path) -> Result<String> {
    let mut wire = String::with_capacity(rel.as_os_str().len());
    for c in rel.components() {
        match c {
            std::path::Component::Normal(s) => {
                if !wire.is_empty() {
                    wire.push('/');
                }
                wire.push_str(s.to_str().context("路径包含非 UTF-8 字符")?);
            }
            std::path::Component::CurDir => {}
            _ => bail!("非法相对路径：{}", rel.display()),
        }
    }
    Ok(wire)
}

fn scan_entry_to_stamp(e: &ScanEntry, coarse_mtime: bool) -> Option<Stamp> {
    if e.flags & (SCAN_FLAG_SPECIAL | SCAN_FLAG_EXCLUDED) != 0 {
        return None;
    }
    let modified = fs_ops::sec_nsec_to_system_time(e.mtime_sec, e.mtime_nsec);
    if e.flags & SCAN_FLAG_SYMLINK != 0 {
        let target = e.link_target.as_deref().filter(|t| !t.is_empty())?;
        let mut st = Stamp::local(false, 0, modified, None);
        st.set_wire_mtime(e.mtime_sec, e.mtime_nsec);
        st.extra_mut().link = Some(links::Link {
            text: target.to_owned(),
            directory: e.flags & SCAN_FLAG_SYMLINK_DIR != 0,
        });
        return Some(st);
    }
    let is_dir = e.flags & SCAN_FLAG_DIR != 0;
    let mut st = Stamp::local(
        is_dir,
        if is_dir { 0 } else { e.size },
        modified,
        std::num::NonZeroU64::new(e.file_id),
    );
    st.set_wire_mtime(e.mtime_sec, e.mtime_nsec);
    if coarse_mtime {
        st.seconds_only = true;
    }
    Some(st)
}
