//! Recycling is local to the device that owns the file. No network probes
//! or trash directory lookups are needed to scan or copy a new file.
use anyhow::Result;
use std::path::Path;

pub(crate) fn file(path: &Path) -> Result<()> {
    #[cfg(target_os = "linux")]
    if home::put(path)?.is_some() {
        return Ok(());
    }
    #[cfg(target_os = "macos")]
    {
        // Avoid spawning osascript and waking Finder for every overwrite.
        use trash::macos::{DeleteMethod, TrashContextExtMacos};
        objc2::rc::autoreleasepool(|_| {
            let mut ctx = trash::TrashContext::new();
            ctx.set_delete_method(DeleteMethod::NsFileManager);
            ctx.delete(path)
        })?;
    }
    #[cfg(not(target_os = "macos"))]
    trash::delete(path)?;
    Ok(())
}

#[cfg(target_os = "linux")]
pub(crate) mod home {
    use super::*;
    use anyhow::{Context, ensure};
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    use std::fs::{self, DirBuilder, OpenOptions};
    use std::io::{ErrorKind, Write};
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
    use std::path::PathBuf;

    pub(crate) struct Entry {
        data: PathBuf,
        info: PathBuf,
    }

    impl Entry {
        pub(crate) fn rollback(self, original: &Path) -> Result<()> {
            renameat_with(CWD, &self.data, CWD, original, RenameFlags::NOREPLACE)
                .with_context(|| format!("原件保存在回收站 {}", self.data.display()))?;
            fs::remove_file(self.info)?;
            Ok(())
        }
    }

    // Only the home trash on the same volume has a fixed, absolute-path
    // layout. Leave per-mount trash discovery and cross-volume moves to trash.
    pub(crate) fn put(path: &Path) -> Result<Option<Entry>> {
        let Some(base) = directories::BaseDirs::new() else {
            return Ok(None);
        };
        move_into(path, &base.data_dir().join("Trash"))
    }

    fn move_into(path: &Path, trash: &Path) -> Result<Option<Entry>> {
        let meta = fs::symlink_metadata(path)?;
        if !path.is_absolute() || meta.is_dir() || path.starts_with(trash) {
            return Ok(None);
        }
        let files = trash.join("files");
        let info = trash.join("info");
        for dir in [trash, &files, &info] {
            let dir_meta = match fs::symlink_metadata(dir) {
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
                    fs::symlink_metadata(dir)?
                }
                other => other?,
            };
            if dir_meta.dev() != meta.dev() {
                return Ok(None);
            }
            // SAFETY: geteuid has no preconditions.
            ensure!(
                dir_meta.is_dir() && dir_meta.uid() == unsafe { libc::geteuid() },
                "回收站目录无效：{}",
                dir.display()
            );
            // Use the system implementation for existing shared layouts.
            if dir_meta.mode() & 0o022 != 0 {
                return Ok(None);
            }
        }
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            return Ok(None);
        };
        let url = url::Url::from_file_path(path).map_err(|_| anyhow::anyhow!("回收路径无效"))?;
        let record = format!(
            "[Trash Info]\nPath={}\nDeletionDate={}\n",
            url.path(),
            chrono::Local::now().format("%Y-%m-%dT%H:%M:%S")
        );
        // Reserve .trashinfo before moving the file, as required by the
        // FreeDesktop specification. Repeated basenames (e.g. index.ts)
        // must not cause a linear walk through every existing suffix.
        for attempt in 0..4 {
            let key = if attempt == 0 && name.len() <= 245 {
                name.to_owned()
            } else {
                let mut nonce = [0; 8];
                getrandom::fill(&mut nonce).context("无法生成回收站文件名")?;
                let mut end = name.len().min(228);
                while !name.is_char_boundary(end) {
                    end -= 1;
                }
                format!("{}.{:016x}", &name[..end], u64::from_ne_bytes(nonce))
            };
            let entry = Entry {
                data: files.join(&key),
                info: info.join(format!("{key}.trashinfo")),
            };
            let mut ticket = match OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&entry.info)
            {
                Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
                other => other?,
            };
            if let Err(error) = ticket.write_all(record.as_bytes()) {
                let _ = fs::remove_file(&entry.info);
                return Err(error.into());
            }
            drop(ticket);
            match renameat_with(CWD, path, CWD, &entry.data, RenameFlags::NOREPLACE) {
                Ok(()) => return Ok(Some(entry)),
                Err(e) => {
                    fs::remove_file(&entry.info)?;
                    use rustix::io::Errno;
                    match e {
                        Errno::EXIST => continue,
                        Errno::XDEV | Errno::INVAL | Errno::NOSYS | Errno::OPNOTSUPP => {
                            return Ok(None);
                        }
                        _ => return Err(e.into()),
                    }
                }
            }
        }
        anyhow::bail!("回收站文件名冲突")
    }

    #[test]
    fn trash_records_the_original_name_and_never_overwrites_on_rollback() {
        let root = tempfile::tempdir().unwrap();
        let vault = root.path().join("Trash");
        let path = root.path().join("foo% #?.txt");
        fs::write(&path, "first").unwrap();
        let first = move_into(&path, &vault).unwrap().unwrap();
        assert!(
            fs::read_to_string(&first.info)
                .unwrap()
                .contains("foo%25%20%23%3F.txt\n")
        );
        fs::write(&path, "second").unwrap();
        let second = move_into(&path, &vault).unwrap().unwrap();
        assert_ne!(first.data, second.data);
        second.rollback(&path).unwrap();
        let backup = first.data.clone();
        assert!(first.rollback(&path).is_err());
        assert_eq!(fs::read_to_string(path).unwrap(), "second");
        assert_eq!(fs::read_to_string(backup).unwrap(), "first");
    }
}
