//! The scanner and the XML exporter must agree on matching parent directories.
use super::normalize_text;
use anyhow::Result;
#[cfg(not(target_os = "linux"))]
use regex::RegexSet;
#[cfg(target_os = "linux")]
use regex::bytes::RegexSet;
use std::{collections::HashSet, sync::Arc};

// As in NameFilter::MaskMatcher, exact paths do not consume any
// regular expression states. Share the tables across folder-pair scans.
struct Matcher {
    match_all: bool,
    literals: HashSet<Arc<str>>,
    patterns: RegexSet,
}
impl Matcher {
    fn matches(&self, value: &str) -> bool {
        if !self.literals.is_empty() && self.literals.contains(value) {
            return true;
        }
        if self.patterns.is_empty() {
            return false;
        }
        #[cfg(target_os = "linux")]
        let value = value.as_bytes();
        self.patterns.is_match(value)
    }
}
#[derive(Clone)]
pub(crate) struct Expressions {
    files: Arc<Matcher>,
    dirs: Arc<Matcher>,
}
impl Expressions {
    pub(crate) fn compile(text: &str) -> Result<Self> {
        let mut files = Vec::new();
        let mut dirs = Vec::new();
        let mut exact_files = HashSet::new();
        let mut exact_dirs = HashSet::new();
        let mut files_match_all = false;
        let mut dirs_match_all = false;
        // path_filter.cpp processes a leading separator *before* the
        // file/folder tag. "*/" also introduces a second root-level mask.
        for phrase in super::phrases(text) {
            let normalized = normalize_text(&phrase);
            let (body, kind) = super::split_kind(&normalized);
            if body.is_empty() {
                continue;
            }
            if body.bytes().all(|b| b == b'*') {
                if kind != super::Kind::Folder {
                    files_match_all = true;
                }
                if kind != super::Kind::File {
                    dirs_match_all = true;
                }
                continue;
            }
            if !body.contains(['*', '?']) {
                let name: Arc<str> = body.into();
                if kind != super::Kind::Folder && !files_match_all {
                    exact_files.insert(name.clone());
                }
                if kind != super::Kind::File && !dirs_match_all {
                    exact_dirs.insert(name);
                }
                continue;
            }
            // Linux Zchar is char. Wildcards operate on UTF-8 bytes, even
            // when a literal elsewhere in the expression is non-ASCII.
            #[cfg(target_os = "linux")]
            let (star, question) = ("(?-u:.*)", "(?-u:[^/])");
            #[cfg(not(target_os = "linux"))]
            let (star, question) = (".*", "[^/]");
            let wildcard = regex::escape(body)
                .replace(r"\*", star)
                .replace(r"\?", question);
            // Fold directory wildcard ancestor checks into the RegexSet so
            // matching runs in one pass instead of once per path separator.
            match kind {
                super::Kind::File => {
                    if !files_match_all {
                        files.push(format!(r"(?s)\A{wildcard}\z"));
                    }
                }
                super::Kind::Folder => {
                    if !files_match_all && !dirs_match_all {
                        files.push(format!(r"(?s)\A(?:{wildcard})/{star}\z"));
                    }
                    if !dirs_match_all {
                        dirs.push(format!(r"(?s)\A(?:{wildcard})(?:/{star})?\z"));
                    }
                }
                super::Kind::Both => {
                    let mask = format!(r"(?s)\A(?:{wildcard})(?:/{star})?\z");
                    if !files_match_all {
                        files.push(mask.clone());
                    }
                    if !dirs_match_all {
                        dirs.push(mask);
                    }
                }
            }
        }
        if files_match_all {
            exact_files.clear();
            files.clear();
        }
        if dirs_match_all {
            exact_dirs.clear();
            dirs.clear();
        }
        Ok(Self {
            files: Arc::new(Matcher {
                match_all: files_match_all,
                literals: exact_files,
                patterns: RegexSet::new(files)?,
            }),
            dirs: Arc::new(Matcher {
                match_all: dirs_match_all,
                literals: exact_dirs,
                patterns: RegexSet::new(dirs)?,
            }),
        })
    }
    pub(crate) fn matches(&self, path: &str, dir: bool) -> bool {
        let target = if dir { &self.dirs } else { &self.files };
        if target.match_all {
            return true;
        }
        if !dir && self.dirs.match_all && path.contains('/') {
            return true;
        }
        if target.matches(path) {
            return true;
        }
        // Wildcard directory ancestors are already folded into `target.patterns`,
        // so only exact literal directory prefixes need to be checked here.
        !self.dirs.literals.is_empty()
            && path
                .match_indices('/')
                .rev()
                .any(|(i, _)| self.dirs.literals.contains(&path[..i]))
    }
}

#[cfg(test)]
#[test]
fn large_exact_lists_preserve_file_and_folder_tags() {
    let mut rules = String::new();
    for i in 0..25000 {
        rules.push_str(&format!("docs/{i:05}/report.txt:|logs/{i:05}/\n"));
    }
    let list = Expressions::compile(&rules).unwrap();
    assert!(list.files.patterns.is_empty() && list.dirs.patterns.is_empty());
    assert!(list.matches("DOCS/24999/REPORT.TXT", false));
    assert!(!list.matches("DOCS/24999/REPORT.TXT", true));
    assert!(!list.matches("DOCS/24999/REPORT.TXT/CHILD", false));
    assert!(list.matches("LOGS/12123/SUB/CHILD", false));
    assert!(!list.matches("LOGS/12123", false));
    assert!(list.matches("LOGS/12123", true));
    assert!(!list.matches("LOGS/121234", true));
}
