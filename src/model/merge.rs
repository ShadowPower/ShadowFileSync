//! Merge configuration only. Runtime records always belong to the original tasks.
use super::*;
use std::{collections::HashMap, hash::Hash};

fn most_common<T: Eq + Hash>(values: &[T]) -> &T {
    let mut counts = HashMap::new();
    for v in values {
        *counts.entry(v).or_insert(0usize) += 1;
    }
    // A tie goes to the first folder pair in selection order.
    values.iter().rev().max_by_key(|v| counts[*v]).unwrap()
}

impl Period {
    pub(crate) fn covers(&self, other: &Self) -> bool {
        self == other
            || matches!(
                (self, other),
                (_, Self::Today | Self::Days(0)) | (Self::Year, Self::Month)
            )
            || matches!((self, other), (Self::Days(a), Self::Days(b)) if a >= b)
    }
}

impl Masks {
    pub(crate) fn covers(all: &str, part: &str) -> bool {
        mask::covers(all, part, true)
    }

    // Prefer preserving the user's original expressions in separate
    // layers. Only expand a union when the two XML slots do not suffice.
    pub(crate) fn export_intersection(&mut self, other: &Self, expand: bool) -> bool {
        if self.intersect(other) {
            self.normalize_empty_bounds();
            return true;
        }
        if !expand {
            return false;
        }
        let Some(items) = mask::intersection(&self.include, &other.include) else {
            return false;
        };
        let mut rest = other.clone();
        rest.include = "*".into();
        if !self.intersect(&rest) {
            return false;
        }
        if items.is_empty() {
            self.include = "*".into();
            self.exclude = "*".into();
            self.min = None;
            self.max = None;
        } else {
            self.include = items.join("\n");
            self.normalize_empty_bounds();
        }
        true
    }

    fn normalize_empty_bounds(&mut self) {
        if self.min.zip(self.max).is_some_and(|(lo, hi)| lo > hi) {
            self.include = "*".into();
            self.exclude = "*".into();
            self.min = None;
            self.max = None;
        }
    }

    // Fold layers only where the two expressions are exactly representable
    // by a single FFS filter. Never turn an intersection into a union.
    pub(crate) fn intersect(&mut self, other: &Self) -> bool {
        let replace = Self::covers(&self.include, &other.include);
        if !replace && !Self::covers(&other.include, &self.include) {
            return false;
        }
        let time = match (&self.time, &other.time) {
            (Some(a), Some(b)) if a.covers(b) => Some(b.clone()),
            (Some(a), Some(b)) if !b.covers(a) => return false,
            (a, b) => a.clone().or_else(|| b.clone()),
        };
        if replace {
            self.include.clone_from(&other.include);
        }
        if !other.exclude.is_empty() && self.exclude != other.exclude {
            if !self.exclude.is_empty() {
                self.exclude.push('\n');
            }
            self.exclude.push_str(&other.exclude);
        }
        self.min = self.min.max(other.min);
        self.max = self.max.into_iter().chain(other.max).min();
        self.time = time;
        true
    }
}

fn global(job: &Job) -> Option<&Masks> {
    job.global_filter()
}

impl Job {
    pub fn merge(jobs: &[Job]) -> Result<Job> {
        ensure!(jobs.len() >= 2, "请至少选择两份任务配置再合并");
        let first = &jobs[0];
        let first_masks = global(first);
        let same_filter = jobs.iter().all(|j| global(j) == first_masks);
        let mut out = first.clone();
        out.name = format!("{} 等 {} 个任务", first.name, jobs.len());
        out.pairs.clear();
        let mut comparisons = Vec::new();
        let mut syncs = Vec::new();
        let mut notes = Vec::new();
        let mut warnings = Vec::new();
        for job in jobs {
            ensure!(
                job.migration.is_some() == first.migration.is_some(),
                "原生和迁移任务的时间判断不同，请分别导入"
            );
            ensure!(
                job.filters == first.filters,
                "「{}」的本机过滤设置与首个任务不同，请分别导入",
                job.name
            );
            ensure!(
                job.tolerance == first.tolerance
                    && job.exact_content == first.exact_content
                    && job.detect_moves == first.detect_moves
                    && job.read_ffs_history == first.read_ffs_history
                    && job.portable_history == first.portable_history,
                "「{}」的时间容差、内容比较、移动识别或历史设置与首个任务不同，请分别导入",
                job.name
            );
            ensure!(
                job.monitor == first.monitor,
                "「{}」的监视目录或等待时间不同，请分别导入",
                job.name
            );
            ensure!(
                (!job.log.enabled && !first.log.enabled) || job.log == first.log,
                "「{}」启用的日志设置与首个任务不同，请分别导入",
                job.name
            );
            if out.log.folder.is_empty() && !job.log.folder.is_empty() {
                out.log.clone_from(&job.log);
            }
            ensure!(
                job.metadata == first.metadata,
                "「{}」的权限或扩展属性设置与首个任务不同，请分别导入",
                job.name
            );
            ensure!(
                job.allow_external_links == first.allow_external_links,
                "「{}」的外部链接访问设置与首个任务不同，请分别导入",
                job.name
            );
            out.verify |= job.verify;
            out.lock_directories |= job.lock_directories;
            out.copy_locked |= job.copy_locked;
            out.background_priority |= job.background_priority;
            out.continue_on_error &= job.continue_on_error;
            out.skip_conflicts &= job.skip_conflicts;
            out.stop_on_difference |= job.stop_on_difference;
            out.retry_count = out.retry_count.max(job.retry_count);
            out.retry_delay = out.retry_delay.max(job.retry_delay);
            if let Some(m) = &job.migration {
                if !m.notes.is_empty() {
                    notes.push(m.notes.as_str());
                }
                for warning in &m.warnings {
                    warnings.push(format!("{}，{warning}", job.name));
                }
            }
            for (i, pair) in job.pairs.iter().enumerate() {
                if pair.left.trim().is_empty() && pair.right.trim().is_empty() {
                    continue;
                }
                let mut pair = pair.clone();
                let local = &mut pair.local;
                let (shift, more) =
                    if local.shift_minutes.is_some() || !local.additional_shifts.is_empty() {
                        (
                            local.shift_minutes.unwrap_or(job.shift_minutes),
                            local.additional_shifts.clone(),
                        )
                    } else {
                        (job.shift_minutes, job.additional_shifts.clone())
                    };
                comparisons.push((job.compare_for(i), job.links_for(i), shift, more));
                let mode = job.mode_for(i);
                syncs.push((
                    mode,
                    (mode == Mode::Custom).then(|| local.custom.unwrap_or(job.custom)),
                    (mode == Mode::Changes).then(|| local.changes.unwrap_or(job.changes)),
                    job.protection_for(i).clone(),
                ));
                if !same_filter && let Some(mask) = global(job) {
                    if let Some(existing) = &mut local.masks {
                        if !existing.intersect(mask) {
                            local.extra_masks.push(mask.clone());
                        }
                    } else {
                        local.masks = Some(mask.clone());
                    }
                }
                out.pairs.push(pair);
            }
        }
        ensure!(!out.pairs.is_empty(), "所选任务没有可合并的文件夹对");
        let comparison = most_common(&comparisons);
        (
            out.compare,
            out.links,
            out.shift_minutes,
            out.additional_shifts,
        ) = comparison.clone();
        let sync = most_common(&syncs);
        out.mode = sync.0;
        if let Some(custom) = sync.1 {
            out.custom = custom;
        }
        if let Some(changes) = sync.2 {
            out.changes = changes;
        }
        out.protection = sync.3.clone();
        for ((pair, cmp), group) in out.pairs.iter_mut().zip(&comparisons).zip(&syncs) {
            let local = &mut pair.local;
            let own = cmp != comparison;
            local.compare = own.then_some(cmp.0);
            local.links = own.then_some(cmp.1);
            local.shift_minutes = own.then_some(cmp.2);
            local.additional_shifts = if own { cmp.3.clone() } else { Vec::new() };
            let own = group != sync;
            local.mode = own.then_some(group.0);
            local.custom = group.1.filter(|_| own);
            local.changes = group.2.filter(|_| own);
            local.protection = own.then(|| group.3.clone());
        }
        if !same_filter {
            out.inherited_filter = None;
        }
        if let Some(m) = &mut out.migration {
            if !same_filter {
                m.masks = None;
            }
            m.notes = notes.join("\n\n");
            let policy = if out.continue_on_error {
                "继续独立复制"
            } else {
                "停止任务"
            };
            let retry = if out.retry_count == 0 {
                "不自动重试".into()
            } else {
                format!(
                    "每隔 {} 秒重试，最多 {} 次",
                    out.retry_delay, out.retry_count
                )
            };
            warnings.push(format!(
                "合并后{retry}。目录创建、读取或暂存失败时{policy}。"
            ));
            m.warnings = warnings;
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(name: &str) -> Job {
        Job {
            name: name.to_owned(),
            pairs: vec![Pair {
                left: format!("left-{name}"),
                right: format!("right-{name}"),
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    #[test]
    fn most_common_settings_become_defaults_and_exceptions_survive() {
        use Direction::*;
        let mut a = task("A");
        a.mode = Mode::Custom;
        a.custom = [Right, Skip, Left, Left, Left];
        a.compare = Compare::Time;
        a.shift_minutes = 30;
        a.additional_shifts = vec![60, 120];
        a.links = LinkMode::Direct;
        a.retry_count = 4;
        a.continue_on_error = true;
        a.pairs[0].local.io.workers = 7;
        let mut b = task("B");
        b.pairs.push(Pair::default());
        b.pairs.push(task("C").pairs.remove(0));
        b.compare = Compare::Content;
        b.mode = Mode::Changes;
        b.changes.0[0][1] = Skip;
        b.protection.deletion = Deletion::Versions;
        b.retry_delay = 8;
        b.verify = true;
        let merged = Job::merge(&[a.clone(), b.clone()]).unwrap();
        assert_eq!(merged.pairs.len(), 3);
        assert_eq!(merged.mode, Mode::Changes);
        assert_eq!(merged.compare, Compare::Content);
        assert_eq!(merged.changes_for(1), Some(b.changes));
        assert_eq!(merged.pairs[1].local, Overrides::default());
        assert_eq!(merged.mode_for(0), Mode::Custom);
        assert_eq!(merged.compare_for(0), Compare::Time);
        assert_eq!(merged.links_for(0), LinkMode::Direct);
        assert_eq!(merged.protection_for(0), &a.protection);
        let local = &merged.pairs[0].local;
        assert_eq!(local.custom, Some(a.custom));
        assert_eq!(local.io.workers, 7);
        assert_eq!(local.shift_minutes, Some(30));
        assert_eq!(local.additional_shifts, a.additional_shifts);
        assert!(!merged.continue_on_error);
        assert!(merged.verify);
        assert_eq!((merged.retry_count, merged.retry_delay), (4, 8));
        assert_eq!(
            serde_json::from_str::<Job>(&serde_json::to_string(&merged).unwrap()).unwrap(),
            merged
        );
        let mut more = task("D");
        more.pairs = vec![
            Pair {
                left: "a".into(),
                right: "b".into(),
                ..Default::default()
            };
            4
        ];
        let again = Job::merge(&[more, merged]).unwrap();
        assert_eq!(again.changes_for(5), Some(b.changes));
        assert_eq!(again.pairs[4].local.custom, Some(a.custom));
    }

    #[test]
    fn merged_masks_keep_size_range_and_unrelated_periods_separate() {
        let mut local = Masks {
            include: "*.rs".into(),
            exclude: "x/".into(),
            min: Some(3),
            max: Some(100),
            ..Default::default()
        };
        let other = Masks {
            include: "*".into(),
            exclude: "y/".into(),
            min: Some(8),
            max: Some(200),
            time: Some(Period::Month),
        };
        assert!(local.intersect(&other));
        assert_eq!(local.exclude, "x/\ny/");
        assert_eq!(local.include, "*.rs");
        assert_eq!((local.min, local.max), (Some(8), Some(100)));
        let old = local.clone();
        assert!(!local.intersect(&Masks {
            time: Some(Period::Days(5)),
            ..other
        }));
        assert_eq!(local, old);
    }

    #[test]
    fn incompatible_global_settings_require_separate_tasks() {
        let a = task("A");
        let mut b = task("B");
        let blocked = |b: &Job| assert!(Job::merge(&[a.clone(), b.clone()]).is_err());
        b.filters.ignores[0] = true;
        blocked(&b);
        b.filters = a.filters.clone();
        b.tolerance += 1;
        blocked(&b);
        b.tolerance = a.tolerance;
        b.monitor.directories.push("other".into());
        blocked(&b);
        b.monitor = a.monitor.clone();
        b.migration = Some(Migration::default());
        blocked(&b);
        assert!(Job::merge(&[a]).is_err());
        assert!(Job::merge(&[Job::default(), Job::default()]).is_err());
    }

    #[test]
    fn merge_conservatively_enables_lock_directories() {
        let mut a = task("A");
        let mut b = task("B");
        a.lock_directories = false;
        b.lock_directories = true;
        assert!(
            Job::merge(&[a.clone(), b.clone()])
                .unwrap()
                .lock_directories
        );
        assert!(Job::merge(&[b, a.clone()]).unwrap().lock_directories);
        let mut c = task("C");
        c.lock_directories = false;
        assert!(!Job::merge(&[a, c]).unwrap().lock_directories);
    }
}
