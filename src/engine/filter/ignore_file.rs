//! Each selected file is interpreted relative to the directory that supplied it.
//! Only ripgrep's three sources share a precedence chain. An npm exception
//! must never cancel an unrelated Docker exclusion, or vice versa.
use super::{docker, npm, prettier};
use crate::model::IgnoreFormat as Syntax;
use anyhow::{Context, Result};
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use std::{
    borrow::Cow,
    ffi::OsString,
    path::{Path, PathBuf},
};

#[derive(Clone)]
pub(super) struct Spec {
    pub name: &'static str,
    pub canonical_key: OsString,
    syntax: Syntax,
}

impl Spec {
    pub fn new(name: &'static str, syntax: Syntax) -> Self {
        Self {
            canonical_key: crate::engine::names::canonical(name).into(),
            name,
            syntax,
        }
    }
    pub fn compile(&self, base: &Path, bytes: &[u8]) -> Result<File> {
        let name = self.name;
        let text = std::str::from_utf8(bytes)?.trim_start_matches('\u{feff}');
        let matcher = match self.syntax {
            Syntax::Git => {
                let mut search = gix_ignore::Search::default();
                search.add_patterns_buffer(text.as_bytes(), name, None, Default::default())?;
                Matcher::Git(search)
            }
            Syntax::Ignore | Syntax::Ripgrep => {
                let mut builder = GitignoreBuilder::new(".");
                for (i, line) in text.lines().enumerate() {
                    builder
                        .add_line(None, line)
                        .with_context(|| format!("第 {} 行", i + 1))?;
                }
                Matcher::Rg(builder.build()?)
            }
            Syntax::Docker => Matcher::Docker(docker::Rules::compile(text)?),
            Syntax::Npm => Matcher::Npm(npm::Rules::compile(text)?),
            Syntax::Prettier | Syntax::Eslint => {
                Matcher::NodeIgnore(prettier::Rules::compile(text)?)
            }
        };
        #[cfg(windows)]
        let base_slash = base
            .to_str()
            .map(|s| s.replace('\\', "/").trim_end_matches('/').to_owned());
        Ok(File {
            base: base.to_owned(),
            #[cfg(windows)]
            base_slash,
            name,
            syntax: self.syntax,
            matcher,
        })
    }
}

pub(super) struct File {
    name: &'static str,
    syntax: Syntax,
    base: PathBuf,
    #[cfg(windows)]
    base_slash: Option<String>,
    matcher: Matcher,
}
enum Matcher {
    Git(gix_ignore::Search),
    Rg(Gitignore),
    Docker(docker::Rules),
    Npm(npm::Rules),
    NodeIgnore(prettier::Rules),
}

pub(super) enum Decision<'a> {
    None,
    Include,
    Exclude(Cow<'a, str>),
    // The directory itself is ignored but a descendant may be re-included.
    Descend(&'a str),
}

#[cfg(windows)]
fn normalize_slashes(path: &Path) -> Option<Cow<'_, str>> {
    let text = path.to_str()?;
    Some(if text.contains('\\') {
        Cow::Owned(text.replace('\\', "/"))
    } else {
        Cow::Borrowed(text)
    })
}

#[cfg(windows)]
fn strip_slash_prefix<'a>(path: &'a str, base: &str) -> Option<&'a str> {
    let path = path.trim_end_matches('/');
    if base.is_empty() {
        return Some(path);
    }
    let rest = path.strip_prefix(base)?;
    if rest.is_empty() {
        Some("")
    } else {
        rest.strip_prefix('/')
    }
}

impl File {
    #[cfg(test)]
    pub(super) fn decision(&self, path: &Path, dir: bool) -> Result<Decision<'_>> {
        #[cfg(windows)]
        let mut normalized = None;
        #[cfg(not(windows))]
        let mut normalized = ();
        self.decision_cached(path, dir, &mut normalized)
    }

    #[cfg(windows)]
    fn decision_cached<'a>(
        &self,
        path: &'a Path,
        dir: bool,
        normalized: &mut Option<Option<Cow<'a, str>>>,
    ) -> Result<Decision<'_>> {
        if let Matcher::Rg(rules) = &self.matcher {
            let Ok(rel) = path.strip_prefix(&self.base) else {
                return Ok(Decision::None);
            };
            return Ok(match rules.matched(rel, dir) {
                ignore::Match::None => Decision::None,
                ignore::Match::Whitelist(_) => Decision::Include,
                ignore::Match::Ignore(glob) => Decision::Exclude(glob.original().into()),
            });
        }
        let Some(base) = self.base_slash.as_deref() else {
            return Ok(Decision::None);
        };
        let full = normalized
            .get_or_insert_with(|| normalize_slashes(path))
            .as_deref();
        let Some(full) = full else {
            return Ok(Decision::None);
        };
        let Some(text) = strip_slash_prefix(full, base) else {
            return Ok(Decision::None);
        };
        self.match_text(text, dir)
    }

    #[cfg(not(windows))]
    fn decision_cached(
        &self,
        path: &Path,
        dir: bool,
        _normalized: &mut (),
    ) -> Result<Decision<'_>> {
        let Ok(rel) = path.strip_prefix(&self.base) else {
            return Ok(Decision::None);
        };
        if let Matcher::Rg(rules) = &self.matcher {
            return Ok(match rules.matched(rel, dir) {
                ignore::Match::None => Decision::None,
                ignore::Match::Whitelist(_) => Decision::Include,
                ignore::Match::Ignore(glob) => Decision::Exclude(glob.original().into()),
            });
        }
        let Some(text) = rel.to_str() else {
            return Ok(Decision::None);
        };
        self.match_text(text, dir)
    }

    fn match_text(&self, text: &str, dir: bool) -> Result<Decision<'_>> {
        Ok(match &self.matcher {
            Matcher::Git(search) => {
                use gix_ignore::glob::pattern::Case;
                match search.pattern_matching_relative_path(text.into(), Some(dir), Case::Sensitive)
                {
                    None => Decision::None,
                    Some(m) if m.pattern.is_negative() => Decision::Include,
                    Some(m) => Decision::Exclude(m.pattern.to_string().into()),
                }
            }
            Matcher::Rg(_) => unreachable!(),
            Matcher::Docker(rules) => rules.decision(text, dir),
            Matcher::Npm(rules) => rules.decision(text, dir)?,
            Matcher::NodeIgnore(rules) => rules.decision(text, dir),
        })
    }
}

pub(in crate::engine) struct Block {
    pub reason: String,
    pub descend: bool,
}

impl Block {
    pub(super) fn prune(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            descend: false,
        }
    }
}

impl super::Layer {
    pub(super) fn has_files(&self, side: usize) -> bool {
        self.0.as_ref().is_some_and(|layer| layer.has_files[side])
    }

    pub(super) fn both_identical(&self) -> bool {
        self.0.as_ref().is_none_or(|layer| layer.both_identical)
    }

    pub(super) fn reason(&self, path: &Path, dir: bool, side: usize) -> Result<Option<Block>> {
        if !self.has_files(side) {
            return Ok(None);
        }
        let mut current = self.0.as_ref();
        let mut priority = 0;
        let mut ripgrep = None;
        let mut descend = None;
        let mut decided: Vec<&str> = Vec::new();
        #[cfg(windows)]
        let mut normalized: Option<Option<Cow<'_, str>>> = None;
        #[cfg(not(windows))]
        let mut normalized = ();
        while let Some(layer) = current {
            if !layer.has_files[side] {
                break;
            }
            current = layer.parent.0.as_ref();
            for file in layer.files[side].iter().rev() {
                // As in ripgrep, a higher-priority built-in file at an ancestor can
                // override a lower-priority built-in file closer to the candidate.
                let rank = match file.syntax {
                    Syntax::Ripgrep => 3,
                    Syntax::Ignore => 2,
                    Syntax::Git => 1,
                    _ => 0,
                };
                if rank != 0 && rank <= priority {
                    continue;
                }
                if rank == 0 && decided.contains(&file.name) {
                    continue;
                }
                let label = |rule: &str| {
                    format!(
                        "{}侧 {}   {}",
                        if side == 0 { "左" } else { "右" },
                        file.name,
                        rule
                    )
                };
                let matched = file
                    .decision_cached(path, dir, &mut normalized)
                    .with_context(|| format!("匹配 {} 时出错：{}", file.name, path.display()))?;
                match matched {
                    Decision::None => continue,
                    Decision::Descend(rule) => {
                        if rank == 0 {
                            decided.push(file.name);
                        }
                        if descend.is_none() {
                            descend = Some(Block {
                                reason: label(rule),
                                descend: true,
                            });
                        }
                    }
                    Decision::Exclude(rule) if rank == 0 => {
                        return Ok(Some(Block::prune(label(&rule))));
                    }
                    Decision::Exclude(rule) => {
                        ripgrep = Some(Block::prune(label(&rule)));
                        priority = rank;
                    }
                    Decision::Include if rank != 0 => {
                        ripgrep = None;
                        priority = rank;
                    }
                    Decision::Include => {
                        decided.push(file.name);
                    }
                }
            }
        }
        Ok(ripgrep.or(descend))
    }
}
