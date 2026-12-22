//! Atomic, user-selected reports. Expiry uses a local ledger, never a
//! directory wildcard or a filename supplied by an imported job.
pub mod latest;
mod render;
mod report;
use crate::{
    engine::roots::Anchor,
    model::{Job, LogFormat, write_json},
    paths,
};
use anyhow::{Context, Result, ensure};
use chrono::Local;
pub use report::{Report, apply_desktop};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{BufWriter, Read, Write},
    path::{Path, PathBuf},
};
use twox_hash::XxHash3_128;

pub fn is_report_path(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            ["html", "txt", "json"]
                .iter()
                .any(|candidate| ext.eq_ignore_ascii_case(candidate))
        })
}

fn is_offline(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause.downcast_ref::<std::io::Error>().is_some_and(|e| {
            use std::io::ErrorKind::*;
            matches!(
                e.kind(),
                NotConnected
                    | NetworkUnreachable
                    | HostUnreachable
                    | ConnectionAborted
                    | ConnectionReset
                    | TimedOut
                    | StaleNetworkFileHandle
            ) || cfg!(windows)
                && matches!(
                    e.raw_os_error(),
                    Some(21 | 53 | 55 | 64 | 67 | 121 | 1167 | 1201 | 1231)
                )
                || cfg!(target_os = "macos")
                    && matches!(e.raw_os_error(), Some(6 | 19 | 57 | 60 | 64 | 65))
        })
    })
}

pub fn directory(job: &Job, jobs: &[Job], data: &Path, at: paths::Instant) -> Result<PathBuf> {
    let default = job.log.folder.is_empty();
    let raw = if default {
        data.join("Logs")
            .to_str()
            .context("日志目录编码无效")?
            .to_owned()
    } else {
        job.log.folder.clone()
    };
    let (dir, anchor) = Anchor::locate(&raw, at).context("无法访问日志目录")?;
    ensure!(default || dir == anchor.path(), "日志目录不存在");
    for task in jobs {
        for path in task
            .pairs
            .iter()
            .flat_map(|q| [&q.left, &q.right])
            .filter(|path| !path.trim().is_empty())
            .chain(&task.monitor.directories)
        {
            if crate::engine::remote::is_remote(path) {
                continue;
            }
            let (root, root_anchor) = match Anchor::locate(path, at) {
                Ok(located) => located,
                Err(e) if is_offline(&e) => continue,
                Err(e) => return Err(e),
            };
            ensure!(
                !crate::engine::roots::overlap(&dir, &root)
                    && !anchor.alias_overlap(&dir, &root_anchor, &root),
                "日志目录不能位于同步或监视目录中"
            );
        }
    }
    if default {
        fs::create_dir_all(&dir)?;
        ensure!(dir.canonicalize()? == dir, "日志路径已改变");
    }
    Ok(dir)
}

pub struct Output {
    path: PathBuf,
    tmp: tempfile::NamedTempFile,
    format: LogFormat,
    retention: Option<Retention>,
}

impl Output {
    fn create(job: &Job, data: &Path, at: paths::Instant, started: paths::Instant) -> Result<Self> {
        let dir = directory(job, std::slice::from_ref(job), data, at)?;
        let ext = match job.log.format {
            LogFormat::Json => "json",
            LogFormat::Text => "txt",
            LogFormat::Html => "html",
        };
        let path = dir.join(format!(
            "ShadowFileSync-{}-{}.{ext}",
            started.format("%Y%m%d-%H%M%S-%f"),
            std::process::id()
        ));
        let tmp = tempfile::NamedTempFile::new_in(&dir).context("无法在日志目录写入文件")?;
        let retention = if job.log.keep_days == 0 {
            None
        } else {
            let key = serde_json::to_vec(&(
                &dir,
                &job.name,
                job.pairs
                    .iter()
                    .map(|p| (&p.left, &p.right))
                    .collect::<Vec<_>>(),
            ))?;
            let ledger = data
                .join("log-index")
                .join(format!("{:032x}.json", XxHash3_128::oneshot(&key)));
            Some(Retention {
                ledger,
                days: job.log.keep_days,
            })
        };
        Ok(Self {
            path,
            tmp,
            format: job.log.format,
            retention,
        })
    }

    fn save(
        mut self,
        report: &mut serde_json::Value,
        items: Option<&[report::Detail]>,
        excluded: Option<&[crate::engine::Excluded]>,
    ) -> Result<()> {
        let retention = self.retention.take();
        let written = Self::publish(
            &mut self.tmp,
            report::Document {
                values: report,
                items,
                excluded,
            },
            self.format,
        )
        .and_then(|meta| {
            self.tmp
                .persist_noclobber(&self.path)
                .context("无法保存日志")?;
            crate::safety::sync_parent_dir(&self.path);
            Ok(meta)
        });
        let (len, digest) = match written {
            Ok(meta) => meta,
            Err(error) => {
                report["logFile"] = serde_json::Value::Null;
                return Err(error);
            }
        };
        if let Some(retention) = retention {
            retention
                .register_with_meta(&self.path, Local::now().timestamp(), Some((len, digest)))
                .context("日志已保存，但更新保留记录失败")?;
        }
        Ok(())
    }

    fn publish(
        tmp: &mut tempfile::NamedTempFile,
        report: report::Document<'_>,
        format: LogFormat,
    ) -> Result<(u64, [u8; 16])> {
        struct HashingWriter<W> {
            inner: W,
            hash: XxHash3_128,
            len: u64,
        }
        impl<W: Write> Write for HashingWriter<W> {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                let n = self.inner.write(buf)?;
                self.hash.write(&buf[..n]);
                self.len += n as u64;
                Ok(n)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                self.inner.flush()
            }
        }
        let mut writer = HashingWriter {
            inner: BufWriter::new(tmp.as_file_mut()),
            hash: XxHash3_128::new(),
            len: 0,
        };
        render::write(&mut writer, report, format)?;
        writer.flush()?;
        let len = writer.len;
        let digest = writer.hash.finish_128().to_le_bytes();
        writer.inner.get_ref().sync_all()?;
        Ok((len, digest))
    }
}

struct Retention {
    ledger: PathBuf,
    days: u32,
}

#[derive(Serialize, Deserialize)]
struct Entry {
    name: String,
    time: i64,
    len: u64,
    digest: [u8; 16],
}

fn digest(path: &Path) -> Result<[u8; 16]> {
    let mut input = crate::safety::open_read_nofollow(path)?;
    let mut hash = XxHash3_128::new();
    let mut buffer = [0; 16384];
    loop {
        let n = input.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        hash.write(&buffer[..n]);
    }
    Ok(hash.finish_128().to_le_bytes())
}

impl Retention {
    #[cfg(test)]
    fn register(&self, file: &Path, time: i64) -> Result<()> {
        self.register_with_meta(file, time, None)
    }

    fn register_with_meta(
        &self,
        file: &Path,
        time: i64,
        precomputed: Option<(u64, [u8; 16])>,
    ) -> Result<()> {
        let parent = file.parent().context("无日志目录")?;
        fs::create_dir_all(self.ledger.parent().unwrap())?;
        let _guard = crate::lock::Exclusive::open_wait(
            &self.ledger.with_extension("lock"),
            std::time::Duration::from_secs(3),
        )
        .context("日志保留记录正由其他进程更新")?;
        let mut entries: Vec<Entry> = if self.ledger.try_exists()? {
            serde_json::from_slice(&crate::safety::read_limited(
                &self.ledger,
                crate::safety::MAX_LEDGER_BYTES,
            )?)?
        } else {
            Vec::new()
        };
        let cutoff = time.saturating_sub(i64::from(self.days) * 86400);
        let mut error = None;
        entries.retain(|e| {
            if e.time >= cutoff {
                return true;
            }
            let name = Path::new(&e.name);
            if !e.name.starts_with("ShadowFileSync-")
                || name.file_name() != Some(name.as_os_str())
                || !matches!(
                    name.extension().and_then(|v| v.to_str()),
                    Some("html" | "txt" | "json")
                )
            {
                return false;
            }
            let path = parent.join(name);
            if file == path {
                return false;
            }
            let removed = (|| -> Result<()> {
                let meta = match fs::symlink_metadata(&path) {
                    Ok(meta) => meta,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                    Err(e) => return Err(e.into()),
                };
                if meta.is_file() && meta.len() == e.len && digest(&path)? == e.digest {
                    fs::remove_file(&path)?;
                }
                Ok(())
            })();
            if let Err(e) = removed {
                error = Some(e);
                return true;
            }
            false
        });
        let (len, file_digest) = match precomputed {
            Some(meta) => meta,
            None => (fs::metadata(file)?.len(), digest(file)?),
        };
        entries.push(Entry {
            name: file
                .file_name()
                .unwrap()
                .to_str()
                .context("日志文件名无效")?
                .to_owned(),
            time,
            len,
            digest: file_digest,
        });
        crate::model::write_json_limited(&self.ledger, &entries, crate::safety::MAX_LEDGER_BYTES)?;
        if let Some(e) = error {
            return Err(e);
        }
        Ok(())
    }
}

pub fn export_records(path: &Path, records: &[&crate::model::Record]) -> Result<()> {
    let format = match path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default()
        .to_lowercase()
        .as_str()
    {
        "txt" => LogFormat::Text,
        "html" => LogFormat::Html,
        "json" | "" => return write_json(path, &records),
        _ => anyhow::bail!("请使用 .json、.html 或 .txt 扩展名"),
    };
    let dir = path
        .parent()
        .filter(|v| !v.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    {
        let mut out = BufWriter::new(tmp.as_file_mut());
        render::records(&mut out, records, format)?;
        out.flush()?;
    }
    tmp.as_file().sync_all()?;
    tmp.persist(path)?;
    crate::safety::sync_parent_dir(path);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expiry_preserves_changed_unregistered_and_foreign_reports() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let managed = Retention {
            ledger: dir.join("index.json"),
            days: 1,
        };
        let other = Retention {
            ledger: dir.join("other.json"),
            days: 1,
        };
        let create = |name: &str| {
            let path = dir.join(format!("ShadowFileSync-{name}.txt"));
            fs::write(&path, "saved").unwrap();
            path
        };
        let old = create("old");
        let changed = create("changed");
        let foreign = create("foreign");
        let unregistered = create("unregistered");
        managed.register(&old, 1).unwrap();
        managed.register(&changed, 1).unwrap();
        other.register(&foreign, 1).unwrap();
        fs::write(&changed, "other").unwrap();
        let new = create("new");
        managed.register(&new, 90000).unwrap();
        assert!(!old.exists());
        assert_eq!(fs::read(&changed).unwrap(), b"other");
        assert!(new.exists() && foreign.exists() && unregistered.exists());
    }

    #[test]
    fn desktop_export_handles_markup_and_line_breaks() {
        let tmp = tempfile::tempdir().unwrap();
        let record = crate::model::Record {
            job: "<b> & B".into(),
            message: "<script>\nnew line".into(),
            ..Default::default()
        };
        let file = tmp.path().join("report.HTML");
        export_records(&file, &[&record]).unwrap();
        let html = fs::read_to_string(file).unwrap();
        assert!(html.contains("&lt;b&gt; &amp; B") && html.contains("&lt;script&gt;\nnew line"));
        assert!(!html.contains("<script>"));
        let file = tmp.path().join("report.txt");
        export_records(&file, &[&record]).unwrap();
        assert!(fs::read_to_string(file).unwrap().contains(&record.message));
    }

    #[test]
    fn directory_ignores_offline_roots_of_other_jobs() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        let left = tmp.path().join("left");
        let right = tmp.path().join("right");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&left).unwrap();
        fs::create_dir_all(&right).unwrap();

        let mut healthy = Job {
            name: "healthy".into(),
            ..Default::default()
        };
        healthy.log.enabled = true;
        healthy.pairs[0].left = left.to_string_lossy().into_owned();
        healthy.pairs[0].right = right.to_string_lossy().into_owned();

        let mut offline = Job {
            name: "removable".into(),
            ..Default::default()
        };
        offline.pairs[0].left = left.to_string_lossy().into_owned();
        offline.pairs[0].right = format!("[ShadowFileSyncMissingVol{}]/backup", std::process::id());

        let dir = directory(&healthy, &[healthy.clone(), offline], &data, Local::now()).unwrap();
        assert_eq!(dir, data.join("Logs").canonicalize().unwrap());

        let nested_log = left.join("logs");
        fs::create_dir_all(&nested_log).unwrap();
        let mut overlapping = healthy;
        overlapping.log.folder = nested_log.to_string_lossy().into_owned();
        assert!(directory(&overlapping, &[overlapping.clone()], &data, Local::now()).is_err());
    }
}
