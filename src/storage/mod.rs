//! Per-pair I/O policy. Device identity and volume identity are separate:
//! partitions can share a spindle, and a logical device can span disks.
use serde::{Deserialize, Serialize};
use std::path::Path;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub(crate) use macos::{check_mount, is_smb, local_apfs, smb_path};

// Only the first component below the system mount directory is a
// volume. Its descendants may legitimately be new sync destinations.
#[cfg(any(target_os = "macos", test))]
fn volume_prefix(path: &Path) -> Option<std::path::PathBuf> {
    use std::path::Component::{Normal, RootDir};
    let mut parts = path.components();
    if parts.next()? != RootDir {
        return None;
    }
    let Normal(parent) = parts.next()? else {
        return None;
    };
    if !parent.eq_ignore_ascii_case("Volumes") {
        return None;
    }
    let Normal(name) = parts.next()? else {
        return None;
    };
    Some(Path::new("/Volumes").join(name))
}

// macOS can mount the same SMB tree at multiple Finder locations.
// Compare only the server, share, and relative path. Never persist the
// kernel mount source or expose its optional account prefix in messages.
#[cfg(any(target_os = "macos", test))]
fn smb_relative(source: &str, mount: &Path, path: &Path) -> Option<std::path::PathBuf> {
    let (authority, share) = source.strip_prefix("//")?.split_once('/')?;
    let host = authority.rsplit('@').next()?;
    if matches!(host, "" | "." | "..")
        || share.is_empty()
        || share.split('/').any(|part| matches!(part, "" | "." | ".."))
    {
        return None;
    }
    let suffix = path.strip_prefix(mount).ok()?;
    if suffix
        .components()
        .any(|part| !matches!(part, std::path::Component::Normal(_)))
    {
        return None;
    }
    Some(Path::new(host).join(share).join(suffix))
}

#[test]
fn finder_smb_aliases_keep_share_subfolders_and_original_spelling() {
    let from = |s: &str, m: &str, p: &str| smb_relative(s, Path::new(m), Path::new(p));
    let a = from(
        "//domain;user@nas/Team Share",
        "/Volumes/Team",
        "/Volumes/Team/Photos/été",
    )
    .unwrap();
    let b = from(
        "//nas/Team Share/Photos",
        "/Volumes/Other",
        "/Volumes/Other/été",
    )
    .unwrap();
    assert_eq!(a, b);
    assert_eq!(a, Path::new("nas/Team Share/Photos/été"));
    for invalid in [
        "//nas",
        "//nas/",
        "//nas//Docs",
        "//nas/share/../docs",
        "//user@/Docs",
    ] {
        assert!(from(invalid, "/Volumes/X", "/Volumes/X").is_none());
    }
    assert!(from("//nas/Data", "/Volumes/X", "/Volumes/X2").is_none());
}

#[test]
fn only_named_mac_volume_roots_require_a_mount() {
    for input in [
        "/Volumes",
        "/Volumes2/Team",
        "Volumes/Team",
        "/tmp/Volumes/Team",
        "/Volumes/../tmp",
    ] {
        assert!(volume_prefix(Path::new(input)).is_none());
    }
    for input in [
        "/Volumes/Team Share",
        "/volumes/Team Share/new/file",
        "/Volumes/./Team Share/new",
    ] {
        assert_eq!(
            volume_prefix(Path::new(input)).unwrap(),
            Path::new("/Volumes/Team Share")
        );
    }
}
#[cfg(windows)]
pub(crate) mod share;
#[cfg(windows)]
mod windows;

// A subfolder exposed through a mapped drive or a second mount still
// shares bandwidth and free space with its parent share.
#[cfg(any(windows, target_os = "macos", test))]
fn share_key(host: &str, share: &str) -> String {
    use unicode_normalization::UnicodeNormalization;
    format!("smb:{host}/{share}").to_lowercase().nfc().collect()
}

#[cfg(any(target_os = "macos", test))]
fn finder_share_key(source: &str) -> Option<String> {
    let root = Path::new("/");
    let name = smb_relative(source, root, root)?;
    let mut parts = name.iter();
    Some(share_key(parts.next()?.to_str()?, parts.next()?.to_str()?))
}

#[test]
fn shared_volume_keys_ignore_account_mount_suffix_and_unicode_spelling() {
    let name = finder_share_key("//domain;user@NAS/Équipe/Subfolder").unwrap();
    assert_eq!(name, "smb:nas/équipe");
    assert_eq!(finder_share_key("//nas/e\u{301}quipe"), Some(name.clone()));
    assert_ne!(finder_share_key("//nas/Other"), Some(name));
    assert!(finder_share_key("//user@/Team").is_none());
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Medium {
    #[default]
    Auto,
    Hdd,
    Ssd,
    Nvme,
    Network,
    Ram,
}
impl Medium {
    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "未识别",
            Self::Hdd => "HDD",
            Self::Ssd => "SSD",
            Self::Nvme => "NVMe",
            Self::Network => "网络",
            Self::Ram => "内存盘",
        }
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Relation {
    #[default]
    Auto,
    Shared,
    Separate,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Tuning {
    pub left: Medium,
    pub right: Medium,
    pub relation: Relation,
    pub workers: u8,
    pub device_workers: [u8; 2],
    pub buffer_kib: u32,
    pub buffered_only: bool,
    pub per_file_flush: bool,
}

#[derive(Clone, Default, Debug)]
struct Device {
    #[cfg(target_os = "linux")]
    btrfs: bool,
    kind: Medium,
    disks: Vec<String>,
    volume: Option<String>,
}
fn detect(root: &Path) -> Device {
    if crate::engine::remote::is_path(root) {
        return Device {
            kind: Medium::Network,
            ..Default::default()
        };
    }
    #[cfg(target_os = "linux")]
    let found = linux::probe(root);
    #[cfg(target_os = "macos")]
    let found = macos::probe(root);
    #[cfg(windows)]
    let found = windows::probe(root);
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    let found = None;
    found.unwrap_or_default()
}

pub(crate) fn probe_medium(path: &Path) -> Medium {
    detect(path).kind
}
// Per comparison only. Mount changes between passes must trigger a new
// probe. These hints are never used to validate identity or authorize writes.
#[derive(Default)]
pub struct Devices {
    #[cfg(unix)]
    volumes: std::collections::HashMap<u64, Device>,
    #[cfg(not(unix))]
    paths: std::collections::HashMap<std::path::PathBuf, Device>,
}

impl Devices {
    // Identity hints are used only to schedule work, never to decide
    // whether a previously confirmed write target is still present.
    pub fn scheduling_key(&mut self, path: &Path) -> Option<String> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            #[cfg(target_os = "macos")]
            if let Some(volume) = macos::share_volume(path) {
                return Some(format!("volume:{volume}"));
            }
            Some(format!("volume:{}", path.metadata().ok()?.dev()))
        }
        #[cfg(not(unix))]
        self.lookup(path)
            .volume
            .or_else(|| match path.components().next()? {
                std::path::Component::Prefix(prefix) => {
                    Some(prefix.as_os_str().to_string_lossy().into_owned())
                }
                _ => None,
            })
            .map(|v| format!("volume:{}", v.to_lowercase()))
    }

    fn lookup(&mut self, path: &Path) -> Device {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let Ok(metadata) = path.metadata() else {
                return Device::default();
            };
            self.volumes
                .entry(metadata.dev())
                .or_insert_with(|| detect(path))
                .clone()
        }
        #[cfg(not(unix))]
        {
            self.paths
                .entry(path.to_owned())
                .or_insert_with(|| detect(path))
                .clone()
        }
    }
    pub fn policy(&mut self, left: &Path, right: &Path, tune: &Tuning) -> Policy {
        Policy::decide(self.lookup(left), self.lookup(right), tune)
    }
}

// Folder pairs with equal limits share a pool. Retain at most one pool and replace it
// if the next group's concurrency changes. The policy itself stays per pair.
#[derive(Default)]
pub struct Workers {
    background: bool,
    pool: Option<rayon::ThreadPool>,
}

impl Workers {
    pub fn new(background: bool) -> Self {
        Self {
            background,
            pool: None,
        }
    }
    pub fn for_policy(&mut self, policy: Policy) -> anyhow::Result<&rayon::ThreadPool> {
        if self
            .pool
            .as_ref()
            .is_none_or(|pool| pool.current_num_threads() != policy.workers)
        {
            self.pool = None;
            self.pool = Some(policy.pool(self.background)?);
        }
        Ok(self.pool.as_ref().unwrap())
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Policy {
    #[cfg(target_os = "linux")]
    pub reflink: bool,
    // Preserve the detected location separately from user-selected IO tuning.
    pub(crate) network_volume: [bool; 2],
    pub left: Medium,
    pub right: Medium,
    pub relation: Relation,
    pub workers: usize,
    pub buffer: usize,
    pub native: bool,
    pub manual: bool,
}
impl Policy {
    pub fn for_roots(left: &Path, right: &Path, tune: &Tuning) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if !crate::engine::remote::is_path(left)
                && !crate::engine::remote::is_path(right)
                && let (Ok(lm), Ok(rm)) = (left.metadata(), right.metadata())
                && lm.dev() == rm.dev()
            {
                let device = detect(left);
                return Self::decide(device.clone(), device, tune);
            }
        }
        Self::decide(detect(left), detect(right), tune)
    }
    fn decide(left: Device, right: Device, opts: &Tuning) -> Self {
        use Medium::*;
        use Relation::{Separate, Shared};
        let detected = if (left.volume.is_some() && left.volume == right.volume)
            || left.disks.iter().any(|id| right.disks.contains(id))
        {
            Shared
        } else if !left.disks.is_empty() && !right.disks.is_empty() {
            Separate
        } else {
            Relation::Auto
        };
        let relation = if opts.relation == Relation::Auto {
            detected
        } else {
            opts.relation
        };
        #[cfg(target_os = "linux")]
        let reflink = relation == Shared
            && left.btrfs
            && right.btrfs
            && left.volume.is_some()
            && left.volume == right.volume
            && !opts.buffered_only;
        let network_volume = [left.kind == Network, right.kind == Network];
        let left = if opts.left == Auto {
            left.kind
        } else {
            opts.left
        };
        let right = if opts.right == Auto {
            right.kind
        } else {
            opts.right
        };
        let separate = relation == Separate;
        let (lanes, kib) = match (left, right) {
            // Avoid unrelated seeks even when only one side rotates.
            (Hdd, _) | (_, Hdd) => {
                if separate {
                    (1, 2048)
                } else {
                    (1, 8192)
                }
            }
            (Network, _) | (_, Network) => {
                if relation == Shared {
                    (2, 1024)
                } else {
                    (3, 1024)
                }
            }
            (Nvme | Ram, Nvme | Ram) => {
                if separate {
                    (8, 1024)
                } else {
                    (4, 1024)
                }
            }
            (Auto, _) | (_, Auto) => {
                if separate {
                    (2, 1024)
                } else {
                    (1, 2048)
                }
            }
            _ => {
                if separate {
                    (4, 512)
                } else {
                    (2, 1024)
                }
            }
        };
        let cpus = std::thread::available_parallelism().map_or(2, usize::from);
        let workers = if opts.workers == 0 {
            lanes.min(cpus)
        } else {
            usize::from(opts.workers).min(32)
        };
        let buffer = if opts.buffer_kib == 0 {
            kib
        } else {
            (opts.buffer_kib as usize).clamp(64, 16384)
        };
        Self {
            #[cfg(target_os = "linux")]
            reflink,
            network_volume,
            left,
            right,
            relation,
            workers,
            buffer: buffer * 1024,
            native: cfg!(any(target_os = "linux", target_os = "macos", windows))
                && !opts.buffered_only,
            manual: *opts != Tuning::default(),
        }
    }
    // Split a large pair within the same bounded pool. Independent media
    // can overlap reads. Keep one stream on a shared spindle or network.
    pub fn parallel_reads(self, size: u64) -> bool {
        use Medium::*;
        let solid = |kind| matches!(kind, Ssd | Nvme | Ram);
        size >= 1024 * 1024
            && self.workers > 1
            && (self.relation == Relation::Separate || solid(self.left) && solid(self.right))
    }
    pub fn batch_file_limit(self, target: usize) -> u64 {
        use Medium::*;
        let media = [self.left, self.right];
        match (media[1 - target], media[target]) {
            (Network, _) | (_, Network) => 0,
            (Ssd | Nvme | Ram, Ssd | Nvme) => 1024 * 1024,
            _ => 256 * 1024,
        }
    }
    pub fn summary(&self) -> String {
        let relation = match self.relation {
            Relation::Auto => "盘关系未知",
            Relation::Shared => "同盘",
            Relation::Separate => "跨盘",
        };
        format!(
            "{} ↔ {}   {} {} 路   {} KiB{}",
            self.left.label(),
            self.right.label(),
            relation,
            self.workers,
            self.buffer / 1024,
            if self.manual { "  手动" } else { "" }
        )
    }
    fn pool(&self, background: bool) -> anyhow::Result<rayon::ThreadPool> {
        Ok(rayon::ThreadPoolBuilder::new()
            .num_threads(self.workers)
            .start_handler(move |_| {
                if background {
                    priority::lower();
                }
            })
            .thread_name(|n| format!("sync-io-{n}"))
            .build()?)
    }
}

/// Separate mounts of a share draw on the same free space. A rename
/// across those mounts can still require a full copy of the old file.
pub(crate) struct Capacity {
    pub volume: String,
    mount: Option<String>,
    pub free: u64,
}

impl Capacity {
    pub fn same_mount(&self, other: &Self) -> bool {
        self.volume == other.volume && self.mount == other.mount
    }
}

#[test]
fn share_aliases_combine_capacity_but_need_separate_archive_space() {
    let mounted = |mount: &str| Capacity {
        volume: share_key("server", "team"),
        mount: Some(mount.to_owned()),
        free: 2048,
    };
    let source = mounted("a");
    let archive = mounted("b");
    assert_eq!(source.volume, archive.volume);
    assert!(!source.same_mount(&archive));
    assert!(source.same_mount(&mounted("a")));
}

pub(crate) fn capacity(root: &Path) -> Option<Capacity> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use std::os::unix::fs::MetadataExt;
        let stats = rustix::fs::statvfs(root).ok()?;
        let unit = if stats.f_frsize == 0 {
            stats.f_bsize
        } else {
            stats.f_frsize
        };
        let free = stats.f_bavail.saturating_mul(unit);
        let device = root.metadata().ok()?.dev().to_string();
        #[cfg(target_os = "macos")]
        if let Some(volume) = macos::share_volume(root) {
            return Some(Capacity {
                volume,
                mount: Some(device),
                free,
            });
        }
        Some(Capacity {
            volume: device,
            mount: None,
            free,
        })
    }
    #[cfg(windows)]
    {
        use std::{os::windows::ffi::OsStrExt, ptr};
        use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
        let path: Vec<_> = root.as_os_str().encode_wide().chain(Some(0)).collect();
        let mut bytes = 0;
        // SAFETY: path is terminated, bytes is writable and the optional
        // total-capacity output pointers are unused.
        if unsafe {
            GetDiskFreeSpaceExW(path.as_ptr(), &mut bytes, ptr::null_mut(), ptr::null_mut())
        } == 0
        {
            return None;
        }
        let (volume, network) = if crate::engine::remote::is_path(root) {
            (None, true)
        } else {
            windows::volume_identity(root).unwrap_or((None, false))
        };
        let mount = if network {
            Some(
                root.components()
                    .next()?
                    .as_os_str()
                    .to_string_lossy()
                    .to_lowercase(),
            )
        } else {
            None
        };
        Some(Capacity {
            volume: volume.unwrap_or_else(|| root.display().to_string()),
            mount,
            free: bytes,
        })
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    None
}

/// A label is usable only if it selects one mounted volume unambiguously.
pub fn volume(label: &str) -> anyhow::Result<std::path::PathBuf> {
    #[cfg(target_os = "linux")]
    let paths = linux::mounts(label)?;
    #[cfg(target_os = "macos")]
    let paths = macos::mounts(label)?;
    #[cfg(windows)]
    let paths = windows::mounts(label);
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    let paths: Vec<std::path::PathBuf> = Vec::new();
    if paths.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotConnected,
            format!("未找到已挂载的卷 [{label}]"),
        )
        .into());
    }
    anyhow::ensure!(
        paths.len() == 1,
        "卷 [{label}] 对应多个挂载目录，请指定绝对路径"
    );
    Ok(paths.into_iter().next().unwrap())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pool_reuse_respects_worker_limit() {
        let mut workers = Workers::new(false);
        let mut policy = Policy::decide(Device::default(), Device::default(), &Tuning::default());
        policy.workers = 1;
        let thread = || std::thread::current().id();
        let id = workers.for_policy(policy).unwrap().install(thread);
        policy.buffer *= 2;
        assert_eq!(workers.for_policy(policy).unwrap().install(thread), id);
        policy.workers = 3;
        assert_eq!(workers.for_policy(policy).unwrap().current_num_threads(), 3);
    }

    fn drive(kind: Medium, disks: &[&str]) -> Device {
        Device {
            kind,
            disks: disks.iter().map(|s| s.to_string()).collect(),
            volume: None,
            #[cfg(target_os = "linux")]
            btrfs: false,
        }
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn reflink_only_on_a_known_shared_btrfs_volume() {
        let device = |id: &str| Device {
            btrfs: true,
            volume: Some(id.into()),
            ..drive(Medium::Nvme, &["nvme0n1"])
        };
        let mut tune = Tuning::default();
        assert!(Policy::decide(device("A"), device("A"), &tune).reflink);
        assert!(!Policy::decide(device("A"), device("B"), &tune).reflink);
        let mut second = device("A");
        second.btrfs = false;
        assert!(!Policy::decide(device("A"), second, &tune).reflink);
        tune.buffered_only = true;
        assert!(!Policy::decide(device("A"), device("A"), &tune).reflink);
        tune.buffered_only = false;
        tune.relation = Relation::Separate;
        assert!(!Policy::decide(device("A"), device("A"), &tune).reflink);
    }
    #[test]
    fn partitions_arrays_and_unknowns() {
        let h = || drive(Medium::Hdd, &["sda"]);
        let array = || drive(Medium::Ssd, &["sdb", "sda"]);
        let opts = Tuning::default();
        let p = Policy::decide(h(), array(), &opts);
        assert_eq!(p.relation, Relation::Shared);
        assert_eq!(p.workers, 1);
        let cross = Policy::decide(h(), drive(Medium::Hdd, &["sdc"]), &opts);
        assert_eq!(cross.relation, Relation::Separate);
        assert!(p.buffer > cross.buffer);
        let unknown = Policy::decide(Device::default(), Device::default(), &opts);
        assert_eq!(unknown.relation, Relation::Auto);
        assert_eq!(unknown.workers, 1);
    }
    #[test]
    fn batching_distinguishes_target_from_input() {
        let p = Policy::decide(
            drive(Medium::Ram, &["ram"]),
            drive(Medium::Nvme, &["fast"]),
            &Tuning::default(),
        );
        assert_eq!(p.batch_file_limit(1), 1024 * 1024);
        assert_eq!(p.batch_file_limit(0), 256 * 1024);
    }
    #[test]
    fn tuning_cannot_override_network_volume_detection() {
        let policy = Policy::decide(
            drive(Medium::Network, &[]),
            drive(Medium::Ssd, &["disk"]),
            &Tuning {
                left: Medium::Ssd,
                right: Medium::Network,
                ..Default::default()
            },
        );
        assert_eq!(policy.network_volume, [true, false]);
        assert_eq!((policy.left, policy.right), (Medium::Ssd, Medium::Network));
    }
    #[test]
    fn manual_settings_override_detection() {
        let p = Policy::decide(
            drive(Medium::Hdd, &["a"]),
            drive(Medium::Hdd, &["a"]),
            &Tuning {
                workers: 6,
                buffer_kib: 512,
                left: Medium::Ssd,
                relation: Relation::Separate,
                buffered_only: true,
                ..Default::default()
            },
        );
        assert_eq!(
            (p.workers, p.buffer, p.relation, p.left),
            (6, 524288, Relation::Separate, Medium::Ssd)
        );
        assert!(!p.native);
    }
}

mod priority;
