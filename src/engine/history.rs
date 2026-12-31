//! A deferred comparison has never been synchronized. It can recover the
//! original first-run suggestion for an unchanged pair, but must never be
//! used to infer a deletion, a move or a one-sided modification.
use super::*;

#[derive(Clone, Default, Serialize, Deserialize)]
pub(super) struct Snapshot {
    pub synced: History,
    #[serde(default)]
    pub shared: Option<Digest>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub shared_pending: bool,
    pub deferred: History,
    // Failed operations require explicit resolution even when both stamps
    // still match. Only a deliberate exclusion can resume automatically.
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub failed_updates: std::collections::BTreeSet<String>,
}

// The directory pair identifies a baseline independent of its display order.
// Keep the on-disk orientation for compatibility with existing installations.
pub(super) fn location(data: &Path, roots: &[PathBuf; 2]) -> Result<(PathBuf, bool)> {
    let db = data.join("state");
    let normal = db.join(format!("{}.json", transfer::key(roots)?));
    let reverse = db.join(format!("{}.json", transfer::key(&[&roots[1], &roots[0]])?));
    if apply::metadata(&reverse)?.is_none() {
        return Ok((normal, false));
    }
    ensure!(
        apply::metadata(&normal)?.is_none(),
        "同一对目录存在两个方向的同步历史，无法确认最新基准。请备份并核对以下文件，保留一份后重新比较。\n{}\n{}",
        normal.display(),
        reverse.display()
    );
    Ok((reverse, true))
}

pub(super) fn read_file(path: &Path, size: u64) -> Result<Vec<u8>> {
    let mut file = read_nofollow(path)?;
    let mut bytes = Vec::new();
    // Size is only a hint. Bound the initial allocation for sparse files.
    bytes.try_reserve_exact(size.min(64 * 1024 * 1024) as usize)?;
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

impl Snapshot {
    pub fn orient(&mut self, reversed: bool) {
        if reversed {
            for sides in self.synced.values_mut().chain(self.deferred.values_mut()) {
                sides.swap(0, 1);
            }
        }
    }
    pub fn read(bytes: &[u8]) -> Result<Self> {
        // Keep the existing flat format for the common case.
        if let Ok(synced) = serde_json::from_slice::<History>(bytes) {
            return Ok(Self {
                synced,
                shared: None,
                shared_pending: false,
                deferred: History::new(),
                failed_updates: Default::default(),
            });
        }
        let result: Self = serde_json::from_slice(bytes).context("无法读取同步历史")?;
        ensure!(
            result
                .deferred
                .keys()
                .all(|path| !result.synced.contains_key(path)),
            "待处理记录与同步历史重叠"
        );
        Ok(result)
    }
    pub fn save(&self, file: &Path) -> Result<()> {
        if self.deferred.is_empty()
            && self.failed_updates.is_empty()
            && self.shared.is_none()
            && !self.shared_pending
        {
            crate::model::write_json(file, &self.synced)
        } else {
            crate::model::write_json(file, self)
        }
        .context("保存同步历史失败")
    }
    pub fn preserve(&mut self, row: &Row, state: &PairState) {
        let old = row.old_name();
        if let Some(previous) = state.history.get(old) {
            self.synced.insert(old.to_owned(), previous.clone());
        } else if let Some(previous) = state.deferred.get(old) {
            self.deferred.insert(old.to_owned(), previous.clone());
        } else if state.revision.is_none()
            && !state.imported_history()
            && matches!(row.diff, Diff::NewLeft | Diff::NewRight)
            && row.suggested.target().is_some()
            && !row.changes_name()
        {
            self.deferred
                .insert(row.rel.clone(), row.sides.clone().map(Option::unwrap));
        }
    }
}

pub(super) fn same_stored_stamp(a: &Stamp, b: &Stamp) -> bool {
    a.file_id == b.file_id
        && a.extra().archived_utc == b.extra().archived_utc
        && eq_ignoring_file_id(a, b)
}

fn eq_ignoring_file_id(a: &Stamp, b: &Stamp) -> bool {
    let Stamp {
        document,
        extra: _,
        dir,
        size,
        modified,
        file_id: _,
        hash,
        seconds_only,
        foreign_link,
        compared_content,
    } = a;
    *document == b.document
        && a.extra().drive_revision == b.extra().drive_revision
        && *dir == b.dir
        && *size == b.size
        && *modified == b.modified
        && a.extra().raw_mtime == b.extra().raw_mtime
        && *hash == b.hash
        && a.extra().link == b.extra().link
        && *seconds_only == b.seconds_only
        && *foreign_link == b.foreign_link
        && *compared_content == b.compared_content
}

impl Row {
    pub(super) fn suggest(
        &mut self,
        job: &Job,
        pair: &PairState,
        before: Option<&[Stamp; 2]>,
        latest: SystemTime,
    ) {
        let pending = if before.is_none() && !pair.deferred.is_empty() {
            pair.deferred.get(self.old_name())
        } else {
            None
        };
        let unchanged = pending.is_some_and(|pending| {
            !pair.failed_updates.contains(&names::key(self.old_name()))
                && !self.changes_name()
                && names::same_leaf(&self.rel, self.old_name())
                && (0..2).all(|i| {
                    self.sides[i]
                        .as_ref()
                        .is_some_and(|now| eq_ignoring_file_id(now, &pending[i]))
                })
        });
        self.classify(
            job,
            before,
            !unchanged && (pair.revision.is_some() || pair.imported_history()),
            latest,
        );
        if pending.is_some() && !unchanged && self.diff != Diff::Equal {
            self.suggested = Action::Conflict;
            self.choose(Action::Conflict);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, UNIX_EPOCH};

    #[test]
    fn same_time_and_stored_stamp_distinguish_raw_mtime() {
        let base_t = UNIX_EPOCH + Duration::new(1_700_000_000, 123_456_700);
        let mut a = Stamp::local(false, 42, base_t, None);
        a.set_wire_mtime(1_700_000_000, 123_456_701);

        let mut b = Stamp::local(false, 42, base_t, None);
        b.set_wire_mtime(1_700_000_000, 123_456_789);

        let mut a_clone = Stamp::local(false, 42, base_t, None);
        a_clone.set_wire_mtime(1_700_000_000, 123_456_701);

        assert!(!a.same_time(&b));
        assert!(!same_stored_stamp(&a, &b));
        assert!(!eq_ignoring_file_id(&a, &b));

        assert!(a.same_time(&a_clone));
        assert!(same_stored_stamp(&a, &a_clone));
        assert_eq!(a.wire_mtime(), (1_700_000_000, 123_456_701));
    }
}
