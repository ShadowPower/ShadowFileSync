#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod batch;
mod command;
mod engine;
mod external;
mod i18n;
mod lock;
mod migration;
mod model;
mod paths;
mod peer;
mod post_actions;
mod post_sync;
mod run_log;
mod safety;
mod storage;
mod ui;

use anyhow::{Context, Result, ensure};
use clap::Parser;
use engine::Progress;
use model::{Compare, IGNORE_FILES, Job, Mode, Pair};
use std::{
    path::PathBuf,
    process::ExitCode,
    sync::{Arc, atomic::Ordering::Relaxed},
    time::Duration,
};

/// ShadowFileSync   本地、FTP、FTPS、SFTP、Google Drive 和 MTP 目录比较与同步
#[derive(Parser)]
#[command(version)]
struct Args {
    /// 执行受信任 .ffs_real 中的系统命令，启动及每次变化后等待配置的静默时间
    #[arg(long, exclusive = true, value_name = "FILE")]
    run_realtime_command: Option<PathBuf>,
    /// 列出本机桌面端保存的任务名称和目录对后退出
    #[arg(long, exclusive = true)]
    list_tasks: bool,
    /// 单个浏览目录、左右两个目录，或一个及以上任务文件
    #[arg(conflicts_with_all = ["job", "task"], value_name = "PATH", value_parser=command::path_parser())]
    paths: Vec<PathBuf>,
    /// JSON、.ffs_gui、.ffs_batch 或 .ffs_real 任务，可重复
    #[arg(long)]
    job: Vec<PathBuf>,
    /// 按名称运行本机桌面端已保存的任务，可重复
    #[arg(long, value_name = "NAME")]
    task: Vec<String>,
    /// 将多份配置合并为一个多组任务，保留各组独立设置
    #[arg(long, conflicts_with_all=["dir_pair","send_to"])]
    merge: bool,
    /// 指定或替换文件夹对，可重复。兼容 -DirPair
    #[arg(long,alias="dirpair",num_args=2,value_parser=command::path_parser(),value_names=["LEFT","RIGHT"])]
    dir_pair: Vec<PathBuf>,
    /// 仅在桌面打开编辑。兼容 -Edit
    #[arg(long,conflicts_with_all=["apply","batch","summary","show_excluded","json","details","log_dir","export_ffs","watch","realtime"])]
    edit: bool,
    /// 在桌面打开所选目录或文件所在目录。兼容 -SendTo
    #[arg(long,alias="sendto",num_args=1..=2,conflicts_with_all=["paths","job","task","dir_pair","apply","batch","summary","show_excluded","json","details","log_dir","export_ffs","watch","realtime"])]
    send_to: Vec<PathBuf>,
    /// 导出新的 .ffs_gui 或 .ffs_batch 文件并退出
    #[arg(long, conflicts_with_all=["apply","watch","realtime","batch","summary","show_excluded","json","details","log_dir"])]
    export_ffs: Option<PathBuf>,
    /// 只读取 FreeFileSync 全局偏好，不执行历史列表中的任务
    #[arg(long)]
    global_settings: Option<PathBuf>,
    /// 兼容 FreeFileSync 的批处理退出码，成功 0、警告 1、失败 2、取消 3
    #[arg(long,conflicts_with_all=["edit","send_to","export_ffs"])]
    ffs_exit_codes: bool,
    /// 每轮输出一行 JSON 运行摘要，可用于自动化
    #[arg(long)]
    json: bool,
    /// 在 JSON 报告中包含每项差异的方向及执行结果，启用 --json
    #[arg(long)]
    details: bool,
    /// 向指定的现有目录保存每轮日志，默认 JSON
    #[arg(long)]
    log_dir: Option<PathBuf>,
    /// 启用任务中保存的日志目录、格式和保留期限
    #[arg(long, conflicts_with_all=["log_dir","edit","send_to","export_ffs"])]
    task_log: bool,
    /// 指定日志格式，配合 --log-dir 或 --task-log 使用
    #[arg(long)]
    log_format: Option<model::LogFormat>,
    /// 仅清理本机为该任务登记的过期日志，0 表示不限
    #[arg(long)]
    log_keep_days: Option<u32>,
    /// 在终端生成预览，不启动桌面界面
    #[arg(long)]
    batch: bool,
    /// 仅预览不写入（--batch 的显式别名）
    #[arg(long, conflicts_with_all = ["apply","edit","send_to","export_ffs"])]
    dry_run: bool,
    /// 静默终端普通输出（仅保留错误和显式 --json 输出）
    #[arg(long, short = 'q', conflicts_with_all = ["edit","send_to"])]
    quiet: bool,
    /// 将比较结果导出为 CSV 文件
    #[arg(long, value_name = "FILE", conflicts_with_all=["edit","send_to","export_ffs"])]
    export_csv: Option<PathBuf>,
    /// 多任务批处理中某个任务失败后继续执行后续任务，最终仍返回失败
    #[arg(long, conflicts_with_all=["edit","send_to","export_ffs"])]
    continue_jobs: bool,
    /// 直接执行同步（默认仅预览）
    #[arg(long)]
    apply: bool,
    /// 同步结束时启动的程序及参数，不经过 Shell
    #[arg(long, requires = "apply")]
    post_command: Option<String>,
    /// 同步后命令的执行条件，默认为 completion
    #[arg(long, requires = "post_command")]
    post_when: Option<model::When>,
    /// 同步后通过配置的 SMTP 服务器发送结果摘要
    #[arg(long, requires = "apply")]
    email: Option<String>,
    /// 邮件条件，默认 always。重试后成功视为警告
    #[arg(long, requires = "email")]
    email_when: Option<model::MailCondition>,
    /// 所有任务成功后等待 30 秒再睡眠或关机，Ctrl+C 可取消
    #[arg(long,requires="apply",conflicts_with_all=["watch","realtime","edit","send_to","export_ffs"])]
    post_action: Option<post_actions::Power>,
    /// 按指定秒数循环比较，可配合 --apply 自动同步
    #[arg(long,value_parser=clap::value_parser!(u64).range(1..))]
    watch: Option<u64>,
    /// 在文件变动停止指定秒数后重新比较，配合 --apply 自动同步
    #[arg(long,conflicts_with="watch",num_args=0..=1,default_missing_value="job")]
    realtime: Option<String>,
    /// 指定触发实时监视的目录，可重复。默认监视所有同步目录
    #[arg(long, requires = "realtime")]
    watch_dir: Vec<PathBuf>,
    #[arg(long)]
    mode: Option<Mode>,
    #[arg(long)]
    compare: Option<Compare>,
    /// 时间比较容差（秒）
    #[arg(long)]
    tolerance: Option<u32>,
    /// 忽略固定时差（分钟）
    #[arg(long)]
    shift_minutes: Option<u32>,
    /// 文件内容模式逐字节比较。默认迁移任务开启，本机任务关闭
    #[arg(long, action=clap::ArgAction::Set)]
    exact_content: Option<bool>,
    /// 符号链接的处理方式，覆盖各组设置
    #[arg(long, conflicts_with = "direct_links")]
    links: Option<model::LinkMode>,
    /// 允许 Follow 访问同步目录外的目标，包括写入
    #[arg(long)]
    allow_external_links: bool,
    /// 复制符号链接本身，不跟随链接
    #[arg(long,action=clap::ArgAction::Set)]
    direct_links: Option<bool>,
    /// 追加包含模式，可重复
    #[arg(long, allow_hyphen_values = true)]
    include: Vec<String>,
    /// 追加排除模式，可重复
    #[arg(long, allow_hyphen_values = true)]
    exclude: Vec<String>,
    #[command(flatten)]
    ffs_filters: command::FfsFilters,
    /// 启用内置忽略文件格式，可重复
    #[arg(long, value_parser = clap::builder::PossibleValuesParser::new(
        IGNORE_FILES.iter().map(|&(name, _)| name).chain(["CACHEDIR.TAG"])
    ))]
    ignore_file: Vec<String>,
    /// 排除带有效 CACHEDIR.TAG 签名的目录及其内容
    #[arg(long, alias = "exclude-cachedir-tag")]
    exclude_cache_tag: bool,
    /// 按目录名排除应用、Web、Python 和编译缓存
    #[arg(long)]
    exclude_caches: bool,
    /// 默认移到系统回收站。不支持回收站的目标会警告并永久删除旧文件。指定版本选项可启用历史版本。
    #[arg(long)]
    deletion: Option<model::Deletion>,
    /// 自定义存档目录，首次存档时可创建
    #[arg(long)]
    versions_dir: Option<String>,
    #[arg(long)]
    version_style: Option<model::Style>,
    #[arg(long)]
    keep_days: Option<u32>,
    #[arg(long)]
    keep_min: Option<u32>,
    #[arg(long)]
    keep_max: Option<u32>,
    /// 写入后再校验内容
    #[arg(long)]
    verify: bool,
    /// 同步写入期间在目标目录创建 sync.ffs_lock 锁文件（默认开启）
    #[arg(long, action=clap::ArgAction::Set)]
    lock_directories: Option<bool>,
    /// Windows 上遇到锁定的源文件时尝试使用卷影复制（需要相应权限）
    #[arg(long,action=clap::ArgAction::Set)]
    copy_locked: Option<bool>,
    /// 降低扫描和传输线程的调度优先级
    #[arg(long,action=clap::ArgAction::Set)]
    background_priority: Option<bool>,
    /// 复制所有者、组和访问权限，可能需要额外的系统权限
    #[arg(long,action=clap::ArgAction::Set)]
    copy_permissions: Option<bool>,
    /// 同时复制 Windows 审计规则，需要复制权限及系统安全访问权
    #[arg(long,action=clap::ArgAction::Set)]
    copy_audit: Option<bool>,
    /// 复制扩展属性（Linux 的 user.*、macOS 扩展属性和 Windows NTFS EA）
    #[arg(long,action=clap::ArgAction::Set)]
    copy_xattrs: Option<bool>,
    /// 目录创建、读取、预检或暂存失败时继续其他独立复制，最终仍报告失败
    #[arg(long,action=clap::ArgAction::Set)]
    continue_on_error: Option<bool>,
    /// 自动同步时跳过未解决的冲突，执行其余操作并报告警告
    #[arg(long, action=clap::ArgAction::Set)]
    skip_conflicts: Option<bool>,
    /// 自动同步时，新增和删除合计至少 10 项且超过该组半数时停止，纯单向首次复制除外
    #[arg(long, action=clap::ArgAction::Set)]
    stop_on_difference: Option<bool>,
    /// 读取、创建目录和暂存时遇到临时错误的最大重试次数
    #[arg(long)]
    retry: Option<u32>,
    /// 两次尝试间隔的秒数
    #[arg(long)]
    retry_delay: Option<u32>,
    /// 文件并发数，0 为自动
    #[arg(long,value_parser=clap::value_parser!(u8).range(0..=32))]
    workers: Option<u8>,
    /// 单路缓冲大小，0 为自动，最小 64 KiB
    #[arg(long,value_parser=clap::value_parser!(u32).range(0..=16384))]
    buffer_kib: Option<u32>,
    #[arg(long)]
    left_drive: Option<storage::Medium>,
    #[arg(long)]
    right_drive: Option<storage::Medium>,
    #[arg(long)]
    disks: Option<storage::Relation>,
    /// 对每个临时文件单独刷盘，禁用 Linux 小文件批量刷盘
    #[arg(long)]
    per_file_flush: bool,
    /// 禁用内核复制，强制使用用户态缓冲区
    #[arg(long)]
    buffered: bool,
    /// 首次比较是否使用两侧匹配的 FreeFileSync 历史
    #[arg(long,action=clap::ArgAction::Set)]
    ffs_history: Option<bool>,
    /// 在两侧读写配对的 FreeFileSync 历史，要求两侧可写
    #[arg(long,action=clap::ArgAction::Set,conflicts_with="ffs_history")]
    portable_history: Option<bool>,
    /// 关闭移动与改名识别
    #[arg(long)]
    no_moves: bool,
    /// 列出过滤掉的路径及原因
    #[arg(long)]
    show_excluded: bool,
    /// 仅输出统计和 I/O 策略
    #[arg(long)]
    summary: bool,
}

#[cfg(all(windows, not(debug_assertions)))]
fn attach_parent_console() {
    use windows_sys::Win32::{
        Foundation::{HANDLE, INVALID_HANDLE_VALUE},
        Storage::FileSystem::{FILE_TYPE_UNKNOWN, GetFileType},
        System::Console::{
            ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_ERROR_HANDLE,
            STD_OUTPUT_HANDLE, SetStdHandle,
        },
    };
    if std::env::args_os().len() <= 1 {
        return;
    }
    // SAFETY: Win32 console handle queries/attachment using constant standard
    // handle IDs and `ATTACH_PARENT_PROCESS`. Already-redirected handles are
    // preserved so piped CLI invocations keep writing to their pipes/files.
    unsafe {
        let is_unattached = |h: HANDLE| {
            h.is_null() || h == INVALID_HANDLE_VALUE || GetFileType(h) == FILE_TYPE_UNKNOWN
        };
        let orig_out = GetStdHandle(STD_OUTPUT_HANDLE);
        let orig_err = GetStdHandle(STD_ERROR_HANDLE);
        let out_missing = is_unattached(orig_out);
        let err_missing = is_unattached(orig_err);
        if (out_missing || err_missing) && AttachConsole(ATTACH_PARENT_PROCESS) != 0 {
            if !out_missing {
                SetStdHandle(STD_OUTPUT_HANDLE, orig_out);
            }
            if !err_missing {
                SetStdHandle(STD_ERROR_HANDLE, orig_err);
            }
        }
    }
}

fn main() -> ExitCode {
    // glibc otherwise raises the mmap threshold after freeing a large scan,
    // stranding subsequent result buffers in different worker arenas.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    if std::env::var_os("MALLOC_MMAP_THRESHOLD_").is_none()
        && !std::env::var_os("GLIBC_TUNABLES")
            .is_some_and(|v| v.to_string_lossy().contains("glibc.malloc.mmap_threshold="))
    {
        // SAFETY: process startup, before any application worker threads.
        unsafe {
            libc::mallopt(libc::M_MMAP_THRESHOLD, 128 * 1024);
        }
    }
    #[cfg(all(windows, not(debug_assertions)))]
    attach_parent_console();
    let args = command::arguments();
    let compatibility = args.ffs_exit_codes;
    let progress = Arc::new(Progress::default());
    match execute(args, &progress) {
        Ok(warnings) => ExitCode::from(u8::from(compatibility && warnings)),
        Err(error) => {
            eprintln!("错误：{error:#}");
            if !compatibility {
                ExitCode::FAILURE
            } else if progress.cancel.load(Relaxed) || batch::is_stopped_on_difference(&error) {
                ExitCode::from(3)
            } else {
                ExitCode::from(2)
            }
        }
    }
}

fn execute(mut args: Args, progress: &Arc<Progress>) -> Result<bool> {
    args.json |= args.details;
    ensure!(
        args.log_dir.is_some()
            || args.task_log
            || (args.log_format.is_none() && args.log_keep_days.is_none()),
        "请用 --log-dir 指定日志目录或使用 --task-log"
    );
    let data = model::data_dir()?;
    if args.list_tasks {
        let settings = model::Settings::load(&data.join("tasks.json"))?;
        for entry in &settings.jobs {
            println!("{}\t{} 组", entry.job.name, entry.job.pairs.len());
            for (i, pair) in entry.job.pairs.iter().enumerate() {
                println!("  [{}] {}  <->  {}", i + 1, pair.left, pair.right);
            }
        }
        return Ok(false);
    }
    if let Some(path) = args.run_realtime_command {
        let (monitor, line) = migration::realtime_command(&path)?;
        let stop = progress.clone();
        ctrlc::set_handler(move || stop.cancel.store(true, Relaxed))?;
        eprintln!("正在监视文件变化，按 Ctrl+C 退出");
        engine::watch::Monitor::command_watch(monitor, &line, &data, progress, |error| {
            if let Some(message) = error {
                eprintln!("{message}");
            }
        })?;
        return Ok(false);
    }
    let batch = args.batch_mode();
    let (mut jobs, history) = args.load_tasks(&data)?;
    let masks = args.ffs_filters.masks()?;
    let protection = args.deletion.is_some()
        || args.versions_dir.is_some()
        || args.version_style.is_some()
        || args.keep_days.is_some()
        || args.keep_min.is_some()
        || args.keep_max.is_some();
    ensure!(
        !jobs.is_empty()
            || !(batch
                || args.export_ffs.is_some()
                || protection
                || args.continue_on_error.is_some()
                || args.skip_conflicts.is_some()
                || args.stop_on_difference.is_some()
                || args.retry.is_some()
                || args.retry_delay.is_some()
                || args.verify
                || args.lock_directories.is_some()
                || args.copy_locked.is_some()
                || args.background_priority.is_some()
                || args.copy_permissions.is_some()
                || args.copy_audit.is_some()
                || args.copy_xattrs.is_some()
                || args.ffs_history.is_some()
                || args.portable_history.is_some()
                || args.no_moves
                || args.per_file_flush
                || args.buffered
                || args.disks.is_some()
                || args.workers.is_some()
                || args.buffer_kib.is_some()
                || args.left_drive.is_some()
                || args.right_drive.is_some()
                || args.direct_links.is_some()
                || args.links.is_some()
                || args.allow_external_links
                || args.mode.is_some()
                || args.compare.is_some()
                || args.tolerance.is_some()
                || args.shift_minutes.is_some()
                || args.exact_content.is_some()
                || masks.is_some()
                || args.exclude_caches
                || args.exclude_cache_tag
                || !args.include.is_empty()
                || !args.exclude.is_empty()
                || !args.ignore_file.is_empty()),
        "请指定左右路径、--job 或 --task"
    );
    for job in &mut jobs {
        if batch {
            job.log.enabled = args.task_log || args.log_dir.is_some();
            if let Some(dir) = &args.log_dir {
                ensure!(!dir.as_os_str().is_empty(), "日志目录不能为空");
                job.log = model::LogOptions {
                    enabled: true,
                    folder: paths::absolute_phrase(dir)?,
                    ..Default::default()
                };
            }
            job.log.format = args.log_format.unwrap_or(job.log.format);
            job.log.keep_days = args.log_keep_days.unwrap_or(job.log.keep_days);
        }
        if !args.watch_dir.is_empty() {
            job.monitor.directories.clear();
            for path in &args.watch_dir {
                ensure!(!path.as_os_str().is_empty(), "监视目录不能为空");
                let folder = paths::absolute_phrase(path)?;
                if !job.monitor.directories.contains(&folder) {
                    job.monitor.directories.push(folder);
                }
            }
        }
        if let Some(m) = args.mode {
            job.mode = m;
            for p in &mut job.pairs {
                p.local.mode = None;
                p.local.custom = None;
                p.local.changes = None;
            }
        }
        job.allow_external_links |= args.allow_external_links;
        if let Some(mode) = args.links.or_else(|| args.direct_links.map(Into::into)) {
            job.links = mode;
            for pair in &mut job.pairs {
                pair.local.links = None;
            }
        }
        if let Some(exact) = args.exact_content {
            job.exact_content = exact;
        }
        if let Some(c) = args.compare {
            job.compare = c;
            for p in &mut job.pairs {
                p.local.compare = None
            }
        }
        if let Some(tolerance) = args.tolerance {
            job.tolerance = tolerance;
        }
        if let Some(shift) = args.shift_minutes {
            job.shift_minutes = shift;
            job.additional_shifts.clear();
            for p in &mut job.pairs {
                p.local.shift_minutes = None;
                p.local.additional_shifts.clear();
            }
        }
        if protection {
            for rule in std::iter::once(&mut job.protection).chain(
                job.pairs
                    .iter_mut()
                    .filter_map(|r| r.local.protection.as_mut()),
            ) {
                rule.deletion = args.deletion.unwrap_or(model::Deletion::Versions);
                if let Some(folder) = &args.versions_dir {
                    rule.folder.clone_from(folder)
                }
                if let Some(style) = args.version_style {
                    rule.style = style
                }
                if let Some(days) = args.keep_days {
                    rule.days = days
                }
                if let Some(min) = args.keep_min {
                    rule.min_count = min
                }
                if let Some(max) = args.keep_max {
                    rule.max_count = max
                }
                rule.validate()?;
            }
        }
        if let Some(read) = args.ffs_history {
            job.read_ffs_history = read;
            job.portable_history = false;
        }
        if let Some(enabled) = args.portable_history {
            job.portable_history = enabled;
        }
        job.detect_moves &= !args.no_moves;
        job.verify |= args.verify;
        if let Some(value) = args.copy_locked {
            anyhow::ensure!(!value || cfg!(windows), "卷影复制仅适用于 Windows");
            job.copy_locked = value;
        }
        if let Some(value) = args.background_priority {
            job.background_priority = value;
        }
        if let Some(value) = args.copy_permissions {
            job.metadata.permissions = value;
            if !value {
                job.metadata.audit = false;
            }
        }
        if let Some(value) = args.copy_audit {
            ensure!(
                !value || job.metadata.permissions,
                "复制 Windows 审计规则需要先启用 --copy-permissions true"
            );
            job.metadata.audit = value;
        }
        if let Some(value) = args.copy_xattrs {
            job.metadata.xattrs = value;
        }
        if let Some(value) = args.continue_on_error {
            job.continue_on_error = value;
        }
        if let Some(value) = args.stop_on_difference {
            job.stop_on_difference = value;
        }
        if let Some(value) = args.lock_directories {
            job.lock_directories = value;
        }
        if let Some(value) = args.skip_conflicts {
            job.skip_conflicts = value;
        }
        if let Some(n) = args.retry {
            job.retry_count = n;
        }
        if let Some(n) = args.retry_delay {
            job.retry_delay = n;
        }
        for pair in &mut job.pairs {
            let io = &mut pair.local.io;
            if let Some(workers) = args.workers {
                io.workers = workers
            }
            if let Some(size) = args.buffer_kib {
                io.buffer_kib = size
            }
            if let Some(kind) = args.left_drive {
                io.left = kind
            }
            if let Some(kind) = args.right_drive {
                io.right = kind
            }
            if let Some(relation) = args.disks {
                io.relation = relation
            }
            io.buffered_only |= args.buffered;
            io.per_file_flush |= args.per_file_flush;
        }
        if let Some(filter) = &masks {
            if job.global_filter().is_none() {
                job.inherited_filter = Some(filter.clone());
            } else {
                for pair in &mut job.pairs {
                    pair.local.extra_masks.push(filter.clone());
                }
            }
        }
        job.filters.cache_tag |= args.exclude_cache_tag;
        if args.exclude_caches {
            job.filters.groups[..5].fill(true)
        }
        for s in &args.include {
            job.filters.include.push('\n');
            job.filters.include.push_str(s)
        }
        for s in &args.exclude {
            job.filters.exclude.push('\n');
            job.filters.exclude.push_str(s)
        }
        for name in &args.ignore_file {
            if name == "CACHEDIR.TAG" {
                job.filters.cache_tag = true;
            } else if let Some(i) = IGNORE_FILES.iter().position(|&(file, _)| file == name) {
                job.filters.ignores[i] = true;
            }
        }
    }
    if let Some(path) = args.export_ffs {
        let job = jobs.first().context("请指定任务")?;
        migration::export::save(job, &path)?;
        if !args.quiet {
            println!(
                "已导出 {}。{}",
                path.display(),
                migration::export::notice(job)
            );
        }
        return Ok(false);
    }
    if !batch {
        return ui::run(data, jobs, history).map(|_| false);
    }
    progress.set_track_active(false);
    let stop = progress.clone();
    let runner = std::thread::current();
    ctrlc::set_handler(move || {
        stop.cancel.store(true, Relaxed);
        runner.unpark();
    })
    .context("无法注册取消处理程序")?;
    let mut warnings = false;
    for job in &jobs {
        if let Some(m) = &job.migration {
            for note in &m.warnings {
                eprintln!("迁移提示（{}）：{note}", job.name)
            }
        }
        if jobs.len() > 1 {
            engine::validate_filters(&job.filters)?;
            for i in 0..job.pairs.len() {
                job.protection_for(i).validate()?;
            }
        }
    }
    let mut monitor = if let Some(text) = args.realtime {
        let job = &jobs[0];
        let seconds = if text == "job" {
            job.monitor.delay
        } else {
            text.parse::<u32>()?
        };
        Some(engine::watch::Monitor::start(
            job,
            &data,
            Duration::from_secs(seconds.into()),
            progress,
        )?)
    } else {
        None
    };
    let mut watch_guard = if args.watch.is_some() {
        Some(engine::watch::Guard::start(&jobs, progress)?)
    } else {
        None
    };
    if let Ok(settings) = model::Settings::load(&data.join("tasks.json")) {
        post_actions::set_smtp_config(settings.smtp);
    }
    let post = model::PostSync {
        mail_enabled: args.email.is_some(),
        recipient: args.email.unwrap_or_default(),
        mail_when: args.email_when.unwrap_or_default(),
        enabled: args.post_command.is_some(),
        command: args.post_command.unwrap_or_default(),
        when: args.post_when.unwrap_or_default(),
    };
    post.validate()?;
    let run = batch::Options {
        post,
        apply: args.apply,
        summary: args.summary,
        quiet: args.quiet,
        export_csv: args.export_csv.clone(),
        show_excluded: args.show_excluded,
        json: args.json,
        details: args.details,
    };
    let mut first_error: Option<anyhow::Error> = None;
    loop {
        let at = if let Some(w) = &mut monitor {
            w.pass_time()
        } else if let Some(g) = &mut watch_guard {
            g.pass_time()
        } else {
            chrono::Local::now()
        };
        for (i, job) in jobs.iter().enumerate() {
            if jobs.len() > 1 && !args.json && !args.quiet {
                println!("任务 {}/{}  {}", i + 1, jobs.len(), job.name);
            }
            let rechecking = monitor.as_ref().is_some_and(|w| w.watches_synced_root(job))
                && progress.done.load(Relaxed) > 0;
            progress.start_pass();
            ensure!(!progress.cancel.load(Relaxed), "操作已取消");
            let session = monitor
                .as_mut()
                .map(engine::watch::Session::Monitor)
                .or_else(|| {
                    watch_guard
                        .as_mut()
                        .map(|g| engine::watch::Session::Watch(g, i))
                });
            let step = run.execute(job, &jobs, &data, progress, at, session, rechecking);
            match step {
                Ok(w) => warnings |= w,
                Err(err) if progress.cancel.load(Relaxed) => return Err(err),
                Err(err) if args.watch.is_some() => {
                    eprintln!("本轮任务「{}」失败（将在下一轮重试）：{err:#}", job.name);
                    if !args.continue_jobs {
                        break;
                    }
                }
                Err(err) if args.continue_jobs && jobs.len() > 1 => {
                    eprintln!("任务「{}」失败，继续执行其余任务：{err:#}", job.name);
                    if first_error.is_none()
                        || (first_error
                            .as_ref()
                            .is_some_and(batch::is_stopped_on_difference)
                            && !batch::is_stopped_on_difference(&err))
                    {
                        first_error = Some(err);
                    }
                }
                Err(err) => return Err(err),
            }
        }
        // CLI monitors discard the entire plan, including all path strings,
        // before sleeping. This is later than the desktop's preview cleanup.
        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        if monitor.is_some() || args.watch.is_some() {
            engine::release_scan_memory();
        }
        if let Some(watch) = &mut monitor {
            // Unlike the desktop, batch mode has no post-write comparison.
            // Keep coalesced notifications, including edits made during sync.
            if !args.quiet {
                eprintln!("正在监视文件变化，按 Ctrl+C 退出");
            }
            watch.wait(progress)?;
        } else if let Some(interval) = args.watch {
            let start = std::time::Instant::now();
            let interval = Duration::from_secs(interval);
            while start.elapsed() < interval {
                ensure!(!progress.cancel.load(Relaxed), "操作已取消");
                std::thread::park_timeout(
                    interval
                        .saturating_sub(start.elapsed())
                        .min(Duration::from_secs(3600)),
                );
            }
        } else {
            break;
        }
    }
    if let Some(err) = first_error {
        return Err(err);
    }
    if let Some(power) = args.post_action
        && !jobs.is_empty()
    {
        if warnings {
            eprintln!(
                "由于存在警告（例如跳过冲突、目录差异过大或清理警告），已跳过同步后电源操作。"
            );
        } else {
            power.finish(progress)?;
        }
    }
    Ok(warnings)
}
