//! The tree describes a filtered preview. It never reads the filesystem or
//! changes a row. Folder and "files here" nodes are distinct view scopes.
use super::*;
use crate::engine::Row;
use std::collections::HashMap;

#[derive(Clone, Debug, Default, PartialEq, Eq, Ord, PartialOrd)]
struct Location {
    pair: usize,
    path: PathBuf,
    files: bool,
}

impl std::fmt::Display for Location {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&tf("第 {0} 组", &[&(self.pair + 1)]))?;
        if !self.path.as_os_str().is_empty() {
            write!(f, " / {}", self.path.display())?;
        }
        if self.files {
            f.write_str(tr(" / 本层文件"))?;
        }
        Ok(())
    }
}

#[derive(Default)]
pub(in crate::ui) struct Scope {
    // Separate direct files from subtrees so each search needs at most
    // one predecessor, even with thousands of selected siblings.
    folders: Vec<Location>,
    files: Vec<Location>,
}

impl Scope {
    fn contains_path(&self, pair: usize, path: &Path, is_dir: bool) -> bool {
        let end = self
            .folders
            .partition_point(|loc| (loc.pair, loc.path.as_path()) <= (pair, path));
        if end > 0 {
            let candidate = &self.folders[end - 1];
            if candidate.pair == pair && path.starts_with(&candidate.path) {
                return true;
            }
        }
        !is_dir
            && path.parent().is_some_and(|parent| {
                self.files
                    .binary_search_by(|loc| (loc.pair, loc.path.as_path()).cmp(&(pair, parent)))
                    .is_ok()
            })
    }

    pub fn contains(&self, row: &Row) -> bool {
        self.contains_path(row.pair, &row.rel, row.is_dir())
            || old_path(row).is_some_and(|path| self.contains_path(row.pair, path, false))
    }

    pub fn label(&self) -> String {
        let mut nodes = self.folders.iter().chain(&self.files);
        let Some(first) = nodes.next() else {
            return String::new();
        };
        match self.folders.len() + self.files.len() - 1 {
            0 => first.to_string(),
            1 => format!("{first}    {}", nodes.next().unwrap()),
            _ => tf(
                "{0} 等 {1} 个范围",
                &[&first, &(self.folders.len() + self.files.len())],
            ),
        }
    }

    pub fn pair(&self) -> Option<usize> {
        let mut nodes = self.folders.iter().chain(&self.files);
        let first = nodes.next()?.pair;
        nodes.all(|n| n.pair == first).then_some(first)
    }

    fn selected(&self, loc: &Location) -> bool {
        let list = if loc.files {
            &self.files
        } else {
            &self.folders
        };
        list.binary_search(loc).is_ok()
    }
}

// Different spellings of paired names share a single logical tree. For a
// cross-directory move, either endpoint must lead to the same preview row.
fn old_path(row: &Row) -> Option<&Path> {
    (row.diff == Diff::Moved).then(|| {
        if row.path(0) == row.rel {
            row.path(1)
        } else {
            row.path(0)
        }
    })
}

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Stats {
    pub items: usize,
    pub differences: usize,
    pub size: u64,
    pub write: u64,
    pub changes: usize,
}

impl Stats {
    pub(super) fn row(r: &Row) -> Self {
        let write = if r.active() && !r.action.deletes() && !r.moves_only() {
            r.sides[1 - r.action.target().unwrap()]
                .as_ref()
                .map_or(0, |s| s.size)
        } else {
            0
        };
        Self {
            items: 1,
            differences: usize::from(r.diff != Diff::Equal),
            size: r.sides.iter().flatten().map(|s| s.size).max().unwrap_or(0),
            write,
            changes: usize::from(r.active()),
        }
    }

    fn add(&mut self, other: Self) {
        self.items += other.items;
        self.differences += other.differences;
        self.size = self.size.saturating_add(other.size);
        self.write = self.write.saturating_add(other.write);
        self.changes += other.changes;
    }
}

#[derive(Default)]
pub(super) struct Node {
    location: Location,
    pub parent: usize,
    pub depth: usize,
    pub stats: Stats,
    pub percent: u8,
    children: Vec<usize>,
    files: Option<usize>,
    sorted_version: u64,
    pub expanded: bool,
    pub checked: bool,
}

impl Node {
    pub fn has_children(&self) -> bool {
        !self.children.is_empty()
    }

    pub fn is_files(&self) -> bool {
        self.location.files
    }

    pub fn name(&self, plan: &Plan) -> std::borrow::Cow<'_, str> {
        if self.is_files() {
            return std::borrow::Cow::Borrowed(tr("本层文件"));
        }
        if let Some(name) = self.location.path.file_name() {
            return name.to_string_lossy();
        }
        let pair = self.location.pair;
        let [left, right] = plan.pairs[pair].roots.each_ref().map(|p| {
            p.file_name()
                .map_or_else(|| path_text(p), |name| name.to_string_lossy())
        });
        std::borrow::Cow::Owned(match plan.pairs[pair].empty_side {
            Some(0) => tf("第 {0} 组   右侧   {1}", &[&(pair + 1), &right]),
            Some(_) => tf("第 {0} 组   左侧   {1}", &[&(pair + 1), &left]),
            None => tf("第 {0} 组   {1} ↔ {2}", &[&(pair + 1), &left, &right]),
        })
    }

    pub fn label(&self) -> impl std::fmt::Display + '_ {
        &self.location
    }

    pub fn pair_and_path(&self) -> (usize, &Path) {
        (self.location.pair, &self.location.path)
    }
}

fn lca(nodes: &[Node], mut a: usize, mut b: usize) -> usize {
    while nodes[a].depth > nodes[b].depth {
        a = nodes[a].parent;
    }
    while nodes[b].depth > nodes[a].depth {
        b = nodes[b].parent;
    }
    while a != b {
        a = nodes[a].parent;
        b = nodes[b].parent;
    }
    a
}

#[derive(Default)]
pub(super) struct Tree {
    // Index 0 is the invisible common root. Parents precede children, so
    // totals and layout need no recursion, even on very deep trees.
    pub nodes: Vec<Node>,
    pub visible: Vec<usize>,
    pub count: usize,
    sort_prefs: TreePrefs,
    sort_version: u64,
}

impl Tree {
    pub fn new<'a>(
        rows: impl Iterator<Item = &'a Row>,
        prefs: TreePrefs,
        scope: Option<&Scope>,
    ) -> Self {
        let est_rows = rows.size_hint().1.unwrap_or(rows.size_hint().0);
        let est_dirs = (est_rows / 8).clamp(16, 65_536);
        let mut nodes = Vec::with_capacity(est_dirs.saturating_mul(2).min(131_072) + 1);
        nodes.push(Node {
            expanded: true,
            ..Default::default()
        });
        let mut tree = Self {
            nodes,
            ..Default::default()
        };
        let mut dirs = HashMap::with_capacity(est_dirs);
        let mut last_dir: Option<(usize, &'a Path, usize)> = None;
        let mut missing: Vec<&'a Path> = Vec::new();
        let mut moves = Vec::new();
        for row in rows {
            let stats = Stats::row(row);
            let id = tree.node(
                &mut dirs,
                &mut last_dir,
                &mut missing,
                row.pair,
                &row.rel,
                row.is_dir(),
            );
            tree.nodes[id].stats.add(stats);
            if let Some(old) = old_path(row)
                && old.parent() != row.rel.parent()
            {
                let other = tree.node(&mut dirs, &mut last_dir, &mut missing, row.pair, old, false);
                moves.push((other, id, stats));
            }
        }
        drop(dirs);
        if tree.nodes.capacity() > tree.nodes.len().saturating_mul(4).max(256) {
            tree.nodes.shrink_to_fit();
        }
        let nodes = &mut tree.nodes;
        for id in (1..nodes.len()).rev() {
            let parent = nodes[id].parent;
            let stats = nodes[id].stats;
            nodes[parent].stats.add(stats);
            if scope.is_some_and(|s| s.selected(&nodes[id].location)) {
                nodes[id].checked = true;
                tree.count += 1;
                nodes[parent].expanded = true;
            }
            if nodes[id].expanded {
                nodes[parent].expanded = true;
            }
        }
        // A move appears in both folders, exactly once at common ancestors.
        for (mut id, dst, stats) in moves {
            let stop = lca(nodes, id, dst);
            while id != stop {
                nodes[id].stats.add(stats);
                id = nodes[id].parent;
            }
        }
        tree.sort(prefs);
        tree
    }

    fn node<'a>(
        &mut self,
        dirs: &mut HashMap<(usize, &'a Path), usize>,
        last_dir: &mut Option<(usize, &'a Path, usize)>,
        missing: &mut Vec<&'a Path>,
        pair: usize,
        path: &'a Path,
        is_dir: bool,
    ) -> usize {
        let dir = if is_dir {
            path
        } else {
            path.parent().unwrap_or(Path::new(""))
        };
        let parent = if let Some((last_pair, last_path, last_id)) = *last_dir
            && last_pair == pair
            && last_path.as_os_str() == dir.as_os_str()
        {
            last_id
        } else {
            missing.clear();
            let mut parent = 0;
            for ancestor in dir.ancestors() {
                if let Some(&id) = dirs.get(&(pair, ancestor)) {
                    parent = id;
                    break;
                }
                missing.push(ancestor);
            }
            for path in missing.drain(..).rev() {
                parent = self.push(
                    parent,
                    Location {
                        pair,
                        path: path.to_owned(),
                        files: false,
                    },
                );
                dirs.insert((pair, path), parent);
            }
            *last_dir = Some((pair, dir, parent));
            parent
        };
        if is_dir {
            return parent;
        }
        if let Some(id) = self.nodes[parent].files {
            return id;
        }
        let id = self.push(
            parent,
            Location {
                files: true,
                path: dir.to_owned(),
                pair,
            },
        );
        self.nodes[parent].files = Some(id);
        id
    }

    fn push(&mut self, parent: usize, location: Location) -> usize {
        let id = self.nodes.len();
        self.nodes.push(Node {
            location,
            parent,
            depth: self.nodes[parent].depth + 1,
            expanded: parent == 0,
            ..Default::default()
        });
        self.nodes[parent].children.push(id);
        id
    }

    fn find_node(&self, pair: usize, path: &Path, is_dir: bool) -> Option<usize> {
        if self.nodes.is_empty() {
            return None;
        }
        let mut cur = self.nodes[0]
            .children
            .iter()
            .copied()
            .find(|&id| self.nodes[id].location.pair == pair)?;
        let dir = if is_dir {
            path
        } else {
            path.parent().unwrap_or(Path::new(""))
        };
        if !dir.as_os_str().is_empty() {
            for comp in dir.components() {
                let name = comp.as_os_str();
                cur = self.nodes[cur].children.iter().copied().find(|&id| {
                    let n = &self.nodes[id];
                    !n.is_files() && n.location.path.file_name() == Some(name)
                })?;
            }
        }
        if is_dir {
            Some(cur)
        } else {
            self.nodes[cur].files
        }
    }

    pub fn update_row_write(
        &mut self,
        row: &Row,
        old_write: u64,
        old_changes: usize,
        new_write: u64,
        new_changes: usize,
    ) -> bool {
        if old_write == new_write && old_changes == new_changes {
            return true;
        }
        let Some(dst) = self.find_node(row.pair, &row.rel, row.is_dir()) else {
            return false;
        };
        let src = if let Some(old) = old_path(row)
            && old.parent() != row.rel.parent()
        {
            let Some(src) = self.find_node(row.pair, old, false) else {
                return false;
            };
            Some(src)
        } else {
            None
        };
        let mut cur = dst;
        loop {
            let s = &mut self.nodes[cur].stats;
            s.write = s.write.saturating_sub(old_write).saturating_add(new_write);
            s.changes = s.changes.saturating_sub(old_changes) + new_changes;
            if cur == 0 {
                break;
            }
            cur = self.nodes[cur].parent;
        }
        if let Some(src) = src {
            let stop = lca(&self.nodes, src, dst);
            let mut id = src;
            while id != stop {
                let s = &mut self.nodes[id].stats;
                s.write = s.write.saturating_sub(old_write).saturating_add(new_write);
                s.changes = s.changes.saturating_sub(old_changes) + new_changes;
                id = self.nodes[id].parent;
            }
        }
        if self.sort_prefs.sort == TreeSort::Write {
            self.sort_version += 1;
            self.flatten();
        }
        true
    }

    fn ensure_sorted(&mut self, parent: usize) {
        if self.nodes[parent].sorted_version == self.sort_version
            || !self.nodes[parent].has_children()
        {
            return;
        }
        self.nodes[parent].sorted_version = self.sort_version;
        let mut ids = std::mem::take(&mut self.nodes[parent].children);
        let nodes = &self.nodes;
        let sort = self.sort_prefs.sort;
        let ascending = self.sort_prefs.ascending;
        let name_cmp = |l: &Node, r: &Node| {
            if parent == 0 {
                l.location.cmp(&r.location)
            } else {
                l.location
                    .path
                    .file_name()
                    .cmp(&r.location.path.file_name())
            }
        };
        ids.sort_unstable_by(|&a, &b| {
            let (l, r) = (&nodes[a], &nodes[b]);
            l.is_files().cmp(&r.is_files()).then_with(|| {
                let cmp = match sort {
                    TreeSort::Name => name_cmp(l, r),
                    TreeSort::Items => l.stats.items.cmp(&r.stats.items),
                    TreeSort::Size => l.stats.size.cmp(&r.stats.size),
                    TreeSort::Write => l.stats.write.cmp(&r.stats.write),
                };
                let cmp = if ascending { cmp } else { cmp.reverse() };
                cmp.then_with(|| name_cmp(l, r))
            })
        });
        // Round cumulative shares, keeping every nonempty level at 100%.
        // Cross-folder moves can contribute to more than one child.
        let total: u128 = ids
            .iter()
            .map(|&id| self.nodes[id].stats.size as u128)
            .sum();
        if total != 0 {
            let mut sum = total / 2;
            for &id in &ids {
                let before = sum / total;
                sum += 100 * self.nodes[id].stats.size as u128;
                self.nodes[id].percent = (sum / total - before) as u8;
            }
        }
        self.nodes[parent].children = ids;
    }

    pub fn sort(&mut self, prefs: TreePrefs) {
        self.sort_prefs = prefs;
        self.sort_version += 1;
        self.flatten();
    }

    pub fn flatten(&mut self) {
        self.visible.clear();
        if self.nodes.is_empty() {
            return;
        }
        let mut stack = vec![0];
        while let Some(id) = stack.pop() {
            if id != 0 {
                self.visible.push(id);
            }
            if self.nodes[id].expanded {
                self.ensure_sorted(id);
                stack.extend(self.nodes[id].children.iter().rev());
            }
        }
    }

    pub fn toggle(&mut self, id: usize) {
        let n = &mut self.nodes[id];
        n.checked = !n.checked;
        if n.checked {
            self.count += 1;
        } else {
            self.count -= 1;
        }
    }

    pub fn scope(&self) -> Option<Scope> {
        if self.count == 0 {
            return None;
        }
        let mut scope = Scope::default();
        let mut stack = vec![0];
        while let Some(id) = stack.pop() {
            let n = &self.nodes[id];
            if !n.checked {
                stack.extend(&n.children);
            } else if n.is_files() {
                scope.files.push(n.location.clone());
            } else {
                // This path already covers every descendant.
                scope.folders.push(n.location.clone());
            }
        }
        scope.folders.sort_unstable();
        scope.files.sort_unstable();
        Some(scope)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(tmp: &Path, pairs: usize) -> Plan {
        let mut job = Job {
            pairs: Vec::new(),
            ..Default::default()
        };
        for i in 0..pairs {
            let l = tmp.join(format!("left{i}"));
            let r = tmp.join(format!("right{i}"));
            fs::create_dir_all(l.join("a/deep")).unwrap();
            fs::create_dir_all(l.join("ab")).unwrap();
            fs::create_dir_all(&r).unwrap();
            for (name, size) in [("a/a", 5), ("a/deep/b", 3), ("ab/c", 10), ("root", 2)] {
                fs::write(l.join(name), vec![1; size]).unwrap();
            }
            job.pairs.push(Pair {
                left: l.display().to_string(),
                right: r.display().to_string(),
                ..Default::default()
            });
        }
        engine::compare(job, &tmp.join("app"), &Progress::default()).unwrap()
    }

    fn index(tree: &Tree, pair: usize, path: &str, files: bool) -> usize {
        tree.nodes
            .iter()
            .enumerate()
            .skip(1)
            .find(|(_, n)| {
                n.location.pair == pair
                    && n.location.path == Path::new(path)
                    && n.is_files() == files
            })
            .map(|(i, _)| i)
            .unwrap()
    }

    #[test]
    fn overview_keeps_visible_counts_sizes_and_write_costs_separate() {
        let tmp = tempfile::tempdir().unwrap();
        let mut plan = fixture(tmp.path(), 1);
        plan.rows
            .iter_mut()
            .find(|r| r.rel == Path::new("ab/c"))
            .unwrap()
            .selected = false;
        let mut tree = Tree::new(plan.rows.iter(), TreePrefs::default(), None);
        let s = tree.nodes[0].stats;
        assert_eq!((s.items, s.size, s.write, s.changes), (7, 20, 10, 6));
        let root = index(&tree, 0, "", false);
        let a = index(&tree, 0, "a", false);
        let ab = index(&tree, 0, "ab", false);
        let files = index(&tree, 0, "", true);
        assert_eq!(tree.visible, [root, ab, a, files]);
        assert_eq!(tree.nodes[a].percent, 40);
        for sort in [TreeSort::Name, TreeSort::Items, TreeSort::Write] {
            tree.sort(TreePrefs {
                sort,
                ascending: sort == TreeSort::Name,
                hide_percent: true,
                ..Default::default()
            });
            assert_eq!(tree.visible, [root, a, ab, files]);
            let level: u16 = tree.nodes[root]
                .children
                .iter()
                .map(|&i| tree.nodes[i].percent as u16)
                .sum();
            assert_eq!(level, 100);
        }
        let filtered = Tree::new(
            plan.rows.iter().filter(|r| !r.is_dir()),
            TreePrefs::default(),
            None,
        );
        let s = filtered.nodes[index(&filtered, 0, "a", false)].stats;
        assert_eq!((s.items, s.size, s.write), (2, 8, 8));
        assert_eq!(filtered.nodes[0].stats.items, 4);
    }

    #[test]
    fn overview_multiselect_normalizes_nested_scopes_across_pairs_and_restores_expansion() {
        let tmp = tempfile::tempdir().unwrap();
        let plan = fixture(tmp.path(), 2);
        let mut tree = Tree::new(plan.rows.iter(), TreePrefs::default(), None);
        for (pair, path, files) in [
            (0, "a", false),
            (0, "a/deep", true),
            (1, "", true),
            (1, "a/deep", true),
        ] {
            tree.toggle(index(&tree, pair, path, files));
        }
        let scope = tree.scope().unwrap();
        assert_eq!(scope.pair(), None);
        assert_eq!((scope.folders.len(), scope.files.len()), (1, 2));
        let paths: Vec<_> = plan
            .rows
            .iter()
            .filter(|r| scope.contains(r))
            .map(|r| (r.pair, r.rel.as_path()))
            .collect();
        assert_eq!(
            paths,
            [
                (0, "a"),
                (0, "a/a"),
                (0, "a/deep"),
                (0, "a/deep/b"),
                (1, "a/deep/b"),
                (1, "root")
            ]
            .map(|(i, path)| (i, Path::new(path)))
        );
        let again = Tree::new(plan.rows.iter(), TreePrefs::default(), Some(&scope));
        assert_eq!(again.count, 3);
        assert!(again.visible.contains(&index(&again, 1, "a/deep", true)));
        assert_eq!(Totals::calculate(&plan.rows).count, 14);
    }

    #[test]
    fn overview_move_matches_both_endpoints_but_counts_common_parents_once() {
        let tmp = tempfile::tempdir().unwrap();
        let plan = fixture(tmp.path(), 1);
        plan.apply(&Progress::default()).unwrap();
        let root = &plan.pairs[0].roots[0];
        fs::rename(root.join("a/a"), root.join("a/deep/moved")).unwrap();
        let moved =
            engine::compare(plan.job, &tmp.path().join("app"), &Progress::default()).unwrap();
        let rows: Vec<_> = moved
            .rows
            .iter()
            .filter(|r| r.diff == Diff::Moved)
            .collect();
        assert_eq!(rows.len(), 1);
        let mut tree = Tree::new(rows.iter().copied(), TreePrefs::default(), None);
        let a = index(&tree, 0, "a", false);
        for id in [0, a] {
            let s = tree.nodes[id].stats;
            assert_eq!((s.items, s.size, s.write, s.changes), (1, 5, 0, 1));
        }
        for path in ["a", "a/deep"] {
            let id = index(&tree, 0, path, true);
            tree.toggle(id);
            let scope = tree.scope().unwrap();
            assert!(scope.contains(rows[0]));
            assert_eq!(tree.nodes[id].stats.size, 5);
            tree.toggle(id);
        }
    }

    #[test]
    fn lazy_sort_sorts_on_expand_and_updates_write_stats_incrementally() {
        let tmp = tempfile::tempdir().unwrap();
        let mut plan = fixture(tmp.path(), 1);
        let mut tree = Tree::new(plan.rows.iter(), TreePrefs::default(), None);
        let a = index(&tree, 0, "a", false);
        // `a` starts collapsed, so expanding it lazily sorts its children and computes percent.
        assert!(!tree.nodes[a].expanded);
        tree.nodes[a].expanded = true;
        tree.flatten();
        let level: u16 = tree.nodes[a]
            .children
            .iter()
            .map(|&i| tree.nodes[i].percent as u16)
            .sum();
        assert_eq!(level, 100);
        let a_files = index(&tree, 0, "a", true);
        let a_deep = index(&tree, 0, "a/deep", false);
        assert_eq!(tree.nodes[a].children, [a_deep, a_files]);

        // Toggle selection of `a/deep/b` and verify incremental write/changes update matches rebuild.
        let row = plan
            .rows
            .iter_mut()
            .find(|r| r.rel == Path::new("a/deep/b"))
            .unwrap();
        let old = Stats::row(row);
        row.selected = false;
        let new = Stats::row(row);
        assert!(tree.update_row_write(row, old.write, old.changes, new.write, new.changes));
        let rebuilt = Tree::new(plan.rows.iter(), TreePrefs::default(), None);
        for (path, files) in [
            ("", false),
            ("a", false),
            ("a/deep", false),
            ("a/deep", true),
        ] {
            let id_inc = index(&tree, 0, path, files);
            let id_reb = index(&rebuilt, 0, path, files);
            assert_eq!(tree.nodes[id_inc].stats, rebuilt.nodes[id_reb].stats);
        }
        assert_eq!(tree.nodes[0].stats, rebuilt.nodes[0].stats);
    }
}
