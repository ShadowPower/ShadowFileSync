//! Pure-Rust Linux USB bulk transport via direct kernel `usbfs` ioctls
//! (`/dev/bus/usb/BBB/DDD` + `/sys/bus/usb/devices`).
//!
//! Zero external C library dependencies: no `libmtp`, no `libusb`, no `dlopen`.
use super::ptp::{UsbBulk, align_bulk_in_len};
use anyhow::{Context, Result, bail, ensure};
use std::{
    ffi::c_void,
    fs::{self, File, OpenOptions},
    os::fd::AsRawFd,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering::Relaxed},
    time::{Duration, Instant},
};

const MAX_USBFS_BUFFER: usize = 16 * 1024;
const MAX_URB_BUFFER_SG: usize = 256 * 1024;
const MAX_URB_BUFFER_FALLBACK: usize = 64 * 1024;
const URB_POLL_SLICE_MS: i32 = 25;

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

#[repr(C)]
struct UsbDevFsUrb {
    ty: u8,
    endpoint: u8,
    status: i32,
    flags: u32,
    buffer: *mut c_void,
    buffer_length: i32,
    actual_length: i32,
    start_frame: i32,
    number_of_packets: i32,
    error_count: i32,
    signr: u32,
    usercontext: *mut c_void,
}

const USBDEVFS_URB_TYPE_BULK: u8 = 3;
const USBDEVFS_CAP_BULK_SCATTER_GATHER: u32 = 0x8;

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
const USBDEVFS_SUBMITURB: libc::Ioctl = ioc(IOC_READ, b'U', 10, std::mem::size_of::<UsbDevFsUrb>());
const USBDEVFS_DISCARDURB: libc::Ioctl = ioc(0, b'U', 11, 0);
const USBDEVFS_REAPURBNDELAY: libc::Ioctl =
    ioc(IOC_WRITE, b'U', 13, std::mem::size_of::<*mut c_void>());
const USBDEVFS_CLAIMINTERFACE: libc::Ioctl = ioc(IOC_READ, b'U', 15, std::mem::size_of::<u32>());
const USBDEVFS_RELEASEINTERFACE: libc::Ioctl = ioc(IOC_READ, b'U', 16, std::mem::size_of::<u32>());
const USBDEVFS_CLEAR_HALT: libc::Ioctl = ioc(IOC_READ, b'U', 21, std::mem::size_of::<u32>());
const USBDEVFS_GET_CAPABILITIES: libc::Ioctl = ioc(IOC_READ, b'U', 26, std::mem::size_of::<u32>());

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
    vendor_id: u16,
    product_id: u16,
    max_urb_size: usize,
    use_urb: bool,
}

/// Reusable DMA-safe slot for pipelined 2-URB async transfers.
/// Owns both the kernel `UsbDevFsUrb` descriptor and its transfer buffer so
/// `Drop` can guarantee neither is freed while the host controller owns them.
struct UrbSlot {
    buf: Option<Vec<u8>>,
    urb: Option<Box<UsbDevFsUrb>>,
    in_flight: bool,
    submitted_len: usize,
    submitted_at: Instant,
    completed: Option<(i32, usize)>,
}

impl UrbSlot {
    fn new(cap: usize) -> Self {
        Self {
            buf: Some(vec![0u8; cap]),
            urb: Some(Box::new(UsbDevFsUrb {
                ty: USBDEVFS_URB_TYPE_BULK,
                endpoint: 0,
                status: 0,
                flags: 0,
                buffer: std::ptr::null_mut(),
                buffer_length: 0,
                actual_length: 0,
                start_frame: 0,
                number_of_packets: 0,
                error_count: 0,
                signr: 0,
                usercontext: std::ptr::null_mut(),
            })),
            in_flight: false,
            submitted_len: 0,
            submitted_at: Instant::now(),
            completed: None,
        }
    }

    fn buf(&self) -> &[u8] {
        debug_assert!(!self.in_flight);
        self.buf.as_deref().unwrap()
    }

    fn buf_mut(&mut self) -> &mut [u8] {
        debug_assert!(!self.in_flight);
        self.buf.as_deref_mut().unwrap()
    }

    fn submit(&mut self, fd: i32, endpoint: u8, len: usize) -> std::io::Result<()> {
        debug_assert!(!self.in_flight);
        let buf = self.buf.as_mut().unwrap();
        debug_assert!(len <= buf.len());
        let urb = self.urb.as_deref_mut().unwrap();
        urb.ty = USBDEVFS_URB_TYPE_BULK;
        urb.endpoint = endpoint;
        urb.status = 0;
        urb.flags = 0;
        urb.buffer = buf.as_mut_ptr().cast();
        urb.buffer_length = len as i32;
        urb.actual_length = 0;
        urb.start_frame = 0;
        urb.number_of_packets = 0;
        urb.error_count = 0;
        urb.signr = 0;
        urb.usercontext = std::ptr::null_mut();
        let ptr: *mut UsbDevFsUrb = urb;
        // SAFETY: `fd` is an open usbfs descriptor, `urb` and `buf` are heap-allocated
        // and stay alive and unaliased until `reap` clears `in_flight`.
        let rc = unsafe { libc::ioctl(fd, USBDEVFS_SUBMITURB, ptr) };
        if rc < 0 {
            return Err(std::io::Error::last_os_error());
        }
        self.in_flight = true;
        self.submitted_len = len;
        self.submitted_at = Instant::now();
        self.completed = None;
        Ok(())
    }
}

struct UrbPair {
    fd: i32,
    slots: [UrbSlot; 2],
}

impl UrbPair {
    fn new(fd: i32, cap: usize) -> Self {
        Self {
            fd,
            slots: [UrbSlot::new(cap), UrbSlot::new(cap)],
        }
    }

    fn try_reap_any(&mut self) -> std::io::Result<Option<(usize, i32, usize)>> {
        let mut reaped: *mut UsbDevFsUrb = std::ptr::null_mut();
        // SAFETY: `reaped` receives the pointer to a completed URB submitted on `self.fd`.
        let rc = unsafe { libc::ioctl(self.fd, USBDEVFS_REAPURBNDELAY, &mut reaped) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EAGAIN) {
                return Ok(None);
            }
            return Err(err);
        }
        for (idx, slot) in self.slots.iter_mut().enumerate() {
            if slot.in_flight
                && let Some(urb) = slot.urb.as_deref_mut()
                && std::ptr::eq(reaped, urb as *mut UsbDevFsUrb)
            {
                slot.in_flight = false;
                return Ok(Some((idx, urb.status, urb.actual_length.max(0) as usize)));
            }
        }
        Ok(None)
    }

    fn wait_reap_slot(
        &mut self,
        target: usize,
        timeout_ms: u32,
        cancel: Option<&AtomicBool>,
    ) -> Result<(i32, usize)> {
        if let Some(done) = self.slots[target].completed.take() {
            return Ok(done);
        }
        let deadline =
            self.slots[target].submitted_at + Duration::from_millis(u64::from(timeout_ms));
        loop {
            while let Some((idx, status, actual)) =
                self.try_reap_any().context("USB Bulk 回收 URB 失败")?
            {
                if idx == target {
                    return Ok((status, actual));
                }
                self.slots[idx].completed = Some((status, actual));
            }
            if cancel.is_some_and(|c| c.load(Relaxed)) {
                self.discard_all_collecting(None);
                bail!("操作已取消");
            }
            let now = Instant::now();
            if now >= deadline {
                self.discard_all_collecting(None);
                bail!("USB Bulk 传输超时（{timeout_ms} ms）");
            }
            let rem_ms = deadline.saturating_duration_since(now).as_millis() as i32;
            let wait_ms = rem_ms.clamp(1, URB_POLL_SLICE_MS);
            let mut pfd = libc::pollfd {
                fd: self.fd,
                events: libc::POLLOUT,
                revents: 0,
            };
            // SAFETY: valid single-element pollfd slice.
            let prc = unsafe { libc::poll(&mut pfd, 1, wait_ms) };
            if prc < 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                self.discard_all_collecting(None);
                return Err(err).context("USB Bulk 轮询失败");
            }
            if (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
                while let Ok(Some((idx, status, actual))) = self.try_reap_any() {
                    if idx == target && status == 0 {
                        return Ok((status, actual));
                    }
                    self.slots[idx].completed = Some((status, actual));
                }
                self.discard_all_collecting(None);
                bail!("USB MTP 设备已断开连接");
            }
        }
    }

    fn discard_all_collecting(&mut self, mut extra_out: Option<&mut Vec<u8>>) {
        for slot in &mut self.slots {
            if slot.in_flight
                && let Some(urb) = slot.urb.as_deref_mut()
            {
                let ptr: *mut UsbDevFsUrb = urb;
                // SAFETY: discarding our in-flight URB before reaping/dropping.
                unsafe {
                    let _ = libc::ioctl(self.fd, USBDEVFS_DISCARDURB, ptr);
                }
            }
        }
        let deadline = Instant::now() + Duration::from_millis(500);
        while self.slots.iter().any(|s| s.in_flight) && Instant::now() < deadline {
            match self.try_reap_any() {
                Ok(Some((idx, status, actual))) => {
                    if let Some(extra) = extra_out.as_deref_mut()
                        && actual > 0
                        && matches!(status.abs(), 0 | libc::ECONNRESET | libc::ENOENT)
                    {
                        extra.extend_from_slice(&self.slots[idx].buf()[..actual]);
                    }
                }
                Ok(None) => {
                    let mut pfd = libc::pollfd {
                        fd: self.fd,
                        events: libc::POLLOUT,
                        revents: 0,
                    };
                    // SAFETY: valid single-element pollfd slice.
                    let _ = unsafe { libc::poll(&mut pfd, 1, 10) };
                }
                Err(e)
                    if matches!(
                        e.raw_os_error(),
                        Some(libc::ENODEV | libc::EBADF | libc::ENOENT)
                    ) =>
                {
                    for slot in &mut self.slots {
                        slot.in_flight = false;
                    }
                    break;
                }
                Err(_) => std::thread::sleep(Duration::from_millis(5)),
            }
        }
        // If any slot was never reaped by a stuck host controller, leak both its
        // URB descriptor and DMA buffer rather than risking use-after-free.
        for slot in &mut self.slots {
            if slot.in_flight {
                if let Some(urb) = slot.urb.take() {
                    std::mem::forget(urb);
                }
                if let Some(buf) = slot.buf.take() {
                    std::mem::forget(buf);
                }
                slot.in_flight = false;
            }
        }
    }
}

impl Drop for UrbPair {
    fn drop(&mut self) {
        self.discard_all_collecting(None);
    }
}

fn map_urb_status(status: i32) -> anyhow::Error {
    let code = status.abs();
    if code == libc::EPIPE {
        return anyhow::anyhow!("USB Bulk 端点阻塞（EPIPE）");
    }
    if code == libc::ENODEV || code == libc::ESHUTDOWN {
        return anyhow::anyhow!("USB MTP 设备已断开连接");
    }
    if code == libc::ECONNRESET || code == libc::ENOENT {
        return anyhow::anyhow!("操作已取消");
    }
    anyhow::Error::from(std::io::Error::from_raw_os_error(code)).context("USB Bulk 传输失败")
}

/// RAII guard ensuring an in-flight kernel URB is always reaped or discarded
/// before its heap URB descriptor or owned DMA buffer is dropped.
struct ActiveUrb {
    fd: i32,
    urb: Option<Box<UsbDevFsUrb>>,
    buf: Option<Vec<u8>>,
    in_flight: bool,
}

impl ActiveUrb {
    fn submit(
        fd: i32,
        endpoint: u8,
        mut buf: Vec<u8>,
        buffer_length: usize,
    ) -> std::io::Result<Self> {
        debug_assert!(buffer_length <= buf.len());
        debug_assert!(!buf.is_empty());
        let mut urb = Box::new(UsbDevFsUrb {
            ty: USBDEVFS_URB_TYPE_BULK,
            endpoint,
            status: 0,
            flags: 0,
            buffer: buf.as_mut_ptr().cast(),
            buffer_length: buffer_length as i32,
            actual_length: 0,
            start_frame: 0,
            number_of_packets: 0,
            error_count: 0,
            signr: 0,
            usercontext: std::ptr::null_mut(),
        });
        let ptr: *mut UsbDevFsUrb = &mut *urb;
        // SAFETY: `fd` is an open usbfs descriptor; `urb` and `buf` are heap-allocated
        // and stay alive, unmoved, and unaliased until reaped or leaked on timeout.
        let rc = unsafe { libc::ioctl(fd, USBDEVFS_SUBMITURB, ptr) };
        if rc < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Self {
            fd,
            urb: Some(urb),
            buf: Some(buf),
            in_flight: true,
        })
    }

    fn buf(&self) -> &[u8] {
        debug_assert!(!self.in_flight);
        self.buf.as_deref().unwrap_or(&[])
    }

    fn try_reap(&mut self) -> std::io::Result<Option<(i32, usize)>> {
        if !self.in_flight {
            return Ok(None);
        }
        let target: *mut UsbDevFsUrb = self.urb.as_deref_mut().unwrap();
        let mut reaped: *mut UsbDevFsUrb = std::ptr::null_mut();
        // SAFETY: `reaped` receives the pointer to a completed URB submitted on `self.fd`.
        let rc = unsafe { libc::ioctl(self.fd, USBDEVFS_REAPURBNDELAY, &mut reaped) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EAGAIN) {
                return Ok(None);
            }
            return Err(err);
        }
        if reaped == target {
            self.in_flight = false;
            let urb = self.urb.as_ref().unwrap();
            return Ok(Some((urb.status, urb.actual_length.max(0) as usize)));
        }
        Ok(None)
    }

    fn discard_and_reap(&mut self) {
        if !self.in_flight {
            return;
        }
        let ptr: *mut UsbDevFsUrb = self.urb.as_deref_mut().unwrap();
        // SAFETY: cancelling our still-in-flight URB before dropping it.
        unsafe {
            let _ = libc::ioctl(self.fd, USBDEVFS_DISCARDURB, ptr);
        }
        let deadline = Instant::now() + Duration::from_millis(500);
        while self.in_flight && Instant::now() < deadline {
            match self.try_reap() {
                Ok(Some(_)) => break,
                Ok(None) => {
                    let mut pfd = libc::pollfd {
                        fd: self.fd,
                        events: libc::POLLOUT,
                        revents: 0,
                    };
                    // SAFETY: valid single-element pollfd slice.
                    let _ = unsafe { libc::poll(&mut pfd, 1, 10) };
                }
                Err(e)
                    if matches!(
                        e.raw_os_error(),
                        Some(libc::ENODEV | libc::EBADF | libc::ENOENT)
                    ) =>
                {
                    self.in_flight = false;
                    break;
                }
                Err(_) => std::thread::sleep(Duration::from_millis(5)),
            }
        }
        // If the kernel never reaped the URB, leak both the URB descriptor and
        // its owned DMA buffer rather than risking use-after-free or caller
        // memory corruption while the host controller may still reference them.
        if self.in_flight {
            if let Some(urb) = self.urb.take() {
                std::mem::forget(urb);
            }
            if let Some(buf) = self.buf.take() {
                std::mem::forget(buf);
            }
            self.in_flight = false;
        }
    }
}

impl Drop for ActiveUrb {
    fn drop(&mut self) {
        self.discard_and_reap();
    }
}

enum UrbBuf<'a> {
    Write(&'a [u8]),
    Read(&'a mut [u8]),
}

impl UrbBuf<'_> {
    fn len(&self) -> usize {
        match self {
            Self::Write(s) => s.len(),
            Self::Read(s) => s.len(),
        }
    }

    fn make_dma_buf(&self, chunk_len: usize) -> Vec<u8> {
        let mut dma = vec![0u8; chunk_len.max(1)];
        if let Self::Write(src) = self
            && chunk_len > 0
        {
            dma[..chunk_len].copy_from_slice(&src[..chunk_len]);
        }
        dma
    }

    fn finish_reaped(self, active: &ActiveUrb, chunk_len: usize, actual: usize) -> usize {
        let n = actual.min(chunk_len);
        if let Self::Read(dst) = self
            && n > 0
        {
            dst[..n].copy_from_slice(&active.buf()[..n]);
        }
        n
    }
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
            let mut caps: u32 = 0;
            // SAFETY: querying optional usbfs capabilities into a valid u32.
            let has_sg =
                unsafe { libc::ioctl(file.as_raw_fd(), USBDEVFS_GET_CAPABILITIES, &mut caps) } == 0
                    && (caps & USBDEVFS_CAP_BULK_SCATTER_GATHER) != 0;
            return Ok(Some(Self {
                file,
                interface_num: iface_cand.interface_num,
                ep_in: iface_cand.ep_in,
                ep_out: iface_cand.ep_out,
                max_packet: iface_cand.max_packet,
                vendor_id: c.vendor_id,
                product_id: c.product_id,
                max_urb_size: if has_sg {
                    MAX_URB_BUFFER_SG
                } else {
                    MAX_URB_BUFFER_FALLBACK
                },
                use_urb: true,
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

impl LinuxUsb {
    fn sync_bulk_io(&self, ep: u8, ptr: *mut c_void, len: usize, timeout_ms: u32) -> Result<usize> {
        let len = len.min(MAX_USBFS_BUFFER);
        let mut xfer = UsbDevFsBulkTransfer {
            ep: ep as u32,
            len: len as u32,
            timeout: timeout_ms,
            data: ptr,
        };
        // SAFETY: `xfer.data` is valid for `xfer.len` bytes for the duration of this ioctl.
        let rc = unsafe { libc::ioctl(self.file.as_raw_fd(), USBDEVFS_BULK, &mut xfer) };
        ensure!(
            rc >= 0,
            "USB Bulk 传输失败：{}",
            std::io::Error::last_os_error()
        );
        Ok(rc as usize)
    }

    fn sync_bulk_buf(&self, ep: u8, buf: UrbBuf<'_>, timeout_ms: u32) -> Result<usize> {
        let mut dummy = 0u8;
        let (ptr, len) = match buf {
            UrbBuf::Write(src) => (
                if src.is_empty() {
                    (&mut dummy as *mut u8).cast()
                } else {
                    src.as_ptr() as *mut c_void
                },
                src.len(),
            ),
            UrbBuf::Read(dst) => (
                if dst.is_empty() {
                    (&mut dummy as *mut u8).cast()
                } else {
                    dst.as_mut_ptr().cast()
                },
                dst.len(),
            ),
        };
        self.sync_bulk_io(ep, ptr, len, timeout_ms)
    }

    fn urb_io(
        &mut self,
        ep: u8,
        buf: UrbBuf<'_>,
        timeout_ms: u32,
        cancel: Option<&AtomicBool>,
    ) -> Result<usize> {
        if cancel.is_some_and(|c| c.load(Relaxed)) {
            bail!("操作已取消");
        }
        if !self.use_urb {
            return self.sync_bulk_buf(ep, buf, timeout_ms);
        }
        let fd = self.file.as_raw_fd();
        let total_len = buf.len();
        let mut chunk_len = total_len.min(self.max_urb_size);
        let mut active = match ActiveUrb::submit(fd, ep, buf.make_dma_buf(chunk_len), chunk_len) {
            Ok(active) => active,
            Err(e)
                if chunk_len > MAX_USBFS_BUFFER
                    && matches!(e.raw_os_error(), Some(libc::EINVAL | libc::ENOMEM)) =>
            {
                self.max_urb_size = MAX_USBFS_BUFFER;
                chunk_len = total_len.min(MAX_USBFS_BUFFER);
                match ActiveUrb::submit(fd, ep, buf.make_dma_buf(chunk_len), chunk_len) {
                    Ok(active) => active,
                    Err(_) => {
                        self.use_urb = false;
                        return self.sync_bulk_buf(ep, buf, timeout_ms);
                    }
                }
            }
            Err(e) if matches!(e.raw_os_error(), Some(libc::ENOSYS | libc::ENOTTY)) => {
                self.use_urb = false;
                return self.sync_bulk_buf(ep, buf, timeout_ms);
            }
            Err(e) => {
                return Err(e).context("USB Bulk 提交 URB 失败");
            }
        };

        let deadline = Instant::now() + Duration::from_millis(u64::from(timeout_ms));
        loop {
            if let Some((status, actual)) = active.try_reap().context("USB Bulk 回收 URB 失败")?
            {
                if status == 0 {
                    return Ok(buf.finish_reaped(&active, chunk_len, actual));
                }
                return Err(map_urb_status(status));
            }
            if cancel.is_some_and(|c| c.load(Relaxed)) {
                active.discard_and_reap();
                bail!("操作已取消");
            }
            let now = Instant::now();
            if now >= deadline {
                active.discard_and_reap();
                bail!("USB Bulk 传输超时（{timeout_ms} ms）");
            }
            let rem_ms = deadline.saturating_duration_since(now).as_millis() as i32;
            let wait_ms = rem_ms.clamp(1, URB_POLL_SLICE_MS);
            let mut pfd = libc::pollfd {
                fd,
                events: libc::POLLOUT,
                revents: 0,
            };
            // SAFETY: valid single-element pollfd slice.
            let prc = unsafe { libc::poll(&mut pfd, 1, wait_ms) };
            if prc < 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                active.discard_and_reap();
                return Err(err).context("USB Bulk 轮询失败");
            }
            if (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
                // Reap once in case the final status is already queued.
                if let Ok(Some((0, actual))) = active.try_reap() {
                    return Ok(buf.finish_reaped(&active, chunk_len, actual));
                }
                active.discard_and_reap();
                bail!("USB MTP 设备已断开连接");
            }
        }
    }
}

impl UsbBulk for LinuxUsb {
    fn bulk_write(&mut self, data: &[u8], timeout_ms: u32) -> Result<usize> {
        self.bulk_write_cancellable(data, timeout_ms, None)
    }

    fn bulk_read(&mut self, buf: &mut [u8], timeout_ms: u32) -> Result<usize> {
        self.bulk_read_cancellable(buf, timeout_ms, None)
    }

    fn bulk_write_cancellable(
        &mut self,
        data: &[u8],
        timeout_ms: u32,
        cancel: Option<&AtomicBool>,
    ) -> Result<usize> {
        self.urb_io(self.ep_out, UrbBuf::Write(data), timeout_ms, cancel)
    }

    fn bulk_read_cancellable(
        &mut self,
        buf: &mut [u8],
        timeout_ms: u32,
        cancel: Option<&AtomicBool>,
    ) -> Result<usize> {
        self.urb_io(self.ep_in, UrbBuf::Read(buf), timeout_ms, cancel)
    }

    /// Double-buffered 2-URB async Bulk IN streaming: overlaps USB DMA of the
    /// next 256 KiB chunk with `on_chunk` (local disk write) in strict FIFO order.
    fn bulk_read_stream(
        &mut self,
        want: u64,
        timeout_ms: u32,
        cancel: Option<&AtomicBool>,
        on_chunk: &mut dyn FnMut(&[u8]) -> Result<()>,
    ) -> Result<Vec<u8>> {
        let mps = self.max_packet.max(64);
        let cap = (self.max_urb_size / mps).max(1) * mps;
        if !self.use_urb || want <= cap as u64 {
            let buf_len = align_bulk_in_len(want, mps, cap);
            let mut chunk = vec![0u8; buf_len];
            let mut got = 0u64;
            let mut extra = Vec::new();
            while got < want {
                if cancel.is_some_and(|c| c.load(Relaxed)) {
                    bail!("操作已取消");
                }
                let n = self.bulk_read_cancellable(&mut chunk, timeout_ms, cancel)?;
                ensure!(n > 0, "MTP 文件下载中断");
                let rem = want - got;
                let take = rem.min(n as u64) as usize;
                on_chunk(&chunk[..take])?;
                got += take as u64;
                if n > take {
                    extra.extend_from_slice(&chunk[take..n]);
                }
            }
            return Ok(extra);
        }

        let fd = self.file.as_raw_fd();
        let ep_in = self.ep_in;
        let mut pair = UrbPair::new(fd, cap);
        let len0 = align_bulk_in_len(want, mps, cap);
        if let Err(e) = pair.slots[0].submit(fd, ep_in, len0) {
            if cap > MAX_USBFS_BUFFER
                && matches!(e.raw_os_error(), Some(libc::EINVAL | libc::ENOMEM))
            {
                self.max_urb_size = MAX_USBFS_BUFFER;
                return self.bulk_read_stream(want, timeout_ms, cancel, on_chunk);
            }
            if matches!(e.raw_os_error(), Some(libc::ENOSYS | libc::ENOTTY)) {
                self.use_urb = false;
                return self.bulk_read_stream(want, timeout_ms, cancel, on_chunk);
            }
            return Err(e).context("USB Bulk 提交 URB 失败");
        }
        let rem_after_0 = want.saturating_sub(len0 as u64);
        if rem_after_0 > 0 {
            let len1 = align_bulk_in_len(rem_after_0, mps, cap);
            // Best-effort second URB: if ENOMEM/EINVAL, degrade cleanly to 1-URB mode.
            let _ = pair.slots[1].submit(fd, ep_in, len1);
        }

        let mut delivered = 0u64;
        let mut extra = Vec::new();
        let mut head = 0usize;
        while delivered < want {
            if !pair.slots[head].in_flight && pair.slots[head].completed.is_none() {
                let other = 1 - head;
                if pair.slots[other].in_flight || pair.slots[other].completed.is_some() {
                    head = other;
                } else {
                    let next_len = align_bulk_in_len(want - delivered, mps, cap);
                    pair.slots[head]
                        .submit(fd, ep_in, next_len)
                        .context("USB Bulk 提交 URB 失败")?;
                }
            }
            let (status, actual) = pair.wait_reap_slot(head, timeout_ms, cancel)?;
            if status != 0 {
                return Err(map_urb_status(status));
            }
            ensure!(actual > 0, "MTP 文件下载中断");
            let rem = want - delivered;
            let take = rem.min(actual as u64) as usize;
            on_chunk(&pair.slots[head].buf()[..take])?;
            delivered += take as u64;
            if actual > take {
                extra.extend_from_slice(&pair.slots[head].buf()[take..actual]);
            }
            if delivered >= want {
                // Collect any bytes already received by the second URB (e.g. coalesced response).
                let other = 1 - head;
                if let Some((ostatus, oactual)) = pair.slots[other].completed.take()
                    && ostatus == 0
                    && oactual > 0
                {
                    extra.extend_from_slice(&pair.slots[other].buf()[..oactual]);
                }
                pair.discard_all_collecting(Some(&mut extra));
                break;
            }
            let other = 1 - head;
            let other_reserved = if pair.slots[other].in_flight {
                pair.slots[other].submitted_len as u64
            } else if let Some((_, oactual)) = pair.slots[other].completed {
                oactual as u64
            } else {
                0
            };
            let still_needed = (want - delivered).saturating_sub(other_reserved);
            if still_needed > 0 {
                let next_len = align_bulk_in_len(still_needed, mps, cap);
                if let Err(e) = pair.slots[head].submit(fd, ep_in, next_len)
                    && !pair.slots[other].in_flight
                    && pair.slots[other].completed.is_none()
                {
                    return Err(e).context("USB Bulk 提交 URB 失败");
                }
            }
            head = other;
        }
        Ok(extra)
    }

    /// Double-buffered 2-URB async Bulk OUT streaming: overlaps `fill_next`
    /// (local disk read + xxHash3_128) on slot B while slot A is DMA-ing over USB.
    fn bulk_write_stream(
        &mut self,
        buf_size: usize,
        timeout_ms: u32,
        cancel: Option<&AtomicBool>,
        fill_next: &mut dyn FnMut(&mut [u8]) -> Result<usize>,
    ) -> Result<()> {
        let cap = buf_size.clamp(12, self.max_urb_size);
        if !self.use_urb || cap <= MAX_USBFS_BUFFER {
            let mut buf = vec![0u8; cap];
            loop {
                let n = fill_next(&mut buf)?;
                if n == 0 {
                    return Ok(());
                }
                let mut off = 0;
                while off < n {
                    let wrote = self.bulk_write_cancellable(&buf[off..n], timeout_ms, cancel)?;
                    ensure!(wrote > 0, "USB Bulk 写入返回 0 字节");
                    off += wrote;
                }
            }
        }

        let fd = self.file.as_raw_fd();
        let ep_out = self.ep_out;
        let mut pair = UrbPair::new(fd, cap);
        let mut active_slot: Option<usize> = None;
        let mut fill_slot = 0usize;
        loop {
            let n = fill_next(pair.slots[fill_slot].buf_mut())?;
            if let Some(in_flight) = active_slot.take() {
                let submitted = pair.slots[in_flight].submitted_len;
                let (status, actual) = pair.wait_reap_slot(in_flight, timeout_ms, cancel)?;
                if status != 0 {
                    return Err(map_urb_status(status));
                }
                if actual < submitted {
                    let mut off = actual;
                    while off < submitted {
                        let wrote = self.urb_io(
                            ep_out,
                            UrbBuf::Write(&pair.slots[in_flight].buf()[off..submitted]),
                            timeout_ms,
                            cancel,
                        )?;
                        ensure!(wrote > 0, "USB Bulk 写入返回 0 字节");
                        off += wrote;
                    }
                }
            }
            if n == 0 {
                return Ok(());
            }
            if let Err(e) = pair.slots[fill_slot].submit(fd, ep_out, n) {
                let downgrade = cap > MAX_USBFS_BUFFER
                    && matches!(e.raw_os_error(), Some(libc::EINVAL | libc::ENOMEM));
                let no_urb = matches!(e.raw_os_error(), Some(libc::ENOSYS | libc::ENOTTY));
                if downgrade || no_urb {
                    if downgrade {
                        self.max_urb_size = MAX_USBFS_BUFFER;
                    } else {
                        self.use_urb = false;
                    }
                    // Flush already-filled chunk, then finish remaining chunks via fallback.
                    let mut off = 0;
                    while off < n {
                        let wrote = self.bulk_write_cancellable(
                            &pair.slots[fill_slot].buf()[off..n],
                            timeout_ms,
                            cancel,
                        )?;
                        ensure!(wrote > 0, "USB Bulk 写入返回 0 字节");
                        off += wrote;
                    }
                    return self.bulk_write_stream(buf_size, timeout_ms, cancel, fill_next);
                }
                return Err(e).context("USB Bulk 提交 URB 失败");
            }
            active_slot = Some(fill_slot);
            fill_slot = 1 - fill_slot;
        }
    }

    fn control_transfer(
        &mut self,
        request_type: u8,
        request: u8,
        value: u16,
        index: u16,
        data: &mut [u8],
        timeout_ms: u32,
    ) -> Result<usize> {
        let w_length = u16::try_from(data.len()).context("USB 控制传输数据过长")?;
        let mut dummy = 0u8;
        let ptr = if data.is_empty() {
            (&mut dummy as *mut u8).cast()
        } else {
            data.as_mut_ptr().cast()
        };
        let mut ctrl = UsbDevFsCtrlTransfer {
            b_request_type: request_type,
            b_request: request,
            w_value: value,
            w_index: index,
            w_length,
            timeout: timeout_ms,
            data: ptr,
        };
        // SAFETY: `ctrl.data` is valid for `ctrl.w_length` bytes during this synchronous ioctl.
        let rc = unsafe { libc::ioctl(self.file.as_raw_fd(), USBDEVFS_CONTROL, &mut ctrl) };
        ensure!(
            rc >= 0,
            "USB 控制传输失败：{}",
            std::io::Error::last_os_error()
        );
        Ok(rc as usize)
    }

    fn interface_number(&self) -> u16 {
        self.interface_num as u16
    }

    fn usb_ids(&self) -> Option<(u16, u16)> {
        Some((self.vendor_id, self.product_id))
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
            assert_eq!(std::mem::size_of::<UsbDevFsUrb>(), 56);
            assert_eq!(std::mem::offset_of!(UsbDevFsUrb, status), 4);
            assert_eq!(std::mem::offset_of!(UsbDevFsUrb, flags), 8);
            assert_eq!(std::mem::offset_of!(UsbDevFsUrb, buffer), 16);
            assert_eq!(std::mem::offset_of!(UsbDevFsUrb, buffer_length), 24);
            assert_eq!(std::mem::offset_of!(UsbDevFsUrb, actual_length), 28);
            assert_eq!(std::mem::offset_of!(UsbDevFsUrb, usercontext), 48);
            assert_eq!(USBDEVFS_SUBMITURB, 0x8038_550a);
            assert_eq!(USBDEVFS_REAPURBNDELAY, 0x4008_550d);
        }
        assert_eq!(USBDEVFS_DISCARDURB, 0x0000_550b);
        assert_eq!(USBDEVFS_GET_CAPABILITIES, 0x8004_551a);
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

    #[test]
    fn active_urb_owned_dma_buffer_handles_zlp_read_write_and_double_discard() {
        // ZLP write/read must allocate at least 1 byte for a non-dangling kernel buffer pointer.
        let zlp_w = UrbBuf::Write(&[]).make_dma_buf(0);
        assert_eq!(zlp_w.len(), 1);
        let mut empty = [];
        let zlp_r = UrbBuf::Read(&mut empty).make_dma_buf(0);
        assert_eq!(zlp_r.len(), 1);

        // Write copies only the chunk prefix into the owned DMA buffer.
        let payload = [1u8, 2, 3, 4, 5];
        let dma = UrbBuf::Write(&payload).make_dma_buf(3);
        assert_eq!(dma, vec![1, 2, 3]);

        // Read copies reaped bytes out only after completion and clamps oversized actual lengths.
        let mut dst = [0u8; 4];
        let completed = ActiveUrb {
            fd: -1,
            urb: None,
            buf: Some(vec![9, 8, 7, 6]),
            in_flight: false,
        };
        let n = UrbBuf::Read(&mut dst).finish_reaped(&completed, 3, 99);
        assert_eq!(n, 3);
        assert_eq!(dst, [9, 8, 7, 0]);

        // Discarding twice on an EBADF fd clears in_flight cleanly and Drop does not panic.
        let mut active = ActiveUrb {
            fd: -1,
            urb: Some(Box::new(UsbDevFsUrb {
                ty: USBDEVFS_URB_TYPE_BULK,
                endpoint: 0x81,
                status: 0,
                flags: 0,
                buffer: std::ptr::null_mut(),
                buffer_length: 0,
                actual_length: 0,
                start_frame: 0,
                number_of_packets: 0,
                error_count: 0,
                signr: 0,
                usercontext: std::ptr::null_mut(),
            })),
            buf: Some(vec![0u8; 8]),
            in_flight: true,
        };
        active.discard_and_reap();
        assert!(!active.in_flight);
        active.discard_and_reap();
    }
}
