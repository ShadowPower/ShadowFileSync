//! High-throughput Peer-to-Peer batch execution paths for `apply.rs`:
//! - Windowed metadata and digest preflight
//! - Single-RTT `BatchMkdir` directory creation
//! - Packed small-file `StreamPutBatch` / `StreamGetBatch` across parallel Data TCP lanes
//! - Large-file dedicated lanes with adaptive LZ4, block-level `DeltaPatch`, and resume tokens
//! - Single-RTT `BatchMove`, `BatchDelete` (with remote OS Recycle Bin & Versions), and `FlushVolumes`
use super::*;
use crate::engine::remote::peer::{PeerRemote, SMALL_FILE_THRESHOLD, rel_to_wire};
use crate::peer::client::UploadFile;
use crate::peer::fs_ops;
use crate::peer::protocol::*;
use std::collections::HashMap;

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
                let files = plan
                    .rows
                    .iter()
                    .filter(|r| {
                        r.pair == i
                            && r.active()
                            && !r.action.deletes()
                            && !r.is_dir()
                            && !r.moves_only()
                    })
                    .take(192)
                    .count();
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

fn timestamp_tag(at: crate::paths::Instant) -> String {
    at.format("%Y-%m-%d %H%M%S").to_string()
}

/// Batch preflight validation for a Peer pair: validate remote metadata and content together
/// while validating local entries in parallel with rayon.
/// Returns `Ok(true)` if handled completely, `Ok(false)` to fall back to per-row validation.
pub(super) fn peer_preflight(
    plan: &Plan,
    group: &[&Row],
    p: &Progress,
    names: bool,
) -> Result<bool> {
    let Some(first) = group.first() else {
        return Ok(false);
    };
    let state = &plan.pairs[first.pair];
    if !pair_has_peer(state) {
        return Ok(false);
    }
    // If the opposite side is a non-Peer Remote (FTP/SFTP/Drive/MTP), fall back to standard preflight.
    if [0, 1]
        .into_iter()
        .any(|s| state.server(s).is_some_and(|r| r.peer.is_none()))
    {
        return Ok(false);
    }

    let limit = if wide_windows(state) {
        MAX_VALIDATE_ITEMS
    } else {
        8192
    };
    let mut rest = group;
    while !rest.is_empty() {
        // Limit aggregate path bytes as well as row count for very deep trees.
        let mut bytes = 0;
        let count = rest
            .iter()
            .take(limit)
            .take_while(|row| {
                bytes += row.path(0).as_os_str().len() + row.path(1).as_os_str().len();
                bytes <= 4 * 1024 * 1024
            })
            .count()
            .max(1);
        let (window, tail) = rest.split_at(count);
        rest = tail;
        if !validate_window(plan, state, window, p, false, names)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn validate_window(
    plan: &Plan,
    state: &PairState,
    group: &[&Row],
    p: &Progress,
    remote_only: bool,
    names: bool,
) -> Result<bool> {
    // Bound transient path copies, expected metadata and the parent cache together.
    let mut remote_reqs: [Vec<ValidateItemReq>; 2] = [Vec::new(), Vec::new()];
    let mut local_checks: Vec<(usize, &Row)> = Vec::new();

    for (idx, row) in group.iter().enumerate() {
        if row.follows_links() || row.diff == Diff::Moved || plan.job.copy_locked {
            return Ok(false);
        }
        for side in 0..2 {
            if state.server(side).is_some_and(|s| s.peer.is_some()) {
                let rel = rel_to_wire(row.path(side))?;
                let stamp = row.sides[side].as_ref();
                let (sec, nsec) = stamp
                    .map(|s| fs_ops::system_time_to_sec_nsec(s.modified))
                    .unwrap_or((0, 0));
                remote_reqs[side].push(ValidateItemReq {
                    expected_hash: stamp.and_then(|s| s.hash),
                    expected_file_id: stamp.and_then(|s| s.file_id).map_or(0, |v| v.get()),
                    op_id: idx as u32,
                    rel_path: rel,
                    expect_exists: stamp.is_some(),
                    expect_dir: stamp.is_some_and(|s| s.dir),
                    expect_size: stamp.map(|s| s.size).unwrap_or(0),
                    expect_mtime_sec: sec,
                    expect_mtime_nsec: nsec,
                    seconds_only: stamp.is_some_and(|s| s.seconds_only),
                    expect_symlink: stamp.is_some_and(|s| s.extra().link.is_some()),
                });
            } else if !remote_only && state.server(side).is_none() {
                local_checks.push((side, *row));
            }
        }
    }

    let parents = (!remote_only).then(|| CheckedParents::prepare_rows(&plan.pairs, group));

    let (remote_res, local_res) = rayon::join(
        || -> Result<()> {
            for (side, reqs) in remote_reqs.into_iter().enumerate() {
                if reqs.is_empty() {
                    continue;
                }
                let peer = state.server(side).unwrap().peer.as_ref().unwrap();
                let sess = peer.session()?;
                p.check()?;
                // Keep a bounded amount of I/O in the metadata request.
                // Larger content checks use the streamed RPC.
                let mut budget = 128 * 1024 * 1024u64;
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
                if let Some(m) = resp.mismatches.first() {
                    let path = group
                        .get(m.op_id as usize)
                        .map(|r| r.rel.display().to_string())
                        .unwrap_or_default();
                    bail!("{}：{path}", m.reason);
                }
                for items in deferred.chunks(4096) {
                    for h in sess.batch_hash(
                        &BatchHashReq {
                            root_path: peer.root_wire.clone(),
                            items: items.to_vec(),
                            dual_hash: false,
                        },
                        p,
                    )? {
                        let row = group[h.item_id as usize];
                        ensure!(
                            h.ok && row.sides[side].as_ref().and_then(|s| s.hash)
                                == Some(h.xxh3_128),
                            "远程文件内容已改变或无法读取，请重新比较：{} {}",
                            row.path(side).display(),
                            h.error
                        );
                    }
                }
            }
            Ok(())
        },
        || -> Result<()> {
            local_checks.par_iter().try_for_each(|(side, row)| {
                p.check()?;
                Plan::validate_side_with_parents(row, state, *side, p, true, parents.as_ref())
            })
        },
    );

    // A failed read-only batch can be retried through the per-file path
    // to preserve the desktop retry/skip decisions.
    if (remote_res.is_err() || local_res.is_err()) && (p.can_prompt() || plan.job.continue_on_error)
    {
        p.check()?;
        return Ok(false);
    }
    remote_res?;
    local_res?;
    Ok(true)
}

/// Recheck remote source directories together just before local creation.
/// The normal path still validates each destination and handles any retries.
pub(super) fn check_download_dirs(
    plan: &Plan,
    group: &[Operation<'_>],
    p: &Progress,
) -> Result<bool> {
    if group.len() < 2 || plan.copy_destination.is_some() || p.decisions.failed.load(Relaxed) {
        return Ok(false);
    }
    let state = &plan.pairs[group[0].pair];
    if !pair_has_peer(state)
        || !group.iter().all(|op| {
            op.independent_copy()
                && op.action.target().is_some_and(|t| {
                    state.server(t).is_none()
                        && op.sides[t].is_none()
                        && state.server(1 - t).is_some_and(|s| s.peer.is_some())
                })
        })
    {
        return Ok(false);
    }
    for chunk in group.chunks(4096) {
        let rows: Vec<_> = chunk.iter().map(|op| op.row).collect();
        if !validate_window(plan, state, &rows, p, true, false)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Create peer directories in depth order.
pub(super) fn peer_batch_dirs(plan: &Plan, group: &[Operation<'_>], p: &Progress) -> Result<bool> {
    if plan.copy_destination.is_some() || p.decisions.failed.load(Relaxed) {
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
        let Some(t) = op.action.target() else {
            return Ok(false);
        };
        if state.server(t).and_then(|s| s.peer.as_ref()).is_none()
            || state.server(1 - t).is_some()
            || op.sides[t].is_some()
            || !op.independent_copy()
            || plan.job.copy_locked
        {
            return Ok(false);
        }
        by_side[t].push((idx, rel_to_wire(op.path(t))?));
    }

    for (side, dirs) in by_side.iter().enumerate() {
        if dirs.is_empty() {
            continue;
        }
        let peer = state.server(side).unwrap().peer.as_ref().unwrap();
        state.server(side).unwrap().check_writer()?;
        let sess = peer.session()?;
        // A failed parent must gate descendants until the user has responded.
        // The peer stops the ordered list at the first failed parent.
        for chunk in dirs.chunks(4096) {
            p.check()?;
            let source_check = chunk
                .par_iter()
                .try_for_each(|(i, _)| group[*i].validate_side(state, 1 - side, p, false));
            if source_check.is_err() && (p.can_prompt() || plan.job.continue_on_error) {
                p.check()?;
                return Ok(false);
            }
            source_check?;
            let rel_dirs: Vec<(u32, String)> =
                chunk.iter().map(|(i, s)| (*i as u32, s.clone())).collect();
            let outcomes = sess.batch_mkdir(&BatchMkdirReq {
                root_path: peer.root_wire.clone(),
                rel_dirs,
            })?;
            for o in outcomes.iter().filter(|o| o.ok) {
                group[o.op_id as usize].finish(p, None);
            }
            if let Some(failed) = outcomes.iter().find(|o| !o.ok) {
                if p.can_prompt() || plan.job.continue_on_error {
                    return Ok(false);
                }
                bail!("创建远程目录失败：{}", failed.error);
            }
        }
    }
    Ok(true)
}

/// High-throughput Peer file transfer wave:
/// - BatchMove for peer-side moves/renames
/// - Zero-RTT pipelined `StreamPutBatch` for Local -> Peer small files
/// - Zero-RTT pipelined `StreamGetBatch` for Peer -> Local small files
/// - Parallel dedicated-lane `PutFile` (adaptive LZ4 + DeltaPatch + resume) for Local -> Peer large files
///
/// Returns the slice indices NOT handled (e.g. symlinks or Peer -> Local large files) for normal fallback.
pub(super) fn peer_batch_files(
    plan: &Plan,
    group: &[Operation<'_>],
    commit: &Commit<'_>,
    p: &Progress,
) -> Result<Option<Vec<usize>>> {
    if plan.copy_destination.is_some()
        || plan.job.copy_locked
        || group.is_empty()
        || !pair_has_peer(&plan.pairs[group[0].pair])
    {
        return Ok(None);
    }
    let interactive = p.can_prompt() || plan.job.continue_on_error;
    let mut fallback = Vec::new();
    let window_size = if wide_windows(&plan.pairs[group[0].pair]) {
        32768
    } else {
        8192
    };
    for (index, window) in group.chunks(window_size).enumerate() {
        let base = index * window_size;
        p.check()?;
        match transfer_window(plan, window, commit, p, interactive) {
            Ok(indices) => fallback.extend(indices.into_iter().map(|i| base + i)),
            Err(e) if interactive && !p.cancel.load(Relaxed) && !p.lock_lost.load(Relaxed) => {
                // Never replay confirmed writes. If any replacement has an
                // uncertain outcome, require an intact, unchanged destination
                // before the normal file-step handler can offer retry or skip.
                let state = &plan.pairs[window[0].pair];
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
                for op in window.iter().filter(|op| op.completed.get().is_none()) {
                    if let Some(t) = op.action.target()
                        && op.sides[t].is_some()
                        && op.independent_copy()
                    {
                        if let Some(peer) = state.server(t) {
                            peer.check_writer()?;
                        }
                        if let Err(changed) = op.validate_side(state, t, p, true) {
                            return Err(e)
                                .context(format!("无法确认提交后的文件状态：{changed:#}"));
                        }
                    }
                }
                fallback
                    .extend((base..group.len()).filter(|&i| group[i].completed.get().is_none()));
                break;
            }
            Err(e) => return Err(e),
        }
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

    // Classify every operation in `group`
    let mut peer_moves: [Vec<(usize, BatchMoveItem)>; 2] = [Vec::new(), Vec::new()];
    // Split Local -> Peer small files into create-only (`replace=false`) vs overwrite (`replace=true`)
    let mut put_small_create: [Vec<UploadFile>; 2] = [Vec::new(), Vec::new()];
    let mut put_small_replace: [Vec<UploadFile>; 2] = [Vec::new(), Vec::new()];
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
        // Archive decisions stay on the normal path. A direct desktop
        // upload requires replayable receipts and a checked publication.
        let needs_prompt = interactive
            && (!op.independent_copy() || (replacing && rule.deletion != Deletion::Permanent));
        // Bound the read-back time before the final data-lane receipt.
        // Larger stages use the separate long-running hash RPC.
        let needs_stage = plan.job.verify
            && state.server(t).is_some()
            && op.sides[src]
                .as_ref()
                .is_some_and(|s| s.size > 128 * 1024 * 1024);
        let needs_archive = replacing
            && (commit.archives.external(op)
                || (state.server(t).is_some_and(|s| s.peer.is_some())
                    && rule.deletion == Deletion::Versions));
        if needs_prompt
            || needs_stage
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
            if dst_is_peer {
                let from = rel_to_wire(op.path(t))?;
                let to = if op.diff == Diff::Rename {
                    let parent = op.path(t).parent().unwrap_or(Path::new(""));
                    let leaf = op.path(src).file_name().context("缺少目标文件名")?;
                    rel_to_wire(&parent.join(leaf))?
                } else {
                    rel_to_wire(op.path(src))?
                };
                peer_moves[t].push((
                    idx,
                    BatchMoveItem {
                        expected: op.sides[t]
                            .as_ref()
                            .filter(|s| !s.dir)
                            .map(FileExpectation::from),
                        op_id: idx as u32,
                        from_rel: from,
                        to_rel: to,
                        is_dir: op.is_dir(),
                    },
                ));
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
                if file.target.is_some() {
                    put_small_replace[t].push(file);
                } else {
                    put_small_create[t].push(file);
                }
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
                // Large Peer -> Local downloads use standard `transfer_file`
                unhandled.push(idx);
            }
        } else {
            // Peer <-> Peer or Peer <-> non-Peer Remote (SFTP/FTP/Drive/MTP)
            unhandled.push(idx);
        }
    }

    // 1. Execute batched Peer moves (1 RPC)
    for (target_side, moves) in peer_moves.iter().enumerate() {
        if moves.is_empty() {
            continue;
        }
        let peer = state.server(target_side).unwrap().peer.as_ref().unwrap();
        state.server(target_side).unwrap().check_writer()?;
        let sess = peer.session()?;
        let items: Vec<BatchMoveItem> = moves.iter().map(|(_, item)| item.clone()).collect();
        for chunk in items.chunks(4096) {
            p.check()?;
            let outcomes = sess.batch_move(&BatchMoveReq {
                root_path: peer.root_wire.clone(),
                items: chunk.to_vec(),
            })?;
            for o in outcomes.iter().filter(|o| o.ok) {
                let op = &group[o.op_id as usize];
                op.finish(
                    p,
                    Some(Published {
                        modified: fs_ops::sec_nsec_to_system_time(
                            o.published_mtime_sec,
                            o.published_mtime_nsec,
                        ),
                        file_id: std::num::NonZeroU64::new(o.published_file_id),
                    }),
                );
            }
            if let Some(failed) = outcomes.iter().find(|o| !o.ok) {
                bail!("远程移动失败：{}", failed.error);
            }
        }
    }

    // 2. Execute Local -> Peer small files via zero-RTT PackFrame streaming across parallel Data lanes
    for target_side in 0..2 {
        let peer = match state.server(target_side).and_then(|s| s.peer.as_ref()) {
            Some(p) => p,
            None => continue,
        };
        let sess = peer.session()?;
        let lanes = peer.preferred_lanes();

        for batch in [
            &mut put_small_create[target_side],
            &mut put_small_replace[target_side],
        ] {
            if batch.is_empty() {
                continue;
            }
            batch.sort_unstable_by(|a, b| a.rel.cmp(&b.rel));
            state.server(target_side).unwrap().check_writer()?;

            sess.stream_put_small_files(
                &peer.root_wire,
                batch,
                plan.job.verify,
                rule.deletion,
                &rule.folder,
                rule.style,
                &tag,
                lanes,
                p,
                &|acks| {
                    for a in acks {
                        if a.ok {
                            let pub_info = Published {
                                modified: fs_ops::sec_nsec_to_system_time(
                                    a.published_mtime_sec,
                                    a.published_mtime_nsec,
                                ),
                                file_id: std::num::NonZeroU64::new(a.published_file_id),
                            };
                            group[a.op_id as usize].finish(p, Some(pub_info));
                        }
                    }
                },
            )?;
        }
    }

    // 3. Execute Peer -> Local small files via zero-RTT PackFrame streaming across parallel Data lanes
    for (src_side, batch) in get_small.iter_mut().enumerate() {
        if batch.is_empty() {
            continue;
        }
        batch.sort_unstable_by(|a, b| a.1.cmp(&b.1));
        let target_side = 1 - src_side;
        let peer = state.server(src_side).unwrap().peer.as_ref().unwrap();
        let sess = peer.session()?;
        let lanes = peer.preferred_lanes();
        let target_root = &state.roots[target_side];

        // Pre-validate & create local parent directories safely (never following symlinks)
        let mut created_dirs = std::collections::HashSet::new();
        for (idx, ..) in batch.iter() {
            let op = &group[*idx as usize];
            if let Some(par) = op.path(target_side).parent()
                && !par.as_os_str().is_empty()
                && created_dirs.insert(par.to_owned())
            {
                check_parents(target_root, op.path(target_side), true)?;
            }
        }

        sess.stream_get_small_files(&peer.root_wire, batch, lanes, p, &|files| {
            let replace = files
                .iter()
                .any(|file| group[file.op_id as usize].sides[target_side].is_some());
            let outcomes = fs_ops::apply_pack(
                files,
                plan.job.verify,
                replace,
                |pf| {
                    p.check()?;
                    let op = &group[pf.op_id as usize];
                    let source = op.sides[src_side].as_ref().context("缺少来源文件信息")?;
                    ensure!(
                        fs_ops::system_time_to_sec_nsec(source.modified)
                            == (pf.mtime_sec, pf.mtime_nsec)
                            && source.hash.is_none_or(|h| h == pf.xxh3_128),
                        "远程来源文件已改变：{}",
                        pf.name
                    );
                    let dst = target_root.join(op.path(target_side));
                    let parent = dst.parent().context("目标缺少父目录")?;
                    Ok((fs_ops::pack_tempfile(parent)?, dst))
                },
                |pf, tmp, dst| {
                    let op = &group[pf.op_id as usize];
                    op.validate_side(state, target_side, p, true)?;

                    p.check()?;
                    let mut persisted_file: Option<fs::File> = None;
                    let mut tmp_opt = Some(tmp);
                    plan.publish(op, commit.archives, p, &dst, |overwrite| {
                        let t = tmp_opt.take().context("临时文件缺失")?;
                        if overwrite {
                            fs_ops::clear_readonly_windows(&dst);
                            persisted_file = Some(t.persist(&dst).map_err(|e| {
                                anyhow::anyhow!("提交本地小文件失败 {}：{}", dst.display(), e.error)
                            })?);
                        } else {
                            persisted_file = Some(t.persist_noclobber(&dst).map_err(|e| {
                                anyhow::anyhow!(
                                    "提交本地小文件失败（目标已存在）{}：{}",
                                    dst.display(),
                                    e.error
                                )
                            })?);
                        }
                        Ok(())
                    })?;
                    op.partial.store(true, Relaxed);
                    let persisted = persisted_file.context("提交本地小文件未返回句柄")?;
                    let meta = persisted.metadata()?;
                    let modified = meta.modified()?;
                    #[cfg(windows)]
                    let fid = file_id::handle(&persisted);
                    #[cfg(not(windows))]
                    let fid = file_id::metadata(&meta);
                    p.bytes.fetch_add(pf.data.len() as u64, Relaxed);
                    if plan.job.verify {
                        p.verified.fetch_add(pf.data.len() as u64, Relaxed);
                    }
                    op.finish(
                        p,
                        Some(Published {
                            modified,
                            file_id: fid,
                        }),
                    );
                    Ok(())
                },
            );
            outcomes.into_iter().collect()
        })?;
    }

    // 4. Execute Local -> Peer large files on dedicated parallel Data lanes (adaptive LZ4 + DeltaPatch + Resume)
    for target_side in 0..2 {
        let large_indices = &put_large[target_side];
        if large_indices.is_empty() {
            continue;
        }
        let src_side = 1 - target_side;
        let peer = state.server(target_side).unwrap().peer.as_ref().unwrap();
        let sess = peer.session()?;
        // Cap concurrent large-file lanes to `preferred_lanes` so high-core machines never exceed
        // the server's concurrent connection cap or thrash HDD heads.
        let max_lanes = peer.preferred_lanes().clamp(1, 6);
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(max_lanes)
            .build()
            .context("创建大文件传输线程池失败")?;
        pool.install(|| {
            large_indices.par_iter().try_for_each(|&idx| -> Result<()> {
                p.check()?;
                state.server(target_side).unwrap().check_writer()?;
                let op = &group[idx];
                let _file = p.track(plan.file_task(op));
                let src_stamp = op.sides[src_side].as_ref().unwrap();
                let src_abs = op.physical(state, src_side, false);
                let rel_wire = rel_to_wire(op.path(target_side))?;
                let file = UploadFile {
                    op_id: idx as u32,
                    rel: rel_wire.clone(),
                    path: src_abs.clone(),
                    staged: false,
                    source: src_stamp.into(),
                    target: op.sides[target_side].as_ref().map(FileExpectation::from),
                };
                let mut tok_bytes = [0u8; 16];
                getrandom::fill(&mut tok_bytes)?;
                let token = format!("{:032x}", u128::from_le_bytes(tok_bytes));

                // The session retries the same transfer ID. Starting a new
                // publication after a lost response could archive the file twice.
                let (outcome, _) = sess.put_large_file(
                    &peer.root_wire,
                    &file,
                    rule.deletion,
                    &rule.folder,
                    rule.style,
                    &tag,
                    &token,
                    plan.job.verify,
                    p,
                )?;
                ensure!(outcome.ok, "{}", outcome.error);
                let pub_info = Published {
                    modified: fs_ops::sec_nsec_to_system_time(
                        outcome.published_mtime_sec,
                        outcome.published_mtime_nsec,
                    ),
                    file_id: std::num::NonZeroU64::new(outcome.published_file_id),
                };
                if plan.job.verify {
                    p.verified.fetch_add(src_stamp.size, Relaxed);
                }
                op.finish(p, Some(pub_info));
                Ok(())
            })
        })?;
    }

    Ok(unhandled)
}

/// Batch remote deletes targeting Peer sides (files + empty dirs, already sorted deepest-first).
/// Respects `created_parents` and non-empty directory skips identically to local deletes.
/// Returns a set of handled indices into `deletes`.
pub(super) fn peer_batch_deletes(
    plan: &Plan,
    deletes: &[Operation<'_>],
    archives: &Archives,
    created_parents: &std::collections::HashSet<(usize, usize, String)>,
    totals: &mut Totals,
    p: &Progress,
) -> Result<std::collections::HashSet<usize>> {
    let mut handled = std::collections::HashSet::new();
    if plan.job.continue_on_error || p.can_prompt() {
        return Ok(handled);
    }

    // Group eligible Peer deletes by (pair, target_side)
    let mut buckets: HashMap<(usize, usize), Vec<(usize, BatchDeleteItem)>> = HashMap::new();
    for (idx, op) in deletes.iter().enumerate() {
        let Some(t) = op.action.target() else {
            continue;
        };
        if op.is_dir()
            && op.sides[1 - t].is_none()
            && created_parents.contains(&(op.pair, 1 - t, names::key(op.path(t))))
        {
            totals.count = totals.count.saturating_sub(1);
            totals.remove = totals.remove.saturating_sub(1);
            handled.insert(idx);
            continue;
        }
        let state = &plan.pairs[op.pair];
        if state.server(t).and_then(|s| s.peer.as_ref()).is_none() {
            continue;
        }
        if op.follows_links()
            || archives.external(op)
            // Delegate `Deletion::Versions` deletes to standard `archives.remove` so version
            // catalog, layout (`latest/` / `.shadowfilesync/files/`), and retention limits apply.
            || plan.job.protection_for(op.pair).deletion == Deletion::Versions
        {
            continue;
        }
        let stamp = op.entry_stamp(t);
        let (sec, nsec) = fs_ops::system_time_to_sec_nsec(stamp.modified);
        let item = BatchDeleteItem {
            expected_file_id: stamp.file_id.map_or(0, |v| v.get()),
            expected_hash: stamp.hash,
            op_id: idx as u32,
            rel_path: rel_to_wire(op.path(t))?,
            is_dir: stamp.dir,
            expected_size: stamp.size,
            expected_mtime_sec: sec,
            expected_mtime_nsec: nsec,
        };
        buckets.entry((op.pair, t)).or_default().push((idx, item));
    }

    let tag = timestamp_tag(plan.at);
    for ((pair_idx, target_side), entries) in buckets {
        let state = &plan.pairs[pair_idx];
        let peer = state.server(target_side).unwrap().peer.as_ref().unwrap();
        state.server(target_side).unwrap().check_writer()?;
        let sess = peer.session()?;
        let rule = plan.job.protection_for(pair_idx);

        let items: Vec<BatchDeleteItem> = entries.into_iter().map(|(_, it)| it).collect();
        // OS Recycle Bin calls run sequentially per file on the peer; use smaller chunks so
        // progress & cancellation stay responsive and single RPCs never time out.
        let chunk_size = if rule.deletion == Deletion::Recycle {
            128
        } else {
            4096
        };
        for chunk in items.chunks(chunk_size) {
            p.check()?;
            // Recheck each chunk immediately before sending it. Earlier
            // recycle-bin operations can take minutes on a busy disk.
            for item in chunk {
                deletes[item.op_id as usize].validate_side(state, 1 - target_side, p, true)?;
            }
            let outcomes = sess.batch_delete(&BatchDeleteReq {
                root_path: peer.root_wire.clone(),
                deletion: rule.deletion,
                version_folder: rule.folder.clone(),
                version_style: rule.style,
                timestamp_tag: tag.clone(),
                items: chunk.to_vec(),
            })?;
            for o in outcomes.iter().filter(|o| o.ok) {
                let idx = o.op_id as usize;
                if o.skipped {
                    totals.count = totals.count.saturating_sub(1);
                    totals.remove = totals.remove.saturating_sub(1);
                } else {
                    deletes[idx].finish(p, None);
                }
                handled.insert(idx);
            }
            if let Some(failed) = outcomes.iter().find(|o| !o.ok) {
                bail!("远程批量删除失败：{}", failed.error);
            }
        }
    }
    Ok(handled)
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
