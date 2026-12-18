//! Normalize the legacy spelling only before the end-of-options marker.
//! Keep OS strings intact until the path conversion shared with the GUI.
use super::*;
use anyhow::bail;
use std::{ffi::OsString, path::Path};

pub fn arguments() -> Args {
    let mut literal = false;
    Args::parse_from(std::env::args_os().enumerate().map(|(index, arg)| {
        if index == 0 || literal {
            return arg;
        }
        if arg == "--" {
            literal = true;
        }
        for (from, to) in [
            ("-dirpair", "--dir-pair"),
            ("-edit", "--edit"),
            ("-sendto", "--send-to"),
            ("-help", "--help"),
            ("-?", "--help"),
        ] {
            if arg.eq_ignore_ascii_case(from) {
                return OsString::from(to);
            }
        }
        arg
    }))
}

pub fn path_parser() -> impl clap::builder::TypedValueParser<Value = PathBuf> {
    use clap::builder::{OsStringValueParser, TypedValueParser};
    OsStringValueParser::new().map(PathBuf::from)
}

fn pair(left: &Path, right: &Path) -> Result<Pair> {
    ensure!(
        !left.as_os_str().is_empty() || !right.as_os_str().is_empty(),
        "文件夹路径不能为空"
    );
    let phrase = |p: &Path| {
        if p.as_os_str().is_empty() {
            Ok(String::new())
        } else {
            paths::absolute_phrase(p)
        }
    };
    Ok(Pair {
        left: phrase(left)?,
        right: phrase(right)?,
        local: Default::default(),
    })
}
fn sent_folder(path: &Path) -> Result<String> {
    let absolute = std::path::absolute(path)?;
    let folder = if absolute.is_file() {
        absolute.parent().context("无法确定文件所在目录")?
    } else {
        &absolute
    };
    paths::absolute_phrase(folder)
}

fn looks_like_task_file(path: &Path) -> bool {
    if path.is_dir() || engine::remote::is_path(path) {
        return false;
    }
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            ext.eq_ignore_ascii_case("ffs_gui")
                || ext.eq_ignore_ascii_case("ffs_batch")
                || ext.eq_ignore_ascii_case("ffs_real")
                || ext.eq_ignore_ascii_case("json")
                || ext.eq_ignore_ascii_case("xml")
        })
}

impl Args {
    pub fn batch_mode(&self) -> bool {
        self.batch
            || self.dry_run
            || self.continue_jobs
            || self.ffs_exit_codes
            || self.json
            || self.log_dir.is_some()
            || self.task_log
            || self.apply
            || self.watch.is_some()
            || self.realtime.is_some()
            || self.show_excluded
            || self.summary
            || self.export_csv.is_some()
            || self.quiet
    }

    pub fn load_tasks(&self, data: &Path) -> Result<(Vec<Job>, Option<PathBuf>)> {
        let mut overrides = self
            .dir_pair
            .as_chunks::<2>()
            .0
            .iter()
            .map(|paths| pair(&paths[0], &paths[1]))
            .collect::<Result<Vec<_>>>()?;
        let mut files = self.job.as_slice();
        if !self.send_to.is_empty() {
            let left = sent_folder(&self.send_to[0])?;
            let mut right = self
                .send_to
                .get(1)
                .map(|s| sent_folder(s))
                .transpose()?
                .unwrap_or_default();
            if left == right {
                right.clear();
            }
            overrides.push(Pair {
                left,
                right,
                local: Default::default(),
            });
        } else if let [path] = self.paths.as_slice()
            && (path.is_dir() || engine::remote::is_path(path))
            && overrides.is_empty()
        {
            overrides.push(pair(path, Path::new(""))?);
        } else if let [left, right] = self.paths.as_slice()
            && !left.is_file()
            && !right.is_file()
            && !looks_like_task_file(left)
            && !looks_like_task_file(right)
            && overrides.is_empty()
        {
            overrides.push(pair(left, right)?);
        } else if !self.paths.is_empty() {
            files = &self.paths;
        }
        let mut history = self.global_settings.clone();
        let mut jobs = Vec::new();
        if !self.task.is_empty() {
            let settings = model::Settings::load(&data.join("tasks.json"))?;
            for name in &self.task {
                let mut found = settings.jobs.iter().filter(|entry| entry.job.name == *name);
                let first = found
                    .next()
                    .with_context(|| format!("找不到已保存的桌面任务：{name}"))?;
                ensure!(
                    found.next().is_none(),
                    "存在多个名为「{name}」的桌面任务，请先在桌面端区分名称或导出任务文件"
                );
                jobs.push(first.job.clone());
            }
        }
        for file in files {
            if file
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("xml"))
            {
                ensure!(history.is_none(), "只能指定一份 GlobalSettings.xml");
                history = Some(file.clone());
            } else {
                ensure!(
                    file.is_file(),
                    "未找到任务文件 {}，比较文件夹时请同时指定左右路径",
                    file.display()
                );
                match Job::load(file) {
                    Ok(job) => jobs.push(job),
                    Err(_)
                        if !self.batch_mode()
                            && !self.merge
                            && self.export_ffs.is_none()
                            && overrides.is_empty()
                            && history.is_none()
                            && files.len() == 1
                            && file
                                .extension()
                                .is_some_and(|ext| ext.eq_ignore_ascii_case("ffs_real"))
                            && migration::realtime_command(file).is_ok() =>
                    {
                        // A standalone command opens the review sheet. Never
                        // turn a file association into an execution request.
                        return Ok((Vec::new(), Some(file.clone())));
                    }
                    Err(e) => {
                        return Err(e).with_context(|| format!("无法加载任务 {}", file.display()));
                    }
                }
            }
        }
        if !overrides.is_empty() {
            ensure!(jobs.len() <= 1, "-DirPair 只能用于一个任务");
            if let Some(job) = jobs.first_mut() {
                ensure!(
                    job.pairs.iter().all(|p| !p.local.has_rules()),
                    "原任务含文件夹对局部规则，不能直接替换目录。请在桌面端编辑对应路径"
                );
                ensure!(
                    job.monitor.directories.is_empty(),
                    "原任务含独立监视目录，请在桌面端一并修改"
                );
                if job.pairs.iter().any(|p| p.local.io != Default::default()) {
                    eprintln!(
                        "目录已替换，原设备参数已重置。可用 --workers 和 --buffer-kib 重新指定。"
                    );
                }
                job.pairs = overrides;
            } else {
                jobs.push(Job {
                    name: "命令行任务".into(),
                    pairs: overrides,
                    ..Default::default()
                });
            }
        }
        if let Some(path) = history.as_ref() {
            if jobs.is_empty() {
                ensure!(
                    !self.batch_mode() && self.export_ffs.is_none(),
                    "只指定全局配置不会运行历史任务，请同时指定要执行的任务"
                );
            } else {
                // Alternate settings accompany explicit jobs. Never load
                // or execute other tasks referenced by a history entry.
                let defaults = crate::migration::recent(path)?.defaults;
                for job in &mut jobs {
                    defaults.apply(job);
                }
                history = None;
            }
        }
        if self.merge {
            jobs = vec![Job::merge(&jobs)?];
        } else if jobs.len() > 1
            && (self.realtime.is_some() || self.export_ffs.is_some() || self.export_csv.is_some())
        {
            bail!("实时监视或导出时仅可指定一个任务，可用 --merge 合并多份配置");
        }
        Ok((jobs, history))
    }
}

#[derive(clap::Args)]
pub struct FfsFilters {
    /// FreeFileSync 包含规则，可重复。与现有配置取交集
    #[arg(long, value_name = "MASK")]
    ffs_include: Vec<String>,
    /// FreeFileSync 排除规则，可重复
    #[arg(long, value_name = "MASK")]
    ffs_exclude: Vec<String>,
    /// FreeFileSync 文件大小下限（字节）
    #[arg(long)]
    ffs_min_bytes: Option<u64>,
    /// FreeFileSync 文件大小上限（字节）
    #[arg(long)]
    ffs_max_bytes: Option<u64>,
    /// FreeFileSync 修改日期，按当地午夜计算
    #[arg(long, value_name = "today|month|year|DAYS", value_parser = parse_period)]
    ffs_time_span: Option<model::Period>,
}

fn parse_period(text: &str) -> Result<model::Period> {
    use model::Period;
    Ok(match text {
        "today" => Period::Today,
        "month" => Period::Month,
        "year" => Period::Year,
        days => Period::Days(days.parse().context("日期应为 today、month、year 或天数")?),
    })
}

impl FfsFilters {
    pub fn masks(&self) -> Result<Option<model::Masks>> {
        if self.ffs_include.is_empty()
            && self.ffs_exclude.is_empty()
            && self.ffs_min_bytes.is_none()
            && self.ffs_max_bytes.is_none()
            && self.ffs_time_span.is_none()
        {
            return Ok(None);
        }
        ensure!(
            self.ffs_include
                .iter()
                .chain(&self.ffs_exclude)
                .all(|s| model::mask::valid_pattern(s)),
            "FreeFileSync 路径规则不能为空"
        );
        ensure!(
            self.ffs_min_bytes.unwrap_or(0) <= self.ffs_max_bytes.unwrap_or(u64::MAX),
            "大小下限超过上限"
        );
        Ok(Some(model::Masks {
            include: if self.ffs_include.is_empty() {
                "*".into()
            } else {
                self.ffs_include.join("\n")
            },
            exclude: self.ffs_exclude.join("\n"),
            min: self.ffs_min_bytes,
            max: self.ffs_max_bytes,
            time: self.ffs_time_span.clone(),
        }))
    }
}
