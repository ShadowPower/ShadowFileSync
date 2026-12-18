//! Git wildcards match a single component and preserve case. FFS '*' can
//! cross separators, normalizes text and ignores case. Translate only where
//! the match on the path OR an ancestor is equivalent on both sides.
use anyhow::{Result, ensure};

const MAX_ITEMS: usize = 4096;
const MAX_BYTES: usize = 512 * 1024;

// These characters survive normalization, case folding and FFS parsing.
// A slash or wildcard inside a Git class/alternate must never turn into
// a path separator or an operator in the exported expression.
fn literal(c: u8) -> bool {
    c.is_ascii_digit() || b"._-~$@%+!#=&(),;".contains(&c)
}

// Git compares raw names. Exclude unified characters that can also be
// spelled with a compatibility ideograph under FFS's NFC normalization.
fn text_literal(c: char) -> bool {
    if c.is_ascii() {
        return literal(c as u8);
    }
    static ALIASES: std::sync::LazyLock<std::collections::HashSet<char>> =
        std::sync::LazyLock::new(|| {
            let mut aliases = std::collections::HashSet::new();
            for c in ('\u{f900}'..='\u{faff}').chain('\u{2f800}'..='\u{2fa1f}') {
                unicode_normalization::char::decompose_canonical(c, |d| {
                    aliases.insert(d);
                });
            }
            aliases
        });
    matches!(c, '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}') && !ALIASES.contains(&c)
}

// Only accept complete extensions with explicitly paired ASCII cases.
// Keep the dot and the end boundary so a combining mark cannot change a
// final letter. Reject other Unicode spellings (ı, K, ſ, ﬀ, ﬂ, etc.).
fn paired_extension(s: &str) -> Option<String> {
    let mut ext = String::new();
    let mut rest = s;
    while !rest.is_empty() {
        let (pair, tail) = rest.strip_prefix('[')?.split_once(']')?;
        let &[a, b] = pair.as_bytes() else {
            return None;
        };
        if !a.is_ascii_alphabetic() || a == b || !a.eq_ignore_ascii_case(&b) {
            return None;
        }
        ext.push(char::from(a.to_ascii_lowercase()));
        rest = tail;
    }
    (!ext.is_empty()
        && !ext.contains(['i', 'k', 's'])
        && !ext.contains("ff")
        && !ext.contains("fl"))
    .then_some(ext)
}

fn class_values(class: &str) -> Option<Vec<String>> {
    let mut values = std::collections::BTreeSet::new();
    let mut chars = class.bytes().peekable();
    if chars.next_if_eq(&b'-').is_some() {
        values.insert(b'-');
    }
    while let Some(start) = chars.next() {
        if !literal(start) || start == b'-' {
            return None;
        }
        if chars.next_if_eq(&b'-').is_some() {
            let end = chars.next()?;
            if !start.is_ascii_digit() || !end.is_ascii_digit() || start > end {
                return None;
            }
            values.extend(start..=end);
        } else {
            values.insert(start);
        }
    }
    Some(
        values
            .into_iter()
            .map(|c| char::from(c).to_string())
            .collect(),
    )
}

// Expand only literal alternatives. Budget the longest possible result
// before allocating a Cartesian product, including unequal-width branches.
fn expand(pattern: &str) -> Option<Vec<String>> {
    if pattern.starts_with('!') || pattern.len() > MAX_BYTES {
        return None;
    }
    let mut choices = vec![String::new()];
    let folder = pattern.ends_with('/');
    let extension = pattern
        .strip_suffix('/')
        .unwrap_or(pattern)
        .rsplit_once('.')
        .and_then(|(stem, ext)| paired_extension(ext).map(|value| (stem, value)));
    let mut remaining = extension.as_ref().map_or(pattern, |(stem, _)| *stem);
    let mut width = 1 + extension.as_ref().map_or(0, |(_, ext)| ext.len() + 2);
    while !remaining.is_empty() {
        let cut = remaining.find(['[', '{', '\\']).unwrap_or(remaining.len());
        let (prefix, special) = remaining.split_at(cut);
        if !prefix
            .chars()
            .all(|c| text_literal(c) || matches!(c, '/' | '*'))
        {
            return None;
        }
        width += prefix.len();
        if width.checked_mul(choices.len())? > MAX_BYTES {
            return None;
        }
        for result in &mut choices {
            result.push_str(prefix);
        }
        if special.is_empty() {
            break;
        }
        let (values, tail) = if let Some(tail) = special.strip_prefix("[[:digit:]]") {
            (class_values("0-9")?, tail)
        } else if let Some(rest) = special.strip_prefix('[') {
            let (class, tail) = rest.split_once(']')?;
            if class.starts_with('!') {
                return None;
            }
            (class_values(class)?, tail)
        } else if let Some(rest) = special.strip_prefix('{') {
            let (branches, tail) = rest.split_once('}')?;
            let mut values = Vec::new();
            for branch in branches.split(',') {
                if branch.is_empty()
                    || !branch.chars().all(text_literal)
                    || values.len() == MAX_ITEMS
                {
                    return None;
                }
                values.push(branch.to_owned());
            }
            (values, tail)
        } else {
            let escaped = *special.as_bytes().get(1)?;
            if !literal(escaped) {
                return None;
            }
            (vec![char::from(escaped).to_string()], &special[2..])
        };
        width += values.iter().map(String::len).max()?;
        let count = choices.len().checked_mul(values.len())?;
        if count > MAX_ITEMS || count.checked_mul(width)? > MAX_BYTES {
            return None;
        }
        if let [value] = values.as_slice() {
            for item in &mut choices {
                item.push_str(value);
            }
        } else {
            choices = choices
                .into_iter()
                .flat_map(|s| values.iter().map(move |value| format!("{s}{value}")))
                .collect();
        }
        remaining = tail;
    }
    if let Some((_, ext)) = extension {
        for item in &mut choices {
            item.push('.');
            item.push_str(&ext);
            if folder {
                item.push('/');
            }
        }
    }
    Some(choices)
}

fn translate(pattern: &str, include: bool) -> Option<Vec<String>> {
    let folder = pattern.ends_with('/');
    let raw = pattern.strip_suffix('/').unwrap_or(pattern);
    // globset treats consecutive recursive components as one.
    let rooted = raw.starts_with('/');
    let mut parts = raw
        .strip_prefix('/')
        .unwrap_or(raw)
        .split('/')
        .collect::<Vec<_>>();
    parts.dedup_by(|a, b| *a == "**" && *b == "**");
    // The Git matcher itself appends /* to a trailing /**.
    if parts.ends_with(&["**", "*"]) {
        parts.pop();
    }
    let collapsed = parts.join("/");
    let raw = collapsed.as_str();
    let tag = if folder { "/" } else { "" };
    let (name, anywhere) = if let Some(p) = raw.strip_prefix("**/") {
        (p, true)
    } else {
        (raw, !rooted && !raw.contains('/'))
    };
    if name.split('/').any(|p| matches!(p, "" | "." | "..")) {
        return None;
    }
    // For includes the Git matcher also tests the empty root as a
    // directory. Exclusions only inspect actual directory entries.
    if matches!(name, "*" | "**") {
        return Some(vec![if folder && !include { "*/" } else { "*" }.into()]);
    }
    if anywhere
        && !name.contains('/')
        && let Some(suffix) = name.strip_prefix('*')
    {
        // A literal substring cannot straddle a separator. If the final
        // star consumes a slash, its parent already matches the Git rule.
        let literal = suffix.strip_suffix('*').unwrap_or(suffix);
        if !literal.is_empty() && !literal.contains('*') {
            return Some(vec![format!("{name}{tag}")]);
        }
    }
    // A trailing star after a non-empty literal prefix has the same
    // inheritance property, including inside a fixed directory.
    let children = name.strip_suffix("/**").or_else(|| name.strip_suffix("/*"));
    // A recursive directory plus a basename suffix can share a single
    // FFS star. Its slash-spanning part accounts for the recursive prefix.
    let scoped = name.rsplit_once("/**/").filter(|(_, leaf)| {
        leaf.strip_prefix('*').is_some_and(|rest| {
            let literal = rest.strip_suffix('*').unwrap_or(rest);
            !literal.is_empty() && !literal.contains(['*', '/'])
        })
    });
    let fixed = scoped
        .map(|(path, _)| path)
        .or(children)
        .or_else(|| name.strip_suffix('*'))
        .unwrap_or(name);
    if fixed.ends_with('/') || fixed.ends_with('*') {
        return None;
    }
    // Git's interior ** matches zero or more full directories. In FFS,
    // "a/*/b" requires at least one, so include the direct path as well.
    let parts = fixed.split("/**/").collect::<Vec<_>>();
    if parts
        .iter()
        .any(|part| part.contains('*') || part.is_empty())
    {
        return None;
    }
    let count = 1usize.checked_shl((parts.len() - 1).try_into().ok()?)?;
    let output_count = count.checked_mul(if children.is_some() && !folder { 2 } else { 1 })?;
    if output_count > MAX_ITEMS || output_count.checked_mul(pattern.len() + 3)? > MAX_BYTES {
        return None;
    }
    let mut paths = Vec::with_capacity(count);
    for mask in 0..count {
        let mut path = String::from(if anywhere { "*/" } else { "" });
        path.push_str(parts[0]);
        for (index, part) in parts[1..].iter().enumerate() {
            path.push_str(if mask & (1 << index) == 0 { "/" } else { "/*/" });
            path.push_str(part);
        }
        if children.is_some() {
            // FFS interprets "dir/*" as the directory itself. Match files
            // and child folders separately to leave "dir" unselected.
            if !folder {
                paths.push(format!("{path}/*:"));
            }
            path.push_str("/*/");
        } else {
            if let Some((_, leaf)) = scoped {
                path.push('/');
                path.push_str(leaf);
            } else if name.ends_with('*') {
                path.push('*');
            }
            path.push_str(tag);
        }
        paths.push(path);
    }
    Some(paths)
}

pub(crate) fn convert(text: &str, include: bool) -> Result<String> {
    let mut items = std::collections::BTreeSet::new();
    let mut bytes = 0;
    let kind = if include { "包含" } else { "排除" };
    for (index, line) in text.lines().enumerate() {
        let line = line.trim_end_matches(' ');
        if line.starts_with('#') || matches!(line, "" | "/" | "!") {
            continue;
        }
        let invalid = || {
            anyhow::anyhow!(
                "Git {kind}规则第 {} 行无法无损转换，请导出 JSON 或在 F7 中改用全局 FreeFileSync 过滤规则",
                index + 1
            )
        };
        for raw in expand(line).ok_or_else(invalid)? {
            for item in translate(&raw, include).ok_or_else(invalid)? {
                bytes += item.len() + 1;
                items.insert(item);
                ensure!(
                    items.len() <= MAX_ITEMS && bytes <= MAX_BYTES,
                    "Git {kind}规则展开过大，请导出 JSON"
                );
            }
        }
    }
    Ok(items.into_iter().collect::<Vec<_>>().join("\n"))
}

#[test]
fn reject_ambiguous_or_unbounded_rewrites() {
    for line in [
        "*.TXT",
        "*.[Tt][xX]t",
        "*.[kK]",
        "*.[Ii]",
        "*.[sS]",
        "*.[fF][Ll]",
        "*.[tT]*",
        "料/",
        "[文件]",
        "private/",
        "!123",
        "123*/456",
        "123/*/456",
        "1*2",
        "*.???",
        "1|2",
        "*.[9-0]",
        "*.[02-]",
        "*.[!1]",
        "*.[]",
        "1/**/2*3",
        "1/*.001",
        "1/**/*.00*1",
        "{1,}",
        "{0,*.1}",
        "{1,2/3}",
        "{1,2,3,4,5,6,7,8,9,0}[0-9][0-9][0-9]",
        r"\*",
        "[^01]",
        "*1*2*",
        "1/**/2/**/3/**/4/**/5/**/6/**/7/**/8/**/9/**/1/**/2/**/3/**/4/**/5",
        "1[",
        "*.[0-9][0-9][0-9][0-9]",
    ] {
        assert!(convert(line, true).is_err(), "{line}");
    }
    assert_eq!(
        convert("# comment\n*.00[1-3]\n*~\n*.002", true).unwrap(),
        "*.001\n*.002\n*.003\n*~"
    );
}

#[test]
fn git_numeric_classes_and_recursive_subfolders() {
    assert_eq!(
        convert("*.00[123-57-89]", false).unwrap(),
        "*.001\n*.002\n*.003\n*.004\n*.005\n*.007\n*.008\n*.009"
    );
    assert_eq!(
        convert("/01/**/02/**/03*", true).unwrap(),
        "01/*/02/*/03*\n01/*/02/03*\n01/02/*/03*\n01/02/03*"
    );
}

#[test]
fn recursive_suffix_and_literal_alternatives_keep_scopes() {
    assert_eq!(
        convert("**/01/**/**/02/**/*.00{1,23}", true).unwrap(),
        "*/01/*/02/*.001\n*/01/*/02/*.0023\n*/01/02/*.001\n*/01/02/*.0023"
    );
    assert_eq!(convert("**/11/**/*55*/", false).unwrap(), "*/11/*55*/");
    assert_eq!(convert(r"\#[-_.]7", true).unwrap(), "*/#-7\n*/#.7\n*/#_7");
}
