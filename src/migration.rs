//! Migration adapter for FreeFileSync XML tasks. No commands, credentials,
//! or external entities are evaluated by the importer.
pub mod export;
use crate::model::*;
use anyhow::{Context, Result, bail, ensure};
use roxmltree::Node;
use std::path::Path;

pub fn is_ffs(path: &Path) -> bool {
    path.extension().and_then(|s| s.to_str()).is_some_and(|e| {
        e.eq_ignore_ascii_case("ffs_gui")
            || e.eq_ignore_ascii_case("ffs_batch")
            || e.eq_ignore_ascii_case("ffs_real")
    })
}

fn child<'a>(node: Node<'a, 'a>, name: &str) -> Option<Node<'a, 'a>> {
    node.children().find(|x| x.has_tag_name(name))
}
fn value<'a>(node: Node<'a, 'a>, name: &str) -> &'a str {
    child(node, name)
        .and_then(|n| n.text())
        .unwrap_or("")
        .trim()
}

fn masks(node: Node<'_, '_>) -> Result<Masks> {
    let list = |tag| {
        child(node, tag)
            .map(|n| {
                n.children()
                    .filter(|v| v.has_tag_name("Item"))
                    .filter_map(|v| v.text())
                    .map(str::trim)
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_default()
    };
    let size = |tag: &str| -> Result<Option<u64>> {
        let Some(n) = child(node, tag) else {
            return Ok(None);
        };
        let factor = match n.attribute("Unit").unwrap_or("None") {
            "Byte" => 1,
            "KB" => 1024,
            "MB" => 1024 * 1024,
            "None" => return Ok(None),
            unit => bail!("无法转换大小单位 {unit}"),
        };
        Ok(Some(
            value(node, tag).parse::<u64>()?.saturating_mul(factor),
        ))
    };
    let time = match child(node, "TimeSpan")
        .and_then(|n| n.attribute("Type"))
        .unwrap_or("None")
    {
        "None" => None,
        "Today" => Some(Period::Today),
        "Month" => Some(Period::Month),
        "Year" => Some(Period::Year),
        "x-days" => Some(Period::Days(value(node, "TimeSpan").parse()?)),
        t => bail!("无法转换日期过滤方式 {t}"),
    };
    let mut include = list("Include");
    if child(node, "Include").is_none() {
        include = "*".into()
    }
    ensure!(!include.is_empty(), "包含规则为空，无法确定应同步哪些项目");
    let min = size("SizeMin")?;
    let max = size("SizeMax")?;
    if let (Some(lo), Some(hi)) = (min, max) {
        ensure!(lo <= hi, "过滤条件中的大小下限超过上限");
    }
    Ok(Masks {
        include,
        exclude: list("Exclude"),
        min,
        max,
        time,
    })
}

fn direction(s: &str) -> Result<Direction> {
    match s.trim() {
        "left" => Ok(Direction::Left),
        "right" => Ok(Direction::Right),
        "none" => Ok(Direction::Skip),
        _ => bail!("无法识别同步方向 {s}"),
    }
}

fn threads(node: Node<'_, '_>, warnings: &mut Vec<String>) -> Result<u8> {
    let value = node
        .attribute("Threads")
        .unwrap_or("0")
        .parse::<u32>()
        .context("并发数无效")?;
    if value > 32 {
        warnings.push(format!("设备并发数 {value} 已限制为 32。"));
    }
    Ok(value.min(32) as u8)
}

fn protection(node: Node<'_, '_>, warnings: &mut Vec<String>) -> Result<Option<Protection>> {
    let mut rule = Protection::default();
    match value(node, "DeletionPolicy") {
        "" => return Ok(None),
        "Permanent" => {
            warnings.push("原任务使用永久删除。请在同步前核对覆盖和删除项目。".into());
            rule.deletion = Deletion::Permanent;
        }
        "RecycleBin" => rule.deletion = Deletion::Recycle,
        "Versioning" => {
            rule.deletion = Deletion::Versions;
            let n = child(node, "VersioningFolder").context("缺少版本目录")?;
            rule.folder = value(node, "VersioningFolder").into();
            rule.workers = threads(n, warnings)?;
            if crate::engine::remote::is_remote(&rule.folder) {
                let clean = crate::engine::remote::redact(&rule.folder);
                if clean != rule.folder {
                    warnings.push("已移除版本目录地址中的密码，请在连接时重新输入。".into());
                }
                rule.folder =
                    crate::engine::remote::Address::parse(&clean.replace('\\', "/"))?.phrase();
            } else {
                ensure!(
                    !rule.folder.is_empty()
                        && !rule.folder.contains('|')
                        && !rule.folder.contains("://"),
                    "无法识别版本目录"
                );
            }
            rule.style = match n.attribute("Style").unwrap_or("Replace") {
                "Replace" => Style::Replace,
                "TimeStamp-File" => Style::File,
                "TimeStamp-Folder" => Style::Folder,
                other => bail!("未知版本命名方式 {other}"),
            };
            if rule.style != Style::Replace {
                let number = |key| n.attribute(key).unwrap_or("0").parse::<u32>();
                rule.days = number("MaxAge")?;
                rule.min_count = number("MinCount")?;
                rule.max_count = number("MaxCount")?;
            }
            warnings.push("新版本保存在原存档目录内独立的 .shadowfilesync 子目录，保留规则只清理本机创建的版本。".into());
        }
        other => bail!("未知的删除策略 {other}"),
    }
    rule.validate()?;
    Ok(Some(rule))
}

fn sync(
    node: Node<'_, '_>,
    rules: &mut ChangeRules,
    compare: Compare,
    version: u32,
) -> Result<(Mode, Option<[Direction; 5]>)> {
    use Direction::*;
    if let Some(changes) = child(node, "Changes") {
        let read = |name| -> Result<_> {
            let side = child(changes, name).context("缺少变更规则")?;
            let d = |attr| direction(side.attribute(attr).unwrap_or(""));
            Ok([d("Create")?, d("Update")?, d("Delete")?])
        };
        let sides = [read("Left")?, read("Right")?];
        let mode = match (sides[0], sides[1]) {
            ([Right, Right, Right], [Left, Left, Left]) => Mode::TwoWay,
            ([Right, Right, Skip], [Skip, Skip, Skip]) => Mode::Update,
            _ => {
                *rules = ChangeRules(sides);
                Mode::Changes
            }
        };
        return Ok((mode, None));
    }
    let historical_content = version < 20 && compare != Compare::Time;
    let detect_moves = version < 23 && value(node, "DetectMovedFiles") == "true";
    let mut mirror = || {
        if detect_moves {
            *rules = ChangeRules([[Right; 3]; 2]);
            (Mode::Changes, None)
        } else {
            (Mode::Mirror, None)
        }
    };
    let (n, legacy) = if let Some(n) = child(node, "Differences") {
        (n, false)
    } else {
        match value(node, "Variant") {
            "TwoWay" => return Ok((Mode::TwoWay, None)),
            "Mirror" => return Ok(mirror()),
            "Update" => {
                // Pre-v21 updates were stateless. They never propagated
                // a deletion and did not depend on an existing database.
                let dirs = if historical_content {
                    [Right, Skip, Right, Right, Right]
                } else {
                    [Right, Skip, Right, Skip, Review]
                };
                return Ok((Mode::Custom, Some(dirs)));
            }
            "Custom" => (
                child(node, "CustomDirections").context("缺少自定义方向")?,
                true,
            ),
            _ => bail!("未找到可识别的同步模式"),
        }
    };
    let d = |name| {
        direction(if legacy {
            value(n, name)
        } else {
            n.attribute(name).unwrap_or("")
        })
    };
    let (left, right) = (d("LeftOnly")?, d("RightOnly")?);
    let (new_l, new_r) = if legacy
        && (child(n, "LeftNewer").is_none()
            || (historical_content && child(n, "Different").is_some()))
    {
        let different = d("Different")?;
        (different, different)
    } else {
        (d("LeftNewer")?, d("RightNewer")?)
    };
    let different = if new_l == new_r { new_l } else { Review };
    Ok(match [left, right, new_l, new_r, different] {
        [Right, Right, Right, Right, Right] => mirror(),
        [Left, Left, Left, Left, Left] => (Mode::Reverse, None),
        custom => (Mode::Custom, Some(custom)),
    })
}
fn comparison(
    n: Node<'_, '_>,
    warnings: &mut Vec<String>,
) -> Result<(Compare, u32, Vec<u32>, LinkMode)> {
    let compare = match value(n, "Variant") {
        "TimeAndSize" => Compare::Time,
        "Size" => Compare::Size,
        "Content" => Compare::Content,
        _ => bail!("无法识别比较方式"),
    };
    let links = match value(n, "Symlinks") {
        "Direct" => {
            warnings.push("将保留符号链接本身。链接可能指向同步目录之外，请核对链接目标。".into());
            LinkMode::Direct
        }
        "Exclude" | "" => LinkMode::Exclude,
        "Follow" => {
            warnings.push("将跟随符号链接，更新会写入实际文件。访问同步目录以外的目标需在比较设置中另行开启。".into());
            LinkMode::Follow
        }
        tag => bail!("未知的符号链接策略 {tag}"),
    };
    let mut shifts = Vec::new();
    for item in value(n, "IgnoreTimeShift")
        .split([',', ';', ' '])
        .filter(|s| !s.is_empty())
    {
        let raw = item.trim_start_matches(['-', '+']);
        let (h, m) = raw.split_once(':').unwrap_or((raw, "0"));
        let m = m.parse::<u32>()?;
        ensure!(m < 60, "无效时差 {item}");
        let minutes = h
            .parse::<u32>()?
            .checked_mul(60)
            .and_then(|h| h.checked_add(m))
            .context("无效时差")?;
        if minutes > 0 && !shifts.contains(&minutes) {
            shifts.push(minutes);
        }
    }
    let mut shifts = shifts.into_iter();
    Ok((
        compare,
        shifts.next().unwrap_or_default(),
        shifts.collect(),
        links,
    ))
}

pub fn read(path: &Path) -> Result<Job> {
    let xml = crate::safety::read_to_string_limited(path, crate::safety::MAX_CONFIG_BYTES)?;
    if path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("ffs_real"))
    {
        return monitor(&xml, path);
    }
    parse(
        &xml,
        path.file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .as_ref(),
    )
}
// Recognize only direct configuration references. Never pass any part
// of the command line to a shell or interpret arbitrary options.
fn references(mut line: &str) -> Result<Vec<&str>> {
    let mut args = Vec::new();
    while !line.is_empty() {
        let (word, rest) = if let Some(quoted) = line.strip_prefix('"') {
            quoted.split_once('"').context("文件名缺少右引号")?
        } else {
            let end = line.find(char::is_whitespace).unwrap_or(line.len());
            line.split_at(end)
        };
        ensure!(
            !word.is_empty()
                && !word.contains(['"', '%', '|', '\r', '\n'])
                && !word.contains("://")
                && (rest.is_empty() || rest.starts_with(char::is_whitespace)),
            "监视任务需直接引用本地 FreeFileSync 配置文件"
        );
        args.push(word);
        line = rest.trim_start();
    }
    ensure!(!args.is_empty(), "缺少监视命令");
    let name = args
        .remove(0)
        .rsplit(['/', '\\'])
        .next()
        .unwrap()
        .to_ascii_lowercase();
    ensure!(
        matches!(name.as_str(), "freefilesync" | "freefilesync.exe")
            && !args.is_empty()
            && args.iter().all(|file| !file.starts_with('-')
                && Path::new(file).extension().is_some_and(|ext| {
                    ext.eq_ignore_ascii_case("ffs_batch") || ext.eq_ignore_ascii_case("xml")
                })),
        "请导入由 RealTimeSync 直接调用本地 .ffs_batch 的任务，可另带一份全局配置"
    );
    Ok(args)
}

fn monitor_options(cfg: roxmltree::Node<'_, '_>, base: &Path) -> Result<MonitorOptions> {
    let mut directories = vec![];
    for item in child(cfg, "Directories")
        .context("缺少监视目录")?
        .children()
        .filter(|n| n.has_tag_name("Item"))
    {
        let text = item.text().unwrap_or_default().trim();
        ensure!(
            !text.is_empty() && !text.contains("://") && !text.contains('|'),
            "无法识别监视目录 {text}"
        );
        let dir = if text.starts_with(['%', '~', '[']) {
            text.to_owned()
        } else {
            crate::paths::absolute_phrase(&base.join(text))?
        };
        if !directories.contains(&dir) {
            directories.push(dir);
        }
    }
    ensure!(!directories.is_empty(), "未指定监视目录");
    Ok(MonitorOptions {
        delay: value(cfg, "Delay").parse().context("无效的等待时间")?,
        directories,
    })
}

// This reader is only used by the explicit command runner. Ordinary
// import, Finder and Explorer file associations never run a command line.
pub fn realtime_command(path: &Path) -> Result<(MonitorOptions, String)> {
    let xml = crate::safety::read_to_string_limited(path, crate::safety::MAX_CONFIG_BYTES)?;
    let doc = roxmltree::Document::parse(&xml)?;
    let cfg = doc.root_element();
    ensure!(
        cfg.has_tag_name("FreeFileSync") && cfg.attribute("XmlType") == Some("REAL"),
        "该文件不是 RealTimeSync 任务"
    );
    let command = value(cfg, "Commandline");
    ensure!(!command.trim().is_empty(), "缺少监视命令");
    Ok((
        monitor_options(cfg, path.parent().unwrap_or(Path::new(".")))?,
        command.to_owned(),
    ))
}

fn monitor(xml: &str, path: &Path) -> Result<Job> {
    let doc = roxmltree::Document::parse(xml)?;
    let cfg = doc.root_element();
    ensure!(
        cfg.has_tag_name("FreeFileSync") && cfg.attribute("XmlType") == Some("REAL"),
        "该文件不是 RealTimeSync 任务"
    );
    let base = path.parent().unwrap_or(Path::new("."));
    let mut batches = Vec::new();
    let mut defaults = None;
    let mut seen = std::collections::HashSet::new();
    for file in references(value(cfg, "Commandline"))? {
        let path = base.join(file);
        ensure!(
            seen.insert(path.clone()),
            "监视配置重复引用 {}",
            path.display()
        );
        if path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("xml"))
        {
            ensure!(defaults.is_none(), "监视任务只能引用一份全局配置");
            defaults = Some(recent(&path)?.defaults);
        } else {
            batches
                .push(read(&path).with_context(|| format!("无法读取关联任务 {}", path.display()))?);
        }
    }
    let count = batches.len();
    ensure!(count > 0, "监视任务未引用批处理配置");
    let mut job = if count == 1 {
        batches.pop().unwrap()
    } else {
        Job::merge(&batches)?
    };
    if let Some(defaults) = defaults {
        defaults.apply(&mut job);
    }
    job.name = path
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    job.monitor = monitor_options(cfg, base)?;
    if let Some(m) = &mut job.migration {
        m.warnings.push(format!(
            "已读取 {count} 个批处理任务及 {} 个监视目录。导入后可在「实时监视」启动，等待时间为 {} 秒。",
            job.monitor.directories.len(),
            job.monitor.delay
        ));
    }
    Ok(job)
}

fn parse(xml: &str, name: &str) -> Result<Job> {
    let doc = roxmltree::Document::parse(xml)?;
    let root = doc.root_element();
    ensure!(
        root.has_tag_name("FreeFileSync")
            && matches!(root.attribute("XmlType"), Some("BATCH" | "GUI")),
        "请选择 FreeFileSync 的 GUI 或批处理任务"
    );
    let cfg = child(root, "MainConfig").unwrap_or(root);
    let version = root
        .attribute("XmlFormat")
        .unwrap_or("0")
        .parse::<u32>()
        .context("任务格式版本无效")?;
    let mut warnings = vec![];
    if version > 23 {
        warnings.push(format!(
            "任务使用较新的 FreeFileSync XML 格式版本 {version}（当前按版本 23 解析），请执行前核对全部比较与同步规则。"
        ));
    }
    let mut job = Job {
        name: name.into(),
        tolerance: 2,
        exact_content: true,
        read_ffs_history: true,
        ..Default::default()
    };
    if let Some(errors) = child(cfg, "Errors") {
        job.retry_count = errors
            .attribute("Retry")
            .unwrap_or("0")
            .parse()
            .context("重试次数无效")?;
        job.retry_delay = errors
            .attribute("Delay")
            .unwrap_or("5")
            .parse()
            .context("重试间隔无效")?;
        if job.retry_count != 0 {
            warnings.push(format!(
                "读取、创建目录或暂存遇到临时错误时，每隔 {} 秒重试，最多 {} 次。",
                job.retry_delay, job.retry_count
            ));
        }
        job.continue_on_error = match errors.attribute("Ignore") {
            Some("true" | "1") => true,
            Some("false" | "0") | None => false,
            Some(text) => bail!("未知的错误处理方式 {text}"),
        };
        if job.continue_on_error {
            // BatchStatusHandler::reportWarning does not stop on unresolved
            // conflicts when Ignore is enabled. Keep the two policies editable.
            job.skip_conflicts = true;
            warnings.push("原任务设为忽略错误。自动同步会跳过冲突并执行其他操作。目录创建、读取或暂存失败后继续独立复制，保留未完成项的历史并报告失败。提交错误会停止任务。".into());
        }
    }
    // BatchStatusHandler suppresses warning dialogs when Ignore is set.
    job.stop_on_difference = !job.continue_on_error;
    job.filters.groups.fill(false);
    (
        job.compare,
        job.shift_minutes,
        job.additional_shifts,
        job.links,
    ) = comparison(
        child(cfg, "Compare").context("缺少比较配置")?,
        &mut warnings,
    )?;
    let global = child(cfg, "Synchronize").context("缺少同步配置")?;
    job.protection = match protection(global, &mut warnings)? {
        Some(rule) => rule,
        None => {
            warnings.push(
                "原任务未指定 DeletionPolicy，默认移到系统回收站。不支持回收站的目标将永久删除旧文件。"
                    .into(),
            );
            Protection::default()
        }
    };
    let (mode, custom) = sync(global, &mut job.changes, job.compare, version)?;
    job.mode = mode;
    if let Some(custom) = custom {
        job.custom = custom
    }
    job.pairs.clear();
    for n in child(cfg, "FolderPairs")
        .context("缺少文件夹对")?
        .children()
        .filter(|n| n.has_tag_name("Pair"))
    {
        let mut local = Overrides::default();
        for (i, tag) in ["Left", "Right"].into_iter().enumerate() {
            if let Some(side) = child(n, tag) {
                local.io.device_workers[i] = threads(side, &mut warnings)?;
            }
        }
        if let Some(c) = child(n, "Compare") {
            let (kind, shift, extra, links) = comparison(c, &mut warnings)?;
            local.links = Some(links);
            local.additional_shifts = extra;
            local.compare = Some(kind);
            local.shift_minutes = Some(shift);
        }
        if let Some(c) = child(n, "Synchronize") {
            local.protection = protection(c, &mut warnings)?;
            let mut rules = ChangeRules::default();
            let (kind, custom) =
                sync(c, &mut rules, local.compare.unwrap_or(job.compare), version)?;
            local.changes = (kind == Mode::Changes).then_some(rules);
            local.mode = Some(kind);
            local.custom = custom;
        } else if version < 20
            && let Some(kind) = local.compare
            && (kind == Compare::Time) != (job.compare == Compare::Time)
        {
            let mut rules = ChangeRules::default();
            let (sync_mode, custom) = sync(global, &mut rules, kind, version)?;
            local.changes = (sync_mode == Mode::Changes).then_some(rules);
            local.mode = Some(sync_mode);
            local.custom = custom;
        }
        local.masks = child(n, "Filter").map(masks).transpose()?;
        let mut path = |side| -> Result<String> {
            let text = value(n, side);
            if crate::engine::remote::is_remote(text) {
                let address = crate::engine::remote::Address::parse(
                    &crate::engine::remote::redact(text).replace('\\', "/"),
                )?;
                warnings.push("远程凭据不会导入，请单独设置连接。".into());
                return Ok(address.phrase());
            }
            ensure!(
                !text.contains("://") && !text.contains('|'),
                "第 {} 组含远程路径或附加参数，请先替换为挂载后的本地路径",
                job.pairs.len() + 1
            );
            Ok(text.to_owned())
        };
        let left = path("Left")?;
        let right = path("Right")?;
        let paths = [&left, &right];
        if paths.iter().any(|s| crate::engine::remote::is_remote(s)) {
            let effective = local.links.unwrap_or(job.links);
            let direct = effective == LinkMode::Direct
                && crate::engine::remote::direct_links([&left, &right]);
            if effective != LinkMode::Exclude && !direct {
                local.links = Some(LinkMode::Exclude);
                warnings.push("已对远程组排除链接。".into());
            }
        }
        job.pairs.push(Pair { left, right, local })
    }
    ensure!(!job.pairs.is_empty(), "任务中没有文件夹对");
    if job
        .pairs
        .iter()
        .any(|p| !p.left.is_empty() || !p.right.is_empty())
    {
        job.pairs
            .retain(|p| !p.left.is_empty() || !p.right.is_empty());
    }
    if job.browse_only() {
        warnings.push("单侧浏览只能查看和手动整理文件。同步前请补全另一侧路径。".into());
    }
    if job
        .pairs
        .iter()
        .any(|p| crate::paths::dynamic(&p.left) || crate::paths::dynamic(&p.right))
    {
        warnings.push("路径含变量或卷标，比较后请核对展开的实际目录。".into());
    }
    if !job.browse_only() && job.tracks_history() {
        warnings.push(
            "默认首次比较只读导入两侧配对的 .ffs_db 历史。可另行启用两侧读写。找不到共同记录时，请核对两侧独有的项目。".into(),
        );
    }
    job.log.format = LogFormat::Html;
    job.log.keep_days = 30;
    let folder = value(cfg, "LogFolder");
    if crate::engine::remote::is_remote(folder) || folder.contains("://") || folder.contains('|') {
        warnings.push("未导入远程日志位置，可在同步设置选择本地日志目录。".into());
    } else if !folder.is_empty() {
        job.log.folder = folder.into();
        warnings.push("已读取日志位置。核对后可在同步设置开启保存，或使用 --task-log。".into());
    }
    if let Some(batch) = child(root, "Batch") {
        let dialog = child(batch, "ProgressDialog");
        if let Some(v) = flag(dialog, "Minimized")? {
            job.batch.minimized = v;
        }
        if let Some(v) = flag(dialog, "AutoClose")? {
            job.batch.auto_close = v;
        }
        job.batch.error_dialog = match value(batch, "ErrorDialog") {
            "Show" => crate::model::BatchErrorDialog::Show,
            _ => crate::model::BatchErrorDialog::Cancel,
        };
        job.batch.post_action = match value(batch, "PostSyncAction") {
            "Sleep" => crate::model::PostSyncPower::Sleep,
            "Shutdown" => crate::model::PostSyncPower::Shutdown,
            _ => crate::model::PostSyncPower::None,
        };
    }
    if root.attribute("XmlType") == Some("BATCH")
        || ["PostSyncCommand", "EmailNotification"]
            .iter()
            .any(|k| !value(cfg, k).is_empty())
    {
        warnings.push("仅迁移文件同步设置，不运行原批处理命令、关机或通知。".into())
    }
    if job.pairs.iter().any(|p| p.local != Overrides::default()) {
        warnings.push("已保留文件夹对的独立设置，可在「本组设置」中检查。".into())
    }
    warnings.sort();
    warnings.dedup();
    job.migration = Some(Migration {
        warnings,
        notes: value(root, "Notes").to_owned(),
        action_view: value(child(root, "Gui").unwrap_or(root), "GridViewType") == "Action",
        masks: child(cfg, "Filter").map(masks).transpose()?,
    });
    Ok(job)
}

#[derive(Clone, Debug, Default)]
pub struct GlobalDefaults {
    log_folder: String,
    log_days: Option<u32>,
    log_format: Option<LogFormat>,
    tolerance: Option<u32>,
    verify: Option<bool>,
    lock_directories: Option<bool>,
    permissions: Option<bool>,
    copy_locked: Option<bool>,
    background: Option<bool>,
    skip_conflicts: bool,
    allow_difference: bool,
    view: ViewPrefs,
    column_layouts: std::collections::BTreeMap<u16, [FileColumns; 2]>,
    tree_layouts: std::collections::BTreeMap<u16, crate::model::TreePrefs>,
}
impl GlobalDefaults {
    pub fn apply(&self, job: &mut Job) {
        if job.log.folder.is_empty() {
            job.log.folder.clone_from(&self.log_folder);
        }
        if let Some(format) = self.log_format {
            job.log.format = format;
        }
        if let Some(days) = self.log_days {
            job.log.keep_days = days;
        }
        if let Some(n) = self.tolerance {
            job.tolerance = n;
        }
        if self.allow_difference && job.stop_on_difference {
            job.stop_on_difference = false;
            let msg = "原全局设置关闭了文件夹差异过大的提示。自动同步不会因此停止。";
            if let Some(migration) = &mut job.migration {
                migration.warnings.push(msg.into());
            } else {
                eprintln!("警告（{}）：{msg}", job.name);
            }
        }
        if self.skip_conflicts && !job.skip_conflicts {
            job.skip_conflicts = true;
            let msg = "原全局设置关闭了未解决冲突提示。自动同步会跳过冲突并执行其余操作。";
            if let Some(migration) = &mut job.migration {
                migration.warnings.push(msg.into());
            } else {
                eprintln!("警告（{}）：{msg}", job.name);
            }
        }
        if let Some(flag) = self.verify {
            job.verify = flag;
        }
        if let Some(value) = self.copy_locked {
            if value && !cfg!(windows) {
                if let Some(m) = &mut job.migration {
                    m.warnings.push(
                        "原全局设置启用了锁定文件复制（VSS），该功能仅适用于 Windows，已忽略。"
                            .into(),
                    );
                }
            } else {
                job.copy_locked = value;
            }
        }
        if let Some(value) = self.background {
            job.background_priority = value;
        }
        if let Some(flag) = self.lock_directories {
            if !flag && job.lock_directories {
                let msg = "原全局设置关闭了同步期间目录写锁（LockDirectoriesDuringSync）。";
                if let Some(migration) = &mut job.migration {
                    migration.warnings.push(msg.into());
                } else {
                    eprintln!("警告（{}）：{msg}", job.name);
                }
            }
            job.lock_directories = flag;
        }
        if let Some(flag) = self.permissions {
            job.metadata.permissions = flag;
        }
        job.view = self.view;
        job.column_layouts.clone_from(&self.column_layouts);
        job.tree_layouts.clone_from(&self.tree_layouts);
        if let Some(m) = &mut job.migration {
            m.warnings.push(format!(
                "沿用 GlobalSettings.xml 的设置。时间容差 {} 秒，写入后校验{}，目录写锁{}，复制权限{}，后台优先级{}。执行前请核对全部操作。",
                job.tolerance,
                if job.verify { "开启" } else { "关闭" },
                if job.lock_directories { "开启" } else { "关闭" },
                if job.metadata.permissions { "开启" } else { "关闭" },
                if job.background_priority { "开启" } else { "关闭" }
            ));
        }
    }

    fn parse(root: Node<'_, '_>) -> Result<Self> {
        let main = child(root, "MainDialog");
        let mut view = ViewPrefs {
            case_sensitive: flag(main.and_then(|m| child(m, "SearchPanel")), "CaseSensitive")?
                .unwrap_or_default(),
            ..Default::default()
        };
        let overview = main.and_then(|m| child(m, "OverviewPanel"));
        view.tree.sort = match overview
            .and_then(|n| n.attribute("SortByColumn"))
            .map(str::trim)
        {
            Some("Tree") => TreeSort::Name,
            Some("Count") => TreeSort::Items,
            _ => TreeSort::Size,
        };
        view.tree.ascending =
            flag(overview, "SortAscending")?.unwrap_or(view.tree.sort == TreeSort::Name);
        view.tree.hide_percent = flag(overview, "ShowPercentage")? == Some(false);
        let files = main.and_then(|m| child(m, "FilePanel"));
        view.hide_icons = flag(files, "ShowIcons")? == Some(false);
        let read_columns = |layout: Option<Node<'_, '_>>, scale: u16| -> Result<[FileColumns; 2]> {
            let mut sides = [FileColumns::default(); 2];
            for (side, name) in ["Left", "Right"].into_iter().enumerate() {
                let columns = &mut sides[side];
                let legacy = files.and_then(|f| child(f, &format!("Columns{name}")));
                let attr = format!("PathFormat{name}");
                columns.path = match files
                    .and_then(|f| f.attribute(attr.as_str()))
                    .or_else(|| legacy.and_then(|l| l.attribute("PathFormat")))
                {
                    Some("Full") => PathFormat::Full,
                    Some("Item") => PathFormat::Item,
                    _ => PathFormat::Relative,
                };
                let panel = format!("FilePanel{name}");
                let list = layout
                    .and_then(|l| {
                        child(l, &panel)
                            .or_else(|| child(l, "MainDialog").and_then(|m| child(m, &panel)))
                    })
                    .or(legacy);
                let Some(list) = list else { continue };
                let mut order = Vec::with_capacity(4);
                for col in list.children().filter(|n| n.is_element()) {
                    let field = match col.attribute("Type") {
                        Some("Path") => FileField::Name,
                        Some("Size") => FileField::Size,
                        Some("Date") => FileField::Date,
                        Some("Ext") => FileField::Extension,
                        _ => continue,
                    };
                    if !order.contains(&field) {
                        order.push(field);
                    }
                    let (visible, width) = match field {
                        FileField::Name => continue,
                        FileField::Size => (&mut columns.size, &mut columns.size_width),
                        FileField::Date => (&mut columns.date, &mut columns.date_width),
                        FileField::Extension => {
                            (&mut columns.extension, &mut columns.extension_width)
                        }
                    };
                    if let Some(on) = flag(Some(col), "Visible")? {
                        *visible = on;
                    }
                    if let Some(w) = col.attribute("Width").and_then(|s| s.parse::<u16>().ok()) {
                        *width =
                            (u32::from(w) * 100 / u32::from(scale)).min(u32::from(u16::MAX)) as u16;
                    }
                }
                // Early versions and partial settings can omit the path column.
                if order.contains(&FileField::Name) {
                    for field in FileField::DEFAULT_ORDER {
                        if !order.contains(&field) {
                            order.push(field);
                        }
                    }
                    columns.order.copy_from_slice(&order);
                }
                *columns = columns.fit(f32::MAX);
            }
            Ok(sides)
        };
        let mut column_layouts = std::collections::BTreeMap::new();
        let mut tree_layouts = std::collections::BTreeMap::new();
        let tree_layout = |layout: Option<Node<'_, '_>>, scale: u16| {
            let mut prefs = view.tree;
            let main_layout = layout.and_then(|l| child(l, "MainDialog")).or(layout);
            let columns = main_layout
                .and_then(|l| child(l, "OverviewPanel"))
                .or_else(|| overview.and_then(|o| child(o, "Columns")));
            if let Some(columns) = columns {
                let mut widths = [62, 95, 86];
                for col in columns.children().filter(Node::is_element) {
                    let (idx, min, max) = match col.attribute("Type") {
                        Some("Count") => (0, 52, 86),
                        Some("Bytes") => (1, 80, 116),
                        _ => continue,
                    };
                    if let Some(w) = col
                        .attribute("Width")
                        .and_then(|s| s.parse::<u16>().ok())
                        .filter(|w| *w > 0)
                    {
                        widths[idx] =
                            (u32::from(w) * 100 / u32::from(scale)).clamp(min, max) as u16;
                    }
                }
                prefs.widths = Some(widths);
            }
            let panels = layout
                .and_then(|l| child(l, "Panels"))
                .or_else(|| main_layout.and_then(|m| child(m, "PanelLayout")))
                .or_else(|| main.and_then(|m| child(m, "Perspective")));
            if let Some(pane) = panels.and_then(|node| node.text()).and_then(|s| {
                s.split('|')
                    .find(|part| part.split(';').any(|v| v == "name=OverviewPanel"))
            }) {
                // wxAuiPaneInfo state bits 0 and 1 denote floating and hidden.
                prefs.docked = pane
                    .split(';')
                    .find_map(|part| part.strip_prefix("state=")?.parse::<u32>().ok())
                    .is_some_and(|state| state & 3 == 0);
            }
            prefs
        };
        if let Some(layouts) = child(root, "DpiLayouts") {
            for layout in layouts.children().filter(|n| n.has_tag_name("Layout")) {
                if let Some(scale) = layout_scale(layout) {
                    let columns = read_columns(Some(layout), scale)?;
                    column_layouts.insert(scale, columns);
                    tree_layouts.insert(scale, tree_layout(Some(layout), scale));
                }
            }
        }
        view.tree = tree_layouts
            .get(&100)
            .or_else(|| tree_layouts.values().next())
            .copied()
            .unwrap_or_else(|| tree_layout(None, 100));
        view.columns = column_layouts
            .get(&100)
            .or_else(|| column_layouts.values().next())
            .copied()
            .unwrap_or(read_columns(None, 100)?);
        let filters = main.and_then(|m| child(m, "DefaultViewFilter"));
        let diff = filters.and_then(|f| child(f, "Difference"));
        let actions = filters.and_then(|f| child(f, "Action"));
        for (hidden, (node, name)) in view.hidden.iter_mut().zip([
            (filters, "Equal"),
            (filters, "Conflict"),
            (filters, "Excluded"),
            (diff, "LeftOnly"),
            (diff, "RightOnly"),
            (diff, "LeftNewer"),
            (diff, "RightNewer"),
            (diff, "Different"),
            (actions, "CreateLeft"),
            (actions, "CreateRight"),
            (actions, "UpdateLeft"),
            (actions, "UpdateRight"),
            (actions, "DeleteLeft"),
            (actions, "DeleteRight"),
            (actions, "DoNothing"),
        ]) {
            *hidden = flag(node, name)? == Some(false);
        }
        let logs = child(root, "LogFiles");
        let folder = value(root, "LogFolder");
        Ok(Self {
            log_folder: if crate::engine::remote::is_remote(folder)
                || folder.contains("://")
                || folder.contains('|')
            {
                String::new()
            } else {
                folder.into()
            },
            log_days: logs
                .and_then(|l| l.attribute("MaxAge"))
                .map(|v| v.parse::<i32>().map(|n| n.max(0) as u32))
                .transpose()
                .context("日志保留天数无效")?,
            log_format: match logs.and_then(|l| l.attribute("Format")) {
                Some("HTML") => Some(LogFormat::Html),
                Some("Text") => Some(LogFormat::Text),
                _ => None,
            },
            tolerance: child(root, "FileTimeTolerance")
                .and_then(|n| n.attribute("Seconds"))
                .map(str::parse)
                .transpose()
                .context("时间容差无效")?,
            allow_difference: flag(
                child(root, "OptionalDialogs").and_then(|n| child(n, "WarnSignificantDifference")),
                "Show",
            )? == Some(false),
            skip_conflicts: flag(
                child(root, "OptionalDialogs").and_then(|n| child(n, "WarnUnresolvedConflicts")),
                "Show",
            )? == Some(false),
            verify: flag(child(root, "VerifyCopiedFiles"), "Enabled")?,
            lock_directories: flag(child(root, "LockDirectoriesDuringSync"), "Enabled")?,
            copy_locked: flag(child(root, "CopyLockedFiles"), "Enabled")?,
            background: flag(child(root, "RunWithBackgroundPriority"), "Enabled")?,
            permissions: flag(child(root, "CopyFilePermissions"), "Enabled")?,
            view,
            column_layouts,
            tree_layouts,
        })
    }
}

fn layout_scale(layout: Node<'_, '_>) -> Option<u16> {
    layout
        .attribute("Scale")?
        .strip_suffix('%')?
        .parse::<u16>()
        .ok()
        .filter(|s| (50..=800).contains(s))
}

fn task_info(item: Node<'_, '_>, overdue: u32, base: &Path) -> TaskInfo {
    let number = |name: &str| item.attribute(name).and_then(|s| s.parse::<u64>().ok());
    let last = number("LastSync")
        .and_then(|sec| i64::try_from(sec).ok())
        .filter(|&sec| sec > 0 && chrono::DateTime::from_timestamp(sec, 0).is_some())
        .map(|time| RunInfo {
            finished_ns: 0,
            time,
            result: match item.attribute("Result") {
                Some("Success") => RunResult::Success,
                Some("Stopped") => RunResult::Stopped,
                Some("Warning") => RunResult::Warning,
                Some("Error") => RunResult::Error,
                _ => RunResult::Unknown,
            },
            items: number("Items"),
            bytes: number("Bytes"),
            millis: number("TotalTime"),
            errors: number("Errors"),
            warnings: number("Warnings"),
        });
    let color = item
        .attribute("Color")
        .filter(|s| s.len() == 6 && s.bytes().all(|v| v.is_ascii_hexdigit()))
        .and_then(|s| u32::from_str_radix(s, 16).ok());
    // Keep the reference only. Importing never reads or opens the report.
    let report = item
        .attribute("Log")
        .filter(|s| {
            !crate::engine::remote::is_remote(s)
                && !s.contains("://")
                && !s.contains(['%', '|'])
                && !s.chars().any(char::is_control)
        })
        .map(|s| base.join(s))
        .filter(|p| {
            !crate::safety::is_windows_unc_or_device(p) && crate::run_log::is_report_path(p)
        })
        .and_then(|p| std::path::absolute(p).ok());
    TaskInfo {
        post: Default::default(),
        color,
        report,
        last,
        overdue_days: overdue,
    }
}

fn global_xml(path: &Path) -> Result<String> {
    crate::safety::read_to_string_limited(path, crate::safety::MAX_CONFIG_BYTES)
}

fn global_document(xml: &str) -> Result<roxmltree::Document<'_>> {
    let doc = roxmltree::Document::parse(xml)?;
    let root = doc.root_element();
    ensure!(
        root.has_tag_name("FreeFileSync") && root.attribute("XmlType") == Some("GLOBAL"),
        "请选择 FreeFileSync 的 GlobalSettings.xml"
    );
    Ok(doc)
}

pub fn post_sync(path: &Path) -> Result<PostSync> {
    let xml = crate::safety::read_to_string_limited(path, crate::safety::MAX_CONFIG_BYTES)?;
    let doc = roxmltree::Document::parse(&xml)?;
    let root = doc.root_element();
    ensure!(
        root.has_tag_name("FreeFileSync")
            && matches!(root.attribute("XmlType"), Some("GUI" | "BATCH")),
        "请选择 FreeFileSync 的 GUI 或批处理任务"
    );
    let cfg = child(root, "MainConfig").unwrap_or(root);
    let recipient = value(cfg, "EmailNotification").to_owned();
    let mail_when = match child(cfg, "EmailNotification")
        .and_then(|n| n.attribute("Condition"))
        .unwrap_or("Always")
        .trim()
    {
        "Always" => MailCondition::Always,
        "ErrorWarning" => MailCondition::ErrorWarning,
        "ErrorOnly" => MailCondition::ErrorOnly,
        _ => bail!("无法识别邮件通知条件"),
    };
    let command = value(cfg, "PostSyncCommand").to_owned();
    ensure!(
        !command.is_empty() || !recipient.is_empty(),
        "任务没有同步后命令或邮件通知"
    );
    let node = child(cfg, "PostSyncCommand").unwrap_or(cfg);
    let when = match node.attribute("Condition").unwrap_or("Completion").trim() {
        "Completion" => When::Completion,
        "Success" => When::Success,
        "Errors" => When::Errors,
        _ => bail!("无法识别同步后命令的执行条件"),
    };
    Ok(PostSync {
        mail_enabled: false,
        recipient,
        mail_when,
        enabled: false,
        command,
        when,
    })
}

pub fn external_apps(path: &Path) -> Result<Vec<(String, String)>> {
    let xml = global_xml(path)?;
    let doc = global_document(&xml)?;
    let apps = child(doc.root_element(), "ExternalApps").context("未找到外部应用设置")?;
    let mut result = Vec::new();
    for entry in apps.children().filter(|n| n.has_tag_name("Item")) {
        let label = entry.attribute("Label").unwrap_or_default().trim();
        let cmd = entry.text().unwrap_or_default().trim();
        if !label.is_empty()
            && !cmd.is_empty()
            && !matches!(
                cmd,
                "xdg-open %local_path%" | r#"xdg-open "$(dirname %local_path%)""#
            )
        {
            result.push((label.to_owned(), cmd.to_owned()));
        }
    }
    ensure!(
        !result.is_empty(),
        "未找到自定义应用，默认应用和文件管理器已内置"
    );
    Ok(result)
}

fn flag(node: Option<Node<'_, '_>>, attr: &str) -> Result<Option<bool>> {
    match node.and_then(|v| v.attribute(attr)) {
        None => Ok(None),
        Some("true" | "1") => Ok(Some(true)),
        Some("false" | "0") => Ok(Some(false)),
        Some(bad) => bail!("全局配置 {attr} 取值无效：{bad}"),
    }
}
fn copy_preferences(node: Node<'_, '_>) -> Result<CopyPreferences> {
    let history = child(node, "FolderHistory");
    let path = |key: &str| -> String {
        let value = history.and_then(|h| h.attribute(key)).unwrap_or("");
        if crate::engine::remote::is_remote(value) {
            return crate::engine::remote::Address::parse(
                &crate::engine::remote::redact(value).replace('\\', "/"),
            )
            .map(|a| a.phrase())
            .unwrap_or_default();
        }
        if value.contains("://") || value.contains('|') || value.chars().any(char::is_control) {
            return String::new();
        }
        value.to_owned()
    };
    Ok(CopyPreferences {
        destination: path("TargetFolder"),
        last_selected: path("LastSelected"),
        relative: flag(Some(node), "KeepRelativePaths")?.unwrap_or(false),
        overwrite: flag(Some(node), "OverwriteIfExists")?.unwrap_or(false),
    })
}

pub struct Recent {
    pub default_filter: Option<Masks>,
    pub copy_to: Option<CopyPreferences>,
    pub sounds: [String; 3],
    pub window: WindowLayout,
    pub color_mode: Option<ColorMode>,
    pub items: std::collections::HashMap<std::path::PathBuf, TaskInfo>,
    pub folders: FolderHistory,
    pub paths: Vec<std::path::PathBuf>,
    pub defaults: GlobalDefaults,
}
/// Parse the index only. The user chooses which referenced files to read.
pub fn recent(path: &Path) -> Result<Recent> {
    let xml = global_xml(path)?;
    let doc = global_document(&xml)?;
    let root = doc.root_element();
    let base = path.parent().unwrap_or(Path::new("."));
    let mut paths = Vec::new();
    let mut unique = std::collections::HashSet::new();
    let mut items = std::collections::HashMap::new();
    let overdue = child(root, "MainDialog")
        .and_then(|d| child(d, "ConfigPanel"))
        .and_then(|panel| panel.attribute("SyncOverdue"))
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(7)
        .min(36500);
    for list in root
        .descendants()
        .filter(|n| n.has_tag_name("Configurations") || n.has_tag_name("LastUsed"))
    {
        for item in list.children().filter(|n| n.is_element()) {
            let name = item
                .attribute("Config")
                .or_else(|| item.text())
                .unwrap_or("")
                .trim();
            if crate::engine::remote::is_remote(name)
                || name.contains("://")
                || name.contains('%')
                || !is_ffs(Path::new(name))
            {
                continue;
            }
            let file = base.join(name);
            if list.has_tag_name("Configurations") {
                items.insert(file.clone(), task_info(item, overdue, base));
            }
            if unique.insert(file.clone()) {
                paths.push(file)
            }
        }
    }
    let mut folders = FolderHistory::default();
    if let Some(main) = child(root, "MainDialog") {
        let files = child(main, "FilePanel");
        let copy = child(main, "ManualCopyTo").and_then(|n| child(n, "FolderHistory"));
        for (kind, list) in [
            files.and_then(|n| child(n, "FolderHistoryLeft")),
            files.and_then(|n| child(n, "FolderHistoryRight")),
            copy,
        ]
        .into_iter()
        .enumerate()
        {
            if let Some(list) = list {
                let items = list
                    .children()
                    .filter(|n| n.has_tag_name("Item"))
                    .filter_map(|n| n.text())
                    .take(20)
                    .collect::<Vec<_>>();
                for phrase in items.into_iter().rev() {
                    folders.remember(kind, phrase);
                }
                if let Some(recent) = list.attribute("TargetFolder") {
                    folders.remember(kind, recent);
                }
            }
        }
    }
    let color_mode = match child(root, "ColorTheme")
        .and_then(|n| n.attribute("Appearance"))
        .map(str::trim)
    {
        Some("Default") => Some(ColorMode::System),
        Some("Light") => Some(ColorMode::Light),
        Some("Dark") => Some(ColorMode::Dark),
        _ => None,
    };
    let sounds = ["CompareFinished", "SyncFinished", "AlertPending"].map(|name| {
        child(root, "Sounds")
            .and_then(|n| child(n, name))
            .and_then(|n| n.attribute("Path"))
            .or_else(|| child(root, "NotificationSound").and_then(|n| n.attribute(name)))
            .filter(|s| {
                let p = Path::new(s);
                p.is_absolute()
                    && !crate::safety::is_windows_unc_or_device(p)
                    && s.to_ascii_lowercase().ends_with(".wav")
            })
            .unwrap_or_default()
            .to_owned()
    });
    let mut window = WindowLayout::default();
    if let Some(layouts) = child(root, "DpiLayouts") {
        for layout in layouts.children().filter(|n| n.has_tag_name("Layout")) {
            let Some(scale) = layout_scale(layout) else {
                continue;
            };
            let Some(main) = child(layout, "MainWindow").or_else(|| child(layout, "MainDialog"))
            else {
                continue;
            };
            let dimension = |name: &str| {
                main.attribute(name)?
                    .parse::<u32>()
                    .ok()
                    .filter(|n| *n > 0)
                    .map(|n| n.saturating_mul(100) / u32::from(scale))
            };
            if let (Some(w), Some(h)) = (dimension("Width"), dimension("Height")) {
                window.sizes.insert(scale, [w, h]);
                let position = |name: &str| {
                    main.attribute(name)?
                        .parse::<i32>()
                        .ok()?
                        .checked_mul(100)?
                        .checked_div(i32::from(scale))
                };
                if let (Some(x), Some(y)) = (position("PosX"), position("PosY")) {
                    window.positions.insert(scale, [x, y]);
                }
                if window.scale == 0 || scale == 100 {
                    window.scale = scale;
                    window.maximized = main.attribute("Maximized") == Some("true");
                }
            }
        }
    }
    Ok(Recent {
        default_filter: child(root, "DefaultFilter").map(masks).transpose()?,
        copy_to: child(root, "MainDialog")
            .and_then(|m| child(m, "ManualCopyTo"))
            .map(copy_preferences)
            .transpose()?,
        sounds,
        window,
        color_mode,
        items,
        folders,
        paths,
        defaults: GlobalDefaults::parse(root)?,
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn import_global_settings_only_applies_to_selected_jobs() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("GlobalSettings.xml");
        let xml = r#"<FreeFileSync XmlType="GLOBAL"><FileTimeTolerance Seconds="7"/>
            <ColorTheme Appearance="Default"/><CopyLockedFiles Enabled="true"/><RunWithBackgroundPriority Enabled="true"/><VerifyCopiedFiles Enabled="true"/><CopyFilePermissions Enabled="true"/><MainDialog>
            <OverviewPanel ShowPercentage="false" SortByColumn="Count" SortAscending="true"/>
            <SearchPanel CaseSensitive="true"/><ConfigPanel><LastUsed><Item>a.ffs_gui</Item></LastUsed></ConfigPanel>
            <FilePanel ShowIcons="false" PathFormatLeft="Full" PathFormatRight="Item">
              <FolderHistoryLeft><Item>/local</Item><Item>ftp://remote</Item><Item>/other</Item></FolderHistoryLeft>
              <FolderHistoryRight><Item>/backup</Item></FolderHistoryRight>
            </FilePanel>
            <ManualCopyTo KeepRelativePaths="true" OverwriteIfExists="1"><FolderHistory TargetFolder="/dest" LastSelected="/last"><Item>/old</Item><Item>/dest</Item></FolderHistory></ManualCopyTo>
            <DefaultViewFilter Equal="false" Conflict="true" Excluded="false">
              <Difference LeftNewer="false" RightOnly="true"/><Action UpdateRight="false"/>
            </DefaultViewFilter></MainDialog>
            <Sounds><SyncFinished Path="{}"/><CompareFinished Path="ftp://unavailable/sound.wav"/></Sounds>
            <DpiLayouts>
              <Layout Scale="150%"><MainDialog Width="1650" Height="1020" PosX="-300" PosY="120"/><Panels>layout2|name=OverviewPanel;state=4;dir=4|</Panels><FilePanelLeft><Item Type="Size" Width="180" Visible="true"/></FilePanelLeft></Layout>
              <Layout Scale="100%"><MainWindow Width="1300" Height="810" Maximized="true"/>
                <OverviewPanel><Item Type="Count" Width="70"/><Item Type="Bytes" Width="111"/></OverviewPanel>
                <FilePanelLeft><Item Type="Date"/><Item Type="Path"/><Item Type="Size" Visible="false" Width="109"/></FilePanelLeft>
                <FilePanelRight><Item Type="Ext" Visible="true" Width="60"/></FilePanelRight>
              </Layout>
            </DpiLayouts></FreeFileSync>"#;
        let sound = file.with_extension("wav");
        let xml = xml.replace("{}", sound.to_str().unwrap());
        std::fs::write(&file, &xml).unwrap();
        let recent = super::recent(&file).unwrap();
        assert_eq!(recent.sounds[1], sound.to_str().unwrap());
        assert!(recent.sounds[0].is_empty());
        assert_eq!(recent.window.size(100), [1300, 810]);
        assert_eq!(recent.window.size(150), [1100, 680]);
        assert!(recent.window.maximized);
        assert_eq!(recent.color_mode, Some(super::ColorMode::System));
        let mut job = super::Job::default();
        recent.defaults.apply(&mut job);
        assert!(
            job.copy_locked == cfg!(windows)
                && job.background_priority
                && job.verify
                && job.view.case_sensitive
        );
        assert!(job.metadata.permissions && !job.metadata.xattrs);
        assert_eq!(job.tolerance, 7);
        assert!(job.view.hide_icons);
        assert_eq!(job.view.tree.sort, super::TreeSort::Items);
        assert!(job.view.tree.ascending && job.view.tree.hide_percent);
        assert_eq!(job.tree_at(100).widths, Some([70, 111, 86]));
        assert!(job.tree_at(150).docked && !job.tree_at(100).docked);
        assert_eq!(recent.window.positions[&150], [-200, 80]);
        assert!(job.columns_at(150)[0].size);
        assert_eq!(job.columns_at(150)[0].size_width, 120);
        assert_eq!(job.columns_at(125), job.view.columns);
        let mut other = job.columns_at(150);
        other[0].size_width = 133;
        job.save_columns(150, other);
        let job: super::Job = serde_json::from_str(&serde_json::to_string(&job).unwrap()).unwrap();
        assert_eq!(job.columns_at(150)[0].size_width, 133);
        let [left, right] = job.view.columns;
        assert_eq!(left.path, super::PathFormat::Full);
        assert_eq!(right.path, super::PathFormat::Item);
        assert!(!left.size && right.extension);
        assert_eq!(left.size_width, 109);
        use super::FileField::*;
        assert_eq!(left.order, [Date, Name, Size, Extension]);
        assert_eq!(right.order, super::FileField::DEFAULT_ORDER);
        assert_eq!(right.extension_width, 60);
        assert_eq!(recent.folders.0[0], ["/local", "/other"]);
        assert_eq!(recent.folders.0[1], ["/backup"]);
        let copy = recent.copy_to.unwrap();
        assert!(copy.relative && copy.overwrite);
        assert_eq!(copy.destination, "/dest");
        assert_eq!(copy.last_selected, "/last");
        assert_eq!(recent.folders.0[2], ["/dest", "/old"]);
        let hidden: Vec<_> = job
            .view
            .hidden
            .iter()
            .enumerate()
            .filter_map(|(i, b)| b.then_some(i))
            .collect();
        assert_eq!(hidden, [0, 2, 5, 11]);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), xml);
        std::fs::write(
            &file,
            xml.replace("Enabled=\"true\"", "Enabled=\"unknown\""),
        )
        .unwrap();
        assert!(super::recent(&file).is_err());
    }
    #[test]
    fn post_command_migration_requires_manual_activation() {
        let file = tempfile::NamedTempFile::new().unwrap();
        for (condition, expected) in [
            ("Completion", super::When::Completion),
            ("Errors", super::When::Errors),
            ("Success", super::When::Success),
        ] {
            std::fs::write(file.path(),format!(r#"<FreeFileSync XmlType="BATCH"><PostSyncCommand Condition="{condition}">tool "path with spaces"</PostSyncCommand></FreeFileSync>"#)).unwrap();
            let post = super::post_sync(file.path()).unwrap();
            assert!(!post.enabled);
            assert_eq!(post.when, expected);
            assert_eq!(post.command, r#"tool "path with spaces""#);
        }
    }

    #[test]
    fn external_templates_require_explicit_global_file() {
        use super::external_apps;
        use std::fs;
        let file = tempfile::NamedTempFile::new().unwrap();
        fs::write(
            file.path(),
            r#"<FreeFileSync XmlType="GLOBAL"><ExternalApps>
            <Item Label="Default">xdg-open %local_path%</Item>
            <Item Label="Diff">"my tool" %item_path% "%item_path2%"</Item>
        </ExternalApps></FreeFileSync>"#,
        )
        .unwrap();
        assert_eq!(
            external_apps(file.path()).unwrap(),
            vec![(
                "Diff".into(),
                r#""my tool" %item_path% "%item_path2%""#.into()
            )]
        );
        fs::write(file.path(), r#"<FreeFileSync XmlType="BATCH"/>"#).unwrap();
        assert!(external_apps(file.path()).is_err());
    }

    #[test]
    fn recent_collects_unique_job_paths_without_opening_them() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("GlobalSettings.xml");
        std::fs::write(
            &path,
            r#"<FreeFileSync XmlType="GLOBAL"><ConfigPanel>
        <Configurations><Item Config="a.ffs_gui"/><Item Config="not-a-task.txt"/></Configurations>
        <LastUsed><Item>b.ffs_batch</Item><Item>a.ffs_gui</Item></LastUsed>
        </ConfigPanel></FreeFileSync>"#,
        )
        .unwrap();
        assert_eq!(
            super::recent(&path).unwrap().paths,
            [tmp.path().join("a.ffs_gui"), tmp.path().join("b.ffs_batch")]
        );
    }
}

#[cfg(test)]
mod realtime_tests {
    #[test]
    fn monitor_command_accepts_multiple_documents_without_options_or_shell_syntax() {
        let args = super::references(r#""C:\Program Files\FreeFileSync.exe" "my backup.ffs_batch" two.ffs_batch globals.xml"#).unwrap();
        assert_eq!(
            args,
            ["my backup.ffs_batch", "two.ffs_batch", "globals.xml"]
        );
        for line in [
            "",
            "FreeFileSync",
            "unknown a.ffs_batch",
            "FreeFileSync -Edit a.ffs_batch",
            "FreeFileSync ftp://abc/a.ffs_batch",
            "FreeFileSync a.ffs_batch && another b.ffs_batch",
            r#"FreeFileSync "a.ffs_batch"junk.ffs_batch"#,
            r#"FreeFileSync "a.ffs_batch"#,
            "FreeFileSync a.ffs_real",
        ] {
            assert!(super::references(line).is_err(), "{line}");
        }
    }
    #[test]
    fn imports_direct_batch_references_without_running_a_command() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = tmp.path().join("photos.ffs_real");
        std::fs::write(tmp.path().join("my backup.ffs_batch"),r#"<FreeFileSync XmlType="BATCH"><Compare><Variant>Content</Variant></Compare><Synchronize><Variant>Mirror</Variant></Synchronize><FolderPairs><Pair><Left>source</Left><Right>target</Right></Pair></FolderPairs></FreeFileSync>"#).unwrap();
        let xml = r#"<FreeFileSync XmlType="REAL"><Directories><Item>source</Item><Item>source</Item></Directories><Delay>7</Delay><Commandline>"FreeFileSync.exe" "my backup.ffs_batch"</Commandline></FreeFileSync>"#;
        std::fs::write(&cfg, xml).unwrap();
        let job = crate::model::Job::load(&cfg).unwrap();
        assert_eq!(job.monitor.delay, 7);
        assert_eq!(job.monitor.directories.len(), 1);
        assert_eq!(job.mode, crate::model::Mode::Mirror);
        for invalid in [
            xml.replace("FreeFileSync.exe", "unknown"),
            xml.replace("</Commandline>", " more</Commandline>"),
        ] {
            std::fs::write(&cfg, invalid).unwrap();
            assert!(crate::model::Job::load(&cfg).is_err());
        }
    }
}

#[test]
fn sftp_local_direct_link_migration_matches_platform_support() {
    let xml = r#"<FreeFileSync XmlType="BATCH"><Compare><Variant>Content</Variant><Symlinks>Direct</Symlinks></Compare><Synchronize><Variant>Mirror</Variant><DeletionPolicy>Permanent</DeletionPolicy></Synchronize><FolderPairs><Pair><Left>source</Left><Right>sftp://user@host/folder</Right></Pair></FolderPairs></FreeFileSync>"#;
    let job = parse(xml, "links").unwrap();
    let mode = if cfg!(unix) {
        LinkMode::Direct
    } else {
        LinkMode::Exclude
    };
    assert_eq!(job.links_for(0), mode);
    assert_eq!(
        export::notice(&job).contains("直接复制符号链接"),
        cfg!(unix)
    );
    let doc = export::document(&job, true).unwrap();
    assert_eq!(parse(&doc, "test").unwrap().links_for(0), mode);
}

#[test]
fn remote_import_with_excluded_links_keeps_pair_overrides_clean() {
    let xml = r#"<FreeFileSync XmlType="BATCH"><Compare><Variant>Content</Variant><Symlinks>Exclude</Symlinks></Compare><Synchronize><Variant>Mirror</Variant><DeletionPolicy>Permanent</DeletionPolicy></Synchronize><FolderPairs><Pair><Left>source</Left><Right>sftp://user@host/folder</Right></Pair></FolderPairs></FreeFileSync>"#;
    let job = parse(xml, "remote-exclude").unwrap();
    assert_eq!(job.links, LinkMode::Exclude);
    assert_eq!(job.pairs[0].local.links, None);
    assert!(!job.pairs[0].local.has_rules());
    let warnings = &job.migration.as_ref().unwrap().warnings;
    assert!(!warnings.iter().any(|w| w.contains("已对远程组排除链接")));
    assert!(!warnings.iter().any(|w| w.contains("独立设置")));
}

#[test]
fn ftp_import_export_discards_passwords_and_preserves_tls() {
    let job=parse(r#"<FreeFileSync XmlType="BATCH"><Compare><Variant>Content</Variant><Symlinks>Direct</Symlinks></Compare><Synchronize><Variant>Mirror</Variant><DeletionPolicy>Permanent</DeletionPolicy></Synchronize><FolderPairs><Pair><Left>source</Left><Right>ftp://user:test-only@host\folder|ssl|timeout=32|pass64=test-only</Right></Pair></FolderPairs></FreeFileSync>"#,"ftp").unwrap();
    assert_eq!(job.links_for(0), LinkMode::Exclude);
    assert_eq!(
        job.pairs[0].right,
        "ftp://user@host:21/folder|ssl|timeout=32|pwprompt"
    );
    let doc = export::document(&job, true).unwrap();
    assert!(!doc.contains("test-only"));
    assert_eq!(
        parse(&doc, "test").unwrap().pairs[0].right,
        job.pairs[0].right
    );
}

#[test]
fn remote_ffs_roundtrip_preserves_auth_options_without_passwords() {
    let xml = r#"<FreeFileSync XmlType="BATCH"><Compare><Variant>Content</Variant></Compare><Synchronize><Variant>Mirror</Variant><DeletionPolicy>Versioning</DeletionPolicy><VersioningFolder Style="TimeStamp-File">ftp://user:test-only@host\vault|ssl|pass64=test-only</VersioningFolder></Synchronize><FolderPairs><Pair><Left>sftp://user:test-only@host\a|chan=3|zlib|keyfile=/keys/key|pass64=test-only</Left><Right>gdrive:\user@example.org:Shared\b|timeout=31</Right></Pair></FolderPairs></FreeFileSync>"#;
    let job = parse(xml, "remote").unwrap();
    assert_eq!(
        job.pairs[0].left,
        "sftp://user@host:22/a|chan=3|zlib|keyfile=/keys/key|pwprompt"
    );
    assert_eq!(
        job.pairs[0].right,
        "gdrive:/user@example.org:Shared/b|timeout=31"
    );
    let out = export::document(&job, true).unwrap();
    assert!(!out.contains("test-only"));
    assert!(!serde_json::to_string(&job).unwrap().contains("test-only"));
    let reloaded = parse(&out, "new").unwrap();
    assert!(
        job.protection
            .folder
            .starts_with("ftp://user@host:21/vault|ssl")
    );
    assert_eq!(reloaded.protection.folder, job.protection.folder);
    assert_eq!(reloaded.pairs[0].left, job.pairs[0].left);
    assert_eq!(reloaded.pairs[0].right, job.pairs[0].right);
    for bad in [
        "gdrive:/user@example.org/../outside",
        "sftp://user@host/a|ssl",
        "sftp://user@host/a|agent|keyfile=/key",
    ] {
        assert!(crate::engine::remote::Address::parse(bad).is_err());
    }
}

#[test]
fn email_only_import_requires_activation() {
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(),r#"<FreeFileSync XmlType="BATCH"><EmailNotification Condition="ErrorOnly">recipient@example.org</EmailNotification><Batch><PostSyncAction>Shutdown</PostSyncAction></Batch></FreeFileSync>"#).unwrap();
    let post = post_sync(file.path()).unwrap();
    assert!(!post.mail_enabled && !post.enabled);
    assert_eq!(post.recipient, "recipient@example.org");
    assert_eq!(post.mail_when, MailCondition::ErrorOnly);
}

#[test]
fn remote_copy_preferences_scrub_credentials() {
    let doc=roxmltree::Document::parse(r#"<ManualCopyTo><FolderHistory TargetFolder="ftp://user:secret@host/dir|pass64=secret" LastSelected="https://host/ignore"/></ManualCopyTo>"#).unwrap();
    let prefs = copy_preferences(doc.root_element()).unwrap();
    assert_eq!(prefs.destination, "ftp://user@host:21/dir|pwprompt");
    assert!(prefs.last_selected.is_empty() && !prefs.relative && !prefs.overwrite);
    let mut settings = Settings {
        copy_to: prefs,
        ..Default::default()
    };
    settings.copy_to.destination = "sftp://user:secret@host/out|pass64=secret".into();
    let text = serde_json::to_string(&settings).unwrap();
    assert!(!text.contains("secret"));
    let mut settings: Settings = serde_json::from_str(&text).unwrap();
    assert_eq!(settings.copy_to.destination, "sftp://user@host/out");
    settings.copy_to.clear_paths();
    assert!(settings.copy_to.destination.is_empty());
}
