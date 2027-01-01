//! Preflight applies only to the confirmed selection. Space is estimated
//! independently for each volume, including temporary files and archives.
use super::*;
use crate::model::Deletion;

// Final non-blocking check. Waiting and stale takeover happen in dir_lock.
pub(crate) fn check_ffs_lock(root: &Path) -> Result<()> {
    check_other_locks(root, false)
}

pub(super) fn check_other_locks(root: &Path, owns_standard: bool) -> Result<()> {
    for name in ["sync.ffs_lock", ".sync.ffs_lock"]
        .into_iter()
        .skip(usize::from(owns_standard))
    {
        let path = root.join(name);
        match fs::symlink_metadata(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("无法检查目录锁：{}", path.display())),
            Ok(_) => bail!(
                "发现 FreeFileSync 目录锁，请等待原任务完成后重新比较：{}",
                path.display()
            ),
        }
    }
    Ok(())
}
pub(super) fn writer(root: &Path) -> Result<crate::lock::Exclusive> {
    check_ffs_lock(root)?;
    let rel = Path::new(".shadowfilesync/writer.lock");
    apply::check_parents(root, rel, true)?;
    let path = root.join(rel);
    apply::metadata(&path)?;
    let mut opts = File::options();
    opts.read(true).write(true).create(true).truncate(false);
    let handle = crate::safety::open_nofollow(&path, &mut opts)
        .with_context(|| format!("无法创建同步锁 {}", path.display()))?;
    crate::lock::Exclusive::acquire(handle)
        .with_context(|| format!("另一同步进程正在写入 {}", root.display()))
}

// Count each pair at most once, even if both sides use the same root.
pub(super) fn shared_roots(plan: &Plan) -> std::collections::HashSet<&Path> {
    let mut shared = std::collections::HashSet::new();
    if plan.pairs.len() > 1 {
        let mut seen = std::collections::HashSet::with_capacity(plan.pairs.len() * 2);
        for state in &plan.pairs {
            let [left, right] = &state.roots;
            if !seen.insert(left) {
                shared.insert(left.as_path());
            }
            if left != right && !seen.insert(right) {
                shared.insert(right.as_path());
            }
        }
    }
    shared
}

pub(super) fn acquire(
    plan: &Plan,
    actions: &[&Row],
    shared: &std::collections::HashSet<&Path>,
    skipped: &std::collections::HashSet<usize>,
    p: &Progress,
) -> Result<dir_lock::Writers> {
    let mut roots = std::collections::BTreeSet::new();
    for r in actions {
        let side = r.action.target().unwrap();
        if plan.pairs[r.pair].server(side).is_none() {
            roots.insert(&plan.pairs[r.pair].roots[side]);
        }
    }
    if plan.job.portable_history {
        for (i, state) in plan.pairs.iter().enumerate() {
            if skipped.contains(&i) {
                continue;
            }
            let active = plan.wants_root(i);
            if state.tracked && (active || !plan.limited && state.exists(0) && state.exists(1)) {
                roots.extend(state.roots.iter().filter(|r| !remote::is_path(r)));
            }
        }
    }
    for (i, state) in plan.pairs.iter().enumerate() {
        if skipped.contains(&i) {
            continue;
        }
        for (side, root) in state.roots.iter().enumerate() {
            if !roots.contains(root)
                && !shared.contains(root.as_path())
                && versions::existing_retention_root(plan, i, side)?
            {
                roots.insert(root);
            }
        }
    }
    for &root in &roots {
        ensure!(
            plan.copy_destination.is_some() || !shared.contains(root.as_path()),
            "不能向多组共用的源目录写入，请检查手动指定的同步方向：{}",
            root.display()
        );
    }
    let mut targets = roots
        .into_iter()
        .cloned()
        .collect::<std::collections::BTreeSet<_>>();
    for row in actions {
        let side = row.action.target().unwrap();
        if let Some(root) = row.external_root(side, row.action.deletes() || row.moves_only()) {
            targets.insert(root.to_owned());
        }
    }
    if !plan.job.lock_directories {
        return Ok(dir_lock::Writers::default());
    }
    dir_lock::Writers::hold(&targets, p)
}

#[derive(Default)]
struct Budget {
    new: u64,
    // The old data of a permanent replacement can only be reclaimed once
    // its temporary file has been completely written.
    largest: Vec<u64>,
    peak_batch: u64,
}
impl Budget {
    fn reserve(&mut self, size: u64, replace: u64, lanes: usize) {
        self.new = self.new.saturating_add(size.saturating_sub(replace));
        let lanes = lanes.max(1);
        let hold = size.min(replace);
        if hold > 0
            && (self.largest.len() < lanes || self.largest.last().is_some_and(|&min| hold > min))
        {
            self.largest.push(hold);
            self.largest.sort_unstable_by(|a, b| b.cmp(a));
            self.largest.truncate(lanes);
        }
    }
    fn bytes(&self) -> u64 {
        let ordinary = self.largest.iter().copied().fold(0u64, u64::saturating_add);
        self.new.saturating_add(ordinary.max(self.peak_batch))
    }
}

fn estimate_pending<'a>(
    plan: &'a Plan,
    actions: &[&'a Row],
    archives: &'a versions::Archives,
) -> HashMap<(usize, usize, &'a Path), (Budget, u64)> {
    let mut pending: HashMap<(usize, usize, &'a Path), (Budget, u64)> = HashMap::new();
    for row in actions {
        if row.is_dir() || row.moves_only() {
            continue;
        }
        let t = row.action.target().unwrap();
        if plan.pairs[row.pair].server(t).is_some() {
            if let Some(base) = archives.local_base(row.pair, t)
                && let Some(old) = &row.sides[t]
            {
                let (_, size) = pending.entry((row.pair, t, base)).or_default();
                *size = size.saturating_add(old.size);
            }
            continue;
        }
        let target = row
            .volume_root(t, row.action.deletes())
            .unwrap_or(&plan.pairs[row.pair].roots[t]);
        let (budget, archived) = pending.entry((row.pair, t, target)).or_default();
        let rule = plan.job.protection_for(row.pair);
        let old = if row.action.deletes() {
            row.entry_stamp(t).size
        } else {
            row.sides[t].as_ref().map_or(0, |s| s.size)
        };
        if rule.deletion == Deletion::Versions
            && (!rule.folder.is_empty() || target != plan.pairs[row.pair].roots[t])
        {
            *archived = archived.saturating_add(old);
        }
        if !row.action.deletes() {
            let reclaim = if rule.deletion == Deletion::Permanent {
                old
            } else {
                0
            };
            budget.reserve(
                row.sides[1 - t].as_ref().unwrap().size,
                reclaim,
                plan.transfer_policy(row).workers,
            );
        }
    }
    let record_batch_hold = |pending: &mut HashMap<(usize, usize, &'a Path), (Budget, u64)>,
                             pair: usize,
                             batch: &[&Row]| {
        let mut holds = [0u64; 2];
        for row in batch {
            let t = row.action.target().unwrap();
            if let Some(old) = &row.sides[t] {
                holds[t] =
                    holds[t].saturating_add(old.size.min(row.sides[1 - t].as_ref().unwrap().size));
            }
        }
        for (side, hold) in holds.into_iter().enumerate() {
            if let Some((budget, _)) =
                pending.get_mut(&(pair, side, plan.pairs[pair].roots[side].as_path()))
            {
                budget.peak_batch = budget.peak_batch.max(hold);
            }
        }
    };
    // The action list is already sorted in execution order. Each Linux
    // batch (or shared-HDD wave) keeps all old targets until every temporary
    // file is flushed.
    let files = &actions[actions
        .partition_point(|r| r.is_dir() && !r.action.deletes() && !r.moves_only())
        ..actions.partition_point(|r| !r.action.deletes() && !(r.is_dir() && r.moves_only()))];
    for group in files.chunk_by(|a, b| {
        a.pair == b.pair && plan.transfer_policy(a).workers == plan.transfer_policy(b).workers
    }) {
        let pair = group[0].pair;
        if plan.job.protection_for(pair).deletion != Deletion::Permanent {
            continue;
        }
        let eligible = group.partition_point(|r| plan.can_batch(r));
        let rest = if eligible >= apply::BATCH_MIN && plan.batch_limit() >= apply::BATCH_MIN {
            for batch in apply::batches(plan, &group[..eligible]) {
                record_batch_hold(&mut pending, pair, batch);
            }
            &group[eligible..]
        } else {
            group
        };
        #[cfg(target_os = "linux")]
        if rest.iter().filter(|r| plan.can_hdd_batch(r)).count() >= apply::HDD_BATCH_MIN {
            for run in rest.chunk_by(|a, b| plan.can_hdd_batch(a) == plan.can_hdd_batch(b)) {
                if plan.can_hdd_batch(run[0]) && run.len() >= 2 {
                    for wave in apply::hdd_batches(run) {
                        record_batch_hold(&mut pending, pair, wave);
                    }
                }
            }
        }
        #[cfg(not(target_os = "linux"))]
        let _ = rest;
    }
    pending
}

pub(super) fn check_space(
    plan: &Plan,
    actions: &[&Row],
    archives: &versions::Archives,
) -> Result<()> {
    let mut demands: HashMap<String, (u64, u64, PathBuf)> = HashMap::new();
    let pending = estimate_pending(plan, actions, archives);
    let mut add = |id: String, free: u64, size: u64, path: &Path| {
        let (total, available, _) = demands
            .entry(id)
            .or_insert_with(|| (0, free, path.to_owned()));
        *total = total.saturating_add(size);
        *available = free.min(*available);
    };
    for ((i, t, target), (budget, archive_size)) in pending {
        let local = plan.pairs[i]
            .server(t)
            .is_none()
            .then(|| crate::storage::capacity(target))
            .flatten();
        if archive_size > 0
            && let Some(dst) = archives.local_base(i, t)
            && let Some(archive) = crate::storage::capacity(dst)
            && local
                .as_ref()
                .is_none_or(|volume| !volume.same_mount(&archive))
        {
            add(archive.volume, archive.free, archive_size, dst);
        }
        if let Some(volume) = local {
            add(volume.volume, volume.free, budget.bytes(), target);
        }
    }
    for (needed, free, root) in demands.into_values() {
        ensure!(
            needed <= free,
            "空间不足，{} 所在卷预计需要 {:.1} MiB，当前可用 {:.1} MiB",
            root.display(),
            needed as f64 / 1048576.,
            free as f64 / 1048576.
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn disk_estimate_includes_concurrent_staging_and_net_growth() {
        let mut budget = Budget::default();
        for (size, old) in [(12, 10), (32, 50), (8, 8), (100, 0)] {
            budget.reserve(size, old, 2);
        }
        assert_eq!(budget.bytes(), 144);
        budget.peak_batch = 50;
        assert_eq!(budget.bytes(), 152);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_preflight_accounts_for_hdd_batch_staging_overlap() {
        use crate::storage::{Medium, Relation};
        let tmp = tempfile::tempdir().unwrap();
        let left = tmp.path().join("left");
        let right = tmp.path().join("right");
        let data = tmp.path().join("data");
        fs::create_dir(&left).unwrap();
        fs::create_dir(&right).unwrap();

        let t1 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let t2 = t1 + Duration::from_secs(60);
        let file_size = 300 * 1024usize;
        for i in 0..8usize {
            let name = format!("f{i:02}.bin");
            let src = left.join(&name);
            let dst = right.join(&name);
            fs::write(&src, vec![0x11; file_size]).unwrap();
            fs::write(&dst, vec![0x22; file_size]).unwrap();
            File::options()
                .write(true)
                .open(&src)
                .unwrap()
                .set_modified(t2)
                .unwrap();
            File::options()
                .write(true)
                .open(&dst)
                .unwrap()
                .set_modified(t1)
                .unwrap();
        }

        let mut job = Job {
            mode: Mode::Mirror,
            ..Default::default()
        };
        job.protection.deletion = Deletion::Permanent;
        job.pairs[0] = crate::model::Pair {
            local: crate::model::Overrides::default(),
            left: left.display().to_string(),
            right: right.display().to_string(),
        };
        job.pairs[0].local.io.left = Medium::Hdd;
        job.pairs[0].local.io.right = Medium::Hdd;
        job.pairs[0].local.io.relation = Relation::Shared;

        let p = Progress::default();
        let mut plan = compare(job, &data, &p).unwrap();
        plan.pairs[0].policy.reflink = false;
        let writes: Vec<&Row> = plan.rows.iter().filter(|r| r.active()).collect();
        assert_eq!(writes.len(), 8);
        assert!(
            writes
                .iter()
                .all(|r| !plan.can_batch(r) && plan.can_hdd_batch(r))
        );

        let archives = versions::Archives::prepare(
            &plan,
            &writes,
            &std::collections::HashSet::new(),
            &mut remote::CreatedParents::default(),
            &p,
        )
        .unwrap();
        let pending = estimate_pending(&plan, &writes, &archives);
        let (budget, _) = &pending[&(0, 1, plan.pairs[0].roots[1].as_path())];
        assert_eq!(budget.peak_batch, (8 * file_size) as u64);
        assert_eq!(budget.bytes(), (8 * file_size) as u64);
    }
}
