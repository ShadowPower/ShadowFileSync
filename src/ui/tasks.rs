use super::*;
use chrono::{DateTime, Local, NaiveDate};
use std::cmp::Reverse;

/// Consume the old preview even when the user opts out of refreshing it.
/// Reporting and history writes still run to completion in either case.
pub(super) fn manual_sync(
    plan: Plan,
    p: &Progress,
    tx: &mpsc::SyncSender<Result<Outcome>>,
    post: &PostSync,
    recompare: bool,
) -> Result<Outcome> {
    apply(&plan, p, false, tx, post)?;
    if !recompare {
        return Ok(Outcome::Results(None, None));
    }
    let data = plan.data_dir().to_owned();
    let job = plan.job.clone();
    drop(plan);
    let fresh = engine::compare(job, &data, p)?;
    let totals = Totals::calculate(&fresh.rows);
    Ok(Outcome::Results(Some((fresh, totals)), None))
}

// Publish statistics before the follow-up comparison can fail or change
// counters. Both manual and monitored runs use the same reporting path.
pub(super) fn apply(
    plan: &Plan,
    p: &Progress,
    automatic: bool,
    tx: &mpsc::SyncSender<Result<Outcome>>,
    post: &PostSync,
) -> Result<()> {
    let start = Instant::now();
    let mut report = None;
    let result = crate::run_log::apply_desktop(plan, p, &mut report, post, automatic);
    if !automatic || result.is_err() || p.done.load(Relaxed) > 0 {
        let run = crate::run_log::latest::info(p, start, result.is_ok());
        crate::run_log::latest::publish(plan.data_dir(), &plan.job, run, report.clone());
        let _ = tx.send(Ok(Outcome::RunFinished(run, report)));
    }
    result
}

impl TaskInfo {
    fn stamp(&self) -> Option<DateTime<Local>> {
        self.last
            .and_then(|last| DateTime::from_timestamp(last.time, 0))
            .map(|d| d.with_timezone(&Local))
    }
    fn overdue(&self, today: NaiveDate) -> bool {
        self.overdue_days > 0
            && self.stamp().is_some_and(|d| {
                (today - d.date_naive()).num_days() >= i64::from(self.overdue_days)
            })
    }
    pub(super) fn summary(&self) -> String {
        let (Some(last), Some(date)) = (self.last, self.stamp()) else {
            return tr("尚无同步记录").into();
        };
        let result = match last.result {
            RunResult::Success => tr("同步完成"),
            RunResult::Warning => tr("同步有警告"),
            RunResult::Error => tr("同步出错"),
            RunResult::Stopped => tr("已取消"),
            RunResult::Unknown => tr("上次运行"),
        };
        let mut details = vec![format!("{result}   {}", date.format("%Y-%m-%d %H:%M"))];
        if let Some(n) = last.items {
            details.push(tf("{0} 项", &[&n]));
        }
        if let Some(n) = last.bytes {
            details.push(bytes(n));
        }
        if let Some(ms) = last.millis {
            details.push(tf("{0} 秒", &[&(format_args!("{:.2}", ms as f64 / 1000.))]));
        }
        if let Some(n) = last.errors.filter(|&n| n > 0) {
            details.push(tf("{0} 个错误", &[&n]));
        }
        if let Some(n) = last.warnings.filter(|&n| n > 0) {
            details.push(tf("{0} 个警告", &[&n]));
        }
        details.join("   ")
    }
}

pub(super) fn edit_info(ui: &mut Ui<'_>, draft: &mut TaskInfo) {
    let t = ui.theme();
    ui.row().w_fill().gap(8).children(|ui| {
        ui.text(tr("标记颜色")).text_size(13).muted();
        ui.spacer();
        for color in [
            None,
            Some(0x5995ff),
            Some(0x9563de),
            Some(0xe57094),
            Some(0xf29649),
            Some(0x0caf95),
        ] {
            let c = color.map_or(t.muted_foreground, Color::hex);
            let (_, response) = ui
                .row()
                .size(25, 25)
                .center()
                .rounded_full()
                .border(1, c)
                .bg(if color.is_some() { c } else { t.background })
                .children_with_response(|ui| {
                    if color.is_none() {
                        ui.icon(I::Minus).size(14).text_color(c);
                    } else if draft.color == color {
                        ui.icon(I::Check).size(14).text_color(Color::hex(0xffffff));
                    }
                });
            if response.hovered() {
                ui.set_cursor(cpui::CursorIcon::Pointer);
            }
            if response.clicked() {
                draft.color = color;
            }
        }
    });
    ui.row().w_fill().gap(10).children(|ui| {
        ui.text(tr("超期未同步提醒（天）")).text_size(13);
        ui.spacer();
        ui.number_input(&mut draft.overdue_days, 0..=36500).w(145);
    });
    ui.text(tr("设为 0 关闭提醒，超期后会在任务栏标注"))
        .text_size(12)
        .muted()
        .w_fill();
    if draft.last.is_some() {
        line(ui);
        ui.text(draft.summary()).w_fill().text_size(13).muted();
    }
}

pub(super) fn sort_menu(ui: &mut Ui<'_>, sort: &mut TaskSort) -> bool {
    let more = icon_btn(ui, I::List, "任务排序");
    let old = *sort;
    ui.dropdown_menu(&more).children(|ui| {
        for (order, name) in [
            (TaskSort::Added, tr("添加顺序")),
            (TaskSort::Name, tr("任务名称")),
            (TaskSort::Recent, tr("最近运行优先")),
            (TaskSort::Oldest, tr("最久未运行优先")),
            (TaskSort::Attention, tr("错误和到期优先")),
        ] {
            if ui.menu_item(name).checked(*sort == order).clicked() {
                *sort = order;
            }
        }
    });
    old != *sort
}

fn order(settings: &Settings, today: NaiveDate) -> Vec<usize> {
    let mut ids: Vec<_> = (0..settings.jobs.len()).collect();
    let info = |i: &usize| &settings.jobs[*i].info;
    let time = |i: &usize| info(i).last.map(|r| r.time);
    match settings.task_sort {
        TaskSort::Added => (),
        TaskSort::Name => ids.sort_by_cached_key(|&i| settings.jobs[i].job.name.to_lowercase()),
        TaskSort::Recent => ids.sort_by_key(|i| Reverse(time(i))),
        TaskSort::Oldest => ids.sort_by_key(time),
        TaskSort::Attention => ids.sort_by_cached_key(|i| {
            let meta = info(i);
            match meta.last.map(|r| r.result) {
                Some(RunResult::Error) => 0,
                Some(RunResult::Warning | RunResult::Stopped) => 1,
                _ if meta.overdue(today) => 2,
                None => 3,
                _ => 4,
            }
        }),
    }
    ids
}

cpui::actions! {
    pub(super) enum TaskAction {
        UndoDelete = "undo-task-deletion",
    }
}

pub(super) enum TaskCommand {
    Select(usize),
    Edit(usize),
    Duplicate(usize),
    Delete(usize),
    Report(usize),
}

// A sorted list can have duplicate names. Use storage indices for identity and
// only consult the visible order to pick the next task after a deletion.
fn remove_task(settings: &mut Settings, id: usize, path: &Path) -> Result<StoredJob> {
    anyhow::ensure!(id < settings.jobs.len(), tr("找不到该任务"));
    let selected = settings.selected;
    let next = if selected == id {
        let ids = order(settings, Local::now().date_naive());
        let pos = ids.iter().position(|&i| i == id).unwrap();
        ids.get(pos + 1)
            .copied()
            .unwrap_or(ids[pos.saturating_sub(1)])
    } else {
        selected
    };
    let removed = settings.jobs.remove(id);
    settings.selected = next - usize::from(next > id);
    if let Err(e) = settings.save(path) {
        settings.jobs.insert(id, removed);
        settings.selected = selected;
        return Err(e);
    }
    Ok(removed)
}

impl Desktop {
    pub(super) fn task_command(&mut self, ui: &mut Ui<'_>, command: TaskCommand) {
        if self.work.is_some() {
            return;
        }
        match command {
            TaskCommand::Select(id) => self.select(id),
            TaskCommand::Edit(id) => self.name_dialog(ui, Some(id)),
            TaskCommand::Duplicate(id) => {
                let mut task = self.settings.jobs[id].job.clone();
                task.name.push_str(tr(" 副本"));
                self.insert_job(task);
            }
            TaskCommand::Report(id) => {
                self.report_for = Some(id);
                ui.open_dialog("task-report");
            }
            TaskCommand::Delete(id) => {
                self.deleting_task = Some(id);
                ui.open_dialog("delete");
            }
        }
    }

    pub(super) fn confirm_delete(&mut self, ui: &mut Ui<'_>) {
        let Some(id) = self.deleting_task else { return };
        let Some(stored) = self.settings.jobs.get(id) else {
            return;
        };
        let job = &stored.job;
        let mut confirmed = false;
        ui.dialog("delete").title(tr("删除任务？")).children(|ui| {
            let t = ui.theme();
            ui.column()
                .w_fill()
                .p(14)
                .gap(9)
                .rounded(4)
                .bg(t.muted)
                .children(|ui| {
                    ui.row().w_fill().gap(8).children(|ui| {
                        ui.icon(I::Folders).size(18).text_color(t.accent);
                        ui.text(&job.name)
                            .font_semibold()
                            .w_fill()
                            .truncate()
                            .tooltip(&job.name);
                        ui.text(tf("{0} 组文件夹", &[&job.pairs.len()]))
                            .text_size(12)
                            .muted();
                    });
                    let pair = &job.pairs[0];
                    if !pair.left.is_empty() || !pair.right.is_empty() {
                        for (side, path, color) in [
                            (tr("左"), &pair.left, t.accent),
                            (tr("右"), &pair.right, green(t)),
                        ] {
                            ui.row().w_fill().gap(9).children(|ui| {
                                ui.text(side).text_size(12).text_color(color);
                                let shown = path_label(path);
                                ui.text(if shown.is_empty() {
                                    tr("未选择文件夹")
                                } else {
                                    &shown
                                })
                                .text_size(13)
                                .w_fill()
                                .truncate()
                                .tooltip(shown);
                            });
                        }
                    }
                });
            ui.text(tr(
                "仅移除该任务配置，不会删除任何本地或远程文件及历史版本。",
            ))
            .w_fill()
            .text_size(14);
            ui.row().w_fill().gap(9).justify_end().children(|ui| {
                if ui.button(tr("取消")).outline().clicked() {
                    ui.close_dialog("delete");
                }
                if ui
                    .button(tr("删除任务"))
                    .icon(I::Trash)
                    .danger()
                    .disabled(self.work.is_some())
                    .clicked()
                {
                    confirmed = true;
                    ui.close_dialog("delete");
                }
            });
        });
        if !ui.is_dialog_open("delete") || confirmed {
            self.deleting_task = None;
        }
        if !confirmed || self.work.is_some() {
            return;
        }
        let current = self.settings.selected == id;
        let _ = self.autosave.finish();
        match remove_task(&mut self.settings, id, &self.data.join("tasks.json")) {
            Ok(removed) => {
                self.pending_dir_pick.clear();
                self.deleted_task = Some((id, removed));
                self.task_list.day = None;
                self.autosave = Default::default();
                if current {
                    self.pair = 0;
                    self.reset();
                }
                ui.toast(tr("任务已删除"))
                    .key("deleted-task")
                    .success()
                    .action(tr("撤销"), TaskAction::UndoDelete);
            }
            Err(e) => self.fail(
                ui,
                tf(
                    "无法保存更改，已保留原任务。\n{0}",
                    &[&format_args!("{:#}", e)],
                ),
            ),
        }
    }

    pub(super) fn undo_delete(&mut self, ui: &mut Ui<'_>) {
        let Some((id, stored)) = self.deleted_task.take() else {
            return;
        };
        // Only one deletion is undoable. Other operations append to storage.
        let selected = self.settings.selected;
        let was_empty = self.settings.jobs.is_empty();
        self.pending_dir_pick.clear();
        self.settings.jobs.insert(id, stored);
        if !was_empty && selected >= id {
            self.settings.selected += 1;
        }
        if let Err(e) = self.save() {
            self.settings.selected = selected;
            self.deleted_task = Some((id, self.settings.jobs.remove(id)));
            self.fail(ui, tf("任务恢复失败。\n{0}", &[&format_args!("{:#}", e)]));
        } else {
            self.task_list.day = None;
            ui.toast(tr("任务已恢复")).success();
        }
    }
}

#[derive(Default)]
pub(super) struct TaskList {
    ids: Vec<usize>,
    pub day: Option<NaiveDate>,
    pub query: String,
    has_stats: bool,
    applied_query: String,
    filtered: Vec<usize>,
}
impl TaskList {
    pub(super) fn show(&mut self, ui: &mut Ui<'_>, settings: &Settings) -> Option<TaskCommand> {
        let today = Local::now().date_naive();
        let reveal = self.day != Some(today);
        if reveal {
            self.ids = order(settings, today);
            self.has_stats = settings.jobs.iter().any(|s| s.info.last.is_some());
            self.day = Some(today);
        }
        if reveal || self.query != self.applied_query {
            self.applied_query.clone_from(&self.query);
            self.filtered.clear();
            let needle = self.query.trim().to_lowercase();
            if !needle.is_empty() {
                self.filtered.extend(self.ids.iter().copied().filter(|&i| {
                    let job = &settings.jobs[i].job;
                    job.name.to_lowercase().contains(&needle)
                        || job.pairs.iter().any(|p| {
                            p.left.to_lowercase().contains(&needle)
                                || p.right.to_lowercase().contains(&needle)
                        })
                }));
            }
        }
        let visible_ids = if self.query.trim().is_empty() {
            &self.ids
        } else {
            &self.filtered
        };
        let t = ui.theme();
        let mut select = None;
        let height = if self.has_stats { 44 } else { 33 };
        let list = ui
            .list(visible_ids.len())
            .row_height(height)
            .fill()
            .show(|ui, pos| {
                let i = visible_ids[pos];
                let current = i == settings.selected;
                let task = &settings.jobs[i];
                let meta = &task.info;
                let fg = if current { t.accent } else { t.foreground };
                let muted = t.muted_foreground;
                let overdue = meta.overdue(today);
                let mut trash_hovered = false;
                let (_, response) = ui
                    .row()
                    .w_fill()
                    .pl(9)
                    .pr(3)
                    .h(height - 2)
                    .gap(8)
                    .rounded(4)
                    .bg(t.accent.alpha(if current { 0.14 } else { 0. }))
                    .hover(|s| s.bg(t.accent.alpha(if current { 0.18 } else { 0.08 })))
                    .children_with_response(|ui| {
                        if let Some(color) = meta.color {
                            ui.row()
                                .w(5)
                                .h(23)
                                .rounded_full()
                                .border(1, t.foreground.alpha(0.12))
                                .bg(Color::hex(color));
                        } else {
                            ui.icon(I::Folders).size(16).text_color(fg);
                        }
                        ui.column().w_fill().gap(3).children(|ui| {
                            ui.text(&task.job.name)
                                .tooltip(&task.job.name)
                                .text_color(fg)
                                .text_size(13)
                                .w_fill()
                                .truncate()
                                .font_medium();
                            if let Some(last) = meta.last
                                && let Some(date) = meta.stamp()
                            {
                                let (label, color) = match last.result {
                                    RunResult::Success => (tr("完成"), muted),
                                    RunResult::Warning => (tr("警告"), orange(t)),
                                    RunResult::Error => (tr("失败"), t.danger),
                                    RunResult::Stopped => (tr("取消"), muted),
                                    RunResult::Unknown => (tr("运行"), muted),
                                };
                                let days = (today - date.date_naive()).num_days();
                                let age = if days == 0 {
                                    date.format("%H:%M").to_string()
                                } else if (1..=99).contains(&days) {
                                    tf("{0} 天前", &[&days])
                                } else {
                                    date.format("%y/%m/%d").to_string()
                                };
                                ui.row().w_fill().gap(6).children(|ui| {
                                    ui.text(label).text_color(color).text_size(11);
                                    ui.text(age)
                                        .text_color(muted)
                                        .text_size(11)
                                        .w_fill()
                                        .truncate();
                                    if overdue {
                                        ui.text(tr("到期")).text_color(orange(t)).text_size(11);
                                    }
                                });
                            }
                        });
                        if current {
                            let trash = ui
                                .button(tr("删除任务"))
                                .icon(I::Trash)
                                .small()
                                .icon_only()
                                .ghost()
                                .tooltip(tr("删除任务"))
                                .response();
                            trash_hovered = trash.hovered();
                            if trash.clicked() {
                                select = Some(TaskCommand::Delete(i));
                            }
                        }
                    });
                if !trash_hovered && response.hovered() {
                    ui.set_cursor(cpui::CursorIcon::Pointer);
                    ui.tooltip(
                        &response,
                        tf(
                            "{0}\n{1}\n双击编辑，右键查看更多操作",
                            &[&task.job.name, &meta.summary()],
                        ),
                    );
                }
                if !trash_hovered && response.double_clicked() {
                    select = Some(TaskCommand::Edit(i));
                } else if response.clicked() && !current {
                    select = Some(TaskCommand::Select(i));
                }
                ui.context_menu(&response).children(|ui| {
                    if ui
                        .menu_item(tr("重命名、颜色与提醒"))
                        .icon(I::Edit)
                        .clicked()
                    {
                        select = Some(TaskCommand::Edit(i));
                    }
                    if ui.menu_item(tr("复制任务")).icon(I::Copy).clicked() {
                        select = Some(TaskCommand::Duplicate(i));
                    }
                    if meta.report.is_some()
                        && ui.menu_item(tr("上次同步报告")).icon(I::FileText).clicked()
                    {
                        select = Some(TaskCommand::Report(i));
                    }
                    ui.menu_separator();
                    if ui
                        .menu_item(tr("删除任务"))
                        .icon(I::Trash)
                        .danger()
                        .clicked()
                    {
                        select = Some(TaskCommand::Delete(i));
                    }
                });
            });
        if reveal && let Some(pos) = visible_ids.iter().position(|&i| i == settings.selected) {
            ui.scroll_to_row(&list, pos);
        }
        select
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::migration;

    #[test]
    fn manual_sync_only_rebuilds_the_preview_when_enabled() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        let left = tmp.path().join("left");
        let right = tmp.path().join("right");
        fs::create_dir(&left).unwrap();
        fs::create_dir(&right).unwrap();
        let mut job = Job::default();
        job.pairs[0].left = left.display().to_string();
        job.pairs[0].right = right.display().to_string();
        for refresh in [false, true] {
            let name = refresh.to_string();
            fs::write(left.join(&name), "copy").unwrap();
            let plan = engine::compare(job.clone(), &data, &Progress::default()).unwrap();
            let p = Progress::default();
            let (tx, rx) = mpsc::sync_channel(1);
            let result = manual_sync(plan, &p, &tx, &PostSync::default(), refresh).unwrap();
            assert!(matches!(rx.try_recv(), Ok(Ok(Outcome::RunFinished(..)))));
            assert_eq!(p.done.load(Relaxed), 1);
            assert_eq!(p.bytes.load(Relaxed), 4);
            assert_eq!(fs::read(right.join(name)).unwrap(), b"copy");
            if refresh {
                assert!(
                    matches!(result, Outcome::Results(Some((_, totals)), None) if totals.count == 0)
                );
                assert!(p.phase() == engine::Phase::Rechecking);
                assert!(p.scanned.load(Relaxed) > 0);
            } else {
                assert!(matches!(result, Outcome::Results(None, None)));
                assert!(p.phase() == engine::Phase::Saving);
                assert_eq!(p.scanned.load(Relaxed), 0);
            }
        }
    }

    #[test]
    fn deleting_a_sorted_or_duplicate_task_preserves_the_intended_selection() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("tasks.json");
        let mut settings = Settings {
            jobs: vec![],
            selected: 2,
            task_sort: TaskSort::Name,
            ..Default::default()
        };
        for (id, name) in ["b", "c", "b", "a"].iter().enumerate() {
            let mut task = StoredJob::default();
            task.job.name = name.to_string();
            task.info.color = Some(id as u32);
            settings.jobs.push(task);
        }
        let saved = remove_task(&mut settings, 0, &file).unwrap();
        assert_eq!(saved.info.color, Some(0));
        let loaded = Settings::load(&file).unwrap();
        assert_eq!(loaded.jobs[loaded.selected].info.color, Some(2));
        // Visible order is now a, b, c. After b is removed, c should be active.
        remove_task(&mut settings, 1, &file).unwrap();
        assert_eq!(settings.jobs[settings.selected].job.name, "c");
        remove_task(&mut settings, 0, &file).unwrap();
        assert_eq!(settings.jobs[settings.selected].job.name, "a");
        remove_task(&mut settings, 0, &file).unwrap();
        let empty = Settings::load(&file).unwrap();
        assert!(empty.jobs.is_empty());
        assert_eq!(empty.selected, 0);
        assert!(remove_task(&mut settings, 0, &file).is_err());
        fs::write(&file, r#"{"jobs":[],"selected":1}"#).unwrap();
        assert!(Settings::load(&file).is_err());
    }

    #[test]
    fn deletion_respects_the_settings_writer_lock() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("tasks.json");
        let mut settings = Settings::default();
        settings.save(&file).unwrap();
        let lock = fs::File::options()
            .read(true)
            .write(true)
            .open(file.with_extension("lock"))
            .unwrap();
        let _guard = crate::lock::Exclusive::acquire(lock).unwrap();
        assert!(remove_task(&mut settings, 0, &file).is_err());
        assert_eq!(settings.jobs.len(), 1);
        assert_eq!(Settings::load(&file).unwrap().jobs.len(), 1);
    }

    #[test]
    fn failed_delete_restores_the_original_task_and_selection() {
        let tmp = tempfile::tempdir().unwrap();
        let mut settings = Settings::default();
        settings.jobs.push(StoredJob::default());
        settings.jobs[1].job.name = "Keep".into();
        settings.selected = 1;
        // A directory cannot be atomically replaced with the JSON file.
        let file = tmp.path().join("tasks.json");
        fs::create_dir(&file).unwrap();
        assert!(remove_task(&mut settings, 1, &file).is_err());
        assert_eq!(settings.selected, 1);
        assert_eq!(settings.jobs.len(), 2);
        assert_eq!(settings.jobs[1].job.name, "Keep");
    }

    #[test]
    fn legacy_task_files_round_trip_without_exporting_runtime_information() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("tasks.json");
        let xml = dir.path().join("GlobalSettings.xml");
        fs::write(
            &xml,
            r#"<FreeFileSync XmlType="GLOBAL">
            <MainDialog><ConfigPanel SyncOverdue="15"><Configurations>
            <Item Config="a.ffs_gui" Log="logs/previous.HTML" LastSync="1760000000" Color="44aa99" Result="Warning"
            Items="7" Bytes="1024" Warnings="2" Errors="-1" TotalTime="342"/>
            <Item Config="b.ffs_batch" Log="https://invalid/other.html" LastSync="0" Color="zzzzzz" Result="Stopped"/>
            </Configurations></ConfigPanel></MainDialog></FreeFileSync>"#,
        )
        .unwrap();
        let recent = migration::recent(&xml).unwrap();
        let info = recent.items[&recent.paths[0]].clone();
        let empty = &recent.items[&recent.paths[1]];
        assert_eq!(info.report, Some(dir.path().join("logs/previous.HTML")));
        assert!(empty.report.is_none());
        let run = info.last.unwrap();
        assert_eq!(run.result, RunResult::Warning);
        assert_eq!(run.bytes, Some(1024));
        assert_eq!(run.items, Some(7));
        assert_eq!(run.warnings, Some(2));
        assert_eq!(run.errors, None);
        assert_eq!(run.millis, Some(342));
        assert_eq!(info.color, Some(0x44aa99));
        assert_eq!(info.overdue_days, 15);
        assert!(empty.color.is_none() && empty.last.is_none());
        let date = info.stamp().unwrap().date_naive();
        assert!(!info.overdue(date + chrono::Days::new(14)));
        assert!(info.overdue(date + chrono::Days::new(15)));

        fs::write(
            &file,
            r#"{"jobs":[{"name":"same"},{"name":"same"}],"selected":1}"#,
        )
        .unwrap();
        let mut settings = Settings::load(&file).unwrap();
        settings.jobs[1].info = info;
        settings.task_sort = TaskSort::Recent;
        assert_eq!(order(&settings, date), [1, 0]);
        settings.task_sort = TaskSort::Oldest;
        assert_eq!(order(&settings, date), [0, 1]);
        settings.task_sort = TaskSort::Attention;
        assert_eq!(order(&settings, date), [1, 0]);
        settings.jobs[1].job.name = "changed".into();
        write_json(&file, &settings).unwrap();
        let loaded = Settings::load(&file).unwrap();
        assert_eq!(loaded.selected, 1);
        assert!(loaded.jobs[0].info.last.is_none());
        assert_eq!(loaded.jobs[1].info.last.unwrap().time, run.time);
        assert_eq!(loaded.jobs[1].job.name, "changed");
        assert_eq!(
            loaded.jobs[1].info.report,
            Some(dir.path().join("logs/previous.HTML"))
        );
        assert_eq!(order(&loaded, date), [1, 0]);
        let exported = serde_json::to_value(&loaded.jobs[1].job).unwrap();
        assert!(exported.get("info").is_none());
    }
}
