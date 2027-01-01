//! Direct link mode treats the link text as data. Neither reading it nor
//! writing it should ever open the referent, even for a broken link.
use super::*;

// std::fs::set_times_nofollow needs Rust 1.99. Keep 1.89 support.
#[allow(deprecated)]
pub(super) fn set_time(path: &Path, modified: SystemTime) -> std::io::Result<()> {
    let time = filetime::FileTime::from_system_time(modified);
    filetime::set_symlink_file_times(path, time, time)
}

// A mounted client can translate utimensat(AT_SYMLINK_NOFOLLOW) into a
// server request that follows the referent. Test a private dangling link
// before exposing the real link text to that operation.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn probe_link_times(dir: &Path) -> Result<()> {
    let probe = dir.join("time-probe");
    std::os::unix::fs::symlink("absent", &probe)?;
    let expected = SystemTime::UNIX_EPOCH + Duration::from_secs(946684800);
    let result = (|| -> Result<()> {
        set_time(&probe, expected)?;
        let metadata = fs::symlink_metadata(&probe)?;
        ensure!(
            metadata.is_symlink() && metadata.modified()? == expected,
            "挂载卷未保留符号链接自身的修改时间"
        );
        Ok(())
    })();
    let remove = fs::remove_file(&probe);
    result?;
    remove?;
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn link_time_probe_changes_only_a_private_dangling_link() {
    let root = tempfile::tempdir().unwrap();
    probe_link_times(root.path()).unwrap();
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Link {
    pub text: String,
    pub(super) directory: bool,
}
// FreeFileSync follows only symbolic links and mount points. In direct
// mode an NTFS junction is copied as a directory symlink.
pub(super) fn supported(_path: &Path, meta: &Metadata) -> Result<bool> {
    #[cfg(windows)]
    if !meta.is_symlink() {
        return Ok(false);
    }
    #[cfg(windows)]
    {
        use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
        use windows_sys::Win32::{
            Storage::FileSystem::*,
            System::SystemServices::{IO_REPARSE_TAG_MOUNT_POINT, IO_REPARSE_TAG_SYMLINK},
        };
        let handle = fs::OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
            .open(_path)?;
        let mut info = FILE_ATTRIBUTE_TAG_INFO::default();
        if unsafe {
            GetFileInformationByHandleEx(
                handle.as_raw_handle(),
                FileAttributeTagInfo,
                (&raw mut info).cast(),
                size_of_val(&info) as u32,
            )
        } == 0
        {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(matches!(
            info.ReparseTag,
            IO_REPARSE_TAG_SYMLINK | IO_REPARSE_TAG_MOUNT_POINT
        ))
    }
    #[cfg(not(windows))]
    Ok(meta.is_symlink())
}
impl Link {
    pub(super) fn history_digest(&self) -> Digest {
        transfer::digest(&[&[u8::from(self.directory)][..], self.text.as_bytes()].concat())
    }

    pub(super) fn remote(target: String) -> Self {
        Self {
            text: target,
            directory: false,
        }
    }
    fn read(path: &Path, meta: &Metadata) -> Result<Self> {
        ensure!(
            supported(path, meta)?,
            "符号链接已被替换：{}",
            path.display()
        );
        #[cfg(windows)]
        let directory = {
            use std::os::windows::fs::FileTypeExt;
            meta.file_type().is_symlink_dir()
        };
        #[cfg(not(windows))]
        let directory = false;
        let text = fs::read_link(path)?
            .into_os_string()
            .into_string()
            .map_err(|_| anyhow::anyhow!("链接目标不是 UTF-8：{}", path.display()))?;
        Ok(Self { text, directory })
    }
    pub fn stage(&self, dest: &Path, modified: SystemTime) -> Result<Pending> {
        let dir = transfer::StageDir::new(dest)?;
        #[cfg(target_os = "linux")]
        let needs_probe = {
            const CIFS_SUPER_MAGIC: i64 = 0xff53_4d42;
            const SMB2_SUPER_MAGIC: i64 = 0xfe53_4d42;
            const SMB_SUPER_MAGIC: i64 = 0x517b;
            matches!(
                rustix::fs::statfs(dir.path())?.f_type,
                libc::FUSE_SUPER_MAGIC | CIFS_SUPER_MAGIC | SMB2_SUPER_MAGIC | SMB_SUPER_MAGIC
            )
        };
        #[cfg(target_os = "macos")]
        let needs_probe = crate::storage::is_smb(&File::open(dir.path())?)?;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if needs_probe {
            probe_link_times(dir.path()).with_context(|| {
                format!(
                    "挂载卷无法单独设置符号链接时间，已保留原目标：{}",
                    dest.display()
                )
            })?;
        }
        let path = dir.path().join("link");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&self.text, &path)?;
        #[cfg(windows)]
        {
            use std::os::windows::fs::{symlink_dir, symlink_file};
            let create = if self.directory {
                symlink_dir
            } else {
                symlink_file
            };
            create(&self.text, &path)
                .context("创建符号链接失败，Windows 可能需要开发人员模式或创建链接权限")?;
        }
        #[cfg(not(any(windows, unix)))]
        bail!("当前平台不支持创建符号链接");
        // Change only the link. Opening the path for a regular timestamp
        // update could change an unrelated file outside either root.
        let remove_staged = || {
            #[cfg(windows)]
            if self.directory {
                let _ = fs::remove_dir(&path);
                return;
            }
            let _ = fs::remove_file(&path);
        };
        if let Err(err) = set_time(&path, modified)
            .with_context(|| format!("无法保留符号链接的修改时间：{}", dest.display()))
        {
            remove_staged();
            return Err(err);
        }
        let modified = match fs::symlink_metadata(&path).and_then(|m| m.modified()) {
            Ok(m) => m,
            Err(err) => {
                remove_staged();
                return Err(err.into());
            }
        };
        let pending = Pending {
            expected: self.clone(),
            published: false,
            dir,
            path,
            modified,
        };
        pending.check(self)?;
        Ok(pending)
    }
}
pub(super) struct Pending {
    expected: Link,
    published: bool,
    pub modified: SystemTime,
    dir: transfer::StageDir,
    pub(super) path: PathBuf,
}
impl Drop for Pending {
    fn drop(&mut self) {
        if !self.published && self.check(&self.expected).is_ok() {
            #[cfg(windows)]
            if self.expected.directory {
                let _ = fs::remove_dir(&self.path);
            } else {
                let _ = fs::remove_file(&self.path);
            }
            #[cfg(not(windows))]
            let _ = fs::remove_file(&self.path);
        }
    }
}
impl Pending {
    pub fn check(&self, expected: &Link) -> Result<()> {
        self.dir.verify()?;
        ensure!(
            fs::symlink_metadata(&self.path)?.modified()? == self.modified
                && Link::read(&self.path, &fs::symlink_metadata(&self.path)?)? == *expected,
            "暂存的符号链接已改变"
        );
        Ok(())
    }
    pub fn publish(mut self, dest: &Path, old: Option<&Stamp>, p: &Progress) -> Result<()> {
        self.check(&self.expected)?;
        publish_entry(&self.path, dest, old, p)?;
        self.published = true;
        Ok(())
    }
}

// Also used when moving a previous live entry into a replace-style archive.
pub(super) fn publish_entry(
    src: &Path,
    dest: &Path,
    old: Option<&Stamp>,
    _p: &Progress,
) -> Result<()> {
    let Some(_old) = old else {
        return Ok(moves::rename(src, dest)?);
    };
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileTypeExt;
        if _old
            .extra()
            .link
            .as_ref()
            .is_some_and(|link| link.directory)
            || fs::symlink_metadata(src)?.file_type().is_symlink_dir()
        {
            return replace_link(dest, _old, _p, || moves::rename(src, dest));
        }
        if let Err(err) = fs::rename(src, dest) {
            if err.kind() == std::io::ErrorKind::PermissionDenied {
                transfer::clear_readonly(dest);
                if fs::rename(src, dest).is_err() {
                    return Err(err.into());
                }
            } else {
                return Err(err.into());
            }
        }
        Ok(())
    }
    #[cfg(not(windows))]
    Ok(fs::rename(src, dest)?)
}

// MoveFileEx cannot replace an existing directory link. Keep the backup
// beside the original so relative targets still mean the same thing.
// Neither a failed rollback nor a cleanup error may remove a new occupant.
#[cfg(any(windows, all(test, unix)))]
fn replace_link(
    dest: &Path,
    old: &Stamp,
    p: &Progress,
    install: impl FnOnce() -> std::io::Result<()>,
) -> Result<()> {
    let backup = dest.with_file_name(remote::temporary_name()?);
    let verify = |path: &Path| -> Result<()> {
        let meta = fs::symlink_metadata(path)?;
        ensure!(
            old.extra().link.is_some() == meta.is_symlink(),
            "旧条目已改变：{}",
            path.display()
        );
        let current = Stamp::read_entry(path, &meta)?;
        ensure!(
            !current.dir
                && current.same(old)
                && (old.extra().link.is_none() || current.modified == old.modified),
            "旧条目已改变：{}",
            path.display()
        );
        Ok(())
    };
    verify(dest)?;
    moves::rename(dest, &backup)?;
    if let Err(error) = verify(&backup).and_then(|()| Ok(install()?)) {
        if let Err(rollback) = moves::rename(&backup, dest) {
            bail!(
                "提交失败：{error:#}。回滚失败：{rollback}。旧条目保存在 {}",
                backup.display()
            );
        }
        return Err(error);
    }
    p.cleanup(&backup, verify(&backup).and_then(|()| old.unlink(&backup)));
    Ok(())
}

impl Stamp {
    pub(super) fn read_entry(path: &Path, meta: &Metadata) -> Result<Self> {
        let mut stamp = Self::read(meta)?;
        if meta.is_symlink() {
            stamp.extra_mut().link = Some(Link::read(path, meta)?);
            stamp.dir = false;
            stamp.size = 0;
        } else {
            ensure!(!special(meta), "不支持的文件类型：{}", path.display());
        }
        Ok(stamp)
    }
    pub fn link_target(&self) -> Option<&str> {
        self.extra().link.as_ref().map(|v| v.text.as_str())
    }
    pub(super) fn unlink(&self, path: &Path) -> Result<()> {
        #[cfg(windows)]
        if self.extra().link.as_ref().is_some_and(|v| v.directory) {
            ensure!(fs::symlink_metadata(path)?.is_symlink(), "链接已被替换");
            fs::remove_dir(path)?;
            return Ok(());
        }
        #[cfg(windows)]
        if self.extra().link.is_none() {
            match fs::remove_file(path) {
                Ok(()) => return Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                    transfer::clear_readonly(path);
                    fs::remove_file(path)?;
                    return Ok(());
                }
                Err(e) => return Err(e.into()),
            }
        }
        fs::remove_file(path)?;
        Ok(())
    }
}

#[cfg(windows)]
#[test]
#[ignore = "Requires native Windows NTFS"]
fn native_ntfs_junction_read_without_following() {
    let root = tempfile::tempdir().unwrap();
    let target = root.path().join("target");
    let path = root.path().join("junction");
    fs::create_dir(&target).unwrap();
    assert!(
        std::process::Command::new("cmd.exe")
            .current_dir(root.path())
            .args(["/D", "/C", "mklink", "/J", "junction", "target"])
            .status()
            .unwrap()
            .success()
    );
    fs::remove_dir(target).unwrap();
    let stamp = Stamp::read_entry(&path, &fs::symlink_metadata(&path).unwrap()).unwrap();
    assert!(stamp.extra().link.as_ref().unwrap().directory);
    assert!(Path::new(stamp.link_target().unwrap()).ends_with("target"));
    stamp.unlink(&path).unwrap();
}

#[cfg(all(test, unix))]
#[test]
fn link_replacement_preserves_both_entries_on_rollback_collision() {
    let root = tempfile::tempdir().unwrap();
    let dest = root.path().join("live");
    std::os::unix::fs::symlink("missing", &dest).unwrap();
    let old = Stamp::read_entry(&dest, &fs::symlink_metadata(&dest).unwrap()).unwrap();
    let p = Progress::default();
    let error = replace_link(&dest, &old, &p, || {
        Err(std::io::ErrorKind::CrossesDevices.into())
    })
    .unwrap_err();
    assert_eq!(
        error.downcast_ref::<std::io::Error>().unwrap().kind(),
        std::io::ErrorKind::CrossesDevices
    );
    assert_eq!(fs::read_link(&dest).unwrap(), Path::new("missing"));
    let error = replace_link(&dest, &old, &p, || {
        fs::write(&dest, "new occupant")?;
        Err(std::io::ErrorKind::AlreadyExists.into())
    })
    .unwrap_err();
    assert_eq!(fs::read_to_string(&dest).unwrap(), "new occupant");
    let backup = fs::read_dir(root.path())
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|path| path != &dest)
        .unwrap();
    assert!(error.to_string().contains(backup.to_str().unwrap()));
    assert_eq!(fs::read_link(backup).unwrap(), Path::new("missing"));
}

#[cfg(all(test, unix))]
#[test]
fn link_cleanup_keeps_changed_backup_and_warns() {
    let root = tempfile::tempdir().unwrap();
    let dest = root.path().join("live");
    std::os::unix::fs::symlink("old", &dest).unwrap();
    let old = Stamp::read_entry(&dest, &fs::symlink_metadata(&dest).unwrap()).unwrap();
    let p = Progress::default();
    replace_link(&dest, &old, &p, || {
        let backup = fs::read_dir(root.path())?.next().unwrap()?.path();
        fs::remove_file(&backup)?;
        fs::write(backup, "unrelated")?;
        std::os::unix::fs::symlink("new", &dest)
    })
    .unwrap();
    assert_eq!(p.warning_count(), 1);
    assert_eq!(fs::read_link(&dest).unwrap(), Path::new("new"));
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 2);
}

#[cfg(all(test, unix))]
#[test]
fn replace_link_handles_regular_file_old_entry() {
    let root = tempfile::tempdir().unwrap();
    let dest = root.path().join("live");
    fs::write(&dest, "original").unwrap();
    let old = Stamp::read_entry(&dest, &fs::symlink_metadata(&dest).unwrap()).unwrap();
    let p = Progress::default();

    let error = replace_link(&dest, &old, &p, || {
        Err(std::io::ErrorKind::CrossesDevices.into())
    })
    .unwrap_err();
    assert_eq!(
        error.downcast_ref::<std::io::Error>().unwrap().kind(),
        std::io::ErrorKind::CrossesDevices
    );
    assert_eq!(fs::read_to_string(&dest).unwrap(), "original");

    replace_link(&dest, &old, &p, || {
        std::os::unix::fs::symlink("dir-target", &dest)
    })
    .unwrap();
    assert_eq!(p.warning_count(), 0);
    assert_eq!(fs::read_link(&dest).unwrap(), Path::new("dir-target"));
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
}

#[cfg(windows)]
#[test]
#[ignore = "Requires native Windows NTFS"]
fn native_ntfs_replace_junction_without_touching_targets() {
    let root = tempfile::tempdir().unwrap();
    for (name, target) in [("live", "original"), ("pending", "incoming")] {
        let dir = root.path().join(target);
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("marker"), target).unwrap();
        assert!(
            std::process::Command::new("cmd.exe")
                .current_dir(root.path())
                .args(["/D", "/C", "mklink", "/J", name, target])
                .status()
                .unwrap()
                .success()
        );
    }
    let dest = root.path().join("live");
    let old = Stamp::read_entry(&dest, &fs::symlink_metadata(&dest).unwrap()).unwrap();
    let p = Progress::default();
    publish_entry(&root.path().join("pending"), &dest, Some(&old), &p).unwrap();
    assert_eq!(p.warning_count(), 0);
    assert_eq!(fs::read_to_string(dest.join("marker")).unwrap(), "incoming");
    assert_eq!(
        fs::read_to_string(root.path().join("original/marker")).unwrap(),
        "original"
    );
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 3);
}

#[cfg(all(test, unix))]
#[test]
fn abandoned_link_stage_preserves_unrelated_entries() {
    let root = tempfile::tempdir().unwrap();
    let link = Link::remote("absent".into());
    let pending = link
        .stage(&root.path().join("dest"), SystemTime::now())
        .unwrap();
    let other = pending.path.with_file_name("unrelated");
    fs::write(&other, b"keep").unwrap();
    let staged = pending.path.clone();
    drop(pending);
    assert!(!staged.try_exists().unwrap() && !staged.is_symlink());
    assert_eq!(fs::read(other).unwrap(), b"keep");
}
