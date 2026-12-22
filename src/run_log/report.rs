use super::*;
use crate::{
    engine::{self, Plan, Progress, Totals},
    safety::MutexExt,
};
use serde_json::{Value, json};
use std::{collections::HashSet, sync::atomic::Ordering::Relaxed, time::Instant};

#[derive(Serialize)]
pub(super) struct Side {
    pub path: String,
    bytes: u64,
    kind: &'static str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Detail {
    pub pair: usize,
    pub left: Option<Side>,
    pub right: Option<Side>,
    followed_paths: [Option<String>; 2],
    difference: engine::Diff,
    action: engine::Action,
    pub operation: &'static str,
    pub status: &'static str,
}

// Serialize the scan's existing entries directly. A Value object per file
// would duplicate every path and every shared reason until publication.
impl Serialize for engine::Excluded {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut item = serializer.serialize_struct("Excluded", 3)?;
        item.serialize_field("pair", &(self.pair + 1))?;
        item.serialize_field("path", &self.display_path().to_string_lossy())?;
        item.serialize_field("reason", &*self.reason)?;
        item.end()
    }
}

#[derive(Serialize)]
pub(super) struct Document<'a> {
    #[serde(flatten)]
    pub values: &'a Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub items: Option<&'a [Detail]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub excluded: Option<&'a [engine::Excluded]>,
}

pub struct Report {
    pub excluded: Option<Vec<engine::Excluded>>,
    items: Option<Vec<Detail>>,
    started: paths::Instant,
    start: Instant,
    pub values: Value,
    pub total: Totals,
    pub file: Option<Output>,
    apply: bool,
}

impl Report {
    pub fn new(apply: bool) -> Self {
        Self {
            started: Local::now(),
            start: Instant::now(),
            values: json!({}),
            items: None,
            excluded: None,
            total: Totals::default(),
            file: None,
            apply,
        }
    }

    pub fn prepare(&mut self, job: &Job, data: &Path, at: paths::Instant) -> Result<()> {
        if job.log.enabled {
            self.file = Some(Output::create(job, data, at, self.started)?);
        }
        Ok(())
    }

    pub fn compared(&mut self, plan: &Plan, warnings: &engine::PlanWarnings) {
        let report = &mut self.values;
        let job = &plan.job;
        report["browseOnly"] = json!(job.browse_only());
        report["comparedItems"] = json!(plan.rows.len());
        report["excludedItems"] = json!(plan.excluded.len());
        report["differenceWarnings"] = json!(warnings.differences);
        report["recycleWarnings"] = json!(warnings.recycle);
        report["externalWriteDirectories"] = json!(
            plan.external_writes()
                .into_iter()
                .map(|path| path.to_string_lossy())
                .collect::<Vec<_>>()
        );
        report["foldersToCreate"] = json!(
            plan.new_roots()
                .map(|path| path.to_string_lossy())
                .collect::<Vec<_>>()
        );
        report["versionFoldersToCreate"] = json!(
            plan.new_vaults()
                .map(|path| path.to_string_lossy())
                .collect::<Vec<_>>()
        );
        report["pairs"] = Value::Array(
                    (0..plan.pairs.len())
                        .map(|i| json!({
                            "roots":([0,1].map(|side| (plan.pairs[i].empty_side != Some(side))
                                .then(||plan.pairs[i].roots[side].to_string_lossy()))),
                            "io":plan.policy(i).summary(),
                            "compare":job.compare_for(i),
                            "links":job.links_for(i),
                            "exactContent":job.compare_for(i)==crate::model::Compare::Content && job.exact_content,
                            "importedHistory":plan.imported_history(i),
                            "portableHistory":job.portable_history && plan.pairs[i].empty_side.is_none() && job.changes_for(i).is_some(),
                        }))
                        .collect::<Vec<_>>()
                );
    }

    pub fn items(&mut self, plan: &Plan, completed: &HashSet<(usize, &Path)>) {
        self.items = Some(
            plan.rows
                .iter()
                .filter(|r| r.diff != engine::Diff::Equal)
                .map(|r| {
                    let status = if r.action == engine::Action::Conflict {
                        "conflict"
                    } else if !r.active() {
                        "skipped"
                    } else if !self.apply {
                        "planned"
                    } else if completed.contains(&(r.pair, r.rel.as_path())) {
                        "completed"
                    } else {
                        "notCompleted"
                    };
                    let side = |i: usize| {
                        r.sides[i].as_ref().map(|s| Side {
                            path: r.path(i).to_string_lossy().into_owned(),
                            bytes: s.size,
                            kind: if s.dir {
                                "directory"
                            } else if s.link_target().is_some() {
                                "link"
                            } else {
                                "file"
                            },
                        })
                    };
                    Detail {
                        pair: r.pair + 1,
                        left: side(0),
                        right: side(1),
                        followed_paths: [0, 1]
                            .map(|i| r.followed_path(i).map(|p| p.to_string_lossy().into_owned())),
                        difference: r.diff,
                        action: r.action,
                        operation: r.label(r.action),
                        status,
                    }
                })
                .collect(),
        );
    }

    pub fn write_json(&self) -> Result<()> {
        let mut writer = BufWriter::with_capacity(65536, std::io::stdout().lock());
        serde_json::to_writer(
            &mut writer,
            &Document {
                values: &self.values,
                items: self.items.as_deref(),
                excluded: self.excluded.as_deref(),
            },
        )?;
        writeln!(writer)?;
        writer.flush()?;
        Ok(())
    }

    pub fn finish(&mut self, job: &Job, p: &Progress, result: &Result<()>) -> Result<()> {
        let report = &mut self.values;
        let total = self.total;
        let retries = p.retries.load(Relaxed);
        let started = self.started;
        let start = self.start;
        let error = result.as_ref().err().map(|e| format!("{e:#}"));
        let streams = p.omitted_streams.lock_ok();
        let cleanup = p.cleanup_warnings.lock_ok();
        let identity = p.identity_warnings.lock_ok();
        let plan_warnings = report["differenceWarnings"].as_array().map_or(0, Vec::len)
            + report["recycleWarnings"].as_array().map_or(0, Vec::len);
        let status = if result.is_err() && p.cancel.load(Relaxed) {
            "cancelled"
        } else if result.is_err() {
            "error"
        } else if plan_warnings > 0
            || total.conflicts > 0
            || job.browse_only()
            || !cleanup.is_empty()
            || !identity.is_empty()
            || !streams.is_empty()
        {
            "warning"
        } else {
            "success"
        };
        let failures = p.file_errors.lock_ok();
        let file_errors: Vec<_> = failures
            .iter()
            .map(|((pair, path), error)| {
                json!({"pair":pair+1, "path":path.to_string_lossy(), "error":error})
            })
            .collect();
        let mut fields = json!({
            "job":job.name, "timeToleranceSec":job.tolerance, "verify":job.verify, "backgroundPriority":job.background_priority, "copyLocked":job.copy_locked,
            "copyPermissions":job.metadata.permissions, "copyAudit":job.metadata.audit, "copyXattrs":job.metadata.xattrs,
            "stopOnDifference":job.stop_on_difference,"continueOnError":job.continue_on_error,"skipConflicts":job.skip_conflicts,"preview":!self.apply, "syncResult":status,
            "startTime":started.to_rfc3339(), "totalTimeSec":start.elapsed().as_secs_f64(),
            "errors":failures.len().max(usize::from(error.is_some())), "error":error, "warnings":plan_warnings + total.conflicts + usize::from(job.browse_only()) + streams.len() + cleanup.len() + identity.len(), "cleanupWarnings":*cleanup, "identityWarnings":*identity, "omittedStreams":*streams,
            "totalItems":total.count, "totalBytes":total.bytes,
            "processedItems":p.done.load(Relaxed), "processedBytes":p.bytes.load(Relaxed),
            "verifiedBytes":p.verified.load(Relaxed),"hashBytes":p.read.load(Relaxed),
            "nativeBytes":p.native_bytes.load(Relaxed), "retryCount":retries,
            "conflicts":total.conflicts,"plannedDeletes":total.remove,"plannedReplacements":total.replace,
            "plannedMoves":total.moved,"logFile":self.file.as_ref().map(|out|out.path.to_string_lossy()),
        });
        fields["fileErrors"] = Value::Array(file_errors);
        report
            .as_object_mut()
            .unwrap()
            .append(fields.as_object_mut().unwrap());

        drop(failures);
        if let Some(out) = self.file.take()
            && let Err(e) = out.save(report, self.items.as_deref(), self.excluded.as_deref())
        {
            report["syncResult"] = json!("error");
            report["errors"] = json!(report["errors"].as_u64().unwrap_or_default() + 1);
            let message = format!("日志处理出错，已提交的操作仍然有效。{e:#}");
            report["logError"] = json!(message);
            if result.is_ok() {
                anyhow::bail!("{message}");
            }
            eprintln!("{message}");
        }
        Ok(())
    }
}

// Called from desktop workers, never from the render thread.
pub fn apply_desktop(
    plan: &Plan,
    p: &Progress,
    published: &mut Option<PathBuf>,
    post: &crate::model::PostSync,
    automatic: bool,
) -> Result<()> {
    let finish = |result: Result<()>| {
        if automatic && result.is_ok() && p.done.load(Relaxed) == 0 {
            result
        } else {
            post.finish(&plan.job.name, p, result)
        }
    };
    let warnings = plan.warnings();
    p.difference_count.store(warnings.count() as u64, Relaxed);
    *published = None;
    let total = Totals::calculate(&plan.rows);
    let noop_automatic = automatic
        && total.count == 0
        && total.conflicts == 0
        && plan.new_roots().next().is_none()
        && plan.scan_errors() == 0
        && warnings.count() == 0;
    if !plan.job.log.enabled || noop_automatic {
        return finish(plan.apply(p).map(|_| ()));
    }
    let mut report = Report::new(true);
    report.prepare(&plan.job, plan.data_dir(), plan.at)?;
    report.total = total;
    report.compared(plan, &warnings);
    let mut done = HashSet::new();
    let result = plan.apply_recorded(p, Some(&mut done)).map(|_| ());
    let result = finish(result);
    report.items(plan, &done);
    let finished = report.finish(&plan.job, p, &result);
    // A failed sync can still produce a useful error report.
    *published = report.values["logFile"].as_str().map(PathBuf::from);
    finished?;
    result
}

#[cfg(all(test, unix))]
#[test]
fn finish_handles_non_utf8_file_error_paths() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    let mut report = Report::new(true);
    let job = Job::default();
    let progress = Progress::default();
    let raw = PathBuf::from(OsString::from_vec(b"caf\xe9.txt".to_vec()));
    progress
        .file_errors
        .lock_ok()
        .insert((0, raw), "permission denied".into());
    report.finish(&job, &progress, &Ok(())).unwrap();
    let errors = report.values["fileErrors"].as_array().unwrap();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0]["pair"], 1);
    assert_eq!(errors[0]["path"], "caf\u{fffd}.txt");
    assert_eq!(errors[0]["error"], "permission denied");
}
