//! Like FreeFileSync's versioning.cpp, create missing parents only when
//! archiving an existing item. Never create a vault for a retention scan.
use super::*;
use std::collections::{BTreeMap, HashSet};

struct Vault {
    anchor: roots::Anchor,
    pairs: HashSet<usize>,
}

#[derive(Default)]
pub(in crate::engine) struct Vaults(BTreeMap<PathBuf, Vault>);

pub(super) fn archives(row: &Row, side: usize) -> bool {
    row.action.target() == Some(side)
        && (!row.is_dir() || row.follows_leaf(side))
        && !row.moves_only()
        && row.sides[side].is_some()
}

impl Vault {
    fn needs(&self, row: &Row) -> bool {
        row.active()
            && self.pairs.contains(&row.pair)
            && row.action.target().is_some_and(|side| archives(row, side))
    }

    fn check(&self, root: &Path, plan: &Plan) -> Result<()> {
        ensure!(!roots::overlap(root, &plan.data), "版本目录与应用数据重叠");
        for pair in &plan.pairs {
            for (anchor, path) in pair.anchors.iter().zip(&pair.roots) {
                if path.as_os_str().is_empty() {
                    continue;
                }
                ensure!(
                    !roots::overlap(path, root) && !anchor.alias_overlap(path, &self.anchor, root),
                    "版本目录与同步目录或链接目标重叠：{}",
                    root.display()
                );
            }
        }
        for path in plan
            .external_targets
            .keys()
            .filter(|path| !path.as_os_str().is_empty())
        {
            let alias = !remote::is_path(path)
                && roots::Anchor::local(path.clone())
                    .is_ok_and(|a| a.alias_overlap(path, &self.anchor, root));
            ensure!(
                !roots::overlap(path, root) && !alias,
                "版本目录与同步目录或链接目标重叠：{}",
                root.display()
            );
        }
        Ok(())
    }

    // Re-resolve every spelling, including aliases shared by multiple
    // pairs. Never lock one directory and later archive to a different one.
    fn verify_paths(&self, root: &Path, plan: &Plan, p: &Progress) -> Result<()> {
        self.anchor.verify_local()?;
        self.anchor.verify_drive(p)?;
        for &pair in &self.pairs {
            let phrase = &plan.job.protection_for(pair).folder;
            let (current, _) = roots::Anchor::endpoint(phrase, plan.at)?;
            ensure!(current == root, "版本目录已改变，请重新比较");
        }
        Ok(())
    }

    fn create(
        &self,
        root: &Path,
        plan: &Plan,
        parents: &mut remote::CreatedParents,
        creation: &mut remote::RootCreation,
        local_created: &mut bool,
        p: &Progress,
    ) -> Result<bridge::Guard> {
        self.check(root, plan)?;
        retry::run(&plan.job, p, || {
            self.verify_paths(root, plan, p)?;
            if let Some(server) = &self.anchor.server {
                ensure!(
                    !server.address.shortcuts,
                    "跟随快捷方式的连接不能用作版本目录"
                );
                return creation
                    .resume(
                        server,
                        self.anchor.path(),
                        parents,
                        plan.job.lock_directories,
                        p,
                    )
                    .map(bridge::Guard::Server);
            }
            let parent = self.anchor.path();
            check_parents(parent, root.strip_prefix(parent)?, true)?;
            p.check()?;
            if !*local_created {
                fs::create_dir(root)
                    .with_context(|| format!("无法新建版本目录 {}", root.display()))?;
                *local_created = true;
            }
            self.anchor.verify_local()?;
            ensure!(
                apply::metadata(root)?.is_some_and(|m| m.is_dir()) && root.canonicalize()? == root,
                "新建版本目录已改变"
            );
            let guard = if plan.job.lock_directories {
                let path = root.to_owned();
                dir_lock::Writers::hold([&path], p)?
            } else {
                dir_lock::Writers::default()
            };
            Ok(bridge::Guard::Local(guard))
        })
    }
}

impl Vaults {
    pub(in crate::engine) fn paths(&self) -> impl Iterator<Item = &PathBuf> {
        self.0.keys()
    }

    pub(super) fn bases(&self) -> HashMap<usize, &Path> {
        self.0
            .iter()
            .flat_map(|(base, vault)| vault.pairs.iter().map(move |&i| (i, base.as_path())))
            .collect()
    }

    pub(in crate::engine) fn inspect(
        job: &Job,
        pairs: &[PairState],
        at: crate::paths::Instant,
        p: &Progress,
    ) -> Result<Self> {
        let mut result = Self::default();
        let mut known = HashMap::new();
        for (i, pair) in pairs.iter().enumerate() {
            let rule = job.protection_for(i);
            if pair.empty_side.is_some()
                || rule.deletion != Deletion::Versions
                || rule.folder.is_empty()
            {
                continue;
            }
            rule.validate()?;
            let phrase = &rule.folder;
            if let Some(root) = known.get(phrase) {
                result.0.get_mut(root).unwrap().pairs.insert(i);
                continue;
            }
            if !remote::is_remote(phrase) {
                ensure!(
                    crate::paths::resolve(phrase, at)?.is_absolute(),
                    "版本目录需使用绝对路径"
                );
            }
            let (root, anchor) =
                retry::run(job, p, || roots::Anchor::sync_endpoint(phrase, at, p))?;
            ensure!(
                !pairs
                    .iter()
                    .flat_map(|pair| pair.anchors.iter().zip(&pair.roots))
                    .any(|(a, path)| !path.as_os_str().is_empty()
                        && a.alias_overlap(path, &anchor, &root)),
                "版本目录与同步目录重叠"
            );
            ensure!(
                !result.0.iter().any(|(path, v)| {
                    path != &root
                        && (roots::overlap(path, &root)
                            || v.anchor.alias_overlap(path, &anchor, &root))
                }),
                "版本目录相互重叠"
            );
            known.insert(phrase.clone(), root.clone());
            let entry = result.0.entry(root).or_insert_with(|| Vault {
                anchor,
                pairs: HashSet::new(),
            });
            entry.pairs.insert(i);
        }
        Ok(result)
    }

    pub(in crate::engine) fn missing<'a>(
        &'a self,
        rows: &'a [Row],
    ) -> impl Iterator<Item = &'a Path> {
        self.0
            .iter()
            .filter(move |(path, v)| v.anchor.path() != *path && rows.iter().any(|r| v.needs(r)))
            .map(|(path, _)| path.as_path())
    }

    pub(super) fn prepare(
        &self,
        plan: &Plan,
        actions: &[&Row],
        skipped: &HashSet<usize>,
        guards: &mut HashMap<PathBuf, bridge::Guard>,
        parents: &mut remote::CreatedParents,
        p: &Progress,
    ) -> Result<HashSet<usize>> {
        let mut unused = HashSet::new();
        for (root, vault) in &self.0 {
            if vault.pairs.iter().all(|i| skipped.contains(i)) {
                continue;
            }
            vault.check(root, plan)?;
            ensure!(
                !self.0.iter().any(|(other, v)| {
                    other != root
                        && (roots::overlap(other, root)
                            || v.anchor.alias_overlap(other, &vault.anchor, root))
                }),
                "版本目录相互重叠"
            );
            if vault.anchor.path() == root {
                vault.verify_paths(root, plan, p)?;
                continue;
            }
            let mut affected = actions.iter().copied().filter(|row| vault.needs(row));
            let Some(first) = affected.next() else {
                unused.extend(&vault.pairs);
                continue;
            };
            let mut creation = remote::RootCreation::default();
            let mut local_created = false;
            loop {
                let error =
                    match vault.create(root, plan, parents, &mut creation, &mut local_created, p) {
                        Ok(guard) => {
                            vault.verify_paths(root, plan, p)?;
                            guard.verify()?;
                            guards.insert(root.clone(), guard);
                            break;
                        }
                        Err(error) => error,
                    };
                // A new vault may already exist if the server acknowledged
                // our mkdir before verification failed. Never adopt a leaf
                // without that receipt, even after an interactive retry.
                if !(plan.job.continue_on_error || p.can_prompt()) || !decisions::io_failure(&error)
                {
                    return Err(error);
                }
                vault.verify_paths(root, plan, p)?;
                let phrase = &plan.job.protection_for(first.pair).folder;
                let (current, anchor) = roots::Anchor::sync_endpoint(phrase, plan.at, p)?;
                if current != *root
                    || (anchor.path() == root && !creation.created_leaf() && !local_created)
                {
                    return Err(error);
                }
                let error = error.context(format!("无法创建版本目录 {}", root.display()));
                let reason = format!("{error:#}");
                if plan.retry_or_skip_kind(
                    p,
                    first.pair,
                    &first.rel,
                    "创建版本目录",
                    IssueKind::CreateVersionFolder,
                    error,
                    true,
                )? {
                    continue;
                }
                let mut errors = p.file_errors.lock_ok();
                for row in affected {
                    errors.insert((row.pair, row.rel.clone()), reason.clone());
                }
                unused.extend(&vault.pairs);
                break;
            }
        }
        Ok(unused)
    }
}
