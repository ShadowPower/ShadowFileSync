mod autosave;
mod copy_to;
mod dialogs;
mod external;
#[cfg(target_os = "macos")]
mod finder;
mod fonts;
mod help;
mod history;
mod import;
mod logs;
mod manual;
mod meter;
mod monitor;
mod notifications;
mod overview;
mod path_display;
mod peer;
mod remote;
mod remote_browser;
mod results;
mod rules;
mod screens;
mod settings;
mod shortcuts;
use path_display::{
    error_text, message_text, path_input, path_label, path_text, short_folder_label,
};
use settings::Page;
use shortcuts::Cmd;
#[cfg(any(windows, target_os = "macos"))]
mod taskbar;
mod tasks;
mod tray;
mod view_filters;
mod workspace;

use crate::engine::{self, Action, Diff, Plan, Progress, Totals};
use crate::i18n::{tf, tr, tr_str};
use crate::model::*;
use crate::safety::MutexExt;

use anyhow::Result;
use cpui::{App, Appearance, Color, FileDialog, IconName as I, Key, Options, Response, Theme, Ui};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, atomic::Ordering::Relaxed, mpsc},
    time::{Duration, Instant},
};

impl ColorMode {
    fn appearance(self) -> Appearance {
        match self {
            Self::System => Appearance::System,
            Self::Light => Appearance::Light,
            Self::Dark => Appearance::Dark,
        }
    }
    fn title(self) -> &'static str {
        match self {
            Self::System => tr("跟随系统"),
            Self::Light => tr("浅色"),
            Self::Dark => tr("深色"),
        }
    }
}
fn theme(dark: bool) -> Theme {
    let mut t = if dark { Theme::dark() } else { Theme::light() }
        .with_base_color(cpui::BaseColor::Slate)
        .with_accent(Color::hex(if dark { 0x83b7ff } else { 0x1266ce }))
        .with_font_size(fonts::body_size())
        .with_radius(4);
    t.control_height = 29.;
    t.control_height_sm = 24.;
    t.control_height_lg = 32.;
    if dark {
        t.background = Color::hex(0x202328);
        t.border_strong = Color::hex(0x505761);
        t.secondary = Color::hex(0x303e53);
        t.secondary_foreground = t.accent;
        t.surface = t.background;
        t.muted = Color::hex(0x2b2f35);
        t.border = Color::hex(0x3c414a);
        t.muted_foreground = Color::hex(0xadb6c3);
    } else {
        t.background = Color::hex(0xffffff);
        t.surface = t.background;
        t.foreground = Color::hex(0x232b37);
        t.muted = Color::hex(0xf3f5f8);
        t.muted_foreground = Color::hex(0x606d7e);
        t.border = Color::hex(0xd8dde4);
        t.border_strong = Color::hex(0xbfc7d2);
        t.secondary = Color::hex(0xe3efff);
        t.secondary_foreground = t.accent;
    }
    t
}
fn policy_summary(p: &crate::storage::Policy) -> String {
    use crate::storage::Relation;
    let relation = match p.relation {
        Relation::Auto => tr("盘关系未知"),
        Relation::Shared => tr("同盘"),
        Relation::Separate => tr("跨盘"),
    };
    let mode = if p.manual { tr("手动") } else { tr("自动") };
    let concurrency = tf("{0} {1} 路", &[&mode, &p.workers]);
    format!(
        "{} ↔ {}   {relation}   {concurrency}   {} KiB",
        tr(p.left.label()),
        tr(p.right.label()),
        p.buffer / 1024
    )
}
fn green(t: Theme) -> Color {
    Color::hex(if t.is_dark() { 0x42d8be } else { 0x07816f })
}
fn orange(t: Theme) -> Color {
    Color::hex(if t.is_dark() { 0xffc475 } else { 0xb96409 })
}
fn bg(t: Theme) -> Color {
    Color::hex(if t.is_dark() { 0x26292f } else { 0xeff2f6 })
}
fn line(ui: &mut Ui<'_>) {
    let color = ui.theme().border;
    ui.row().h(1).w_fill().bg(color);
}
// Keep modal geometry stable from the first frame. Only the sheet's
// transition is disabled, so scrolling and controls retain their motion.
fn sheet(ui: &mut Ui<'_>, key: &str, title: &str, width: u32, body: impl FnOnce(&mut Ui<'_>)) {
    if !ui.is_dialog_open(key) {
        return;
    }
    let theme = ui.theme();
    let mut panel = theme;
    panel.scrim = Color::hex(0x091934).alpha(if theme.is_dark() { 0.55 } else { 0.28 });
    panel.motion = 0.;
    if ui.window_size().1 < 700. {
        panel.spacing = 5.;
    }
    ui.with_theme(panel, |ui| {
        ui.sheet(key)
            .title(tr_str(title))
            .size(width as f32)
            .children(|ui| {
                ui.with_theme(theme, body);
            });
    });
}

fn icon_btn(ui: &mut Ui<'_>, icon: I, tip: &str) -> Response {
    let tip = tr_str(tip);
    ui.button(tip.as_ref())
        .small()
        .ghost()
        .icon(icon)
        .icon_only()
        .tooltip(tip.as_ref())
        .response()
}
fn bytes(n: u64) -> String {
    let mut size = n as f64;
    for unit in ["B", "KB", "MB", "GB", "TB"] {
        if size < 1024. || unit == "TB" {
            return if unit == "B" {
                format!("{n} B")
            } else {
                format!("{size:.1} {unit}")
            };
        }
        size /= 1024.;
    }
    unreachable!()
}

enum Outcome {
    CommandStopped(Result<()>),
    CommandNotice(Option<String>),
    Results(Option<(Plan, Totals)>, Option<PathBuf>),
    Restored(Option<PathBuf>),
    RunFinished(RunInfo, Option<PathBuf>),
    Copied(Plan, Result<Totals>, bool),
    Included(Plan, Result<Vec<usize>>),
    Edited(Plan, &'static str, u64, Result<()>),
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum BgAction {
    Stay,
    Focus,
    Closing,
}
fn restore_summary_path(paths: Vec<PathBuf>) -> Option<PathBuf> {
    if paths.is_empty() {
        return None;
    }
    if paths.len() == 1 {
        paths.into_iter().next()
    } else {
        paths[0]
            .ancestors()
            .find(|parent| paths.iter().all(|path| path.starts_with(parent)))
            .map(Path::to_owned)
            .or_else(|| Some(paths[0].clone()))
    }
}
struct Work {
    meter: meter::Meter,
    live: bool,
    progress: Arc<Progress>,
    receiver: mpsc::Receiver<Result<Outcome>>,
    start: Instant,
    syncing: bool,
}
fn sync_summary(w: &Work, time: f32) -> String {
    tf(
        "同步完成   {0} 项   {1} 秒",
        &[&w.progress.done.load(Relaxed), &format_args!("{:.2}", time)],
    )
}
fn collect_background(tasks: &mut Vec<mpsc::Receiver<Result<String>>>) -> Vec<Result<String>> {
    let mut results = Vec::new();
    tasks.retain(|rx| {
        match rx.try_recv() {
            Ok(result) => results.push(result),
            Err(mpsc::TryRecvError::Empty) => return true,
            Err(mpsc::TryRecvError::Disconnected) => {
                results.push(Err(anyhow::anyhow!(tr("后台线程意外结束"))))
            }
        }
        false
    });
    results
}

#[test]
fn background_disconnect_reports_once_and_keeps_pending_tasks() {
    let (tx, pending) = mpsc::channel();
    let mut tasks = vec![mpsc::channel().1, pending];
    let results = collect_background(&mut tasks);
    assert_eq!(results.len(), 1);
    assert!(results[0].is_err());
    assert_eq!(tasks.len(), 1);
    tx.send(Ok(String::from("done"))).unwrap();
    assert_eq!(collect_background(&mut tasks)[0].as_ref().unwrap(), "done");
    assert!(tasks.is_empty());
}

const APP_TITLE: &str = concat!("ShadowFileSync ", env!("SFS_BUILD_VERSION"));

type CsvWriter = Box<dyn FnOnce(PathBuf) -> Result<()> + Send>;
fn window_options(title: &str, icon: &cpui::Bitmap) -> Options {
    Options::new(title)
        .icon(icon.clone())
        .app_id("io.shadowfilesync.ShadowFileSync")
}

struct Desktop {
    window_icon: cpui::Bitmap,
    tray: tray::Controller,
    #[cfg(any(windows, target_os = "macos"))]
    indicator: taskbar::Status,
    #[cfg(windows)]
    main_hwnd: Option<isize>,
    #[cfg(windows)]
    settings_hwnd: Option<isize>,
    bg_ticker: Option<mpsc::Sender<()>>,
    deferred: Option<Result<Outcome>>,
    scale: u16,
    pending_alert: std::sync::Weak<engine::FileIssue>,
    latest: crate::run_log::latest::Reader,
    external_cache: crate::external::ViewCache,
    editors: Vec<mpsc::Receiver<Result<usize>>>,
    editor_close_notice: bool,
    pending_plan_reset: bool,
    connection: remote::Editor,
    peer: crate::peer::PeerManager,
    peer_ui: peer::PeerUi,
    peer_browser: remote_browser::RemoteBrowser,
    monitor_apply: bool,
    monitor_minimize: bool,
    monitor_dir_pick: Option<(u64, usize)>,
    monitor_pick_gen: u64,
    sync_post_action: crate::model::PostSyncPower,
    sync_minimize: bool,
    power_countdown: Option<(crate::model::PostSyncPower, Instant)>,
    open_power_countdown: bool,
    pending_toasts: Vec<(String, bool)>,
    pending_dir_pick: std::collections::HashMap<&'static str, (usize, usize)>,
    pending_export_job: Option<Job>,
    pending_ffs_job: Option<Job>,
    pending_csv: Option<CsvWriter>,
    pending_group_archive_pair: Option<usize>,
    command_watch: monitor::CommandWatch,
    log_filter: logs::LogFilter,
    settings: Settings,
    data: PathBuf,
    work: Option<Work>,
    plan: Option<Plan>,
    results: results::View,
    exclusions: results::Exclusions,
    status: String,
    status_error: bool,
    error: String,
    exit_message: String,
    error_queue: std::collections::VecDeque<String>,
    quit_after_cancel: bool,
    pending_exit_confirm: bool,
    pending_discard_settings: bool,
    pending_exit_notice: bool,
    exit_error: Option<String>,
    bg_tasks: Vec<mpsc::Receiver<Result<String>>>,
    autosave: autosave::Autosave,
    draft: Job,
    tab: Page,
    name: String,
    editing_task: Option<usize>,
    report_for: Option<usize>,
    deleting_task: Option<usize>,
    deleted_task: Option<(usize, StoredJob)>,
    task_draft: TaskInfo,
    task_list: tasks::TaskList,
    sidebar: bool,
    show_all_pairs: bool,
    pair: usize,
    incoming: import::Incoming,
    history: history::Browser,
    smtp_password: String,
    smtp_test_to: String,
    app_draft_name: String,
    app_draft_cmd: String,
    key_editor: shortcuts::Editor,
    guide: help::Guide,
}
impl Desktop {
    pub(super) fn clear_settings_transient(&mut self) {
        #[cfg(windows)]
        {
            self.settings_hwnd = None;
        }
        self.connection = Default::default();
        self.smtp_password.clear();
        self.pending_group_archive_pair = None;
        self.pending_discard_settings = false;
    }

    pub(super) fn execute_power_action(&mut self, action: crate::model::PostSyncPower) {
        let label = match action {
            crate::model::PostSyncPower::Sleep => tr("睡眠"),
            crate::model::PostSyncPower::Shutdown => tr("关机"),
            _ => return,
        };
        if self.work.is_some() || !self.bg_tasks.is_empty() || !self.editors.is_empty() {
            self.error_queue
                .push_back(tf("仍有任务或文件编辑未完成，已取消系统{0}", &[&label]));
            return;
        }
        if let Err(e) = self.flush_settings() {
            self.error_queue
                .push_back(tf("保存失败：{0}", &[&format_args!("{e:#}")]));
            return;
        }
        let power = match action {
            crate::model::PostSyncPower::Sleep => crate::post_actions::Power::Sleep,
            crate::model::PostSyncPower::Shutdown => crate::post_actions::Power::Shutdown,
            _ => return,
        };
        self.spawn_bg(move || {
            power.execute_now()?;
            Ok(tf("已触发系统{0}", &[&label]))
        });
    }

    pub(super) fn clear_sync_options(&mut self) {
        self.sync_post_action = crate::model::PostSyncPower::None;
        self.sync_minimize = false;
    }

    pub(super) fn request_sync(&mut self, ui: &mut Ui<'_>) {
        let Some(plan) = &self.plan else {
            return;
        };
        let s = self.results.totals;
        let creating = plan.new_roots().next().is_some();
        let has_warnings = self
            .results
            .plan_warnings
            .get_or_init(|| plan.warnings())
            .count()
            != 0;
        let has_external = plan.job.allow_external_links
            && !self
                .results
                .external_dirs
                .get_or_init(|| {
                    plan.external_writes()
                        .into_iter()
                        .map(|p| path_text(p).into_owned())
                        .collect()
                })
                .is_empty();
        let must_confirm = self.settings.confirm.sync
            || self.job().any_permanent()
            || has_warnings
            || has_external
            || creating
            || self.results.scoped.is_some()
            || self.results.hidden_actions() > 0
            || s.count == 0;
        self.clear_sync_options();
        if must_confirm {
            ui.open_dialog("confirm");
        } else {
            self.start(true);
        }
    }

    fn has_job(&self) -> bool {
        !self.settings.jobs.is_empty()
    }
    fn missing_path(&self) -> Option<(usize, bool)> {
        if self.job().browse_only() {
            return None;
        }
        let pairs = &self.job().pairs;
        (self.pair..pairs.len()).chain(0..self.pair).find_map(|i| {
            let pair = &pairs[i];
            let left = pair.left.trim().is_empty();
            (left || pair.right.trim().is_empty()).then_some((i, left))
        })
    }
    fn job(&self) -> &Job {
        // Closed dialog animations can still read the view after the last task is gone.
        static EMPTY: std::sync::LazyLock<Job> = std::sync::LazyLock::new(Job::default);
        self.settings
            .jobs
            .get(self.settings.selected)
            .map(|stored| &stored.job)
            .unwrap_or(&EMPTY)
    }
    fn edit(&mut self) -> &mut Job {
        &mut self.settings.jobs[self.settings.selected].job
    }
    fn set_color(&mut self, ui: &mut Ui<'_>, mode: ColorMode) {
        self.settings.follow_system = mode == ColorMode::System;
        self.settings.dark = mode == ColorMode::Dark;
        ui.set_appearance(mode.appearance());
        self.changed();
    }
    fn changed(&mut self) {
        self.task_list.day = None;
        self.autosave.changed();
    }
    fn save(&mut self) -> Result<()> {
        self.autosave
            .flush(&self.settings, &self.data.join("tasks.json"), true)
    }
    fn flush_settings(&mut self) -> Result<()> {
        self.autosave
            .flush(&self.settings, &self.data.join("tasks.json"), false)
    }
    fn spawn_bg(&mut self, task: impl FnOnce() -> Result<String> + Send + 'static) {
        let (tx, rx) = mpsc::channel();
        self.bg_tasks.push(rx);
        let _ = std::thread::Builder::new()
            .name("ui-io".into())
            .spawn(move || {
                let _ = tx.send(task());
            });
    }
    fn reset(&mut self) {
        self.plan = None;
        self.pending_plan_reset = false;
        self.results = results::View::default();
        self.exclusions = Default::default();
        self.status = "就绪".into();
        self.status_error = false;
    }
    fn log(&mut self, message: String, result: RunResult) {
        self.status = message.clone();
        self.status_error = result == RunResult::Error;
        let rec = Record {
            time: chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
            job: if self.has_job() {
                self.job().name.clone()
            } else if self.work.as_ref().is_some_and(|w| w.live) {
                tr("命令监视").into()
            } else {
                "ShadowFileSync".into()
            },
            message,
            error: self.status_error,
            result: Some(result),
        };
        self.settings.records.insert(0, rec);
        self.settings.records.truncate(200);
        self.changed();
    }
    fn fail(&mut self, ui: &mut Ui<'_>, message: String) {
        notifications::play(&self.settings.sounds[2]);
        self.log(message.clone(), RunResult::Error);
        if ui.is_dialog_open("error") && !self.error.is_empty() && self.error != message {
            self.error_queue.push_back(message);
        } else {
            self.error = message;
            ui.open_dialog("error");
        }
    }
    fn select(&mut self, index: usize) {
        self.settings.selected = index;
        self.pair = 0;
        self.clear_sync_options();
        self.reset();
        self.changed();
    }
    fn insert_job(&mut self, job: Job) {
        self.settings.jobs.push(StoredJob {
            job,
            info: TaskInfo::default(),
        });
        self.select(self.settings.jobs.len() - 1);
    }
    fn post(&self) -> PostSync {
        self.settings
            .jobs
            .get(self.settings.selected)
            .map(|stored| stored.info.post.clone())
            .unwrap_or_default()
    }
    fn start(&mut self, syncing: bool) {
        if !syncing
            && self.work.is_none()
            && self.has_job()
            && let Some((index, editor)) = remote::Editor::prompt(self.job())
        {
            self.pair = index;
            self.connection = editor;
            return;
        }
        self.launch(syncing, None);
    }
    fn launch(&mut self, syncing: bool, restore: Option<(Vec<engine::versions::Version>, bool)>) {
        if self.work.is_some() || !self.has_job() {
            return;
        }
        let (restore_items, recompare) = match restore {
            Some((items, recompare)) => (Some(items), recompare),
            None => (None, true),
        };
        let post = self.post();
        let recompare_after_sync = self.settings.recompare_after_sync;
        let job = self.job().clone();
        let data = self.data.clone();
        let old = if syncing {
            self.plan.take().filter(|plan| plan.job == job)
        } else {
            if recompare || restore_items.is_some() {
                self.plan = None;
                self.results.release_plan_memory();
                self.results.totals = Default::default();
            }
            None
        };
        if syncing && old.is_none() {
            self.reset();
            self.error_queue
                .push_back(tr("比较结果已过期，请重新比较后再同步").into());
            return;
        }
        if syncing {
            self.results.release_plan_memory();
        }
        self.status = if restore_items.is_some() {
            tr("正在恢复")
        } else if syncing {
            tr("正在同步")
        } else {
            tr("正在比较")
        }
        .into();
        let progress = Arc::new(Progress::default());
        if let Some(items) = &restore_items {
            self.results.totals = Totals {
                count: items.len(),
                bytes: items.iter().map(engine::versions::Version::size).sum(),
                ..Default::default()
            };
            progress.set_phase(engine::Phase::Transferring);
        }
        let p = progress.clone();
        let (tx, receiver) = mpsc::sync_channel(16);
        self.work = Some(Work {
            meter: Default::default(),
            live: false,
            progress,
            receiver,
            start: Instant::now(),
            syncing,
        });
        std::thread::spawn(move || {
            let result = (|| {
                p.enable_questions();
                if let Some(plan) = old {
                    return tasks::manual_sync(plan, &p, &tx, &post, recompare_after_sync);
                }
                let paths = restore_items
                    .map(|v| engine::versions::Version::restore_batch(&v, &data, &p))
                    .transpose()?;
                if !recompare {
                    return Ok(Outcome::Restored(paths.and_then(restore_summary_path)));
                }
                if paths.is_some() {
                    p.start_recheck();
                }
                let mut plan = engine::compare(job, &data, &p)?;
                let path = paths.and_then(|paths| {
                    plan.protect_recovery(&paths);
                    restore_summary_path(paths)
                });
                let totals = Totals::calculate(&plan.rows);
                Ok(Outcome::Results(Some((plan, totals)), path))
            })();
            let _ = tx.send(result);
        });
    }
    fn track_window(&mut self, ui: &mut Ui<'_>) {
        let scale = (ui.scale_factor() * 100.).round() as u16;
        let window = &mut self.settings.window;
        let maximized = ui.window_maximized();
        if self.scale != scale {
            let restored = self.scale == 0 && !maximized && screens::restore(ui, window, scale);
            // cpui applies position and size before maximizing the window.
            let maximize = self.scale == 0 && window.maximized && !maximized;
            if maximize {
                ui.set_window_maximized(true);
            }
            self.scale = scale;
            if let Some(plan) = &self.plan {
                self.results.prefs.tree = plan.job.tree_at(scale);
                self.results.prefs.columns = plan.job.columns_at(scale);
                self.results.refilter(plan);
            }
            if restored || maximize {
                return;
            }
            if !maximized && window.sizes.contains_key(&scale) {
                let [w, h] = window.size(scale);
                let (width, height) = ui.window_monitor().map_or((w as f32, h as f32), |m| {
                    (
                        (w as f32).min(m.work_area.w.max(960.)),
                        (h as f32).min(m.work_area.h.max(620.)),
                    )
                });
                ui.set_window_size(width, height);
                return;
            }
        }
        let (w, h) = ui.window_size();
        let size = [w.round() as u32, h.round() as u32];
        let resized = !maximized && w >= 960. && h >= 620. && window.size(scale) != size;
        let position = ui
            .window_position()
            .filter(|_| !maximized && w >= 960. && h >= 620.)
            .map(|(x, y)| [x.round() as i32, y.round() as i32]);
        let moved = position.is_some_and(|pos| window.positions.get(&scale) != Some(&pos));
        if resized
            || moved
            || window.maximized != maximized
            || (window.scale != scale && !window.sizes.is_empty())
        {
            if !maximized && w >= 960. && h >= 620. {
                window.sizes.insert(scale, size);
                if let Some(pos) = position {
                    window.positions.insert(scale, pos);
                }
            }
            window.scale = scale;
            window.maximized = maximized;
            self.changed();
        }
    }
    fn record_run(&mut self, run: RunInfo, report: Option<PathBuf>) {
        if run.result == RunResult::Success {
            notifications::play(&self.settings.sounds[1]);
        }
        self.log_filter.invalidate_disk_reports();
        let info = &mut self.settings.jobs[self.settings.selected].info;
        info.last = Some(run);
        info.report = report;
        self.changed();
    }
    fn accept_results(
        &mut self,
        w: &Work,
        preview: Option<(Plan, Totals)>,
        restored: Option<PathBuf>,
        time: f32,
    ) -> bool {
        let Some((plan, totals)) = preview else {
            self.reset();
            let errors = w.progress.file_errors.lock_ok().len();
            let warnings = w.progress.warning_count();
            let streams = w.progress.omitted_streams.lock_ok();
            let cleanup = w.progress.cleanup_warnings.lock_ok();
            let mut status = if let Some(warning) = cleanup.first() {
                warning.clone()
            } else if !streams.is_empty() {
                tf(
                    "ReFS 未保留 {0} 个备用数据流，包括 {1}",
                    &[&streams.len(), &streams[0]],
                )
            } else {
                let mut text = sync_summary(w, time);
                text.push_str(tr("（未重新比较）"));
                if errors > 0 || warnings > 0 {
                    text.push_str("   ");
                    text.push_str(&tf("{0} 项错误，{1} 项警告", &[&errors, &warnings]));
                }
                text
            };
            if (!cleanup.is_empty() || !streams.is_empty()) && errors > 0 {
                status.push_str("   ");
                status.push_str(&tf("{0} 项错误，{1} 项警告", &[&errors, &warnings]));
            }
            let result = if errors > 0 || !cleanup.is_empty() || !streams.is_empty() {
                RunResult::Error
            } else if warnings > 0 {
                RunResult::Warning
            } else {
                RunResult::Success
            };
            drop((streams, cleanup));
            self.log_results(w, status, result);
            return false;
        };
        if !w.live || self.plan.is_none() {
            if !self.settings.disable_history {
                for pair in plan.job.pairs.iter().take(20).rev() {
                    self.settings.folders.remember(0, &pair.left);
                    self.settings.folders.remember(1, &pair.right);
                }
            }
            self.results = results::View::for_scan(&plan.job);
            self.results.prefs = plan.job.view;
            self.results.prefs.tree = plan.job.tree_at(self.scale);
            self.results.prefs.columns = plan.job.columns_at(self.scale);
            self.results.actions = plan
                .job
                .view
                .actions
                .unwrap_or_else(|| plan.job.migration.as_ref().is_some_and(|m| m.action_view));
        }
        self.results.prepare_plan(totals, plan.rows.len());
        let rechecked = w.syncing && !w.live;
        let unresolved = if rechecked || (w.live && self.monitor_apply) {
            self.results.totals.conflicts
        } else {
            0
        };
        let conflicts = w.live && unresolved > 0 && !plan.job.skip_conflicts;
        let recheck_conflicts = rechecked && unresolved > 0;
        let difference = w.live && self.monitor_apply && plan.stop_for_difference();
        if conflicts || difference || recheck_conflicts {
            notifications::play(&self.settings.sounds[2]);
        } else if !w.live && !w.syncing && restored.is_none() {
            notifications::play(&self.settings.sounds[0]);
        }
        let streams = w.progress.omitted_streams.lock_ok();
        let cleanup = w.progress.cleanup_warnings.lock_ok();
        let identity = w.progress.identity_warnings.lock_ok();
        let scan_errors = plan.scan_errors();
        let status = if let Some(warning) = cleanup.first() {
            warning.clone()
        } else if !streams.is_empty() {
            tf(
                "ReFS 未保留 {0} 个备用数据流，包括 {1}",
                &[&streams.len(), &streams[0]],
            )
        } else if scan_errors > 0 {
            tf(
                "比较未完整完成：{0} 项读取失败（已暂停删除与更名）",
                &[&scan_errors],
            )
        } else if difference {
            tr("两侧文件夹差异过大，自动同步已暂停，请检查路径与方向").into()
        } else if recheck_conflicts {
            tf("同步后重新比较发现 {0} 项冲突，请检查", &[&unresolved])
        } else if conflicts {
            tr("检测到文件冲突，自动同步已暂停").into()
        } else if unresolved > 0 {
            tf("已跳过 {0} 项冲突，继续监视", &[&unresolved])
        } else if w.live
            && let Some(warning) = identity.first()
        {
            warning.clone()
        } else if w.live {
            tf(
                "{0}   最近检查 {1}   {2} 项",
                &[
                    &if self.monitor_apply {
                        tr("自动同步中")
                    } else {
                        tr("实时监视中")
                    },
                    &chrono::Local::now().format("%H:%M:%S"),
                    &plan.rows.len(),
                ],
            )
        } else if let Some(path) = restored {
            tf("已恢复至 {0}", &[&path_text(&path)])
        } else if w.syncing {
            sync_summary(w, time)
        } else {
            tf(
                "比较完成   {0} 项   已排除 {1} 项   {2} 秒",
                &[
                    &plan.rows.len(),
                    &plan.excluded.len(),
                    &format_args!("{:.2}", time),
                ],
            )
        };
        self.plan = Some(plan);
        let result = if conflicts
            || difference
            || !cleanup.is_empty()
            || !streams.is_empty()
            || scan_errors > 0
        {
            RunResult::Error
        } else if unresolved > 0 || (w.live && !identity.is_empty()) {
            RunResult::Warning
        } else {
            RunResult::Success
        };
        self.log_results(w, status, result);
        conflicts || difference || recheck_conflicts
    }
    fn log_results(&mut self, w: &Work, status: String, result: RunResult) {
        let retries = w.progress.retries.load(Relaxed);
        let details = if w.syncing {
            tf(
                "{0}   传输 {1}   内核复制 {2}   重试 {3} 次",
                &[
                    &status,
                    &bytes(w.progress.bytes.load(Relaxed)),
                    &bytes(w.progress.native_bytes.load(Relaxed)),
                    &retries,
                ],
            )
        } else if retries > 0 {
            tf("{0}   重试 {1} 次", &[&status, &retries])
        } else {
            status.clone()
        };
        self.log(details, result);
        self.status = status;
    }
    fn report_manual_result(&mut self, ui: &mut Ui<'_>, p: &Progress, mut message: String) {
        let streams = p.omitted_streams.lock_ok();
        let cleanup = p.cleanup_warnings.lock_ok();
        if streams.is_empty() && cleanup.is_empty() {
            ui.toast(&message).success();
            self.log(message, RunResult::Success);
            return;
        }
        if !streams.is_empty() {
            message = tf(
                "{0}，ReFS 未保留 {1} 个备用数据流，包括 {2}",
                &[&message, &streams.len(), &streams[0]],
            );
        }
        if let Some(warning) = cleanup.first() {
            message.push('\n');
            message.push_str(warning);
        }
        ui.toast(message_text(&message));
        self.log(message, RunResult::Error);
    }

    fn poll(&mut self, ui: &mut Ui<'_>) {
        if let Some(w) = &self.work {
            if let Some(issue) = w.progress.file_issue()
                && !self.pending_alert.ptr_eq(&Arc::downgrade(&issue))
            {
                notifications::play(&self.settings.sounds[2]);
                self.pending_alert = Arc::downgrade(&issue);
            }
            let Some(result) = self.deferred.take().or_else(|| w.receive()) else {
                ui.request_repaint_after(Duration::from_millis(if w.live { 180 } else { 70 }));
                return;
            };
            let w = self.work.take().unwrap();
            let time = w.start.elapsed().as_secs_f32();
            match result {
                Ok(Outcome::CommandNotice(error)) => {
                    if let Some(message) = error {
                        notifications::play(&self.settings.sounds[2]);
                        ui.toast(message_text(&message)).danger();
                        self.log(message, RunResult::Error);
                    } else {
                        self.status = tr("命令监视已恢复，等待目录变动").into();
                    }
                    self.work = Some(w);
                    ui.request_repaint();
                }
                Ok(Outcome::CommandStopped(result)) => {
                    // This watcher is independent of the current sync job.
                    // Stopping it must not trigger a comparison or post action.
                    self.reset();
                    match result {
                        Err(e) if !w.progress.cancel.load(Relaxed) => {
                            self.fail(ui, format!("{e:#}"))
                        }
                        _ => self.log(
                            tf(
                                "已停止命令监视，已执行 {0} 次",
                                &[&w.progress.done.load(Relaxed)],
                            ),
                            RunResult::Success,
                        ),
                    }
                }
                Ok(Outcome::RunFinished(run, report)) => {
                    self.record_run(run, report);
                    self.work = Some(w);
                    ui.request_repaint();
                }
                Ok(Outcome::Included(plan, result)) => {
                    self.exclusions = Default::default();
                    match result {
                        Ok(ids) => {
                            let count = ids.len();
                            self.show_included(&plan, ids);
                            let msg = tf(
                                "已纳入 {0} 项，请在列表中勾选操作（重新比较可恢复任务过滤）",
                                &[&count],
                            );
                            ui.toast(&msg).success();
                            self.log(msg, RunResult::Success);
                        }
                        Err(_) if w.progress.cancel.load(Relaxed) => {
                            self.log(tr("已取消纳入").into(), RunResult::Stopped)
                        }
                        Err(e) => self.fail(
                            ui,
                            tf(
                                "未纳入所选项目，原计划已保留\n{0}",
                                &[&format_args!("{:#}", e)],
                            ),
                        ),
                    }
                    self.plan = Some(plan);
                }
                Ok(Outcome::Edited(plan, label, done, result)) => {
                    self.results.editor = Default::default();
                    self.results.scope = None;
                    self.results.refresh(&plan);
                    self.plan = Some(plan);
                    match result {
                        Ok(()) => {
                            let message = tf(
                                "{0}完成，共 {1} 项（已重新比较，已取消全部勾选）",
                                &[&label, &done],
                            );
                            self.report_manual_result(ui, &w.progress, message);
                        }
                        Err(e) => self.fail(
                            ui,
                            tf(
                                "{0}未完成，已完成 {1} 项，已重新比较\n{2}",
                                &[&label, &done, &format_args!("{:#}", e)],
                            ),
                        ),
                    }
                }
                Ok(Outcome::Copied(plan, result, refreshed)) => {
                    if refreshed {
                        self.results.editor = Default::default();
                        self.results.scope = None;
                        self.results.refresh(&plan);
                    } else {
                        self.results.totals = Totals::calculate(&plan.rows);
                    }
                    self.plan = Some(plan);
                    match result {
                        Ok(total) => {
                            self.settings.copy_to = self
                                .results
                                .copy_to
                                .preferences(self.settings.disable_history);
                            if !self.settings.disable_history {
                                self.settings
                                    .folders
                                    .remember(2, self.results.copy_to.destination());
                            }
                            let mut message = tf(
                                "复制完成   {0} 项   {1}   {2} 秒",
                                &[
                                    &total.count,
                                    &bytes(total.bytes),
                                    &format_args!("{:.2}", time),
                                ],
                            );
                            if refreshed {
                                message.push_str(tr("（已重新比较，已取消全部勾选）"));
                            }
                            self.report_manual_result(ui, &w.progress, message);
                        }
                        Err(_) if w.progress.cancel.load(Relaxed) => {
                            self.log(
                                tf(
                                    "已取消复制，已完成 {0} 项",
                                    &[&w.progress.done.load(Relaxed)],
                                ),
                                RunResult::Stopped,
                            );
                        }
                        Err(e) => self.fail(
                            ui,
                            tf(
                                "复制未完成，已完成 {0} 项\n{1}",
                                &[&w.progress.done.load(Relaxed), &format_args!("{:#}", e)],
                            ),
                        ),
                    }
                }
                Ok(Outcome::Restored(path)) => {
                    self.reset();
                    ui.toast(tr("已恢复历史版本")).success();
                    let status = match path {
                        Some(path) => tf("已恢复至 {0}", &[&path_text(&path)]),
                        None => tr("已恢复历史版本").into(),
                    };
                    self.log(status, RunResult::Success);
                }
                Ok(Outcome::Results(preview, restored)) => {
                    if restored.is_some() {
                        ui.toast(tr("已恢复历史版本")).success();
                    }
                    let was_sync = w.syncing && !w.live;
                    let had_errors = !w.progress.file_errors.lock_ok().is_empty();
                    let had_warnings = w.progress.warning_count() > 0;
                    let conflicts = self.accept_results(&w, preview, restored, time);
                    let scan_errors = self.plan.as_ref().is_some_and(|p| p.scan_errors() > 0);
                    if w.live && !conflicts {
                        self.work = Some(w);
                        ui.request_repaint_after(Duration::from_millis(180));
                    } else if was_sync {
                        let post_action = std::mem::take(&mut self.sync_post_action);
                        self.sync_minimize = false;
                        if !w.progress.cancel.load(Relaxed)
                            && !had_errors
                            && !had_warnings
                            && !scan_errors
                            && !conflicts
                        {
                            match post_action {
                                crate::model::PostSyncPower::Sleep
                                | crate::model::PostSyncPower::Shutdown => {
                                    self.power_countdown = Some((post_action, Instant::now()));
                                    ui.open_dialog("power-countdown");
                                }
                                crate::model::PostSyncPower::Exit => {
                                    ui.request_close();
                                }
                                crate::model::PostSyncPower::None => (),
                            }
                        }
                    }
                }
                Err(_) if w.live && w.progress.cancel.load(Relaxed) => {
                    self.reset();
                    self.log(tr("已停止监视").into(), RunResult::Success);
                    if !self.quit_after_cancel && w.progress.offline.lock_ok().is_none() {
                        self.start(false);
                    }
                }
                Err(e) if w.progress.cancel.load(Relaxed) => {
                    self.clear_sync_options();
                    if self.plan.is_none() {
                        self.results.release_plan_memory();
                        self.results.totals = Default::default();
                    }
                    let detail = format!("{e:#}");
                    let msg = if detail == tr("操作已取消") {
                        tf("已取消，已处理 {0} 项", &[&w.progress.done.load(Relaxed)])
                    } else {
                        detail
                    };
                    self.log(msg, RunResult::Stopped);
                }
                Err(e) => {
                    self.clear_sync_options();
                    if w.live {
                        self.reset();
                    } else if self.plan.is_none() {
                        self.results.release_plan_memory();
                        self.results.totals = Default::default();
                    }
                    self.fail(ui, format!("{e:#}"))
                }
            }
        }
    }
    fn drain_bg_tasks_headless(&mut self) -> (bool, bool) {
        let mut any_done = false;
        let mut any_error = false;
        let bg_done = collect_background(&mut self.bg_tasks);
        for res in bg_done {
            any_done = true;
            match res {
                Ok(msg) if !msg.is_empty() => {
                    self.log(msg.clone(), RunResult::Success);
                    self.pending_toasts.push((msg, false));
                }
                Ok(_) => (),
                Err(e) => {
                    let msg = format!("{e:#}");
                    notifications::play(&self.settings.sounds[2]);
                    self.log(msg.clone(), RunResult::Error);
                    self.error_queue.push_back(msg);
                    any_error = true;
                }
            }
        }
        (any_done, any_error)
    }

    fn try_close_from_background(&mut self, app: &mut cpui::AppControl<'_>) -> BgAction {
        if !self.editors.is_empty() {
            self.editor_close_notice = true;
            return BgAction::Focus;
        }
        if !self.bg_tasks.is_empty() {
            self.pending_exit_notice = true;
            return BgAction::Focus;
        }
        if let Err(e) = self.flush_settings() {
            self.exit_error = Some(tf("保存失败：{0}", &[&format_args!("{:#}", e)]));
            return BgAction::Focus;
        }
        app.request_close(cpui::Window::MAIN);
        BgAction::Closing
    }

    pub(super) fn background_tick(
        &mut self,
        app: &mut cpui::AppControl<'_>,
        in_tray: bool,
    ) -> BgAction {
        let mut action = BgAction::Stay;
        let mut processed = false;

        let (bg_done, bg_error) = self.drain_bg_tasks_headless();
        if bg_done {
            processed = true;
        }
        if bg_error {
            action = BgAction::Focus;
        }

        if let Some((power_action, since)) = self.power_countdown
            && since.elapsed() >= Duration::from_secs(30)
        {
            self.power_countdown = None;
            self.open_power_countdown = false;
            self.execute_power_action(power_action);
            if !self.error_queue.is_empty() {
                action = BgAction::Focus;
            }
        }

        if let Some(w) = &self.work
            && let Some(issue) = w.progress.file_issue()
            && !self.pending_alert.ptr_eq(&Arc::downgrade(&issue))
        {
            notifications::play(&self.settings.sounds[2]);
            self.pending_alert = Arc::downgrade(&issue);
            action = BgAction::Focus;
        }

        while self.deferred.is_none() {
            let received = self.work.as_ref().and_then(Work::receive);
            let Some(result) = received else {
                break;
            };
            processed = true;
            let w = self.work.take().unwrap();
            let time = w.start.elapsed().as_secs_f32();
            match result {
                Ok(Outcome::RunFinished(run, report)) => {
                    self.record_run(run, report);
                    self.work = Some(w);
                }
                Ok(Outcome::CommandNotice(error)) => {
                    if let Some(message) = error {
                        notifications::play(&self.settings.sounds[2]);
                        self.log(message.clone(), RunResult::Error);
                        self.pending_toasts.push((message, true));
                        action = BgAction::Focus;
                    } else {
                        self.status = tr("命令监视已恢复，等待目录变动").into();
                    }
                    self.work = Some(w);
                }
                Ok(Outcome::Results(preview, restored)) if w.live => {
                    let stop = self.accept_results(&w, preview, restored, time);
                    if !stop {
                        self.work = Some(w);
                    } else {
                        action = BgAction::Focus;
                        break;
                    }
                }
                Ok(Outcome::Results(preview, restored)) => {
                    if restored.is_some() {
                        self.pending_toasts
                            .push((tr("已恢复历史版本").into(), false));
                    }
                    let was_sync = w.syncing;
                    let had_errors = !w.progress.file_errors.lock_ok().is_empty();
                    let had_warnings = w.progress.warning_count() > 0;
                    let conflicts = self.accept_results(&w, preview, restored, time);
                    let scan_errors = self.plan.as_ref().is_some_and(|p| p.scan_errors() > 0);
                    if was_sync {
                        let post_action = std::mem::take(&mut self.sync_post_action);
                        self.sync_minimize = false;
                        if !w.progress.cancel.load(Relaxed)
                            && !had_errors
                            && !had_warnings
                            && !scan_errors
                            && !conflicts
                        {
                            match post_action {
                                crate::model::PostSyncPower::Sleep
                                | crate::model::PostSyncPower::Shutdown => {
                                    self.power_countdown = Some((post_action, Instant::now()));
                                    self.open_power_countdown = true;
                                    action = BgAction::Focus;
                                }
                                crate::model::PostSyncPower::Exit => {
                                    match self.try_close_from_background(app) {
                                        BgAction::Closing => return BgAction::Closing,
                                        other => action = other,
                                    }
                                }
                                crate::model::PostSyncPower::None => {
                                    if in_tray {
                                        action = BgAction::Focus;
                                    }
                                }
                            }
                        } else {
                            action = BgAction::Focus;
                        }
                    } else if in_tray || had_errors || conflicts || scan_errors {
                        action = BgAction::Focus;
                    }
                    break;
                }
                Ok(Outcome::Restored(path)) => {
                    self.reset();
                    self.pending_toasts
                        .push((tr("已恢复历史版本").into(), false));
                    let status = match path {
                        Some(path) => tf("已恢复至 {0}", &[&path_text(&path)]),
                        None => tr("已恢复历史版本").into(),
                    };
                    self.log(status, RunResult::Success);
                    if in_tray {
                        action = BgAction::Focus;
                    }
                    break;
                }
                Err(_) if w.live && w.progress.cancel.load(Relaxed) => {
                    self.reset();
                    self.log(tr("已停止监视").into(), RunResult::Success);
                    if !self.quit_after_cancel && w.progress.offline.lock_ok().is_none() {
                        self.start(false);
                    } else if in_tray {
                        action = BgAction::Focus;
                    }
                    break;
                }
                Err(e) if w.progress.cancel.load(Relaxed) => {
                    self.clear_sync_options();
                    if self.plan.is_none() {
                        self.results.release_plan_memory();
                        self.results.totals = Default::default();
                    }
                    let detail = format!("{e:#}");
                    let msg = if detail == tr("操作已取消") {
                        tf("已取消，已处理 {0} 项", &[&w.progress.done.load(Relaxed)])
                    } else {
                        detail
                    };
                    self.log(msg, RunResult::Stopped);
                    if in_tray && !self.quit_after_cancel {
                        action = BgAction::Focus;
                    }
                    break;
                }
                Err(e) => {
                    self.clear_sync_options();
                    if w.live {
                        self.reset();
                    } else if self.plan.is_none() {
                        self.results.release_plan_memory();
                        self.results.totals = Default::default();
                    }
                    let msg = format!("{e:#}");
                    notifications::play(&self.settings.sounds[2]);
                    self.log(msg.clone(), RunResult::Error);
                    self.error_queue.push_back(msg);
                    action = BgAction::Focus;
                    break;
                }
                other => {
                    self.work = Some(w);
                    self.deferred = Some(other);
                    action = BgAction::Focus;
                    break;
                }
            }
        }

        if self.quit_after_cancel && self.work.is_none() {
            self.quit_after_cancel = false;
            match self.try_close_from_background(app) {
                BgAction::Closing => return BgAction::Closing,
                other => action = other,
            }
        }

        if processed {
            self.autosave.save_soon();
        }
        if self.exit_error.is_none()
            && let Err(e) = self.autosave.poll(&self.settings, &self.data)
        {
            self.tray.error = Some(tf("保存失败：{0}", &[&e]));
            if action == BgAction::Stay {
                action = BgAction::Focus;
            }
        }

        action
    }

    fn sync_bg_ticker(&mut self, app: &cpui::AppControl<'_>) {
        let need = self.tray.is_active()
            || self.work.is_some()
            || !self.bg_tasks.is_empty()
            || self.power_countdown.is_some();
        if !need {
            self.bg_ticker = None;
            return;
        }
        if self.bg_ticker.is_some() {
            return;
        }
        let waker = app.waker();
        let (tx, rx) = mpsc::channel();
        if std::thread::Builder::new()
            .name("ui-bg-tick".into())
            .spawn(move || {
                while matches!(
                    rx.recv_timeout(Duration::from_millis(250)),
                    Err(mpsc::RecvTimeoutError::Timeout)
                ) {
                    waker.wake();
                }
            })
            .is_ok()
        {
            self.bg_ticker = Some(tx);
        }
    }

    fn poll_bg_tasks(&mut self, ui: &mut Ui<'_>, show_error_dialog: bool) {
        let bg_done = collect_background(&mut self.bg_tasks);
        if !self.bg_tasks.is_empty() {
            ui.request_repaint_after(Duration::from_millis(120));
        }
        for res in bg_done {
            match res {
                Ok(msg) if !msg.is_empty() => {
                    ui.toast(message_text(&msg)).success();
                    self.log(msg, RunResult::Success);
                }
                Ok(_) => (),
                Err(e) => {
                    if show_error_dialog {
                        self.fail(ui, format!("{e:#}"));
                    } else {
                        let msg = format!("{e:#}");
                        ui.toast(message_text(&msg)).danger();
                        self.log(msg, RunResult::Error);
                    }
                }
            }
        }
    }
}

impl Work {
    fn receive(&self) -> Option<Result<Outcome>> {
        match self.receiver.try_recv() {
            Ok(r) => Some(r),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(_) => Some(Err(anyhow::anyhow!(tr("后台线程意外结束")))),
        }
    }
}

impl App for Desktop {
    fn update(&mut self, app: &mut cpui::AppControl<'_>) {
        if app.windows().is_empty() {
            #[cfg(windows)]
            taskbar::release_cached();
            self.bg_ticker = None;
            app.quit();
            return;
        }
        self.update_tray(app);
        if !self.tray.is_active()
            && (!app.is_window_visible(cpui::Window::MAIN)
                || app.is_window_minimized(cpui::Window::MAIN))
            && (self.work.is_some()
                || !self.bg_tasks.is_empty()
                || self.power_countdown.is_some()
                || self.quit_after_cancel)
            && self.background_tick(app, false) == BgAction::Focus
        {
            app.focus_window(cpui::Window::MAIN);
        }
        #[cfg(target_os = "macos")]
        self.update_dock();
        #[cfg(windows)]
        self.update_taskbar();
        #[cfg(target_os = "macos")]
        if finder::pending(app) && self.work.is_none() && !self.incoming.show {
            app.focus_window(cpui::Window::MAIN);
        }
        self.sync_bg_ticker(app);
    }
    fn ui(&mut self, ui: &mut Ui<'_>) {
        #[cfg(windows)]
        self.init_window_icon(ui);
        if ui.window() == settings::window() {
            self.poll_bg_tasks(ui, false);
            self.settings_window(ui);
            self.poll_save(ui);
            if !self.bg_tasks.is_empty() && self.bg_ticker.is_none() {
                ui.waker().wake();
            }
            return;
        }
        let settings_open = ui.is_window_open(settings::window());
        if self.work.is_none() {
            if self.latest.refresh(&self.data, &mut self.settings) {
                self.task_list.day = None;
            }
            if self.latest.pending() {
                ui.request_repaint_after(Duration::from_millis(100));
            }
        }
        self.poll_bg_tasks(ui, !settings_open);
        self.csv_event(ui);
        self.file_dialog_events(ui);
        for (msg, danger) in self.pending_toasts.drain(..) {
            if danger {
                ui.toast(message_text(&msg)).danger();
            } else {
                ui.toast(message_text(&msg)).success();
            }
        }
        if !ui.is_dialog_open("error")
            && let Some(next) = self.error_queue.pop_front()
        {
            self.error = next;
            ui.open_dialog("error");
        }
        if std::mem::take(&mut self.pending_exit_confirm) {
            if self.work.is_some() {
                ui.open_dialog("confirm-exit");
            } else if !ui.is_dialog_open("error") && self.error_queue.is_empty() {
                ui.request_close();
                return;
            }
        }
        if self.quit_after_cancel
            && self.work.is_none()
            && !ui.is_dialog_open("error")
            && self.error_queue.is_empty()
        {
            self.quit_after_cancel = false;
            ui.request_close();
            return;
        }
        if std::mem::take(&mut self.pending_exit_notice) {
            if self.bg_tasks.is_empty() {
                if !ui.is_dialog_open("error") {
                    ui.request_close();
                    return;
                }
            } else {
                ui.open_dialog("pending-exit");
            }
        }
        if let Some(message) = self.exit_error.take() {
            self.exit_message = message;
            ui.open_dialog("exit-unsaved");
        }
        if self.work.is_some() || !self.editors.is_empty() || self.editor_close_notice {
            ui.request_repaint_after(Duration::from_millis(180));
        } else {
            ui.request_repaint_after(Duration::from_secs(15));
        }
        self.track_window(ui);
        let had_plan = self.plan.is_some();
        self.poll(ui);
        self.poll_peer(ui);
        if let Some(plan) = &self.plan {
            self.results.ensure_filtered(plan);
        }
        self.poll_editors(ui);
        #[cfg(windows)]
        self.update_taskbar();
        if !had_plan
            && self.plan.is_some()
            && self.results.prefs.tree.docked
            && (1120.0..1330.0).contains(&ui.window_size().0)
        {
            self.sidebar = false;
        }
        if let Some(message) = self.tray.error.take() {
            ui.toast(message_text(&message));
        }
        if !ui.is_dialog_open("confirm") {
            if let Some(plan) = &mut self.plan {
                self.results.cancel_scoped(plan);
            }
            if self.work.is_none() {
                self.clear_sync_options();
            }
        }
        if std::mem::take(&mut self.incoming.show) {
            ui.open_dialog(if self.incoming.command && self.incoming.jobs.is_empty() {
                "watch-command"
            } else {
                "import-preview"
            })
        }
        let busy = self.work.is_some();
        let t = ui.theme();
        const MODALS: &[&str] = &[
            "manual",
            "guide",
            "about",
            "view-options",
            "copy-to",
            "external",
            "remote",
            "peer",
            "peer-browser",
            "append-rules",
            "export-ffs",
            "excluded",
            "overview",
            "monitor",
            "watch-command",
            "versions",
            "import-preview",
            "migration",
            "task",
            "task-report",
            "delete",
            "confirm",
            "file-properties",
            "power-countdown",
            "logs",
            "error",
            "exit-unsaved",
            "pending-exit",
            "confirm-exit",
        ];
        let modal = settings_open || MODALS.iter().any(|k| ui.is_dialog_open(*k));
        ui.set_toast_position(if modal {
            cpui::ToastPosition::BottomLeft
        } else {
            cpui::ToastPosition::TopCenter
        });
        ui.set_action_enabled(tasks::TaskAction::UndoDelete, !busy && !modal);
        if !busy && !modal {
            if ui.action(tasks::TaskAction::UndoDelete) {
                self.undo_delete(ui);
            }
            self.drop_events(ui);
            #[cfg(target_os = "macos")]
            if !self.incoming.show
                && let Some(request) = finder::take()
            {
                self.queue_finder(request);
            }
            if self.incoming.show {
                ui.request_repaint()
            }
            if ui.action(Cmd::Import) {
                Self::choose_tasks(ui);
            }
            if ui.action(Cmd::Preferences) {
                self.preferences(ui);
            }
            if self.has_job() && ui.action(Cmd::Save) {
                self.autosave.save_now();
            }
            if ui.action(Cmd::Tree)
                && let Some(plan) = &self.plan
            {
                self.results.open_overview(ui, plan);
            }
            if ui.action(Cmd::Help) {
                ui.open_dialog("guide");
            } else if ui.action(Cmd::About) {
                ui.open_dialog("about");
            }
            if ui.action(Cmd::Logs) {
                ui.open_dialog("logs")
            }
            for (key, tab) in settings::SHORTCUTS {
                if self.has_job() && ui.action(key) {
                    self.options(ui, tab)
                }
            }
            if self.has_job() && !self.job().browse_only() && ui.action(Cmd::Toggle) {
                self.results.toggle();
                if let Some(plan) = &self.plan {
                    self.results.refilter(plan)
                }
            }
            if self.has_job() && ui.action(Cmd::Compare) {
                if let Some((i, left)) = self.missing_path() {
                    self.pair = i;
                    ui.toast(tf(
                        "请先选择第 {0} 组的{1}侧文件夹",
                        &[&(i + 1), &if left { tr("左") } else { tr("右") }],
                    ))
                    .warning();
                } else {
                    self.start(false)
                }
            }
            if ui.action(Cmd::Sync) && self.plan.is_some() {
                if self.job().browse_only() {
                    ui.toast(tr("单侧浏览模式无法同步，请先补全另一侧路径再比较"));
                } else {
                    self.request_sync(ui);
                }
            }
            if ui.action(Cmd::New) {
                self.name_dialog(ui, None)
            }
        }
        ui.row()
            .fill()
            .disabled(settings_open)
            .bg(bg(t))
            .children(|ui| {
                let searching_tasks = if self.sidebar {
                    let searching = self.sidebar(ui);
                    ui.column().w(1).h_fill().bg(t.border);
                    searching
                } else {
                    false
                };
                ui.column().fill().children(|ui| {
                    self.header(ui);
                    if !self.has_job() {
                        if busy {
                            ui.column().fill().center().gap(12).children(|ui| {
                                ui.text("RealTimeSync").font_semibold().text_size(22);
                                if let Some(w) = &self.work {
                                    ui.text(tf("已执行 {0} 次", &[&w.progress.done.load(Relaxed)]))
                                        .muted();
                                }
                            });
                            self.footer(ui);
                        } else {
                            self.empty_workspace(ui);
                        }
                        return;
                    }
                    ui.column().fill().children(|ui| {
                        let editing_path = ui
                            .column()
                            .w_fill()
                            .disabled(self.work.is_some())
                            .children(|ui| self.paths(ui, !busy && !modal));
                        let keys = !busy && !modal && !editing_path && !searching_tasks;
                        let room = ui.window_size().0 - self.sidebar_width();
                        if self.results.prefs.tree.docked
                            && self.plan.is_some()
                            && !busy
                            && room >= 1120.
                        {
                            ui.row().fill().children(|ui| {
                                self.docked_tree(ui);
                                ui.column().w(1).h_fill().bg(t.border);
                                self.result_panel(ui, keys, 381.);
                            });
                        } else {
                            self.result_panel(ui, keys, 0.);
                        }
                    });
                    self.footer(ui);
                });
            });
        self.dialogs(ui);
        self.task_report(ui);
        self.manual_dialog(ui);
        self.view_options(ui);
        self.append_rules_dialog(ui);
        self.copy_to_dialog(ui);
        self.external_dialog(ui);
        self.version_sheet(ui);
        if !settings_open {
            self.remote_dialog(ui);
            self.peer_sheet(ui);
            self.peer_browser_sheet(ui);
        }
        self.guide.show(ui);
        self.monitor_dialog(ui);
        self.command_dialog(ui);
        self.excluded_sheet(ui);
        self.overview_sheet(ui);
        self.import_dialogs(ui);
        if !ui.is_dialog_open("exit-unsaved") {
            self.poll_save(ui);
        }
        if self.tray.request
            || (self.bg_ticker.is_none()
                && (self.work.is_some()
                    || !self.bg_tasks.is_empty()
                    || self.power_countdown.is_some()))
        {
            ui.waker().wake();
        }
    }
    fn close_requested(&mut self, window: cpui::Window) -> bool {
        if window == settings::window() {
            if self.has_unsaved_task_settings() {
                self.pending_discard_settings = true;
                return false;
            }
            self.clear_settings_transient();
            return true;
        }
        if !self.editors.is_empty() {
            self.editor_close_notice = true;
            return false;
        }
        if self.work.is_some() {
            if !self.quit_after_cancel {
                self.pending_exit_confirm = true;
            }
            return false;
        }
        if let Err(e) = self.flush_settings() {
            self.exit_error = Some(tf("保存失败：{0}", &[&format_args!("{:#}", e)]));
            return false;
        }
        if !self.bg_tasks.is_empty() {
            self.pending_exit_notice = true;
            return false;
        }
        self.peer.disconnect_all();
        #[cfg(windows)]
        taskbar::release_cached();
        true
    }
}

pub fn run(data: PathBuf, mut tasks: Vec<Job>, history: Option<PathBuf>) -> Result<()> {
    crate::i18n::set(crate::i18n::Language::Auto);
    let settings = Settings::load(&data.join("tasks.json"))?;
    let appearance = settings.color_mode().appearance();
    crate::i18n::set(settings.language);
    crate::post_actions::set_smtp_config(settings.smtp.clone());
    let [width, height] = settings.window.size(settings.window.scale);
    let center = settings.window.positions.is_empty();
    let maximized = settings.window.maximized && center;
    let mut app = Desktop {
        window_icon: cpui::Bitmap::from_png(include_bytes!("../../assets/shadowfilesync.png"))?,
        tray: Default::default(),
        #[cfg(any(windows, target_os = "macos"))]
        indicator: Default::default(),
        #[cfg(windows)]
        main_hwnd: None,
        #[cfg(windows)]
        settings_hwnd: None,
        bg_ticker: None,
        deferred: None,
        scale: 0,
        pending_alert: Default::default(),
        latest: Default::default(),
        external_cache: Default::default(),
        editors: Vec::new(),
        editor_close_notice: false,
        pending_plan_reset: false,
        connection: Default::default(),
        peer: crate::peer::PeerManager::new(data.clone()),
        peer_ui: Default::default(),
        peer_browser: Default::default(),
        monitor_apply: false,
        monitor_minimize: false,
        monitor_dir_pick: None,
        monitor_pick_gen: 0,
        sync_post_action: crate::model::PostSyncPower::None,
        sync_minimize: false,
        power_countdown: None,
        open_power_countdown: false,
        pending_toasts: Vec::new(),
        pending_dir_pick: Default::default(),
        pending_export_job: None,
        pending_ffs_job: None,
        pending_csv: None,
        pending_group_archive_pair: None,
        command_watch: Default::default(),
        log_filter: Default::default(),
        settings,
        data,
        work: None,
        plan: None,
        results: results::View::default(),
        exclusions: Default::default(),
        status: "就绪".into(),
        status_error: false,
        error: String::new(),
        exit_message: String::new(),
        error_queue: Default::default(),
        quit_after_cancel: false,
        pending_exit_confirm: false,
        pending_discard_settings: false,
        pending_exit_notice: false,
        exit_error: None,
        bg_tasks: Vec::new(),
        autosave: Default::default(),
        draft: Job::default(),
        tab: Page::Comparison,
        name: String::new(),
        editing_task: None,
        report_for: None,
        deleting_task: None,
        deleted_task: None,
        task_draft: TaskInfo::default(),
        task_list: tasks::TaskList::default(),
        sidebar: true,
        show_all_pairs: false,
        pair: 0,
        incoming: Default::default(),
        history: Default::default(),
        smtp_password: String::new(),
        smtp_test_to: String::new(),
        app_draft_name: String::new(),
        app_draft_cmd: String::new(),
        key_editor: Default::default(),
        guide: Default::default(),
    };
    if let Some(path) = history {
        app.queue_import(&[path]);
    }
    if tasks.len() == 1 && tasks[0].migration.is_none() && !app.incoming.show {
        app.insert_job(tasks.pop().unwrap());
    } else if !tasks.is_empty() {
        app.incoming.jobs.extend(tasks);
        app.incoming.show = true;
    }
    let opts = window_options(APP_TITLE, &app.window_icon)
        .keymap(shortcuts::keymap(&app.settings.shortcuts))
        .fonts(fonts::interface())
        .size(width as f32, height as f32)
        .maximized(maximized)
        .min_size(960, 620)
        .locale(crate::i18n::locale())
        .themes(theme(false), theme(true))
        .appearance(appearance);
    // cpui centers at show time, after the first frame sets our saved position.
    let opts = if center { opts.centered() } else { opts };
    #[cfg(target_os = "macos")]
    let _finder = finder::install();
    cpui::run(opts, app).map_err(|e| anyhow::anyhow!("{e}"))
}
