//! npm ignore-walk uses minimatch with dot, matchBase, flipNegate and
//! nocase. Directories also get a partial match against inclusion rules.
use super::ignore_file::Decision;
use super::javascript::SegmentFlags;
use anyhow::{Context, Result, ensure};
use fancy_regex::RegexBuilder as FancyBuilder;
use regex::{RegexBuilder as FastBuilder, RegexSet};

pub(super) struct Rules {
    lines: Vec<LineInfo>,
    fast_set: RegexSet,
    fast_meta: Vec<FastEntry>,
    fallback: Vec<FallbackLine>,
}

struct LineInfo {
    raw: String,
    include: bool,
}

#[derive(Clone, Copy)]
enum MatchMode {
    Both,
    FileOnly,
    DirOnly,
}

impl MatchMode {
    #[inline]
    fn applies(self, dir: bool) -> bool {
        match self {
            Self::Both => true,
            Self::FileOnly => !dir,
            Self::DirOnly => dir,
        }
    }
}

struct FastEntry {
    line: usize,
    mode: MatchMode,
}

struct FallbackLine {
    line: usize,
    patterns: Vec<Pattern>,
}

enum Segment {
    Fast(regex::Regex),
    Fancy(fancy_regex::Regex),
}

impl Segment {
    fn is_match(&self, text: &str) -> Result<bool> {
        Ok(match self {
            Self::Fast(re) => re.is_match(text),
            Self::Fancy(re) => re.is_match(text)?,
        })
    }
}

struct Pattern {
    basename: bool,
    directory: bool,
    // None is a complete globstar component.
    parts: Vec<Option<Segment>>,
}

struct ParsedPattern {
    basename: bool,
    directory: bool,
    parts: Vec<Option<(String, SegmentFlags)>>,
}

impl ParsedPattern {
    fn parse(text: &str) -> Result<Self> {
        let directory = text.ends_with('/');
        let body = text.trim_end_matches('/');
        let mut parts = Vec::new();
        for part in body.split('/').filter(|s| !s.is_empty()) {
            match part {
                "**" => {
                    if !matches!(parts.last(), Some(None)) {
                        parts.push(None);
                    }
                }
                ".." if parts.last().is_some_and(Option::is_some) => {
                    parts.pop();
                }
                _ => {
                    let info = super::javascript::segment_info(part, true)?;
                    parts.push(Some(info));
                }
            }
        }
        Ok(Self {
            basename: parts.len() == 1 && !body.starts_with('/'),
            directory,
            parts,
        })
    }

    fn can_use_regex_set(&self) -> bool {
        self.parts
            .iter()
            .flatten()
            .all(|(_, flags)| !flags.has_lookaround && !flags.has_class)
    }

    fn push_fast_regexes(
        &self,
        line: usize,
        include: bool,
        regexes: &mut Vec<String>,
        meta: &mut Vec<FastEntry>,
    ) {
        if self.parts.is_empty() {
            return;
        }
        if self.basename {
            let mode = if self.directory {
                MatchMode::DirOnly
            } else {
                MatchMode::Both
            };
            let re = match &self.parts[0] {
                None => r"(?is)\A.*\z".to_owned(),
                Some((seg, _)) => format!(r"(?is)\A(?:.*/)?(?:{seg})\z"),
            };
            regexes.push(re);
            meta.push(FastEntry { line, mode });
            return;
        }
        let trailing_star = self.parts.len() > 1 && self.parts.last().is_some_and(Option::is_none);
        if include && self.parts.len() > 1 {
            if !self.directory {
                regexes.push(build_full_regex(&self.parts, false));
                meta.push(FastEntry {
                    line,
                    mode: MatchMode::FileOnly,
                });
            }
            regexes.push(build_partial_regex(&self.parts));
            meta.push(FastEntry {
                line,
                mode: MatchMode::DirOnly,
            });
        } else if trailing_star {
            if !self.directory {
                regexes.push(build_full_regex(&self.parts, false));
                meta.push(FastEntry {
                    line,
                    mode: MatchMode::FileOnly,
                });
            }
            regexes.push(build_full_regex(&self.parts, true));
            meta.push(FastEntry {
                line,
                mode: MatchMode::DirOnly,
            });
        } else {
            let mode = if self.directory {
                MatchMode::DirOnly
            } else {
                MatchMode::Both
            };
            regexes.push(build_full_regex(&self.parts, false));
            meta.push(FastEntry { line, mode });
        }
    }

    fn compile_fallback(&self) -> Result<Pattern> {
        let mut parts = Vec::with_capacity(self.parts.len());
        for part in &self.parts {
            match part {
                None => parts.push(None),
                Some((body, flags)) => {
                    let pattern = format!(r"(?s)\A{body}\z");
                    let seg = if flags.has_lookaround {
                        Segment::Fancy(
                            FancyBuilder::new(&pattern)
                                .case_insensitive(true)
                                .backtrack_limit(100_000)
                                .build()?,
                        )
                    } else {
                        Segment::Fast(FastBuilder::new(&pattern).case_insensitive(true).build()?)
                    };
                    parts.push(Some(seg));
                }
            }
        }
        Ok(Pattern {
            basename: self.basename,
            directory: self.directory,
            parts,
        })
    }
}

fn build_full_regex(
    parts: &[Option<(String, SegmentFlags)>],
    allow_empty_trailing_star: bool,
) -> String {
    if parts.len() == 1 && parts[0].is_none() {
        return r"(?is)\A.*\z".to_owned();
    }
    let mut out = String::from(r"(?is)\A");
    for (i, part) in parts.iter().enumerate() {
        let is_last = i + 1 == parts.len();
        match part {
            None => {
                if i == 0 {
                    out.push_str("(?:.*/)?");
                } else if is_last {
                    if allow_empty_trailing_star {
                        out.push_str("(?:/.*)?");
                    } else {
                        out.push_str("/.*");
                    }
                } else {
                    out.push_str("/(?:.*/)?");
                }
            }
            Some((seg, _)) => {
                if i > 0 && parts[i - 1].is_some() {
                    out.push('/');
                }
                out.push_str("(?:");
                out.push_str(seg);
                out.push(')');
            }
        }
    }
    out.push_str(r"\z");
    out
}

fn build_partial_regex(parts: &[Option<(String, SegmentFlags)>]) -> String {
    let first_star = parts.iter().position(Option::is_none);
    if first_star == Some(0) {
        return r"(?is)\A.*\z".to_owned();
    }
    let limit = first_star.unwrap_or(parts.len());
    let mut out = String::from(r"(?is)\A");
    let mut opens = 0usize;
    for (i, part) in parts[..limit].iter().enumerate() {
        let (seg, _) = part.as_ref().unwrap();
        if i > 0 {
            out.push_str("(?:/");
            opens += 1;
        }
        out.push_str("(?:");
        out.push_str(seg);
        out.push(')');
    }
    if first_star.is_some() {
        out.push_str("(?:/.*)?");
    }
    for _ in 0..opens {
        out.push_str(")?");
    }
    out.push_str(r"\z");
    out
}

impl Rules {
    pub fn compile(text: &str) -> Result<Self> {
        let mut lines = Vec::new();
        let mut parsed_lines: Vec<(usize, bool, Vec<ParsedPattern>)> = Vec::new();
        for (i, raw) in text.lines().enumerate() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let pattern = line.trim_start_matches('!');
            let include = (line.len() - pattern.len()) % 2 == 1;
            let mut parsed = Vec::new();
            for expanded in expand(pattern).with_context(|| format!("第 {} 行", i + 1))? {
                parsed.push(
                    ParsedPattern::parse(&expanded)
                        .with_context(|| format!("第 {} 行 {raw}", i + 1))?,
                );
            }
            let line_idx = lines.len();
            lines.push(LineInfo {
                raw: raw.to_owned(),
                include,
            });
            parsed_lines.push((line_idx, include, parsed));
        }

        let mut fast_regexes = Vec::new();
        let mut fast_meta = Vec::new();
        let mut fallback = Vec::new();
        for &(line_idx, include, ref parsed) in &parsed_lines {
            let mut line_fallback = Vec::new();
            for pat in parsed {
                if pat.can_use_regex_set() {
                    pat.push_fast_regexes(line_idx, include, &mut fast_regexes, &mut fast_meta);
                } else {
                    line_fallback.push(pat.compile_fallback()?);
                }
            }
            if !line_fallback.is_empty() {
                fallback.push(FallbackLine {
                    line: line_idx,
                    patterns: line_fallback,
                });
            }
        }

        let fast_set = if fast_regexes.is_empty() {
            RegexSet::empty()
        } else if let Ok(set) = RegexSet::new(&fast_regexes) {
            set
        } else {
            // Fall back to per-pattern matching if a huge brace expansion exceeds
            // RegexSet's compiled size limit.
            fast_meta.clear();
            fallback.clear();
            for (line_idx, _, parsed) in parsed_lines {
                let mut patterns = Vec::with_capacity(parsed.len());
                for pat in parsed {
                    patterns.push(pat.compile_fallback()?);
                }
                if !patterns.is_empty() {
                    fallback.push(FallbackLine {
                        line: line_idx,
                        patterns,
                    });
                }
            }
            RegexSet::empty()
        };

        Ok(Self {
            lines,
            fast_set,
            fast_meta,
            fallback,
        })
    }

    pub fn decision(&self, path: &str, dir: bool) -> Result<Decision<'_>> {
        if self.lines.is_empty() {
            return Ok(Decision::None);
        }
        let mut best: Option<usize> = None;
        if !self.fast_set.is_empty() {
            for idx in self.fast_set.matches(path) {
                let entry = &self.fast_meta[idx];
                if entry.mode.applies(dir) && best.is_none_or(|b| entry.line > b) {
                    best = Some(entry.line);
                }
            }
        }
        if !self.fallback.is_empty() {
            let mut stack = [""; 32];
            let mut spill: Vec<&str> = Vec::new();
            let mut count = 0usize;
            for part in path.split('/') {
                if spill.is_empty() {
                    if count < stack.len() {
                        stack[count] = part;
                        count += 1;
                    } else {
                        spill.reserve(64);
                        spill.extend_from_slice(&stack);
                        spill.push(part);
                    }
                } else {
                    spill.push(part);
                }
            }
            let parts: &[&str] = if spill.is_empty() {
                &stack[..count]
            } else {
                &spill
            };
            for fb in self.fallback.iter().rev() {
                if best.is_some_and(|b| fb.line <= b) {
                    break;
                }
                let partial = self.lines[fb.line].include && dir;
                let mut matched = false;
                for pattern in &fb.patterns {
                    if pattern.matches(parts, dir, partial)? {
                        matched = true;
                        break;
                    }
                }
                if matched {
                    best = Some(fb.line);
                    break;
                }
            }
        }
        Ok(match best {
            None => Decision::None,
            Some(i) => {
                let line = &self.lines[i];
                if line.include {
                    Decision::Include
                } else {
                    Decision::Exclude(line.raw.as_str().into())
                }
            }
        })
    }
}

impl Pattern {
    fn matches(&self, path: &[&str], dir: bool, partial: bool) -> Result<bool> {
        if self.directory && !dir {
            return Ok(false);
        }
        let path = if self.basename {
            &path[path.len() - 1..]
        } else {
            path
        };
        let (mut file, mut rule) = (0, 0);
        let mut star = None;
        while file < path.len() {
            match self.parts.get(rule) {
                Some(None) => {
                    if rule + 1 == self.parts.len() {
                        return Ok(true);
                    }
                    rule += 1;
                    star = Some((rule, file));
                }
                Some(Some(glob)) if glob.is_match(path[file])? => {
                    rule += 1;
                    file += 1;
                }
                _ => {
                    let Some((resume, consumed)) = star else {
                        return Ok(false);
                    };
                    file = consumed + 1;
                    rule = resume;
                    star = Some((resume, file));
                }
            }
        }
        Ok(rule == self.parts.len() || partial || dir && matches!(&self.parts[rule..], [None]))
    }
}

// Expand before splitting on slash so alternatives may contain directories.
// Bound expansions for ignore files obtained from untrusted shares.
fn expand(pattern: &str) -> Result<Vec<String>> {
    let mut work = vec![pattern.to_owned()];
    let mut done = Vec::new();
    let mut bytes = 0usize;
    while let Some(text) = work.pop() {
        let mut stack = Vec::new();
        let mut escaped = false;
        let mut changed = false;
        for (i, c) in text.char_indices() {
            if escaped {
                escaped = false;
                continue;
            }
            match c {
                '\\' => escaped = true,
                '{' => stack.push((i, Vec::new())),
                ',' => {
                    if let Some((_, commas)) = stack.last_mut() {
                        commas.push(i);
                    }
                }
                '}' => {
                    let Some((start, commas)) = stack.pop() else {
                        continue;
                    };
                    if text[..start].ends_with('$') {
                        continue;
                    }
                    let values = if commas.is_empty() {
                        let Some(values) = range(&text[start + 1..i])? else {
                            continue;
                        };
                        values
                    } else {
                        let mut pos = start + 1;
                        commas
                            .into_iter()
                            .chain([i])
                            .map(|end| {
                                let value = text[pos..end].to_owned();
                                pos = end + 1;
                                value
                            })
                            .collect()
                    };
                    for value in values {
                        bytes += start + value.len() + text.len() - i - 1;
                        ensure!(
                            work.len() + done.len() < 10_000 && bytes <= 4 * 1024 * 1024,
                            "npm 花括号展开过大"
                        );
                        work.push(format!("{}{value}{}", &text[..start], &text[i + 1..]));
                    }
                    changed = true;
                    break;
                }
                _ => {}
            }
        }
        if !changed {
            done.push(text);
        }
    }
    Ok(done)
}

fn range(body: &str) -> Result<Option<Vec<String>>> {
    let parts: Vec<_> = body.split("..").collect();
    if !(2..=3).contains(&parts.len()) {
        return Ok(None);
    }
    let (a, b) = (parts[0], parts[1]);
    let numeric = |v: &str| v.parse::<i64>().ok();
    let (start, end, letters) = if let (Some(a), Some(b)) = (numeric(a), numeric(b)) {
        (a, b, false)
    } else if [a, b]
        .iter()
        .all(|v| v.len() == 1 && v.as_bytes()[0].is_ascii_alphabetic())
    {
        (a.as_bytes()[0] as i64, b.as_bytes()[0] as i64, true)
    } else {
        return Ok(None);
    };
    let Some(step) = numeric(parts.get(2).unwrap_or(&"1")) else {
        return Ok(None);
    };
    let step = step.unsigned_abs().max(1);
    let count = start.abs_diff(end) / step;
    ensure!(count < 10_000, "npm 范围展开过大");
    let width = if [a, b]
        .iter()
        .any(|v| v.trim_start_matches('-').starts_with('0') && v.trim_start_matches('-').len() > 1)
    {
        a.len().max(b.len())
    } else {
        0
    };
    ensure!(width <= 64, "npm 范围宽度过大");
    let mut result = Vec::new();
    for i in 0..=count {
        let n = if start < end {
            start.wrapping_add_unsigned(i * step)
        } else {
            start.wrapping_sub_unsigned(i * step)
        };
        result.push(if letters {
            (n as u8 as char).to_string()
        } else {
            format!("{n:0width$}")
        });
    }
    Ok(Some(result))
}
