//! Docker/Moby ignorefile.ReadAll and MatchesOrParentMatches. The context
//! root anchors even single-component rules. A trailing slash is discarded.
use super::ignore_file::Decision;
use super::javascript::push_escaped;
use anyhow::{Context, Result, ensure};
use regex::RegexSet;

pub(super) struct Rules {
    patterns: RegexSet,
    lines: Vec<Line>,
    includes: Vec<(usize, String, bool)>,
}
struct Line {
    raw: String,
    include: bool,
}

impl Rules {
    pub fn compile(text: &str) -> Result<Self> {
        let mut lines = Vec::new();
        let mut patterns = Vec::new();
        let mut includes = Vec::new();
        for (i, raw) in text.lines().enumerate() {
            if raw.starts_with('#') || raw.trim().is_empty() {
                continue;
            }
            let trimmed = raw.trim();
            let include = trimmed.starts_with('!');
            let pattern = trimmed.strip_prefix('!').unwrap_or(trimmed).trim();
            ensure!(!pattern.is_empty(), "第 {} 行的 ! 后缺少路径", i + 1);
            let path = clean(pattern);
            if path.is_empty() {
                continue;
            }
            let glob = compile(&path).with_context(|| format!("第 {} 行 {raw}", i + 1))?;
            // Matching a parent directory counts as matching the candidate.
            patterns.push(format!(r"(?s)\A{glob}(?:/.*)?\z"));
            if include {
                let prefix = path.split(['*', '?', '[', '\\']).next().unwrap().to_owned();
                let has_wildcard = prefix.len() < path.len();
                includes.push((lines.len(), prefix, has_wildcard));
            }
            lines.push(Line {
                raw: raw.to_owned(),
                include,
            });
        }
        Ok(Self {
            patterns: RegexSet::new(patterns)?,
            lines,
            includes,
        })
    }

    pub fn decision(&self, path: &str, dir: bool) -> Decision<'_> {
        if self.lines.is_empty() {
            return Decision::None;
        }
        let Some(last) = self.patterns.matches(path).into_iter().next_back() else {
            return Decision::None;
        };
        let line = &self.lines[last];
        if line.include {
            return Decision::Include;
        }
        if dir && !self.includes.is_empty() {
            let start = self.includes.partition_point(|(idx, _, _)| *idx <= last);
            if self.includes[start..]
                .iter()
                .any(|(_, prefix, has_wildcard)| {
                    if prefix.is_empty() {
                        *has_wildcard
                    } else {
                        prefix == path
                            || (prefix.starts_with(path)
                                && prefix.as_bytes().get(path.len()) == Some(&b'/'))
                            || (*has_wildcard && path.starts_with(prefix.as_str()))
                    }
                })
            {
                return Decision::Descend(&line.raw);
            }
        }
        Decision::Exclude(line.raw.as_str().into())
    }
}

fn clean(pattern: &str) -> String {
    #[cfg(windows)]
    let normalized = pattern.replace('\\', "/");
    #[cfg(windows)]
    let pattern = normalized.as_str();
    let mut parts = Vec::new();
    for part in pattern.split('/') {
        match part {
            "" | "." => {}
            ".." if parts.last().is_some_and(|p| *p != "..") => {
                parts.pop();
            }
            ".." if pattern.starts_with('/') => {}
            _ => parts.push(part),
        }
    }
    parts.join("/")
}

fn compile(path: &str) -> Result<String> {
    // Moby treats a leading ** followed by a literal as a suffix test.
    if let Some(suffix) = path.strip_prefix("**")
        && !suffix.starts_with('/')
        && !suffix.contains(['*', '?', '[', '\\'])
    {
        return Ok(format!(".*{}", regex::escape(suffix)));
    }
    let mut out = String::with_capacity(path.len());
    let mut chars = path.chars().peekable();
    let mut at_boundary = true;
    while let Some(c) = chars.next() {
        match c {
            '*' if chars.next_if_eq(&'*').is_some() => {
                let had_slash = chars.next_if_eq(&'/').is_some();
                if had_slash {
                    if at_boundary {
                        if chars.peek().is_none() {
                            out.push_str(".*");
                        } else {
                            out.push_str("(?:.*/)?");
                        }
                    } else {
                        out.push_str(".*/");
                    }
                    at_boundary = true;
                } else {
                    out.push_str(".*");
                    at_boundary = false;
                }
            }
            '*' => {
                out.push_str("[^/]*");
                at_boundary = false;
            }
            '?' => {
                out.push_str("[^/]");
                at_boundary = false;
            }
            '\\' => {
                push_escaped(&mut out, chars.next().context("结尾缺少转义字符")?);
                at_boundary = false;
            }
            '[' => {
                let negated = chars.next_if_eq(&'^').is_some();
                if negated {
                    // Negated character classes must never cross directory separators.
                    out.push_str("[^/");
                } else {
                    // Positive character classes use subtraction (`[[...]--[/]]`) so
                    // ranges like `[.-0]` and POSIX classes like `[[:punct:]]` never match `/`.
                    out.push_str("[[");
                }
                let mut count = 0;
                let mut had_content = false;
                let mut can_start_range = false;
                let mut prev_was_range = false;
                let next_is_range = |iter: &std::iter::Peekable<std::str::Chars<'_>>| {
                    let mut look = iter.clone();
                    look.next() == Some('-') && look.next().is_some_and(|n| n != ']')
                };
                let next_is_posix = |iter: &std::iter::Peekable<std::str::Chars<'_>>| {
                    let mut look = iter.clone();
                    look.next() == Some('[') && look.next() == Some(':')
                };
                loop {
                    let ch = chars.next().context("字符组缺少 ]")?;
                    if ch == ']' {
                        break;
                    }
                    if ch == '[' && chars.next_if_eq(&':').is_some() {
                        let mut name = String::new();
                        for c in chars.by_ref() {
                            if c == ':' {
                                break;
                            }
                            ensure!(c.is_ascii_alphabetic(), "字符组名称无效");
                            name.push(c);
                        }
                        ensure!(chars.next() == Some(']'), "字符组缺少 ]");
                        out.push_str("[:");
                        out.push_str(&name);
                        out.push_str(":]");
                        had_content = true;
                        can_start_range = false;
                        prev_was_range = false;
                    } else if ch == '\\' {
                        let escaped = chars.next().context("字符组转义不完整")?;
                        if !negated && escaped == '/' && !prev_was_range && !next_is_range(&chars) {
                            // Positive character classes must not match path separators.
                            can_start_range = false;
                        } else {
                            push_escaped(&mut out, escaped);
                            had_content = true;
                            can_start_range = !prev_was_range;
                        }
                        prev_was_range = false;
                    } else if ch == '-'
                        && can_start_range
                        && chars.peek().is_some_and(|&n| n != ']' && n != '-')
                        && !next_is_posix(&chars)
                        && !prev_was_range
                    {
                        out.push('-');
                        had_content = true;
                        can_start_range = false;
                        prev_was_range = true;
                    } else if !negated && ch == '/' && !prev_was_range && !next_is_range(&chars) {
                        // Positive character classes must not match path separators.
                        can_start_range = false;
                        prev_was_range = false;
                    } else {
                        push_escaped(&mut out, ch);
                        had_content = true;
                        can_start_range = !prev_was_range;
                        prev_was_range = false;
                    }
                    count += 1;
                }
                ensure!(count > 0, "字符组不能为空");
                if !negated && !had_content {
                    out.truncate(out.len() - 2);
                    out.push_str(r"(?:\z.)");
                } else if !negated {
                    out.push_str("]--[/]]");
                } else {
                    out.push(']');
                }
                at_boundary = false;
            }
            _ => {
                push_escaped(&mut out, c);
                at_boundary = c == '/';
            }
        }
    }
    Ok(out)
}
