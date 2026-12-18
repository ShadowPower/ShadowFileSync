//! Prettier delegates ignore paths to node-ignore. Its case-insensitive
//! JavaScript globs match characters rather than the bytes of Git wildmatch.
use super::ignore_file::Decision;
use anyhow::Result;
use regex::RegexSet;

pub(super) struct Rules {
    patterns: RegexSet,
    lines: Vec<(String, bool, bool)>,
}

impl Rules {
    pub fn compile(text: &str) -> Result<Self> {
        let mut patterns = Vec::new();
        let mut lines = Vec::new();
        for raw in text.lines() {
            let line = raw.trim_start_matches('\u{feff}');
            if line.starts_with('#') {
                continue;
            }
            let include = line.starts_with('!');
            let body = line.strip_prefix('!').unwrap_or(line);
            let trimmed = body.trim_end_matches(' ');
            let escapes = trimmed.bytes().rev().take_while(|&b| b == b'\\').count();
            let body = if escapes % 2 == 1 && trimmed.len() < body.len() {
                &body[..trimmed.len() + 1]
            } else {
                trimmed
            };
            let directory = body.ends_with('/');
            let body = body.strip_suffix('/').unwrap_or(body);
            if body.is_empty() || body == "/" {
                continue;
            }
            let mut pattern = String::from(r"(?is)\A");
            if !body.contains('/') {
                pattern.push_str("(?:.*/)?");
            }
            let mut parts = body.strip_prefix('/').unwrap_or(body).split('/').peekable();
            while let Some(part) = parts.next() {
                if part == "**" {
                    pattern.push_str(if parts.peek().is_some() {
                        "(?:.*/)?"
                    } else {
                        ".*"
                    });
                } else {
                    pattern.push_str(&super::javascript::segment(part, false)?);
                    if parts.peek().is_some() {
                        pattern.push('/');
                    }
                }
            }
            pattern.push_str(r"\z");
            patterns.push(pattern);
            lines.push((raw.to_owned(), include, directory));
        }
        Ok(Self {
            patterns: RegexSet::new(patterns)?,
            lines,
        })
    }

    pub fn decision(&self, path: &str, dir: bool) -> Decision<'_> {
        let Some((raw, include, _)) = self
            .patterns
            .matches(path)
            .into_iter()
            .map(|i| &self.lines[i])
            .rfind(|(_, _, directory)| dir || !*directory)
        else {
            return Decision::None;
        };
        if *include {
            Decision::Include
        } else {
            Decision::Exclude(raw.as_str().into())
        }
    }
}
