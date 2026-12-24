//! Direct filesystem edits are separate from a synchronization. They never
//! commit a two-way baseline or turn a missing peer into a deletion.
mod execute;
mod pattern;
use super::*;
use std::collections::{BTreeMap, HashSet};

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum EditMode {
    #[default]
    Rename,
    Recycle,
    Remove,
}
impl EditMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Rename => "重命名",
            Self::Recycle => "移至回收站",
            Self::Remove => "永久删除",
        }
    }
}

#[derive(Default)]
pub struct EditRequest {
    pub mode: EditMode,
    pub sides: [bool; 2],
    pub mixed: HashMap<usize, usize>,
    pub pattern: String,
    pub first: u32,
    pub template: bool,
}

impl EditRequest {
    pub const MIXED: [bool; 2] = [false, false];

    fn selects(&self, id: usize, side: usize) -> bool {
        self.sides[side] || self.sides == Self::MIXED && self.mixed.get(&id) == Some(&side)
    }
}

pub struct EditItem {
    pub id: usize,
    pub side: usize,
    pub name: Option<String>,
}

pub struct Edits {
    pub items: Vec<EditItem>,
    pub bytes: u64,
    pub mode: EditMode,
}

fn new_name(
    old: &Path,
    dir: bool,
    req: &EditRequest,
    index: usize,
    parts: &pattern::Parts,
    slot: usize,
) -> Result<String> {
    let name = old
        .file_name()
        .and_then(|v| v.to_str())
        .context("无效的原文件名")?;
    let stem = if dir {
        name
    } else {
        old.file_stem().and_then(|v| v.to_str()).unwrap_or(name)
    };
    let ext = &name[stem.len()..];
    let mut result = String::new();
    let mut rest = req.pattern.as_str();
    if req.template {
        while let Some((text, tail)) = rest.split_once('{') {
            parts.append(&mut result, text, slot);
            if let Some(next) = tail.strip_prefix('{') {
                result.push('{');
                rest = next;
                continue;
            }
            let (token, tail) = tail.split_once('}').context("模板中缺少右花括号")?;
            match token {
                "name" => result.push_str(name),
                literal
                    if literal.chars().count() == 1
                        && literal.starts_with(|c| matches!(c, '❶'..='❿')) =>
                {
                    result.push_str(literal)
                }
                "stem" => result.push_str(stem),
                "ext" => result.push_str(ext),
                n if !n.is_empty() && n.len() <= 9 && n.bytes().all(|b| b == b'n') => {
                    let number = u64::from(req.first) + index as u64;
                    result.push_str(&format!("{number:0width$}", width = n.len()));
                }
                _ => bail!("未知占位符 {{{token}}}"),
            }
            rest = tail;
        }
    }
    parts.append(&mut result, rest, slot);
    let result = names::trim_name(&result).to_owned();
    ensure!(
        !result.is_empty()
            && !result.ends_with([' ', '.'])
            && !result.contains(['/', '\\', ':', '*', '?', '"', '<', '>', '|'])
            && !result.chars().any(char::is_control),
        crate::i18n::tr("请输入单个有效名称，不能包含路径分隔符或以空格、句点结尾")
    );
    let device = result
        .split('.')
        .next()
        .unwrap()
        .trim_end()
        .to_ascii_uppercase();
    ensure!(
        !matches!(device.as_str(), "CON" | "PRN" | "AUX" | "NUL")
            && !["COM", "LPT"]
                .iter()
                .any(|p| device
                    .strip_prefix(p)
                    .is_some_and(
                        |s| matches!(s.as_bytes(), [b'1'..=b'9']) || matches!(s, "¹" | "²" | "³")
                    ))
            && !filter::internal(Path::new(&result)),
        "不能使用系统保留名称或同步内部名称：{result}"
    );
    Ok(result)
}

impl Plan {
    // The caller supplies visible IDs in display order. Both sides of one
    // row get the same sequence number. A deletion expands only on its side.
    pub fn preview_edits(&self, ids: &[usize], request: &EditRequest) -> Result<Edits> {
        ensure!(
            ids.iter().all(|&id| id < self.rows.len()),
            "选择已失效，请重新比较"
        );
        let mut edits = Edits {
            items: Vec::new(),
            bytes: 0,
            mode: request.mode,
        };
        let mut dirs = HashSet::new();
        let mut selected = HashSet::new();
        let mut outputs = HashSet::new();
        let mut index = 0;
        let mut slot = 0;
        let parts = if request.mode == EditMode::Rename
            && request.template
            && request
                .pattern
                .contains(['❶', '❷', '❸', '❹', '❺', '❻', '❼', '❽', '❾', '❿'])
        {
            self.parts(ids, request)
        } else {
            Default::default()
        };
        for &id in ids {
            let row = &self.rows[id];
            if row.omitted || row.diff == Diff::Ambiguous {
                continue;
            }
            let mut any = false;
            for side in 0..2 {
                if !request.selects(id, side) {
                    continue;
                }
                let Some(stamp) = &row.sides[side] else {
                    continue;
                };
                ensure!(
                    request.mode != EditMode::Recycle
                        || self.pairs[row.pair]
                            .server(side)
                            .is_none_or(|s| s.can_recycle()),
                    "远程不支持回收站，可选择本地侧或使用 Shift+Delete 永久删除"
                );
                let rel = row.path(side);
                any = true;
                if stamp.dir {
                    dirs.insert((row.pair, side, rel));
                }
                if request.mode == EditMode::Rename {
                    let name = new_name(rel, stamp.dir, request, index, &parts, slot)?;
                    slot += 1;
                    let target = rel.with_file_name(&name);
                    ensure!(
                        outputs.insert((row.pair, side, names::key(&target))),
                        "新名称重复：{}",
                        target.display()
                    );
                    if target.file_name() == rel.file_name() {
                        continue;
                    }
                    edits.items.push(EditItem {
                        id,
                        side,
                        name: Some(name),
                    });
                } else {
                    selected.insert((id, side));
                }
            }
            index += usize::from(any);
        }
        if request.mode == EditMode::Rename {
            // Assign numbers in display order, then rename descendants
            // before any selected ancestor invalidates their original path.
            if !dirs.is_empty() {
                for item in &edits.items {
                    let row = &self.rows[item.id];
                    ensure!(
                        !row.path(item.side)
                            .ancestors()
                            .skip(1)
                            .any(|p| dirs.contains(&(row.pair, item.side, p))
                                && row.crosses_link(item.side, p)),
                        "请分开重命名链接和链接下的项目"
                    );
                }
                edits.items.sort_by_cached_key(|item| {
                    std::cmp::Reverse(self.rows[item.id].path(item.side).components().count())
                });
            }
        } else {
            for (id, row) in self.rows.iter().enumerate() {
                if row.omitted || row.diff == Diff::Ambiguous {
                    continue;
                }
                for side in 0..2 {
                    let Some(_) = &row.sides[side] else {
                        continue;
                    };
                    let mut include = selected.contains(&(id, side));
                    if !dirs.is_empty() {
                        for parent in row.path(side).ancestors().skip(1) {
                            if dirs.contains(&(row.pair, side, parent)) {
                                include = !row.crosses_link(side, parent);
                                if !include {
                                    break;
                                }
                            }
                        }
                    }
                    if include {
                        edits.items.push(EditItem {
                            id,
                            side,
                            name: None,
                        });
                        edits.bytes = edits.bytes.saturating_add(row.entry_stamp(side).size);
                    }
                }
            }
            edits.items.sort_by_cached_key(|item| {
                let row = &self.rows[item.id];
                (
                    row.entry_stamp(item.side).dir,
                    std::cmp::Reverse(row.path(item.side).components().count()),
                )
            });
        }
        ensure!(
            !edits.items.is_empty(),
            if request.mode == EditMode::Rename {
                "没有需要更名的项目"
            } else {
                "所选侧没有可删除的项目"
            }
        );
        Ok(edits)
    }

    pub fn edit_path(&self, item: &EditItem) -> PathBuf {
        let row = &self.rows[item.id];
        row.physical(&self.pairs[row.pair], item.side, true)
    }

    fn validate_edit(&self, item: &EditItem, p: &Progress) -> Result<()> {
        let row = &self.rows[item.id];
        let state = &self.pairs[row.pair];
        let side = item.side;
        row.validate_side(state, side, p, true)
    }

    fn edit_children(
        &self,
        item: &EditItem,
        parent: &Path,
        p: &Progress,
    ) -> Result<Vec<std::ffi::OsString>> {
        let row = &self.rows[item.id];
        let state = &self.pairs[row.pair];
        if let Some(server) = state.server(item.side) {
            let rel = parent.strip_prefix(&state.roots[item.side])?;
            return Ok(server
                .list(rel, p)?
                .into_iter()
                .map(|(name, _)| name.into())
                .collect());
        }
        fs::read_dir(parent)?
            .map(|entry| {
                p.check()?;
                Ok(entry?.file_name())
            })
            .collect()
    }

    pub fn apply_edits(&self, edits: &Edits, p: &Progress) -> Result<()> {
        p.check()?;
        p.set_phase(Phase::Preflight);
        let mut roots = BTreeMap::new();
        for item in &edits.items {
            let row = self.rows.get(item.id).context("选择已失效，请重新比较")?;
            ensure!(
                !row.omitted
                    && row.diff != Diff::Ambiguous
                    && row.sides.get(item.side).is_some_and(Option::is_some)
                    && item.name.is_some() == (edits.mode == EditMode::Rename),
                "编辑预览已失效，请重新比较"
            );
            let root = &self.pairs[row.pair].roots[item.side];
            roots.insert(root, (row.pair, item.side));
        }
        for (&root, &(pair, side)) in &roots {
            ensure!(
                self.pairs.iter().filter(|s| s.roots.contains(root)).count() == 1,
                "不能修改多组共用的来源：{}",
                root.display()
            );
            if let Some(server) = &self.pairs[pair].anchors[side].server
                && self.job.lock_directories
            {
                server.wait_root(p)?;
            }
        }
        let _local = apply::local_lock(&self.data)?;
        let mut leases = Vec::new();
        for (&root, &(pair, side)) in &roots {
            if let Some(server) = &self.pairs[pair].anchors[side].server {
                if self.job.lock_directories {
                    leases.push(remote::Lease::hold(server.clone(), p)?);
                } else {
                    leases.push(remote::Lease::unlocked(server.clone(), p));
                }
            }
            let input = &self.job.pairs[pair];
            let (path, anchor) = roots::Anchor::for_access(
                if side == 0 { &input.left } else { &input.right },
                self.at,
                p,
            )?;
            ensure!(
                root == &path && self.pairs[pair].anchors[side].same(&anchor),
                "根目录已改变，请重新比较：{}",
                root.display()
            );
        }
        let mut targets = roots
            .into_keys()
            .filter(|path| !remote::is_path(path))
            .cloned()
            .collect::<std::collections::BTreeSet<_>>();
        for item in &edits.items {
            let row = &self.rows[item.id];
            if row.follows_links() {
                self.validate_edit(item, p)?;
                if let Some(root) = row.external_root(item.side, true) {
                    targets.insert(root.to_owned());
                }
            }
        }
        let writers = if self.job.lock_directories {
            dir_lock::Writers::hold(&targets, p)?
        } else {
            dir_lock::Writers::default()
        };
        self.verify_preview_parents(
            edits
                .items
                .iter()
                .map(|item| (&self.rows[item.id], item.side)),
            p,
        )?;
        let fresh = self.recheck_ignores(p)?;
        let mut parents = HashMap::new();
        let mut renaming = HashSet::new();
        let mut deleting = HashSet::new();
        let mut checked_until = 0;
        for (idx, item) in edits.items.iter().enumerate() {
            p.check()?;
            if let Some(check) = &fresh {
                check.check_visible(&self.rows[item.id])?;
            }
            if idx >= checked_until {
                let count = self.peer_delete_count(edits.mode, &edits.items[idx..]);
                if count > 1 {
                    checked_until = idx + count;
                    self.check_peer_deletes(&edits.items[idx..checked_until])?;
                } else {
                    self.validate_edit(item, p)?;
                }
            }
            let path = self.edit_path(item);
            if let Some(name) = &item.name {
                ensure!(renaming.insert(path), "多个选中项指向同一文件，请分别操作");
                self.check_rename_name(item, name, &mut parents, p)?;
            } else {
                ensure!(deleting.insert(path), "多个选中项指向同一文件，请分别操作");
            }
        }
        // A filtered or newly added child protects the directory. Never
        // recursively delete entries that were not listed in the preview.
        for item in &edits.items {
            if item.name.is_none() && self.rows[item.id].entry_stamp(item.side).dir {
                let parent = self.edit_path(item);
                for leaf in self.edit_children(item, &parent, p)? {
                    let child = parent.join(leaf);
                    ensure!(
                        deleting.contains(&child),
                        "目录内有未选择或已排除的项目，未开始删除：{}",
                        child.display()
                    );
                }
            }
        }
        writers.verify()?;
        for lease in &leases {
            lease.verify()?;
        }
        p.set_phase(Phase::Transferring);
        self.execute_edits(edits, &writers, p)?;
        p.set_phase(Phase::Saving);
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn batch_rename_rejects_duplicate_physical_source_via_followed_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let left = tmp.path().join("left");
        let right = tmp.path().join("right");
        let data = tmp.path().join("data");
        fs::create_dir_all(left.join("real")).unwrap();
        fs::create_dir(&right).unwrap();
        fs::write(left.join("real/a.txt"), "hello").unwrap();
        std::os::unix::fs::symlink("real", left.join("alias")).unwrap();

        let mut job = Job {
            links: LinkMode::Follow,
            ..Default::default()
        };
        job.pairs[0] = crate::model::Pair {
            local: crate::model::Overrides::default(),
            left: left.display().to_string(),
            right: right.display().to_string(),
        };

        let p = Progress::default();
        let plan = compare(job, &data, &p).unwrap();
        let real_id = plan
            .rows
            .iter()
            .position(|r| r.rel == Path::new("real/a.txt"))
            .expect("expected real/a.txt row");
        let alias_id = plan
            .rows
            .iter()
            .position(|r| r.rel == Path::new("alias/a.txt"))
            .expect("expected alias/a.txt row");
        let edits = plan
            .preview_edits(
                &[real_id, alias_id],
                &EditRequest {
                    mode: EditMode::Rename,
                    sides: [true, false],
                    pattern: "renamed-{n}.txt".into(),
                    first: 1,
                    template: true,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(edits.items.len(), 2);

        let err = plan.apply_edits(&edits, &p).unwrap_err();
        assert!(
            format!("{err:#}").contains("多个选中项指向同一文件"),
            "{err:#}"
        );
        assert_eq!(p.done.load(Relaxed), 0);
        assert_eq!(
            fs::read_to_string(left.join("real/a.txt")).unwrap(),
            "hello"
        );
        assert!(!left.join("real/renamed-1.txt").exists());
        assert!(!left.join("real/renamed-2.txt").exists());
    }
}
