//! Export an independent v23 task. Keep unsupported filter semantics from
//! silently broadening a destructive mirror. Never replace the source XML.
mod git;
use super::*;
#[cfg(test)]
pub(crate) use git::convert as convert_git;
use std::fmt::Write;

const NOTICE: &str = "请在 FreeFileSync 中先比较并核对方向。删除整个目录时，原版可能连同已排除的子项一起删除。历史基准、时间容差、写后校验、权限与扩展属性、设备策略和监视设置需在目标软件中另行确认。FreeFileSync 的冲突处理由忽略错误和全局警告设置共同决定。";
pub fn notice(job: &Job) -> String {
    let mut text = NOTICE.to_owned();
    if job.filters.groups.contains(&true) {
        text.push_str("FreeFileSync 会忽略预设排除规则中的大小写，可能额外排除同名项目。");
    }
    if job.pairs.iter().enumerate().any(|(i, pair)| {
        job.links_for(i) == LinkMode::Direct
            && pair.empty_side().is_none()
            && crate::engine::remote::is_remote(&pair.left)
                != crate::engine::remote::is_remote(&pair.right)
    }) {
        text.push_str("FreeFileSync 14.13 不支持在本地与远程之间直接复制符号链接。");
    }
    text
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn comparison(
    out: &mut String,
    kind: Compare,
    first: u32,
    more: &[u32],
    mode: LinkMode,
) -> Result<()> {
    let links = match mode {
        LinkMode::Direct => "Direct",
        LinkMode::Exclude => "Exclude",
        LinkMode::Follow => "Follow",
    };
    let variant = match kind {
        Compare::Content => "Content",
        Compare::Time => "TimeAndSize",
        Compare::Size => "Size",
    };
    let shifts = std::iter::once(first)
        .chain(more.iter().copied())
        .filter(|v| *v > 0)
        .map(|m| format!("{}:{:02}", m / 60, m % 60))
        .collect::<Vec<_>>()
        .join(", ");
    writeln!(
        out,
        "<Compare><Variant>{variant}</Variant><Symlinks>{links}</Symlinks><IgnoreTimeShift>{shifts}</IgnoreTimeShift></Compare>"
    )?;
    Ok(())
}
fn dir(d: Direction) -> Result<&'static str> {
    Ok(match d {
        Direction::Right => "right",
        Direction::Left => "left",
        Direction::Skip => "none",
        Direction::Review => bail!("该方向的手动确认无法写入 FreeFileSync 任务，请导出 JSON"),
    })
}
fn synchronize(
    out: &mut String,
    mode: Mode,
    custom: [Direction; 5],
    changes: ChangeRules,
    rule: &Protection,
) -> Result<()> {
    rule.validate()?;
    out.push_str("<Synchronize>\n");
    if let Some(changes) = mode.change_rules(changes) {
        out.push_str("<Changes>");
        for (name, actions) in ["Left", "Right"].into_iter().zip(changes.0) {
            let [create, update, delete] = actions.map(dir);
            let (create, update, delete) = (create?, update?, delete?);
            write!(
                out,
                r#"<{name} Create="{create}" Update="{update}" Delete="{delete}"/>"#
            )?;
        }
        out.push_str("</Changes>\n");
    } else {
        let [left, right, new_left, new_right, different] = match mode {
            Mode::Mirror => [Direction::Right; 5],
            Mode::Reverse => [Direction::Left; 5],
            _ => custom,
        };
        let implied = if new_left == new_right {
            new_left
        } else {
            Direction::Review
        };
        ensure!(
            different == implied,
            "自定义的「无法判断新旧」方向无法用 FreeFileSync 的四项规则表示，请改用 JSON"
        );
        writeln!(
            out,
            r#"<Differences LeftOnly="{}" RightOnly="{}" LeftNewer="{}" RightNewer="{}"/>"#,
            dir(left)?,
            dir(right)?,
            dir(new_left)?,
            dir(new_right)?
        )?;
    }
    let policy = match rule.deletion {
        Deletion::Permanent => "Permanent",
        Deletion::Recycle => "RecycleBin",
        Deletion::Versions => {
            ensure!(
                !rule.folder.trim().is_empty(),
                "FreeFileSync 的版本保护需要指定独立的存档目录。请在同步设置中选择目录，或使用 JSON 保留本机版本配置"
            );
            "Versioning"
        }
    };
    let style = match rule.style {
        Style::Replace => "Replace",
        Style::File => "TimeStamp-File",
        Style::Folder => "TimeStamp-Folder",
    };
    writeln!(out, "<DeletionPolicy>{policy}</DeletionPolicy>")?;
    write!(out, r#"<VersioningFolder Style="{style}""#)?;
    if rule.workers > 0 {
        write!(out, r#" Threads="{}""#, rule.workers)?;
    }
    if rule.style != Style::Replace {
        for (key, n) in [
            ("MaxAge", rule.days),
            ("MinCount", rule.min_count),
            ("MaxCount", rule.max_count),
        ] {
            if n > 0 {
                write!(out, r#" {key}="{n}""#)?;
            }
        }
    }
    if !rule.folder.trim().is_empty() && crate::engine::remote::is_remote(&rule.folder) {
        let addr =
            crate::engine::remote::Address::parse(&crate::engine::remote::redact(&rule.folder))?;
        ensure!(
            addr.protocol != crate::engine::remote::Protocol::Peer,
            "FreeFileSync 版本目录不支持设备联机（peer://）路径，请导出任务（JSON）"
        );
        ensure!(
            !addr.shortcuts && !addr.documents,
            "FreeFileSync 版本目录不支持 Drive 快捷方式或在线文档选项，请导出 JSON"
        );
    }
    writeln!(
        out,
        ">{}</VersioningFolder>\n</Synchronize>",
        escape(&crate::engine::remote::redact(&rule.folder))
    )?;
    Ok(())
}

fn filters(job: &Job) -> Result<(Masks, Option<Masks>)> {
    let f = &job.filters;
    ensure!(
        !f.cache_tag,
        "FreeFileSync 静态过滤器无法验证 CACHEDIR.TAG 签名，请导出任务（JSON）"
    );
    ensure!(
        !f.ignores.contains(&true) && f.legacy_ignores.is_empty(),
        "逐层忽略文件无法导出为静态过滤器，请导出 JSON"
    );
    let include = git::convert(&f.include, true)?;
    let exclude = git::convert(&f.exclude, false)?;
    ensure!(
        f.days == 0,
        "滚动天数过滤器与 FreeFileSync 的日期边界不同，请导出 JSON 或在 F7 中改用全局 FreeFileSync 日期条件"
    );
    let mut m = job.global_filter().cloned().unwrap_or_else(|| Masks {
        include: "*".into(),
        ..Default::default()
    });
    ensure!(
        f.min_kb == 0 && f.max_kb == 0,
        "本机大小限制保护任一侧超出范围的文件，FreeFileSync 会同步任一侧符合范围的文件。请使用 JSON 或在 FreeFileSync 过滤规则中设置限制"
    );
    let mut add = |pattern: &str| {
        if !m.exclude.lines().any(|s| s == pattern) {
            if !m.exclude.is_empty() {
                m.exclude.push('\n');
            }
            m.exclude.push_str(pattern);
        }
    };
    for pattern in ["*/.shadowfilesync/", "*.sfs_tmp"] {
        add(pattern);
    }
    for ((_, _, rules), enabled) in GROUPS.iter().zip(f.groups) {
        if enabled {
            for pattern in rules.lines() {
                let pattern = pattern.strip_prefix('\\').unwrap_or(pattern);
                if pattern == "*.py[co]" {
                    add("*.pyc");
                    add("*.pyo");
                } else if pattern.trim_end_matches('/').contains('/') {
                    // Git anchors multi-component presets at the task root.
                    add(pattern);
                } else {
                    add(&format!("*/{pattern}"));
                }
            }
        }
    }
    if !exclude.is_empty() {
        m.exclude.push('\n');
        m.exclude.push_str(&exclude);
    }
    // Keep a native include as an AND layer, even when the imported
    // global and per-pair include lists are already populated.
    let extra = if include.is_empty() || include == "*" {
        None
    } else if m.include == "*" {
        m.include = include;
        None
    } else {
        Some(Masks {
            include,
            ..Default::default()
        })
    };
    Ok((m, extra))
}

fn masks(out: &mut String, m: &Masks) -> Result<()> {
    m.validate_include()?;
    out.push_str("<Filter>\n");
    for (tag, lines) in [("Include", &m.include), ("Exclude", &m.exclude)] {
        write!(out, "<{tag}>")?;
        for line in lines.lines().filter(|s| !s.is_empty()) {
            write!(out, "<Item>{}</Item>", escape(line))?;
        }
        writeln!(out, "</{tag}>")?;
    }
    for (tag, limit) in [("SizeMin", m.min), ("SizeMax", m.max)] {
        let (unit, value) = limit.map_or(("None", 0), |n| ("Byte", n));
        writeln!(out, r#"<{tag} Unit="{unit}">{value}</{tag}>"#)?;
    }
    let (unit, days) = match m.time {
        Some(Period::Today) => ("Today", 0),
        Some(Period::Month) => ("Month", 0),
        Some(Period::Year) => ("Year", 0),
        Some(Period::Days(n)) => ("x-days", n),
        None => ("None", 0),
    };
    writeln!(out, r#"<TimeSpan Type="{unit}">{days}</TimeSpan>"#)?;
    out.push_str("</Filter>\n");
    Ok(())
}

// norm_filter.h applies the global mask and the pair mask together.
// Factor a common layer out of merged jobs if both slots then suffice.
fn export_masks(job: &Job) -> Result<(Masks, Vec<Option<Masks>>)> {
    job.validate_mask_layers()?;
    let (global, extra) = filters(job)?;
    let layers = |i: usize| {
        let local = &job.pairs[i].local;
        local
            .masks
            .iter()
            .chain(&local.extra_masks)
            .chain(extra.iter())
    };
    // Include expressions and time windows are independent intersections.
    // Two pairs can share one of them while having entirely different
    // exclusions, limits, or even ordering of their original layers.
    let mut includes = vec![None];
    let mut times = vec![None];
    for index in 0..job.pairs.len() {
        for layer in layers(index) {
            let common = |matches: &dyn Fn(&Masks) -> bool| {
                (0..job.pairs.len()).all(|i| i == index || layers(i).any(matches))
            };
            if layer.include != "*"
                && !includes.contains(&Some(&layer.include))
                && common(&|other| Masks::covers(&layer.include, &other.include))
            {
                includes.push(Some(&layer.include));
            }
            if let Some(bound) = &layer.time
                && !times.contains(&layer.time)
                && common(&|other| other.time.as_ref().is_some_and(|t| bound.covers(t)))
            {
                times.push(layer.time.clone());
            }
        }
    }
    for expand in [false, true] {
        for &include in &includes {
            for time in &times {
                let mut base = global.clone();
                if !base.export_intersection(
                    &Masks {
                        include: include.cloned().unwrap_or_else(|| "*".into()),
                        time: time.clone(),
                        ..Default::default()
                    },
                    expand,
                ) {
                    continue;
                }
                let locals = (0..job.pairs.len())
                    .map(|i| {
                        let mut merged = Masks {
                            include: "*".into(),
                            ..Default::default()
                        };
                        let mut ordered = layers(i).collect::<Vec<_>>();
                        if expand {
                            // Narrow an explicit list first so two earlier globs
                            // never need to generate their full product.
                            ordered.sort_by_key(|m| !crate::model::mask::literal_files(&m.include));
                        }
                        for mask in ordered {
                            let mut item = mask.clone();
                            // Remove supersets before folding. Two incomparable
                            // unions can both be implied by a later, narrower layer.
                            if Masks::covers(&item.include, &base.include)
                                || layers(i).any(|other| {
                                    Masks::covers(&item.include, &other.include)
                                        && !Masks::covers(&other.include, &item.include)
                                })
                            {
                                item.include = "*".into();
                            }
                            if let Some(bound) = &item.time
                                && (base.time.as_ref().is_some_and(|t| bound.covers(t))
                                    || layers(i)
                                        .filter_map(|m| m.time.as_ref())
                                        .any(|t| bound.covers(t) && !t.covers(bound)))
                            {
                                item.time = None;
                            }
                            if !merged.export_intersection(&item, expand) {
                                return None;
                            }
                        }
                        let empty = merged.include == "*"
                            && merged.exclude.is_empty()
                            && merged.min.is_none()
                            && merged.max.is_none()
                            && merged.time.is_none();
                        Some((!empty).then_some(merged))
                    })
                    .collect::<Option<Vec<_>>>();
                if let Some(locals) = locals {
                    return Ok((base, locals));
                }
            }
        }
    }
    bail!("合并后的多层过滤条件无法无损写入全局和分组过滤器，请导出 JSON")
}

pub fn document(job: &Job, batch: bool) -> Result<String> {
    let (global, locals) = export_masks(job)?;
    let ty = if batch { "BATCH" } else { "GUI" };
    let mut out = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<FreeFileSync XmlType=\"{ty}\" XmlFormat=\"23\">\n"
    );
    let note = job.migration.as_ref().map_or("", |m| m.notes.as_str());
    writeln!(out, "<Notes>{}</Notes>", escape(note))?;
    comparison(
        &mut out,
        job.compare,
        job.shift_minutes,
        &job.additional_shifts,
        job.links,
    )?;
    synchronize(&mut out, job.mode, job.custom, job.changes, &job.protection)?;
    masks(&mut out, &global)?;
    out.push_str("<FolderPairs>\n");
    for (i, pair) in job.pairs.iter().enumerate() {
        let local = &pair.local;
        out.push_str("<Pair>\n");
        for (side, (tag, path)) in [("Left", &pair.left), ("Right", &pair.right)]
            .into_iter()
            .enumerate()
        {
            if crate::engine::remote::is_remote(path)
                && let Ok(addr) = crate::engine::remote::Address::parse(path)
            {
                ensure!(
                    addr.protocol != crate::engine::remote::Protocol::Peer,
                    "第 {} 组使用了设备联机（peer://）路径，FreeFileSync 不支持，请导出任务（JSON）",
                    i + 1
                );
            }
            ensure!(
                (!path.is_empty() || job.browse_only())
                    && path.trim() == path
                    && (!path.contains(['\n', '\r', '|']) && !path.contains("://")
                        || crate::engine::remote::is_remote(path)
                            && crate::engine::remote::Address::parse(path).is_ok_and(|addr| {
                                addr.protocol != crate::engine::remote::Protocol::Peer
                                    && !addr.shortcuts
                                    && !addr.documents
                            })),
                "第 {} 组的目录不适合导出",
                i + 1
            );
            let workers = if local.io.workers > 0 {
                local.io.workers
            } else {
                local.io.device_workers[side]
            };
            let threads = if workers > 0 {
                format!(r#" Threads="{workers}""#)
            } else {
                String::new()
            };
            writeln!(out, "<{tag}{threads}>{}</{tag}>", escape(path))?;
        }
        if local.compare.is_some()
            || local.links.is_some()
            || local.shift_minutes.is_some()
            || !local.additional_shifts.is_empty()
        {
            let (shift, extra) =
                if local.shift_minutes.is_some() || !local.additional_shifts.is_empty() {
                    (
                        local.shift_minutes.unwrap_or(job.shift_minutes),
                        &local.additional_shifts,
                    )
                } else {
                    (job.shift_minutes, &job.additional_shifts)
                };
            comparison(&mut out, job.compare_for(i), shift, extra, job.links_for(i))?;
        }
        if local.mode.is_some()
            || local.custom.is_some()
            || local.changes.is_some()
            || local.protection.is_some()
        {
            synchronize(
                &mut out,
                job.mode_for(i),
                local.custom.unwrap_or(job.custom),
                local.changes.unwrap_or(job.changes),
                job.protection_for(i),
            )?;
        }
        if let Some(filter) = &locals[i] {
            masks(&mut out, filter)?;
        }
        out.push_str("</Pair>\n");
    }
    out.push_str("</FolderPairs>\n");
    writeln!(
        out,
        r#"<Errors Ignore="{}" Retry="{}" Delay="{}"/>"#,
        job.continue_on_error, job.retry_count, job.retry_delay
    )?;
    let folder = &job.log.folder;
    ensure!(
        !folder.contains("://") && !folder.contains(['|', '\r', '\n']),
        "日志路径无法导出"
    );
    writeln!(
        out,
        r#"<PostSyncCommand Condition="Completion"/><LogFolder>{}</LogFolder><EmailNotification Condition="Always"/>"#,
        escape(folder)
    )?;
    let view = if job
        .view
        .actions
        .unwrap_or_else(|| job.migration.as_ref().is_some_and(|m| m.action_view))
    {
        "Action"
    } else {
        "Difference"
    };
    writeln!(out, "\n<GridViewType>{view}</GridViewType>")?;
    if batch {
        let err_dialog = match job.batch.error_dialog {
            crate::model::BatchErrorDialog::Show => "Show",
            crate::model::BatchErrorDialog::Cancel => "Cancel",
        };
        let post_action = match job.batch.post_action {
            crate::model::PostSyncPower::Sleep => "Sleep",
            crate::model::PostSyncPower::Shutdown => "Shutdown",
            crate::model::PostSyncPower::None | crate::model::PostSyncPower::Exit => "None",
        };
        write!(
            out,
            r#"<Batch><ProgressDialog Minimized="{}" AutoClose="{}"/><ErrorDialog>{err_dialog}</ErrorDialog><PostSyncAction>{post_action}</PostSyncAction></Batch>"#,
            job.batch.minimized, job.batch.auto_close
        )?;
    }
    out.push_str("\n</FreeFileSync>\n");
    ensure!(out.len() <= 16 * 1024 * 1024, "导出的配置文件超过 16 MB");
    super::parse(&out, "export").context("导出配置回读失败")?;
    Ok(out)
}

// RealTimeSync/config.cpp serializes only these three fields in format 2.
// Writing a command is explicit and independent of normal job export.
pub fn save_realtime(options: &MonitorOptions, line: &str, path: &Path) -> Result<()> {
    ensure!(
        path.extension()
            .is_some_and(|v| v.eq_ignore_ascii_case("ffs_real")),
        "请使用 .ffs_real 扩展名"
    );
    ensure!(
        !line.trim().is_empty() && !options.directories.is_empty(),
        "请填写命令和监视目录"
    );
    let mut xml = String::from(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<FreeFileSync XmlType=\"REAL\" XmlFormat=\"2\">\n<Directories>\n",
    );
    for dir in &options.directories {
        ensure!(
            !dir.trim().is_empty() && !dir.contains('|') && !crate::engine::remote::is_remote(dir),
            "请选择本地监视目录"
        );
        let path = crate::paths::absolute_phrase(Path::new(dir.trim()))?;
        writeln!(xml, "<Item>{}</Item>", escape(&path))?;
    }
    writeln!(
        xml,
        "</Directories>\n<Delay>{}</Delay>\n<Commandline>{}</Commandline>\n</FreeFileSync>",
        options.delay,
        escape(line.trim()).replace('\r', "&#13;")
    )?;
    ensure!(xml.len() <= 16 * 1024 * 1024, "导出的监视配置超过 16 MB");
    let doc = roxmltree::Document::parse(&xml)?;
    ensure!(
        value(doc.root_element(), "Commandline") == line.trim(),
        "监视命令无法无损写入 XML"
    );
    save_new(&xml, path)
}

pub fn save(job: &Job, path: &Path) -> Result<()> {
    let ext = path
        .extension()
        .and_then(|v| v.to_str())
        .unwrap_or_default();
    let batch = ext.eq_ignore_ascii_case("ffs_batch");
    ensure!(
        batch || ext.eq_ignore_ascii_case("ffs_gui"),
        "请使用 .ffs_gui 或 .ffs_batch 扩展名"
    );
    save_new(&document(job, batch)?, path)
}

fn save_new(xml: &str, path: &Path) -> Result<()> {
    use std::io::Write;
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(xml.as_bytes())?;
    tmp.as_file().sync_all()?;
    tmp.persist_noclobber(path)
        .context("请使用新的文件名，已有配置会保留")?;
    crate::safety::sync_parent_dir(path);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires RTS_REFERENCE pointing to RealTimeSync and a desktop session"]
    fn original_realtimesync_executes_exported_v2() {
        use std::{
            fs,
            time::{Duration, Instant},
        };
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().join("watched & ready");
        let marker = temp.path().join("started");
        let path = temp.path().join("watch.ffs_real");
        fs::create_dir(&folder).unwrap();
        let opts = MonitorOptions {
            delay: 1,
            directories: vec![folder.display().to_string()],
        };
        save_realtime(&opts, "printf 'ok' > \"$SFS_RTS_OUTPUT\"", &path).unwrap();
        let mut child = std::process::Command::new(std::env::var_os("RTS_REFERENCE").unwrap())
            .arg(&path)
            .env("HOME", temp.path())
            .env("XDG_CONFIG_HOME", temp.path().join("config"))
            .env("SFS_RTS_OUTPUT", &marker)
            .spawn()
            .unwrap();
        let start = Instant::now();
        while !marker.exists()
            && start.elapsed() < Duration::from_secs(10)
            && child.try_wait().unwrap().is_none()
        {
            std::thread::sleep(Duration::from_millis(80));
        }
        let _ = child.kill();
        child.wait().unwrap();
        assert_eq!(fs::read_to_string(marker).unwrap(), "ok");
    }

    #[test]
    fn realtime_v2_roundtrips_command_and_preserves_existing_file() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("test.ffs_real");
        let opts = MonitorOptions {
            directories: vec![
                tmp.path().join("A & B").display().to_string(),
                "%HOME%/项目".into(),
            ],
            delay: 19,
        };
        let command = "echo 'A & B' && echo <input >output";
        save_realtime(&opts, command, &path).unwrap();
        assert!(save_realtime(&opts, "echo other", &path).is_err());
        assert_eq!(
            super::super::realtime_command(&path).unwrap(),
            (opts, command.into())
        );
        assert!(Job::load(&path).is_err());
    }

    #[test]
    fn gui_and_batch_preserve_direction_filters_versions_and_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let mut job = Job {
            mode: Mode::Changes,
            links: LinkMode::Direct,
            continue_on_error: true,
            retry_count: 3,
            retry_delay: 15,
            changes: ChangeRules([
                [Direction::Skip, Direction::Right, Direction::Left],
                [Direction::Right; 3],
            ]),
            additional_shifts: vec![60, 105],
            shift_minutes: 30,
            protection: Protection {
                deletion: Deletion::Versions,
                style: Style::File,
                folder: tmp.path().display().to_string(),
                workers: 5,
                days: 30,
                min_count: 2,
                max_count: 5,
            },
            migration: Some(Migration {
                notes: "Hi & <ok>".into(),
                action_view: true,
                ..Default::default()
            }),
            ..Default::default()
        };
        job.pairs[0].left = "A & B".into();
        job.pairs[0].right = "[disk]/%Year%".into();
        job.pairs[0].local.io.workers = 3;
        let mut second = job.pairs[0].clone();
        second.local.io.workers = 0;
        second.local.io.device_workers = [2, 7];
        second.local.masks = Some(Masks {
            include: "*.txt\n*.md".into(),
            exclude: "*/目录/".into(),
            min: Some(19),
            max: Some(8000),
            time: Some(Period::Days(4)),
        });
        second.local.compare = Some(Compare::Content);
        second.local.links = Some(LinkMode::Follow);
        second.local.mode = Some(Mode::Reverse);
        job.pairs.push(second);
        for name in ["a.ffs_gui", "b.ffs_batch"] {
            let path = tmp.path().join(name);
            save(&job, &path).unwrap();
            assert!(save(&job, &path).is_err());
            let got = Job::load(&path).unwrap();
            assert_eq!(got.pairs[0].left, job.pairs[0].left);
            assert_eq!(got.pairs[0].right, job.pairs[0].right);
            assert_eq!(got.pairs[0].local.io.device_workers, [3, 3]);
            assert_eq!(got.pairs[1].local.io.device_workers, [2, 7]);
            assert_eq!(got.compare_for(1), Compare::Content);
            assert_eq!(got.links_for(0), LinkMode::Direct);
            assert_eq!(got.links_for(1), LinkMode::Follow);
            assert!(!got.allow_external_links);
            assert_eq!(got.mode_for(1), Mode::Reverse);
            assert_eq!(got.changes_for(0), job.changes_for(0));
            assert_eq!(got.additional_shifts, job.additional_shifts);
            assert_eq!(got.protection, job.protection);
            assert_eq!(got.pairs[1].local.masks, job.pairs[1].local.masks);
            assert_eq!((got.retry_count, got.retry_delay), (3, 15));
            assert!(got.continue_on_error);
            let migration = got.migration.unwrap();
            assert_eq!(migration.notes, "Hi & <ok>");
            assert!(migration.action_view);
            assert!(migration.masks.unwrap().exclude.contains(".shadowfilesync"));
        }
    }
    #[test]
    fn exports_a_shared_layer_and_redundant_unions_without_broadening() {
        let mut job = Job::default();
        job.protection.deletion = Deletion::Recycle;
        let mask = |s: &str| Masks {
            include: s.into(),
            ..Default::default()
        };
        job.pairs[0].left = "A".into();
        job.pairs[0].right = "B".into();
        job.pairs[0].local.masks = Some(mask("*.txt|*.md"));
        job.pairs[0].local.extra_masks = vec![mask("docs/*"), mask("*.txt")];
        let mut second = job.pairs[0].clone();
        second.left = "C".into();
        second.right = "D".into();
        second.local.masks = Some(mask("*.png"));
        second.local.extra_masks = vec![mask("docs/*")];
        job.pairs.push(second);
        let xml = document(&job, true).unwrap();
        let loaded = super::super::parse(&xml, "paired").unwrap();
        assert_eq!(loaded.global_filter().unwrap().include, "docs/*");
        assert_eq!(
            loaded.pairs[0].local.masks.as_ref().unwrap().include,
            "*.txt"
        );
        assert_eq!(
            loaded.pairs[1].local.masks.as_ref().unwrap().include,
            "*.png"
        );
        // Common dates and common path masks need not originate in
        // the same layer. Pair-specific limits must remain independent.
        for (i, pair) in job.pairs.iter_mut().enumerate() {
            let shared = &mut pair.local.extra_masks[0];
            shared.min = Some(100 + i as u64);
            shared.exclude = format!("omit-{i}/");
            shared.time = Some(Period::Days(9 + i as u32));
            pair.local.masks.as_mut().unwrap().time = Some(Period::Month);
        }
        let loaded = super::super::parse(&document(&job, true).unwrap(), "mixed").unwrap();
        let g = loaded.global_filter().unwrap();
        assert_eq!(g.include, "docs/*");
        assert_eq!(g.time, Some(Period::Month));
        for (i, pair) in loaded.pairs.iter().enumerate() {
            let m = pair.local.masks.as_ref().unwrap();
            assert_eq!(m.exclude, format!("omit-{i}/"));
            assert_eq!(m.min, Some(100 + i as u64));
            assert_eq!(m.time, Some(Period::Days(9 + i as u32)));
        }
        job.pairs[1].local.extra_masks = vec![mask("images/*")];
        let loaded = super::super::parse(&document(&job, true).unwrap(), "scoped").unwrap();
        assert_eq!(
            loaded.pairs[0].local.masks.as_ref().unwrap().include,
            "docs/*.txt"
        );
        assert_eq!(
            loaded.pairs[1].local.masks.as_ref().unwrap().include,
            "images/*.png"
        );
        job.pairs[1].local.extra_masks = vec![mask("*/images/?*")];
        let xml = document(&job, true).unwrap();
        let loaded = super::super::parse(&xml, "nested").unwrap();
        assert!(loaded.pairs[1].local.masks.is_some());
        // Expanding these two alternating patterns would be exponential.
        job.pairs[1].local.masks = Some(mask(&"*a".repeat(40)));
        job.pairs[1].local.extra_masks = vec![mask(&"*b".repeat(40))];
        assert!(document(&job, true).is_err());
    }
    #[test]
    fn export_folds_late_subsets_and_literal_ancestors() {
        let mut job = Job::default();
        job.protection.deletion = Deletion::Recycle;
        let mask = |s: &str, time| Masks {
            include: s.into(),
            time,
            ..Default::default()
        };
        let pair = &mut job.pairs[0];
        pair.left = "A".into();
        pair.right = "B".into();
        pair.local.masks = Some(mask("docs/*|misc/*", Some(Period::Month)));
        pair.local.extra_masks = vec![
            mask("docs/reports/|other/", Some(Period::Days(5))),
            mask(r"docs\reports\*.txt", Some(Period::Today)),
        ];
        let loaded = super::super::parse(&document(&job, true).unwrap(), "subset").unwrap();
        let m = loaded.pairs[0].local.masks.as_ref().unwrap();
        assert_eq!(m.include, r"docs\reports\*.txt");
        assert_eq!(m.time, Some(Period::Today));
        for unrelated in ["docs", "docs:", "docs-old/file", "*/docs/report", "*.txt"] {
            assert!(!Masks::covers("docs/*", unrelated));
        }
    }
    #[test]
    fn wildcard_ancestors_fold_large_layers_without_expansion() {
        assert!(Masks::covers("*/CAFÉ/*", "cafe\u{301}/sub/*.txt"));
        assert!(Masks::covers("*/logs/?*/", "one/Logs/2026/sub/*.log:"));
        assert!(Masks::covers("*/docs/|*/DOCS:", "a/docs"));
        assert!(!Masks::covers("*/docs/", "a/docs"));
        assert!(!Masks::covers("*/docs:", "a/docs/sub/*"));
        assert!(!Masks::covers("a/?/", "a/*/report"));
        assert!(!Masks::covers("logs/", "*/logs/"));
        let mut job = Job::default();
        job.protection.deletion = Deletion::Recycle;
        let mask = |include: String| Masks {
            include,
            ..Default::default()
        };
        let files = (0..5000)
            .map(|i| format!("Project/Docs/{i}/r*.txt:"))
            .collect::<Vec<_>>()
            .join("|");
        let pair = &mut job.pairs[0];
        pair.left = "L".into();
        pair.right = "R".into();
        pair.local.masks = Some(mask("*/docs/".into()));
        pair.local.extra_masks = vec![mask("pro?ect/".into()), mask(files.clone())];
        let mut second = pair.clone();
        second.left = "A".into();
        second.right = "B".into();
        second.local.masks = Some(mask("other/".into()));
        second.local.extra_masks.clear();
        job.pairs.push(second);
        let loaded = super::super::parse(&document(&job, true).unwrap(), "nested").unwrap();
        assert_eq!(loaded.pairs[0].local.masks.as_ref().unwrap().include, files);
    }

    #[test]
    fn literal_files_bound_otherwise_exponential_intersections() {
        let mut job = Job::default();
        job.protection.deletion = Deletion::Recycle;
        let mask = |include: String| Masks {
            include,
            ..Default::default()
        };
        let name = "ab".repeat(40);
        let files = (0..5000)
            .map(|i| format!("{name}/{i}.txt:"))
            .collect::<Vec<_>>();
        let pair = &mut job.pairs[0];
        pair.left = "L".into();
        pair.right = "R".into();
        pair.local.masks = Some(mask("*a".repeat(40) + "*/"));
        pair.local.extra_masks = vec![
            mask("*b".repeat(40) + "*/"),
            mask(format!(
                "{}|never/hit.txt:|{name}/extra.bin:",
                files.join("|")
            )),
            mask("*.TXT:".into()),
        ];
        let mut second = pair.clone();
        second.left = "otherL".into();
        second.right = "otherR".into();
        second.local = Default::default();
        job.pairs.push(second);
        let loaded = super::super::parse(&document(&job, true).unwrap(), "large").unwrap();
        let first = loaded.pairs[0].local.masks.as_ref().unwrap();
        assert_eq!(first.include.lines().collect::<Vec<_>>(), files);
        assert!(loaded.pairs[1].local.masks.is_none());
    }

    #[test]
    fn unrepresentable_protections_and_nested_ignores_stop_export() {
        let mut job = Job::default();
        job.pairs[0].left = "A".into();
        job.pairs[0].right = "B".into();
        job.protection.deletion = Deletion::Versions;
        assert!(document(&job, true).is_err());
        job.protection.deletion = Deletion::Recycle;
        assert!(document(&job, false).is_ok());
        job.filters.cache_tag = true;
        for batch in [false, true] {
            let error = document(&job, batch).unwrap_err().to_string();
            assert!(
                error.contains("CACHEDIR.TAG") && error.contains("JSON"),
                "{error}"
            );
        }
        job.filters.cache_tag = false;
        job.filters.ignores[0] = true;
        assert!(document(&job, true).is_err());
    }

    #[test]
    fn batch_options_round_trip_through_ffs_batch_xml() {
        let mut job = Job::default();
        job.pairs[0].left = "A".into();
        job.pairs[0].right = "B".into();
        job.protection.deletion = Deletion::Recycle;
        job.batch.minimized = false;
        job.batch.auto_close = false;
        job.batch.error_dialog = crate::model::BatchErrorDialog::Show;
        job.batch.post_action = crate::model::PostSyncPower::Sleep;
        let xml = document(&job, true).unwrap();
        let parsed = super::super::parse(&xml, "batch-test").unwrap();
        assert_eq!(parsed.batch, job.batch);
    }

    #[test]
    fn disjoint_size_bounds_round_trip_as_empty_filter() {
        let mut job = Job::default();
        job.protection.deletion = Deletion::Recycle;
        let pair = &mut job.pairs[0];
        pair.left = "A".into();
        pair.right = "B".into();
        pair.local.masks = Some(Masks {
            include: "*.txt".into(),
            min: Some(1000),
            ..Default::default()
        });
        pair.local.extra_masks = vec![Masks {
            include: "*".into(),
            max: Some(500),
            ..Default::default()
        }];
        let xml = document(&job, true).unwrap();
        let parsed = super::super::parse(&xml, "disjoint-size").unwrap();
        let mask = parsed.pairs[0].local.masks.as_ref().unwrap();
        assert_eq!(mask.include, "*");
        assert_eq!(mask.exclude, "*");
        assert_eq!((mask.min, mask.max), (None, None));
        let exclude = crate::model::mask::Expressions::compile(&mask.exclude).unwrap();
        assert!(exclude.matches("REPORT.TXT", false));
        assert!(exclude.matches("SUB", true));
    }

    #[test]
    fn freefilesync_export_rejects_peer_paths_in_pairs_and_version_folder() {
        let mut job = Job::default();
        job.protection.deletion = Deletion::Recycle;
        job.pairs[0].left = "A".into();
        job.pairs[0].right = "peer://deadbeef01234567/photos".into();
        let err = document(&job, false).unwrap_err().to_string();
        assert!(err.contains("peer://") && err.contains("JSON"), "{err}");

        job.pairs[0].right = "B".into();
        job.protection.deletion = Deletion::Versions;
        job.protection.folder = "peer://deadbeef01234567/versions".into();
        let err = document(&job, true).unwrap_err().to_string();
        assert!(err.contains("peer://") && err.contains("JSON"), "{err}");
    }
}
