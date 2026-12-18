//! Intersect two FFS wildcard expressions when neither fits in its own
//! XML filter. A pair of '*' states is the only cycle in the product:
//! consume their common run as one '*', then end either star.
use super::{Kind, normalize_text, phrases, split_kind};
use std::collections::BTreeSet;

pub(super) struct Budget {
    work: usize,
    bytes: usize,
}

impl Budget {
    pub(super) fn new() -> Self {
        Self {
            work: 100_000,
            bytes: 512 * 1024,
        }
    }

    pub(super) fn add(&mut self, out: &mut BTreeSet<String>, item: String) -> Option<()> {
        let cost = item.len() + 1;
        if out.insert(item) {
            self.bytes = self.bytes.checked_sub(cost)?;
            if out.len() > 4096 {
                return None;
            }
        }
        Some(())
    }

    pub(super) fn intersect(
        &mut self,
        left: &str,
        right: &str,
        out: &mut BTreeSet<String>,
    ) -> Option<()> {
        for a in phrases(left) {
            for b in phrases(right) {
                let (a, ak) = split_kind(&a);
                let (b, bk) = split_kind(&b);
                if a.is_empty() || b.is_empty() {
                    continue;
                }
                let a = normalize_text(a);
                let b = normalize_text(b);
                // path_filter.cpp::passFileFilter and passDirFilter. The
                // deeper match is either at the same path as the other
                // one or below a folder it matched. Every descendant of
                // two matched folders is already covered by the deeper one.
                let same = match (ak, bk) {
                    (Kind::Both, k) | (k, Kind::Both) => Some(k),
                    (x, y) => (x == y).then_some(x),
                };
                if let Some(kind) = same {
                    self.exact(&a, &b, kind, out)?;
                }
                if ak != Kind::File {
                    self.exact(&format!("{a}/*"), &b, bk, out)?;
                }
                if bk != Kind::File {
                    self.exact(&a, &format!("{b}/*"), ak, out)?;
                }
            }
        }
        Some(())
    }

    fn exact(&mut self, a: &str, b: &str, kind: Kind, out: &mut BTreeSet<String>) -> Option<()> {
        // Explicit stack so long user-supplied masks cannot overflow the
        // call stack. Charge the copied prefixes as well as state visits.
        let mut pending = vec![(a.as_bytes(), b.as_bytes(), Vec::new())];
        while let Some((mut x, mut y, mut prefix)) = pending.pop() {
            loop {
                self.work = self.work.checked_sub(1)?;
                if x.is_empty() || y.is_empty() || x == b"*" || y == b"*" {
                    if x == b"*" || y == b"*" {
                        let rest = if x == b"*" { y } else { x };
                        self.work = self.work.checked_sub(rest.len())?;
                        prefix.extend_from_slice(rest);
                    } else if !x.iter().chain(y).all(|&c| c == b'*') {
                        break;
                    }
                    self.emit(prefix, kind, out)?;
                    break;
                }
                if y[0] == b'*' {
                    std::mem::swap(&mut x, &mut y);
                }
                if x[0] == b'*' {
                    self.work = self.work.checked_sub(prefix.len())?;
                    if y[0] == b'*' {
                        prefix.push(b'*');
                        pending.push((&x[1..], y, prefix.clone()));
                    } else {
                        // Empty star, or consume the other pattern's token.
                        pending.push((&x[1..], y, prefix.clone()));
                        prefix.push(y[0]);
                    }
                } else {
                    let token = match (x[0], y[0]) {
                        (u, v) if u == v => u,
                        (b'?', b'/') | (b'/', b'?') => break,
                        (b'?', v) | (v, b'?') => {
                            // Linux Zchar is one byte. Do not assume that
                            // width for a non-ASCII literal on other systems.
                            if !cfg!(target_os = "linux") && !v.is_ascii() {
                                return None;
                            }
                            v
                        }
                        _ => break,
                    };
                    prefix.push(token);
                    x = &x[1..];
                }
                y = &y[1..];
            }
        }
        Some(())
    }

    fn emit(&mut self, bytes: Vec<u8>, kind: Kind, out: &mut BTreeSet<String>) -> Option<()> {
        let mut body = String::from_utf8(bytes).ok()?;
        if body.is_empty() || body.starts_with('/') || body.ends_with('/') || body.contains("//") {
            return Some(());
        }
        // Joining literals can create a new normalization boundary.
        if body.is_ascii() {
            if body.bytes().any(|b| b.is_ascii_lowercase()) {
                return None;
            }
        } else if normalize_text(&body) != body {
            return None;
        }
        // A leading */ would otherwise create a second root-level mask.
        if body.starts_with("*/") || body.trim_start() != body {
            body.insert(0, '/');
        }
        if kind == Kind::Both
            && body.trim_end() == body
            && !body.ends_with("/*")
            && !body.ends_with(':')
        {
            return self.add(out, body);
        }
        if kind != Kind::Folder {
            self.add(out, format!("{body}:"))?;
        }
        if kind != Kind::File {
            self.add(out, format!("{body}/"))?;
        }
        Some(())
    }
}
