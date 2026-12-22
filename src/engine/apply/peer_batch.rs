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
        if row.follows_links() {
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
                    // A post-download source check follows a digest-checked read.
                    expected_hash: if remote_only {
                        None
                    } else {
                        stamp.and_then(|s| s.hash)
                    },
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
                if row.diff == Diff::Moved {
                    // A rename also requires the opposite name to still be absent.
                    remote_reqs[side].push(ValidateItemReq {
                        op_id: idx as u32,
                        rel_path: rel_to_wire(row.path(1 - side))?,
                        ..Default::default()
                    });
                }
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
                if let Some(m) = resp.mismatches.first() {
                    let path = group
                        .get(m.op_id as usize)
                        .map(|r| r.rel.display().to_string())
                        .unwrap_or_default();
                    bail!("{}：{path}", m.reason);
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
            })
        },
    );

    // A failed read-only batch can be retried through the per-file path
    // to preserve the desktop retry/skip decisions.
    if (remote_res.is_err() || local_res.is_err())
        && (p.can_prompt() || plan.job.continue_on_error || plan.job.copy_locked)
    {
        p.check()?;
        return Ok(false);
    }
    remote_res?;
    local_res?;
    Ok(true)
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
        for chunk in path_chunks(dirs, 4096, |d| d.1.len()) {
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

/// Overlap large-file handshakes, transfers and verification with small
/// streams. Never exceed the volume limit or starve the small-file workers.
fn run_mixed(
    limit: usize,
    small: usize,
    large: usize,
    streams: impl FnOnce(BatchLanes) -> Result<()>,
    assets: impl FnOnce(usize, usize) -> Result<()> + Send,
) -> Result<()> {
    if large == 0 {
        return streams(BatchLanes::only(limit));
    }
    let reserved = small.min(if large < limit {
        1
    } else {
        (limit / 3).max(1).min(limit - 1)
    });
    let width = large.min(limit - reserved);
    let slots = small.min(limit - width);
    let run = move || {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(width)
            .build()
            .context("创建大文件传输线程池失败")?;
        pool.install(|| assets(width, width + slots))
    };
    if slots == 0 {
        run()?;
        return if small == 0 {
            Ok(())
        } else {
            streams(BatchLanes::only(limit))
        };
    }
    std::thread::scope(|scope| {
        let job = std::thread::Builder::new()
            .name("peer-assets".into())
            .spawn_scoped(scope, run)?;
        let result = streams(BatchLanes {
            limit: slots,
            other: width,
        });
        job.join()
            .map_err(|_| anyhow::anyhow!("大文件传输线程中断"))??;
        result
    })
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
            Err(e)
                if (interactive || plan.job.copy_locked)
                    && !p.cancel.load(Relaxed)
                    && !p.lock_lost.load(Relaxed) =>
            {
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
            if dst_is_peer {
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
            let rows: Vec<_> = chunk.iter().map(|&i| group[i].row).collect();
            ensure!(
                validate_window(plan, state, &rows, p, false, true)?,
                "移动前文件已改变，请重新比较"
            );
            let root = &state.roots[target_side];
            for &i in chunk {
                p.check()?;
                let op = &group[i];
                let to = op.path(1 - target_side);
                check_parents(root, to, true)?;
                op.validate_side(state, target_side, p, false)?;
                moves::rename(&root.join(op.path(target_side)), &root.join(to))?;
                op.finish(p, None);
            }
        }
    }

    for (target_side, moves) in peer_moves.iter().enumerate() {
        if moves.is_empty() {
            continue;
        }
        let server = state.server(target_side).unwrap();
        let peer = server.peer.as_ref().unwrap();
        server.check_writer()?;
        let sess = peer.session()?;
        for chunk in path_chunks(moves, 4096, |m| m.from_rel.len() + m.to_rel.len()) {
            p.check()?;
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
            |lanes| {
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
                    p,
                    &|a| {
                        if a.ok {
                            let pub_info = Published {
                                modified: fs_ops::sec_nsec_to_system_time(
                                    a.published_mtime_sec,
                                    a.published_mtime_nsec,
                                ),
                                file_id: std::num::NonZeroU64::new(a.published_file_id),
                            };
                            let op = &group[a.op_id as usize];
                            op.finish(p, Some(pub_info));
                            record_archive(plan, op, target_side, &a, p);
                        }
                    },
                )
            },
            |_, total| {
                large.par_iter().try_for_each(|&idx| -> Result<()> {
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
                        retain && file.target.is_some(),
                        total,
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
                    record_archive(plan, op, target_side, &outcome, p);
                    Ok(())
                })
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
            |lanes| {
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

                sess.stream_get_small_files(&peer.root_wire, batch, lanes, p, &|input| {
                    let mut active = None;
                    let mut last_track = std::time::Instant::now();
                    fs_ops::stage_stream(
                        input,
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
                            ensure!(
                                check_parents(target_root, op.path(target_side), false)?,
                                "目标父目录已改变"
                            );
                            let dst = target_root.join(op.path(target_side));
                            let parent = dst.parent().context("目标缺少父目录")?;
                            Ok(Some((fs_ops::stream_tempfile(parent)?, dst)))
                        },
                        |files| {
                            if active.is_none()
                                || last_track.elapsed() >= std::time::Duration::from_millis(50)
                            {
                                active = Some(
                                    p.track(plan.file_task(&group[files[0].file.op_id as usize])),
                                );
                                last_track = std::time::Instant::now();
                            }
                            let replace = files.iter().any(|entry| {
                                group[entry.file.op_id as usize].sides[target_side].is_some()
                            });
                            let outcomes = fs_ops::publish_ready(
                                files,
                                plan.job.verify,
                                replace,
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
                                            persisted_file =
                                                Some(t.persist(&dst).map_err(|e| {
                                                    anyhow::anyhow!(
                                                        "提交本地小文件失败 {}：{}",
                                                        dst.display(),
                                                        e.error
                                                    )
                                                })?);
                                        } else {
                                            persisted_file =
                                                Some(t.persist_noclobber(&dst).map_err(|e| {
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
                                    let persisted =
                                        persisted_file.context("提交本地小文件未返回句柄")?;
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
                            outcomes.into_iter().try_for_each(|(_, result)| result)
                        },
                    )
                })
            },
            |width, total| {
                // As soon as a lane stages a file it can start the next one.
                // The consumer rechecks source paths together immediately
                // before publication. Only stage handles cross this queue.
                let (tx, rx) = crossbeam_channel::bounded::<(usize, Staged)>(width);
                std::thread::scope(|scope| -> Result<()> {
                    let publisher = std::thread::Builder::new()
                        .name("peer-publish".into())
                        .spawn_scoped(scope, move || -> Result<()> {
                            for first in &rx {
                                let mut staged = Vec::with_capacity(width);
                                staged.push(first);
                                staged.extend(rx.iter().take(width - 1));
                                let rows: Vec<_> =
                                    staged.iter().map(|(i, _)| group[*i].row).collect();
                                ensure!(
                                    validate_window(plan, state, &rows, p, true, false)?,
                                    "下载来源已改变，请重新比较"
                                );
                                staged.into_par_iter().try_for_each(
                                    |(idx, tmp)| -> Result<()> {
                                        let op = &group[idx];
                                        let published = tmp.published();
                                        plan.commit_checked_source(
                                            op,
                                            tmp,
                                            commit.archives,
                                            p,
                                            None,
                                        )?;
                                        op.finish(p, Some(published));
                                        Ok(())
                                    },
                                )?;
                            }
                            Ok(())
                        })?;
                    let result = large.par_iter().try_for_each(|&idx| -> Result<()> {
                        let op = &group[idx];
                        let _file = p.track(plan.file_task(op));
                        op.validate_side(state, target_side, p, false)?;
                        check_parents(&state.roots[target_side], op.path(target_side), true)?;
                        let tmp = plan.prepare(op, true, false, false, total, p)?;
                        tx.send((idx, tmp))
                            .map_err(|_| anyhow::anyhow!("下载提交队列已关闭"))
                    });
                    drop(tx);
                    publisher
                        .join()
                        .map_err(|_| anyhow::anyhow!("下载提交线程中断"))??;
                    result
                })
            },
        )?;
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
    // Never reorder independent interactive decisions across different
    // endpoints. A failed delete stops the ordered batch at that entry.
    let interactive = plan.job.continue_on_error || p.can_prompt();
    if deletes.is_empty() {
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
            || op.sides[t]
                .as_ref()
                .is_some_and(|st| st.extra().link.is_some())
            || (plan.job.protection_for(op.pair).deletion == Deletion::Versions
                && !plan.job.protection_for(op.pair).folder.is_empty())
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

    if interactive
        && (buckets.len() != 1
            || buckets.values().map(Vec::len).sum::<usize>() + handled.len() != deletes.len())
    {
        return Ok(handled);
    }
    let tag = timestamp_tag(plan.at);
    for ((pair_idx, target_side), entries) in buckets {
        let state = &plan.pairs[pair_idx];
        let peer = state.server(target_side).unwrap().peer.as_ref().unwrap();
        state.server(target_side).unwrap().check_writer()?;
        let sess = peer.session()?;
        let rule = plan.target_protection(pair_idx, target_side);

        let items: Vec<BatchDeleteItem> = entries.into_iter().map(|(_, it)| it).collect();
        // OS Recycle Bin calls run sequentially per file on the peer; use smaller chunks so
        // progress & cancellation stay responsive and single RPCs never time out.
        let chunk_size = if rule.deletion == Deletion::Recycle {
            128
        } else {
            4096
        };
        for chunk in path_chunks(&items, chunk_size, |i| i.rel_path.len()) {
            p.check()?;
            // Recheck each chunk immediately before sending it. Earlier
            // recycle-bin operations can take minutes on a busy disk.
            for item in chunk {
                deletes[item.op_id as usize].validate_side(state, 1 - target_side, p, true)?;
            }
            let outcomes = sess.batch_delete(&BatchDeleteReq {
                retain: retain_versions(plan, pair_idx),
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
                    record_archive(plan, &deletes[idx], target_side, o, p);
                }
                handled.insert(idx);
            }
            if let Some(failed) = outcomes.iter().find(|o| !o.ok) {
                if interactive && !p.decisions.failed.load(Relaxed) {
                    let failed_op = &deletes[failed.op_id as usize];
                    plan.validate(failed_op, p, true)?;
                    let err = anyhow::anyhow!("远程批量删除失败：{}", failed.error);
                    let retryable = failed_op.is_dir() || rule.deletion == Deletion::Permanent;
                    if plan.retry_or_skip(
                        p,
                        pair_idx,
                        &failed_op.rel,
                        "删除或存档",
                        err,
                        retryable,
                    )? {
                        return Ok(handled);
                    }
                }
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
