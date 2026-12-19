//! FreeFileSync versioning.cpp handles removal errors per expired item.
//! A skip keeps its receipt in both catalogs. Index writes and archive
//! publication are never part of the retry loop.
use super::*;

pub(super) struct Retention<'a> {
    pub plan: &'a Plan,
    pub pair: usize,
    pub p: &'a Progress,
}

impl Retention<'_> {
    // Verify before every removal, including after an interactive wait.
    // A failed guard is fatal: an uncertain result must not be replayed.
    fn remove(
        &self,
        path: &Path,
        replayable: bool,
        mut verify: impl FnMut(bool) -> Result<()>,
        unlink: impl Fn() -> Result<bool>,
    ) -> Result<bool> {
        let p = self.p;
        let mut attempted = false;
        loop {
            let mut attempt = || {
                p.check()?;
                let retrying = attempted;
                attempted = false;
                verify(retrying)
                    .map_err(|e| anyhow::anyhow!("无法确认过期版本 {}：{e:#}", path.display()))?;
                p.check()?;
                attempted = true;
                unlink()
            };
            let result = if replayable {
                retry::run(&self.plan.job, p, attempt)
            } else {
                attempt()
            };
            let error = match result {
                Ok(removed) => return Ok(removed),
                Err(error) => error.context(format!("清理过期版本失败：{}", path.display())),
            };
            if !attempted || !(self.plan.job.continue_on_error || p.can_prompt()) {
                return Err(error);
            }
            p.check()?;
            if let Err(changed) = verify(true) {
                return Err(error).context(format!("无法核实删除结果：{changed:#}"));
            }
            if !self
                .plan
                .retry_or_skip(p, self.pair, path, "清理过期版本", error, replayable)?
            {
                // A dialog may stay open while a different writer arrives.
                // Do not publish the retained catalog under a stale lease.
                if !self.plan.job.continue_on_error {
                    verify(true)?;
                }
                return Ok(false);
            }
        }
    }

    pub fn local(
        &self,
        root: &Path,
        path: &Path,
        stamp: &Stamp,
        writers: &dir_lock::Writers,
        buffer: usize,
    ) -> Result<bool> {
        let abs = root.join(path);
        let mut saved = stamp.clone();
        // Local receipts may lack a hash. Pin the bytes before automatic
        // retries or, on the interactive path, just before opening the dialog.
        let automatic = self.plan.job.retry_count > 0;
        let interactive = self.p.can_prompt() && !self.plan.job.continue_on_error;
        self.remove(
            path,
            !stamp.dir && !stamp.foreign_link,
            |again| {
                if again {
                    writers.verify_root(root)?;
                }
                if saved.hash.is_none()
                    && saved.extra().link.is_none()
                    && (automatic || again && interactive)
                {
                    validate(root, path, Some(stamp), self.p, false, buffer)?;
                    saved.hash = Some(fingerprint(&abs, self.p, buffer)?);
                    validate(root, path, Some(stamp), self.p, false, buffer)?;
                } else {
                    validate(root, path, Some(&saved), self.p, true, buffer)?;
                }
                writers.verify()
            },
            || {
                stamp.unlink(&abs)?;
                Ok(true)
            },
        )
    }

    pub fn remote(
        &self,
        server: &remote::Remote,
        owner: &remote::Remote,
        path: &Path,
        stamp: &Stamp,
    ) -> Result<bool> {
        // Multiple pairs may share one vault. Use the connection with
        // the item's link policy to read it and the lease holder to remove.
        self.remove(
            path,
            stamp.verified_receipt() && stamp.document.is_none(),
            |again| {
                if again {
                    owner.check_root(self.p)?;
                }
                ensure!(server.archive_parents(path)?, "远程版本父目录已改变");
                server.validate(path, Some(stamp), true, self.p)?;
                owner.check_writer()
            },
            || {
                if stamp.document.is_some() {
                    return server.retire_document(path, stamp, self.p);
                }
                owner.remove_checked(path, stamp, self.p)?;
                Ok(true)
            },
        )
    }
}
