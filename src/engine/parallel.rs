//! FreeFileSync config.cpp merges Threads by maximum per device. Pairs with equal worker
//! limits share their pool across scans and transfers. Within a pair use the
//! tighter configured bound for work touching both endpoints.
use super::*;

pub(super) fn key(anchor: &roots::Anchor, devices: &mut crate::storage::Devices) -> Option<String> {
    if let Some(server) = &anchor.server {
        let addr = &server.address;
        let scheme = match addr.protocol {
            remote::Protocol::Ftp => "ftp",
            remote::Protocol::Sftp => "sftp",
            remote::Protocol::Drive => "gdrive",
            remote::Protocol::Mtp => "mtp",
            remote::Protocol::Peer => "peer",
        };
        Some(format!("{scheme}:{}", addr.account()))
    } else {
        devices.scheduling_key(anchor.path())
    }
}

// RPCs spend most of their lifetime waiting for the server. Use separate
// limits for mounts and connection-based services, even on low-core clients.
// Pair settings and per-device caps take precedence in configure().
fn network_workers(policy: Policy, protocols: [Option<remote::Protocol>; 2]) -> usize {
    use crate::storage::{Medium::*, Relation};
    use remote::Protocol::{Drive, Ftp, Sftp};
    // FTP relay jobs share one file worker pool across both endpoints.
    if protocols.contains(&Some(Ftp)) {
        return 10;
    }
    if protocols.contains(&Some(Sftp)) {
        return remote::DEFAULT_SFTP_CHANNELS as usize;
    }
    if !matches!(policy.left, Network) && !matches!(policy.right, Network)
        || matches!(policy.left, Hdd)
        || matches!(policy.right, Hdd)
        || protocols
            .iter()
            .flatten()
            .any(|proto| !matches!(proto, Drive))
    {
        return policy.workers;
    }
    if protocols.contains(&Some(Drive)) || policy.relation == Relation::Shared {
        8
    } else {
        12
    }
}

#[test]
fn automatic_file_workers_for_network_pairs() {
    use crate::storage::{Medium, Relation, Tuning};
    use remote::Protocol::{Drive, Ftp, Sftp};
    let policy = Policy::for_roots(
        Path::new("."),
        Path::new("."),
        &Tuning {
            left: Medium::Network,
            right: Medium::Ssd,
            relation: Relation::Separate,
            ..Default::default()
        },
    );
    for other in [None, Some(Ftp), Some(Sftp), Some(Drive)] {
        assert_eq!(network_workers(policy, [other, Some(Ftp)]), 10);
        assert_eq!(network_workers(policy, [Some(Ftp), other]), 10);
    }
    assert_eq!(network_workers(policy, [None, Some(Sftp)]), 8);
    assert_eq!(network_workers(policy, [Some(Drive), None]), 8);
    assert_eq!(network_workers(policy, [None, None]), 12);
}

pub(super) fn configure(
    job: &Job,
    pairs: &mut [PairState],
    devices: &mut crate::storage::Devices,
    at: crate::paths::Instant,
) {
    for (state, pair) in pairs.iter_mut().zip(&job.pairs) {
        if pair.local.io.workers == 0 {
            let protocols = [0, 1].map(|side| state.server(side).map(|s| s.address.protocol));
            // chan=N applies to directory traversal. File concurrency is
            // configured separately through the per-pair and device limits.
            state.policy.workers = network_workers(state.policy, protocols);
        }
    }
    if job
        .pairs
        .iter()
        .enumerate()
        .all(|(i, p)| p.local.io.device_workers == [0, 0] && job.protection_for(i).workers == 0)
    {
        return;
    }
    let keys: Vec<_> = pairs
        .iter()
        .map(|state| state.anchors.each_ref().map(|a| key(a, devices)))
        .collect();
    let mut vault_keys = vec![None; pairs.len()];
    let mut caps = HashMap::new();
    let mut record = |id: Option<String>, n: u8| {
        if let Some(id) = id
            && n != 0
        {
            let cap = caps.entry(id).or_insert(0);
            *cap = (*cap).max(n.min(32));
        }
    };
    for (i, ids) in keys.iter().enumerate() {
        let io = &job.pairs[i].local.io;
        for (side, id) in ids.iter().enumerate() {
            if pairs[i].empty_side != Some(side) {
                record(id.clone(), io.device_workers[side]);
            }
        }
        let rule = job.protection_for(i);
        if !rule.folder.is_empty()
            && rule.deletion == crate::model::Deletion::Versions
            && let Ok((_, anchor)) = roots::Anchor::endpoint(&rule.folder, at)
        {
            vault_keys[i] = key(&anchor, devices);
            record(vault_keys[i].clone(), rule.workers);
        }
    }
    for (i, (state, ids)) in pairs.iter_mut().zip(keys).enumerate() {
        let io = &job.pairs[i].local.io;
        let rule = job.protection_for(i);
        if rule.deletion == crate::model::Deletion::Versions {
            let limit = vault_keys[i]
                .as_ref()
                .and_then(|key| caps.get(key))
                .copied()
                .unwrap_or(rule.workers);
            state.archive_workers = (limit > 0).then_some(usize::from(limit.min(32)));
        }
        if io.workers != 0 {
            continue;
        }
        let limit = ids
            .iter()
            .enumerate()
            .filter(|(side, _)| Some(*side) != state.empty_side)
            .filter_map(|(side, id)| {
                let value = id
                    .as_ref()
                    .and_then(|key| caps.get(key))
                    .copied()
                    .unwrap_or(io.device_workers[side]);
                (value != 0).then_some(value.min(32))
            })
            .min();
        if let Some(n) = limit {
            state.policy.workers = usize::from(n);
            state.policy.manual = true;
        }
    }
}

// Keep a single pool for equal limits. Different pools may overlap only
// when their endpoints are known to be independent. Followed links and
// custom vaults can add devices outside the pair, so keep those isolated.
struct Group {
    range: std::ops::Range<usize>,
    policy: Policy,
    devices: Option<std::collections::HashSet<String>>,
}

fn batch_len(groups: &[Group]) -> usize {
    let mut used = std::collections::HashSet::new();
    let mut threads = 0;
    for (index, group) in groups.iter().enumerate() {
        threads += group.policy.workers;
        let Some(ids) = &group.devices else {
            return index.max(1);
        };
        if threads > 32 || ids.iter().any(|id| !used.insert(id)) {
            return index.max(1);
        }
    }
    groups.len()
}

pub(super) fn run<T: Sync, R: Send>(
    job: &Job,
    pairs: &[PairState],
    workers: &mut Workers,
    items: &[T],
    identify: impl Fn(usize, &T) -> (usize, Policy),
    work: impl Fn(usize, &[T]) -> Result<R> + Sync,
) -> Result<Vec<R>> {
    let mut groups: Vec<Group> = Vec::new();
    for (i, item) in items.iter().enumerate() {
        let (_, policy) = identify(i, item);
        if groups
            .last()
            .is_none_or(|g| g.policy.workers != policy.workers)
        {
            groups.push(Group {
                range: i..i,
                policy,
                devices: None,
            });
        }
        let group = groups.last_mut().unwrap();
        group.range.end = i + 1;
    }
    let mut devices = crate::storage::Devices::default();
    if groups.len() > 1 {
        for group in &mut groups {
            let mut seen_pairs = std::collections::BTreeSet::new();
            for idx in group.range.clone() {
                seen_pairs.insert(identify(idx, &items[idx]).0);
            }
            group.devices = seen_pairs.into_iter().try_fold(
                std::collections::HashSet::new(),
                |mut ids, pair| {
                    if job.links_for(pair) == LinkMode::Follow
                        || !job.protection_for(pair).folder.is_empty()
                    {
                        return None;
                    }
                    for anchor in &pairs[pair].anchors {
                        ids.insert(key(anchor, &mut devices)?);
                    }
                    Some(ids)
                },
            );
        }
    }
    let mut results = Vec::with_capacity(groups.len());
    let mut remaining = groups.as_slice();
    while !remaining.is_empty() {
        let (batch, rest) = remaining.split_at(batch_len(remaining));
        remaining = rest;
        let execute = |group: &Group, workers: &mut Workers| {
            workers
                .for_policy(group.policy)?
                .install(|| work(group.range.start, &items[group.range.clone()]))
        };
        if let [one] = batch {
            results.push(execute(one, workers)?);
        } else {
            *workers = Workers::new(job.background_priority);
            let concurrent: Result<Vec<_>> = std::thread::scope(|scope| {
                let handles: Vec<_> = batch
                    .iter()
                    .map(|group| {
                        scope.spawn(|| execute(group, &mut Workers::new(job.background_priority)))
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|h| {
                        h.join()
                            .unwrap_or_else(|_| Err(anyhow::anyhow!("并行工作线程异常中止")))
                    })
                    .collect()
            });
            results.extend(concurrent?);
        }
    }
    Ok(results)
}

// Each entry contains all the catalogs for one root. Keep them together,
// then distribute whole roots over a bounded number of workers per device.
// If probing failed we cannot prove that devices are independent.
pub(super) fn catalog_lanes<T>(groups: Vec<(Option<String>, usize, Vec<T>)>) -> Vec<Vec<T>> {
    let unknown = groups.iter().any(|(key, _, _)| key.is_none());
    let mut devices = HashMap::<_, (usize, Vec<Vec<T>>)>::new();
    for (key, limit, entries) in groups {
        let (cap, roots) = devices
            .entry(if unknown { None } else { key })
            .or_insert_with(|| (32, vec![]));
        *cap = (*cap).min(limit.max(1));
        roots.push(entries);
    }
    let mut lanes = vec![];
    for (limit, roots) in devices.into_values() {
        let start = lanes.len();
        for (i, entries) in roots.into_iter().enumerate() {
            if i < limit {
                lanes.push(entries);
            } else {
                lanes[start + i % limit].extend(entries);
            }
        }
    }
    lanes
}

#[test]
fn catalog_limits_are_local_to_the_volume_or_remote_account() {
    let groups = |last| {
        vec![
            (Some("slow".into()), 1, vec![1, 2]),
            (Some("slow".into()), 3, vec![3]),
            (Some("fast".into()), 2, vec![4, 5]),
            (Some("fast".into()), 2, vec![6]),
            (last, 2, vec![7]),
        ]
    };
    let mut lanes = catalog_lanes(groups(Some("fast".into())));
    lanes.sort();
    assert_eq!(lanes, [vec![1, 2, 3], vec![4, 5, 7], vec![6]]);
    assert_eq!(catalog_lanes(groups(None)), [vec![1, 2, 3, 4, 5, 6, 7]]);
}
