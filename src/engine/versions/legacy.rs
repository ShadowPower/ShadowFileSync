//! Read a user-selected FreeFileSync archive. No inferred entry ever
//! enters the retention ledger. The archive itself has no side marker.
use super::*;
use chrono::{NaiveDateTime, TimeZone, Timelike};
use same_file::Handle;
use std::sync::Arc;

const TIME: &str = "%Y-%m-%d %H%M%S";

pub(super) fn resolve_local<T: TimeZone>(tz: &T, date: NaiveDateTime) -> Option<DateTime<T>> {
    if let Some(dt) = tz.from_local_datetime(&date).earliest() {
        return Some(dt);
    }
    // Inside a DST spring-forward gap: advance to the first valid local
    // instant after the skipped wall-clock interval (gaps are at most 2h).
    let floor_min = date.date().and_hms_opt(date.hour(), date.minute(), 0)?;
    for minutes in 1..=180 {
        let candidate = floor_min + chrono::Duration::minutes(minutes);
        if let Some(dt) = tz.from_local_datetime(&candidate).earliest() {
            return Some(dt);
        }
    }
    None
}

pub(super) fn timestamp_parts(text: &str) -> Option<(NaiveDateTime, DateTime<Local>)> {
    if text.len() != 17 {
        return None;
    }
    let date = NaiveDateTime::parse_from_str(text, TIME).ok()?;
    if date.format(TIME).to_string() != text {
        return None;
    }
    let time = resolve_local(&Local, date)?;
    Some((date, time))
}

pub(super) fn timestamp(text: &str) -> Option<DateTime<Local>> {
    timestamp_parts(text).map(|(_, time)| time)
}

pub(super) fn stamped_name_parts(name: &str) -> Option<(&str, NaiveDateTime, DateTime<Local>)> {
    // A leading dot counts as the extension too (e.g. .env).
    let ext = name.rfind('.').map_or("", |i| &name[i..]);
    let stem = name.strip_suffix(ext)?;
    let (original, suffix) = stem.split_at_checked(stem.len().checked_sub(18)?)?;
    if original.is_empty() || !original.ends_with(ext) || original == "." || original == ".." {
        return None;
    }
    let (date, time) = timestamp_parts(suffix.strip_prefix(' ')?)?;
    Some((original, date, time))
}

pub(super) fn stamped_name(name: &str) -> Option<(&str, DateTime<Local>)> {
    stamped_name_parts(name).map(|(original, _, time)| (original, time))
}

#[derive(Clone)]
pub(super) struct Source {
    pub rel: PathBuf,
    roots: Arc<[Handle; 2]>,
}

impl Source {
    pub fn verify(&self, loc: &Location, saved: &Saved) -> Result<()> {
        for (path, id) in [&loc.root, &loc.base].iter().zip(self.roots.iter()) {
            ensure!(
                &Handle::from_path(path)? == id && path.canonicalize()? == **path,
                "选择版本后目录已改变，请重新读取"
            );
        }
        let path = loc.base.join(&self.rel);
        let meta = fs::symlink_metadata(&path)?;
        let stamp = Stamp::read_entry(&path, &meta)?;
        ensure!(
            stamp.same(&saved.file)
                && stamp.modified == saved.file.modified
                && stamp.file_id == saved.file.file_id
                && (!stamp.dir || fs::read_dir(&path)?.next().is_none()),
            "原存档文件已被替换，请重新读取"
        );
        Ok(())
    }
}

pub fn legacy_versions(
    job: &Job,
    pair: usize,
    data: &Path,
    side: usize,
    folder: &str,
    replace: bool,
    p: &Progress,
) -> Result<Vec<Version>> {
    ensure!(!folder.trim().is_empty(), "请选择 FreeFileSync 版本目录");
    let paths = &job.pairs[pair];
    let at = Local::now();
    let target = [&paths.left, &paths.right][side];
    ensure!(!target.trim().is_empty(), "请先填写恢复目标侧的目录");
    if remote::is_remote(target) || remote::is_remote(folder) {
        let b = Arc::new(bridge::Bridge::open(
            job,
            (pair, side),
            data,
            at,
            at,
            Some(folder),
            p,
        )?);
        let mut items = vec![];
        b.list(side, p, &mut items, Some(replace))?;
        sort(&mut items);
        return Ok(items);
    }
    let config = Protection {
        deletion: Deletion::Versions,
        folder: folder.to_string(),
        ..Default::default()
    };
    let loc = Arc::new(Location::open(
        &crate::paths::resolve(target, at)?,
        &config,
        data,
        at,
    )?);
    let base = &loc.base;
    let data = data.canonicalize().unwrap_or_else(|_| data.to_owned());
    ensure!(
        !data.starts_with(base)
            && !base.starts_with(&data)
            && !loc.root.starts_with(&data)
            && !data.starts_with(&loc.root),
        "版本目录或恢复目标与应用数据重叠"
    );
    for text in job
        .pairs
        .iter()
        .flat_map(|pair| [&pair.left, &pair.right])
        .filter(|s| !s.trim().is_empty())
    {
        let (root, _) = roots::Anchor::endpoint(text, at)?;
        ensure!(!roots::overlap(&root, base), "旧存档目录不能与同步目录重叠");
    }
    let roots = Arc::new([Handle::from_path(&loc.root)?, Handle::from_path(base)?]);
    let mut pending = vec![(PathBuf::new(), None)];
    let mut items = Vec::new();
    while let Some((dir, folder_time)) = pending.pop() {
        p.check()?;
        let abs = base.join(&dir);
        ensure!(
            abs.canonicalize()? == abs && fs::symlink_metadata(&abs)?.is_dir(),
            "版本目录已改变"
        );
        for item in fs::read_dir(&abs).with_context(|| format!("无法读取 {}", abs.display()))? {
            p.check()?;
            let item = item?;
            let path = dir.join(item.file_name());
            if filter::internal(&path) {
                continue;
            }
            let meta = fs::symlink_metadata(item.path())?;
            if special(&meta) && !(meta.is_symlink() && job.links_for(pair) == LinkMode::Direct) {
                continue;
            }
            if meta.is_dir() {
                let time = if !replace && dir.as_os_str().is_empty() {
                    item.file_name().to_str().and_then(timestamp)
                } else {
                    folder_time
                };
                if (!replace && folder_time.is_none())
                    || fs::read_dir(item.path())?.next().is_some()
                {
                    pending.push((path, time));
                    continue;
                }
            }
            let Some(saved) = entry(&path, Stamp::read_entry(&item.path(), &meta)?, replace) else {
                continue;
            };
            items.push(Version {
                side,
                origin: Origin::Local(
                    loc.clone(),
                    Some(Source {
                        rel: path,
                        roots: roots.clone(),
                    }),
                ),
                saved,
            });
        }
    }
    sort(&mut items);
    Ok(items)
}

fn sort(items: &mut [Version]) {
    items.sort_unstable_by(|a, b| {
        b.saved
            .time
            .cmp(&a.saved.time)
            .then_with(|| a.name().cmp(b.name()))
    });
}

pub(super) fn entry(path: &Path, file: Stamp, replace: bool) -> Option<Saved> {
    let (rel, time, style) = if replace {
        (
            path.to_owned(),
            DateTime::<Local>::from(file.modified),
            Style::Replace,
        )
    } else if let Some(time) = path
        .components()
        .next()?
        .as_os_str()
        .to_str()
        .and_then(timestamp)
        .filter(|_| path.components().nth(1).is_some())
    {
        (path.components().skip(1).collect(), time, Style::Folder)
    } else {
        let (original, time) = stamped_name(path.file_name()?.to_str()?)?;
        (path.with_file_name(original), time, Style::File)
    };
    if rel.ancestors().any(filter::internal)
        || !rel.components().all(|c| matches!(c, Component::Normal(_)))
    {
        return None;
    }
    Some(Saved {
        metadata: Default::default(),
        linked_parent: None,
        rel,
        file,
        time,
        style,
        scoped: false,
        pid: 0,
    })
}

// Native archives can travel with a volume even when the local receipts
// are missing. Never add discovered paths to the writable retention index.
pub(super) fn native(path: &Path, file: Stamp) -> Option<Saved> {
    let tag = |text: &str| {
        let (when, pid) = text.rsplit_once('-')?;
        let date = NaiveDateTime::parse_from_str(when, "%Y%m%d-%H%M%S-%f").ok()?;
        Some((
            date.and_utc().with_timezone(&Local),
            pid.parse::<u32>().ok()?,
        ))
    };
    let first = path.components().next()?.as_os_str().to_str()?;
    let tail: PathBuf = path.components().skip(1).collect();
    let (rel, style, time, pid) = match first {
        name if name == "latest" || name == format!("latest-{}", tail.components().count()) => (
            tail,
            Style::Replace,
            DateTime::<Local>::from(file.modified),
            0,
        ),
        "files" => {
            let name = tail.file_name()?.to_str()?;
            // The repeated extension may itself contain spaces. A leading
            // dot alone does not count as an extension in Saved::archived.
            let stem = Path::new(name).file_stem()?.to_str()?;
            let (original, suffix) = stem.rsplit_once(' ')?;
            let (at, pid) = tag(suffix)?;
            (tail.with_file_name(original), Style::File, at, pid)
        }
        _ => {
            let (at, pid) = tag(first)?;
            (tail, Style::Folder, at, pid)
        }
    };
    if rel.ancestors().any(filter::internal) {
        return None;
    }
    let saved = Saved {
        metadata: Default::default(),
        linked_parent: None,
        rel,
        file,
        time,
        style,
        scoped: style == Style::Replace && first != "latest",
        pid,
    };
    (saved.archived().ok()? == path).then_some(saved)
}

pub(super) fn discover(
    loc: &Arc<Location>,
    side: usize,
    links: LinkMode,
    known: &std::collections::HashSet<PathBuf>,
    p: &Progress,
    versions: &mut Vec<Version>,
) -> Result<()> {
    let probe = loc.prefix.join("entry");
    if !check_parents(&loc.base, &probe, false)? {
        return Ok(());
    }
    let roots = Arc::new([Handle::from_path(&loc.root)?, Handle::from_path(&loc.base)?]);
    let mut pending = vec![loc.prefix.clone()];
    while let Some(dir) = pending.pop() {
        p.check()?;
        if !check_parents(&loc.base, &dir.join("entry"), false)? {
            continue;
        }
        for entry in fs::read_dir(loc.base.join(&dir))? {
            p.check()?;
            let entry = entry?;
            let path = dir.join(entry.file_name());
            if filter::internal(&path) || known.contains(&path) {
                continue;
            }
            let meta = fs::symlink_metadata(entry.path())?;
            if special(&meta) && !(meta.is_symlink() && links == LinkMode::Direct) {
                continue;
            }
            if meta.is_dir() {
                pending.push(path);
                continue;
            }
            let file = Stamp::read_entry(&entry.path(), &meta)?;
            if let Some(saved) = native(path.strip_prefix(&loc.prefix)?, file) {
                let source = Source {
                    rel: path,
                    roots: roots.clone(),
                };
                versions.push(Version {
                    side,
                    origin: Origin::Local(loc.clone(), Some(source)),
                    saved,
                });
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn strict_name_round_trip() {
        for original in ["report.txt", "资料.tar.gz", ".env", "no extension"] {
            let ext = original.rfind('.').map_or("", |i| &original[i..]);
            assert_eq!(
                stamped_name(&format!("{original} 2024-02-29 142559{ext}"))
                    .unwrap()
                    .0,
                original
            );
        }
        for bad in [
            "a.md 2024-02-29 142559.txt",
            "a 2024-02-30 105959",
            "a 2024-02-29 250000",
            " 2024-02-29 142559",
            ".. 2024-02-29 142559.",
            "short",
        ] {
            assert!(stamped_name(bad).is_none());
        }
    }

    #[test]
    fn resolve_local_handles_dst_spring_forward_gap() {
        #[derive(Clone, Copy)]
        struct SpringForwardGap {
            gap_start_hour: u32,
        }
        impl TimeZone for SpringForwardGap {
            type Offset = chrono::FixedOffset;
            fn from_offset(_offset: &Self::Offset) -> Self {
                Self { gap_start_hour: 2 }
            }
            fn offset_from_local_date(
                &self,
                _local: &chrono::NaiveDate,
            ) -> chrono::MappedLocalTime<Self::Offset> {
                chrono::MappedLocalTime::Single(chrono::FixedOffset::west_opt(4 * 3600).unwrap())
            }
            fn offset_from_local_datetime(
                &self,
                local: &NaiveDateTime,
            ) -> chrono::MappedLocalTime<Self::Offset> {
                if local.hour() == self.gap_start_hour {
                    chrono::MappedLocalTime::None
                } else if local.hour() < self.gap_start_hour {
                    chrono::MappedLocalTime::Single(
                        chrono::FixedOffset::west_opt(5 * 3600).unwrap(),
                    )
                } else {
                    chrono::MappedLocalTime::Single(
                        chrono::FixedOffset::west_opt(4 * 3600).unwrap(),
                    )
                }
            }
            fn offset_from_utc_date(&self, _utc: &chrono::NaiveDate) -> Self::Offset {
                chrono::FixedOffset::west_opt(4 * 3600).unwrap()
            }
            fn offset_from_utc_datetime(&self, _utc: &NaiveDateTime) -> Self::Offset {
                chrono::FixedOffset::west_opt(4 * 3600).unwrap()
            }
        }
        let tz2 = SpringForwardGap { gap_start_hour: 2 };
        let in_gap = NaiveDateTime::parse_from_str("2026-03-08 023045", TIME).unwrap();
        let resolved = resolve_local(&tz2, in_gap).unwrap();
        assert_eq!(resolved.format(TIME).to_string(), "2026-03-08 030000");

        let tz0 = SpringForwardGap { gap_start_hour: 0 };
        let midnight = NaiveDateTime::parse_from_str("2026-10-18 000000", TIME).unwrap();
        let resolved_midnight = resolve_local(&tz0, midnight).unwrap();
        assert_eq!(
            resolved_midnight.format(TIME).to_string(),
            "2026-10-18 010000"
        );
        let rule = Protection {
            days: 1,
            ..Default::default()
        };
        let noon = tz0
            .with_ymd_and_hms(2026, 10, 18, 12, 0, 0)
            .single()
            .unwrap();
        let limits = Limits::new(&rule, noon);
        assert_eq!(limits.cutoff, Some(resolved_midnight.timestamp() - 86_400));
    }
}
