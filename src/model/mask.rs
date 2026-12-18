//! FreeFileSync path_filter.cpp syntax. Keep the spelling of literals so
//! an exported intersection remains readable in the original editor.
use unicode_normalization::UnicodeNormalization;
mod matcher;
mod product;
pub(crate) use matcher::Expressions;

impl super::Masks {
    pub(crate) fn validate_include(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            valid_pattern(&self.include),
            "FreeFileSync 包含规则不能为空，包含全部请填写 *"
        );
        Ok(())
    }
}

pub(crate) fn valid_pattern(s: &str) -> bool {
    phrases(s).any(|p| !split_kind(&p).0.is_empty())
}

pub(crate) fn normalize_text(text: &str) -> String {
    if text.is_ascii() {
        return text.to_ascii_uppercase();
    }
    // zen/zstring.cpp uses one uppercase code point per character on Linux.
    #[cfg(target_os = "linux")]
    return text
        .nfc()
        .map(|c| {
            let mut upper = c.to_uppercase();
            let first = upper.next().unwrap();
            if upper.next().is_none() { first } else { c }
        })
        .collect();
    #[cfg(not(target_os = "linux"))]
    text.nfc().flat_map(char::to_uppercase).nfc().collect()
}

#[derive(PartialEq, Eq, Clone, Copy)]
pub(crate) enum Kind {
    File,
    Folder,
    Both,
}

pub(crate) fn phrases(text: &str) -> impl Iterator<Item = std::borrow::Cow<'_, str>> {
    items(text)
        .flat_map(|s| {
            if s.contains('\\') {
                let item = s.replace('\\', "/");
                if let Some(root) = item.strip_prefix('/') {
                    [Some(std::borrow::Cow::Owned(root.to_owned())), None]
                } else {
                    let root = item
                        .strip_prefix("*/")
                        .map(|r| std::borrow::Cow::Owned(r.to_owned()));
                    [Some(std::borrow::Cow::Owned(item)), root]
                }
            } else if let Some(root) = s.strip_prefix('/') {
                [Some(std::borrow::Cow::Borrowed(root)), None]
            } else {
                let root = s.strip_prefix("*/").map(std::borrow::Cow::Borrowed);
                [Some(std::borrow::Cow::Borrowed(s)), root]
            }
        })
        .flatten()
}

pub(crate) fn split_kind(phrase: &str) -> (&str, Kind) {
    if let Some(file) = phrase.strip_suffix(':') {
        (file, Kind::File)
    } else if let Some(folder) = phrase
        .strip_suffix("/*")
        .or_else(|| phrase.strip_suffix('/'))
    {
        (folder, Kind::Folder)
    } else {
        (phrase, Kind::Both)
    }
}

fn items(text: &str) -> impl Iterator<Item = &str> {
    text.split(['|', '\n'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

// Test whole layers with the scanner. Inside the bounded Cartesian product
// use only structural proofs, so we never compile a regex set per pair.
pub(super) fn covers(all: &str, part: &str, scan: bool) -> bool {
    if all == part || all == "*" {
        return true;
    }
    let mut kinds = std::collections::HashMap::new();
    for phrase in phrases(all) {
        let normalized = normalize_text(&phrase);
        let (body, kind) = split_kind(&normalized);
        if !body.is_empty() {
            kinds
                .entry(body.to_owned())
                .and_modify(|old| {
                    if *old != kind {
                        *old = Kind::Both;
                    }
                })
                .or_insert(kind);
        }
    }
    let accepts = |path: &str, kind: Kind| {
        kinds
            .get(path)
            .is_some_and(|&k| k == Kind::Both || k == kind)
    };
    let matcher = std::cell::LazyCell::new(|| Expressions::compile(all).ok());
    phrases(part).all(|phrase| {
        let normalized = normalize_text(&phrase);
        let (path, kind) = split_kind(&normalized);
        if path.is_empty() || accepts(path, kind) || accepts("*", kind) {
            return true;
        }
        // An identical prefix mask also selects the matching parent.
        if path
            .match_indices('/')
            .any(|(i, _)| accepts(&path[..i], Kind::Folder))
        {
            return true;
        }
        if !scan || !all.contains(['*', '?']) {
            return false;
        }
        // Never test a wildcard as a literal filename. Only a directory
        // entirely before the first wildcard is guaranteed to exist.
        if let Some(i) = path.find(['*', '?']) {
            let Some((parent, _)) = path[..i].rsplit_once('/') else {
                return false;
            };
            return !parent.is_empty() && matcher.as_ref().is_some_and(|m| m.matches(parent, true));
        }
        matcher.as_ref().is_some_and(|m| {
            (kind == Kind::Folder || m.matches(path, false))
                && (kind == Kind::File || m.matches(path, true))
        })
    })
}

// A folder or untagged literal can select infinitely many descendants.
// Only file-only lists can be filtered without generating new expressions.
pub(crate) fn literal_files(text: &str) -> bool {
    !text.contains(['*', '?']) && items(text).all(|item| item.ends_with(':'))
}

fn single_entries(pattern: &str) -> [Option<(String, Kind)>; 2] {
    let mut out: [Option<(String, Kind)>; 2] = [None, None];
    let mut n = 0;
    for phrase in phrases(pattern) {
        let normalized = normalize_text(&phrase);
        let (body, kind) = split_kind(&normalized);
        if !body.is_empty() {
            if let Some(Some((_, old))) = out[..n]
                .iter_mut()
                .find(|e| e.as_ref().is_some_and(|(b, _)| b == body))
            {
                if *old != kind {
                    *old = Kind::Both;
                }
            } else {
                out[n] = Some((body.to_owned(), kind));
                n += 1;
            }
        }
    }
    out
}

fn covers_single(
    all_str: &str,
    all: &[Option<(String, Kind)>; 2],
    part_str: &str,
    part: &[Option<(String, Kind)>; 2],
) -> bool {
    if all_str == part_str || all_str == "*" {
        return true;
    }
    let accepts = |path: &str, kind: Kind| {
        all.iter()
            .flatten()
            .any(|(b, k)| b == path && (*k == Kind::Both || *k == kind))
    };
    part.iter().flatten().all(|(path, kind)| {
        accepts(path, *kind)
            || accepts("*", *kind)
            || path
                .match_indices('/')
                .any(|(i, _)| accepts(&path[..i], Kind::Folder))
    })
}

fn select_files(files: &str, filter: &str) -> Option<Vec<String>> {
    let matcher = Expressions::compile(filter).ok()?;
    let mut selected = Vec::new();
    for item in items(files) {
        let raw = item.strip_suffix(':')?;
        let path: std::borrow::Cow<'_, str> = if raw.contains('\\') {
            std::borrow::Cow::Owned(raw.replace('\\', "/"))
        } else {
            std::borrow::Cow::Borrowed(raw)
        };
        let path = path.strip_prefix('/').unwrap_or(&path);
        if !path.is_empty() && matcher.matches(&normalize_text(path), false) {
            selected.push(item.to_owned());
        }
    }
    Some(selected)
}

// Distribute an AND over two lists of alternatives. A missing proof for
// any branch rejects the entire rewrite, including the exclusions.
pub(super) fn intersection(a: &str, b: &str) -> Option<Vec<String>> {
    // No Cartesian product or expansion budget needed for a subset of
    // the original list. Preserve order, spelling and the file-only tag.
    if literal_files(a) {
        return select_files(a, b);
    }
    if literal_files(b) {
        return select_files(b, a);
    }
    // Only paths with comparable literal prefixes can match the same
    // entry or one of its ancestors. Sort both lists together so every
    // possible ancestor is still on its side's stack when its peer arrives.
    // A leading */ has no fixed prefix (including its root alternative).
    let mut alternatives = Vec::new();
    for (side, text) in [a, b].into_iter().enumerate() {
        for pattern in items(text) {
            let pattern = if pattern.contains('\\') {
                pattern.replace('\\', "/")
            } else {
                pattern.to_owned()
            };
            let (body, _) = split_kind(pattern.strip_prefix('/').unwrap_or(&pattern));
            let prefix = normalize_text(body.split(['*', '?']).next().unwrap());
            alternatives.push((prefix, side, pattern));
        }
    }
    alternatives.sort_unstable();
    alternatives.dedup();
    let entries: Vec<_> = alternatives
        .iter()
        .map(|(_, _, pattern)| single_entries(pattern))
        .collect();
    let mut active: [Vec<(&str, usize)>; 2] = Default::default();
    let mut pairs = 4096usize;
    let mut result = std::collections::BTreeSet::new();
    let mut budget = product::Budget::new();
    for (idx, (prefix, side, _)) in alternatives.iter().enumerate() {
        for stack in &mut active {
            while stack
                .last()
                .is_some_and(|(prev, _)| !prefix.starts_with(prev))
            {
                stack.pop();
            }
        }
        let peers = &active[1 - *side];
        pairs = pairs.checked_sub(peers.len())?;
        for &(_, peer_idx) in peers {
            let (a_idx, b_idx) = if *side == 0 {
                (idx, peer_idx)
            } else {
                (peer_idx, idx)
            };
            let a = alternatives[a_idx].2.as_str();
            let b = alternatives[b_idx].2.as_str();
            if covers_single(a, &entries[a_idx], b, &entries[b_idx]) {
                budget.add(&mut result, b.to_owned())?;
            } else if covers_single(b, &entries[b_idx], a, &entries[a_idx]) {
                budget.add(&mut result, a.to_owned())?;
            } else if !disjoint(a, b) {
                if let Some(items) = scope(a, b)
                    .or_else(|| scope(b, a))
                    .or_else(|| prefix_suffix(a, b))
                    .or_else(|| prefix_suffix(b, a))
                {
                    for item in items {
                        budget.add(&mut result, item)?;
                    }
                } else {
                    budget.intersect(a, b, &mut result)?;
                }
            }
        }
        active[*side].push((prefix, idx));
    }
    Some(result.into_iter().collect())
}

fn literal(component: &str) -> bool {
    !component.is_empty() && !component.contains(['*', '?', ':'])
}

fn disjoint(a: &str, b: &str) -> bool {
    let (left, lk) = split_kind(a.strip_prefix('/').unwrap_or(a));
    let (right, rk) = split_kind(b.strip_prefix('/').unwrap_or(b));
    for (x, y) in left.split('/').zip(right.split('/')) {
        if !literal(x) || !literal(y) {
            return false;
        }
        if !x.is_ascii() || !y.is_ascii() {
            return false;
        }
        if !x.eq_ignore_ascii_case(y) {
            return true;
        }
    }
    // A file cannot be a parent, or a directory at the same path.
    (lk == Kind::File
        && (left.len() < right.len() || left.len() == right.len() && rk == Kind::Folder))
        || (rk == Kind::File
            && (right.len() < left.len() || left.len() == right.len() && lk == Kind::Folder))
}

// Restrict a suffix mask or an any-depth name to a literal subtree.
// A suffix can match a folder too: if an ancestor matches, the entire
// subtree is already included. Never discard that inherited match.
fn scope(root: &str, pattern: &str) -> Option<Vec<String>> {
    let (path, kind) = split_kind(root.strip_prefix('/').unwrap_or(root));
    if kind != Kind::Folder || path.trim_start() != path || !path.split('/').all(literal) {
        return None;
    }
    let (body, tag) = split_kind(pattern);
    let suffix = body.strip_prefix('*')?;
    let basename = suffix.strip_prefix('/');
    let text = basename.unwrap_or(suffix);
    if !literal(text) || text.contains('/') {
        return None;
    }
    let text = normalize_text(text);
    if tag != Kind::File
        && path.split('/').any(|p| {
            if basename.is_some() {
                normalize_text(p) == text
            } else {
                normalize_text(p).ends_with(&text)
            }
        })
    {
        return Some(vec![root.to_owned()]);
    }
    let mut items = vec![format!("{path}/{pattern}")];
    if let Some(immediate) = pattern.strip_prefix("*/") {
        items.push(format!("{path}/{immediate}"));
    }
    Some(items)
}

// With a literal prefix in the first component, a match on the path
// implies the same prefix on all its ancestors. Keep suffix tags intact.
// ab* AND *bc also includes "abc", not just "ab*bc".
fn prefix_suffix(first: &str, last: &str) -> Option<Vec<String>> {
    let prefix = first.strip_prefix('/').unwrap_or(first).strip_suffix('*')?;
    let (body, _) = split_kind(last);
    let suffix = body.strip_prefix('*')?;
    if !prefix.is_ascii()
        || !suffix.is_ascii()
        || !literal(prefix)
        || !literal(suffix)
        || prefix.contains('/')
        || suffix.contains('/')
        || prefix.trim_start() != prefix
        || prefix.len().min(suffix.len()) > 256
    {
        return None;
    }
    let mut result = vec![format!("{prefix}{last}")];
    for n in 1..=prefix.len().min(suffix.len()) {
        if prefix[prefix.len() - n..].eq_ignore_ascii_case(&suffix[..n]) {
            result.push(format!("{prefix}{}", &last[n + 1..]));
        }
    }
    Some(result)
}
