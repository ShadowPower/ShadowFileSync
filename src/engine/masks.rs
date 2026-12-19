//! Match imported wildcard expressions independently of Git ignore syntax.
//! A mask can span separators. Directory matches cover their descendants.
use super::Stamp;
use crate::model::mask::{Expressions, normalize_text};
use crate::model::{Masks, Period};
use anyhow::{Context, Result};
use chrono::Datelike;
use std::{
    path::Path,
    time::{Duration, SystemTime},
};

#[derive(Clone)]
pub(super) struct Imported {
    include: Expressions,
    exclude: Expressions,
    min: u64,
    max: u64,
    since: Option<SystemTime>,
    limit_dirs: bool,
}
fn local_start_of_day<Tz: chrono::TimeZone>(
    date: chrono::NaiveDate,
    tz: &Tz,
) -> Option<chrono::DateTime<Tz>> {
    // Some time zones spring forward across 00:00 (e.g. 00:00 -> 01:00),
    // making midnight a non-existent local wall time. Step forward to the
    // earliest valid local instant on that calendar date.
    for minutes in 0..=180u32 {
        let h = minutes / 60;
        let m = minutes % 60;
        if let Some(dt) = date
            .and_hms_opt(h, m, 0)
            .and_then(|naive| tz.from_local_datetime(&naive).earliest())
        {
            return Some(dt);
        }
    }
    None
}

impl Imported {
    pub fn compile(f: &Masks, at: crate::paths::Instant) -> Result<Self> {
        f.validate_include()?;
        let since = if let Some(period) = &f.time {
            let now = at.date_naive();
            let date = match period {
                Period::Today | Period::Days(_) => now,
                Period::Month => now.with_day(1).unwrap(),
                Period::Year => now.with_ordinal(1).unwrap(),
            };
            let midnight =
                local_start_of_day(date, &at.timezone()).context("无法计算当地午夜时间")?;
            let days = if let Period::Days(d) = period {
                *d as u64
            } else {
                0
            };
            Some(
                SystemTime::from(midnight)
                    .checked_sub(Duration::from_secs(days * 86400))
                    .context("时间范围无效")?,
            )
        } else {
            None
        };
        Ok(Self {
            include: Expressions::compile(&f.include)?,
            exclude: Expressions::compile(&f.exclude)?,
            min: f.min.unwrap_or(0),
            max: f.max.unwrap_or(u64::MAX),
            since,
            limit_dirs: f.min.is_some() || f.max.is_some() || since.is_some(),
        })
    }
    #[allow(dead_code)]
    pub fn excluded(&self, path: &Path, dir: bool) -> bool {
        let name = normalize(path);
        self.excluded_normalized(&name, dir)
    }
    pub fn excluded_normalized(&self, name: &str, dir: bool) -> bool {
        self.exclude.matches(name, dir) || (!dir && !self.include.matches(name, false))
    }
    pub fn matches_limits(&self, stamp: &Stamp) -> bool {
        (stamp.extra().link.is_some() || (self.min..=self.max).contains(&stamp.size))
            && self.since.is_none_or(|t| stamp.modified >= t)
    }
    pub fn has_limits(&self) -> bool {
        self.limit_dirs
    }
    #[allow(dead_code)]
    pub fn allows_dir(&self, path: &Path) -> bool {
        !self.limit_dirs && self.include.matches(&normalize(path), true)
    }
    pub fn allows_dir_normalized(&self, name: &str) -> bool {
        !self.limit_dirs && self.include.matches(name, true)
    }
}
pub(super) fn normalize(path: &Path) -> String {
    let text = path.to_string_lossy();
    #[cfg(windows)]
    if text.contains('\\') {
        return normalize_text(&text.replace('\\', "/"));
    }
    normalize_text(&text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ffs_root_and_file_tags_follow_original_processing_order() {
        for mask in ["/*", "*/*", r"\*", r"*\*"] {
            let set = Expressions::compile(mask).unwrap();
            for path in ["ROOT", "DOCS/X", "A/B/C"] {
                assert!(
                    set.matches(path, false) && set.matches(path, true),
                    "{mask}"
                );
            }
        }
        let set = Expressions::compile("*/hello:|docs/*|/private/").unwrap();
        assert!(set.matches("HELLO", false));
        assert!(set.matches("A/HELLO", false));
        assert!(!set.matches("A/HELLO/FILE", false));
        assert!(!set.matches("DOCS", false));
        assert!(set.matches("DOCS/A/B", false));
        assert!(!set.matches("A/PRIVATE", true));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn ffs_question_matches_a_single_utf8_byte_after_normalization() {
        let set = Expressions::compile("a?.txt|b???.txt|q?z|e??.txt|中文/*").unwrap();
        for (path, yes) in [
            ("a中.txt", false),
            ("b中.txt", true),
            ("eé.txt", true),
            ("ee\u{301}.txt", true),
            ("q/z", false),
            ("q_z", true),
            ("中文/图片.jpg", true),
            ("中文.txt", false),
        ] {
            assert_eq!(set.matches(&normalize_text(path), false), yes, "{path}");
        }
    }

    #[test]
    fn translated_git_patterns_match_leaf_and_inherited_directory_rules() {
        use ignore::gitignore::GitignoreBuilder;
        let names = [
            "123", "1234", "01", "02", "456", "file~", "a.001", "b.002", "c.003", "other",
            "~$data", "._name", ".hidden", "文档",
        ];
        let mut paths = Vec::new();
        for name in names {
            paths.push(name.to_owned());
            for child in names {
                paths.push(format!("{name}/{child}"));
                paths.push(format!("root/{name}/{child}"));
            }
        }
        paths.extend(
            [
                "图片/a.TxT",
                "图片/b.TXT/child",
                "图片/a.TXT̈",
                "图片/备份/文件",
                "root/照片/旧.001",
                "root/照片/nested/b.Jpg",
                "#-7",
                "dir/#_7/leaf",
                "!.001",
                "x-456",
                "01/direct.001",
                "01/a/direct.002",
                "01/a/direct.0023",
                "01/a/file.001/nested",
                "01/a/containing567/file",
                "outer/01/456/123.0023",
                "outer/01/two/456/dir/123.001",
                "01/456/123",
                "01/02/456/123",
                "01/02/456/02/1234",
                "root/01/456/123",
                "01/456/other/1234/01",
                "other/01/02/456/02/1234",
                "1/2",
            ]
            .map(str::to_owned),
        );
        for line in [
            "**/{图片,照片}/",
            "**/照片/**/*.[Jj][pP][gG]",
            "*.[Tt][Xx][tT]",
            "*.[Tt][Xx][tT]/",
            "备份/",
            r"\#[-_.]7",
            r"\!.001",
            "*.00{1,23}",
            "*.00[[:digit:]]",
            "**/01/**/*.00{1,23}",
            "01/**/*.00[12]",
            "01/**/*567*/",
            "**/01/**/**/456/**/*.00{1,23}",
            "01/**/**/456",
            "**/**/456",
            "01/**/**",
            "01/**/*",
            "01/**/*/",
            "/**/01/**/*.00[12]",
            "/**/01/",
            "**/01/**/*",
            "01/*",
            "01/**",
            "01/*/",
            "01/**/",
            "**/01/*",
            "**/01/**",
            "/01/**/456/*",
            "**/01/**/456/**/",
            "*12*",
            "*12*/",
            "**/*12*",
            "01/12*",
            "/12*",
            "01/**/456",
            "**/01/**/456/",
            "/01/**/456/**/12*",
            "**/01/**/456/**/12*",
            "*.00[13]",
            "*.00[1-23]",
            "*.00[31-2]",
            "0[122]",
            "*",
            "*/",
            "*~",
            "/**",
            "/*",
            "/**/",
            "/*/",
            "**/",
            "**/*/",
            "**/01",
            "01/",
            "/01",
            "/01/",
            "01/456",
            "**/01/456",
            "**/01/456/",
            "*.00[1-2]",
            "**/*.002",
            "~$*",
            "._*",
            ".*/",
            "123*/",
            "123*",
            "0[1-2]",
            "**/*",
            "*~/",
        ] {
            let compile = |include| {
                Expressions::compile(&crate::migration::export::convert_git(line, include).unwrap())
                    .unwrap()
            };
            let set = compile(true);
            let exclude = compile(false);
            let mut builder = GitignoreBuilder::new(".");
            builder.add_line(None, line).unwrap();
            let git = builder.build().unwrap();
            for path in &paths {
                for dir in [true, false] {
                    let native = git.matched_path_or_any_parents(path, dir).is_ignore();
                    let ignored = git.matched(path, dir).is_ignore()
                        || Path::new(path)
                            .ancestors()
                            .skip(1)
                            .filter(|p| !p.as_os_str().is_empty())
                            .any(|p| git.matched(p, true).is_ignore());
                    assert_eq!(
                        exclude.matches(&normalize_text(path), dir),
                        ignored,
                        "exclude {line:?} at {path}, dir={dir}"
                    );
                    assert_eq!(
                        set.matches(&normalize_text(path), dir),
                        native,
                        "include {line:?} at {path}, dir={dir}"
                    );
                }
            }
        }
    }

    #[test]
    fn sparse_intersections_preserve_normalized_unicode_ancestors() {
        let mut left = Masks {
            include: (0..1500)
                .map(|i| format!("集/É/{i:04}/"))
                .collect::<Vec<_>>()
                .join("|"),
            ..Default::default()
        };
        let right = Masks {
            include: (1000..2500)
                .map(|i| format!("集/e\u{301}/{i:04}/a:"))
                .collect::<Vec<_>>()
                .join("|"),
            ..Default::default()
        };
        assert!(left.export_intersection(&right, true));
        assert_eq!(left.include.lines().count(), 500);
        let list = Expressions::compile(&left.include).unwrap();
        for (i, yes) in [(999, false), (1000, true), (1499, true), (1500, false)] {
            let path = format!("集/É/{i:04}/A");
            assert_eq!(list.matches(&path, false), yes);
            assert!(!list.matches(&path, true));
        }
    }

    #[test]
    fn exported_intersections_preserve_file_and_ancestor_matches() {
        let masks = [
            "*",
            "/*",
            "*/*",
            "*/",
            "*:",
            "a",
            "a:",
            "a/",
            "a/*",
            "a/*:",
            "a/a/",
            "a/b",
            "ab/",
            "a.txt/",
            "a*",
            "*a",
            "ab*",
            "*bc",
            "*.txt",
            "*.txt:",
            "*.txt/",
            "*/b",
            "*/b:",
            "*/b/",
            "a/|b/",
            "a/b/|c/",
            "*.txt|*.png",
            "foo/*|a/",
            "a/*.txt",
            "*/foo/*",
            "*/a/?*",
            "*/a/*:",
            "/*/b",
            "*/*/",
            "*a*",
            "*/b*",
            "*b*:",
            "a?*",
            "a*?/",
            "a/*.?xt:",
            "a*/*b",
            "a*/*b/",
            "*/?.txt",
            "*/?/*",
            "a/b*:",
            "*?b*",
            "?*?",
            "*/*:",
            "*/a/*/b",
            "*foo*/x",
            "*/foo/?",
            "a?c",
            "*资料*",
            "*é*",
            "*?é",
            "*/a*/b:",
            "/a/*",
            "资料/*",
            "资料/子目录/",
            "*/资料",
            "*料",
            "É/",
            "*/e\u{301}",
        ];
        let mut paths = Vec::new();
        for path in [
            "资料",
            "资料/子目录",
            "É",
            "A",
            "B",
            "C",
            "AB",
            "ABC",
            "FOO",
            "A.TXT",
            "B.PNG",
            "A/B",
            "A/A",
            "B/A",
            "A/B/C",
        ] {
            paths.push(path.to_string());
            for leaf in [
                "X", "A", "B", "ABBC", "A.TXT", "B.PNG", "FOO/X", "A/B/C", "X/B", "X/B/C",
                "X.TXT/Y",
            ] {
                paths.push(format!("{path}/{leaf}"));
            }
        }
        let mut cache = std::collections::HashMap::new();
        let mut matches = |s: &str| {
            cache
                .entry(s.to_owned())
                .or_insert_with(|| {
                    let exp = Expressions::compile(s).unwrap();
                    paths
                        .iter()
                        .map(|p| [exp.matches(p, false), exp.matches(p, true)])
                        .collect::<Vec<_>>()
                })
                .clone()
        };
        for a in masks {
            for b in masks {
                let mut layer = Masks {
                    include: a.into(),
                    ..Default::default()
                };
                if !layer.export_intersection(
                    &Masks {
                        include: b.into(),
                        ..Default::default()
                    },
                    true,
                ) {
                    continue;
                }
                let (x, y) = (matches(a), matches(b));
                let (yes, no) = (matches(&layer.include), matches(&layer.exclude));
                for (i, path) in paths.iter().enumerate() {
                    for dir in 0..2 {
                        assert_eq!(
                            x[i][dir] && y[i][dir],
                            yes[i][dir] && !no[i][dir],
                            "{a} AND {b} -> {layer:?} at {path}, dir={dir}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn midnight_dst_spring_forward_falls_back_to_earliest_valid_time() {
        use chrono::{FixedOffset, LocalResult, NaiveDate, NaiveDateTime, NaiveTime, TimeZone};

        #[derive(Clone, Debug)]
        struct MidnightGap;

        #[allow(deprecated)]
        impl TimeZone for MidnightGap {
            type Offset = FixedOffset;
            fn from_offset(_offset: &Self::Offset) -> Self {
                Self
            }
            fn offset_from_local_date(&self, _local: &NaiveDate) -> LocalResult<Self::Offset> {
                LocalResult::Single(FixedOffset::east_opt(-3 * 3600).unwrap())
            }
            fn offset_from_local_datetime(
                &self,
                local: &NaiveDateTime,
            ) -> LocalResult<Self::Offset> {
                let one_am = NaiveTime::from_hms_opt(1, 0, 0).unwrap();
                if local.time() < one_am {
                    LocalResult::None
                } else {
                    LocalResult::Single(FixedOffset::east_opt(-2 * 3600).unwrap())
                }
            }
            fn offset_from_utc_date(&self, _utc: &NaiveDate) -> Self::Offset {
                FixedOffset::east_opt(-2 * 3600).unwrap()
            }
            fn offset_from_utc_datetime(&self, _utc: &NaiveDateTime) -> Self::Offset {
                FixedOffset::east_opt(-2 * 3600).unwrap()
            }
        }

        let date = NaiveDate::from_ymd_opt(2024, 11, 3).unwrap();
        let start = local_start_of_day(date, &MidnightGap).unwrap();
        assert_eq!(
            start.naive_local().time(),
            NaiveTime::from_hms_opt(1, 0, 0).unwrap()
        );
    }
}
