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

#[derive(Clone, Debug)]
pub(super) struct Candidate {
    pub dev_path: PathBuf,
    pub interface_num: u32,
    pub ep_in: u8,
    pub ep_out: u8,
    pub max_packet: usize,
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
        let mut best: Option<(u8, Candidate)> = None;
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
            let priority = if is_ptp || label_is_mtp { 0 } else { 1 };
            let needs_os_desc_probe = is_vendor && !label_is_mtp;
            let cand = Candidate {
                dev_path: dev_path.clone(),
                interface_num: inum as u32,
                ep_in,
                ep_out,
                max_packet,
                product: product.clone(),
                serial: serial.clone(),
                vendor_id: vid,
                product_id: pid,
                needs_os_desc_probe,
            };
            if best.as_ref().is_none_or(|(p, _)| priority < *p) {
                best = Some((priority, cand));
                if priority == 0 {
                    break;
                }
            }
        }
        if let Some((_, cand)) = best {
            out.push(cand);
        }
    }
    out
}

fn probe_ms_os_mtp(file: &File, interface_num: u32) -> bool {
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
        return false;
    }
    // Check UTF-16LE signature "MSFT100" at bytes 2..16
    const MSFT100: [u8; 14] = [
        b'M', 0, b'S', 0, b'F', 0, b'T', 0, b'1', 0, b'0', 0, b'0', 0,
    ];
    if os_str[2..16] != MSFT100 {
        return false;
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
        return false;
    }
    let got = (rc2 as usize).min(compat.len());
    // Header is 16 bytes, followed by 24-byte function sections:
    // [0]=bFirstInterfaceNumber, [2..10]=compatibleID ("MTP\0...")
    compat[16..got]
        .as_chunks::<24>()
        .0
        .iter()
        .any(|sec| sec[0] as u32 == interface_num && sec[2..5] == *b"MTP")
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
        if c.needs_os_desc_probe && !probe_ms_os_mtp(&file, c.interface_num) {
            return Ok(None);
        }
        let mut iface = c.interface_num;
        // SAFETY: `file` is a valid usbfs fd and `iface` is a valid u32 pointer.
        let rc = unsafe { libc::ioctl(file.as_raw_fd(), USBDEVFS_CLAIMINTERFACE, &mut iface) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EBUSY) {
                bail!(
                    "USB MTP 设备正被其他程序占用（请先在系统文件管理器中卸载该手机的 MTP 挂载，再重试）"
                );
            }
            return Err(err).context("占用 USB MTP 接口失败");
        }
        Ok(Some(Self {
            file,
            interface_num: c.interface_num,
            ep_in: c.ep_in,
            ep_out: c.ep_out,
            max_packet: c.max_packet,
        }))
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
}
