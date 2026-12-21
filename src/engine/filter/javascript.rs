//! Compile one slash-free segment. Only npm enables minimatch extglobs.
//! Quote literals before passing the generated expression to a regex engine.
use anyhow::{Result, ensure};

#[derive(Default, Clone, Copy)]
pub(super) struct SegmentFlags {
    pub has_lookaround: bool,
    pub has_class: bool,
}

#[inline]
pub(super) fn push_escaped(out: &mut String, c: char) {
    if matches!(
        c,
        '\\' | '.'
            | '+'
            | '*'
            | '?'
            | '('
            | ')'
            | '|'
            | '['
            | ']'
            | '{'
            | '}'
            | '^'
            | '$'
            | '#'
            | '&'
            | '-'
            | '~'
    ) {
        out.push('\\');
    }
    out.push(c);
}

pub(super) struct Extglob {
    seqs: Vec<Vec<Atom>>,
    root: usize,
}

#[derive(Clone, Copy)]
enum ExtKind {
    One,
    ZeroOrOne,
    ZeroOrMore,
    OneOrMore,
    Not,
}

enum Atom {
    Literal(String),
    AnyChar,
    AnyStar,
    Class(regex::Regex),
    Group(ExtKind, Vec<usize>),
}

impl Extglob {
    pub(super) fn compile(text: &str) -> Result<Self> {
        let chars: Vec<_> = text.chars().collect();
        let mut seqs = Vec::new();
        let root = parse_atoms(&chars, 0, &mut seqs)?;
        Ok(Self { seqs, root })
    }

    pub(super) fn is_match(&self, text: &str) -> bool {
        let chars: Vec<char> = text.chars().collect();
        let mut buf = String::with_capacity(4);
        let mut span_memo = std::collections::HashMap::new();
        match_seq(
            &self.seqs,
            self.root,
            &chars,
            0,
            chars.len(),
            &mut buf,
            &mut span_memo,
        )
    }
}

fn parse_atoms(chars: &[char], depth: u8, seqs: &mut Vec<Vec<Atom>>) -> Result<usize> {
    ensure!(depth <= 8, "扩展通配符嵌套过深");
    let mut atoms = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        i += 1;
        if matches!(c, '@' | '!' | '?' | '+' | '*')
            && chars.get(i) == Some(&'(')
            && let Some((end, parts)) = alternatives(chars, i + 1)
        {
            let kind = match c {
                '@' => ExtKind::One,
                '?' => ExtKind::ZeroOrOne,
                '*' => ExtKind::ZeroOrMore,
                '+' => ExtKind::OneOrMore,
                '!' => ExtKind::Not,
                _ => unreachable!(),
            };
            let mut alts = Vec::with_capacity(parts.len());
            for alt in parts {
                alts.push(parse_atoms(alt, depth + 1, seqs)?);
            }
            atoms.push(Atom::Group(kind, alts));
            i = end + 1;
            continue;
        }
        match c {
            '*' => {
                while chars.get(i) == Some(&'*') && chars.get(i + 1) != Some(&'(') {
                    i += 1;
                }
                if !matches!(atoms.last(), Some(Atom::AnyStar)) {
                    atoms.push(Atom::AnyStar);
                }
            }
            '?' => atoms.push(Atom::AnyChar),
            '\\' if i < chars.len() => {
                atoms.push(Atom::Literal(chars[i].to_lowercase().to_string()));
                i += 1;
            }
            '[' => {
                if let Some((end, class)) = character_class(chars, i) {
                    let re = regex::RegexBuilder::new(&format!(r"(?s)\A{class}\z"))
                        .case_insensitive(true)
                        .build()?;
                    atoms.push(Atom::Class(re));
                    i = end + 1;
                } else {
                    atoms.push(Atom::Literal("[".to_owned()));
                }
            }
            _ => atoms.push(Atom::Literal(c.to_lowercase().to_string())),
        }
    }
    let id = seqs.len();
    seqs.push(atoms);
    Ok(id)
}

struct SeqMatcher<'a> {
    seqs: &'a [Vec<Atom>],
    atoms: &'a [Atom],
    text: &'a [char],
    start: usize,
    end: usize,
    stride: usize,
    memo: Vec<u8>,
}

impl SeqMatcher<'_> {
    fn go(
        &mut self,
        idx: usize,
        pos: usize,
        buf: &mut String,
        span_memo: &mut std::collections::HashMap<(usize, usize, usize), bool>,
    ) -> bool {
        let key = idx * self.stride + (pos - self.start);
        if self.memo[key] != 0 {
            return self.memo[key] == 2;
        }
        let ok = if idx == self.atoms.len() {
            pos == self.end
        } else {
            match &self.atoms[idx] {
                Atom::Literal(lower) => {
                    pos < self.end
                        && self.text[pos].to_lowercase().eq(lower.chars())
                        && self.go(idx + 1, pos + 1, buf, span_memo)
                }
                Atom::AnyChar => {
                    pos < self.end
                        && self.text[pos] != '/'
                        && self.go(idx + 1, pos + 1, buf, span_memo)
                }
                Atom::AnyStar => {
                    (pos..=self.end).any(|next| self.go(idx + 1, next, buf, span_memo))
                }
                Atom::Class(re) => {
                    pos < self.end && {
                        buf.clear();
                        buf.push(self.text[pos]);
                        re.is_match(buf) && self.go(idx + 1, pos + 1, buf, span_memo)
                    }
                }
                Atom::Group(kind, alts) => match kind {
                    ExtKind::One => (pos..=self.end).any(|mid| {
                        alts.iter().any(|&alt| {
                            match_seq(self.seqs, alt, self.text, pos, mid, buf, span_memo)
                        }) && self.go(idx + 1, mid, buf, span_memo)
                    }),
                    ExtKind::ZeroOrOne => {
                        self.go(idx + 1, pos, buf, span_memo)
                            || (pos..=self.end).any(|mid| {
                                alts.iter().any(|&alt| {
                                    match_seq(self.seqs, alt, self.text, pos, mid, buf, span_memo)
                                }) && self.go(idx + 1, mid, buf, span_memo)
                            })
                    }
                    ExtKind::ZeroOrMore => {
                        let mut reachable = vec![false; self.end - pos + 1];
                        reachable[0] = true;
                        for off in 0..=(self.end - pos) {
                            if !reachable[off] {
                                continue;
                            }
                            let cur = pos + off;
                            if self.go(idx + 1, cur, buf, span_memo) {
                                self.memo[key] = 2;
                                return true;
                            }
                            for next in (cur + 1)..=self.end {
                                if !reachable[next - pos]
                                    && alts.iter().any(|&alt| {
                                        match_seq(
                                            self.seqs, alt, self.text, cur, next, buf, span_memo,
                                        )
                                    })
                                {
                                    reachable[next - pos] = true;
                                }
                            }
                        }
                        false
                    }
                    ExtKind::OneOrMore => {
                        let mut reachable = vec![false; self.end - pos + 1];
                        let mut queue = Vec::new();
                        for next in pos..=self.end {
                            if alts.iter().any(|&alt| {
                                match_seq(self.seqs, alt, self.text, pos, next, buf, span_memo)
                            }) {
                                reachable[next - pos] = true;
                                queue.push(next);
                            }
                        }
                        let mut head = 0;
                        while head < queue.len() {
                            let cur = queue[head];
                            head += 1;
                            if self.go(idx + 1, cur, buf, span_memo) {
                                self.memo[key] = 2;
                                return true;
                            }
                            for next in (cur + 1)..=self.end {
                                if !reachable[next - pos]
                                    && alts.iter().any(|&alt| {
                                        match_seq(
                                            self.seqs, alt, self.text, cur, next, buf, span_memo,
                                        )
                                    })
                                {
                                    reachable[next - pos] = true;
                                    queue.push(next);
                                }
                            }
                        }
                        false
                    }
                    ExtKind::Not => (pos..=self.end).any(|mid| {
                        !alts.iter().any(|&alt| {
                            match_seq(self.seqs, alt, self.text, pos, mid, buf, span_memo)
                        }) && self.go(idx + 1, mid, buf, span_memo)
                    }),
                },
            }
        };
        self.memo[key] = if ok { 2 } else { 1 };
        ok
    }
}

fn match_seq(
    seqs: &[Vec<Atom>],
    seq_id: usize,
    text: &[char],
    start: usize,
    end: usize,
    buf: &mut String,
    span_memo: &mut std::collections::HashMap<(usize, usize, usize), bool>,
) -> bool {
    if let Some(&cached) = span_memo.get(&(seq_id, start, end)) {
        return cached;
    }
    let atoms = &seqs[seq_id];
    let stride = end - start + 1;
    let mut matcher = SeqMatcher {
        seqs,
        atoms,
        text,
        start,
        end,
        stride,
        memo: vec![0u8; (atoms.len() + 1) * stride],
    };
    let ok = matcher.go(0, start, buf, span_memo);
    span_memo.insert((seq_id, start, end), ok);
    ok
}

pub(super) fn segment(text: &str, npm: bool) -> Result<String> {
    Ok(segment_info(text, npm)?.0)
}

pub(super) fn segment_info(text: &str, npm: bool) -> Result<(String, SegmentFlags)> {
    let chars: Vec<_> = text.chars().collect();
    let mut flags = SegmentFlags::default();
    let out = compile(&chars, npm, 0, &mut flags)?;
    Ok((out, flags))
}

fn compile(chars: &[char], npm: bool, depth: u8, flags: &mut SegmentFlags) -> Result<String> {
    ensure!(depth <= 32, "扩展通配符嵌套过深");
    let mut out = String::with_capacity(chars.len());
    let mut i = 0;
    // Negative extglobs must reject the alternative followed by the
    // remaining pattern, e.g. !(spec|test).js, not any matching prefix.
    let mut negatives = Vec::new();
    while i < chars.len() {
        let c = chars[i];
        i += 1;
        if npm
            && matches!(c, '@' | '!' | '?' | '+' | '*')
            && chars.get(i) == Some(&'(')
            && let Some((end, parts)) = alternatives(chars, i + 1)
        {
            let mut inner = Vec::with_capacity(parts.len());
            for alt in parts {
                inner.push(compile(alt, npm, depth + 1, flags)?);
            }
            let group = format!("(?:{})", inner.join("|"));
            match c {
                '!' => {
                    flags.has_lookaround = true;
                    let at = out.len();
                    out.push_str("[^/]*");
                    negatives.push((at, out.len(), group));
                }
                '@' => out.push_str(&group),
                _ => {
                    out.push_str(&group);
                    out.push(c);
                }
            }
            i = end + 1;
            continue;
        }
        match c {
            '*' => {
                while chars.get(i) == Some(&'*') && chars.get(i + 1) != Some(&'(') {
                    i += 1;
                }
                out.push_str("[^/]*")
            }
            '?' => out.push_str("[^/]"),
            '\\' if i < chars.len() => {
                push_escaped(&mut out, chars[i]);
                i += 1;
            }
            '[' => {
                if let Some((end, class)) = character_class(chars, i) {
                    flags.has_class = true;
                    out.push_str(&class);
                    i = end + 1;
                } else {
                    push_escaped(&mut out, c);
                }
            }
            _ => push_escaped(&mut out, c),
        }
    }
    for (at, end, group) in negatives.into_iter().rev() {
        ensure!(out.len() < 65536, "否定通配符展开过长");
        let assertion = format!(r"(?!{group}{}\z)", &out[end..]);
        out.insert_str(at, &assertion);
    }
    Ok(out)
}

fn alternatives(chars: &[char], mut start: usize) -> Option<(usize, Vec<&[char]>)> {
    let mut parts = Vec::new();
    let mut depth = 0;
    let mut i = start;
    while i < chars.len() {
        match chars[i] {
            '\\' => i += 1,
            '[' => {
                if let Some((end, _)) = character_class(chars, i + 1) {
                    i = end;
                }
            }
            '(' => depth += 1,
            ')' if depth == 0 => {
                parts.push(&chars[start..i]);
                return Some((i, parts));
            }
            ')' => depth -= 1,
            '|' if depth == 0 => {
                parts.push(&chars[start..i]);
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn character_class(chars: &[char], mut i: usize) -> Option<(usize, String)> {
    let negated = matches!(chars.get(i), Some('!' | '^'));
    let mut out = if negated {
        i += 1;
        // Negated segment character classes must never match path separators.
        String::from("[^/")
    } else {
        // Positive character classes subtract `/` so ranges like `[.-0]` and
        // POSIX classes like `[[:punct:]]` never cross directory separators.
        String::from("[[")
    };
    let first = i;
    let mut can_start_range = false;
    let mut pending_range = false;
    while i < chars.len() {
        match chars[i] {
            ']' if i != first => {
                if pending_range {
                    out.push_str(r"\-");
                }
                if negated {
                    out.push(']');
                } else {
                    out.push_str("]--[/]]");
                }
                return Some((i, out));
            }
            '[' if chars.get(i + 1) == Some(&':') => {
                let n = chars[i + 2..].windows(2).position(|w| w == [':', ']'])?;
                let name: String = chars[i + 2..i + 2 + n].iter().collect();
                if !matches!(
                    name.as_str(),
                    "alnum"
                        | "alpha"
                        | "ascii"
                        | "blank"
                        | "cntrl"
                        | "digit"
                        | "graph"
                        | "lower"
                        | "print"
                        | "punct"
                        | "space"
                        | "upper"
                        | "word"
                        | "xdigit"
                ) {
                    return None;
                }
                if pending_range {
                    out.push_str(r"\-");
                    pending_range = false;
                }
                out.push_str("[[:");
                out.push_str(&name);
                out.push_str(":]]");
                can_start_range = false;
                i += n + 3;
            }
            '-' if can_start_range
                && !pending_range
                && chars
                    .get(i + 1)
                    .is_some_and(|&next| next != ']' && next != '-') =>
            {
                // Defer emitting `-` until we know the next token is a valid
                // single-character range endpoint (not a POSIX class or second `-`).
                pending_range = true;
            }
            '\\' => {
                i += 1;
                let escaped = *chars.get(i)?;
                if pending_range {
                    out.push('-');
                    pending_range = false;
                    can_start_range = false;
                } else {
                    can_start_range = true;
                }
                push_escaped(&mut out, escaped);
            }
            literal => {
                if pending_range {
                    out.push('-');
                    pending_range = false;
                    can_start_range = false;
                } else {
                    can_start_range = true;
                }
                push_escaped(&mut out, literal);
            }
        }
        i += 1;
    }
    None
}
