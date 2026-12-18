use super::*;
use std::{fs, os::unix::fs::MetadataExt, path::PathBuf};

fn unescape(field: &str) -> std::borrow::Cow<'_, str> {
    if !field.contains('\\') {
        return std::borrow::Cow::Borrowed(field);
    }
    std::borrow::Cow::Owned(
        field
            .replace("\\040", " ")
            .replace("\\011", "\t")
            .replace("\\012", "\n")
            .replace("\\134", "\\"),
    )
}
fn mount(root: &Path, info: &str) -> Option<(String, String, String)> {
    info.lines()
        .filter_map(|line| {
            let (before, after) = line.split_once(" - ")?;
            let mut head = before.split_whitespace();
            let id = head.nth(2)?;
            let mount_point = unescape(head.nth(1)?);
            let path = Path::new(mount_point.as_ref());
            if !root.starts_with(path) {
                return None;
            }
            let mut tail = after.split_whitespace();
            Some((
                path.as_os_str().len(),
                (
                    id.to_string(),
                    tail.next()?.to_owned(),
                    unescape(tail.next()?).into_owned(),
                ),
            ))
        })
        .max_by_key(|m| m.0)
        .map(|v| v.1)
}
fn physical(
    sys: &Path,
    drives: &mut Vec<(String, Medium)>,
    visited: &mut std::collections::HashSet<PathBuf>,
    depth: usize,
) {
    if depth > 12 {
        return;
    }
    let Ok(mut disk) = sys.canonicalize() else {
        return;
    };
    if disk.join("partition").exists() {
        disk.pop();
    }
    if !visited.insert(disk.clone()) {
        return;
    }
    let mut has_slaves = false;
    if let Ok(children) = fs::read_dir(disk.join("slaves")) {
        for child in children.flatten() {
            has_slaves = true;
            physical(&child.path(), drives, visited, depth + 1);
        }
    }
    if has_slaves {
        return;
    }
    let Some(name) = disk.file_name().and_then(|n| n.to_str()) else {
        return;
    };
    let kind = match fs::read_to_string(disk.join("queue/rotational"))
        .as_deref()
        .map(str::trim)
    {
        Ok("1") => Medium::Hdd,
        Ok("0") if name.starts_with("nvme") => Medium::Nvme,
        Ok("0") => Medium::Ssd,
        _ => Medium::Auto,
    };
    drives.push((name.to_owned(), kind));
}

pub(super) fn probe(root: &Path) -> Option<Device> {
    let mut device = Device {
        volume: Some(root.metadata().ok()?.dev().to_string()),
        ..Default::default()
    };
    let Ok(info) = fs::read_to_string("/proc/self/mountinfo") else {
        return Some(device);
    };
    let Some((id, fs_type, source)) = mount(root, &info) else {
        return Some(device);
    };
    device.btrfs = fs_type == "btrfs";
    match fs_type.as_str() {
        "tmpfs" | "ramfs" | "hugetlbfs" => {
            device.kind = Medium::Ram;
            device.disks.push("ram".into())
        }
        "nfs" | "nfs4" | "cifs" | "smb3" | "smbfs" | "9p" | "ceph" | "fuse.sshfs"
        | "fuse.rclone" | "fuse.glusterfs" => {
            device.kind = Medium::Network;
            device.volume = Some(source);
        }
        _ => {
            let mut disks = Vec::new();
            let mut visited = std::collections::HashSet::new();
            physical(
                &Path::new("/sys/dev/block").join(id),
                &mut disks,
                &mut visited,
                0,
            );
            // Btrfs subvolumes can report virtual 0:* device numbers.
            if disks.is_empty() && source.starts_with("/dev/") {
                let node = Path::new(&source)
                    .canonicalize()
                    .unwrap_or_else(|_| PathBuf::from(&source));
                if let Some(name) = node.file_name() {
                    physical(
                        &Path::new("/sys/class/block").join(name),
                        &mut disks,
                        &mut visited,
                        0,
                    )
                }
            }
            device.kind = disks
                .iter()
                .map(|d| d.1)
                .min_by_key(|m| match m {
                    Medium::Hdd => 0,
                    Medium::Auto => 1,
                    Medium::Ssd => 2,
                    _ => 3,
                })
                .unwrap_or_default();
            device.disks = disks.into_iter().map(|d| d.0).collect();
        }
    }
    Some(device)
}
pub(super) fn mounts(label: &str) -> anyhow::Result<Vec<PathBuf>> {
    use anyhow::{Context, ensure};
    let bin = ["/usr/bin/lsblk", "/bin/lsblk"]
        .into_iter()
        .find(|path| Path::new(path).exists())
        .unwrap_or("lsblk");
    let mut cmd = std::process::Command::new(bin);
    crate::safety::scrub_sfs_env(&mut cmd);
    let output = cmd
        .args(["--list", "--json", "-o", "LABEL,MOUNTPOINTS"])
        .output()
        .context("无法读取卷标，请确认已安装 lsblk")?;
    ensure!(output.status.success(), "读取卷标失败");
    let report: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    let mut paths = Vec::new();
    for entry in report["blockdevices"]
        .as_array()
        .context("lsblk 未返回设备信息")?
    {
        if entry["label"].as_str() == Some(label)
            && let Some(all) = entry["mountpoints"].as_array()
        {
            paths.extend(
                all.iter()
                    .filter_map(|p| p.as_str())
                    .map(PathBuf::from)
                    .filter(|p| p.is_absolute()),
            );
        }
    }
    Ok(paths)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn mount_info_respects_components_and_escapes() {
        let info = "1 2 0:1 / / rw - ext4 /dev/sda1 rw\n2 3 0:3 / /mnt/My\\040Drive rw - nfs server:/media rw";
        assert_eq!(
            mount(Path::new("/mnt/My Drive/sub"), info).unwrap().1,
            "nfs"
        );
        assert_eq!(mount(Path::new("/mnt/My Drive2"), info).unwrap().1, "ext4");
    }
}
