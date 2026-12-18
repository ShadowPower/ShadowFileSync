//! Pure-Rust Linux USB bulk transport via direct kernel `usbfs` ioctls
//! (`/dev/bus/usb/BBB/DDD` + `/sys/bus/usb/devices`).
//!
//! Zero external C library dependencies: no `libmtp`, no `libusb`, no `dlopen`.
use super::ptp::UsbBulk;
use anyhow::{Context, Result, bail, ensure};
use std::{
    ffi::c_void,
    fs::{self, File, OpenOptions},
    os::fd::AsRawFd,
    path::{Path, PathBuf},
};

const MAX_USBFS_BUFFER: usize = 16 * 1024;

// Linux generic ioctl encoding (<asm-generic/ioctl.h>)
const IOC_READ: u32 = 2;
const IOC_WRITE: u32 = 1;

const fn ioc(dir: u32, ty: u8, nr: u8, size: usize) -> libc::Ioctl {
    (((dir & 0x3) << 30) | (((size as u32) & 0x3fff) << 16) | ((ty as u32) << 8) | (nr as u32))
        as libc::Ioctl
}

#[repr(C)]
struct UsbDevFsCtrlTransfer {
    b_request_type: u8,
    b_request: u8,
    w_value: u16,
    w_index: u16,
    w_length: u16,
    timeout: u32,
    data: *mut c_void,
}

#[repr(C)]
struct UsbDevFsBulkTransfer {
    ep: u32,
    len: u32,
    timeout: u32,
    data: *mut c_void,
}

const USBDEVFS_CONTROL: libc::Ioctl = ioc(
    IOC_READ | IOC_WRITE,
    b'U',
    0,
    std::mem::size_of::<UsbDevFsCtrlTransfer>(),
);
const USBDEVFS_BULK: libc::Ioctl = ioc(
    IOC_READ | IOC_WRITE,
    b'U',
    2,
    std::mem::size_of::<UsbDevFsBulkTransfer>(),
);
const USBDEVFS_CLAIMINTERFACE: libc::Ioctl = ioc(IOC_READ, b'U', 15, std::mem::size_of::<u32>());
const USBDEVFS_RELEASEINTERFACE: libc::Ioctl = ioc(IOC_READ, b'U', 16, std::mem::size_of::<u32>());
const USBDEVFS_CLEAR_HALT: libc::Ioctl = ioc(IOC_READ, b'U', 21, std::mem::size_of::<u32>());

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct InterfaceCandidate {
    pub interface_num: u32,
    pub ep_in: u8,
    pub ep_out: u8,
    pub max_packet: usize,
}

#[derive(Clone, Debug)]
pub(super) struct Candidate {
    pub dev_path: PathBuf,
    pub interfaces: Vec<InterfaceCandidate>,
    pub product: String,
    pub serial: String,
    pub vendor_id: u16,
    pub product_id: u16,
    pub needs_os_desc_probe: bool,
}

fn read_trimmed(path: &Path) -> Option<String> {
    fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

fn read_hex_u16(path: &Path) -> Option<u16> {
    let s = read_trimmed(path)?;
    u16::from_str_radix(s.trim_start_matches("0x").trim_start_matches("0X"), 16).ok()
}

fn read_hex_u8(path: &Path) -> Option<u8> {
    let s = read_trimmed(path)?;
    u8::from_str_radix(s.trim_start_matches("0x").trim_start_matches("0X"), 16).ok()
}

fn read_dec_u32(path: &Path) -> Option<u32> {
    read_trimmed(path)?.parse().ok()
}

fn find_bulk_endpoints(iface_dir: &Path) -> Option<(u8, u8, usize, bool)> {
    let mut ep_in = None;
    let mut ep_out = None;
    let mut has_intr = false;
    let mut max_packet = 512usize;
    let entries = fs::read_dir(iface_dir).ok()?;
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !name.to_string_lossy().starts_with("ep_") {
            continue;
        }
        let p = entry.path();
        let Some(attrs) = read_hex_u8(&p.join("bmAttributes")) else {
            continue;
        };
        let Some(addr) = read_hex_u8(&p.join("bEndpointAddress")) else {
            continue;
        };
        let xfer = attrs & 0x03;
        if xfer == 0x03 && (addr & 0x80) != 0 {
            has_intr = true;
            continue;
        }
        // Bulk transfer type == 0x02
        if xfer != 0x02 {
            continue;
        }
        if let Some(mps) = read_hex_u16(&p.join("wMaxPacketSize")) {
            let m = (mps & 0x07ff) as usize;
            if m >= 64 {
                max_packet = m;
            }
        }
        if (addr & 0x80) != 0 {
            ep_in.get_or_insert(addr);
        } else {
            ep_out.get_or_insert(addr);
        }
    }
    Some((ep_in?, ep_out?, max_packet, has_intr))
}

fn select_device_interfaces(
    mut definite: Vec<InterfaceCandidate>,
    mut vendor: Vec<InterfaceCandidate>,
) -> Option<(Vec<InterfaceCandidate>, bool)> {
    if !definite.is_empty() {
        definite.sort_by_key(|i| i.interface_num);
        return Some((definite, false));
    }
    if !vendor.is_empty() {
        vendor.sort_by_key(|i| i.interface_num);
        return Some((vendor, true));
    }
    None
}

/// Enumerate USB devices in `/sys/bus/usb/devices` that expose a Still Imaging
/// (PTP/MTP class `06/01/01`) or Vendor-specific MTP (`ff`) bulk interface.
pub(super) fn discover_candidates() -> Vec<Candidate> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir("/sys/bus/usb/devices") else {
        return out;
    };
    for entry in entries.flatten() {
        let dev_dir = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        // Skip interface entries ("1-2:1.0") and root hubs ("usb1").
        if name.contains(':') || name.starts_with("usb") {
            continue;
        }
        let (Some(bus), Some(dev), Some(vid), Some(pid)) = (
            read_dec_u32(&dev_dir.join("busnum")),
            read_dec_u32(&dev_dir.join("devnum")),
            read_hex_u16(&dev_dir.join("idVendor")),
            read_hex_u16(&dev_dir.join("idProduct")),
        ) else {
            continue;
        };
        let product = read_trimmed(&dev_dir.join("product")).unwrap_or_default();
        let serial = read_trimmed(&dev_dir.join("serial")).unwrap_or_default();
        let dev_path = PathBuf::from(format!("/dev/bus/usb/{bus:03}/{dev:03}"));
        let Ok(children) = fs::read_dir(&dev_dir) else {
            continue;
        };
        let mut definite = Vec::new();
        let mut vendor = Vec::new();
        for child in children.flatten() {
            let cname = child.file_name().to_string_lossy().into_owned();
            if !cname.contains(':') {
                continue;
            }
            let iface_dir = child.path();
            let (Some(cls), Some(sub), Some(proto), Some(inum)) = (
                read_hex_u8(&iface_dir.join("bInterfaceClass")),
                read_hex_u8(&iface_dir.join("bInterfaceSubClass")),
                read_hex_u8(&iface_dir.join("bInterfaceProtocol")),
                read_hex_u8(&iface_dir.join("bInterfaceNumber")),
            ) else {
                continue;
            };
            // Skip Android ADB / Fastboot vendor interfaces (0xFF/0x42/*).
            if cls == 0xFF && sub == 0x42 {
                continue;
            }
            let iface_label = read_trimmed(&iface_dir.join("interface")).unwrap_or_default();
            let label_is_mtp = iface_label.to_ascii_uppercase().contains("MTP");
            let is_ptp = cls == 0x06 && sub == 0x01 && proto == 0x01;
            let is_vendor = cls == 0xFF;
            if !is_ptp && !label_is_mtp && !is_vendor {
                continue;
            }
            let Some((ep_in, ep_out, max_packet, has_intr)) = find_bulk_endpoints(&iface_dir)
            else {
                continue;
            };
            // Per MTP 1.1, generic vendor-class MTP interfaces also expose an Interrupt IN pipe.
            if is_vendor && !label_is_mtp && !has_intr {
                continue;
            }
            let iface = InterfaceCandidate {
                interface_num: inum as u32,
                ep_in,
                ep_out,
                max_packet,
            };
            if is_ptp || label_is_mtp {
                definite.push(iface);
            } else {
                vendor.push(iface);
            }
        }
        if let Some((interfaces, needs_os_desc_probe)) = select_device_interfaces(definite, vendor)
        {
            out.push(Candidate {
                dev_path,
                interfaces,
                product,
                serial,
                vendor_id: vid,
                product_id: pid,
                needs_os_desc_probe,
            });
        }
    }
    out.sort_by(|a, b| a.dev_path.cmp(&b.dev_path));
    out
}

fn parse_ms_os_mtp_ifaces(compat: &[u8]) -> Option<Vec<u32>> {
    if compat.len() < 40 {
        return None;
    }
    // Header is 16 bytes ([8] = bCount), followed by bCount 24-byte function sections:
    // [0]=bFirstInterfaceNumber, [2..10]=compatibleID ("MTP\0...")
    let count = compat[8] as usize;
    let sections = compat[16..].as_chunks::<24>().0;
    let limit = if count == 0 {
        sections.len()
    } else {
        count.min(sections.len())
    };
    let ifaces: Vec<u32> = sections[..limit]
        .iter()
        .filter(|sec| sec[2..6] == *b"MTP\0")
        .map(|sec| sec[0] as u32)
        .collect();
    (!ifaces.is_empty()).then_some(ifaces)
}

fn probe_ms_os_mtp_ifaces(file: &File) -> Option<Vec<u32>> {
    let mut os_str = [0u8; 18];
    let mut ctrl = UsbDevFsCtrlTransfer {
        b_request_type: 0x80, // Device-to-Host | Standard | Device
        b_request: 0x06,      // GET_DESCRIPTOR
        w_value: 0x03EE,      // String descriptor index 0xEE
        w_index: 0x0000,
        w_length: os_str.len() as u16,
        timeout: 1000,
        data: os_str.as_mut_ptr().cast(),
    };
    // SAFETY: `file` is a valid usbfs fd and `ctrl` points to live `os_str`.
    let rc = unsafe { libc::ioctl(file.as_raw_fd(), USBDEVFS_CONTROL, &mut ctrl) };
    if rc < 18 || os_str[1] != 0x03 {
        return None;
    }
    // Check UTF-16LE signature "MSFT100" at bytes 2..16
    const MSFT100: [u8; 14] = [
        b'M', 0, b'S', 0, b'F', 0, b'T', 0, b'1', 0, b'0', 0, b'0', 0,
    ];
    if os_str[2..16] != MSFT100 {
        return None;
    }
    let vendor_code = os_str[16];
    let mut compat = [0u8; 256];
    let mut ctrl2 = UsbDevFsCtrlTransfer {
        b_request_type: 0xC0, // Device-to-Host | Vendor | Device
        b_request: vendor_code,
        w_value: 0x0000,
        w_index: 0x0004, // Extended Compat ID
        w_length: compat.len() as u16,
        timeout: 1000,
        data: compat.as_mut_ptr().cast(),
    };
    let rc2 = unsafe { libc::ioctl(file.as_raw_fd(), USBDEVFS_CONTROL, &mut ctrl2) };
    if rc2 < 40 {
        return None;
    }
    let got = (rc2 as usize).min(compat.len());
    parse_ms_os_mtp_ifaces(&compat[..got])
}

pub(super) struct LinuxUsb {
    file: File,
    interface_num: u32,
    ep_in: u8,
    ep_out: u8,
    max_packet: usize,
}

impl LinuxUsb {
    pub fn open(c: &Candidate) -> Result<Option<Self>> {
        let file = match OpenOptions::new().read(true).write(true).open(&c.dev_path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                bail!(
                    "无权访问 USB 设备 {}（请检查 udev 权限或当前用户是否在 plugdev 组）",
                    c.dev_path.display()
                );
            }
            Err(e) => {
                return Err(e)
                    .with_context(|| format!("无法打开 USB 设备 {}", c.dev_path.display()));
            }
        };
        let mtp_ifaces = if c.needs_os_desc_probe {
            match probe_ms_os_mtp_ifaces(&file) {
                Some(ifaces) => Some(ifaces),
                None => return Ok(None),
            }
        } else {
            None
        };
        let mut first_err: Option<anyhow::Error> = None;
        for iface_cand in &c.interfaces {
            if let Some(ref allowed) = mtp_ifaces
                && !allowed.contains(&iface_cand.interface_num)
            {
                continue;
            }
            let mut iface = iface_cand.interface_num;
            // SAFETY: `file` is a valid usbfs fd and `iface` is a valid u32 pointer.
            let rc = unsafe { libc::ioctl(file.as_raw_fd(), USBDEVFS_CLAIMINTERFACE, &mut iface) };
            if rc < 0 {
                let err = std::io::Error::last_os_error();
                let mapped = if err.raw_os_error() == Some(libc::EBUSY) {
                    anyhow::anyhow!(
                        "USB MTP 设备正被其他程序占用（请先在系统文件管理器中卸载该手机的 MTP 挂载，再重试）"
                    )
                } else {
                    anyhow::Error::from(err).context("占用 USB MTP 接口失败")
                };
                if first_err.is_none() {
                    first_err = Some(mapped);
                }
                continue;
            }
            return Ok(Some(Self {
                file,
                interface_num: iface_cand.interface_num,
                ep_in: iface_cand.ep_in,
                ep_out: iface_cand.ep_out,
                max_packet: iface_cand.max_packet,
            }));
        }
        if let Some(err) = first_err {
            return Err(err);
        }
        Ok(None)
    }
}

impl Drop for LinuxUsb {
    fn drop(&mut self) {
        let mut iface = self.interface_num;
        // SAFETY: releasing our previously claimed USB interface.
        unsafe {
            let _ = libc::ioctl(self.file.as_raw_fd(), USBDEVFS_RELEASEINTERFACE, &mut iface);
        }
    }
}

impl UsbBulk for LinuxUsb {
    fn bulk_write(&mut self, data: &[u8], timeout_ms: u32) -> Result<usize> {
        let len = data.len().min(MAX_USBFS_BUFFER);
        let mut xfer = UsbDevFsBulkTransfer {
            ep: self.ep_out as u32,
            len: len as u32,
            timeout: timeout_ms,
            data: data.as_ptr() as *mut c_void,
        };
        // SAFETY: `xfer.data` is valid for `xfer.len` readable bytes during ioctl.
        let rc = unsafe { libc::ioctl(self.file.as_raw_fd(), USBDEVFS_BULK, &mut xfer) };
        ensure!(
            rc >= 0,
            "USB Bulk 写入失败：{}",
            std::io::Error::last_os_error()
        );
        Ok(rc as usize)
    }

    fn bulk_read(&mut self, buf: &mut [u8], timeout_ms: u32) -> Result<usize> {
        let len = buf.len().min(MAX_USBFS_BUFFER);
        let mut xfer = UsbDevFsBulkTransfer {
            ep: self.ep_in as u32,
            len: len as u32,
            timeout: timeout_ms,
            data: buf.as_mut_ptr().cast(),
        };
        // SAFETY: `xfer.data` is valid for `xfer.len` writable bytes during ioctl.
        let rc = unsafe { libc::ioctl(self.file.as_raw_fd(), USBDEVFS_BULK, &mut xfer) };
        ensure!(
            rc >= 0,
            "USB Bulk 读取失败：{}",
            std::io::Error::last_os_error()
        );
        Ok(rc as usize)
    }

    fn max_packet_size(&self) -> usize {
        self.max_packet
    }

    fn clear_halt(&mut self) {
        for ep in [self.ep_in as u32, self.ep_out as u32] {
            let mut e = ep;
            // SAFETY: clearing endpoint stall on our open usbfs fd.
            unsafe {
                let _ = libc::ioctl(self.file.as_raw_fd(), USBDEVFS_CLEAR_HALT, &mut e);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ioctl_numbers_match_linux_usbdevice_fs_abi() {
        #[cfg(target_pointer_width = "64")]
        {
            assert_eq!(USBDEVFS_CONTROL, 0xc018_5500);
            assert_eq!(USBDEVFS_BULK, 0xc018_5502);
        }
        assert_eq!(USBDEVFS_CLAIMINTERFACE, 0x8004_550f);
        assert_eq!(USBDEVFS_RELEASEINTERFACE, 0x8004_5510);
        assert_eq!(USBDEVFS_CLEAR_HALT, 0x8004_5515);
    }

    #[test]
    fn sysfs_discovery_is_safe_without_usb_devices() {
        let _ = discover_candidates();
    }

    #[test]
    fn vendor_interface_candidates_keep_all_interfaces_sorted_and_match_ms_os_descriptor() {
        let iface = |num: u32| InterfaceCandidate {
            interface_num: num,
            ep_in: 0x81,
            ep_out: 0x01,
            max_packet: 512,
        };
        // Multiple 0xFF vendor interfaces discovered out-of-order are ALL kept in sorted order.
        let (selected, needs_probe) =
            select_device_interfaces(vec![], vec![iface(3), iface(1), iface(2)]).unwrap();
        assert!(needs_probe);
        assert_eq!(
            selected.iter().map(|i| i.interface_num).collect::<Vec<_>>(),
            vec![1, 2, 3]
        );

        // Build an MS OS Extended Compat ID descriptor declaring interface 2 as "MTP".
        let mut compat = vec![0u8; 16 + 24 * 2];
        compat[16] = 1; // section 0: interface 1 -> "WINUSB"
        compat[18..24].copy_from_slice(b"WINUSB");
        compat[40] = 2; // section 1: interface 2 -> "MTP"
        compat[42..45].copy_from_slice(b"MTP");
        let mtp_ifaces = parse_ms_os_mtp_ifaces(&compat).unwrap();
        assert_eq!(mtp_ifaces, vec![2]);
        let matched: Vec<u32> = selected
            .iter()
            .filter(|i| mtp_ifaces.contains(&i.interface_num))
            .map(|i| i.interface_num)
            .collect();
        assert_eq!(matched, vec![2]);

        // Definite MTP interface takes precedence over vendor interfaces.
        let (definite, needs_probe) =
            select_device_interfaces(vec![iface(0)], vec![iface(2), iface(3)]).unwrap();
        assert!(!needs_probe);
        assert_eq!(
            definite.iter().map(|i| i.interface_num).collect::<Vec<_>>(),
            vec![0]
        );
    }
}
