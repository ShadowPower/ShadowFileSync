//! A command-line pass emits exactly one JSON object in machine-readable
//! mode, even if comparison or an approved operation fails.
use crate::run_log::Report;
use crate::{
    engine::{self, Plan, Progress, Totals},
    model::Job,
    paths,
    safety::MutexExt,
};
use anyhow::{Result, ensure};
use serde_json::json;
use std::{
    path::Path,
    sync::atomic::Ordering::Relaxed,
    time::{Duration, Instant},
};

#[derive(Debug)]
pub(crate) struct StoppedOnDifference;

impl std::fmt::Display for StoppedOnDifference {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("文件夹差异过大，未执行同步。请核对两侧目录和同步方向")
    }
}

impl std::error::Error for StoppedOnDifference {}

pub(crate) fn is_stopped_on_difference(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| cause.is::<StoppedOnDifference>())
}

fn cancelled_snapshot(p: &Progress) -> Progress {
    let snap = Progress::default();
    snap.cancel.store(true, Relaxed);
    snap.retries.store(p.retries.load(Relaxed), Relaxed);
    snap.skipped_conflicts
        .store(p.skipped_conflicts.load(Relaxed), Relaxed);
    snap.difference_count
        .store(p.difference_count.load(Relaxed), Relaxed);
    snap.read.store(p.read.load(Relaxed), Relaxed);
    snap.verified.store(p.verified.load(Relaxed), Relaxed);
    snap.scanned.store(p.scanned.load(Relaxed), Relaxed);
    snap.done.store(p.done.load(Relaxed), Relaxed);
    snap.bytes.store(p.bytes.load(Relaxed), Relaxed);
    snap.native_bytes
        .store(p.native_bytes.load(Relaxed), Relaxed);
    *snap.cleanup_warnings.lock_ok() = p.cleanup_warnings.lock_ok().clone();
    *snap.identity_warnings.lock_ok() = p.identity_warnings.lock_ok().clone();
    *snap.omitted_streams.lock_ok() = p.omitted_streams.lock_ok().clone();
    *snap.file_errors.lock_ok() = p.file_errors.lock_ok().clone();
    snap
}

pub struct Options {
    pub post: crate::model::PostSync,
    pub apply: bool,
    pub summary: bool,
    pub quiet: bool,
    pub export_csv: Option<std::path::PathBuf>,
    pub show_excluded: bool,
    pub json: bool,
    pub details: bool,
}
impl Options {
    fn preview(
        &self,
        job: &Job,
        plan: &Plan,
        total: Totals,
        elapsed: Duration,
        differences: &[String],
    ) {
        for i in 0..job.pairs.len() {
            let pair = &job.pairs[i];
            for (side, raw) in [&pair.left, &pair.right].iter().enumerate() {
                if paths::dynamic(raw) {
                    println!(
                        "[{}] {}  {}",
                        i + 1,
                        if side == 0 { "左" } else { "右" },
                        plan.pairs[i].roots[side].display()
                    );
                }
            }
            if let Some(empty) = pair.empty_side() {
                println!(
                    "[{}] 单侧浏览  {}",
                    i + 1,
                    plan.pairs[i].roots[1 - empty].display()
                );
                continue;
            }
            if job.portable_history && job.changes_for(i).is_some() {
                println!("[{}] 启用两侧 FreeFileSync 历史读写", i + 1);
            }
            if plan.imported_history(i) {
                println!("[{}] 已读取 FreeFileSync 历史", i + 1);
            }
            println!(
                "[{}] {}   {}",
                i + 1,
                plan.policy(i).summary(),
                plan.protection_summary(i)
            );
        }
        println!(
            "比较 {} 项   {:.3} 秒",
            plan.rows.len(),
            elapsed.as_secs_f32()
        );
        for warning in differences {
            println!("警告：{warning}");
        }
        for root in plan.new_targets() {
            println!("将创建目标目录  {}", root.display());
        }
        for root in plan.new_vaults() {
            println!("将创建版本目录  {}", root.display());
        }
        for root in plan.external_writes() {
            println!("将通过链接写入外部目录  {}", root.display());
        }
        if !self.summary {
            for row in &plan.rows {
                if row.diff != engine::Diff::Equal {
                    println!(
                        "[{}] {}\t{}",
                        row.pair + 1,
                        row.label(row.action),
                        row.path_label()
                    );
                    for (i, side) in ["左", "右"].into_iter().enumerate() {
                        if let Some(path) = row.followed_path(i) {
                            println!("    {side}侧实际路径  {}", path.display());
                        }
                    }
                }
            }
        }
        if self.show_excluded {
            for entry in &plan.excluded {
                println!(
                    "[{}] 排除  {}   {}",
                    entry.pair + 1,
                    entry.display_path().display(),
                    entry.reason
                );
            }
        }

        println!(
            "计划 {} 项，{} 字节，覆盖 {}，删除 {}，移动 {}，冲突 {}，排除 {}",
            total.count,
            total.bytes,
            total.replace,
            total.remove,
            total.moved,
            total.conflicts,
            plan.excluded.len()
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub fn execute(
        &self,
        job: &Job,
        all_jobs: &[Job],
        data: &Path,
        p: &Progress,
        at: paths::Instant,
        mut session: Option<engine::watch::Session<'_>>,
        rechecking: bool,
    ) -> Result<bool> {
        let start = Instant::now();
        let mut report = Report::new(self.apply);
        let mut settled = false;
        let result = (|| -> Result<()> {
            if all_jobs.len() > 1 && job.log.enabled {
                crate::run_log::directory(job, all_jobs, data, at)?;
            }
            report.prepare(job, data, at)?;
            if let Some(session) = session.as_mut() {
                session.before_compare(job, p)?;
            }
            let plan = engine::compare_at(job.clone(), data, p, at)?;
            if let Some(session) = session.as_mut() {
                session.verify(&plan, p)?;
            }
            let elapsed = start.elapsed();
            let total = Totals::calculate(&plan.rows);

            // Our own writes can wake the watcher. A clean recheck should
            // not replay post commands, send mail or replace the last report.
            if rechecking && total.count == 0 && total.conflicts == 0 && plan.scan_errors() == 0 {
                plan.record_settled_history(p)?;
                settled = true;
                return Ok(());
            }
            let warnings = plan.warnings();
            for warning in &warnings.recycle {
                eprintln!("警告：{warning}");
            }
            p.difference_count.store(warnings.count() as u64, Relaxed);
            report.total = total;
            if let Some(csv) = &self.export_csv {
                plan.export_csv(csv)?;
            }
            if !self.json && !self.quiet {
                self.preview(job, &plan, total, elapsed, &warnings.differences);
            }

            if self.json || report.file.is_some() {
                report.values["compareTimeSec"] = json!(elapsed.as_secs_f64());
                report.compared(&plan, &warnings);
            }
            let mut completed = std::collections::HashSet::new();
            let start = Instant::now();
            let blocked = total.conflicts != 0 && !job.skip_conflicts;
            let difference =
                self.apply && job.stop_on_difference && !warnings.differences.is_empty();
            let outcome = if self.apply && !blocked && !difference {
                let applied = plan.apply_recorded(p, self.details.then_some(&mut completed));
                if let Some(session) = session.as_mut() {
                    session.after_apply(&plan, p);
                }
                Some(applied)
            } else {
                None
            };
            let seconds = start.elapsed().as_secs_f64();
            if self.details {
                report.items(&plan, &completed);
            }
            let errors = if self.apply { 0 } else { plan.scan_errors() };
            if self.show_excluded && (self.json || report.file.is_some()) {
                report.excluded = Some(plan.excluded);
            }
            ensure!(errors == 0, "比较不完整，{errors} 项读取失败");
            if self.apply {
                ensure!(!blocked, "存在冲突，批处理已停止，请在界面中决定处理方式");
                if difference {
                    // BatchStatusHandler::reportWarning cancels before writes without
                    // setting p.cancel so alerts, post-commands, and loops still run.
                    return Err(anyhow::Error::new(StoppedOnDifference));
                }
                let done = outcome.unwrap()?;
                if !self.json && !self.quiet {
                    println!(
                        "已执行 {} 项   {:.3} 秒   {:.1} MiB/s   内核复制 {} 字节",
                        done.count,
                        seconds,
                        done.bytes as f64 / 1048576. / seconds.max(0.000001),
                        p.native_bytes.load(Relaxed)
                    );
                }
            }
            Ok(())
        })();
        if settled {
            return Ok(false);
        }
        let result = if self.apply {
            self.post.finish_blocking(&job.name, p, result)
        } else {
            result
        };
        let retries = p.retries.load(Relaxed);
        if retries > 0 {
            eprintln!("本轮重试 {retries} 次");
        }

        let mut publication = None;
        let mut result = result;
        if self.json || report.file.is_some() {
            let snap = result
                .as_ref()
                .err()
                .is_some_and(is_stopped_on_difference)
                .then(|| cancelled_snapshot(p));
            let saved = report.finish(job, snap.as_ref().unwrap_or(p), &result);
            if self.json {
                if let Err(error) = report.write_json()
                    && result.is_ok()
                {
                    result = Err(error);
                }
            } else if !self.quiet
                && let Some(path) = report.values["logFile"].as_str()
            {
                println!("日志已保存至 {path}");
            }
            if saved.is_ok() {
                publication = report.values["logFile"]
                    .as_str()
                    .map(std::path::PathBuf::from);
            }
            if let Err(e) = saved {
                result = Err(e);
            }
        }
        if self.apply && !job.browse_only() {
            let snap = result
                .as_ref()
                .err()
                .is_some_and(is_stopped_on_difference)
                .then(|| cancelled_snapshot(p));
            let run =
                crate::run_log::latest::info(snap.as_ref().unwrap_or(p), start, result.is_ok());
            crate::run_log::latest::publish(data, job, run, publication);
        }
        let streams = p.omitted_streams.lock_ok();
        for stream in streams.iter() {
            eprintln!("警告：ReFS 无法保留备用数据流 {stream}");
        }
        let cleanup = p.cleanup_warnings.lock_ok();
        for warning in cleanup.iter() {
            eprintln!("警告：{warning}");
        }
        drop(streams);
        drop(cleanup);
        result.map(|_| p.has_warnings(job.browse_only()) || report.total.conflicts > 0)
    }
}
