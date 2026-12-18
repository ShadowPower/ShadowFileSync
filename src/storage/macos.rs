use super::*;
use roxmltree::Node;
use std::path::PathBuf;
use std::{
    ffi::{CString, OsStr},
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    process::Command,
};

fn field<'a>(dict: Node<'a, 'a>, key: &str) -> Option<Node<'a, 'a>> {
    dict.children()
        .find(|n| n.has_tag_name("key") && n.text() == Some(key))?
        .next_sibling_element()
}
fn info(path: &Path) -> Option<String> {
    let mut cmd = Command::new("/usr/sbin/diskutil");
    crate::safety::scrub_sfs_env(&mut cmd);
    let output = cmd.args(["info", "-plist"]).arg(path).output().ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout).ok()
}
fn media(dict: Node<'_, '_>) -> Medium {
    let bus = field(dict, "BusProtocol")
        .and_then(|n| n.text())
        .unwrap_or("");
    if bus.contains("NVMe") {
        Medium::Nvme
    } else {
        match field(dict, "SolidState").map(|v| v.tag_name().name()) {
            Some("true") => Medium::Ssd,
            Some("false") => Medium::Hdd,
            _ => Medium::Auto,
        }
    }
}
// Use the kernel mount record directly. Mount descriptions are escaped
// for display and may contain whitespace and parentheses in share names.
fn mount_stat(path: &Path) -> std::io::Result<libc::statfs> {
    let path = CString::new(path.as_os_str().as_bytes())?;
    let mut buf = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: statfs initializes the record on success. Both buffers live
    // through the call and fields are read only within their fixed bounds.
    let stat = unsafe {
        if libc::statfs(path.as_ptr(), buf.as_mut_ptr()) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        buf.assume_init()
    };
    Ok(stat)
}
fn bytes(s: &[libc::c_char]) -> &[u8] {
    if s.contains(&0) {
        // SAFETY: `s` contains a NUL terminator within its bounds, so
        // `CStr::from_ptr` reads only within `s`.
        unsafe { std::ffi::CStr::from_ptr(s.as_ptr()).to_bytes() }
    } else {
        // SAFETY: `libc::c_char` and `u8` have identical size and alignment.
        unsafe { std::slice::from_raw_parts(s.as_ptr().cast::<u8>(), s.len()) }
    }
}
pub(crate) fn smb_path(path: &Path) -> Option<PathBuf> {
    let volume = volume_prefix(path)?;
    let stat = mount_stat(&volume).ok()?;
    if bytes(&stat.f_fstypename) != b"smbfs" {
        return None;
    }
    let source = bytes(&stat.f_mntfromname);
    let mount = bytes(&stat.f_mntonname);
    smb_relative(
        std::str::from_utf8(source).ok()?,
        Path::new(OsStr::from_bytes(mount)),
        path,
    )
}
fn share_volume_from_stat(stat: &libc::statfs) -> Option<String> {
    if bytes(&stat.f_fstypename) != b"smbfs" {
        return None;
    }
    finder_share_key(std::str::from_utf8(bytes(&stat.f_mntfromname)).ok()?)
}
pub(super) fn share_volume(path: &Path) -> Option<String> {
    share_volume_from_stat(&mount_stat(path).ok()?)
}

fn mount_info_from_stat(stat: &libc::statfs) -> std::io::Result<(PathBuf, bool)> {
    let fs = bytes(&stat.f_fstypename);
    let network = matches!(fs, b"smbfs" | b"nfs" | b"afpfs" | b"webdav");
    let mount = bytes(&stat.f_mntonname);
    let root = PathBuf::from(OsStr::from_bytes(mount));
    root.is_absolute()
        .then_some((root, network))
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "无效的挂载路径"))
}

fn mount_info(path: &Path) -> std::io::Result<(PathBuf, bool)> {
    mount_info_from_stat(&mount_stat(path)?)
}

pub(crate) fn is_smb(file: &std::fs::File) -> std::io::Result<bool> {
    use std::os::fd::AsRawFd;
    let mut buf = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: the descriptor remains open and fstatfs initializes on success.
    let stat = unsafe {
        if libc::fstatfs(file.as_raw_fd(), buf.as_mut_ptr()) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        buf.assume_init()
    };
    Ok(bytes(&stat.f_fstypename) == b"smbfs")
}

// A disconnected SMB share may leave an ordinary directory on the
// startup disk. statfs on that directory reports its enclosing volume.
// Resolve the startup volume alias (/Volumes/<startup disk> -> /) too.
pub(crate) fn check_mount(path: &Path) -> std::io::Result<()> {
    let Some(volume) = volume_prefix(path) else {
        return Ok(());
    };
    let unavailable = || {
        std::io::Error::new(
            std::io::ErrorKind::NotConnected,
            format!("卷未挂载或挂载目录已改变：{}", volume.display()),
        )
    };
    let (mount, _) = mount_info(&volume).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            unavailable()
        } else {
            e
        }
    })?;
    if !same_file::is_same_file(&volume, mount)? {
        return Err(unavailable());
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn missing_volume_is_never_a_new_local_target() {
    let path = PathBuf::from(format!(
        "/Volumes/ShadowFileSync-unmounted-{}-test/backup",
        std::process::id()
    ));
    assert_eq!(
        check_mount(&path).unwrap_err().kind(),
        std::io::ErrorKind::NotConnected
    );
    assert!(check_mount(Path::new("/")).is_ok());
}

pub(super) fn probe(root: &Path) -> Option<Device> {
    let id = root.metadata().ok()?.dev();
    let mut device = Device {
        volume: Some(id.to_string()),
        ..Default::default()
    };
    let stat = mount_stat(root).ok()?;
    let (mount, network) = mount_info_from_stat(&stat).ok()?;
    if network {
        device.kind = Medium::Network;
        if let Some(key) = share_volume_from_stat(&stat) {
            device.volume = Some(key);
        }
        return Some(device);
    }
    let Some(xml) = info(&mount) else {
        return Some(device);
    };
    let doc = roxmltree::Document::parse(&xml[xml.find("<plist")?..]).ok()?;
    let dict = doc.root_element().first_element_child()?;
    device.kind = media(dict);
    if let Some(stores) = field(dict, "APFSPhysicalStores") {
        for store in stores.children().filter(|n| n.is_element()) {
            if let Some(name) = field(store, "APFSPhysicalStore")
                .and_then(|v| v.text())
                .or_else(|| field(store, "DeviceIdentifier").and_then(|v| v.text()))
                .or_else(|| store.has_tag_name("string").then(|| store.text()).flatten())
            {
                let disk = name
                    .rsplit_once('s')
                    .filter(|(_, s)| s.parse::<u32>().is_ok())
                    .map_or(name, |(base, _)| base);
                device.disks.push(disk.to_owned())
            }
        }
    }
    if device.disks.is_empty()
        && let Some(disk) = field(dict, "ParentWholeDisk").and_then(|n| n.text())
    {
        device.disks.push(disk.to_owned())
    }
    Some(device)
}

fn match_volume(path: &Path, label: &str) -> anyhow::Result<Option<PathBuf>> {
    if let Ok((mount, true)) = mount_info(path) {
        return Ok(
            (path == mount && path.file_name() == Some(OsStr::new(label)))
                .then(|| path.to_path_buf()),
        );
    }
    let Some(xml) = info(path) else {
        return Ok(None);
    };
    let Some(start) = xml.find("<plist") else {
        return Ok(None);
    };
    let doc = roxmltree::Document::parse(&xml[start..])?;
    if let Some(dict) = doc.root_element().first_element_child()
        && field(dict, "VolumeName").and_then(|n| n.text()) == Some(label)
        && let Some(mount) = field(dict, "MountPoint").and_then(|n| n.text())
    {
        return Ok(Some(PathBuf::from(mount)));
    }
    Ok(None)
}

pub(super) fn mounts(label: &str) -> anyhow::Result<Vec<std::path::PathBuf>> {
    let mut entries = Vec::new();
    for item in std::fs::read_dir("/Volumes")? {
        entries.push(item?.path());
    }
    let mut checked_fast = None;
    if !label.is_empty() && !label.contains('/') && !matches!(label, "." | "..") {
        let candidate = Path::new("/Volumes").join(label);
        let has_candidate = entries.iter().any(|p| p == &candidate);
        let possible_duplicate = entries.iter().any(|p| {
            p != &candidate
                && p.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                    n.len() >= label.len()
                        && n.is_char_boundary(label.len())
                        && n[..label.len()].eq_ignore_ascii_case(label)
                })
        });
        if has_candidate && !possible_duplicate {
            if let Some(found) = match_volume(&candidate, label)? {
                return Ok(vec![found]);
            }
            checked_fast = Some(candidate);
        }
    }
    let mut matched = Vec::new();
    for path in entries {
        if checked_fast.as_ref().is_some_and(|done| done == &path) {
            continue;
        }
        if let Some(found) = match_volume(&path, label)? {
            matched.push(found);
        }
    }
    Ok(matched)
}
