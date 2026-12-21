//! High-throughput Peer-to-Peer batch execution paths for `apply.rs`:
//! - Single-RTT `BatchValidate` preflight
//! - Single-RTT `BatchMkdir` directory creation
//! - Zero-RTT pipelined small-file `StreamPutBatch` / `StreamGetBatch` across parallel Data TCP lanes
//! - Large-file dedicated lanes with adaptive LZ4, block-level `DeltaPatch`, and resume tokens
//! - Single-RTT `BatchMove`, `BatchDelete` (with remote OS Recycle Bin & Versions), and `FlushVolumes`
use super::*;
use crate::engine::remote::peer::{PeerRemote, SMALL_FILE_THRESHOLD, rel_to_wire};
use crate::peer::fs_ops;
use crate::peer::protocol::*;
use std::collections::HashMap;
use std::sync::Mutex;

pub(super) fn pair_has_peer(state: &PairState) -> bool {
    state.server(0).is_some_and(|s| s.peer.is_some())
        || state.server(1).is_some_and(|s| s.peer.is_some())
}

fn timestamp_tag(at: crate::paths::Instant) -> String {
    at.format("%Y-%m-%d %H%M%S").to_string()
}

/// Batch preflight validation for a Peer pair: validates all remote Peer items in 1 RPC
/// while validating local entries in parallel with rayon.
/// Returns `Ok(true)` if handled completely, `Ok(false)` to fall back to per-row validation.
pub(super) fn peer_preflight(plan: &Plan, group: &[&Row], p: &Progress) -> Result<bool> {
    let Some(first) = group.first() else {
        return Ok(false);
    };
    let state = &plan.pairs[first.pair];
    if !pair_has_peer(state) || plan.job.continue_on_error || p.can_prompt() {
        return Ok(false);
    }
    // If the opposite side is a non-Peer Remote (FTP/SFTP/Drive/MTP), fall back to standard preflight.
    if [0, 1]
        .into_iter()
        .any(|s| state.server(s).is_some_and(|r| r.peer.is_none()))
    {
        return Ok(false);
    }

    // Build per-side remote BatchValidate requests and validate local side in parallel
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
            } else if state.server(side).is_none() {
                local_checks.push((side, *row));
            }
        }
    }

    let _parents = CheckedParents::prepare_rows(&plan.pairs, group);

    let (remote_res, local_res) = rayon::join(
        || -> Result<()> {
            for (side, reqs) in remote_reqs.iter().enumerate() {
                if reqs.is_empty() {
                    continue;
                }
                let peer = state.server(side).unwrap().peer.as_ref().unwrap();
                let sess = peer.session()?;
                for chunk in reqs.chunks(8192) {
                    p.check()?;
                    let resp = sess.batch_validate(&BatchValidateReq {
                        root_path: peer.root_wire.clone(),
                        items: chunk.to_vec(),
                    })?;
                    if let Some(m) = resp.mismatches.first() {
                        let path = group
                            .get(m.op_id as usize)
                            .map(|r| r.rel.display().to_string())
                            .unwrap_or_default();
                        bail!("{}：{path}", m.reason);
                    }
                }
            }
            Ok(())
        },
        || -> Result<()> {
            local_checks.par_iter().try_for_each(|(side, row)| {
                p.check()?;
                row.validate_side(state, *side, p, true)
            })
        },
    );

    remote_res?;
    local_res?;
    Ok(true)
}

/// Batch directory creation targeting a Peer side in 1 RPC.
pub(super) fn peer_batch_dirs(plan: &Plan, group: &[Operation<'_>], p: &Progress) -> Result<bool> {
    if plan.copy_destination.is_some() || plan.job.continue_on_error || p.can_prompt() {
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
        if state.server(t).and_then(|s| s.peer.as_ref()).is_none() || op.follows_links() {
            return Ok(false);
        }
        by_side[t].push((idx, rel_to_wire(op.path(t))?));
    }

    for (side, dirs) in by_side.iter().enumerate() {
        if dirs.is_empty() {
            continue;
        }
        let peer = state.server(side).unwrap().peer.as_ref().unwrap();
        peer.check_lock()?;
        let sess = peer.session()?;
        for chunk in dirs.chunks(4096) {
            p.check()?;
            let rel_dirs: Vec<(u32, String)> =
                chunk.iter().map(|(i, s)| (*i as u32, s.clone())).collect();
            let outcomes = sess.batch_mkdir(&BatchMkdirReq {
                root_path: peer.root_wire.clone(),
                rel_dirs,
            })?;
            for o in outcomes {
                ensure!(o.ok, "创建远程目录失败：{}", o.error);
                group[o.op_id as usize].finish(p, None);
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
    if plan.copy_destination.is_some() || plan.job.continue_on_error || p.can_prompt() {
        return Ok(None);
    }
    let Some(first) = group.first() else {
        return Ok(None);
    };
    let pair_idx = first.pair;
    let state = &plan.pairs[pair_idx];
    if !pair_has_peer(state) {
        return Ok(None);
    }

    let rule = plan.job.protection_for(pair_idx);
    let tag = timestamp_tag(plan.at);
    let mut unhandled = Vec::new();

    type SmallUploadItem = (usize, String, PathBuf, u64, i64, u32);
    type UploadedVerifyItem = (usize, String, PathBuf, u64, Published);

    // Classify every operation in `group`
    let mut peer_moves: [Vec<(usize, BatchMoveItem)>; 2] = [Vec::new(), Vec::new()];
    // Split Local -> Peer small files into create-only (`replace=false`) vs overwrite (`replace=true`)
    let mut put_small_create: [Vec<SmallUploadItem>; 2] = [Vec::new(), Vec::new()];
    let mut put_small_replace: [Vec<SmallUploadItem>; 2] = [Vec::new(), Vec::new()];
    let mut put_large: [Vec<usize>; 2] = [Vec::new(), Vec::new()];
    let mut get_small: [Vec<(usize, String, u64)>; 2] = [Vec::new(), Vec::new()];

    for (idx, op) in group.iter().enumerate() {
        let Some(t) = op.action.target() else {
            unhandled.push(idx);
            continue;
        };
        let src = 1 - t;
        if op.follows_links()
            || op.changes_name()
            || op.sides.iter().flatten().any(|s| s.extra().link.is_some())
            || (op.sides[t].is_some() && commit.archives.external(op))
            // For Peer targets with `Deletion::Versions` overwrites, delegate to standard remote
            // upload so `versions::server` layout, portable catalog, and retention limits apply.
            || (state.server(t).is_some_and(|s| s.peer.is_some())
                && op.sides[t].is_some()
                && rule.deletion == Deletion::Versions)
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
                let (sec, nsec) = fs_ops::system_time_to_sec_nsec(src_stamp.modified);
                if op.sides[t].is_some() {
                    put_small_replace[t].push((idx, rel_wire, abs, src_stamp.size, sec, nsec));
                } else {
                    put_small_create[t].push((idx, rel_wire, abs, src_stamp.size, sec, nsec));
                }
            } else {
                put_large[t].push(idx);
            }
        } else if src_is_peer && dst_is_local {
            // Peer -> Local download
            if src_stamp.size <= SMALL_FILE_THRESHOLD && !plan.job.verify {
                let rel_wire = rel_to_wire(op.path(src))?;
                get_small[src].push((idx, rel_wire, src_stamp.size));
            } else {
                // Large Peer -> Local downloads (or verified downloads) use standard `transfer_file`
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
        peer.check_lock()?;
        let sess = peer.session()?;
        let items: Vec<BatchMoveItem> = moves.iter().map(|(_, item)| item.clone()).collect();
        for chunk in items.chunks(4096) {
            p.check()?;
            let outcomes = sess.batch_move(&BatchMoveReq {
                root_path: peer.root_wire.clone(),
                items: chunk.to_vec(),
            })?;
            for o in outcomes {
                ensure!(o.ok, "远程移动失败：{}", o.error);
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
        }
    }

    // 2. Execute Local -> Peer small files via zero-RTT PackFrame streaming across parallel Data lanes
    let mut uploaded_for_verify: [Vec<UploadedVerifyItem>; 2] = [Vec::new(), Vec::new()];
    for target_side in 0..2 {
        let peer = match state.server(target_side).and_then(|s| s.peer.as_ref()) {
            Some(p) => p,
            None => continue,
        };
        let sess = peer.session()?;
        let lanes = peer.preferred_lanes();

        for (batch, replace_existing) in [
            (&mut put_small_create[target_side], false),
            (&mut put_small_replace[target_side], true),
        ] {
            if batch.is_empty() {
                continue;
            }
            batch.sort_unstable_by(|a, b| a.1.cmp(&b.1));
            peer.check_lock()?;

            let wire_files: Vec<(u32, String, PathBuf, u64, i64, u32)> = batch
                .iter()
                .map(|(idx, rel, abs, size, sec, nsec)| {
                    (*idx as u32, rel.clone(), abs.clone(), *size, *sec, *nsec)
                })
                .collect();

            let first_err: Mutex<Option<String>> = Mutex::new(None);
            let verified_pending: Mutex<Vec<(usize, Published)>> = Mutex::new(Vec::new());
            let defer_verify = plan.job.verify;

            sess.stream_put_small_files(
                &peer.root_wire,
                &wire_files,
                replace_existing,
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
                            if defer_verify {
                                verified_pending
                                    .lock_ok()
                                    .push((a.op_id as usize, pub_info));
                            } else {
                                group[a.op_id as usize].finish(p, Some(pub_info));
                            }
                        } else {
                            let mut slot = first_err.lock_ok();
                            if slot.is_none() {
                                *slot = Some(a.error);
                            }
                        }
                    }
                },
            )?;
            if let Some(err) = first_err.into_inner().unwrap_or_else(|e| e.into_inner()) {
                bail!("小文件批量上传失败：{err}");
            }
            if defer_verify {
                let by_idx: HashMap<usize, (&String, &PathBuf, u64)> = batch
                    .iter()
                    .map(|(idx, rel, abs, size, _, _)| (*idx, (rel, abs, *size)))
                    .collect();
                for (idx, pub_info) in verified_pending
                    .into_inner()
                    .unwrap_or_else(|e| e.into_inner())
                {
                    if let Some((rel, abs, size)) = by_idx.get(&idx) {
                        uploaded_for_verify[target_side].push((
                            idx,
                            (*rel).clone(),
                            (*abs).clone(),
                            *size,
                            pub_info,
                        ));
                    }
                }
            }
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
        for (idx, _, _) in batch.iter() {
            let op = &group[*idx];
            if let Some(par) = op.path(target_side).parent()
                && !par.as_os_str().is_empty()
                && created_dirs.insert(par.to_owned())
            {
                check_parents(target_root, op.path(target_side), true)?;
            }
        }

        let wire_files: Vec<(u32, String, u64)> = batch
            .iter()
            .map(|(idx, rel, size)| (*idx as u32, rel.clone(), *size))
            .collect();

        sess.stream_get_small_files(&peer.root_wire, &wire_files, lanes, p, &|pf| {
            let op = &group[pf.op_id as usize];
            let dst = target_root.join(op.path(target_side));
            let parent = dst.parent().context("目标缺少父目录")?;
            let mut tmp = tempfile::Builder::new()
                .prefix(".shadow-")
                .suffix(".sfs_tmp")
                .tempfile_in(parent)?;
            tmp.write_all(&pf.data)?;
            tmp.flush()?;
            let mtime = fs_ops::sec_nsec_to_system_time(pf.mtime_sec, pf.mtime_nsec);
            let _ = tmp.as_file().set_modified(mtime);
            #[cfg(not(target_os = "linux"))]
            let _ = tmp.as_file().sync_all();
            fs_ops::apply_unix_mode(tmp.path(), pf.mode);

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
            let persisted = persisted_file.context("提交本地小文件未返回句柄")?;
            let meta = persisted.metadata()?;
            let modified = meta.modified().unwrap_or(mtime);
            #[cfg(windows)]
            let fid = file_id::handle(&persisted);
            #[cfg(not(windows))]
            let fid = file_id::metadata(&meta);
            p.bytes.fetch_add(pf.data.len() as u64, Relaxed);
            op.finish(
                p,
                Some(Published {
                    modified,
                    file_id: fid,
                }),
            );
            Ok(())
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
        let verified_large: Mutex<Vec<UploadedVerifyItem>> = Mutex::new(Vec::new());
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
                peer.check_lock()?;
                let op = &group[idx];
                let _file = p.track(plan.file_task(op));
                let src_stamp = op.sides[src_side].as_ref().unwrap();
                let src_abs = op.physical(state, src_side, false);
                let rel_wire = rel_to_wire(op.path(target_side))?;
                let (sec, nsec) = fs_ops::system_time_to_sec_nsec(src_stamp.modified);
                let replace = op.sides[target_side].is_some();
                // Cryptographically random per-file transfer token (eliminates cross-run collisions)
                let mut tok_bytes = [0u8; 16];
                let _ = getrandom::fill(&mut tok_bytes);
                let token: String = tok_bytes.iter().map(|b| format!("{b:02x}")).collect();

                let outcome = retry::run(&plan.job, p, || {
                    let out = sess.put_large_file(
                        &peer.root_wire,
                        &rel_wire,
                        &src_abs,
                        src_stamp.size,
                        sec,
                        nsec,
                        replace,
                        rule.deletion,
                        &rule.folder,
                        rule.style,
                        &tag,
                        &token,
                        p,
                    )?;
                    ensure!(out.ok, "{}", out.error);
                    Ok(out)
                })?;
                let pub_info = Published {
                    modified: fs_ops::sec_nsec_to_system_time(
                        outcome.published_mtime_sec,
                        outcome.published_mtime_nsec,
                    ),
                    file_id: std::num::NonZeroU64::new(outcome.published_file_id),
                };
                if plan.job.verify {
                    verified_large.lock_ok().push((
                        idx,
                        rel_wire,
                        src_abs,
                        src_stamp.size,
                        pub_info,
                    ));
                } else {
                    op.finish(p, Some(pub_info));
                }
                Ok(())
            })
        })?;
        if plan.job.verify {
            uploaded_for_verify[target_side].extend(
                verified_large
                    .into_inner()
                    .unwrap_or_else(|e| e.into_inner()),
            );
        }
    }

    // 5. Post-write remote read-back verification when `plan.job.verify` is enabled
    if plan.job.verify {
        for (target_side, items) in uploaded_for_verify.iter().enumerate() {
            if items.is_empty() {
                continue;
            }
            let _verify = p.verifying();
            let peer = state.server(target_side).unwrap().peer.as_ref().unwrap();
            let sess = peer.session()?;
            let req_items: Vec<HashItemReq> = items
                .iter()
                .enumerate()
                .map(|(i, (_, rel, _, size, pub_info))| {
                    let (sec, nsec) = fs_ops::system_time_to_sec_nsec(pub_info.modified);
                    HashItemReq {
                        item_id: i as u32,
                        rel_path: rel.clone(),
                        expected_size: *size,
                        expected_mtime_sec: sec,
                        expected_mtime_nsec: nsec,
                    }
                })
                .collect();
            let (remote_res, local_res) = rayon::join(
                || -> Result<HashMap<usize, [u8; 16]>> {
                    let mut out = HashMap::new();
                    for chunk in req_items.chunks(4096) {
                        for h in sess.batch_hash(
                            &BatchHashReq {
                                root_path: peer.root_wire.clone(),
                                items: chunk.to_vec(),
                                dual_hash: false,
                            },
                            p,
                        )? {
                            ensure!(h.ok, "远程写后校验读取失败：{}", h.error);
                            out.insert(h.item_id as usize, h.xxh3_128);
                        }
                    }
                    Ok(out)
                },
                || -> Result<Vec<[u8; 16]>> {
                    items
                        .par_iter()
                        .map(|(_, _, abs, _, _)| transfer::fingerprint(abs, p, 256 * 1024))
                        .collect()
                },
            );
            let remote_hashes = remote_res?;
            let local_hashes = local_res?;
            for (i, (idx, rel, _, size, pub_info)) in items.iter().enumerate() {
                let rh = remote_hashes
                    .get(&i)
                    .with_context(|| format!("缺少远程写后校验摘要：{rel}"))?;
                ensure!(*rh == local_hashes[i], "远程写后内容校验不匹配：{rel}");
                p.verified.fetch_add(*size, Relaxed);
                group[*idx].finish(
                    p,
                    Some(Published {
                        modified: pub_info.modified,
                        file_id: pub_info.file_id,
                    }),
                );
            }
        }
    }

    Ok(Some(unhandled))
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
        peer.check_lock()?;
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
            let outcomes = sess.batch_delete(&BatchDeleteReq {
                root_path: peer.root_wire.clone(),
                deletion: rule.deletion,
                version_folder: rule.folder.clone(),
                version_style: rule.style,
                timestamp_tag: tag.clone(),
                items: chunk.to_vec(),
            })?;
            for o in outcomes {
                ensure!(o.ok, "远程批量删除失败：{}", o.error);
                let idx = o.op_id as usize;
                if o.skipped {
                    totals.count = totals.count.saturating_sub(1);
                    totals.remove = totals.remove.saturating_sub(1);
                } else {
                    deletes[idx].finish(p, None);
                }
                handled.insert(idx);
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
