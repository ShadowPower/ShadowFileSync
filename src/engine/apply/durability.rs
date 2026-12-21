//! Local write barriers before destructive work and durable history updates.
use super::*;

pub(super) struct Commit<'a> {
    pub archives: &'a Archives,
    pub pending: &'a permissions::Directories,
    pub writers: &'a dir_lock::Writers,
    #[cfg(target_os = "linux")]
    volumes: Vec<(u64, PathBuf, File)>,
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
                let dev = dir.metadata()?.dev();
                if devs.insert(dev) {
                    volumes.push((dev, path.to_owned(), dir));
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

    #[cfg(target_os = "linux")]
    pub fn sync_dev(&self, dev: u64, fallback: &Path) -> Result<()> {
        if let Some((_, _, dir)) = self.volumes.iter().find(|(d, _, _)| *d == dev) {
            return rustix::fs::syncfs(dir)
                .context("批量落盘失败，尚未提交这批文件")
                .context(FlushFailure);
        }
        let handle = crate::safety::open_read_nofollow(fallback)?;
        rustix::fs::syncfs(handle)
            .context("批量落盘失败，尚未提交这批文件")
            .context(FlushFailure)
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
            finish_errors(self.volumes.iter().filter_map(|(_, path, dir)| {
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
                let root = &state.roots[t];
                for ancestor in target.ancestors().skip(1) {
                    if !ancestor.starts_with(root) {
                        if let Some(parent) = target.parent() {
                            parents.insert(parent.to_owned());
                        }
                        break;
                    }
                    parents.insert(ancestor.to_owned());
                    if ancestor == root {
                        break;
                    }
                }
                if op.diff == Diff::Moved {
                    let moved = state.roots[t].join(op.path(1 - t));
                    for ancestor in moved.ancestors().skip(1) {
                        if !ancestor.starts_with(root) {
                            break;
                        }
                        parents.insert(ancestor.to_owned());
                        if ancestor == root {
                            break;
                        }
                    }
                }
                if op.sides[t].is_some()
                    && !op.moves_only()
                    && let Some(base) = self.archives.local_base(op.pair, t)
                {
                    parents.insert(base.to_owned());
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
