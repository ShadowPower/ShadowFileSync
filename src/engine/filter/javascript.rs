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
    let mut out = String::from("[");
    if matches!(chars.get(i), Some('!' | '^')) {
        // Negated segment character classes must never match path separators.
        out.push_str("^/");
        i += 1;
    }
    let first = i;
    while i < chars.len() {
        match chars[i] {
            ']' if i != first => {
                out.push(']');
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
                out.push_str("[[:");
                out.push_str(&name);
                out.push_str(":]]");
                i += n + 3;
            }
            '\\' => {
                i += 1;
                push_escaped(&mut out, *chars.get(i)?);
            }
            '-' if i > first && chars.get(i + 1) != Some(&']') => out.push('-'),
            literal => push_escaped(&mut out, literal),
        }
        i += 1;
    }
    None
}
