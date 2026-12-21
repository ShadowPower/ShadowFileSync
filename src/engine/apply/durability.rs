//! Local write barriers before destructive work and durable history updates.
use super::*;

pub(super) struct Commit<'a> {
    pub archives: &'a Archives,
    pub pending: &'a permissions::Directories,
    pub writers: &'a dir_lock::Writers,
    #[cfg(target_os = "linux")]
    volumes: Vec<(PathBuf, File)>,
}

// A later successful flush cannot absolve an earlier writeback error.
#[derive(Debug)]
pub(super) struct FlushFailure;
impl std::fmt::Display for FlushFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("无法确认数据已落盘，未更新同步历史。请检查存储设备并重新比较")
    }
}

impl<'a> Commit<'a> {
    pub fn prepare(
        plan: &Plan,
        rows: &[&Row],
        archives: &'a Archives,
        pending: &'a permissions::Directories,
        writers: &'a dir_lock::Writers,
    ) -> Result<Self> {
        #[cfg(target_os = "linux")]
        let volumes = {
            use std::os::unix::fs::MetadataExt;
            use std::os::unix::fs::OpenOptionsExt;
            // Linux reports writeback errors since this descriptor was opened.
            // Keep one per filesystem from before the first file transfer.
            let mut paths = std::collections::HashSet::new();
            for row in rows {
                let Some(t) = row.action.target() else {
                    continue;
                };
                let state = &plan.pairs[row.pair];
                if state.server(t).is_none() {
                    paths.insert(
                        row.volume_root(t, row.action.deletes() || row.moves_only())
                            .unwrap_or(&state.roots[t]),
                    );
                }
                if row.sides[t].is_some()
                    && !row.moves_only()
                    && let Some(base) = archives.local_base(row.pair, t)
                {
                    paths.insert(base);
                }
            }
            let mut devs = std::collections::HashSet::new();
            let mut volumes = Vec::new();
            for path in paths {
                let dir = File::options()
                    .read(true)
                    .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
                    .open(path)
                    .with_context(|| format!("无法打开待写入目录：{}", path.display()))?;
                if devs.insert(dir.metadata()?.dev()) {
                    volumes.push((path.to_owned(), dir));
                }
            }
            volumes
        };
        #[cfg(not(target_os = "linux"))]
        let _ = (plan, rows);
        Ok(Self {
            archives,
            pending,
            writers,
            #[cfg(target_os = "linux")]
            volumes,
        })
    }

    pub fn flush(&self, plan: &Plan, operations: &[Operation<'_>]) -> Result<()> {
        if !operations
            .iter()
            .any(|op| op.completed.get().is_some() || op.partial.load(Relaxed))
        {
            return Ok(());
        }
        #[cfg(target_os = "linux")]
        {
            let _ = plan;
            finish_errors(self.volumes.iter().filter_map(|(path, dir)| {
                rustix::fs::syncfs(dir)
                    .with_context(|| format!("卷落盘失败：{}", path.display()))
                    .err()
            }))
            .context(FlushFailure)
        }
        #[cfg(all(unix, not(target_os = "linux")))]
        {
            use std::os::unix::fs::OpenOptionsExt;
            let mut parents = std::collections::HashSet::new();
            for op in operations {
                if op.completed.get().is_none() && !op.partial.load(Relaxed) {
                    continue;
                }
                let Some(t) = op.action.target() else {
                    continue;
                };
                let state = &plan.pairs[op.pair];
                if state.server(t).is_some() {
                    continue;
                }
                let target = op.physical(state, t, op.action.deletes() || op.moves_only());
                if let Some(parent) = target.parent() {
                    parents.insert(parent.to_owned());
                }
                if op.diff == Diff::Moved
                    && let Some(parent) = state.roots[t].join(op.path(1 - t)).parent()
                {
                    parents.insert(parent.to_owned());
                }
            }
            finish_errors(parents.into_iter().filter_map(|path| {
                // A later directory deletion or rename can retire a parent.
                let result = match File::options()
                    .read(true)
                    .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
                    .open(&path)
                {
                    Err(e) if e.kind() == ErrorKind::NotFound => return None,
                    Err(e) => Err(e),
                    Ok(dir) => crate::safety::flush_directory(&dir),
                };
                result
                    .with_context(|| format!("目录落盘失败：{}", path.display()))
                    .err()
            }))
            .context(FlushFailure)
        }
        #[cfg(not(unix))]
        {
            let _ = plan;
            Ok(())
        }
    }
}
