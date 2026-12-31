//! Linux small-file read-back. Submit writes together but keep the original
//! source and output open until their bytes have been compared.
use super::*;
use std::os::unix::fs::MetadataExt;

struct Pending {
    tmp: transfer::StageFile,
    copy: transfer::CopyOutput,
}

impl Plan {
    pub(super) fn verified_batch(
        &self,
        rows: &[Operation<'_>],
        commit: &Commit<'_>,
        p: &Progress,
    ) -> Result<Vec<Option<Staged>>> {
        // Share only the first validation pass, as for unverified batches.
        // Recheck the destination parents before creating each stage, and
        // validate the opened source descriptor inside copy_staged.
        let parents = (!p.can_prompt())
            .then(|| CheckedParents::prepare_rows(&self.pairs, rows, p.wait_epoch()));
        let pending = rows
            .par_iter()
            .map(|row| {
                let _file = p.track(self.file_task(row));
                let state = &self.pairs[row.pair];
                let target = row.action.target().unwrap();
                let root = &state.roots[target];
                self.file_step(row, p, |retry| {
                    self.validate_with_parents(
                        row,
                        p,
                        retry,
                        parents.as_ref().filter(|c| !retry && c.is_fresh(p)),
                        [false; 2],
                    )?;
                    row.ensure_parents(self, commit.pending, root, row.path(target), None)?;
                    let dst = root.join(row.path(target));
                    let mut tmp = transfer::stage(&dst)?;
                    let src = row.physical(state, 1 - target, false);
                    let copy = transfer::copy_staged(
                        &src,
                        &mut tmp,
                        row.entry_stamp(1 - target),
                        row.policy(state),
                        transfer::Options {
                            verify: false,
                            flush: false,
                            metadata: self.job.metadata,
                        },
                        true,
                        p,
                    )
                    .with_context(|| format!("暂存失败：{}", dst.display()))?;
                    Ok(Pending { tmp, copy })
                })
            })
            .collect::<Result<Vec<_>>>()?;
        p.check()?;
        let mut volumes = std::collections::HashSet::new();
        for file in pending.iter().flatten() {
            let dev = file.copy.meta.dev();
            if volumes.insert(dev) {
                commit.sync_dev(dev, file.tmp.path())?;
            }
        }
        // Do not publish any of this group until all read-backs have finished.
        rows.par_iter()
            .zip(pending)
            .map(|(row, file)| {
                let Some(file) = file else { return Ok(None) };
                let _file = p.track(self.file_task(row));
                let mut pending = Some(file);
                self.file_step(row, p, |retry| {
                    if retry {
                        // A dialog may have outlived either path. Start over
                        // with the normal per-file validation and verification.
                        return self.prepare(row, true, true, 4, p);
                    }
                    let Pending { mut tmp, mut copy } = pending.take().unwrap();
                    let policy = row.policy(&self.pairs[row.pair]);
                    // Check the original descriptor for delayed write errors too,
                    // including nested mounts not held by the root volume guard.
                    tmp.as_file().sync_all()?;
                    transfer::drop_page_cache(tmp.as_file());
                    transfer::verify_bytes(&mut copy.input, tmp.as_file_mut(), p, policy.buffer)?;
                    let t = row.action.target().unwrap();
                    Staged::capture_local_copy(
                        tmp,
                        copy.meta,
                        row.entry_stamp(1 - t).modified,
                        policy.network_volume[t],
                    )
                })
            })
            .collect()
    }
}
