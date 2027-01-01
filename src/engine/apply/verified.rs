//! Linux small-file read-back. Submit writes together while streaming a source
//! digest so verification only needs to read back each staged output after `syncfs`.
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
        let parents = CheckedParents::prepare_existing_rows(&self.pairs, rows, p)?;
        let pending = rows
            .par_iter()
            .map(|row| {
                let _file = p.track_with(|| self.file_task(row));
                let state = &self.pairs[row.pair];
                let target = row.action.target().unwrap();
                let root = &state.roots[target];
                self.file_step(row, p, |retry| {
                    self.validate_with_parents(
                        row,
                        p,
                        retry,
                        (!retry && parents.is_fresh(p)).then_some(&parents),
                        [false; 2],
                        None,
                    )?;
                    let wait_before = p.wait_epoch();
                    row.ensure_parents(self, commit.pending, root, row.path(target), None)?;
                    let dst = root.join(row.path(target));
                    p.check()?;
                    Self::recheck_stage_parents_if_waited(state, row, target, wait_before, p)?;
                    let mut tmp = transfer::stage(&dst)?;
                    let src = row.physical(state, 1 - target, false);
                    let copy = transfer::copy_staged_hashed(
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
                        true,
                        false,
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
            if commit.has_volume(dev) {
                if volumes.insert(dev) {
                    commit.sync_dev(dev)?;
                }
            } else {
                commit.note_untrusted_mount();
            }
        }
        // Do not publish any of this group until all read-backs have finished.
        rows.par_iter()
            .zip(pending)
            .map(|(row, file)| {
                let Some(file) = file else { return Ok(None) };
                let _file = p.track_with(|| self.file_task(row));
                let mut pending = Some(file);
                self.file_step(row, p, |retry| {
                    if retry {
                        // A dialog may have outlived either path. Start over
                        // with the normal per-file validation and verification.
                        let target = row.action.target().unwrap();
                        let root = &self.pairs[row.pair].roots[target];
                        let wait_before = p.wait_epoch();
                        row.ensure_parents(self, commit.pending, root, row.path(target), None)?;
                        return self.prepare(row, true, true, 4, Some(commit), wait_before, p);
                    }
                    let Pending { mut tmp, copy } = pending.take().unwrap();
                    let policy = row.policy(&self.pairs[row.pair]);
                    // Check the original descriptor for delayed write errors on
                    // nested mounts not held by the pre-opened root volume guard.
                    if !commit.has_volume(copy.meta.dev()) {
                        tmp.as_file().sync_all()?;
                    }
                    let t = row.action.target().unwrap();
                    if let Some(expected) = copy.source_hash {
                        let _verify = p.verifying();
                        transfer::drop_page_cache(tmp.as_file());
                        transfer::verify_file_digest(
                            tmp.as_file_mut(),
                            expected,
                            row.entry_stamp(1 - t).size,
                            p,
                            policy.buffer,
                        )?;
                    } else if let Some(mut input) = copy.input {
                        transfer::drop_page_cache(tmp.as_file());
                        transfer::verify_bytes(&mut input, tmp.as_file_mut(), p, policy.buffer)?;
                    } else {
                        bail!("缺少校验来源句柄或摘要");
                    }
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
