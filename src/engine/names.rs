//! The comparison key is only for pairing. Always open a path with the
//! spelling returned by the filesystem on that side.
use super::*;
use std::{ffi::OsString, sync::OnceLock};
use unicode_normalization::UnicodeNormalization;

// FreeFileSync comparison.cpp/getCanonicalName and zen::isWhiteSpace.
// Pair by normalized spelling, but use the original name for every I/O call.
pub(super) fn trim_name(s: &str) -> &str {
    s.trim_matches(|c| matches!(c, ' ' | '\t'..='\r'))
}
#[inline]
fn trim_canonical(s: &str) -> &str {
    match trim_name(s) {
        "" | "." | ".." => s,
        name => name,
    }
}
#[inline]
fn fold_ascii_stack<'a>(s: &str, buf: &'a mut [u8; 256]) -> Option<&'a str> {
    if !s.is_ascii() || s.len() > buf.len() {
        return None;
    }
    let dst = &mut buf[..s.len()];
    dst.copy_from_slice(s.as_bytes());
    dst.make_ascii_uppercase();
    std::str::from_utf8(dst).ok()
}
fn push_canonical(out: &mut String, s: &str) {
    let s = trim_canonical(s);
    if s.is_ascii() {
        out.reserve(s.len());
        let mut buf = [0u8; 256];
        for chunk in s.as_bytes().chunks(buf.len()) {
            let dst = &mut buf[..chunk.len()];
            dst.copy_from_slice(chunk);
            dst.make_ascii_uppercase();
            out.push_str(std::str::from_utf8(dst).unwrap());
        }
    } else {
        let start = out.len();
        let mut changed = false;
        for c in s.nfc() {
            let mut upper = c.to_uppercase();
            let first = upper.next().unwrap();
            if first != c {
                changed = true;
                out.push(first);
                for extra in upper {
                    out.push(extra);
                }
            } else if let Some(second) = upper.next() {
                changed = true;
                out.push(first);
                out.push(second);
                for extra in upper {
                    out.push(extra);
                }
            } else {
                out.push(c);
            }
        }
        if changed {
            let normalized: String = out[start..].nfc().collect();
            out.truncate(start);
            out.push_str(&normalized);
        }
    }
}
pub(crate) fn canonical(s: &str) -> String {
    let s = trim_canonical(s);
    if s.is_ascii() {
        s.to_ascii_uppercase()
    } else {
        let mut out = String::with_capacity(s.len());
        push_canonical(&mut out, s);
        out
    }
}

pub(super) fn key(path: &Path) -> String {
    let text = path.to_string_lossy();
    // Windows accepts both separators. Prefix constants, imported
    // receipts and PathBuf::join can all use different spellings.
    #[cfg(windows)]
    let text = if text.contains('/') {
        std::borrow::Cow::Owned(text.replace('/', "\\"))
    } else {
        text
    };
    if !text.contains([' ', '\t', '\n', '\r', '\x0b', '\x0c']) {
        return canonical(&text);
    }
    let mut out = String::with_capacity(text.len());
    for (i, part) in text.split(std::path::MAIN_SEPARATOR).enumerate() {
        if i != 0 {
            out.push(std::path::MAIN_SEPARATOR);
        }
        push_canonical(&mut out, part);
    }
    out
}

pub(super) fn same_leaf(a: &Path, b: &Path) -> bool {
    let (Some(a), Some(b)) = (a.file_name(), b.file_name()) else {
        return false;
    };
    a == b || matches!((a.to_str(), b.to_str()), (Some(x), Some(y)) if x.nfc().eq(y.nfc()))
}

pub(super) struct Entry {
    pub name: OsString,
    pub right: Option<OsString>,
    pub sides: [Option<Stamp>; 2],
    pub special: [bool; 2],
    pub ambiguous: bool,
}

// Index while walking rather than sorting a second copy of every directory.
// Keep all ambiguous entries for display, but never schedule them for writes.
#[derive(Default)]
pub(super) struct Entries {
    pub cache_tag_sizes: [u64; 2],
    by_name: HashMap<OsString, usize>,
    // Keep large values out of the hash table. Blocks have stable indices
    // during pairing and can be freed as rows are produced.
    blocks: Vec<Vec<Entry>>,
    conflicts: Vec<Entry>,
    failed: std::collections::HashSet<OsString>,
}
impl Entries {
    const BLOCK: usize = 1024;

    fn add_owned(&mut self, key: OsString, item: Entry, side: usize) {
        use std::collections::hash_map::Entry as Slot;
        let index = self.by_name.len();
        match self.by_name.entry(key) {
            Slot::Occupied(slot) => {
                let existing = *slot.get();
                return self.merge(existing, item, side);
            }
            Slot::Vacant(slot) => slot.insert(index),
        };
        if index.is_multiple_of(Self::BLOCK) {
            self.blocks
                .push(Vec::with_capacity(if index == 0 { 0 } else { Self::BLOCK }));
        }
        self.blocks[index / Self::BLOCK].push(item);
    }

    fn merge(&mut self, index: usize, item: Entry, side: usize) {
        let first = &mut self.blocks[index / Self::BLOCK][index % Self::BLOCK];
        Self::merge_entry(first, item, side, &mut self.conflicts);
    }

    fn entry_key(name: &std::ffi::OsStr) -> OsString {
        name.to_str()
            .map_or_else(|| name.to_owned(), |s| canonical(s).into())
    }
    fn merge_entry(first: &mut Entry, mut single: Entry, side: usize, conflicts: &mut Vec<Entry>) {
        // Keep the other side's rule file readable even if this pair is
        // protected against sync by an excluded link or special file.
        let old = &mut first.sides;
        if !first.ambiguous && !first.special[side] && old[side].is_none() {
            first.special[side] = single.special[side];
            // A retried left-side lookup may arrive after the right side.
            if side == 0 {
                std::mem::swap(&mut first.name, &mut single.name);
            }
            old[side] = single.sides[side].take();
            if first.name != single.name {
                first.right = Some(single.name);
            }
            return;
        }
        first.ambiguous = true;
        if let Some(name) = first.right.take() {
            conflicts.push(Entry {
                name,
                right: None,
                sides: [None, old[1].take()],
                special: [false, std::mem::take(&mut first.special[1])],
                ambiguous: true,
            });
        } else if (old[0].is_some() || first.special[0]) && (old[1].is_some() || first.special[1]) {
            conflicts.push(Entry {
                name: first.name.clone(),
                right: None,
                sides: [None, old[1].take()],
                special: [false, std::mem::take(&mut first.special[1])],
                ambiguous: true,
            });
        }
        single.ambiguous = true;
        conflicts.push(single);
    }
    pub fn add(&mut self, name: OsString, side: usize, stamp: Option<Stamp>) {
        // Canonical pairing may hide the marker among ambiguous names.
        // Preserve the exact regular marker independently of that pairing.
        if name == filter::CACHE_TAG
            && let Some(s) = &stamp
            && !s.dir
            && s.extra().link.is_none()
            && s.document.is_none()
        {
            self.cache_tag_sizes[side] = s.size;
        }
        let mut single = Entry {
            name,
            right: None,
            special: std::array::from_fn(|i| i == side && stamp.is_none()),
            sides: [None, None],
            ambiguous: false,
        };
        single.sides[side] = stamp;
        // The left listing builds the index. Most right-side names already
        // exist, so probe those with a borrowed key before allocating.
        if side == 1
            && let Some(s) = single.name.to_str()
        {
            let trimmed = trim_canonical(s);
            let mut buf = [0u8; 256];
            if let Some(folded) = fold_ascii_stack(trimmed, &mut buf) {
                let key_ref = std::ffi::OsStr::new(folded);
                if let Some(&index) = self.by_name.get(key_ref) {
                    self.merge(index, single, side);
                } else {
                    self.add_owned(OsString::from(folded), single, side);
                }
                return;
            }
        }
        let key = Self::entry_key(&single.name);
        self.add_owned(key, single, side);
    }
    pub fn unreadable(&mut self, name: OsString) {
        self.failed.insert(Self::entry_key(&name));
    }
    pub fn ignore_file_key(
        &self,
        name: &str,
        key: &std::ffi::OsStr,
        side: usize,
        follow_drive: bool,
    ) -> Result<Option<&Stamp>> {
        ensure!(!self.failed.contains(key), "无法确认忽略文件：{name}");
        let Some(&index) = self.by_name.get(key) else {
            return Ok(None);
        };
        let item = &self.blocks[index / Self::BLOCK][index % Self::BLOCK];
        ensure!(!item.ambiguous, "忽略文件存在多个同名候选：{name}");
        let actual = if side == 1 {
            item.right.as_ref().unwrap_or(&item.name)
        } else {
            &item.name
        };
        Ok(item.sides[side]
            .as_ref()
            .filter(|m| actual == name && !m.dir && (follow_drive || m.extra().link.is_none())))
    }
    #[allow(dead_code)]
    pub fn ignore_file(
        &self,
        name: &str,
        side: usize,
        follow_drive: bool,
    ) -> Result<Option<&Stamp>> {
        let key = canonical(name);
        self.ignore_file_key(name, std::ffi::OsStr::new(&key), side, follow_drive)
    }
    pub fn len(&self) -> usize {
        self.by_name.len() + self.conflicts.len()
    }
    pub fn items(self) -> impl Iterator<Item = Entry> {
        // Drop all lookup keys before constructing the first result row.
        // A failed canonical name suppresses both the primary and conflicts.
        let failed = self.failed;
        self.blocks
            .into_iter()
            .flatten()
            .chain(self.conflicts)
            .filter(move |item| failed.is_empty() || !failed.contains(&Self::entry_key(&item.name)))
    }
}

// Most comparisons reuse exact paths. Only build the secondary history
// index on the first miss, and release it after scanning the pair.
type HistoryEntry<'a> = Option<(&'a Path, &'a [Stamp; 2])>;

#[derive(Default)]
pub(super) struct Index<'a> {
    synced: HistoryIndex<'a>,
    deferred: HistoryIndex<'a>,
}
#[derive(Default)]
struct HistoryIndex<'a>(OnceLock<HashMap<String, HistoryEntry<'a>>>);
impl<'a> Index<'a> {
    pub fn previous(&self, state: &'a PairState, row: &mut Row) -> Result<Option<&'a [Stamp; 2]>> {
        let before = self.synced.lookup(&state.history, row)?;
        if before.is_none() && !state.deferred.is_empty() {
            // Retain the original spelling for deferred records too, without
            // treating either stamp as a synchronized baseline.
            self.deferred.lookup(&state.deferred, row)?;
        }
        Ok(before)
    }
}
impl<'a> HistoryIndex<'a> {
    fn lookup(&self, history: &'a History, row: &mut Row) -> Result<Option<&'a [Stamp; 2]>> {
        if history.is_empty() {
            return Ok(None);
        }
        if let Some(stamps) = history.get(&row.rel) {
            return Ok(Some(stamps));
        }
        let index = self.0.get_or_init(|| {
            let mut index = HashMap::with_capacity(history.len());
            // Other scanner workers may already be waiting on this OnceLock.
            // Build in place without scheduling nested work or a full-sized
            // intermediate vector of names and stamps.
            for (name, stamps) in history {
                index
                    .entry(key(name))
                    .and_modify(|v| *v = None)
                    .or_insert(Some((name.as_path(), stamps)));
            }
            index
        });
        let Some(found) = index.get(&key(&row.rel)) else {
            return Ok(None);
        };
        let (old, stamps) =
            found.with_context(|| format!("同步历史中存在重名路径：{}", row.rel.display()))?;
        row.names.get_or_insert_with(Default::default).previous = Some(Box::from(old));
        Ok(Some(stamps))
    }
}

impl Row {
    pub(super) fn old_name(&self) -> &Path {
        self.previous().unwrap_or(&self.rel)
    }
    pub(super) fn changes_name(&self) -> bool {
        self.diff != Diff::Moved
            && self.alternate().is_some()
            && !same_leaf(self.path(0), self.path(1))
    }
    pub(super) fn fix_name(&self, root: &Path) -> Result<()> {
        if !self.changes_name() {
            return Ok(());
        }
        let t = self.action.target().unwrap();
        let (base, rel) = self.location(root, t, true);
        let from = base.join(rel);
        let to = from.with_file_name(self.path(1 - t).file_name().unwrap());
        rename_case(&from, &to)
            .with_context(|| format!("无法更名 {} → {}", from.display(), to.display()))
    }
}

// Avoid quadratic I/O for a folder full of spelling changes. The normal
// metadata preflight has already verified each parent component.
pub(super) fn check_spelling(
    plan: &Plan,
    actions: &[&Row],
    p: &Progress,
    workers: Option<&mut Workers>,
) -> Result<()> {
    if plan.pairs.iter().any(PairState::remote) {
        check_remote_entries(plan, actions, p, workers)?;
    }
    check_local_spelling(plan, actions, p)
}

pub(super) fn check_local_spelling(plan: &Plan, actions: &[&Row], p: &Progress) -> Result<()> {
    let mut directories = HashMap::<PathBuf, HashMap<String, &std::ffi::OsStr>>::new();
    for row in actions.iter().filter(|r| r.changes_name()) {
        for (side, root) in plan.pairs[row.pair].roots.iter().enumerate() {
            if plan.pairs[row.pair].server(side).is_some() {
                continue;
            }
            let (root, path) = row.location(root, side, true);
            let expected = path.file_name().unwrap();
            directories
                .entry(root.join(path.parent().unwrap()))
                .or_default()
                .insert(canonical(expected.to_str().unwrap()), expected);
        }
    }
    let mut buf = [0u8; 256];
    for (parent, expected) in directories {
        let mut seen = 0;
        for entry in fs::read_dir(&parent)? {
            p.check()?;
            let name = entry?.file_name();
            if let Some(text) = name.to_str() {
                let trimmed = trim_canonical(text);
                let found = if let Some(folded) = fold_ascii_stack(trimmed, &mut buf) {
                    expected.get(folded).copied()
                } else {
                    expected.get(&canonical(trimmed)).copied()
                };
                if let Some(original) = found {
                    ensure!(
                        name == original,
                        "比较后出现同名项目，请重新比较：{}",
                        parent.join(name).display()
                    );
                    seen += 1;
                }
            }
        }
        ensure!(
            seen == expected.len(),
            "比较后名称已改变，请重新比较：{}",
            parent.display()
        );
    }
    Ok(())
}

// FTP status 550 can indicate missing entries or insufficient permissions.
// Cross-check one fresh listing per affected parent, including aliases and
// missing paths that would otherwise authorize a mirror deletion.
type RemoteDirKey<'a> = (usize, usize, &'a Path);
type ExpectedEntries<'a> = Vec<(&'a str, bool)>;

fn check_remote_entries(
    plan: &Plan,
    actions: &[&Row],
    p: &Progress,
    workers: Option<&mut Workers>,
) -> Result<()> {
    let mut directories: HashMap<RemoteDirKey<'_>, ExpectedEntries<'_>> = HashMap::new();
    for row in actions {
        let state = &plan.pairs[row.pair];
        for side in 0..2 {
            if state.server(side).is_none() {
                continue;
            }
            let path = row.path(side);
            let parent = path.parent().context("远程路径缺少父目录")?;
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .context("远程名称无效")?;
            directories
                .entry((row.pair, side, parent))
                .or_default()
                .push((name, row.sides[side].is_some()));
            if row.diff == Diff::Moved && row.action.target() == Some(side) {
                let dst = row.path(1 - side);
                let dst_parent = dst.parent().context("远程路径缺少父目录")?;
                let dst_name = dst
                    .file_name()
                    .and_then(|n| n.to_str())
                    .context("远程名称无效")?;
                directories
                    .entry((row.pair, side, dst_parent))
                    .or_default()
                    .push((dst_name, false));
            }
        }
    }
    // On a link with many directories avoid a stat + listing round trip for
    // each one. Preserve the same canonical-name collision check on the peer.
    let mut by_endpoint = HashMap::<(usize, usize), Vec<(&Path, ExpectedEntries<'_>)>>::new();
    directories.retain(|&(pair, side, parent), expected| {
        if plan.pairs[pair]
            .server(side)
            .is_some_and(|s| s.peer.is_some())
        {
            by_endpoint
                .entry((pair, side))
                .or_default()
                .push((parent, std::mem::take(expected)));
            false
        } else {
            true
        }
    });
    for ((pair, side), mut dirs) in by_endpoint {
        use crate::peer::protocol::BinWriter;
        let peer = plan.pairs[pair]
            .server(side)
            .unwrap()
            .peer
            .as_ref()
            .unwrap();
        let sess = peer.session()?;
        dirs.sort_unstable_by_key(|(path, _)| *path);
        let new_request = || {
            let mut w = BinWriter::with_capacity(4096);
            w.put_str(&peer.root_wire);
            w
        };
        let mut w = new_request();
        let mut n = 0;
        for (parent, expected) in dirs {
            let path = remote::peer::rel_to_wire(parent)?;
            let mut rest = expected.as_slice();
            while !rest.is_empty() {
                // Avoid listing wide directories repeatedly while bounding both
                // the encoded request and the peer's name table.
                let mut size = 0;
                let count = rest
                    .iter()
                    .take(100_000)
                    .take_while(|(name, _)| {
                        size += name.len() + 6;
                        size <= 4 * 1024 * 1024
                    })
                    .count();
                ensure!(count > 0, "远程文件名过长");
                let part = &rest[..count];
                rest = &rest[count..];
                p.check()?;
                if n != 0 && (n + part.len() > 100_000 || w.0.len() + size > 4 * 1024 * 1024) {
                    sess.check_names(w.into_inner())?;
                    w = new_request();
                    n = 0;
                }
                w.put_str(&path);
                w.put_varu64(part.len() as u64);
                for &(name, exists) in part {
                    w.put_u8(u8::from(exists));
                    w.put_str(name);
                }
                n += part.len();
            }
        }
        if n > 0 {
            sess.check_names(w.into_inner())?;
        }
    }
    let pairs = &plan.pairs;
    let check_dir = |&((pair, side, parent), ref expected): &(
        RemoteDirKey<'_>,
        ExpectedEntries<'_>,
    )|
     -> Result<()> {
        p.check()?;
        let remote = pairs[pair].server(side).unwrap();
        if !parent.as_os_str().is_empty() && remote.stat(parent)?.is_none() {
            ensure!(
                expected.iter().all(|(_, exists)| !*exists),
                "远程目录已改变，请重新比较"
            );
            return Ok(());
        }
        let listed = remote.list_for_scan(parent, p)?;
        let mut entries = HashMap::with_capacity(listed.len());
        for (name, stamp) in listed {
            entries
                .entry(canonical(&name))
                .and_modify(|v| *v = None)
                .or_insert(stamp.map(|_| name));
        }
        let mut buf = [0u8; 256];
        for &(name, exists) in expected {
            let trimmed = trim_canonical(name);
            let actual = if let Some(folded) = fold_ascii_stack(trimmed, &mut buf) {
                entries.get(folded)
            } else {
                entries.get(&canonical(trimmed))
            };
            ensure!(
                if exists {
                    actual.is_some_and(|v| v.as_deref() == Some(name))
                } else {
                    actual.is_none()
                },
                "远程名称已改变或出现同名项目，请重新比较：{}",
                parent.join(name).display()
            );
        }
        Ok(())
    };
    if let Some(workers) = workers
        && directories.len() > 1
    {
        let mut dirs: Vec<_> = directories.into_iter().collect();
        dirs.sort_unstable_by_key(|((pair, _, _), _)| *pair);
        parallel::run(
            &plan.job,
            pairs,
            workers,
            &dirs,
            |_, ((pair, _, _), _)| (*pair, plan.policy(*pair)),
            |_, wave| wave.par_iter().try_for_each(check_dir),
        )?;
    } else {
        for item in directories {
            check_dir(&item)?;
        }
    }
    Ok(())
}

pub(super) fn rename_case(from: &Path, to: &Path) -> Result<()> {
    // On some Windows file systems a move to the same directory entry
    // reports success but leaves its spelling unchanged. Use the two-step
    // path when the new spelling already resolves to an existing entry.
    if !cfg!(windows)
        || fs::symlink_metadata(to).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
    {
        match moves::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (),
            Err(e) => return Err(e.into()),
        }
    }
    // Some case-insensitive volumes require an intermediate name. Keep
    // the directory until the original entry has safely left it. A failed
    // rollback must never cause the temporary directory to delete the data.
    let dir = tempfile::Builder::new()
        .prefix(".shadow-")
        .suffix(".sfs_tmp")
        .tempdir_in(from.parent().unwrap())?
        .keep();
    let tmp = dir.join("original");
    let result = (|| -> Result<()> {
        moves::rename(from, &tmp)?;
        if let Err(error) = moves::rename(&tmp, to) {
            moves::rename(&tmp, from)
                .with_context(|| format!("还原原始名称失败，请从 {} 恢复", tmp.display()))?;
            return Err(error.into());
        }
        Ok(())
    })();
    let _ = fs::remove_dir(dir);
    result
}

#[cfg(windows)]
#[test]
fn windows_keys_normalize_mixed_remote_archive_paths() {
    let path = Path::new(".shadowfilesync/versions")
        .join("2025-01-01 120000")
        .join("a");
    assert_eq!(
        key(&path),
        key(Path::new(".shadowfilesync/versions/2025-01-01 120000/a"))
    );
}
