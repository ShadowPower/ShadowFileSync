//! FreeFileSync base/multi_rename.cpp. Split stems and extensions separately.
//! Within the shortest string, prefer the first longest common substring.
use super::*;

#[derive(Default)]
pub(super) struct Parts<'a> {
    phrase: String,
    columns: Vec<Vec<&'a str>>,
    slots: Vec<usize>,
}

fn common<'a>(names: &[&'a str]) -> &'a str {
    // FreeFileSync orders substrings by std::wstring length. On Windows
    // a supplementary character takes two units. Round up at the end of
    // a candidate and skip invalid starts so surrogate pairs stay intact.
    let units = |s: &str| {
        if cfg!(windows) {
            s.encode_utf16().count()
        } else {
            s.chars().count()
        }
    };
    let Some(&short) = names.iter().min_by_key(|s| units(s)) else {
        return "";
    };
    let mut edges = vec![0];
    for (i, c) in short.char_indices() {
        let end = i + c.len_utf8();
        if cfg!(windows) && c.len_utf16() == 2 {
            edges.push(end);
        }
        edges.push(end);
    }
    let mut best = "";
    let mut low = 1;
    let mut high = edges.len() - 1;
    while low <= high {
        let len = (low + high) / 2;
        if let Some(part) = (len..edges.len())
            .filter(|&end| edges[end - len] != edges[end - len + 1])
            .map(|end| &short[edges[end - len]..edges[end]])
            .find(|part| names.iter().all(|s| s.contains(part)))
        {
            best = part;
            low = len + 1;
        } else {
            high = len - 1;
        }
    }
    best
}

impl<'a> Parts<'a> {
    fn split(&mut self, names: Vec<&'a str>, original: &[&'a str]) {
        if self.columns.len() == 10 || names.iter().all(|s| s.is_empty()) {
            return;
        }
        let part = common(&names);
        if part.is_empty() {
            let index = self.columns.len();
            self.phrase
                .push(char::from_u32('❶' as u32 + index as u32).unwrap());
            if index == 9 {
                self.columns.push(
                    original
                        .iter()
                        .zip(names)
                        .map(|(&full, rest)| {
                            let offset = rest.as_ptr() as usize - full.as_ptr() as usize;
                            &full[offset..]
                        })
                        .collect(),
                );
            } else {
                self.columns.push(names);
            }
            return;
        }
        let (before, after) = names.iter().map(|s| s.split_once(part).unwrap()).unzip();
        self.split(before, original);
        if self.columns.len() < 10 {
            // Common text is literal even when the name itself contains a
            // placeholder glyph or a ShadowFileSync numbering expression.
            for c in part.chars() {
                match c {
                    '{' => self.phrase.push_str("{{"),
                    '❶'..='❿' => self.phrase.extend(['{', c, '}']),
                    _ => self.phrase.push(c),
                }
            }
            self.split(after, original);
        }
    }
    fn build(names: Vec<&'a str>) -> Self {
        let mut result = Self::default();
        let (stems, ext) = names
            .iter()
            .map(|s| s.split_at(s.rfind('.').unwrap_or(s.len())))
            .unzip();
        result.split(stems, &names);
        result.split(ext, &names);
        result
    }
    pub(super) fn append(&self, out: &mut String, text: &str, index: usize) {
        for c in text.chars() {
            if let Some(column) = self.columns.get((c as usize).wrapping_sub('❶' as usize)) {
                out.push_str(column[self.slots.get(index).copied().unwrap_or(index)]);
            } else {
                out.push(c);
            }
        }
    }
}
impl Plan {
    pub(super) fn parts(&self, ids: &[usize], request: &EditRequest) -> Parts<'_> {
        // main_dlg.cpp passes the left names first and the right names
        // second. This decides ties in findLongestSubstring. Keep a mapping
        // back to display order for sequence numbers and the preview.
        let mut names = [Vec::new(), Vec::new()];
        let mut slots = Vec::new();
        for &id in ids {
            let Some(row) = self.rows.get(id) else {
                return Parts::default();
            };
            if row.omitted || row.diff == Diff::Ambiguous {
                continue;
            }
            for (side, group) in names.iter_mut().enumerate() {
                if request.selects(id, side) && row.sides[side].is_some() {
                    slots.push((side, group.len()));
                    group.push(row.path(side).file_name().unwrap().to_str().unwrap_or(""));
                }
            }
        }
        let [mut left, right] = names;
        let offset = left.len();
        left.extend(right);
        let mut parts = Parts::build(left);
        parts.slots = slots
            .into_iter()
            .map(|(side, i)| i + side * offset)
            .collect();
        parts
    }

    pub fn rename_pattern(&self, ids: &[usize], request: &EditRequest) -> String {
        self.parts(ids, request).phrase
    }
}

#[test]
fn original_placeholders_split_unicode_and_tenth_keeps_tail() {
    for names in [
        vec!["照片-甲.avi", "照片-乙.mp4"],
        vec!["a-b-c-d-e-f-g-h-i-j-k.txt", "0-1-2-3-4-5-6-7-8-9-0.txt"],
    ] {
        let parts = Parts::build(names.clone());
        assert!(parts.phrase == "照片-❶.❷" || parts.phrase == "❶-❷-❸-❹-❺-❻-❼-❽-❾-❿");
        for (i, name) in names.iter().enumerate() {
            let mut result = String::new();
            parts.append(&mut result, &parts.phrase, i);
            assert_eq!(&result, name);
        }
    }
}

#[test]
fn rename_common_substrings_use_native_wide_character_lengths() {
    let names = ["ab😀", "😀ab"];
    assert_eq!(common(&names), "ab");
    let names = ["a😀", "😀a"];
    assert_eq!(common(&names), if cfg!(windows) { "😀" } else { "a" });
    assert_eq!(common(&["😀甲", "😁乙"]), "");
    assert_eq!(common(&["😀aXbc", "bcY😁a"]), "bc");
    assert_eq!(common(&["😀甲", "乙😀甲"]), "😀甲");
}
