//! Temporary filtering belongs to a preview. It never changes the job, its
//! disk filters, or an individual row's manual direction and checkbox.
use super::*;
use std::collections::HashSet;

#[derive(Clone, Copy)]
pub enum Selection {
    Exclude,
    Include,
    Only,
    Reset,
    Extension,
}

pub struct SelectionBackup {
    limited: bool,
    omitted: Vec<bool>,
}

impl Plan {
    fn selection_backup(&self) -> SelectionBackup {
        SelectionBackup {
            limited: self.limited,
            omitted: self.rows.iter().map(|r| r.omitted).collect(),
        }
    }
    pub fn restrict_to(&mut self, ids: &HashSet<usize>) -> SelectionBackup {
        let backup = self.selection_backup();
        self.filter_selection(ids, Selection::Only);
        backup
    }
    // A visible folder is not permission to include filtered descendants.
    // Keep this distinct from selecting a whole folder in the result grid.
    pub fn restrict_visible(&mut self, visible: &[usize]) -> SelectionBackup {
        let backup = self.selection_backup();
        let mut omitted = vec![true; self.rows.len()];
        for &id in visible {
            if let Some(row) = self.rows.get(id) {
                omitted[id] = row.omitted;
            }
        }
        self.limited = true;
        self.set_omissions(omitted);
        backup
    }
    pub fn restore_selection(&mut self, backup: SelectionBackup) {
        self.limited = backup.limited;
        for (row, omitted) in self.rows.iter_mut().zip(backup.omitted) {
            row.omitted = omitted;
        }
    }

    pub fn filter_selection(&mut self, ids: &HashSet<usize>, mode: Selection) {
        if matches!(mode, Selection::Reset) {
            self.limited = false;
            for row in &mut self.rows {
                row.omitted = false;
            }
            return;
        }
        if ids.is_empty() && !matches!(mode, Selection::Only) {
            return;
        }

        self.limited |= matches!(mode, Selection::Only);
        let mut dirs = HashMap::<usize, HashSet<String>>::new();
        let mut extensions = HashSet::new();
        for &id in ids {
            let Some(row) = self.rows.get(id) else {
                continue;
            };
            if row.is_dir() {
                if !matches!(mode, Selection::Extension) {
                    dirs.entry(row.pair)
                        .or_default()
                        .insert(names::key(&row.rel));
                }
            } else if matches!(mode, Selection::Extension)
                && let Some(ext) = row.rel.extension()
            {
                extensions.insert((row.pair, ext.to_string_lossy().to_lowercase()));
            }
        }
        let omitted: Vec<_> = self
            .rows
            .iter()
            .enumerate()
            .map(|(id, row)| {
                if matches!(mode, Selection::Extension) {
                    return row.omitted
                        || (!row.is_dir()
                            && row.rel.extension().is_some_and(|ext| {
                                extensions
                                    .contains(&(row.pair, ext.to_string_lossy().to_lowercase()))
                            }));
                }
                let hit = ids.contains(&id)
                    || dirs.get(&row.pair).is_some_and(|selected| {
                        (0..2).any(|side| {
                            if side == 1 && row.alternate().is_none() {
                                return false;
                            }
                            let folded = names::key(row.path(side));
                            let mut slice = folded.as_str();
                            loop {
                                if selected.contains(slice) {
                                    return true;
                                }
                                let Some((parent, _)) =
                                    slice.rsplit_once(std::path::MAIN_SEPARATOR)
                                else {
                                    return false;
                                };
                                slice = parent;
                            }
                        })
                    });
                match mode {
                    Selection::Only => row.omitted || !hit,
                    Selection::Include if hit => false,
                    Selection::Exclude if hit => true,
                    _ => row.omitted,
                }
            })
            .collect();

        self.set_omissions(omitted);
    }

    fn set_omissions(&mut self, mut omitted: Vec<bool>) {
        // A folder rename would move even the children the user omitted.
        // Do not schedule that rename while a child remains protected.
        let mut renames = HashMap::<usize, HashMap<String, usize>>::new();
        for (id, row) in self.rows.iter().enumerate() {
            if row.diff == Diff::Rename && row.is_dir() {
                renames
                    .entry(row.pair)
                    .or_default()
                    .insert(names::key(&row.rel), id);
            }
        }
        if !renames.is_empty() {
            for (i, r) in self.rows.iter().enumerate() {
                if !omitted[i] {
                    continue;
                }
                let Some(pair) = renames.get(&r.pair) else {
                    continue;
                };
                for side in 0..2 {
                    if side == 1 && r.alternate().is_none() {
                        continue;
                    }
                    let folded = names::key(r.path(side));
                    let mut slice = folded.as_str();
                    while let Some((parent, _)) = slice.rsplit_once(std::path::MAIN_SEPARATOR) {
                        if let Some(&id) = pair.get(parent) {
                            omitted[id] = true;
                        }
                        slice = parent;
                    }
                }
            }
        }
        for (r, omit) in self.rows.iter_mut().zip(omitted) {
            r.omitted = omit;
        }
    }
}

// Only descend into ancestors of the requested files. This keeps a one-file
// exception from re-reading the entire tree in content comparison mode.
#[derive(Default)]
pub(super) struct Subset {
    pub(super) files: HashSet<PathBuf>,
    parents: HashSet<PathBuf>,
}
impl Subset {
    pub(super) fn visits(&self, path: &Path) -> bool {
        self.files.contains(path) || self.parents.contains(path)
    }
}

impl Plan {
    pub fn include_filtered(&mut self, ids: &HashSet<usize>, p: &Progress) -> Result<Vec<usize>> {
        ensure!(!ids.is_empty(), "请先选择要纳入的项目");
        let mut groups = std::collections::BTreeMap::<usize, Subset>::new();
        for &id in ids {
            let item = self.excluded.get(id).context("未找到排除项")?;
            ensure!(item.can_include, "不能临时覆盖路径或忽略规则");
            let selected = groups.entry(item.pair).or_default();
            selected.files.insert(item.path.clone());
            for parent in item.path.ancestors().skip(1) {
                if parent.as_os_str().is_empty() || selected.parents.contains(parent) {
                    break;
                }
                selected.parents.insert(parent.to_owned());
            }
        }
        let mut rules = Rules::global(&self.job, self.at)?;
        let mut workers = Workers::new(self.job.background_priority);
        let mut additions = Vec::with_capacity(ids.len());
        let incomplete = self.scan_errors() != 0;
        for (pair, subset) in groups {
            let config = &self.job.pairs[pair];
            let state = &self.pairs[pair];
            for (side, phrase) in [&config.left, &config.right].into_iter().enumerate() {
                if state.empty_side == Some(side) {
                    continue;
                }
                let (root, anchor) = roots::Anchor::sync_endpoint(phrase, self.at, p)?;
                ensure!(
                    root == state.roots[side] && state.anchors[side].same(&anchor),
                    "比较后目录或挂载卷已改变，请重新比较：{phrase}"
                );
            }
            rules.set_pair(&self.job, pair, self.at)?;
            let scanner = Scanner {
                cache: Default::default(),
                job: &self.job,
                state,
                pairs: &self.pairs,
                pair,
                rules: &rules,
                index: names::Index::default(),
                progress: p,
                data: &self.data,
                latest: SystemTime::from(self.at) + Duration::from_secs(365 * 86400),
                excluded: &std::sync::Mutex::new(Vec::new()),
                skipped_dirs: Default::default(),
                subset: Some(&subset),
            };
            let pool = workers.for_policy(state.policy)?;
            let mut rows = retry::run(&self.job, p, || pool.install(|| scanner.walk()))?;
            ensure!(
                rows.len() == subset.files.len(),
                "所选项目已改变或命中排除规则，请重新比较"
            );
            ensure!(
                scanner
                    .cache
                    .targets
                    .lock()
                    .unwrap()
                    .iter()
                    .all(
                        |(path, target)| self.external_targets.get(path).is_some_and(|old| {
                            old.directory == target.directory
                                && target
                                    .sources
                                    .iter()
                                    .all(|source| old.sources.binary_search(source).is_ok())
                        })
                    ),
                "链接目标已改变，请重新比较"
            );
            // Revealing a row must never schedule a new write or deletion.
            for row in &mut rows {
                if incomplete {
                    row.protect_incomplete_scan();
                }
                row.selected = false;
            }
            additions.append(&mut rows);
        }
        p.check()?;
        let keys = additions
            .iter()
            .map(|r| (r.pair, r.rel.clone()))
            .collect::<Vec<_>>();
        let mut i = 0;
        self.excluded.retain(|_| {
            let keep = !ids.contains(&i);
            i += 1;
            keep
        });
        self.rows.append(&mut additions);
        self.rows
            .par_sort_unstable_by(|a, b| a.pair.cmp(&b.pair).then_with(|| a.rel.cmp(&b.rel)));
        Ok(keys
            .into_iter()
            .map(|(pair, rel)| {
                self.rows
                    .binary_search_by(|r| r.pair.cmp(&pair).then_with(|| r.rel.cmp(&rel)))
                    .expect("newly included row")
            })
            .collect())
    }
}
