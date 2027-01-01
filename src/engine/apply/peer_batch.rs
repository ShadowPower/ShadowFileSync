//! High-throughput Peer-to-Peer batch execution paths for `apply.rs`:
//! - Windowed metadata and digest preflight
//! - Single-RTT `BatchMkdir` directory creation
//! - Individual small-file records across parallel Data TCP lanes
//! - Large-file dedicated lanes with adaptive LZ4, block-level `DeltaPatch`, and resume tokens
//! - Single-RTT `BatchMove`, `BatchDelete` (with remote OS Recycle Bin & Versions), and `FlushVolumes`
use super::*;
use crate::engine::remote::peer::{PeerRemote, SMALL_FILE_THRESHOLD, rel_to_wire};
use crate::peer::client::{BatchLanes, UploadFile};
use crate::peer::fs_ops;
use crate::peer::protocol::*;

pub(super) fn pair_has_peer(state: &PairState) -> bool {
    state.server(0).is_some_and(|s| s.peer.is_some())
        || state.server(1).is_some_and(|s| s.peer.is_some())
}

pub(super) fn warm_data_lanes(plan: &Plan) {
    let mut seen = std::collections::HashSet::new();
    for (i, state) in plan.pairs.iter().enumerate() {
        for side in 0..2 {
            if let Some(peer) = state.server(side).and_then(|s| s.peer.as_ref())
                && let Ok(sess) = peer.session()
                && sess.long_link()
                && !seen.contains(&peer.device_id)
            {
                let start = plan.rows.partition_point(|row| row.pair < i);
                let files = plan.rows[start..]
                    .iter()
                    .take_while(|row| row.pair == i)
                    .filter(|r| r.active() && !r.action.deletes() && !r.is_dir() && !r.moves_only())
                    .take(192)
                    .map(|r| {
                        if r.sides.iter().flatten().any(|s| s.size >= 1536 * 1024) {
                            32
                        } else {
                            1
                        }
                    })
                    .sum::<usize>();
                if files != 0 {
                    seen.insert(&peer.device_id);
                    sess.prewarm(peer.preferred_lanes().min(files.div_ceil(32)));
                }
            }
        }
    }
}

fn wide_windows(state: &PairState) -> bool {
    (0..2).any(|side| {
        state
            .server(side)
            .and_then(|s| s.peer.as_ref())
            .is_some_and(|peer| peer.session().is_ok_and(|s| s.long_link()))
    })
}

pub(super) fn combine_names(plan: &Plan, actions: &[&Row]) -> bool {
    // Keep the independent name pass after questions or for very large
    // directories, where re-enumerating siblings per window would cost more.
    if plan.pairs.len() != 1 || actions.len() > MAX_VALIDATE_ITEMS * 2 {
        return false;
    }
    wide_windows(&plan.pairs[0])
}

fn retain_versions(plan: &Plan, pair: usize) -> bool {
    let rule = plan.job.protection_for(pair);
    rule.deletion == Deletion::Versions
        && rule.style != crate::model::Style::Replace
        && (rule.days != 0
            || rule.max_count != 0
            || (plan.job.portable_history && plan.pairs[pair].tracked))
}

// Resolve the location from the original operation, never from a peer-supplied
// path. The server only returns a collision offset and the verified digest.
fn record_archive(
    plan: &Plan,
    op: &Operation<'_>,
    side: usize,
    outcome: &BatchOpOutcome,
    p: &Progress,
) {
    if !outcome.error.is_empty() {
        p.cleanup(op.path(side), Err(anyhow::anyhow!("{}", outcome.error)));
    }
    let Some(old) = op.sides[side].as_ref().filter(|s| !s.dir) else {
        return;
    };
    if !retain_versions(plan, op.pair) {
        return;
    }
    let rel = op.path(side);
    let result = (|| -> Result<()> {
        let receipt = outcome.archive.as_ref().context("缺少远程存档确认")?;
        ensure!(
            receipt.offset < 3600 && old.hash.is_none_or(|h| h == receipt.hash),
            "远程存档确认不匹配"
        );
        let offset = chrono::Duration::seconds(receipt.offset.into());
        let tag = (plan.at.naive_local() + offset)
            .format("%Y-%m-%d %H%M%S")
            .to_string();
        let path = versions::remote_archive(rel, plan.job.protection_for(op.pair).style, &tag)?;
        let mut saved = old.clone();
        saved.hash = Some(receipt.hash);
        saved.extra_mut().archived_utc = Some((plan.at + offset).timestamp());
        plan.pairs[op.pair]
            .server(side)
            .unwrap()
            .archived
            .lock_ok()
            .push((path, saved));
        Ok(())
    })();
    p.cleanup(rel, result);
}

fn timestamp_tag(at: crate::paths::Instant) -> String {
    at.format("%Y-%m-%d %H%M%S").to_string()
}

/// Batch preflight validation for a Peer pair: validate remote metadata and content together
/// while validating local entries in parallel with rayon.
/// Returns `Ok(Some(mismatched_indices))` if handled (empty = all valid; non-empty = only those
/// specific indices need per-row `file_step` retry/skip), or `Ok(None)` to fall back to full
/// per-row validation (non-Peer pair or symlink row).
pub(super) fn peer_preflight(
    plan: &Plan,
    group: &[&Row],
    p: &Progress,
    names: bool,
) -> Result<Option<Vec<usize>>> {
    let Some(first) = group.first() else {
        return Ok(None);
    };
    let state = &plan.pairs[first.pair];
    if !pair_has_peer(state) {
        return Ok(None);
    }
    // If the opposite side is a non-Peer Remote (FTP/SFTP/Drive/MTP), fall back to standard preflight.
    if [0, 1]
        .into_iter()
        .any(|s| state.server(s).is_some_and(|r| r.peer.is_none()))
    {
        return Ok(None);
    }

    let limit = if wide_windows(state) {
        MAX_VALIDATE_ITEMS
    } else {
        8192
    };
    let mut all_bad = Vec::new();
    let mut base = 0usize;
    let mut rest = group;
    while !rest.is_empty() {
        // Limit aggregate path bytes as well as row count for very deep trees.
        let mut bytes = 0;
        let mut items = 0;
        let count = rest
            .iter()
            .take(limit)
            .take_while(|row| {
                bytes += row.path(0).as_os_str().len() + row.path(1).as_os_str().len();
                items += 1 + usize::from(row.diff == Diff::Moved);
                items <= limit && bytes <= 4 * 1024 * 1024
            })
            .count()
            .max(1);
        let (window, tail) = rest.split_at(count);
        rest = tail;
        let Some(bad) = validate_window_detail(plan, state, window, p, false, names)? else {
            return Ok(None);
        };
        all_bad.extend(bad.into_iter().map(|i| base + i));
        base += count;
    }
    Ok(Some(all_bad))
}

fn validate_window(
    plan: &Plan,
    state: &PairState,
    group: &[&Row],
    p: &Progress,
    remote_only: bool,
    names: bool,
) -> Result<bool> {
    Ok(matches!(
        validate_window_detail(plan, state, group, p, remote_only, names)?,
        Some(bad) if bad.is_empty()
    ))
}

fn validate_window_detail(
    plan: &Plan,
    state: &PairState,
    group: &[&Row],
    p: &Progress,
    remote_only: bool,
    names: bool,
) -> Result<Option<Vec<usize>>> {
    if !remote_only
        && [0, 1]
            .into_iter()
            .any(|s| state.server(s).is_some_and(|r| r.peer.is_none()))
    {
        return Ok(None);
    }
    let allow_partial = p.can_prompt()
        || plan.job.continue_on_error
        || plan.job.copy_locked
        || plan.job.retry_count > 0;
    // Bound transient path copies, expected metadata and the parent cache together.
    let mut remote_reqs: [Vec<ValidateItemReq>; 2] = [Vec::new(), Vec::new()];
    let mut local_checks: Vec<(usize, usize, &Row)> = Vec::new();

    for (idx, row) in group.iter().enumerate() {
        if row.follows_links() {
            return Ok(None);
        }
        for side in 0..2 {
            if state.server(side).is_some_and(|s| s.peer.is_some()) {
                let mut item = remote::peer::validate_item(
                    idx as u32,
                    row.path(side),
                    row.sides[side].as_ref(),
                )?;
                // A post-download source check follows a digest-checked read.
                if remote_only {
                    item.expected_hash = None;
                }
                remote_reqs[side].push(item);
                if row.diff == Diff::Moved {
                    // A rename also requires the opposite name to still be absent.
                    remote_reqs[side].push(ValidateItemReq {
                        op_id: idx as u32,
                        rel_path: rel_to_wire(row.path(1 - side))?,
                        ..Default::default()
                    });
                }
            } else if !remote_only && state.server(side).is_none() {
                local_checks.push((idx, side, *row));
            }
        }
    }

    let parents = if !remote_only {
        Some(CheckedParents::prepare_rows(&plan.pairs, group, p)?)
    } else {
        None
    };

    let (remote_res, local_res) = rayon::join(
        || -> Result<Vec<usize>> {
            let mut bad = Vec::new();
            for (side, reqs) in remote_reqs.into_iter().enumerate() {
                if reqs.is_empty() {
                    continue;
                }
                let peer = state.server(side).unwrap().peer.as_ref().unwrap();
                let sess = peer.session()?;
                p.check()?;
                // Keep a bounded amount of I/O in the metadata request.
                // Larger content checks use the streamed RPC.
                let mut budget = if sess.long_link() { 1024 } else { 128 } * 1024 * 1024u64;
                let mut deferred = Vec::new();
                let mut request = BatchValidateReq {
                    root_path: peer.root_wire.clone(),
                    items: reqs,
                };
                for item in &mut request.items {
                    if item.expected_hash.is_some() {
                        if !item.seconds_only && !item.expect_symlink && item.expect_size <= budget
                        {
                            budget -= item.expect_size;
                        } else {
                            item.expected_hash = None;
                            deferred.push(HashItemReq {
                                expected_file_id: item.expected_file_id,
                                item_id: item.op_id,
                                rel_path: item.rel_path.clone(),
                                expected_size: item.expect_size,
                                expected_mtime_sec: item.expect_mtime_sec,
                                expected_mtime_nsec: item.expect_mtime_nsec,
                            });
                        }
                    }
                }
                let resp = sess.batch_validate(&request, names)?;
                if !resp.mismatches.is_empty() {
                    if !allow_partial {
                        let m = &resp.mismatches[0];
                        let path = group
                            .get(m.op_id as usize)
                            .map(|r| r.rel.display().to_string())
                            .unwrap_or_default();
                        bail!("{}：{path}", m.reason);
                    }
                    for m in &resp.mismatches {
                        bad.push(m.op_id as usize);
                    }
                }
                for items in path_chunks(&deferred, 4096, |i| i.rel_path.len()) {
                    for h in sess.batch_hash(
                        &BatchHashReq {
                            root_path: peer.root_wire.clone(),
                            items: items.to_vec(),
                            dual_hash: false,
                        },
                        p,
                    )? {
                        let idx = h.item_id as usize;
                        let row = group[idx];
                        let ok = h.ok
                            && row.sides[side].as_ref().and_then(|s| s.hash) == Some(h.xxh3_128);
                        if !ok {
                            if !allow_partial {
                                bail!(
                                    "远程文件内容已改变或无法读取，请重新比较：{} {}",
                                    row.path(side).display(),
                                    h.error
                                );
                            }
                            bad.push(idx);
                        }
                    }
                }
            }
            Ok(bad)
        },
        || -> Result<Vec<usize>> {
            if !allow_partial {
                local_checks.par_iter().try_for_each(|(_, side, row)| {
                    p.check()?;
                    Plan::validate_side_with_parents(row, state, *side, p, true, parents.as_ref())?;
                    if row.diff == Diff::Moved {
                        validate_preview(
                            &state.roots[*side],
                            row.path(1 - *side),
                            None,
                            p,
                            false,
                            state.policy.buffer,
                        )?;
                        ensure!(
                            moves::single_link(state, *side, row.path(*side))?,
                            "移动前文件链接数量已改变"
                        );
                    }
                    Ok(())
                })?;
                return Ok(Vec::new());
            }
            let local_bad = std::sync::Mutex::new(Vec::new());
            local_checks
                .par_iter()
                .try_for_each(|(idx, side, row)| -> Result<()> {
                    p.check()?;
                    let ok = (|| -> Result<()> {
                        Plan::validate_side_with_parents(
                            row,
                            state,
                            *side,
                            p,
                            true,
                            parents.as_ref(),
                        )?;
                        if row.diff == Diff::Moved {
                            validate_preview(
                                &state.roots[*side],
                                row.path(1 - *side),
                                None,
                                p,
                                false,
                                state.policy.buffer,
                            )?;
                            ensure!(
                                moves::single_link(state, *side, row.path(*side))?,
                                "移动前文件链接数量已改变"
                            );
                        }
                        Ok(())
                    })();
                    if ok.is_err() {
                        p.check()?;
                        local_bad
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push(*idx);
                    }
                    Ok(())
                })?;
            Ok(local_bad.into_inner().unwrap_or_else(|e| e.into_inner()))
        },
    );

    // If a transport/session error happened on the remote side when interactive/resilient,
    // fall back to full per-file path (unless cancelled).
    if (remote_res.is_err() || local_res.is_err()) && allow_partial {
        p.check()?;
        return Ok(None);
    }
    let mut bad = remote_res?;
    bad.extend(local_res?);
    bad.sort_unstable();
    bad.dedup();
    Ok(Some(bad))
}

fn is_prompting(plan: &Plan, p: &Progress) -> bool {
    p.can_prompt() && !plan.job.continue_on_error
}

fn is_fatal_peer_err(msg: &str) -> bool {
    sfs_peer::platform::fatal_error_prefix(msg).is_some()
}

fn has_fatal_peer_marker(s: &str) -> bool {
    is_fatal_peer_err(s)
        || s.contains("ERR_DISK_FULL:")
        || s.contains("ERR_READ_ONLY:")
        || s.contains("ERR_LOCK:")
        || s.contains("ERR_CANCELLED:")
        || s.contains("ERR_AUTH:")
        || s.contains("(ERR_DISK_FULL)")
        || s.contains("(ERR_READ_ONLY)")
        || s.contains("(ERR_LOCK)")
        || s.contains("(ERR_AUTH)")
}

fn is_lock_lost_err(err: &anyhow::Error) -> bool {
    let msg = format!("{err:#}");
    msg.contains("ERR_LOCK:") || msg.contains("(ERR_LOCK)")
}

fn is_fatal_batch_err(err: &anyhow::Error) -> bool {
    if sfs_peer::platform::is_disk_full_error(err) || FlushFailure::matches(err) {
        return true;
    }
    let msg = format!("{err:#}");
    if has_fatal_peer_marker(&msg) || msg.contains("无法确认提交后的文件状态") {
        return true;
    }
    err.chain().any(|c| has_fatal_peer_marker(&c.to_string()))
}

fn should_abort_batch_err(
    plan: &Plan,
    p: &Progress,
    err: &anyhow::Error,
    commit_failed: bool,
) -> bool {
    if format!("{err:#}").contains("无法确认提交后的文件状态") {
        return true;
    }
    if FlushFailure::matches(err) || commit_failed {
        return true;
    }
    !is_prompting(plan, p) && is_fatal_batch_err(err)
}

fn invalidate_pair_locks(state: &PairState) {
    for side in 0..2 {
        if let Some(peer) = state.server(side).and_then(|s| s.peer.as_ref()) {
            peer.invalidate_lock();
        }
    }
}

/// Chunked peer-side validation bounded by `MAX_VALIDATE_ITEMS` & 4 MiB path bytes, with
/// inline `expected_hash` byte budget and `seconds_only` deferral to streamed `batch_hash`.
fn validate_peer_items_chunked(
    peer: &remote::peer::PeerRemote,
    sess: &crate::peer::client::PeerSession,
    items: Vec<ValidateItemReq>,
    p: &Progress,
) -> Result<()> {
    let mut rest = items.as_slice();
    while !rest.is_empty() {
        p.check()?;
        let mut bytes = 0usize;
        let count = rest
            .iter()
            .take(MAX_VALIDATE_ITEMS)
            .take_while(|it| {
                bytes += it.rel_path.len() + 64;
                bytes <= 4 * 1024 * 1024
            })
            .count()
            .max(1);
        let (chunk, tail) = rest.split_at(count);
        rest = tail;

        let mut budget = if sess.long_link() { 1024 } else { 128 } * 1024 * 1024u64;
        let mut deferred = Vec::new();
        let mut expected_hashes: HashMap<u32, [u8; 16]> = HashMap::new();
        let mut req_items = chunk.to_vec();
        for item in &mut req_items {
            if let Some(h) = item.expected_hash {
                if !item.seconds_only && !item.expect_symlink && item.expect_size <= budget {
                    budget -= item.expect_size;
                } else {
                    item.expected_hash = None;
                    expected_hashes.insert(item.op_id, h);
                    deferred.push(HashItemReq {
                        expected_file_id: item.expected_file_id,
                        item_id: item.op_id,
                        rel_path: item.rel_path.clone(),
                        expected_size: item.expect_size,
                        expected_mtime_sec: item.expect_mtime_sec,
                        expected_mtime_nsec: item.expect_mtime_nsec,
                    });
                }
            }
        }
        let resp = sess.batch_validate(
            &BatchValidateReq {
                root_path: peer.root_wire.clone(),
                items: req_items,
            },
            false,
        )?;
        if let Some(m) = resp.mismatches.first() {
            bail!("{}", m.reason);
        }
        for hchunk in path_chunks(&deferred, 4096, |i| i.rel_path.len()) {
            for h in sess.batch_hash(
                &BatchHashReq {
                    root_path: peer.root_wire.clone(),
                    items: hchunk.to_vec(),
                    dual_hash: false,
                },
                p,
            )? {
                ensure!(
                    h.ok && expected_hashes.get(&h.item_id) == Some(&h.xxh3_128),
                    "远程文件内容已改变或无法读取：{}",
                    h.error
                );
            }
        }
    }
    Ok(())
}

/// RAII progress guard for staged-but-uncommitted downloads in `get_large`:
/// ensures any dropped `Staged` that never reached `op.finish` cleanly rolls back
/// `p.bytes` (and `p.verified` if `verify`) so fallback never double-counts progress.
struct UncommittedStaged<'a> {
    idx: usize,
    tmp: Option<Staged>,
    size: u64,
    verify: bool,
    p: &'a Progress,
}

impl<'a> UncommittedStaged<'a> {
    fn new(idx: usize, tmp: Staged, size: u64, verify: bool, p: &'a Progress) -> Self {
        Self {
            idx,
            tmp: Some(tmp),
            size,
            verify,
            p,
        }
    }

    fn take_staged(&mut self) -> Staged {
        self.tmp.take().expect("staged taken once")
    }

    fn disarm(&mut self) {
        self.size = 0;
    }
}

impl Drop for UncommittedStaged<'_> {
    fn drop(&mut self) {
        if self.size > 0 {
            atomic_saturating_sub(&self.p.bytes, self.size);
            if self.verify {
                atomic_saturating_sub(&self.p.verified, self.size);
            }
        }
    }
}

// Bound JSON control frames even with deep paths and escaping.
fn path_chunks<T>(
    mut items: &[T],
    limit: usize,
    len: impl Fn(&T) -> usize,
) -> impl Iterator<Item = &[T]> {
    std::iter::from_fn(move || {
        if items.is_empty() {
            return None;
        }
        let mut bytes = 0usize;
        let n = items
            .iter()
            .take(limit)
            .take_while(|item| {
                bytes += len(item);
                bytes <= 2 * 1024 * 1024
            })
            .count()
            .max(1);
        let (batch, rest) = items.split_at(n);
        items = rest;
        Some(batch)
    })
}

/// Recheck remote source directories together just before local creation.
/// The normal path still validates each destination and handles any retries.
pub(super) fn check_download_dirs(
    plan: &Plan,
    group: &[Operation<'_>],
    p: &Progress,
) -> Result<bool> {
    if group.len() < 2 || plan.copy_destination.is_some() {
        return Ok(false);
    }
    let state = &plan.pairs[group[0].pair];
    if !pair_has_peer(state) {
        return Ok(false);
    }
    let mut active_rows = Vec::with_capacity(group.len());
    for op in group {
        if plan.skipped_copy(p, op) {
            continue;
        }
        let ok = op.independent_copy()
            && op.action.target().is_some_and(|t| {
                state.server(t).is_none()
                    && op.sides[t].is_none()
                    && state.server(1 - t).is_some_and(|s| s.peer.is_some())
            });
        if !ok {
            return Ok(false);
        }
        active_rows.push(op.row);
    }
    if active_rows.len() < 2 {
        return Ok(false);
    }
    for chunk in active_rows.chunks(4096) {
        if !validate_window(plan, state, chunk, p, true, false)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Create peer directories in depth order.
pub(super) fn peer_batch_dirs(plan: &Plan, group: &[Operation<'_>], p: &Progress) -> Result<bool> {
    if plan.copy_destination.is_some() {
        return Ok(false);
    }
    let Some(first) = group.first() else {
        return Ok(false);
    };
    let state = &plan.pairs[first.pair];
    if !pair_has_peer(state) {
        return Ok(false);
    }

    // Group directories by target side (0 or 1); only batch sides backed by Peer.
    let mut by_side: [Vec<(usize, String)>; 2] = [Vec::new(), Vec::new()];
    for (idx, op) in group.iter().enumerate() {
        if plan.skipped_copy(p, op) {
            continue;
        }
        let Some(t) = op.action.target() else {
            return Ok(false);
        };
        if state.server(t).and_then(|s| s.peer.as_ref()).is_none()
            || state.server(1 - t).is_some_and(|s| s.peer.is_none())
            || op.sides[t].is_some()
            || !op.independent_copy()
        {
            return Ok(false);
        }
        by_side[t].push((idx, rel_to_wire(op.path(t))?));
    }

    let allow_fallback = p.can_prompt() || plan.job.continue_on_error || plan.job.retry_count > 0;
    for (side, dirs) in by_side.iter().enumerate() {
        if dirs.is_empty() {
            continue;
        }
        let peer = state.server(side).unwrap().peer.as_ref().unwrap();
        state.server(side).unwrap().check_writer()?;
        let sess = peer.session()?;
        let src_is_peer = state.server(1 - side).is_some_and(|s| s.peer.is_some());
        // A failed parent must gate descendants until the user has responded.
        // The peer stops the ordered list at the first failed parent.
        for chunk in path_chunks(dirs, 4096, |d| d.1.len()) {
            p.check()?;
            if src_is_peer {
                let rows: Vec<_> = chunk.iter().map(|(i, _)| group[*i].row).collect();
                if !validate_window(plan, state, &rows, p, true, false)? {
                    return Ok(false);
                }
            } else {
                let source_check = chunk
                    .par_iter()
                    .try_for_each(|(i, _)| group[*i].validate_side(state, 1 - side, p, false));
                if source_check.is_err() && allow_fallback {
                    p.check()?;
                    return Ok(false);
                }
                source_check?;
            }
            let rel_dirs: Vec<(u32, String)> =
                chunk.iter().map(|(i, s)| (*i as u32, s.clone())).collect();
            let outcomes = match sess.batch_mkdir(&BatchMkdirReq {
                require_absent: true,
                continue_on_error: false,
                root_path: peer.root_wire.clone(),
                rel_dirs,
            }) {
                Ok(v) => v,
                Err(e) => {
                    if is_lock_lost_err(&e) {
                        peer.invalidate_lock();
                        p.lock_lost.store(true, Relaxed);
                    }
                    return Err(e);
                }
            };
            for o in outcomes.iter().filter(|o| o.ok) {
                group[o.op_id as usize].finish(p, None);
            }
            if let Some(failed) = outcomes.iter().find(|o| !o.ok) {
                if failed.error.starts_with("ERR_LOCK:") || failed.error.contains("(ERR_LOCK)") {
                    peer.invalidate_lock();
                    p.lock_lost.store(true, Relaxed);
                    bail!("创建远程目录失败：{}", failed.error);
                }
                if is_fatal_peer_err(&failed.error) && !is_prompting(plan, p) {
                    bail!("创建远程目录失败：{}", failed.error);
                }
                if allow_fallback {
                    return Ok(false);
                }
                bail!("创建远程目录失败：{}", failed.error);
            }
        }
    }
    Ok(true)
}

/// Overlap large-file handshakes, transfers and verification with small
/// streams. Never exceed the volume limit or starve the small-file workers.
fn run_mixed(
    limit: usize,
    small: usize,
    large: usize,
    background: bool,
    p: &Progress,
    streams: impl FnOnce(BatchLanes, &dyn sfs_peer::host::TransferProgress) -> Result<()>,
    assets: impl FnOnce(usize, usize, &dyn sfs_peer::host::TransferProgress) -> Result<()> + Send,
) -> Result<()> {
    if large == 0 {
        return streams(BatchLanes::only(limit), p);
    }
    let reserved = small.min(if large < limit {
        1
    } else {
        (limit / 3).max(1).min(limit - 1)
    });
    let width = large.min(limit - reserved);
    let slots = small.min(limit - width);
    if slots == 0 {
        let pool = crate::storage::build_pool(width, background, "peer-asset")
            .context("创建大文件传输线程池失败")?;
        pool.install(|| assets(width, width + slots, p))?;
        return if small == 0 {
            Ok(())
        } else {
            streams(BatchLanes::only(limit), p)
        };
    }
    let group_failed = std::sync::atomic::AtomicBool::new(false);
    let first_err: std::sync::Mutex<Option<anyhow::Error>> = std::sync::Mutex::new(None);
    let res = std::thread::scope(|scope| {
        let failed = &group_failed;
        let root_err = &first_err;
        let job = std::thread::Builder::new()
            .name("peer-assets".into())
            .spawn_scoped(scope, move || -> Result<()> {
                let gp = sfs_peer::host::GroupAbortProgress::new(p, failed);
                let pool = crate::storage::build_pool(width, background, "peer-asset")
                    .context("创建大文件传输线程池失败")?;
                let r = pool.install(|| assets(width, width + slots, &gp));
                if let Err(e) = r {
                    if !failed.swap(true, std::sync::atomic::Ordering::AcqRel) {
                        *root_err.lock().unwrap_or_else(|e| e.into_inner()) = Some(e);
                    }
                    return Err(anyhow::anyhow!("并行大文件传输中断"));
                }
                Ok(())
            })?;
        let gp_small = sfs_peer::host::GroupAbortProgress::new(p, &group_failed);
        let result = streams(
            BatchLanes {
                limit: slots,
                other: width,
            },
            &gp_small,
        );
        if let Err(e) = result {
            if !group_failed.swap(true, std::sync::atomic::Ordering::AcqRel) {
                *first_err.lock().unwrap_or_else(|e| e.into_inner()) = Some(e);
            }
            let _ = job.join();
            return Err(anyhow::anyhow!("并行小文件传输中断"));
        }
        job.join()
            .map_err(|_| anyhow::anyhow!("大文件传输线程中断"))??;
        Ok(())
    });
    if let Some(err) = first_err.into_inner().unwrap_or_else(|e| e.into_inner()) {
        return Err(err);
    }
    res
}

/// High-throughput Peer file transfer wave:
/// - BatchMove for peer-side moves/renames
/// - Zero-RTT pipelined uploads for Local -> Peer small files
/// - Zero-RTT pipelined downloads for Peer -> Local small files
/// - Parallel dedicated-lane `PutFile` (adaptive LZ4 + DeltaPatch + resume) for Local -> Peer large files
///
/// Return indices requiring individual handling, such as symbolic links.
pub(super) fn peer_batch_files(
    plan: &Plan,
    group: &[Operation<'_>],
    commit: &Commit<'_>,
    p: &Progress,
) -> Result<Option<Vec<usize>>> {
    if plan.copy_destination.is_some()
        || group.is_empty()
        || !pair_has_peer(&plan.pairs[group[0].pair])
    {
        return Ok(None);
    }
    let interactive = p.can_prompt() || plan.job.continue_on_error;
    let mut fallback = Vec::new();
    // Bound temporary path copies and operation descriptors by memory.
    // File size and the number of files do not set stream boundaries.
    let mut base = 0;
    while base < group.len() {
        let mut metadata = 0usize;
        let count = group[base..]
            .iter()
            .take_while(|op| {
                metadata += std::mem::size_of::<UploadFile>()
                    + op.path(0).as_os_str().len()
                    + op.path(1).as_os_str().len();
                metadata <= MAX_FRAME_LEN
            })
            .count()
            .max(1);
        let window = &group[base..base + count];
        p.check()?;
        match transfer_window(plan, window, commit, p, interactive) {
            Ok(indices) => fallback.extend(indices.into_iter().map(|i| base + i)),
            Err(e) => {
                if is_lock_lost_err(&e) {
                    invalidate_pair_locks(&plan.pairs[window[0].pair]);
                    p.lock_lost.store(true, Relaxed);
                    return Err(e);
                }
                if should_abort_batch_err(plan, p, &e, commit.failed()) {
                    return Err(e);
                }
                if !((interactive || plan.job.copy_locked || plan.job.retry_count > 0)
                    && !p.cancel.load(Relaxed)
                    && !p.lock_lost.load(Relaxed))
                {
                    return Err(e);
                }
                // Never replay confirmed writes. Verify locks and anchors unconditionally so
                // a lost local/vault/remote lock can never fall through to `transfer_file`,
                // and require intact destinations before offering Retry/Skip.
                let state = &plan.pairs[window[0].pair];
                if let Err(lock_err) = commit
                    .writers
                    .verify()
                    .and_then(|()| commit.archives.verify())
                {
                    p.lock_lost.store(true, Relaxed);
                    return Err(lock_err);
                }
                let mut touched_remote_sides = [false; 2];
                for op in window {
                    if op.completed.get().is_none()
                        && let Some(t) = op.action.target()
                        && state.server(t).is_some()
                    {
                        touched_remote_sides[t] = true;
                    }
                }
                for (side, touched) in touched_remote_sides.into_iter().enumerate() {
                    if touched
                        && let Some(srv) = state.server(side)
                        && let Err(lock_err) = srv.check_writer()
                    {
                        p.lock_lost.store(true, Relaxed);
                        return Err(lock_err);
                    }
                }
                for anchor in &state.anchors {
                    anchor.verify_local()?;
                    if let Some(peer) = anchor.server.as_ref().and_then(|s| s.peer.as_ref()) {
                        peer.check_root()?;
                    }
                }
                if window
                    .iter()
                    .any(|op| op.partial.load(Relaxed) && op.completed.get().is_none())
                {
                    return Err(e);
                }
                // Batch-validate remaining replacement destinations in chunked RTTs per Peer side
                // (bounded by MAX_VALIDATE_ITEMS + hash byte budget) plus parallel local checks!
                let mut remote_dst_reqs: [Vec<ValidateItemReq>; 2] = [Vec::new(), Vec::new()];
                let mut local_dst_ops: Vec<(usize, &Operation<'_>)> = Vec::new();
                for (widx, op) in window.iter().enumerate() {
                    if op.completed.get().is_some() {
                        continue;
                    }
                    if let Some(t) = op.action.target()
                        && op.sides[t].is_some()
                        && op.independent_copy()
                    {
                        if let Some(srv) = state.server(t) {
                            srv.check_writer()?;
                            if srv.peer.is_some() {
                                remote_dst_reqs[t].push(remote::peer::validate_item(
                                    widx as u32,
                                    op.path(t),
                                    op.sides[t].as_ref(),
                                )?);
                            } else if let Err(changed) = op.validate_side(state, t, p, true) {
                                return Err(e)
                                    .context(format!("无法确认提交后的文件状态：{changed:#}"));
                            }
                        } else {
                            local_dst_ops.push((t, op));
                        }
                    }
                }
                for (side, reqs) in remote_dst_reqs.into_iter().enumerate() {
                    if reqs.is_empty() {
                        continue;
                    }
                    let peer = state.server(side).unwrap().peer.as_ref().unwrap();
                    let sess = peer.session()?;
                    if let Err(ce) = validate_peer_items_chunked(peer, &sess, reqs, p) {
                        return Err(e).context(format!("无法确认提交后的文件状态：{ce:#}"));
                    }
                }
                if let Err(changed) = local_dst_ops
                    .par_iter()
                    .try_for_each(|(t, op)| op.validate_side(state, *t, p, true))
                {
                    return Err(e).context(format!("无法确认提交后的文件状态：{changed:#}"));
                }
                fallback
                    .extend((base..base + count).filter(|&i| group[i].completed.get().is_none()));
                if is_fatal_batch_err(&e) {
                    fallback.extend(
                        (base + count..group.len()).filter(|&i| group[i].completed.get().is_none()),
                    );
                    break;
                }
            }
        }
        base += count;
    }
    Ok(Some(fallback))
}

fn transfer_window(
    plan: &Plan,
    group: &[Operation<'_>],
    commit: &Commit<'_>,
    p: &Progress,
    interactive: bool,
) -> Result<Vec<usize>> {
    let pair_idx = group[0].pair;
    let state = &plan.pairs[pair_idx];
    let rule = plan.job.protection_for(pair_idx);
    let tag = timestamp_tag(plan.at);
    let mut unhandled = Vec::new();
    // Whenever `continue_on_error` is enabled (in CLI OR Desktop GUI, where `decisions.rs`
    // auto-skips without prompting), stream healthy files at full pipelined speed and route ONLY
    // individual failing files back to `unhandled` for Desktop error reporting/logging.
    let resilient = plan.job.continue_on_error;
    let resilient_failed: std::sync::Mutex<Vec<usize>> = std::sync::Mutex::new(Vec::new());

    let retain = retain_versions(plan, pair_idx);
    // Classify every operation in `group`
    let mut peer_moves: [Vec<BatchMoveItem>; 2] = [Vec::new(), Vec::new()];
    let mut local_moves: [Vec<usize>; 2] = [Vec::new(), Vec::new()];
    // Each replacement has its own expected destination. New files in the
    // same stream still use no-clobber publication.
    let mut put_small: [Vec<UploadFile>; 2] = [Vec::new(), Vec::new()];
    let mut get_large: [Vec<usize>; 2] = [Vec::new(), Vec::new()];
    let mut put_large: [Vec<usize>; 2] = [Vec::new(), Vec::new()];
    let mut get_small: [Vec<(u32, String, u64, u64)>; 2] = [Vec::new(), Vec::new()];

    for (idx, op) in group.iter().enumerate() {
        let Some(t) = op.action.target() else {
            unhandled.push(idx);
            continue;
        };
        let src = 1 - t;
        if plan.skipped_copy(p, op) {
            continue;
        }
        let replacing = op.sides[t].is_some();
        // Local downloads use Plan::publish, including its archive and
        // rollback handling. Remote versions need a receiver with that layout.
        let needs_archive = replacing
            && (commit.archives.external(op)
                || (state.server(t).is_some()
                    && rule.deletion == Deletion::Versions
                    && !rule.folder.is_empty()));
        let needs_prompt = interactive && !op.independent_copy() && op.diff != Diff::Moved;
        if needs_prompt
            || needs_archive
            || op.follows_links()
            || op.changes_name()
            || op.sides.iter().flatten().any(|s| s.extra().link.is_some())
        {
            unhandled.push(idx);
            continue;
        }
        let dst_is_peer = state.server(t).is_some_and(|s| s.peer.is_some());
        let src_is_peer = state.server(src).is_some_and(|s| s.peer.is_some());
        let dst_is_local = state.server(t).is_none();
        let src_is_local = state.server(src).is_none();

        if op.moves_only() {
            if !op.is_dir() && p.decisions.failed.load(Relaxed) {
                continue;
            }
            if dst_is_peer && (src_is_local || src_is_peer) {
                let from = rel_to_wire(op.path(t))?;
                let to = if op.diff == Diff::Rename {
                    let parent = op.path(t).parent().unwrap_or(Path::new(""));
                    let leaf = op.path(src).file_name().context("缺少目标文件名")?;
                    rel_to_wire(&parent.join(leaf))?
                } else {
                    rel_to_wire(op.path(src))?
                };
                peer_moves[t].push(BatchMoveItem {
                    expected: op.sides[t]
                        .as_ref()
                        .filter(|s| !s.dir)
                        .map(FileExpectation::from),
                    op_id: idx as u32,
                    from_rel: from,
                    to_rel: to,
                    is_dir: op.is_dir(),
                });
            } else if dst_is_local && src_is_peer && op.diff == Diff::Moved {
                local_moves[t].push(idx);
            } else {
                unhandled.push(idx);
            }
            continue;
        }

        let Some(src_stamp) = op.sides[src].as_ref() else {
            unhandled.push(idx);
            continue;
        };

        if dst_is_peer && src_is_local {
            // Local -> Peer upload
            let rel_wire = rel_to_wire(op.path(t))?;
            if src_stamp.size <= SMALL_FILE_THRESHOLD {
                let abs = op.physical(state, src, false);
                let file = UploadFile {
                    op_id: idx as u32,
                    rel: rel_wire,
                    path: abs,
                    staged: false,
                    source: src_stamp.into(),
                    target: op.sides[t].as_ref().map(FileExpectation::from),
                };
                put_small[t].push(file);
            } else {
                put_large[t].push(idx);
            }
        } else if src_is_peer && dst_is_local {
            // Peer -> Local download
            if src_stamp.size <= SMALL_FILE_THRESHOLD {
                let rel_wire = rel_to_wire(op.path(src))?;
                get_small[src].push((
                    idx as u32,
                    rel_wire,
                    src_stamp.size,
                    src_stamp.file_id.map_or(0, |v| v.get()),
                ));
            } else {
                get_large[src].push(idx);
            }
        } else {
            // Peer <-> Peer or Peer <-> non-Peer Remote (SFTP/FTP/Drive/MTP)
            unhandled.push(idx);
        }
    }

    for (target_side, indices) in local_moves.iter().enumerate() {
        for chunk in indices.chunks(1024) {
            if p.decisions.failed.load(Relaxed) {
                break;
            }
            let rows: Vec<_> = chunk.iter().map(|&i| group[i].row).collect();
            ensure!(
                validate_window(plan, state, &rows, p, false, true)?,
                "移动前文件已改变，请重新比较"
            );
            let root = &state.roots[target_side];
            for &i in chunk {
                p.check()?;
                if p.decisions.failed.load(Relaxed) {
                    break;
                }
                let op = &group[i];
                let to = op.path(1 - target_side);
                check_parents(root, to, true)?;
                op.validate_side(state, target_side, p, false)?;
                let from_path = root.join(op.path(target_side));
                let to_path = root.join(to);
                commit.note_if_untrusted_path(&from_path);
                commit.note_if_untrusted_path(&to_path);
                moves::rename(&from_path, &to_path)?;
                op.finish(p, None);
            }
        }
    }

    for (target_side, moves) in peer_moves.iter().enumerate() {
        if moves.is_empty() || p.decisions.failed.load(Relaxed) {
            continue;
        }
        let server = state.server(target_side).unwrap();
        let peer = server.peer.as_ref().unwrap();
        server.check_writer()?;
        let sess = peer.session()?;
        for chunk in path_chunks(moves, 4096, |m| m.from_rel.len() + m.to_rel.len()) {
            p.check()?;
            if p.decisions.failed.load(Relaxed) {
                break;
            }
            let rows: Vec<_> = chunk.iter().map(|m| group[m.op_id as usize].row).collect();
            ensure!(
                validate_window(plan, state, &rows, p, false, true)?,
                "移动前文件已改变，请重新比较"
            );
            let outcomes = sess.batch_move(&BatchMoveReq {
                root_path: peer.root_wire.clone(),
                items: chunk.to_vec(),
            })?;
            for o in outcomes.iter().filter(|o| o.ok) {
                let op = &group[o.op_id as usize];
                op.finish(
                    p,
                    Some(Published::from_peer(
                        o.published_mtime_sec,
                        o.published_mtime_nsec,
                        std::num::NonZeroU64::new(o.published_file_id),
                    )),
                );
            }
            if let Some(failed) = outcomes.iter().find(|o| !o.ok) {
                if failed.error.starts_with("ERR_LOCK:") || failed.error.contains("(ERR_LOCK)") {
                    peer.invalidate_lock();
                    p.lock_lost.store(true, Relaxed);
                }
                bail!("远程移动失败：{}", failed.error);
            }
        }
    }

    for (target_side, batch) in put_small.iter_mut().enumerate() {
        let large = &mut put_large[target_side];
        if batch.is_empty() && large.is_empty() {
            continue;
        }
        let src_side = 1 - target_side;
        let server = state.server(target_side).unwrap();
        let rule = plan.target_protection(pair_idx, target_side);
        let peer = server.peer.as_ref().unwrap();
        let sess = peer.session()?;
        let limit = sess.lane_limit(peer.preferred_lanes());
        batch.sort_unstable_by(|a, b| a.rel.cmp(&b.rel));
        large.sort_unstable_by_key(|&idx| {
            std::cmp::Reverse(group[idx].sides[src_side].as_ref().unwrap().size)
        });
        server.check_writer()?;
        run_mixed(
            limit,
            batch.len(),
            large.len(),
            plan.job.background_priority,
            p,
            |lanes, prog| {
                if resilient {
                    let put_abort = std::sync::atomic::AtomicBool::new(false);
                    let fatal_err: std::sync::Mutex<Option<anyhow::Error>> =
                        std::sync::Mutex::new(None);
                    let gp = sfs_peer::host::GroupAbortProgress::new(prog, &put_abort);
                    let res = sess.stream_put_small_files_resilient(
                        &peer.root_wire,
                        batch,
                        plan.job.verify,
                        rule.deletion,
                        &rule.folder,
                        rule.style,
                        &tag,
                        retain,
                        lanes,
                        &gp,
                        &|a| {
                            let op = &group[a.op_id as usize];
                            if a.ok {
                                let pub_info = Published::from_peer(
                                    a.published_mtime_sec,
                                    a.published_mtime_nsec,
                                    std::num::NonZeroU64::new(a.published_file_id),
                                );
                                op.finish(p, Some(pub_info));
                                record_archive(plan, op, target_side, &a, p);
                            } else if is_fatal_peer_err(&a.error) {
                                if a.error.starts_with("ERR_LOCK:")
                                    || a.error.contains("(ERR_LOCK)")
                                {
                                    peer.invalidate_lock();
                                    p.lock_lost.store(true, Relaxed);
                                }
                                let mut slot = fatal_err.lock().unwrap_or_else(|e| e.into_inner());
                                if slot.is_none() {
                                    *slot = Some(anyhow::anyhow!("{}", a.error));
                                }
                                put_abort.store(true, std::sync::atomic::Ordering::Release);
                            } else if !a.skipped && op.sides[target_side].is_some() {
                                // Remote replacement failed after staging/publish attempt:
                                // MUST verify destination intactness via `publication_error`!
                                if let Err(pub_err) = plan.publication_error(
                                    op,
                                    commit.archives,
                                    commit.writers,
                                    p,
                                    anyhow::anyhow!("{}", a.error),
                                ) {
                                    let mut slot =
                                        fatal_err.lock().unwrap_or_else(|e| e.into_inner());
                                    if slot.is_none() {
                                        *slot = Some(pub_err);
                                    }
                                    put_abort.store(true, std::sync::atomic::Ordering::Release);
                                }
                            } else {
                                resilient_failed
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .push(a.op_id as usize);
                            }
                        },
                    );
                    if let Some(err) = fatal_err.into_inner().unwrap_or_else(|e| e.into_inner()) {
                        return Err(err);
                    }
                    return res;
                }
                sess.stream_put_small_files(
                    &peer.root_wire,
                    batch,
                    plan.job.verify,
                    rule.deletion,
                    &rule.folder,
                    rule.style,
                    &tag,
                    retain,
                    lanes,
                    prog,
                    &|a| {
                        if a.ok {
                            let pub_info = Published::from_peer(
                                a.published_mtime_sec,
                                a.published_mtime_nsec,
                                std::num::NonZeroU64::new(a.published_file_id),
                            );
                            let op = &group[a.op_id as usize];
                            op.finish(p, Some(pub_info));
                            record_archive(plan, op, target_side, &a, p);
                        }
                    },
                )
            },
            |width, total, prog| {
                // Partition large files across `width` pipelined v2 lanes so consecutive
                // large files stream back-to-back with ZERO commit/fsync/verify bubbles!
                let mut uploads = Vec::with_capacity(large.len());
                for &idx in large.iter() {
                    let op = &group[idx];
                    let src_stamp = op.sides[src_side].as_ref().unwrap();
                    let src_abs = op.physical(state, src_side, false);
                    let rel_wire = rel_to_wire(op.path(target_side))?;
                    let mut tok_bytes = [0u8; 16];
                    getrandom::fill(&mut tok_bytes)?;
                    let token = format!("{:032x}", u128::from_le_bytes(tok_bytes));
                    uploads.push((
                        idx,
                        UploadFile {
                            op_id: idx as u32,
                            rel: rel_wire,
                            path: src_abs,
                            staged: false,
                            source: src_stamp.into(),
                            target: op.sides[target_side].as_ref().map(FileExpectation::from),
                        },
                        token,
                    ));
                }
                let lane_count = width.min(uploads.len()).max(1);
                let mut buckets: Vec<Vec<(usize, &UploadFile, String)>> =
                    (0..lane_count).map(|_| Vec::new()).collect();
                let mut bucket_loads = vec![0u64; lane_count];
                for (idx, uf, tok) in uploads.iter() {
                    let best = bucket_loads
                        .iter()
                        .enumerate()
                        .min_by_key(|&(_, &load)| load)
                        .map(|(i, _)| i)
                        .unwrap_or(0);
                    buckets[best].push((*idx, uf, tok.clone()));
                    bucket_loads[best] = bucket_loads[best].saturating_add(uf.source.size);
                }
                let group_failed = std::sync::atomic::AtomicBool::new(false);
                let first_group_err: std::sync::Mutex<Option<anyhow::Error>> =
                    std::sync::Mutex::new(None);
                let res = buckets
                    .into_par_iter()
                    .try_for_each(|bucket| -> Result<()> {
                        if bucket.is_empty() {
                            return Ok(());
                        }
                        let gp = sfs_peer::host::GroupAbortProgress::new(prog, &group_failed);
                        sfs_peer::host::TransferProgress::check(&gp)?;
                        state.server(target_side).unwrap().check_writer()?;
                        let slice: Vec<(&UploadFile, String)> = bucket
                            .iter()
                            .map(|(_, uf, tok)| (*uf, tok.clone()))
                            .collect();
                        let record_group_fatal = |err: anyhow::Error| {
                            if is_lock_lost_err(&err) {
                                peer.invalidate_lock();
                                p.lock_lost.store(true, Relaxed);
                            }
                            {
                                let mut slot =
                                    first_group_err.lock().unwrap_or_else(|e| e.into_inner());
                                if slot.is_none() {
                                    *slot = Some(err);
                                }
                            }
                            group_failed.store(true, std::sync::atomic::Ordering::Release);
                        };
                        let mut handle_outcome =
                            |local_idx: usize, outcome: BatchOpOutcome, _: [u8; 16]| {
                                let op_idx = bucket[local_idx].0;
                                let op = &group[op_idx];
                                if outcome.ok {
                                    let pub_info = Published::from_peer(
                                        outcome.published_mtime_sec,
                                        outcome.published_mtime_nsec,
                                        std::num::NonZeroU64::new(outcome.published_file_id),
                                    );
                                    if plan.job.verify {
                                        p.verified.fetch_add(
                                            op.sides[src_side].as_ref().unwrap().size,
                                            Relaxed,
                                        );
                                    }
                                    op.finish(p, Some(pub_info));
                                    record_archive(plan, op, target_side, &outcome, p);
                                } else if resilient && !is_fatal_peer_err(&outcome.error) {
                                    if !outcome.skipped && op.sides[target_side].is_some() {
                                        if let Err(pub_err) = plan.publication_error(
                                            op,
                                            commit.archives,
                                            commit.writers,
                                            p,
                                            anyhow::anyhow!("{}", outcome.error),
                                        ) {
                                            record_group_fatal(pub_err);
                                        }
                                    } else {
                                        resilient_failed
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner())
                                            .push(op_idx);
                                    }
                                } else {
                                    record_group_fatal(anyhow::anyhow!("{}", outcome.error));
                                }
                            };
                        let lane_res = if resilient {
                            sess.put_large_files_pipelined_resilient(
                                &peer.root_wire,
                                &slice,
                                rule.deletion,
                                &rule.folder,
                                rule.style,
                                &tag,
                                retain,
                                total,
                                plan.job.verify,
                                &gp,
                                &mut handle_outcome,
                            )
                        } else {
                            sess.put_large_files_pipelined(
                                &peer.root_wire,
                                &slice,
                                rule.deletion,
                                &rule.folder,
                                rule.style,
                                &tag,
                                retain,
                                total,
                                plan.job.verify,
                                &gp,
                                &mut handle_outcome,
                            )
                        };
                        if let Err(err) = lane_res {
                            record_group_fatal(err);
                            return Err(anyhow::anyhow!("并行大文件传输中断"));
                        }
                        Ok(())
                    });
                if let Some(err) = first_group_err
                    .into_inner()
                    .unwrap_or_else(|e| e.into_inner())
                {
                    return Err(err);
                }
                res
            },
        )?;
    }

    for (src_side, batch) in get_small.iter_mut().enumerate() {
        let large = &mut get_large[src_side];
        if batch.is_empty() && large.is_empty() {
            continue;
        }
        let target_side = 1 - src_side;
        let peer = state.server(src_side).unwrap().peer.as_ref().unwrap();
        let sess = peer.session()?;
        let limit = sess.lane_limit(peer.preferred_lanes());
        batch.sort_unstable_by(|a, b| a.1.cmp(&b.1));
        large.sort_unstable_by_key(|&idx| {
            std::cmp::Reverse(group[idx].sides[src_side].as_ref().unwrap().size)
        });
        run_mixed(
            limit,
            batch.len(),
            large.len(),
            plan.job.background_priority,
            p,
            |lanes, prog| {
                let target_root = &state.roots[target_side];

                // Pre-validate & create local parent directories safely (never following symlinks)
                let cached_epoch = p.wait_epoch();
                let initial_failures = p.decisions.failure_count.load(Acquire);
                let initial_retries = p.retries.load(Acquire);
                let mut created_dirs = std::collections::HashSet::new();
                let mut parents_table = CheckedParents::new(cached_epoch)
                    .with_progress_baseline(initial_failures, initial_retries);
                for (idx, ..) in batch.iter() {
                    let op = &group[*idx as usize];
                    let rel = op.path(target_side);
                    if let Some(par) = rel.parent()
                        && !par.as_os_str().is_empty()
                        && created_dirs.insert(par)
                    {
                        check_parents(target_root, rel, true)?;
                        parents_table.record(target_root, rel, false);
                    }
                }
                if !batch.is_empty() {
                    // Cache the verified root even when all files sit directly under `target_root`.
                    parents_table.record(target_root, Path::new(""), false);
                }
                let parents = std::sync::RwLock::new(
                    (p.wait_epoch() == cached_epoch).then_some(parents_table),
                );
                let invalidate_parents = || {
                    let mut guard = parents.write().unwrap_or_else(|e| e.into_inner());
                    *guard = None;
                };

                let get_abort = std::sync::atomic::AtomicBool::new(false);
                let fatal_err: std::sync::Mutex<Option<anyhow::Error>> =
                    std::sync::Mutex::new(None);
                let consume_small = |input: sfs_peer::client::IncomingFiles| {
                    let mut active = None;
                    let mut last_track = std::time::Instant::now();
                    fs_ops::stage_stream(
                        input,
                        |pf| {
                            p.check()?;
                            if p.wait_epoch() != cached_epoch
                                || p.decisions.failure_count.load(Acquire) != initial_failures
                                || p.retries.load(Acquire) != initial_retries
                            {
                                invalidate_parents();
                            }
                            let op = &group[pf.op_id as usize];
                            let source = op.sides[src_side].as_ref().context("缺少来源文件信息")?;
                            ensure!(
                                source.wire_mtime() == (pf.mtime_sec, pf.mtime_nsec)
                                    && source.hash.is_none_or(|h| h == pf.xxh3_128),
                                "远程来源文件已改变：{}",
                                pf.name
                            );
                            let parent_ok = {
                                let guard = parents.read().unwrap_or_else(|e| e.into_inner());
                                match guard.as_ref().filter(|c| c.is_fresh(p)) {
                                    Some(cache) => cache.check_parents(
                                        target_root,
                                        op.path(target_side),
                                        false,
                                    )?,
                                    None => {
                                        check_parents(target_root, op.path(target_side), false)?
                                    }
                                }
                            };
                            ensure!(parent_ok, "目标父目录已改变");
                            let dst = target_root.join(op.path(target_side));
                            let parent = dst.parent().context("目标缺少父目录")?;
                            Ok(Some((sfs_peer::platform::StageFile::in_dir(parent)?, dst)))
                        },
                        |files| {
                            if active.is_none()
                                || last_track.elapsed() >= std::time::Duration::from_millis(50)
                            {
                                active = Some(p.track_with(|| {
                                    plan.file_task(&group[files[0].file.op_id as usize])
                                }));
                                last_track = std::time::Instant::now();
                            }
                            let replace = files.iter().any(|entry| {
                                group[entry.file.op_id as usize].sides[target_side].is_some()
                            });
                            let is_network = state.policy.network_volume[target_side]
                                || [state.policy.left, state.policy.right][target_side]
                                    == crate::storage::Medium::Network;
                            let force_per_file =
                                plan.job.pairs[pair_idx].local.io.per_file_flush || is_network;
                            #[cfg(target_os = "linux")]
                            let mode = {
                                use std::os::unix::fs::MetadataExt;
                                if commit.failed() {
                                    let mut slot =
                                        fatal_err.lock().unwrap_or_else(|e| e.into_inner());
                                    if slot.is_none() {
                                        *slot = Some(anyhow::Error::new(FlushFailure::new()));
                                    }
                                    get_abort.store(true, std::sync::atomic::Ordering::Release);
                                    return Err(anyhow::anyhow!("卷落盘已失败"));
                                }
                                let mut force_per_file = force_per_file;
                                let mut devs = std::collections::HashSet::new();
                                let mut untrusted = false;
                                for entry in &files {
                                    if let Ok(Some((stage, _))) = &entry.stage {
                                        let dev = stage.metadata().dev();
                                        if commit.has_volume(dev) {
                                            devs.insert(dev);
                                        } else {
                                            untrusted = true;
                                        }
                                    }
                                }
                                if untrusted {
                                    commit.note_untrusted_mount();
                                    force_per_file = true;
                                }
                                if !force_per_file && (plan.job.verify || replace) {
                                    for dev in devs {
                                        if let Err(e) = commit.sync_dev(dev) {
                                            let mut slot =
                                                fatal_err.lock().unwrap_or_else(|e| e.into_inner());
                                            if slot.is_none() {
                                                *slot = Some(e);
                                            }
                                            get_abort
                                                .store(true, std::sync::atomic::Ordering::Release);
                                            return Err(anyhow::anyhow!("批量落盘失败"));
                                        }
                                    }
                                    fs_ops::ReadyFlushMode::PreSyncedTrusted
                                } else if force_per_file {
                                    fs_ops::ReadyFlushMode::PerFile
                                } else {
                                    fs_ops::ReadyFlushMode::Deferred
                                }
                            };
                            #[cfg(not(target_os = "linux"))]
                            let mode = if force_per_file {
                                fs_ops::ReadyFlushMode::PerFile
                            } else if replace {
                                fs_ops::ReadyFlushMode::BatchSync
                            } else {
                                fs_ops::ReadyFlushMode::Deferred
                            };
                            let outcomes = fs_ops::publish_ready_ex(
                                files,
                                plan.job.verify,
                                mode,
                                |pf, tmp, dst| {
                                    let epoch_before = p.wait_epoch();
                                    if epoch_before != cached_epoch
                                        || p.decisions.failure_count.load(Acquire)
                                            != initial_failures
                                        || p.retries.load(Acquire) != initial_retries
                                    {
                                        invalidate_parents();
                                    }
                                    let op = &group[pf.op_id as usize];
                                    {
                                        let guard =
                                            parents.read().unwrap_or_else(|e| e.into_inner());
                                        Plan::validate_side_with_parents(
                                            op,
                                            state,
                                            target_side,
                                            p,
                                            true,
                                            guard.as_ref().filter(|c| c.is_fresh(p)),
                                        )?;
                                    }

                                    p.check()?;
                                    if p.wait_epoch() != epoch_before {
                                        invalidate_parents();
                                        Plan::validate_side_with_parents(
                                            op,
                                            state,
                                            target_side,
                                            p,
                                            true,
                                            None,
                                        )?;
                                    }
                                    if op.sides[target_side].is_some() {
                                        tmp.check()?;
                                    }
                                    // Record the checked stage, never a later
                                    // edit made just after the rename.
                                    let modified = tmp.metadata().modified()?;
                                    #[cfg(windows)]
                                    let fid = file_id::handle(tmp.file());
                                    #[cfg(not(windows))]
                                    let fid = file_id::metadata(tmp.metadata());
                                    if let Err(err) =
                                        plan.publish(op, commit.archives, p, &dst, |overwrite| {
                                            if overwrite {
                                                fs_ops::clear_readonly_windows(&dst);
                                            }
                                            tmp.persist(&dst, overwrite)?;
                                            Ok(())
                                        })
                                    {
                                        invalidate_parents();
                                        if resilient && !is_fatal_batch_err(&err) {
                                            // Route post-stage publication errors through
                                            // `publication_error` so unrolled-back/trashed
                                            // replacements OR lost local/vault locks abort
                                            // immediately instead of being swallowed or retried!
                                            if let Err(pub_err) = plan.publication_error(
                                                op,
                                                commit.archives,
                                                commit.writers,
                                                p,
                                                err,
                                            ) {
                                                let mut slot = fatal_err
                                                    .lock()
                                                    .unwrap_or_else(|e| e.into_inner());
                                                if slot.is_none() {
                                                    *slot = Some(pub_err);
                                                }
                                                get_abort.store(
                                                    true,
                                                    std::sync::atomic::Ordering::Release,
                                                );
                                                return Err(anyhow::anyhow!(
                                                    "小文件发布状态校验失败"
                                                ));
                                            }
                                            return Ok(());
                                        }
                                        return Err(err);
                                    }
                                    op.partial.store(true, Relaxed);
                                    p.bytes.fetch_add(pf.data().len() as u64, Relaxed);
                                    if plan.job.verify {
                                        p.verified.fetch_add(pf.data().len() as u64, Relaxed);
                                    }
                                    op.finish(
                                        p,
                                        Some(Published {
                                            modified,
                                            raw_mtime: None,
                                            file_id: fid,
                                        }),
                                    );
                                    Ok(())
                                },
                            );
                            if fatal_err
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .is_some()
                            {
                                return Err(anyhow::anyhow!("小文件发布状态校验失败"));
                            }
                            for (op_id, result) in outcomes {
                                if let Err(e) = result {
                                    invalidate_parents();
                                    if resilient
                                        && !p.cancel.load(Relaxed)
                                        && !p.lock_lost.load(Relaxed)
                                        && !is_fatal_batch_err(&e)
                                        && !group[op_id as usize].partial.load(Relaxed)
                                    {
                                        resilient_failed
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner())
                                            .push(op_id as usize);
                                    } else {
                                        return Err(e);
                                    }
                                }
                            }
                            Ok(())
                        },
                    )
                };
                let gp = sfs_peer::host::GroupAbortProgress::new(prog, &get_abort);
                let res = if resilient {
                    sess.stream_get_small_files_resilient(
                        &peer.root_wire,
                        batch,
                        lanes,
                        &gp,
                        &|op_id, err| {
                            invalidate_parents();
                            if is_fatal_peer_err(&err) {
                                let mut slot = fatal_err.lock().unwrap_or_else(|e| e.into_inner());
                                if slot.is_none() {
                                    *slot = Some(anyhow::anyhow!("{err}"));
                                }
                                get_abort.store(true, std::sync::atomic::Ordering::Release);
                            } else {
                                resilient_failed
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .push(op_id as usize);
                            }
                        },
                        &consume_small,
                    )
                } else {
                    sess.stream_get_small_files(&peer.root_wire, batch, lanes, &gp, &consume_small)
                };
                if let Some(err) = fatal_err.into_inner().unwrap_or_else(|e| e.into_inner()) {
                    return Err(err);
                }
                res
            },
            |width, total, prog| {
                // As soon as a lane stages a file it can start the next one.
                // The consumer rechecks source paths together immediately
                // before publication. Only stage handles cross this queue.
                let (tx, rx) = crossbeam_channel::bounded::<UncommittedStaged<'_>>(width);
                let dl_failed = std::sync::atomic::AtomicBool::new(false);
                std::thread::scope(|scope| -> Result<()> {
                    let dl_failed_pub = &dl_failed;
                    let resilient_failed_pub = &resilient_failed;
                    let pub_workers = width.min(state.policy.workers.max(1)).max(1);
                    let background_priority = plan.job.background_priority;
                    let publisher = std::thread::Builder::new()
                        .name("peer-publish".into())
                        .spawn_scoped(scope, move || -> Result<()> {
                            if background_priority {
                                crate::storage::lower_thread_priority();
                            }
                            let res: Result<()> = (|| {
                                let mut publish_pool: Option<rayon::ThreadPool> = None;
                                for first in &rx {
                                    let mut staged = Vec::with_capacity(width);
                                    staged.push(first);
                                    staged.extend(rx.try_iter().take(width - 1));
                                    let rows: Vec<_> =
                                        staged.iter().map(|s| group[s.idx].row).collect();
                                    let bad_set: std::collections::HashSet<usize> =
                                        match validate_window_detail(
                                            plan, state, &rows, p, true, false,
                                        )? {
                                            Some(bad) if bad.is_empty() => {
                                                std::collections::HashSet::new()
                                            }
                                            Some(bad) if resilient => {
                                                let mut set = std::collections::HashSet::new();
                                                for local_i in bad {
                                                    let gidx = staged[local_i].idx;
                                                    set.insert(gidx);
                                                    resilient_failed_pub
                                                        .lock()
                                                        .unwrap_or_else(|e| e.into_inner())
                                                        .push(gidx);
                                                }
                                                set
                                            }
                                            _ => bail!("下载来源已改变，请重新比较"),
                                        };
                                    let commit_item =
                                        |mut item: UncommittedStaged<'_>| -> Result<()> {
                                            if bad_set.contains(&item.idx) {
                                                // Dropped here: UncommittedStaged rolls back progress!
                                                return Ok(());
                                            }
                                            let op = &group[item.idx];
                                            let tmp = item.take_staged();
                                            let published = tmp.published();
                                            match plan.commit_checked_source(
                                                op,
                                                tmp,
                                                commit.archives,
                                                p,
                                                None,
                                            ) {
                                                Ok(()) => {
                                                    item.disarm();
                                                    op.finish(p, Some(published));
                                                    Ok(())
                                                }
                                                Err(e) if resilient && !is_fatal_batch_err(&e) => {
                                                    // Roll back staged progress first, then verify
                                                    // destination intactness via `publication_error`!
                                                    drop(item);
                                                    plan.publication_error(
                                                        op,
                                                        commit.archives,
                                                        commit.writers,
                                                        p,
                                                        e,
                                                    )
                                                }
                                                Err(e) => Err(e),
                                            }
                                        };
                                    if staged.len() <= 1 || pub_workers <= 1 {
                                        staged.into_iter().try_for_each(commit_item)?;
                                    } else {
                                        let pool = match publish_pool.as_ref() {
                                            Some(pool) => pool,
                                            None => publish_pool.insert(
                                                crate::storage::build_pool(
                                                    pub_workers,
                                                    background_priority,
                                                    "peer-pub",
                                                )
                                                .context("创建下载提交线程池失败")?,
                                            ),
                                        };
                                        pool.install(|| {
                                            staged.into_par_iter().try_for_each(commit_item)
                                        })?;
                                    }
                                }
                                Ok(())
                            })();
                            if res.is_err() {
                                dl_failed_pub.store(true, Relaxed);
                            }
                            res
                        })?;
                    let gp = sfs_peer::host::GroupAbortProgress::new(prog, &dl_failed);
                    let result = large.par_iter().try_for_each(|&idx| -> Result<()> {
                        sfs_peer::host::TransferProgress::check(&gp)?;
                        let op = &group[idx];
                        let _file = p.track_with(|| plan.file_task(op));
                        let step = (|| -> Result<UncommittedStaged<'_>> {
                            op.validate_side(state, target_side, p, false)?;
                            let wait_before = p.wait_epoch();
                            check_parents(&state.roots[target_side], op.path(target_side), true)?;
                            let sz = op.sides[src_side].as_ref().unwrap().size;
                            let tmp = plan.prepare_with_progress(
                                op,
                                true,
                                false,
                                total,
                                Some(commit),
                                wait_before,
                                p,
                                Some(&gp),
                            )?;
                            Ok(UncommittedStaged::new(idx, tmp, sz, plan.job.verify, p))
                        })();
                        match step {
                            Ok(staged) => tx
                                .send(staged)
                                .map_err(|_| anyhow::anyhow!("下载提交队列已关闭")),
                            Err(e)
                                if resilient
                                    && !p.cancel.load(Relaxed)
                                    && !p.lock_lost.load(Relaxed)
                                    && !is_fatal_batch_err(&e)
                                    && sess.is_alive() =>
                            {
                                resilient_failed
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .push(idx);
                                Ok(())
                            }
                            Err(e) => Err(e),
                        }
                    });
                    if result.is_err() {
                        dl_failed.store(true, Relaxed);
                    }
                    drop(tx);
                    let pub_res = publisher
                        .join()
                        .map_err(|_| anyhow::anyhow!("下载提交线程中断"))?;
                    pub_res.and(result)
                })
            },
        )?;
    }
    let extra = resilient_failed
        .into_inner()
        .unwrap_or_else(|e| e.into_inner());
    if !extra.is_empty() {
        unhandled.extend(extra);
        unhandled.sort_unstable();
        unhandled.dedup();
    }
    Ok(unhandled)
}

/// Keep adjacent operations on the same endpoint together without moving
/// any deletion past a different endpoint, a skipped parent or a link.
pub(super) fn delete_window(
    plan: &Plan,
    deletes: &[Operation<'_>],
    archives: &Archives,
    preserved: impl Fn(&Row) -> bool,
) -> usize {
    let first = &deletes[0];
    let pair = first.pair;
    let t = first.action.target().unwrap();
    let state = &plan.pairs[pair];
    let rule = plan.target_protection(pair, t);
    if !pair_has_peer(state)
        || state.server(t).is_some_and(|r| r.peer.is_none())
        || archives.external(first)
        || (rule.deletion == Deletion::Versions && !rule.folder.is_empty())
    {
        return 0;
    }
    let limit = remote::peer::delete_limit(rule.deletion);
    let local_target = state.server(t).is_none();
    let mut bytes = 0;
    deletes
        .iter()
        .take(limit)
        .take_while(|op| {
            if op.pair != pair
                || op.action.target() != Some(t)
                || op.follows_links()
                || op.entry_stamp(t).extra().link.is_some()
                || (local_target && (op.sides[1 - t].is_some() || op.diff == Diff::Moved))
                || preserved(op)
            {
                return false;
            }
            bytes += op.path(t).as_os_str().len() + op.path(1 - t).as_os_str().len();
            bytes <= 2 * 1024 * 1024
        })
        .count()
}

/// Source-side absence is checked again after transfers, immediately before
/// each window. Never use an earlier comparison or a cached directory listing.
pub(super) fn check_missing_sources(
    state: &PairState,
    source: usize,
    group: &[Operation<'_>],
    p: &Progress,
) -> Result<bool> {
    let Some(peer) = state.server(source).and_then(|s| s.peer.as_ref()) else {
        return Ok(false);
    };
    if group
        .iter()
        .any(|r| r.sides[source].is_some() || r.diff == Diff::Moved)
    {
        return Ok(false);
    }
    p.check()?;
    let items = group
        .iter()
        .enumerate()
        .map(|(idx, op)| remote::peer::validate_item(idx as u32, op.path(source), None))
        .collect::<Result<_>>()?;
    peer.validate_delete_batch(items)?;
    Ok(true)
}

/// Return the confirmed prefix. A user-requested retry goes through the
/// ordinary single-item path with fresh checks on both endpoints.
pub(super) fn peer_batch_deletes(
    plan: &Plan,
    group: &[Operation<'_>],
    archives: &Archives,
    writers: &dir_lock::Writers,
    totals: &mut Totals,
    p: &Progress,
) -> Result<usize> {
    let pair = group[0].pair;
    let t = group[0].action.target().unwrap();
    let state = &plan.pairs[pair];
    let server = state.server(t).unwrap();
    let peer = server.peer.as_ref().unwrap();
    let rule = plan.target_protection(pair, t);
    p.check()?;
    let source = 1 - t;
    if state.server(source).is_none() {
        if group.len() > 1 {
            // This window is read-only on the source. Reuse only confirmed
            // directories, never negative lookups, and verify the original
            // volume identity again before authorizing the peer to delete.
            let mut parents = CheckedParents::new(p.wait_epoch());
            for op in group {
                parents.record(&state.roots[source], op.path(source), false);
                Plan::validate_side_with_parents(op, state, source, p, true, Some(&parents))?;
            }
            // Recheck every shared component after the checks that reused it.
            // A late symlink or missing parent cannot prove source absence.
            let root = &state.roots[source];
            if let Some(entry) = parents.by_root.get(root) {
                for rel in entry.dirs.keys() {
                    p.check()?;
                    ensure!(
                        metadata(&root.join(rel))?.is_some_and(|m| m.is_dir()),
                        "来源目录已改变，请重新比较：{}",
                        rel.display()
                    );
                }
            }
        } else {
            group[0].validate_side(state, source, p, true)?;
        }
        state.anchors[source].verify_local()?;
    } else if !check_missing_sources(state, source, group, p)? {
        for op in group {
            op.validate_side(state, source, p, true)?;
        }
    }
    let items = group
        .iter()
        .enumerate()
        .map(|(idx, op)| {
            Ok(remote::peer::delete_item(
                idx as u32,
                rel_to_wire(op.path(t))?,
                op.entry_stamp(t),
            ))
        })
        .collect::<Result<_>>()?;
    p.check()?;
    server.check_writer()?;
    let _file = p.track_with(|| plan.file_task(&group[0]));
    let outcomes = match peer.session()?.batch_delete(&BatchDeleteReq {
        retain: retain_versions(plan, pair),
        continue_on_error: false,
        root_path: peer.root_wire.clone(),
        deletion: rule.deletion,
        version_folder: rule.folder.clone(),
        version_style: rule.style,
        timestamp_tag: timestamp_tag(plan.at),
        items,
    }) {
        Ok(v) => v,
        Err(e) => {
            if is_lock_lost_err(&e) {
                peer.invalidate_lock();
                p.lock_lost.store(true, Relaxed);
            }
            return Err(e);
        }
    };
    for o in outcomes.iter().filter(|o| o.ok) {
        let op = &group[o.op_id as usize];
        if o.skipped {
            totals.count = totals.count.saturating_sub(1);
            totals.remove = totals.remove.saturating_sub(1);
        } else {
            op.finish(p, None);
            record_archive(plan, op, t, o, p);
        }
    }
    if let Some(idx) = outcomes.iter().position(|o| !o.ok) {
        let failed = &outcomes[idx];
        ensure!(
            outcomes[idx..].iter().all(|o| !o.ok),
            "远程删除结果顺序异常，已停止操作"
        );
        if failed.error.starts_with("ERR_LOCK:") || failed.error.contains("(ERR_LOCK)") {
            peer.invalidate_lock();
            p.lock_lost.store(true, Relaxed);
            bail!("远程批量删除失败：{}", failed.error);
        }
        if is_fatal_peer_err(&failed.error) && !is_prompting(plan, p) {
            bail!("远程批量删除失败：{}", failed.error);
        }
        let op = &group[idx];
        let retryable = op.is_dir() || rule.deletion == Deletion::Permanent;
        let recheck_failed = || -> Result<()> {
            p.check()?;
            if let Err(e) = writers.verify().and_then(|()| archives.verify()) {
                p.lock_lost.store(true, Relaxed);
                return Err(e);
            }
            for side in 0..2 {
                state.anchors[side].verify_local()?;
                if state.server(side).is_none() && plan.job.lock_directories {
                    if let Err(e) = writers.verify_root(&state.roots[side]) {
                        p.lock_lost.store(true, Relaxed);
                        return Err(e);
                    }
                } else if let Some(srv) = state.server(side) {
                    srv.check_root(p)?;
                }
            }
            if let Err(e) = server.check_writer() {
                p.lock_lost.store(true, Relaxed);
                return Err(e);
            }
            plan.validate(op, p, true)?;
            Ok(())
        };
        if plan.job.retry_count > 0 && retryable && !p.decisions.failed.load(Relaxed) {
            recheck_failed()?;
            return Ok(idx);
        }
        if (plan.job.continue_on_error || p.can_prompt()) && !p.decisions.failed.load(Relaxed) {
            recheck_failed()?;
            let err = anyhow::anyhow!("远程批量删除失败：{}", failed.error);
            if plan.retry_or_skip(p, pair, &op.rel, "删除或存档", err, retryable)? {
                // Re-verify all locks, anchors, and item state AFTER interactive user wait
                // before handing off to `delete_one(first = true)`!
                recheck_failed()?;
                return Ok(idx);
            }
        }
        bail!("远程批量删除失败：{}", failed.error);
    }
    Ok(group.len())
}

/// Flush only Peer volumes that actually received completed or partial writes in this sync.
pub(super) fn peer_flush_volumes(plan: &Plan, operations: &[Operation<'_>]) -> Result<()> {
    let mut seen: Vec<(&PeerRemote, String)> = Vec::new();
    for op in operations {
        if op.completed.get().is_none() && !op.partial.load(Relaxed) {
            continue;
        }
        let Some(side) = op.action.target() else {
            continue;
        };
        if let Some(peer) = plan.pairs[op.pair]
            .server(side)
            .and_then(|s| s.peer.as_ref())
        {
            let key = format!("{}:{}", peer.device_id, peer.root_wire);
            if !seen.iter().any(|(_, k)| k == &key) {
                seen.push((peer.as_ref(), key));
            }
        }
    }
    for (peer, _) in seen {
        peer.flush()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_fatal_batch_err_recognizes_flush_failure_and_wrapped_contexts() {
        let direct = anyhow::Error::new(FlushFailure::new());
        assert!(is_fatal_batch_err(&direct));

        let wrapped = anyhow::Error::new(FlushFailure::new()).context("批量落盘失败");
        assert!(is_fatal_batch_err(&wrapped));

        let deeply_wrapped =
            FlushFailure::wrap(anyhow::anyhow!("io error")).context("下载提交失败");
        assert!(is_fatal_batch_err(&deeply_wrapped));

        let context_top = anyhow::anyhow!("io error").context(FlushFailure::new());
        assert!(is_fatal_batch_err(&context_top));

        let transient = anyhow::anyhow!("临时读取失败");
        assert!(!is_fatal_batch_err(&transient));
    }

    #[test]
    fn flush_failure_or_latched_commit_aborts_even_when_prompting() {
        let tmp = tempfile::tempdir().unwrap();
        let left = tmp.path().join("left");
        let right = tmp.path().join("right");
        let data = tmp.path().join("data");
        fs::create_dir(&left).unwrap();
        fs::create_dir(&right).unwrap();

        let mut job = Job {
            mode: Mode::Mirror,
            continue_on_error: false,
            ..Default::default()
        };
        job.pairs[0] = crate::model::Pair {
            local: crate::model::Overrides::default(),
            left: left.display().to_string(),
            right: right.display().to_string(),
        };

        let p = Progress::default();
        p.enable_questions();
        let plan = compare(job, &data, &p).unwrap();
        assert!(is_prompting(&plan, &p));

        let direct_flush = anyhow::Error::new(FlushFailure::new());
        let wrapped_flush =
            FlushFailure::wrap(anyhow::anyhow!("syncfs EIO")).context("批量落盘失败");
        let transient = anyhow::anyhow!("并行小文件传输中断");
        let disk_full = anyhow::anyhow!("ERR_DISK_FULL: 目标磁盘空间不足");
        let unknown_post_commit = anyhow::anyhow!("无法确认提交后的文件状态：changed");

        // FlushFailure and latched commit.failed() must abort unconditionally,
        // even in interactive Desktop GUI prompting mode.
        assert!(should_abort_batch_err(&plan, &p, &direct_flush, false));
        assert!(should_abort_batch_err(&plan, &p, &wrapped_flush, false));
        assert!(should_abort_batch_err(&plan, &p, &transient, true));
        assert!(should_abort_batch_err(
            &plan,
            &p,
            &unknown_post_commit,
            false
        ));

        // Non-flush errors still allow interactive fallback when prompting and commit is intact.
        assert!(!should_abort_batch_err(&plan, &p, &transient, false));
        assert!(!should_abort_batch_err(&plan, &p, &disk_full, false));

        // Without prompting (non-interactive CLI), disk full aborts immediately.
        let p_noninteractive = Progress::default();
        assert!(!is_prompting(&plan, &p_noninteractive));
        assert!(should_abort_batch_err(
            &plan,
            &p_noninteractive,
            &disk_full,
            false
        ));
    }
}
