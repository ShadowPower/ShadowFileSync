use super::*;

// Keep path text contiguous, without a separate allocation for every row.
// The picker can outlive the plan. Only copy the values needed for export.
struct CsvRow {
    end: usize,
    pair: usize,
    sizes: [Option<u64>; 2],
    label: &'static str,
    active: bool,
}

impl Plan {
    pub fn prepare_csv(&self) -> Result<impl FnOnce(PathBuf) -> Result<()> + use<>> {
        let mut names = String::with_capacity(self.rows.len().saturating_mul(32));
        let mut rows = Vec::with_capacity(self.rows.len());
        for row in &self.rows {
            if row.diff == Diff::Moved || row.changes_name() {
                names.push_str(&row.path_label());
            } else {
                names.push_str(&row.rel.to_string_lossy());
            }
            rows.push(CsvRow {
                end: names.len(),
                pair: row.pair,
                sizes: row
                    .sides
                    .each_ref()
                    .map(|side| side.as_ref().filter(|s| !s.dir).map(|s| s.size)),
                label: if row.omitted {
                    "临时排除"
                } else if row.diff == Diff::Equal {
                    "相同"
                } else {
                    row.label(row.action)
                },
                active: row.active(),
            });
        }
        let protected: Vec<_> = self
            .pairs
            .iter()
            .flat_map(|pair| &pair.roots)
            .chain(self.external_targets.keys())
            .chain(self.vaults.paths())
            .chain(std::iter::once(&self.data))
            .cloned()
            .collect();
        let monitored = self.job.monitor.directories.clone();
        let at = self.at;
        Ok(move |path: PathBuf| {
            let name = path.file_name().context("请指定 CSV 文件名")?;
            let parent = path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new("."))
                .canonicalize()?;
            let target = parent.join(name);
            ensure!(
                !protected.iter().any(|root| roots::overlap(root, &target)),
                "CSV 文件不能与同步目录、链接目标、版本目录或应用数据重叠"
            );
            for phrase in monitored {
                let (root, _) = roots::Anchor::locate(&phrase, at)?;
                ensure!(
                    !roots::overlap(&root, &target),
                    "CSV 文件不能位于监视目录中"
                );
            }
            let mut out = tempfile::NamedTempFile::new_in(&parent)?;
            {
                let mut csv = std::io::BufWriter::new(out.as_file_mut());
                writeln!(
                    csv,
                    "\u{feff}文件夹对,相对路径,左侧字节,右侧字节,操作,已选\r"
                )?;
                let mut start = 0;
                for row in rows {
                    let name = &names[start..row.end];
                    start = row.end;
                    write!(csv, "{},\"", row.pair + 1)?;
                    if name.trim_start().starts_with(['=', '+', '-', '@']) {
                        csv.write_all(b"'")?;
                    }
                    for part in name.split_inclusive('"') {
                        csv.write_all(part.as_bytes())?;
                        if part.ends_with('"') {
                            csv.write_all(b"\"")?;
                        }
                    }
                    csv.write_all(b"\"")?;
                    for size in row.sizes {
                        csv.write_all(b",")?;
                        if let Some(size) = size {
                            write!(csv, "{size}")?;
                        }
                    }
                    writeln!(csv, ",{},{}\r", row.label, row.active)?;
                }
                csv.flush()?;
            }
            out.as_file().sync_all()?;
            out.persist(&target)?;
            crate::safety::sync_parent_dir(&target);
            Ok(())
        })
    }

    pub fn export_csv(&self, path: &Path) -> Result<()> {
        self.prepare_csv()?(path.to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csv_snapshot_survives_plan_replacement() {
        let temp = tempfile::tempdir().unwrap();
        let left = temp.path().join("left");
        fs::create_dir(&left).unwrap();
        fs::write(left.join("original"), "before").unwrap();
        let mut job = Job::default();
        job.pairs[0].left = left.display().to_string();
        let plan = compare(job, &temp.path().join("data"), &Progress::default()).unwrap();
        let write = plan.prepare_csv().unwrap();
        drop(plan);
        fs::rename(left.join("original"), left.join("renamed")).unwrap();
        let target = temp.path().join("export.csv");
        write(target.clone()).unwrap();
        assert!(fs::read_to_string(target).unwrap().contains("original"));
    }

    #[test]
    fn csv_escapes_quotes_formula_and_empty_side_in_snapshot() {
        let tmp = tempfile::tempdir().unwrap();
        let left = tmp.path().join("left");
        fs::create_dir(&left).unwrap();
        fs::write(left.join("entry"), "abc").unwrap();
        let mut job = Job::default();
        job.pairs[0].left = left.display().to_string();
        let mut plan = compare(job, &tmp.path().join("data"), &Progress::default()).unwrap();
        plan.rows[0].rel = " =\"字\"".into();
        plan.rows[0].omitted = true;
        let write = plan.prepare_csv().unwrap();
        plan.rows[0].omitted = false;
        let path = tmp.path().join("out.csv");
        write(path.clone()).unwrap();
        let csv = fs::read_to_string(path).unwrap();
        assert!(csv.starts_with('\u{feff}'));
        assert!(
            csv.ends_with("\r\n1,\"' =\"\"字\"\"\",3,,临时排除,false\r\n"),
            "{csv}"
        );
    }

    fn fail_after_archive(vault: Option<&Path>, collision: bool) {
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().join("data");
        let left = temp.path().join("left");
        let right = temp.path().join("right");
        fs::create_dir(&left).unwrap();
        fs::create_dir(&right).unwrap();
        fs::write(left.join("entry"), "replacement").unwrap();
        fs::write(right.join("entry"), "original").unwrap();
        let mut job = Job {
            mode: Mode::Mirror,
            compare: Compare::Content,
            ..Default::default()
        };
        job.pairs[0].left = left.display().to_string();
        job.pairs[0].right = right.display().to_string();
        job.protection.deletion = Deletion::Versions;
        if let Some(path) = vault {
            job.protection.folder = path.display().to_string();
        }
        let p = Progress::default();
        let plan = compare(job, &data, &p).unwrap();
        let root = &plan.pairs[0].roots[1];
        let dst = root.join("entry");
        let row = plan.rows.iter().find(|r| r.active()).unwrap();
        let writers = dir_lock::Writers::hold([root], &p).unwrap();
        let archives = Archives::prepare(
            &plan,
            &[row],
            &Default::default(),
            &mut Default::default(),
            &p,
        )
        .unwrap();
        let error = plan
            .publish(row, &archives, &p, &dst, |replace| {
                assert_eq!(replace, vault.is_some());
                if replace {
                    assert_eq!(fs::read(&dst).unwrap(), b"original");
                } else {
                    assert!(!dst.exists());
                    if collision {
                        fs::write(&dst, "another writer").unwrap();
                    }
                }
                bail!("injected publication failure")
            })
            .unwrap_err();
        let detail = format!("{error:#}");
        assert!(detail.contains("injected publication failure"), "{detail}");
        assert_eq!(detail.contains("回滚失败"), collision, "{detail}");
        assert_eq!(
            fs::read_to_string(&dst).unwrap(),
            if collision {
                "another writer"
            } else {
                "original"
            }
        );
        archives
            .finish(
                false,
                false,
                &p,
                &plan,
                &mut Workers::new(false),
                &writers,
                Default::default(),
            )
            .unwrap();
        drop(writers);
        let versions = versions::list(&plan.job, 0, &data).unwrap();
        if collision || vault.is_some() {
            assert_eq!(versions.len(), 1);
            let recovered = versions[0].restore(&data, &p).unwrap();
            assert_eq!(fs::read(recovered).unwrap(), b"original");
        } else {
            assert!(versions.is_empty());
            assert!(!data.join("versions").exists());
        }
    }

    #[test]
    fn rolled_back_version_is_not_indexed_and_collision_preserves_both_entries() {
        fail_after_archive(None, false);
        fail_after_archive(None, true);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn failed_publication_after_cross_device_archive_keeps_original_in_place() {
        use std::os::unix::fs::MetadataExt;
        let Ok(vault) = tempfile::tempdir_in("/dev/shm") else {
            return;
        };
        if fs::metadata(vault.path()).unwrap().dev()
            != fs::metadata(std::env::temp_dir()).unwrap().dev()
        {
            fail_after_archive(Some(vault.path()), false);
        }
    }

    #[test]
    fn history_save_continues_past_unwritable_indexes() {
        let temp = tempfile::tempdir().unwrap();
        let p = Progress::default();
        let mut job = Job {
            mode: Mode::TwoWay,
            pairs: vec![],
            ..Default::default()
        };
        for i in 0..3 {
            let [left, right] = ["L", "R"].map(|side| {
                let dir = temp.path().join(format!("{side}{i}"));
                fs::create_dir(&dir).unwrap();
                dir.display().to_string()
            });
            job.pairs.push(crate::model::Pair {
                left,
                right,
                ..Default::default()
            });
        }
        let plan = compare(job, &temp.path().join("data"), &p).unwrap();
        for pair in &plan.pairs[..2] {
            fs::create_dir_all(&pair.file).unwrap();
        }
        let error = plan
            .save_history(&[], true, &dir_lock::Writers::default(), &p)
            .unwrap_err();
        let message = format!("{error:#}");
        assert!(
            message.contains("第 1 组") && message.contains("第 2 组"),
            "{message}"
        );
        assert!(plan.pairs[2].file.is_file());
    }

    #[cfg(unix)]
    #[test]
    fn smb_reset_before_writer_close_uses_source_time() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("out");
        let mut tmp = transfer::stage(&target).unwrap();
        tmp.write_all(b"data").unwrap();
        tmp.as_file().sync_all().unwrap();
        let requested = std::time::UNIX_EPOCH + Duration::from_secs(1700000000);
        let staged = Staged::capture_with_time(tmp, Some(requested)).unwrap();
        staged.publish(&target, false).unwrap();
        assert_eq!(target.metadata().unwrap().modified().unwrap(), requested);
        assert_eq!(fs::read(target).unwrap(), b"data");
    }

    #[test]
    fn closing_writer_timestamp_reset_is_repaired_only_on_original() {
        let dir = tempfile::tempdir().unwrap();
        let tmp = transfer::stage(&dir.path().join("out")).unwrap();
        let mut staged = Staged::capture(tmp).unwrap();
        let reset = std::time::UNIX_EPOCH + Duration::from_secs(1700000000);
        File::options()
            .write(true)
            .open(staged.path())
            .unwrap()
            .set_modified(reset)
            .unwrap();
        staged.finish_time(false).unwrap();
        staged.check().unwrap();
        fs::rename(staged.path(), dir.path().join("old")).unwrap();
        File::create(staged.path())
            .unwrap()
            .set_modified(reset)
            .unwrap();
        assert!(staged.finish_time(false).is_err());
        assert_eq!(
            fs::metadata(staged.path()).unwrap().modified().unwrap(),
            reset
        );
    }

    #[test]
    fn replaced_stage_rejected_even_with_identical_size_and_time() {
        let dir = tempfile::tempdir().unwrap();
        let mut tmp = transfer::stage(&dir.path().join("out")).unwrap();
        tmp.write_all(b"abc").unwrap();
        let staged = Staged::capture(tmp).unwrap();
        staged.check().unwrap();
        fs::rename(staged.path(), dir.path().join("old")).unwrap();
        let mut new = File::create(staged.path()).unwrap();
        new.write_all(b"xyz").unwrap();
        new.set_modified(staged.time).unwrap();
        drop(new);
        assert!(staged.check().is_err());
        let replacement = staged.path().to_path_buf();
        assert!(staged.publish(&dir.path().join("out"), false).is_err());
        assert_eq!(fs::read(replacement).unwrap(), b"xyz");
        assert!(!dir.path().join("out").exists());
    }
}
