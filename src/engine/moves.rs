//! Match a new path with an old path. A per-side ID can disambiguate
//! identical files, but the content and permissions must still agree.
use super::*;
use std::collections::HashSet;

#[derive(Clone, Copy)]
struct Candidate<'a> {
    side: usize,
    new: usize,
    old: usize,
    // Both paths changed. Neither row names the old baseline anymore.
    original: Option<&'a Path>,
}

fn single(row: &Row, state: &PairState) -> Option<usize> {
    let side = match row.diff {
        Diff::OnlyLeft => 0,
        Diff::OnlyRight => 1,
        _ => return None,
    };
    let stamp = row.sides[side].as_ref()?;
    (!row.follows_links()
        && !stamp.dir
        && stamp.extra().link.is_none()
        && stamp.document.is_none()
        && row.alternate().is_none()
        && (row.previous().is_none() || state.deferred.contains_key(row.old_name())))
    .then_some(side)
}

// SMB servers can assign new IDs on reconnect. Use the actual volume
// probe, never the user's network performance preset or a Drive address.
fn mounted_share(state: &PairState, side: usize) -> bool {
    state.policy.network_volume[side] && state.server(side).is_none()
}

// A changed ID can nominate a move only if neither identity occurs anywhere
// else. Keep counts only for old and new paths that could form such a pair.
#[derive(Default)]
struct ShareIds(HashMap<(usize, std::num::NonZeroU64), u8>);

impl ShareIds {
    fn collect(
        state: &PairState,
        rows: &[Row],
        single_sided: &[(usize, usize)],
        p: &Progress,
    ) -> Result<Self> {
        let mut ids = Self::default();
        if state.history.is_empty() {
            return Ok(ids);
        }
        for side in [0, 1] {
            if !mounted_share(state, side) {
                continue;
            }
            let before_len = ids.0.len();
            for &(index, present) in single_sided {
                p.check()?;
                let row = &rows[index];
                let stamp = match (present == side, state.history.get(&row.rel)) {
                    (true, None) => row.sides[side].as_ref().unwrap(),
                    (false, Some(old)) => &old[side],
                    _ => continue,
                };
                if let Some(id) = stamp.file_id {
                    ids.0.insert((side, id), 0);
                }
            }
            if ids.0.len() == before_len {
                continue;
            }
            for stamp in state
                .history
                .values()
                .map(|pair| &pair[side])
                .chain(rows.iter().filter_map(|row| row.sides[side].as_ref()))
            {
                p.check()?;
                if let Some(id) = stamp.file_id
                    && let Some(count) = ids.0.get_mut(&(side, id))
                {
                    *count = count.saturating_add(1);
                }
            }
        }
        Ok(ids)
    }

    fn unique(&self, side: usize, stamp: &Stamp) -> bool {
        stamp
            .file_id
            .is_none_or(|id| self.0.get(&(side, id)) == Some(&1))
    }
}

// Only index IDs of newly arrived files. In particular a clean comparison
// doesn't allocate a second table proportional to the size of the tree.
fn by_identity<'a>(
    rows: &[Row],
    single_sided: &[(usize, usize)],
    scanner: &'a Scanner<'_>,
    incomplete: bool,
) -> Result<Vec<Candidate<'a>>> {
    let (state, job, p) = (scanner.state, scanner.job, scanner.progress);
    if state.history.is_empty() {
        return Ok(Vec::new());
    }
    // SFTP v3 does not supply file IDs. FTP unique can change between
    // sessions. When the opposite side has a stable ID, allow exactly
    // one remote arrival and one baseline with the same size and time.
    // Never infer both halves from timestamps alone.
    let volatile = [0, 1].map(|side| {
        mounted_share(state, side)
            || state.server(side).is_some_and(|server| {
                matches!(
                    server.address.protocol,
                    remote::Protocol::Sftp | remote::Protocol::Ftp
                )
            })
    });
    let weak = match volatile {
        [true, false] => Some(0),
        [false, true] => Some(1),
        _ => None,
    };
    let key = |s: &Stamp| (s.size, timestamp::seconds(s.modified));
    let mut by_time = HashMap::new();
    let mut arrivals = HashMap::new();
    // A volatile side can have multiple arrivals with identical timestamps.
    // Only use a digest unique in both its history and its current listing.
    // A stable side still requires its own ID, even if the content matches.
    let use_hashes = job.compare_for(scanner.pair) == Compare::Content;
    let mut by_hash = HashMap::new();
    let mut unreadable = HashMap::new();
    let mut has_arrival = [false; 2];
    let mut has_hash = [false; 2];
    let mut has_unreadable = [false; 2];
    for &(index, side) in single_sided {
        p.check()?;
        let row = &rows[index];
        if state.history.contains_key(&row.rel) {
            continue;
        }
        let stamp = row.sides[side].as_ref().unwrap();
        if let Some(id) = stamp.file_id {
            arrivals.insert((side, id), index);
            has_arrival[side] = true;
        }
        if use_hashes && volatile[side] && incomplete && row.omitted {
            unreadable.insert((side, row.rel.parent(), key(stamp)), index);
            has_unreadable[side] = true;
        }
        if use_hashes
            && volatile[side]
            && let Some(hash) = stamp.hash
        {
            by_hash.entry((side, stamp.size, hash)).or_insert(index);
            has_hash[side] = true;
        }
        if weak == Some(side) {
            by_time
                .entry(key(stamp))
                .and_modify(|v| *v = None)
                .or_insert(Some(index));
        }
    }
    if arrivals.is_empty() && by_hash.is_empty() {
        return Ok(Vec::new());
    }
    by_time.retain(|_, index| index.is_some());
    let check_dual = [0, 1].iter().all(|&side| {
        has_arrival[side]
            || has_hash[side]
            || (weak == Some(side) && !by_time.is_empty())
            || (incomplete && has_unreadable[side])
    });

    // Only retain IDs from the candidate set. A single FTP rename must
    // not allocate two full indices of the local and remote directory.
    let mut seen = HashSet::new();
    let mut seen_times = HashSet::new();
    let mut retired = HashSet::new();
    let mut hash_ids = HashSet::new();
    let mut seen_hashes = HashSet::new();
    let mut dual_candidates: Vec<(&'a Path, &'a [Stamp; 2])> = Vec::new();
    for (path, stamps) in &state.history {
        p.check()?;
        let mut hit = [false; 2];
        if let Some(side) = weak
            && !by_time.is_empty()
        {
            let stamp = &stamps[side];
            let time = key(stamp);
            if by_time.contains_key(&time) {
                hit[side] = true;
                if !seen_times.insert(time) {
                    by_time.remove(&time);
                } else if let Some(id) = stamp.file_id {
                    retired.insert(id);
                }
            }
        }
        for (side, stamp) in stamps.iter().enumerate() {
            if !by_hash.is_empty()
                && let Some(hash) = stamp.hash
            {
                let k = (side, stamp.size, hash);
                if by_hash.contains_key(&k) {
                    hit[side] = true;
                    if !seen_hashes.insert(k) {
                        by_hash.remove(&k);
                    } else if let Some(id) = stamp.file_id {
                        hash_ids.insert((side, id));
                    }
                }
            }
            if let Some(id) = stamp.file_id
                && arrivals.contains_key(&(side, id))
            {
                hit[side] = true;
                if !seen.insert((side, id)) {
                    arrivals.remove(&(side, id));
                }
            }
        }
        if check_dual
            && ((hit[0] && hit[1]) || (incomplete && !unreadable.is_empty() && (hit[0] || hit[1])))
        {
            dual_candidates.push((path.as_path(), stamps));
        }
    }
    // Account for aliases even if their paths are paired, or they were
    // not eligible for a move. An FTP ID still present cannot have retired.
    for (index, row) in rows.iter().enumerate() {
        p.check()?;
        for (side, stamp) in row.sides.iter().enumerate() {
            let Some(stamp) = stamp else { continue };
            if !by_hash.is_empty() {
                if let Some(id) = stamp.file_id {
                    hash_ids.remove(&(side, id));
                }
                if let Some(hash) = stamp.hash {
                    let k = (side, stamp.size, hash);
                    if by_hash.get(&k).is_some_and(|i| *i != index) {
                        by_hash.remove(&k);
                    }
                }
            }
            if weak == Some(side) && !by_time.is_empty() {
                if let Some(id) = stamp.file_id {
                    retired.remove(&id);
                }
                let time = key(stamp);
                if by_time.get(&time).is_some_and(|i| *i != Some(index)) {
                    by_time.remove(&time);
                }
            }
            if let Some(id) = stamp.file_id
                && arrivals.get(&(side, id)).is_some_and(|i| *i != index)
            {
                arrivals.remove(&(side, id));
            }
        }
    }
    let mut dual = HashMap::new();
    for (path, stamps) in dual_candidates {
        p.check()?;
        // DetectMovedFiles::getAssocFilePair gives path and ID matches
        // priority. Do not reuse an FTP ID already bound to another path.
        let mut pair = std::array::from_fn(|i| {
            stamps[i]
                .file_id
                .and_then(|id| arrivals.get(&(i, id)).copied())
        });
        if let Some(side) = weak
            && pair[side].is_none()
            && pair[1 - side].is_some()
            && let Some(&Some(index)) = by_time.get(&key(&stamps[side]))
            && stamps[side].file_id.is_none_or(|id| retired.contains(&id))
            && rows[index].sides[side]
                .as_ref()
                .unwrap()
                .file_id
                .is_none_or(|id| {
                    arrivals.get(&(side, id)) == Some(&index) && !seen.contains(&(side, id))
                })
        {
            pair[side] = Some(index);
        }
        if !by_hash.is_empty()
            && let Some(hash) = stamps[0].hash
            && stamps[1].hash == Some(hash)
        {
            for side in 0..2 {
                if pair[side].is_none()
                    && let Some(&index) = by_hash.get(&(side, stamps[side].size, hash))
                    && stamps[side]
                        .file_id
                        .is_none_or(|id| hash_ids.contains(&(side, id)))
                    && rows[index].sides[side]
                        .as_ref()
                        .unwrap()
                        .file_id
                        .is_none_or(|id| {
                            arrivals.get(&(side, id)) == Some(&index) && !seen.contains(&(side, id))
                        })
                {
                    pair[side] = Some(index);
                }
            }
        }
        // A skipped read cannot nominate a move. Protect a readable
        // counterpart and the missing original until the next full scan.
        if incomplete
            && !unreadable.is_empty()
            && stamps[0].hash.is_some()
            && stamps[0].hash == stamps[1].hash
        {
            for side in 0..2 {
                if pair[side].is_none()
                    && let Some(other) = pair[1 - side]
                {
                    pair[side] = unreadable
                        .get(&(side, rows[other].rel.parent(), key(&stamps[side])))
                        .copied();
                }
            }
        }
        if let [Some(new), Some(old)] = pair
            && rows[new].rel.parent() == rows[old].rel.parent()
            && rows[new].compatible(job, stamps)
            && rows[new].sides[0].as_ref().unwrap().same(&stamps[0])
            && rows[old].sides[1].as_ref().unwrap().same(&stamps[1])
        {
            dual.insert(path, (new, old));
        }
    }

    let mut candidates = Vec::new();
    if !dual.is_empty() {
        // Path associations take precedence, even if the file at that
        // path has changed. A filtered path is not known to be missing.
        for row in rows {
            p.check()?;
            dual.remove(row.old_name());
        }
        if !dual.is_empty() {
            let excluded = scanner.excluded.lock_ok();
            let hidden: HashSet<String> = if excluded.is_empty() {
                HashSet::new()
            } else if dual.len() * 8 < excluded.len() {
                let mut needed = HashSet::new();
                for &path in dual.keys() {
                    let norm = names::key(path);
                    for (i, _) in norm.match_indices(std::path::MAIN_SEPARATOR) {
                        needed.insert(norm[..i].to_owned());
                    }
                    needed.insert(norm);
                    needed.insert(String::new());
                }
                let mut found = HashSet::new();
                for e in excluded.iter().filter(|e| !e.descended) {
                    let k = names::key(&e.path);
                    if needed.contains(&k) {
                        found.insert(k);
                        if found.len() == needed.len() {
                            break;
                        }
                    }
                }
                found
            } else {
                excluded
                    .iter()
                    .filter(|e| !e.descended)
                    .map(|e| names::key(&e.path))
                    .collect()
            };
            drop(excluded);
            for (path, (new, old)) in dual {
                p.check()?;
                if !hidden.is_empty() {
                    let norm = names::key(path);
                    let is_hidden = hidden.contains("")
                        || hidden.contains(&norm)
                        || norm
                            .match_indices(std::path::MAIN_SEPARATOR)
                            .any(|(i, _)| hidden.contains(&norm[..i]));
                    if is_hidden {
                        continue;
                    }
                }
                candidates.push(Candidate {
                    side: 0,
                    new,
                    old,
                    original: Some(path),
                });
            }
        }
    }
    for &(old, t) in single_sided {
        let row = &rows[old];
        let Some(before) = state.history.get(&row.rel) else {
            continue;
        };
        let side = 1 - t;
        if let Some(id) = before[side].file_id
            && let Some(&new) = arrivals.get(&(side, id))
            && row.compatible(job, before)
            && row.sides[t].as_ref().unwrap().same(&before[t])
            && rows[new].sides[side].as_ref().unwrap().same(&before[side])
        {
            candidates.push(Candidate {
                side,
                new,
                old,
                original: None,
            });
        }
    }
    Ok(candidates)
}

// A stable identifier that disagrees with the database rules out a
// fallback match. FTP IDs are session-scoped. ReFS fingerprints from
// another writer may use a different reduction of the 128-bit ID.
fn fallback_allowed(
    state: &PairState,
    side: usize,
    before: &Stamp,
    new: Option<&Row>,
    ids: &ShareIds,
) -> bool {
    if mounted_share(state, side) {
        return ids.unique(side, before)
            && new.is_none_or(|row| ids.unique(side, row.sides[side].as_ref().unwrap()));
    }
    if before.file_id.is_none() {
        return true;
    }
    if let Some(server) = state.server(side) {
        return server.address.protocol == remote::Protocol::Ftp;
    }
    #[cfg(windows)]
    if state.imported_history() || before.seconds_only {
        return new.is_none_or(|row| file_id::refs_index(&state.roots[side].join(row.path(side))));
    }
    false
}

#[derive(Default)]
struct Bucket {
    first: [Option<usize>; 2],
    extra: Vec<(usize, usize)>,
}

impl Bucket {
    fn add(&mut self, side: usize, index: usize) {
        if self.first[side].is_none() {
            self.first[side] = Some(index);
        } else {
            self.extra.push((side, index));
        }
    }
}

// Candidates are single-sided rows. For a linked computer use the same
// two independently computed digests as exact peer content comparison.
// Read failures still go through the normal per-entry retry/skip handler.
fn peer_digests(
    scanner: &Scanner<'_>,
    rows: &[Row],
    indices: impl Iterator<Item = usize>,
) -> Result<HashMap<usize, (Digest, [u8; 32])>> {
    let mut result = HashMap::new();
    let servers = [scanner.state.server(0), scanner.state.server(1)];
    if !servers.iter().flatten().any(|s| s.peer.is_some())
        || servers.iter().flatten().any(|s| s.peer.is_none())
    {
        return Ok(result);
    }
    let mut indices: Vec<_> = indices.collect();
    indices.sort_unstable();
    indices.dedup();
    let mut rest = indices.as_slice();
    while !rest.is_empty() {
        let mut bytes = 0usize;
        let count = rest
            .iter()
            .take(16384)
            .take_while(|&&i| {
                bytes += rows[i].rel.as_os_str().len();
                bytes <= 2 * 1024 * 1024
            })
            .count()
            .max(1);
        let (window, tail) = rest.split_at(count);
        rest = tail;
        for map in scanner.hash_sides(rows, window, true)? {
            for (idx, entry) in map {
                if let Ok((hash, Some(sha))) = entry {
                    result.insert(idx, (hash, sha));
                }
            }
        }
    }
    Ok(result)
}

pub(super) fn identify(rows: &mut Vec<Row>, scanner: &Scanner<'_>, incomplete: bool) -> Result<()> {
    let (job, state, p) = (scanner.job, scanner.state, scanner.progress);
    let Some(first) = rows.first() else {
        return Ok(());
    };
    let mode = job.mode_for(first.pair);
    if !job.detect_moves || mode == Mode::Custom {
        return Ok(());
    }
    // Without a baseline both sides contain only arrivals. The fallback
    // requires an old path for change-based rules, unlike a pure mirror.
    let rules = job.changes_for(first.pair);
    // A mirror can fold copy + delete into rename only if all requested
    // metadata is accounted for. Basic mode bits do not cover ACLs or xattrs.
    // In change-based modes a move is a logical update, not a copy shortcut.
    if rules.is_none() && job.metadata != Default::default() {
        return Ok(());
    }
    if rules.is_some() && state.history.is_empty() {
        return Ok(());
    }
    // Clean comparisons and one-sided imports are common. Collect single-sided
    // indices once so subsequent passes don't rescan the entire row list.
    let mut present = [false; 2];
    let mut single_sided = Vec::new();
    for (index, row) in rows.iter().enumerate() {
        if let Some(side) = single(row, state) {
            present[side] = true;
            single_sided.push((index, side));
        }
    }
    if present != [true, true] {
        return Ok(());
    }
    let mut candidates = by_identity(rows, &single_sided, scanner, incomplete)?;
    let matched: HashSet<_> = candidates.iter().flat_map(|c| [c.new, c.old]).collect();

    // Preserve unique matches for mirrors and baselines without stable IDs.
    // RFC 3659 unique is only guaranteed for the lifetime of one connection.
    // A new FTP session may therefore need the byte-verified fallback.
    let shared_precision = state.remote()
        || state.imported_history()
        || single_sided.iter().any(|&(index, side)| {
            let row = &rows[index];
            row.sides[side].as_ref().is_some_and(|s| s.seconds_only)
                || state
                    .history
                    .get(&row.rel)
                    .is_some_and(|before| before[0].seconds_only || before[1].seconds_only)
        });
    if rules.is_some() && matched.len() == single_sided.len() {
        // Every possible fallback is already in the confirmation batch.
        single_sided.clear();
    }
    let share_ids = if !single_sided.is_empty() && rules.is_some() {
        ShareIds::collect(state, rows, &single_sided, p)?
    } else {
        ShareIds::default()
    };
    let mut by_stamp = HashMap::new();
    for (index, side) in single_sided {
        p.check()?;
        let row = &rows[index];
        let stamp = row.sides[side].as_ref().unwrap();
        // As in FreeFileSync algorithm.cpp::sameSizeAndDate, compare
        // each side to its own baseline. The clocks need not agree.
        let (moving, time) = if rules.is_some() {
            if matched.contains(&index) {
                continue;
            }
            if let Some(before) = state.history.get(&row.rel) {
                let moving = 1 - side;
                if !row.compatible(job, before) || !stamp.same(&before[side]) {
                    continue;
                }
                if !fallback_allowed(state, moving, &before[moving], None, &share_ids) {
                    continue;
                }
                (moving, before[moving].modified)
            } else {
                (side, stamp.modified)
            }
        } else {
            (0, stamp.modified)
        };
        let entry = by_stamp
            .entry((
                moving,
                stamp.size,
                if shared_precision {
                    SystemTime::UNIX_EPOCH
                } else {
                    time
                },
                timestamp::seconds(time),
            ))
            .or_insert_with(Bucket::default);
        entry.add(side, index);
    }
    let row_count = rows.len();
    let mut removed: Vec<bool> = Vec::new();
    let mark_removed = |removed: &mut Vec<bool>, idx: usize| {
        if removed.is_empty() {
            removed.resize(row_count, false);
        }
        removed[idx] = true;
    };
    let mut stamp_pairs: Vec<[usize; 2]> = Vec::new();
    let mut hash_tasks: Vec<(usize, usize, usize)> = Vec::new();
    let mut bucket_count = 0usize;
    for ((_, size, _, _), bucket) in by_stamp {
        let [Some(left), Some(right)] = bucket.first else {
            continue;
        };
        if bucket.extra.is_empty() {
            stamp_pairs.push([left, right]);
        } else if rules.is_some() && size != 0 {
            let bid = bucket_count;
            bucket_count += 1;
            hash_tasks.push((bid, 0, left));
            hash_tasks.push((bid, 1, right));
            for (side, index) in bucket.extra {
                hash_tasks.push((bid, side, index));
            }
        }
    }
    // SFTP v3 and some older histories have no persistent ID. FTP unique
    // may change on reconnect and imported ReFS fingerprints may differ.
    // Split timestamp collisions by content in one parallel batch. A digest is
    // only a nomination: exact_row still checks each proposed pair.
    if !hash_tasks.is_empty() {
        let batch = peer_digests(
            scanner,
            rows,
            hash_tasks.iter().filter_map(|&(_, side, i)| {
                let row = &rows[i];
                (!row.omitted && row.sides[side].as_ref()?.hash.is_none()).then_some(i)
            }),
        )?;
        let hashes = hash_tasks
            .into_par_iter()
            .map(|(bid, side, index)| -> Result<_> {
                p.check()?;
                let row = &rows[index];
                let stamp = row.sides[side].as_ref().unwrap();
                let hash = match stamp.hash {
                    _ if row.omitted => None,
                    Some(hash) => Some(hash),
                    None if batch.contains_key(&index) => Some(batch[&index].0),
                    None => scanner.read_step(&row.rel, "读取移动候选文件", || {
                        row.validate_side(state, side, p, false)?;
                        row.content_hash(state, side, p)
                    })?,
                };
                Ok((bid, side, index, hash))
            })
            .collect::<Result<Vec<_>>>()?;
        let mut per_bucket: Vec<Vec<(usize, usize, Option<Digest>)>> =
            vec![Vec::new(); bucket_count];
        for (bid, side, index, hash) in hashes {
            per_bucket[bid].push((side, index, hash));
        }
        for bucket_hashes in per_bucket {
            // Any unreadable file could be the missing counterpart. Protect
            // the entire collision group from turning into new copy actions.
            if bucket_hashes.iter().any(|(_, _, digest)| digest.is_none()) {
                let mut excluded = scanner.excluded.lock_ok();
                for (_, index, digest) in bucket_hashes {
                    mark_removed(&mut removed, index);
                    if digest.is_some() {
                        excluded.push(Excluded {
                            pair: scanner.pair,
                            path: rows[index].rel.clone(),
                            scan_error: false,
                            descended: false,
                            can_include: false,
                            reason: "同大小、同时间的移动候选读取失败，已保留原记录".into(),
                        });
                    }
                }
                continue;
            }
            let mut grouped = HashMap::<Digest, Bucket>::new();
            for (side, index, hash) in bucket_hashes {
                let hash = hash.unwrap();
                // Keep the exact comparison tied to the values used for grouping.
                rows[index].sides[side].as_mut().unwrap().hash = Some(hash);
                grouped.entry(hash).or_default().add(side, index);
            }
            for b in grouped.into_values() {
                if let [Some(l), Some(r)] = b.first
                    && b.extra.is_empty()
                {
                    stamp_pairs.push([l, r]);
                }
            }
        }
    }
    for [l, r] in stamp_pairs {
        for (side, new, old) in [(0, l, r), (1, r, l)] {
            let t = 1 - side;
            let from = &rows[old];
            let to = &rows[new];
            if matched.contains(&new) || matched.contains(&old) {
                continue;
            }
            // A confirmed rename is an update, even if neither creating
            // nor deleting files is allowed. Only mirrors without a
            // baseline need an actual copy/delete pair to optimize.
            if rules.is_some() {
                let Some(before) = state.history.get(&from.rel) else {
                    continue;
                };
                if !fallback_allowed(state, side, &before[side], Some(to), &share_ids)
                    || state.history.contains_key(&to.rel)
                    || !from.compatible(job, before)
                    || !from.sides[t].as_ref().unwrap().same(&before[t])
                    || !to.sides[side].as_ref().unwrap().same(&before[side])
                {
                    continue;
                }
            } else {
                let to_stamp = to.sides[side].as_ref().unwrap();
                let from_stamp = from.sides[t].as_ref().unwrap();
                let same_time = state.remote()
                    || state.imported_history()
                    || to_stamp.seconds_only
                    || from_stamp.seconds_only
                    || to_stamp.modified == from_stamp.modified;
                if !same_time
                    || to.action.target() != Some(t)
                    || to.action.deletes()
                    || !from.action.deletes()
                    || from.action.target() != Some(t)
                {
                    continue;
                }
            }
            candidates.push(Candidate {
                side,
                new,
                old,
                original: None,
            });
            break;
        }
    }
    drop(matched);
    drop(share_ids);
    if candidates.is_empty() && removed.is_empty() {
        return Ok(());
    }
    let batch = if incomplete {
        HashMap::new()
    } else {
        peer_digests(
            scanner,
            rows,
            candidates.iter().flat_map(|c| [c.new, c.old]),
        )?
    };
    let confirm = |candidate: Candidate<'_>| -> Result<_> {
        p.check()?;
        let Candidate { side, new, old, .. } = candidate;
        let t = 1 - side;
        let current_ref = rows[new].sides[side].as_ref().unwrap();
        let previous_ref = rows[old].sides[t].as_ref().unwrap();
        if current_ref.size != previous_ref.size {
            return Ok(None);
        }
        let mut current = current_ref.clone();
        let mut previous = previous_ref.clone();
        let a = state.roots[side].join(&rows[new].rel);
        let b = state.roots[t].join(&rows[old].rel);
        if let (Some(&(a_hash, a_sha)), Some(&(b_hash, b_sha))) = (batch.get(&new), batch.get(&old))
        {
            ensure!(
                current.hash.is_none_or(|h| h == a_hash)
                    && previous.hash.is_none_or(|h| h == b_hash),
                "识别远程移动期间文件已改变，请重新比较"
            );
            ensure!(
                a_hash != b_hash || a_sha == b_sha,
                "内容不同但摘要相同，已停止比较"
            );
            if a_hash != b_hash
                || !single_link(state, side, rows[new].path(side))?
                || !single_link(state, t, rows[old].path(t))?
            {
                return Ok(None);
            }
            current.hash = Some(a_hash);
            previous.hash = Some(b_hash);
            return Ok(Some((current, previous)));
        }
        if state.remote() {
            let mut pair = [&rows[new]; 2];
            pair[t] = &rows[old];
            for (i, row) in pair.iter().enumerate() {
                row.validate_side(state, i, p, false)?;
                if !single_link(state, i, row.path(i))? {
                    return Ok(None);
                }
            }
            let digests = transfer::exact_row(pair, state, state.policy, p)?;
            if current.hash.is_some_and(|v| v != digests[side])
                || previous.hash.is_some_and(|v| v != digests[t])
            {
                bail!("识别远程移动期间文件已改变，请重新比较");
            }
            current.hash = Some(digests[side]);
            previous.hash = Some(digests[t]);
            return Ok((current.hash == previous.hash).then_some((current, previous)));
        }
        if !matching_files(&a, &b, &current, &previous)? {
            return Ok(None);
        }
        if state.policy.network_volume.contains(&true)
            || (cfg!(windows) && state.imported_history())
            || job.exact_content && job.compare_for(rows[new].pair) == Compare::Content
        {
            let [left, right] = transfer::exact_pair([a, b], current.size, state.policy, p)?;
            if current.hash.is_some_and(|v| v != left) || previous.hash.is_some_and(|v| v != right)
            {
                bail!("识别移动期间文件已改变，请重新比较");
            }
            current.hash = Some(left);
            previous.hash = Some(right);
        } else {
            for (stamp, path) in [(&mut current, a), (&mut previous, b)] {
                if stamp.hash.is_none() {
                    stamp.hash = Some(fingerprint(&path, p, state.policy.buffer)?);
                }
            }
        }
        Ok((current.hash == previous.hash).then_some((current, previous)))
    };
    let confirmed: Result<Vec<_>> = candidates
        .into_par_iter()
        .map(|candidate| {
            // With an incomplete content scan we can protect plausible
            // pairs, but cannot authorize any move or retry a skipped read.
            if incomplete {
                let current = rows[candidate.new].sides[candidate.side].as_ref().unwrap();
                let other = rows[candidate.old].sides[1 - candidate.side]
                    .as_ref()
                    .unwrap();
                if matches!((current.hash,other.hash),(Some(a),Some(b)) if a!=b) {
                    return Ok((candidate, Some(None)));
                }
                return Ok((candidate, None));
            }
            let path = &rows[candidate.new].rel;
            let result = scanner.read_step(path, "核对移动文件", || confirm(candidate))?;
            Ok((candidate, result))
        })
        .collect();
    for (
        Candidate {
            side,
            new,
            old,
            original,
        },
        result,
    ) in confirmed?
    {
        let Some(confirmed) = result else {
            // An I/O failure is not a negative match. Suppress the other
            // half too, or it could be copied back as an independent file.
            // Keep the original history available for a later retry.
            mark_removed(&mut removed, new);
            mark_removed(&mut removed, old);
            let mut excluded = scanner.excluded.lock_ok();
            // read_step already records its own failed path. Keep all
            // additional names, including the absent historical name.
            for path in [old, new]
                .into_iter()
                .filter(|&i| !rows[i].omitted && (i != new || incomplete))
                .map(|i| rows[i].rel.as_path())
                .chain(original)
            {
                excluded.push(Excluded {
                    pair: scanner.pair,
                    path: path.to_owned(),
                    scan_error: false,
                    descended: false,
                    can_include: false,
                    reason: format!(
                        "移动配对核对失败，已保留原记录：{}",
                        rows[new].rel.display()
                    )
                    .into(),
                });
            }
            continue;
        };
        let Some((current, previous)) = confirmed else {
            continue;
        };
        // An arrival at a deferred path is a conflict, even if it has the
        // identity and content of a different synced file. Protect both
        // endpoints, retaining their separate records until resolved.
        if !state.deferred.is_empty()
            && [new, old]
                .iter()
                .any(|&i| state.deferred.contains_key(rows[i].old_name()))
        {
            for i in [new, old] {
                rows[i].suggested = Action::Conflict;
                rows[i].choose(Action::Conflict);
            }
            continue;
        }
        let t = 1 - side;
        let path = rows[old].rel.clone();
        let row = &mut rows[new];
        row.diff = Diff::Moved;
        row.names = Some(Box::new(RowNames {
            previous: Some(Box::from(original.unwrap_or(&path))),
            alternate: Some((t, path)),
        }));
        row.sides[side] = Some(current);
        row.sides[t] = Some(previous);
        // A move modifies the name. It obeys the update rule even when
        // create and delete have independent directions.
        if let Some(rules) = rules {
            row.suggested = if original.is_some() && rules.0[0][1] != rules.0[1][1] {
                Action::Conflict
            } else {
                row.directional(rules.0[side][1])
            };
            row.choose(row.suggested);
        }
        mark_removed(&mut removed, old);
    }
    if !removed.is_empty() {
        let mut i = 0;
        rows.retain(|_| {
            let keep = !removed[i];
            i += 1;
            keep
        });
    }
    Ok(())
}

pub(super) fn matching_files(a: &Path, b: &Path, left: &Stamp, right: &Stamp) -> Result<bool> {
    let meta = [fs::symlink_metadata(a)?, fs::symlink_metadata(b)?];
    for ((path, stamp), m) in [(a, left), (b, right)].into_iter().zip(&meta) {
        ensure!(
            m.is_file() && !special(m) && m.len() == stamp.size && m.modified()? == stamp.modified,
            "识别移动期间文件已改变：{}",
            path.display()
        );
        #[cfg(windows)]
        let id = if stamp.file_id.is_some() {
            file_id::at(path)
        } else if file_id::single(path)? {
            None
        } else {
            return Ok(false);
        };
        #[cfg(not(windows))]
        let id = file_id::metadata(m);
        if stamp.file_id.is_some() && id != stamp.file_id {
            return Ok(false);
        }
        #[cfg(unix)]
        if std::os::unix::fs::MetadataExt::nlink(m) > 1 {
            return Ok(false);
        }
    }
    Ok(meta[0].permissions() == meta[1].permissions())
}
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn rename(from: &Path, to: &Path) -> std::io::Result<()> {
    use rustix::{
        fs::{CWD, RenameFlags, renameat_with},
        io::Errno,
    };
    match renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE) {
        Ok(()) => Ok(()),
        Err(Errno::INVAL | Errno::NOSYS | Errno::OPNOTSUPP) => match fs::symlink_metadata(to) {
            Ok(_) => Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "目标路径已存在",
            )),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => fs::rename(from, to),
            Err(e) => Err(e),
        },
        Err(e) => Err(e.into()),
    }
}
#[cfg(windows)]
pub(crate) fn rename(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::MoveFileExW;
    let wide = |p: &Path| {
        p.as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect::<Vec<_>>()
    };
    let (from, to) = (wide(from), wide(to));
    // SAFETY: Both path buffers are NUL-terminated and outlive this call.
    if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), 0) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub(crate) fn rename(from: &Path, to: &Path) -> std::io::Result<()> {
    fs::hard_link(from, to)?;
    fs::remove_file(from)
}

pub(super) fn single_link(state: &PairState, side: usize, rel: &Path) -> Result<bool> {
    Ok(state.server(side).is_some() || single_local_link(&state.roots[side].join(rel))?)
}

pub(super) fn single_local_link(path: &Path) -> std::io::Result<bool> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(fs::symlink_metadata(path)?.nlink() == 1)
    }
    #[cfg(windows)]
    {
        file_id::single(path)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        Ok(false)
    }
}
