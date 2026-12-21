//! Pure-Rust PTP / MTP 1.1 wire protocol engine (ISO 15740 + Microsoft MTP 1.1).
//!
//! Operates over any `UsbBulk` transport with zero C library dependencies.
//! Supports 64-bit object sizes (>4 GiB), USB bulk ZLP termination, streaming
//! upload/download with cooperative cancellation and single-pass XXH3 hashing.
use super::*;
use chrono::{Local, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Utc};
use std::collections::VecDeque;
use std::io::{Read, Write};

// Container types (ISO 15740 Table 2)
const CONTAINER_COMMAND: u16 = 0x0001;
const CONTAINER_DATA: u16 = 0x0002;
const CONTAINER_RESPONSE: u16 = 0x0003;

// Standard PTP / MTP Operation Codes
const OP_GET_DEVICE_INFO: u16 = 0x1001;
const OP_OPEN_SESSION: u16 = 0x1002;
const OP_CLOSE_SESSION: u16 = 0x1003;
const OP_GET_STORAGE_IDS: u16 = 0x1004;
const OP_GET_STORAGE_INFO: u16 = 0x1005;
const OP_GET_OBJECT_HANDLES: u16 = 0x1007;
const OP_GET_OBJECT_INFO: u16 = 0x1008;
const OP_GET_OBJECT: u16 = 0x1009;
const OP_DELETE_OBJECT: u16 = 0x100B;
const OP_SEND_OBJECT_INFO: u16 = 0x100C;
const OP_SEND_OBJECT: u16 = 0x100D;
const OP_GET_DEVICE_PROP_VALUE: u16 = 0x1015;
const OP_MOVE_OBJECT: u16 = 0x1019;
const OP_GET_OBJECT_PROP_VALUE: u16 = 0x9803;
const OP_SET_OBJECT_PROP_VALUE: u16 = 0x9804;
const OP_GET_OBJECT_PROP_LIST: u16 = 0x9805;
const OP_SEND_OBJECT_PROP_LIST: u16 = 0x9808;

// Standard PTP / MTP Response Codes
const RESP_OK: u16 = 0x2001;
const RESP_GENERAL_ERROR: u16 = 0x2002;
const RESP_SESSION_NOT_OPEN: u16 = 0x2003;
const RESP_OPERATION_NOT_SUPPORTED: u16 = 0x2005;
const RESP_STORE_FULL: u16 = 0x200C;
const RESP_OBJECT_WRITE_PROTECTED: u16 = 0x200D;
const RESP_STORE_READ_ONLY: u16 = 0x200E;
const RESP_ACCESS_DENIED: u16 = 0x200F;
const RESP_STORE_NOT_AVAILABLE: u16 = 0x2013;
const RESP_SESSION_ALREADY_OPEN: u16 = 0x201E;
const RESP_DEVICE_BUSY: u16 = 0x2019;
const RESP_INVALID_OBJECT_PROP_CODE: u16 = 0xA801;
const RESP_INVALID_OBJECT_PROP_FORMAT: u16 = 0xA802;
const RESP_INVALID_OBJECT_PROP_VALUE: u16 = 0xA803;
const RESP_OBJECT_PROP_NOT_SUPPORTED: u16 = 0xA80A;

// USB Still Image Capture Device (SICD / PIMA 15740) Class-Specific Control Requests
const SICD_REQ_CANCEL: u8 = 0x64;
const SICD_REQ_RESET: u8 = 0x66;
const SICD_REQ_GET_DEVICE_STATUS: u8 = 0x67;
const SICD_CANCEL_CODE: u16 = 0x4001;

// Standard Object Formats & Association Types
pub(super) const FORMAT_UNDEFINED: u16 = 0x3000;
pub(super) const FORMAT_ASSOCIATION: u16 = 0x3001;
const ASSOC_GENERIC_FOLDER: u16 = 0x0001;

// MTP Property Codes
const PROP_DEVICE_FRIENDLY_NAME: u16 = 0xD402;
const PROP_STORAGE_ID: u16 = 0xDC01;
const PROP_OBJECT_FORMAT: u16 = 0xDC02;
const PROP_OBJECT_SIZE: u16 = 0xDC04;
const PROP_OBJECT_FILE_NAME: u16 = 0xDC07;
const PROP_DATE_CREATED: u16 = 0xDC08;
const PROP_DATE_MODIFIED: u16 = 0xDC09;
const PROP_PARENT_OBJECT: u16 = 0xDC0B;
const PROP_DATE_ADDED: u16 = 0xDC4E;
const DATATYPE_STR: u16 = 0xFFFF;
// Largest size whose (size + HEADER_LEN) stays strictly below 0xFFFF_FFFF,
// avoiding collision with the PTP/MTP streaming-container sentinel.
const MAX_PTP32_SEND_SIZE: u64 = (u32::MAX as u64) - (HEADER_LEN as u64) - 1;

pub(super) const ROOT_HANDLE: u32 = 0xFFFF_FFFF;
const HEADER_LEN: usize = 12;
const DEFAULT_TIMEOUT_MS: u32 = 30_000;
const CHUNK_SIZE: usize = 256 * 1024;
const SMALL_RX_CHUNK: usize = 16 * 1024;

pub(super) fn align_bulk_in_len(want: u64, mps: usize, max_len: usize) -> usize {
    let mps = mps.max(64);
    let cap = (max_len / mps).max(1) * mps;
    let raw = want.min(cap as u64) as usize;
    raw.max(mps).div_ceil(mps) * mps
}

pub(super) trait UsbBulk: Send {
    fn bulk_write(&mut self, data: &[u8], timeout_ms: u32) -> Result<usize>;
    fn bulk_read(&mut self, buf: &mut [u8], timeout_ms: u32) -> Result<usize>;
    fn max_packet_size(&self) -> usize;
    fn clear_halt(&mut self);

    /// Cancellable bulk write (async URB on Linux, chunked timeout on macOS).
    fn bulk_write_cancellable(
        &mut self,
        data: &[u8],
        timeout_ms: u32,
        cancel: Option<&AtomicBool>,
    ) -> Result<usize> {
        if cancel.is_some_and(|c| c.load(Relaxed)) {
            bail!("操作已取消");
        }
        self.bulk_write(data, timeout_ms)
    }

    /// Cancellable bulk read (async URB on Linux, chunked timeout on macOS).
    fn bulk_read_cancellable(
        &mut self,
        buf: &mut [u8],
        timeout_ms: u32,
        cancel: Option<&AtomicBool>,
    ) -> Result<usize> {
        if cancel.is_some_and(|c| c.load(Relaxed)) {
            bail!("操作已取消");
        }
        self.bulk_read(buf, timeout_ms)
    }

    /// Stream-read exactly `want` bytes from Bulk IN, passing each received
    /// slice to `on_chunk`. Returns any trailing bytes read past `want`.
    /// Async transports override this with double-buffered 2-URB pipelining so
    /// the USB host controller DMAs the next chunk while `on_chunk` writes to disk.
    fn bulk_read_stream(
        &mut self,
        want: u64,
        timeout_ms: u32,
        cancel: Option<&AtomicBool>,
        on_chunk: &mut dyn FnMut(&[u8]) -> Result<()>,
    ) -> Result<Vec<u8>> {
        let buf_len = align_bulk_in_len(want, self.max_packet_size(), CHUNK_SIZE);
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
        Ok(extra)
    }

    /// Stream-write data supplied by `fill_next(&mut buf) -> Result<usize>` to
    /// Bulk OUT (`Ok(0)` signals EOF). Async transports override this with
    /// double-buffered 2-URB pipelining so `fill_next` (disk read + hashing)
    /// overlaps with USB Bulk OUT DMA.
    fn bulk_write_stream(
        &mut self,
        buf_size: usize,
        timeout_ms: u32,
        cancel: Option<&AtomicBool>,
        fill_next: &mut dyn FnMut(&mut [u8]) -> Result<usize>,
    ) -> Result<()> {
        let mut buf = vec![0u8; buf_size.clamp(HEADER_LEN, CHUNK_SIZE)];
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

    /// EP0 USB control transfer for PTP Class-Specific Cancel / Device Status / Reset.
    fn control_transfer(
        &mut self,
        _request_type: u8,
        _request: u8,
        _value: u16,
        _index: u16,
        _data: &mut [u8],
        _timeout_ms: u32,
    ) -> Result<usize> {
        bail!("当前 USB 传输不支持控制请求")
    }

    /// USB interface number (`wIndex` for class-specific interface control requests).
    fn interface_number(&self) -> u16 {
        0
    }

    /// USB vendor/product IDs when available (for device quirk heuristics).
    fn usb_ids(&self) -> Option<(u16, u16)> {
        None
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct DeviceInfoData {
    pub model: String,
    pub serial: String,
}

#[derive(Clone, Debug)]
pub(super) struct StorageInfoData {
    pub id: u32,
    pub max_capacity: u64,
    pub free_space: u64,
    pub description: String,
    pub volume_label: String,
}

#[derive(Clone, Debug)]
pub(super) struct ObjectInfoData {
    pub storage_id: u32,
    pub parent: u32,
    pub format: u16,
    pub size: u64,
    pub filename: String,
    pub modified: SystemTime,
}

impl ObjectInfoData {
    pub fn is_dir(&self) -> bool {
        self.format == FORMAT_ASSOCIATION
    }
}

#[derive(Clone, Debug, Default)]
struct DeviceCaps {
    prop_list_supported: bool,
    root_prop_list_broken: bool,
    send_prop_list_no_date: bool,
}

/// Devices known from libmtp/AFTL field reports to have buggy `GetObjectPropList`
/// implementations (incomplete listings, hangs, or corrupt depth=1 replies).
fn has_broken_prop_list_quirk(ids: Option<(u16, u16)>, manufacturer: &str, model: &str) -> bool {
    if let Some((vid, _pid)) = ids
        && matches!(
            vid,
            0x041e // Creative
            | 0x057e // Nintendo (Switch)
            | 0x091e // Garmin
            | 0x1006 // iRiver
            | 0x1949 // Amazon Kindle
        )
    {
        return true;
    }
    let mfg = manufacturer.to_ascii_lowercase();
    let mdl = model.to_ascii_lowercase();
    mfg.contains("nintendo") || mfg.contains("garmin") || mdl.contains("kindle")
}

pub(super) struct Session {
    usb: Box<dyn UsbBulk>,
    tx_id: u32,
    session_open: bool,
    timeout_ms: u32,
    rx_extra: VecDeque<u8>,
    caps: DeviceCaps,
}

impl Drop for Session {
    fn drop(&mut self) {
        if self.session_open {
            let _ = self.close_session();
        }
    }
}

fn looks_like_response(pkt: &[u8], expected_tx: u32) -> bool {
    if pkt.len() < HEADER_LEN {
        return false;
    }
    let len = u32::from_le_bytes(pkt[0..4].try_into().unwrap()) as usize;
    let ctype = u16::from_le_bytes(pkt[4..6].try_into().unwrap());
    let code = u16::from_le_bytes(pkt[6..8].try_into().unwrap());
    let tx_id = u32::from_le_bytes(pkt[8..12].try_into().unwrap());
    ctype == CONTAINER_RESPONSE
        && (0x2000..=0x2FFF).contains(&code)
        && (tx_id == expected_tx || expected_tx == 0)
        && (HEADER_LEN..=HEADER_LEN + 5 * 4).contains(&len)
        && (len - HEADER_LEN).is_multiple_of(4)
        && pkt.len() == len
}

impl Session {
    pub fn open(usb: Box<dyn UsbBulk>) -> Result<Self> {
        Self::open_with_timeout(usb, DEFAULT_TIMEOUT_MS)
    }

    pub fn open_with_timeout(usb: Box<dyn UsbBulk>, timeout_ms: u32) -> Result<Self> {
        let mut s = Self {
            usb,
            tx_id: 0,
            session_open: false,
            timeout_ms: timeout_ms.max(1_000),
            rx_extra: VecDeque::new(),
            caps: DeviceCaps::default(),
        };
        let resp = s.command_only_raw(OP_OPEN_SESSION, &[1], 0)?;
        if resp.code == RESP_SESSION_ALREADY_OPEN {
            let _ = s.command_only_raw(OP_CLOSE_SESSION, &[], 0);
            let retry = s.command_only_raw(OP_OPEN_SESSION, &[1], 0)?;
            ensure!(
                retry.code == RESP_OK,
                "打开 MTP 会话失败：{}",
                response_name(retry.code)
            );
        } else {
            ensure!(
                resp.code == RESP_OK,
                "打开 MTP 会话失败：{}",
                response_name(resp.code)
            );
        }
        s.session_open = true;
        s.tx_id = 1;
        Ok(s)
    }

    #[cfg(test)]
    pub fn from_usb_for_test(usb: Box<dyn UsbBulk>) -> Self {
        Self {
            usb,
            tx_id: 1,
            session_open: false,
            timeout_ms: DEFAULT_TIMEOUT_MS,
            rx_extra: VecDeque::new(),
            caps: DeviceCaps::default(),
        }
    }

    pub fn close_session(&mut self) -> Result<()> {
        if !self.session_open {
            return Ok(());
        }
        self.session_open = false;
        let tx = self.next_tx();
        let _ = self.command_only_raw(OP_CLOSE_SESSION, &[], tx);
        Ok(())
    }

    fn next_tx(&mut self) -> u32 {
        self.tx_id = self.tx_id.wrapping_add(1);
        if self.tx_id == 0 {
            self.tx_id = 1;
        }
        self.tx_id
    }

    fn write_all_usb(&mut self, data: &[u8]) -> Result<()> {
        self.write_all_usb_cancellable(data, None)
    }

    fn write_all_usb_cancellable(
        &mut self,
        mut data: &[u8],
        cancel: Option<&AtomicBool>,
    ) -> Result<()> {
        while !data.is_empty() {
            let n = self
                .usb
                .bulk_write_cancellable(data, self.timeout_ms, cancel)?;
            ensure!(n > 0, "USB Bulk 写入返回 0 字节");
            data = &data[n..];
        }
        Ok(())
    }

    fn maybe_send_zlp(&mut self, total_bytes: u64) -> Result<()> {
        self.maybe_send_zlp_cancellable(total_bytes, None)
    }

    fn maybe_send_zlp_cancellable(
        &mut self,
        total_bytes: u64,
        cancel: Option<&AtomicBool>,
    ) -> Result<()> {
        let mps = self.usb.max_packet_size().max(64) as u64;
        if total_bytes > 0 && total_bytes.is_multiple_of(mps) {
            self.usb
                .bulk_write_cancellable(&[], self.timeout_ms, cancel)?;
        }
        Ok(())
    }

    /// Best-effort PTP Class-Specific Cancel Transaction (0x21/0x64) +
    /// GetDeviceStatus (0xA1/0x67) polling + Device Reset (0x21/0x66) fallback.
    /// Keeps the device responder recoverable without requiring a USB replug,
    /// and marks the session closed so `Drop` never stalls sending `OP_CLOSE_SESSION`.
    fn abort_transaction(&mut self, tx_id: u32) {
        self.session_open = false;
        self.rx_extra.clear();
        let iface = self.usb.interface_number();
        let mut cancel_payload = [0u8; 6];
        cancel_payload[0..2].copy_from_slice(&SICD_CANCEL_CODE.to_le_bytes());
        cancel_payload[2..6].copy_from_slice(&tx_id.to_le_bytes());
        let cancel_ok = self
            .usb
            .control_transfer(0x21, SICD_REQ_CANCEL, 0, iface, &mut cancel_payload, 1500)
            .is_ok();
        let mut settled = false;
        if cancel_ok {
            let mut status = [0u8; 64];
            for _ in 0..15 {
                match self.usb.control_transfer(
                    0xA1,
                    SICD_REQ_GET_DEVICE_STATUS,
                    0,
                    iface,
                    &mut status,
                    500,
                ) {
                    Ok(n) if n >= 4 => {
                        let code = u16::from_le_bytes([status[2], status[3]]);
                        if code == RESP_OK {
                            settled = true;
                            break;
                        }
                        if code == RESP_DEVICE_BUSY {
                            std::thread::sleep(Duration::from_millis(50));
                            continue;
                        }
                        break;
                    }
                    _ => break,
                }
            }
            if !settled {
                let mut empty = [];
                let _ = self
                    .usb
                    .control_transfer(0x21, SICD_REQ_RESET, 0, iface, &mut empty, 1500);
            }
        }
        self.usb.clear_halt();
    }

    fn send_command(&mut self, opcode: u16, params: &[u32], tx_id: u32) -> Result<()> {
        let len = (HEADER_LEN + params.len() * 4) as u32;
        let mut buf = Vec::with_capacity(len as usize);
        buf.extend_from_slice(&len.to_le_bytes());
        buf.extend_from_slice(&CONTAINER_COMMAND.to_le_bytes());
        buf.extend_from_slice(&opcode.to_le_bytes());
        buf.extend_from_slice(&tx_id.to_le_bytes());
        for &p in params {
            buf.extend_from_slice(&p.to_le_bytes());
        }
        self.write_all_usb(&buf)?;
        self.maybe_send_zlp(buf.len() as u64)?;
        Ok(())
    }

    fn send_data_bytes(&mut self, opcode: u16, tx_id: u32, payload: &[u8]) -> Result<()> {
        let total = HEADER_LEN + payload.len();
        let header_len = u32::try_from(total).unwrap_or(u32::MAX);
        let mut first = Vec::with_capacity(total.min(CHUNK_SIZE));
        first.extend_from_slice(&header_len.to_le_bytes());
        first.extend_from_slice(&CONTAINER_DATA.to_le_bytes());
        first.extend_from_slice(&opcode.to_le_bytes());
        first.extend_from_slice(&tx_id.to_le_bytes());
        let first_body = payload.len().min(CHUNK_SIZE - HEADER_LEN);
        first.extend_from_slice(&payload[..first_body]);
        self.write_all_usb(&first)?;
        let mut rest = &payload[first_body..];
        while !rest.is_empty() {
            let take = rest.len().min(CHUNK_SIZE);
            self.write_all_usb(&rest[..take])?;
            rest = &rest[take..];
        }
        self.maybe_send_zlp(total as u64)?;
        Ok(())
    }

    fn stash_rx_front(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        if self.rx_extra.is_empty() {
            self.rx_extra.extend(bytes);
        } else {
            self.rx_extra.reserve(bytes.len());
            for &b in bytes.iter().rev() {
                self.rx_extra.push_front(b);
            }
        }
    }

    fn read_usb_or_extra_cancellable(
        &mut self,
        dst: &mut [u8],
        cancel: Option<&AtomicBool>,
    ) -> Result<usize> {
        if !self.rx_extra.is_empty() {
            let take = dst.len().min(self.rx_extra.len());
            for slot in &mut dst[..take] {
                *slot = self.rx_extra.pop_front().unwrap();
            }
            return Ok(take);
        }
        self.usb.bulk_read_cancellable(dst, self.timeout_ms, cancel)
    }

    fn read_container_packet(&mut self) -> Result<(u32, u16, u16, u32, Vec<u8>)> {
        self.read_container_packet_cancellable(None)
    }

    fn read_container_packet_cancellable(
        &mut self,
        cancel: Option<&AtomicBool>,
    ) -> Result<(u32, u16, u16, u32, Vec<u8>)> {
        let mut buf = vec![0u8; SMALL_RX_CHUNK];
        let mut got = 0usize;
        let mut skipped_zlp = false;
        while got < HEADER_LEN {
            let n = self.read_usb_or_extra_cancellable(&mut buf[got..], cancel)?;
            if n == 0 && got == 0 && !skipped_zlp {
                // Consume a trailing ZLP left by a previous exact-MPS Data container.
                skipped_zlp = true;
                continue;
            }
            ensure!(n > 0, "MTP 设备提前关闭了 Bulk 读取通道");
            got += n;
        }
        let total_len = u32::from_le_bytes(buf[0..4].try_into().unwrap());
        let ctype = u16::from_le_bytes(buf[4..6].try_into().unwrap());
        let code = u16::from_le_bytes(buf[6..8].try_into().unwrap());
        let tx_id = u32::from_le_bytes(buf[8..12].try_into().unwrap());
        buf.truncate(got);
        let payload = buf.split_off(HEADER_LEN);
        Ok((total_len, ctype, code, tx_id, payload))
    }

    fn finish_container(
        &mut self,
        total_len: u32,
        payload: Vec<u8>,
        max_bytes: usize,
        expected_tx: u32,
    ) -> Result<Vec<u8>> {
        self.finish_container_cancellable(total_len, payload, max_bytes, expected_tx, None)
    }

    fn finish_container_cancellable(
        &mut self,
        total_len: u32,
        mut payload: Vec<u8>,
        max_bytes: usize,
        expected_tx: u32,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<u8>> {
        if total_len == u32::MAX {
            // Streaming container: ends only on a USB short packet (n == 0 or
            // not a multiple of max packet size) once payload data has started.
            // Split-header responders send the 12-byte header as its own transfer
            // before any payload, so `payload.is_empty()` must still read ahead.
            let mps = self.usb.max_packet_size().max(64);
            let first_len = HEADER_LEN + payload.len();
            if !payload.is_empty() && looks_like_response(&payload, expected_tx) {
                self.stash_rx_front(&payload);
                payload.clear();
                return Ok(payload);
            }
            if payload.is_empty() || first_len.is_multiple_of(mps) {
                let mut chunk = vec![0u8; CHUNK_SIZE.min(max_bytes.max(SMALL_RX_CHUNK))];
                loop {
                    if cancel.is_some_and(|c| c.load(Relaxed)) {
                        self.abort_transaction(expected_tx);
                        bail!("操作已取消");
                    }
                    let n = match self.read_usb_or_extra_cancellable(&mut chunk, cancel) {
                        Ok(n) => n,
                        Err(err) => {
                            if cancel.is_some_and(|c| c.load(Relaxed)) {
                                self.abort_transaction(expected_tx);
                            }
                            return Err(err);
                        }
                    };
                    if n == 0 {
                        break;
                    }
                    if payload.is_empty() && looks_like_response(&chunk[..n], expected_tx) {
                        self.stash_rx_front(&chunk[..n]);
                        break;
                    }
                    ensure!(
                        payload.len() + n <= max_bytes,
                        "MTP 响应数据包超过上限（{max_bytes} 字节）"
                    );
                    payload.extend_from_slice(&chunk[..n]);
                    if !n.is_multiple_of(mps) {
                        break;
                    }
                }
            }
            return Ok(payload);
        }
        let want = (total_len as usize)
            .checked_sub(HEADER_LEN)
            .context("MTP 响应数据包头长度无效")?;
        ensure!(
            want <= max_bytes,
            "MTP 响应数据包超过上限（{max_bytes} 字节）"
        );
        if payload.len() >= want {
            if payload.len() > want {
                self.stash_rx_front(&payload[want..]);
            }
            payload.truncate(want);
            return Ok(payload);
        }
        payload.reserve((want - payload.len()).min(256 * 1024));
        let buf_len = align_bulk_in_len(
            (want - payload.len()) as u64,
            self.usb.max_packet_size(),
            CHUNK_SIZE,
        );
        let mut chunk = vec![0u8; buf_len];
        while payload.len() < want {
            if cancel.is_some_and(|c| c.load(Relaxed)) {
                self.abort_transaction(expected_tx);
                bail!("操作已取消");
            }
            let rem = want - payload.len();
            let n = if !self.rx_extra.is_empty() {
                let ask = rem.min(chunk.len());
                self.read_usb_or_extra_cancellable(&mut chunk[..ask], cancel)?
            } else {
                match self
                    .usb
                    .bulk_read_cancellable(&mut chunk, self.timeout_ms, cancel)
                {
                    Ok(n) => n,
                    Err(err) => {
                        if cancel.is_some_and(|c| c.load(Relaxed)) {
                            self.abort_transaction(expected_tx);
                        }
                        return Err(err);
                    }
                }
            };
            ensure!(n > 0, "MTP 数据包传输中断");
            let take = n.min(rem);
            payload.extend_from_slice(&chunk[..take]);
            if n > take {
                self.stash_rx_front(&chunk[take..n]);
            }
        }
        Ok(payload)
    }

    fn read_response(&mut self, expected_tx: u32) -> Result<Response> {
        let (total_len, ctype, code, tx_id, first) = self.read_container_packet()?;
        if ctype == CONTAINER_RESPONSE {
            let payload = self.finish_container(total_len, first, 4096, tx_id)?;
            ensure!(
                tx_id == expected_tx || expected_tx == 0,
                "MTP 事务编号不匹配（期望 {expected_tx}，收到 {tx_id}）"
            );
            let params = payload
                .as_chunks::<4>()
                .0
                .iter()
                .map(|c| u32::from_le_bytes(*c))
                .collect();
            return Ok(Response { code, params });
        }
        bail!("期望 MTP Response 容器，收到类型 0x{ctype:04x}");
    }

    fn command_only_raw(&mut self, opcode: u16, params: &[u32], tx_id: u32) -> Result<Response> {
        self.send_command(opcode, params, tx_id)?;
        self.read_response(tx_id)
    }

    fn command_only(&mut self, opcode: u16, params: &[u32]) -> Result<Response> {
        for attempt in 0..3 {
            let tx = self.next_tx();
            let resp = self.command_only_raw(opcode, params, tx)?;
            if resp.code == RESP_DEVICE_BUSY && attempt < 2 {
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
            ensure!(
                resp.code == RESP_OK,
                "MTP 操作 0x{opcode:04x} 失败：{}",
                response_name(resp.code)
            );
            return Ok(resp);
        }
        unreachable!()
    }

    fn command_get_data(&mut self, opcode: u16, params: &[u32]) -> Result<Vec<u8>> {
        self.command_get_data_cancellable(opcode, params, None)
    }

    fn command_get_data_cancellable(
        &mut self,
        opcode: u16,
        params: &[u32],
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<u8>> {
        for attempt in 0..3 {
            if cancel.is_some_and(|c| c.load(Relaxed)) {
                bail!("操作已取消");
            }
            let tx = self.next_tx();
            self.send_command(opcode, params, tx)?;
            let (total_len, ctype, code, rx_tx, first) =
                match self.read_container_packet_cancellable(cancel) {
                    Ok(pkt) => pkt,
                    Err(err) => {
                        if cancel.is_some_and(|c| c.load(Relaxed)) {
                            self.abort_transaction(tx);
                        }
                        return Err(err);
                    }
                };
            if ctype == CONTAINER_RESPONSE {
                let _ = self.finish_container_cancellable(total_len, first, 4096, rx_tx, cancel)?;
                if code == RESP_DEVICE_BUSY && attempt < 2 {
                    std::thread::sleep(Duration::from_millis(100));
                    continue;
                }
                bail!("MTP 操作 0x{opcode:04x} 失败：{}", response_name(code));
            }
            ensure!(
                ctype == CONTAINER_DATA,
                "期望 MTP Data 容器，收到类型 0x{ctype:04x}"
            );
            ensure!(
                rx_tx == tx && code == opcode,
                "MTP 数据事务编号或操作码不匹配"
            );
            let data =
                self.finish_container_cancellable(total_len, first, 64 * 1024 * 1024, tx, cancel)?;
            let resp = self.read_response(tx)?;
            if resp.code == RESP_DEVICE_BUSY && attempt < 2 {
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
            ensure!(
                resp.code == RESP_OK,
                "MTP 操作 0x{opcode:04x} 失败：{}",
                response_name(resp.code)
            );
            return Ok(data);
        }
        unreachable!()
    }

    fn command_send_data_raw(
        &mut self,
        opcode: u16,
        params: &[u32],
        payload: &[u8],
    ) -> Result<Response> {
        let tx = self.next_tx();
        self.send_command(opcode, params, tx)?;
        self.send_data_bytes(opcode, tx, payload)?;
        self.read_response(tx)
    }

    fn command_send_data(
        &mut self,
        opcode: u16,
        params: &[u32],
        payload: &[u8],
    ) -> Result<Response> {
        let resp = self.command_send_data_raw(opcode, params, payload)?;
        ensure!(
            resp.code == RESP_OK,
            "MTP 操作 0x{opcode:04x} 失败：{}",
            response_name(resp.code)
        );
        Ok(resp)
    }

    pub fn get_device_info(&mut self) -> Result<DeviceInfoData> {
        let data = self.command_get_data(OP_GET_DEVICE_INFO, &[])?;
        let mut r = Reader::new(&data);
        let _std_ver = r.u16()?;
        let _vendor_ext_id = r.u32()?;
        let _vendor_ext_ver = r.u16()?;
        let _vendor_ext_desc = r.ptp_string()?;
        let _functional_mode = r.u16()?;
        let operations = r.u16_array()?;
        let _events = r.u16_array()?;
        let _device_props = r.u16_array()?;
        let _capture_formats = r.u16_array()?;
        let _image_formats = r.u16_array()?;
        let manufacturer = r.ptp_string()?;
        let model = r.ptp_string()?;
        let _version = r.ptp_string()?;
        let serial = r.ptp_string().unwrap_or_default();
        self.caps.prop_list_supported = operations.contains(&OP_GET_OBJECT_PROP_LIST)
            && !has_broken_prop_list_quirk(self.usb.usb_ids(), &manufacturer, &model);
        Ok(DeviceInfoData { model, serial })
    }

    pub fn get_friendly_name(&mut self) -> Option<String> {
        let data = self
            .command_get_data(
                OP_GET_DEVICE_PROP_VALUE,
                &[PROP_DEVICE_FRIENDLY_NAME as u32],
            )
            .ok()?;
        let mut r = Reader::new(&data);
        r.ptp_string().ok().filter(|s| !s.trim().is_empty())
    }

    pub fn get_storage_ids(&mut self) -> Result<Vec<u32>> {
        let data = self.command_get_data(OP_GET_STORAGE_IDS, &[])?;
        Reader::new(&data).u32_array()
    }

    pub fn get_storage_info(&mut self, storage_id: u32) -> Result<StorageInfoData> {
        let data = self.command_get_data(OP_GET_STORAGE_INFO, &[storage_id])?;
        let mut r = Reader::new(&data);
        let _storage_type = r.u16()?;
        let _fs_type = r.u16()?;
        let _access = r.u16()?;
        let max_capacity = r.u64()?;
        let free_space = r.u64()?;
        let _free_objects = r.u32()?;
        let description = r.ptp_string()?;
        let volume_label = r.ptp_string().unwrap_or_default();
        Ok(StorageInfoData {
            id: storage_id,
            max_capacity,
            free_space,
            description,
            volume_label,
        })
    }

    pub fn get_object_handles(&mut self, storage_id: u32, parent: u32) -> Result<Vec<u32>> {
        let data = self.command_get_data(OP_GET_OBJECT_HANDLES, &[storage_id, 0, parent])?;
        let handles = Reader::new(&data).u32_array()?;
        ensure!(
            handles.iter().all(|&id| !matches!(id, 0 | ROOT_HANDLE)),
            "MTP 目录返回保留句柄"
        );
        Ok(handles)
    }

    pub fn get_object_info(&mut self, handle: u32) -> Result<ObjectInfoData> {
        let data = self.command_get_data(OP_GET_OBJECT_INFO, &[handle])?;
        let mut r = Reader::new(&data);
        let storage_id = r.u32()?;
        let format = r.u16()?;
        let _protection = r.u16()?;
        let compressed_size = r.u32()?;
        let _thumb_format = r.u16()?;
        let _thumb_compressed = r.u32()?;
        let _thumb_w = r.u32()?;
        let _thumb_h = r.u32()?;
        let _img_w = r.u32()?;
        let _img_h = r.u32()?;
        let _img_depth = r.u32()?;
        let parent = r.u32()?;
        let _assoc_type = r.u16()?;
        let _assoc_desc = r.u32()?;
        let _seq = r.u32()?;
        let filename = r.ptp_string()?;
        let created_str = r.ptp_string().unwrap_or_default();
        let modified_str = r.ptp_string().unwrap_or_default();
        let modified = parse_ptp_datetime(&modified_str)
            .or_else(|| parse_ptp_datetime(&created_str))
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let size = if format == FORMAT_ASSOCIATION {
            0
        } else if compressed_size == u32::MAX {
            self.get_object_size_64(handle)
                .context("无法确认 MTP 大文件的实际大小")?
        } else {
            compressed_size as u64
        };
        Ok(ObjectInfoData {
            storage_id,
            parent,
            format,
            size,
            filename,
            modified,
        })
    }

    fn get_object_size_64(&mut self, handle: u32) -> Result<u64> {
        let data =
            self.command_get_data(OP_GET_OBJECT_PROP_VALUE, &[handle, PROP_OBJECT_SIZE as u32])?;
        Reader::new(&data).u64()
    }

    /// List all immediate child objects of `parent_id` inside `storage_id`.
    ///
    /// Uses `GetObjectHandles` as the authoritative child list, then batches
    /// metadata retrieval with a single `OP_GET_OBJECT_PROP_LIST (0x9805)`
    /// (`depth = 1`) whenever supported — avoiding N per-file USB round-trips
    /// while cross-checking completeness against `GetObjectHandles` so buggy
    /// firmware can never silently drop files during a sync.
    pub fn list_directory_objects(
        &mut self,
        storage_id: u32,
        parent_id: u32,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<(u32, ObjectInfoData)>> {
        ensure!(!cancel.is_some_and(|c| c.load(Relaxed)), "操作已取消");
        let handles = self.get_object_handles(storage_id, parent_id)?;
        if handles.is_empty() {
            return Ok(Vec::new());
        }
        let is_root = parent_id == ROOT_HANDLE;
        let try_batch = handles.len() > 2
            && self.caps.prop_list_supported
            && (!is_root || !self.caps.root_prop_list_broken);
        let mut batched = if try_batch {
            let query_handle = if is_root { 0u32 } else { parent_id };
            let handle_set: std::collections::HashSet<u32> = handles.iter().copied().collect();
            match self
                .command_get_data_cancellable(
                    OP_GET_OBJECT_PROP_LIST,
                    &[query_handle, 0, 0xFFFF_FFFF, 0, 1],
                    cancel,
                )
                .and_then(|bytes| parse_object_prop_list(&bytes, &handle_set))
            {
                Ok(map) if !map.is_empty() => map,
                Ok(_) => {
                    if is_root {
                        self.caps.root_prop_list_broken = true;
                    } else {
                        self.caps.prop_list_supported = false;
                    }
                    std::collections::HashMap::new()
                }
                Err(_) if cancel.is_some_and(|c| c.load(Relaxed)) => {
                    bail!("操作已取消");
                }
                Err(_) => {
                    if is_root {
                        self.caps.root_prop_list_broken = true;
                    } else {
                        self.caps.prop_list_supported = false;
                    }
                    std::collections::HashMap::new()
                }
            }
        } else {
            std::collections::HashMap::new()
        };

        let mut out = Vec::with_capacity(handles.len());
        for handle in handles {
            ensure!(!cancel.is_some_and(|c| c.load(Relaxed)), "操作已取消");
            let info = match batched
                .remove(&handle)
                .and_then(|partial| partial.into_object_info(storage_id, parent_id))
            {
                Some(info) => info,
                None => self.get_object_info(handle)?,
            };
            out.push((handle, info));
        }
        Ok(out)
    }

    pub fn get_object_to_writer(
        &mut self,
        handle: u32,
        expected_size: Option<u64>,
        dst: &mut dyn Write,
        cancel: &AtomicBool,
    ) -> Result<u64> {
        ensure!(!cancel.load(Relaxed), "操作已取消");
        let tx = self.next_tx();
        self.send_command(OP_GET_OBJECT, &[handle], tx)?;
        let (total_len, ctype, code, rx_tx, first) =
            match self.read_container_packet_cancellable(Some(cancel)) {
                Ok(pkt) => pkt,
                Err(err) => {
                    if cancel.load(Relaxed) {
                        self.abort_transaction(tx);
                    }
                    return Err(err);
                }
            };
        if ctype == CONTAINER_RESPONSE {
            let _ =
                self.finish_container_cancellable(total_len, first, 4096, rx_tx, Some(cancel))?;
            // Some Android / camera responders omit the DATA container entirely
            // for 0-byte objects and send RESP_OK immediately.
            if code == RESP_OK && rx_tx == tx && expected_size.is_none_or(|s| s == 0) {
                return Ok(0);
            }
            bail!("读取 MTP 文件失败：{}", response_name(code));
        }
        ensure!(
            ctype == CONTAINER_DATA && rx_tx == tx && code == OP_GET_OBJECT,
            "MTP 文件数据头无效"
        );
        let mut written = 0u64;
        let known_want = if total_len == u32::MAX {
            expected_size
        } else {
            let size = u64::from(total_len)
                .checked_sub(HEADER_LEN as u64)
                .context("MTP 文件数据头长度无效")?;
            if expected_size.is_some_and(|expected| expected != size) {
                self.abort_transaction(tx);
                bail!("MTP 文件大小已改变");
            }
            Some(size)
        };
        if let Some(want) = known_want {
            let initial = (first.len() as u64).min(want) as usize;
            if initial > 0 {
                if let Err(err) = dst.write_all(&first[..initial]) {
                    self.abort_transaction(tx);
                    return Err(err.into());
                }
                written += initial as u64;
            }
            if first.len() > initial {
                self.stash_rx_front(&first[initial..]);
            }
            if written < want && !self.rx_extra.is_empty() {
                let take = (want - written).min(self.rx_extra.len() as u64) as usize;
                let mut drained = vec![0u8; take];
                for slot in &mut drained {
                    *slot = self.rx_extra.pop_front().unwrap();
                }
                if let Err(err) = dst.write_all(&drained) {
                    self.abort_transaction(tx);
                    return Err(err.into());
                }
                written += take as u64;
            }
            if written < want {
                let rem = want - written;
                let extra = match self.usb.bulk_read_stream(
                    rem,
                    self.timeout_ms,
                    Some(cancel),
                    &mut |slice| {
                        dst.write_all(slice)?;
                        written += slice.len() as u64;
                        Ok(())
                    },
                ) {
                    Ok(extra) => extra,
                    Err(err) => {
                        self.abort_transaction(tx);
                        return Err(err);
                    }
                };
                if !extra.is_empty() {
                    self.stash_rx_front(&extra);
                }
            }
        } else {
            let mps = self.usb.max_packet_size().max(64);
            let first_len = HEADER_LEN + first.len();
            if !first.is_empty() && looks_like_response(&first, tx) {
                self.stash_rx_front(&first);
            } else {
                if !first.is_empty() {
                    if let Err(err) = dst.write_all(&first) {
                        self.abort_transaction(tx);
                        return Err(err.into());
                    }
                    written += first.len() as u64;
                }
                if first.is_empty() || first_len.is_multiple_of(mps) {
                    let mut chunk = vec![0u8; CHUNK_SIZE];
                    loop {
                        if cancel.load(Relaxed) {
                            self.abort_transaction(tx);
                            bail!("操作已取消");
                        }
                        let n = match self.read_usb_or_extra_cancellable(&mut chunk, Some(cancel)) {
                            Ok(n) => n,
                            Err(err) => {
                                self.abort_transaction(tx);
                                return Err(err);
                            }
                        };
                        if n == 0 {
                            break;
                        }
                        if written == 0 && looks_like_response(&chunk[..n], tx) {
                            self.stash_rx_front(&chunk[..n]);
                            break;
                        }
                        if let Err(err) = dst.write_all(&chunk[..n]) {
                            self.abort_transaction(tx);
                            return Err(err.into());
                        }
                        written += n as u64;
                        if !n.is_multiple_of(mps) {
                            break;
                        }
                    }
                }
            }
        }
        let resp = self.read_response(tx)?;
        ensure!(
            resp.code == RESP_OK,
            "读取 MTP 文件失败：{}",
            response_name(resp.code)
        );
        Ok(written)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn send_object(
        &mut self,
        storage_id: u32,
        parent: u32,
        name: &str,
        size: u64,
        modified: SystemTime,
        src: &mut dyn Read,
        cancel: &AtomicBool,
        counter: &AtomicU64,
    ) -> Result<(u32, u64, Digest)> {
        ensure!(!cancel.load(Relaxed), "操作已取消");
        let new_handle = if size > MAX_PTP32_SEND_SIZE {
            // Per MTP 1.1 SendObjectPropList (0x9808): Param 4 is high 32 bits, Param 5 is low 32 bits.
            let size_hi = (size >> 32) as u32;
            let size_lo = (size & 0xFFFF_FFFF) as u32;
            let params = [
                storage_id,
                parent,
                FORMAT_UNDEFINED as u32,
                size_hi,
                size_lo,
            ];
            let prop_list =
                encode_send_object_prop_list(name, modified, !self.caps.send_prop_list_no_date)?;
            let mut resp = self
                .command_send_data_raw(OP_SEND_OBJECT_PROP_LIST, &params, &prop_list)
                .context("MTP 设备不支持 4 GiB 以上大文件上传（SendObjectPropList 失败）")?;
            if !self.caps.send_prop_list_no_date
                && matches!(
                    resp.code,
                    RESP_INVALID_OBJECT_PROP_CODE
                        | RESP_INVALID_OBJECT_PROP_FORMAT
                        | RESP_INVALID_OBJECT_PROP_VALUE
                        | RESP_OBJECT_PROP_NOT_SUPPORTED
                )
            {
                // Some responders reject DateModified inside SendObjectPropList;
                // retry once with ObjectFileName only.
                self.caps.send_prop_list_no_date = true;
                let fallback_list = encode_send_object_prop_list(name, modified, false)?;
                resp = self
                    .command_send_data_raw(OP_SEND_OBJECT_PROP_LIST, &params, &fallback_list)
                    .context("MTP 设备不支持 4 GiB 以上大文件上传（SendObjectPropList 失败）")?;
            }
            ensure!(
                resp.code == RESP_OK,
                "MTP 设备不支持 4 GiB 以上大文件上传（SendObjectPropList 失败：{}）",
                response_name(resp.code)
            );
            resp.params.get(2).copied().unwrap_or(0)
        } else {
            let info = encode_object_info(
                storage_id,
                FORMAT_UNDEFINED,
                size,
                parent,
                0,
                name,
                modified,
            )?;
            let resp = self.command_send_data(OP_SEND_OBJECT_INFO, &[storage_id, parent], &info)?;
            resp.params.get(2).copied().unwrap_or(0)
        };

        ensure!(
            !matches!(new_handle, 0 | ROOT_HANDLE),
            "MTP 设备未返回有效的新文件句柄"
        );
        let tx = self.next_tx();
        self.send_command(OP_SEND_OBJECT, &[], tx)?;
        let header_len = if size > MAX_PTP32_SEND_SIZE {
            u32::MAX
        } else {
            (size + HEADER_LEN as u64) as u32
        };
        let mut header = [0u8; HEADER_LEN];
        header[0..4].copy_from_slice(&header_len.to_le_bytes());
        header[4..6].copy_from_slice(&CONTAINER_DATA.to_le_bytes());
        header[6..8].copy_from_slice(&OP_SEND_OBJECT.to_le_bytes());
        header[8..12].copy_from_slice(&tx.to_le_bytes());

        let buf_len = (size.saturating_add(HEADER_LEN as u64))
            .clamp(HEADER_LEN as u64, CHUNK_SIZE as u64) as usize;
        let mut sent = 0u64;
        let mut first_chunk = true;
        let mut hasher = twox_hash::XxHash3_128::default();

        if let Err(err) =
            self.usb
                .bulk_write_stream(buf_len, self.timeout_ms, Some(cancel), &mut |buf| {
                    let mut filled = 0usize;
                    if first_chunk {
                        first_chunk = false;
                        buf[..HEADER_LEN].copy_from_slice(&header);
                        filled = HEADER_LEN;
                        if size == 0 {
                            return Ok(HEADER_LEN);
                        }
                    } else if sent >= size {
                        return Ok(0);
                    }
                    let target = filled + (size - sent).min((buf.len() - filled) as u64) as usize;
                    while filled < target {
                        if cancel.load(Relaxed) {
                            bail!("操作已取消");
                        }
                        let n = src.read(&mut buf[filled..target])?;
                        if n == 0 {
                            bail!("上传源文件提前结束（预期 {size} 字节，实际读取 {sent} 字节）");
                        }
                        hasher.write(&buf[filled..filled + n]);
                        filled += n;
                        sent += n as u64;
                        counter.fetch_add(n as u64, Relaxed);
                    }
                    Ok(filled)
                })
        {
            self.abort_transaction(tx);
            return Err(err);
        }
        if sent < size {
            self.abort_transaction(tx);
            bail!("上传源文件提前结束（预期 {size} 字节，实际读取 {sent} 字节）");
        }
        let source_grew = match src.read(&mut [0]) {
            Ok(n) => n != 0,
            Err(err) => {
                self.abort_transaction(tx);
                return Err(err.into());
            }
        };
        if let Err(err) =
            self.maybe_send_zlp_cancellable(sent.saturating_add(HEADER_LEN as u64), Some(cancel))
        {
            self.abort_transaction(tx);
            return Err(err);
        }
        let send_resp = self.read_response(tx)?;
        if source_grew {
            // The caller cleans up the unique staging path. The handle
            // returned by a device can refer to an unrelated existing file.
            bail!("上传源文件长度增长（预期 {size} 字节）");
        }
        ensure!(
            send_resp.code == RESP_OK,
            "上传 MTP 文件失败：{}",
            response_name(send_resp.code)
        );
        Ok((new_handle, sent, hasher.finish_128().to_le_bytes()))
    }

    pub fn create_folder(&mut self, storage_id: u32, parent: u32, name: &str) -> Result<u32> {
        let info = encode_object_info(
            storage_id,
            FORMAT_ASSOCIATION,
            0,
            parent,
            ASSOC_GENERIC_FOLDER,
            name,
            SystemTime::now(),
        )?;
        let resp = self.command_send_data(OP_SEND_OBJECT_INFO, &[storage_id, parent], &info)?;
        let handle = resp.params.get(2).copied().unwrap_or(0);
        ensure!(
            !matches!(handle, 0 | ROOT_HANDLE),
            "MTP 设备未返回有效的新目录句柄"
        );
        Ok(handle)
    }

    pub fn delete_object(&mut self, handle: u32) -> Result<()> {
        // 0xffffffff means "all objects" for DeleteObject, including
        // when a broken device returns it in a SendObjectInfo response.
        ensure!(
            !matches!(handle, 0 | ROOT_HANDLE),
            "不能删除 MTP 根目录或保留句柄"
        );
        self.command_only(OP_DELETE_OBJECT, &[handle])?;
        Ok(())
    }

    pub fn move_object(&mut self, handle: u32, storage_id: u32, new_parent: u32) -> Result<()> {
        self.command_only(OP_MOVE_OBJECT, &[handle, storage_id, new_parent])?;
        Ok(())
    }

    pub fn rename_object(&mut self, handle: u32, new_name: &str) -> Result<()> {
        let mut payload = Vec::new();
        write_ptp_string(&mut payload, new_name)?;
        self.command_send_data(
            OP_SET_OBJECT_PROP_VALUE,
            &[handle, PROP_OBJECT_FILE_NAME as u32],
            &payload,
        )?;
        Ok(())
    }
}

struct Response {
    code: u16,
    params: Vec<u32>,
}

fn response_name(code: u16) -> String {
    match code {
        RESP_GENERAL_ERROR => "设备常规错误 (0x2002)".into(),
        RESP_SESSION_NOT_OPEN => "MTP 会话未打开 (0x2003)".into(),
        RESP_OPERATION_NOT_SUPPORTED => "设备不支持该 MTP 操作 (0x2005)".into(),
        RESP_STORE_FULL => "设备存储空间不足 (0x200C)".into(),
        RESP_OBJECT_WRITE_PROTECTED => "对象写保护 (0x200D)".into(),
        RESP_STORE_READ_ONLY => "设备存储为只读 (0x200E)".into(),
        RESP_ACCESS_DENIED => "访问被拒绝，请解锁手机并允许文件传输 (0x200F)".into(),
        RESP_STORE_NOT_AVAILABLE => "设备存储不可用 (0x2013)".into(),
        RESP_DEVICE_BUSY => "设备正忙 (0x2019)".into(),
        RESP_SESSION_ALREADY_OPEN => "会话已被其他程序占用 (0x201E)".into(),
        _ => format!("错误码 0x{code:04x}"),
    }
}

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        ensure!(self.pos + n <= self.data.len(), "MTP 数据结构截断");
        let s = &self.data[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }
    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into().unwrap()))
    }
    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    fn u16_array(&mut self) -> Result<Vec<u16>> {
        let len = self.u32()? as usize;
        ensure!(len <= 65_536, "MTP u16 数组长度越界");
        let mut out = Vec::with_capacity(len);
        for _ in 0..len {
            out.push(self.u16()?);
        }
        Ok(out)
    }
    fn u32_array(&mut self) -> Result<Vec<u32>> {
        let len = self.u32()? as usize;
        // A storage or handle list is the entire data payload. A short
        // count must never turn a nonempty directory into an empty mirror.
        ensure!(
            len <= 4_000_000 && self.data.len() - self.pos == len * 4,
            "MTP 标识列表长度异常"
        );
        let mut out = Vec::with_capacity(len);
        for _ in 0..len {
            out.push(self.u32()?);
        }
        Ok(out)
    }
    fn ptp_string(&mut self) -> Result<String> {
        let count = self.u8()? as usize;
        if count == 0 {
            return Ok(String::new());
        }
        let mut units = Vec::with_capacity(count);
        for _ in 0..count {
            units.push(self.u16()?);
        }
        if units.last() == Some(&0) {
            units.pop();
        }
        String::from_utf16(&units).context("MTP 字符串不是有效的 UTF-16")
    }
}

pub(super) fn validate_string(s: &str) -> Result<()> {
    ensure!(
        !s.contains('\0') && s.encode_utf16().count() <= 254,
        "MTP 名称含空字符或超过 254 个 UTF-16 码元"
    );
    Ok(())
}

fn write_ptp_string(out: &mut Vec<u8>, s: &str) -> Result<()> {
    validate_string(s)?;
    if s.is_empty() {
        out.push(0);
        return Ok(());
    }
    let mut units: Vec<u16> = s.encode_utf16().collect();
    units.push(0);
    out.push(units.len() as u8);
    for u in units {
        out.extend_from_slice(&u.to_le_bytes());
    }
    Ok(())
}

fn format_ptp_datetime(t: SystemTime) -> String {
    let dt: DateTime<Utc> = t.into();
    // Explicit 'Z' marks UTC per ISO 15740 §3.2.5 so responders never
    // misinterpret UTC wall-clock digits as device local time.
    dt.format("%Y%m%dT%H%M%SZ").to_string()
}

fn parse_ptp_datetime(raw: &str) -> Option<SystemTime> {
    // Format: YYYYMMDDTHHMMSS[.s][Z|+HHMM|-HHMM]
    // Per ISO 15740 §3.2.5, a timestamp without Z or ±HHMM is local time.
    let s = raw.trim();
    if !s.is_ascii() || s.len() < 15 || s.as_bytes()[8] != b'T' {
        return None;
    }
    if !s[..8]
        .bytes()
        .chain(s[9..15].bytes())
        .all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let y: i32 = s[0..4].parse().ok()?;
    let mo: u32 = s[4..6].parse().ok()?;
    let d: u32 = s[6..8].parse().ok()?;
    let h: u32 = s[9..11].parse().ok()?;
    let mi: u32 = s[11..13].parse().ok()?;
    let se: u32 = s[13..15].parse().ok()?;
    let date = NaiveDate::from_ymd_opt(y, mo, d)?;
    let time = NaiveTime::from_hms_opt(h, mi, se)?;
    let ndt = NaiveDateTime::new(date, time);
    let tail = &s[15..];
    let tz_tail = if let Some(fraction) = tail.strip_prefix('.') {
        let rest = fraction.trim_start_matches(|c: char| c.is_ascii_digit());
        if rest == fraction {
            return None;
        }
        rest
    } else {
        tail
    };
    let utc = match tz_tail.as_bytes() {
        b"" => Local
            .from_local_datetime(&ndt)
            .earliest()
            .map(|dt| dt.timestamp())
            .unwrap_or_else(|| Utc.from_utc_datetime(&ndt).timestamp()),
        b"Z" | b"z" => Utc.from_utc_datetime(&ndt).timestamp(),
        [sign @ (b'+' | b'-'), digits @ ..]
            if digits.len() == 4 && digits.iter().all(u8::is_ascii_digit) =>
        {
            let th: i64 = tz_tail[1..3].parse().ok()?;
            let tm: i64 = tz_tail[3..5].parse().ok()?;
            if th >= 24 || tm >= 60 {
                return None;
            }
            let seconds = th * 3600 + tm * 60;
            let offset_secs = if *sign == b'-' { -seconds } else { seconds };
            Utc.from_utc_datetime(&ndt).timestamp() - offset_secs
        }
        _ => return None,
    };
    if utc >= 0 {
        Some(SystemTime::UNIX_EPOCH + Duration::from_secs(utc as u64))
    } else {
        SystemTime::UNIX_EPOCH.checked_sub(Duration::from_secs(utc.unsigned_abs()))
    }
}

#[derive(Default)]
struct PartialObjectInfo {
    storage_id: Option<u32>,
    parent: Option<u32>,
    format: Option<u16>,
    size: Option<u64>,
    filename: Option<String>,
    modified: Option<SystemTime>,
    created: Option<SystemTime>,
    added: Option<SystemTime>,
}

impl PartialObjectInfo {
    fn into_object_info(
        self,
        expected_storage: u32,
        expected_parent: u32,
    ) -> Option<ObjectInfoData> {
        let filename = self.filename?;
        let format = self.format?;
        let storage_id = self.storage_id.unwrap_or(expected_storage);
        let parent = self.parent.unwrap_or(expected_parent);
        let size = if format == FORMAT_ASSOCIATION {
            0
        } else {
            self.size?
        };
        let modified = self
            .modified
            .or(self.created)
            .or(self.added)
            .unwrap_or(SystemTime::UNIX_EPOCH);
        Some(ObjectInfoData {
            storage_id,
            parent,
            format,
            size,
            filename,
            modified,
        })
    }
}

fn mtp_scalar_size(datatype: u16) -> Option<usize> {
    match datatype {
        0x0000 => Some(0),
        0x0001 | 0x0002 => Some(1),
        0x0003 | 0x0004 => Some(2),
        0x0005 | 0x0006 => Some(4),
        0x0007 | 0x0008 => Some(8),
        0x0009 | 0x000A => Some(16),
        _ => None,
    }
}

fn skip_prop_value(r: &mut Reader<'_>, datatype: u16) -> Result<()> {
    if let Some(sz) = mtp_scalar_size(datatype) {
        r.take(sz)?;
        return Ok(());
    }
    if datatype == DATATYPE_STR {
        let chars = usize::from(r.take(1)?[0]);
        r.take(chars * 2)?;
        return Ok(());
    }
    if (datatype & 0x4000) != 0
        && let Some(elem_sz) = mtp_scalar_size(datatype & !0x4000)
        && elem_sz > 0
    {
        let count = r.u32()? as usize;
        let bytes = count.checked_mul(elem_sz).context("MTP 属性数组长度溢出")?;
        r.take(bytes)?;
        return Ok(());
    }
    bail!("未知 MTP 属性数据类型 0x{datatype:04x}")
}

fn parse_object_prop_list(
    data: &[u8],
    wanted: &std::collections::HashSet<u32>,
) -> Result<std::collections::HashMap<u32, PartialObjectInfo>> {
    let mut r = Reader::new(data);
    let count = r.u32()? as usize;
    let mut out = std::collections::HashMap::<u32, PartialObjectInfo>::with_capacity(wanted.len());
    for _ in 0..count {
        let handle = r.u32()?;
        let prop_code = r.u16()?;
        let datatype = r.u16()?;
        if !wanted.contains(&handle) {
            skip_prop_value(&mut r, datatype)?;
            continue;
        }
        match (prop_code, datatype) {
            (PROP_STORAGE_ID, 0x0006) => {
                out.entry(handle).or_default().storage_id = Some(r.u32()?);
            }
            (PROP_OBJECT_FORMAT, 0x0004) => {
                out.entry(handle).or_default().format = Some(r.u16()?);
            }
            (PROP_OBJECT_SIZE, 0x0008) => {
                out.entry(handle).or_default().size = Some(r.u64()?);
            }
            (PROP_OBJECT_SIZE, 0x0006) => {
                let sz = r.u32()?;
                if sz != u32::MAX {
                    out.entry(handle).or_default().size = Some(u64::from(sz));
                }
            }
            (PROP_PARENT_OBJECT, 0x0006) => {
                out.entry(handle).or_default().parent = Some(r.u32()?);
            }
            (PROP_OBJECT_FILE_NAME, DATATYPE_STR) => {
                out.entry(handle).or_default().filename = Some(r.ptp_string()?);
            }
            (PROP_DATE_MODIFIED, DATATYPE_STR) => {
                let raw = r.ptp_string()?;
                if let Some(t) = parse_ptp_datetime(&raw) {
                    out.entry(handle).or_default().modified = Some(t);
                }
            }
            (PROP_DATE_CREATED, DATATYPE_STR) => {
                let raw = r.ptp_string()?;
                if let Some(t) = parse_ptp_datetime(&raw) {
                    out.entry(handle).or_default().created = Some(t);
                }
            }
            (PROP_DATE_ADDED, DATATYPE_STR) => {
                let raw = r.ptp_string()?;
                if let Some(t) = parse_ptp_datetime(&raw) {
                    out.entry(handle).or_default().added = Some(t);
                }
            }
            _ => skip_prop_value(&mut r, datatype)?,
        }
    }
    Ok(out)
}

fn encode_send_object_prop_list(
    name: &str,
    modified: SystemTime,
    include_date: bool,
) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(128);
    let count: u32 = if include_date { 2 } else { 1 };
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&PROP_OBJECT_FILE_NAME.to_le_bytes());
    out.extend_from_slice(&DATATYPE_STR.to_le_bytes());
    write_ptp_string(&mut out, name)?;
    if include_date {
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&PROP_DATE_MODIFIED.to_le_bytes());
        out.extend_from_slice(&DATATYPE_STR.to_le_bytes());
        write_ptp_string(&mut out, &format_ptp_datetime(modified))?;
    }
    Ok(out)
}

fn encode_object_info(
    storage_id: u32,
    format: u16,
    size: u64,
    parent: u32,
    assoc_type: u16,
    name: &str,
    modified: SystemTime,
) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(128);
    out.extend_from_slice(&storage_id.to_le_bytes()); // StorageID
    out.extend_from_slice(&format.to_le_bytes()); // ObjectFormat
    out.extend_from_slice(&0u16.to_le_bytes()); // ProtectionStatus
    let sz32 = u32::try_from(size).unwrap_or(u32::MAX);
    out.extend_from_slice(&sz32.to_le_bytes()); // ObjectCompressedSize
    out.extend_from_slice(&0u16.to_le_bytes()); // ThumbFormat
    out.extend_from_slice(&0u32.to_le_bytes()); // ThumbCompressedSize
    out.extend_from_slice(&0u32.to_le_bytes()); // ThumbPixWidth
    out.extend_from_slice(&0u32.to_le_bytes()); // ThumbPixHeight
    out.extend_from_slice(&0u32.to_le_bytes()); // ImagePixWidth
    out.extend_from_slice(&0u32.to_le_bytes()); // ImagePixHeight
    out.extend_from_slice(&0u32.to_le_bytes()); // ImageBitDepth
    out.extend_from_slice(&parent.to_le_bytes()); // ParentObject
    out.extend_from_slice(&assoc_type.to_le_bytes()); // AssociationType
    out.extend_from_slice(&0u32.to_le_bytes()); // AssociationDesc
    out.extend_from_slice(&0u32.to_le_bytes()); // SequenceNumber
    write_ptp_string(&mut out, name)?; // Filename
    let date = format_ptp_datetime(modified);
    write_ptp_string(&mut out, &date)?; // CaptureDate
    write_ptp_string(&mut out, &date)?; // ModificationDate
    write_ptp_string(&mut out, "")?; // Keywords
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    struct MockObj {
        parent: u32,
        format: u16,
        name: String,
        data: Vec<u8>,
        fake_64_size: Option<u64>,
    }

    struct PendingOp {
        op: u16,
        tx: u32,
        params: Vec<u32>,
        buf: Vec<u8>,
        want: usize,
    }

    struct MockMtp {
        mps: usize,
        rx_queue: VecDeque<Vec<u8>>,
        pending_op: Option<PendingOp>,
        pending_upload: Option<(u32, String)>,
        next_handle: u32,
        objects: HashMap<u32, MockObj>,
        session_already_open_once: bool,
        reported_handle: Option<u32>,
    }

    impl MockMtp {
        fn new() -> Self {
            let mut objects = HashMap::new();
            objects.insert(
                10,
                MockObj {
                    parent: ROOT_HANDLE,
                    format: FORMAT_ASSOCIATION,
                    name: "DCIM".into(),
                    data: Vec::new(),
                    fake_64_size: None,
                },
            );
            objects.insert(
                11,
                MockObj {
                    parent: 10,
                    format: FORMAT_UNDEFINED,
                    name: "photo.jpg".into(),
                    data: b"hello-mtp-pure-rust".to_vec(),
                    fake_64_size: None,
                },
            );
            objects.insert(
                12,
                MockObj {
                    parent: 10,
                    format: FORMAT_UNDEFINED,
                    name: "huge.mkv".into(),
                    data: Vec::new(),
                    fake_64_size: Some(5_000_000_000),
                },
            );
            Self {
                mps: 512,
                rx_queue: VecDeque::new(),
                pending_op: None,
                pending_upload: None,
                next_handle: 100,
                objects,
                session_already_open_once: true,
                reported_handle: None,
            }
        }

        fn push_container(&mut self, ctype: u16, code: u16, tx: u32, payload: &[u8]) {
            let len = (HEADER_LEN + payload.len()) as u32;
            let mut pkt = Vec::with_capacity(len as usize);
            pkt.extend_from_slice(&len.to_le_bytes());
            pkt.extend_from_slice(&ctype.to_le_bytes());
            pkt.extend_from_slice(&code.to_le_bytes());
            pkt.extend_from_slice(&tx.to_le_bytes());
            pkt.extend_from_slice(payload);
            self.rx_queue.push_back(pkt);
        }

        fn push_ok(&mut self, tx: u32, params: &[u32]) {
            let mut p = Vec::new();
            for &v in params {
                p.extend_from_slice(&v.to_le_bytes());
            }
            self.push_container(CONTAINER_RESPONSE, RESP_OK, tx, &p);
        }

        fn handle_cmd(&mut self, op: u16, tx: u32, params: &[u32], data: Option<&[u8]>) {
            match op {
                OP_OPEN_SESSION => {
                    if self.session_already_open_once {
                        self.session_already_open_once = false;
                        self.push_container(CONTAINER_RESPONSE, RESP_SESSION_ALREADY_OPEN, tx, &[]);
                    } else {
                        self.push_ok(tx, &[]);
                    }
                }
                OP_CLOSE_SESSION => self.push_ok(tx, &[]),
                OP_GET_DEVICE_INFO => {
                    let mut b = Vec::new();
                    b.extend_from_slice(&100u16.to_le_bytes());
                    b.extend_from_slice(&6u32.to_le_bytes());
                    b.extend_from_slice(&100u16.to_le_bytes());
                    write_ptp_string(&mut b, "microsoft.com: 1.0;").unwrap();
                    b.extend_from_slice(&0u16.to_le_bytes());
                    for _ in 0..5 {
                        b.extend_from_slice(&0u32.to_le_bytes());
                    }
                    write_ptp_string(&mut b, "Google").unwrap();
                    write_ptp_string(&mut b, "Pixel 8").unwrap();
                    write_ptp_string(&mut b, "14").unwrap();
                    write_ptp_string(&mut b, "SER12345").unwrap();
                    self.push_container(CONTAINER_DATA, op, tx, &b);
                    self.push_ok(tx, &[]);
                }
                OP_GET_DEVICE_PROP_VALUE => {
                    let mut b = Vec::new();
                    write_ptp_string(&mut b, "My Pixel").unwrap();
                    self.push_container(CONTAINER_DATA, op, tx, &b);
                    self.push_ok(tx, &[]);
                }
                OP_GET_STORAGE_IDS => {
                    let mut b = Vec::new();
                    b.extend_from_slice(&1u32.to_le_bytes());
                    b.extend_from_slice(&0x0001_0001u32.to_le_bytes());
                    self.push_container(CONTAINER_DATA, op, tx, &b);
                    self.push_ok(tx, &[]);
                }
                OP_GET_STORAGE_INFO => {
                    let mut b = Vec::new();
                    b.extend_from_slice(&3u16.to_le_bytes());
                    b.extend_from_slice(&2u16.to_le_bytes());
                    b.extend_from_slice(&0u16.to_le_bytes());
                    b.extend_from_slice(&128_000_000_000u64.to_le_bytes());
                    b.extend_from_slice(&64_000_000_000u64.to_le_bytes());
                    b.extend_from_slice(&0u32.to_le_bytes());
                    write_ptp_string(&mut b, "Internal shared storage").unwrap();
                    write_ptp_string(&mut b, "").unwrap();
                    self.push_container(CONTAINER_DATA, op, tx, &b);
                    self.push_ok(tx, &[]);
                }
                OP_GET_OBJECT_HANDLES => {
                    let parent = params[2];
                    let mut ids: Vec<u32> = self
                        .objects
                        .iter()
                        .filter(|(_, o)| o.parent == parent)
                        .map(|(&id, _)| id)
                        .collect();
                    ids.sort_unstable();
                    let mut b = Vec::new();
                    b.extend_from_slice(&(ids.len() as u32).to_le_bytes());
                    for id in ids {
                        b.extend_from_slice(&id.to_le_bytes());
                    }
                    self.push_container(CONTAINER_DATA, op, tx, &b);
                    self.push_ok(tx, &[]);
                }
                OP_GET_OBJECT_INFO => {
                    let id = params[0];
                    let o = &self.objects[&id];
                    let sz = o.fake_64_size.unwrap_or(o.data.len() as u64);
                    let b = encode_object_info(
                        0x0001_0001,
                        o.format,
                        sz,
                        o.parent,
                        if o.format == FORMAT_ASSOCIATION {
                            ASSOC_GENERIC_FOLDER
                        } else {
                            0
                        },
                        &o.name,
                        SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000),
                    )
                    .unwrap();
                    self.push_container(CONTAINER_DATA, op, tx, &b);
                    self.push_ok(tx, &[]);
                }
                OP_GET_OBJECT_PROP_VALUE => {
                    let id = params[0];
                    let o = &self.objects[&id];
                    let sz = o.fake_64_size.unwrap_or(o.data.len() as u64);
                    self.push_container(CONTAINER_DATA, op, tx, &sz.to_le_bytes());
                    self.push_ok(tx, &[]);
                }
                OP_GET_OBJECT => {
                    let id = params[0];
                    let bytes = self.objects[&id].data.clone();
                    self.push_container(CONTAINER_DATA, op, tx, &bytes);
                    self.push_ok(tx, &[]);
                }
                OP_SEND_OBJECT_INFO => {
                    let raw = data.unwrap();
                    let mut r = Reader::new(raw);
                    let _st = r.u32().unwrap();
                    let format = r.u16().unwrap();
                    let _ = r.take(46).unwrap();
                    let name = r.ptp_string().unwrap();
                    let parent = params[1];
                    let id = self.next_handle;
                    self.next_handle += 1;
                    if format == FORMAT_ASSOCIATION {
                        self.objects.insert(
                            id,
                            MockObj {
                                parent,
                                format,
                                name,
                                data: Vec::new(),
                                fake_64_size: None,
                            },
                        );
                    } else {
                        self.pending_upload = Some((parent, name));
                        self.objects.insert(
                            id,
                            MockObj {
                                parent,
                                format,
                                name: String::new(),
                                data: Vec::new(),
                                fake_64_size: None,
                            },
                        );
                    }
                    self.push_ok(tx, &[params[0], parent, self.reported_handle.unwrap_or(id)]);
                }
                OP_SEND_OBJECT => {
                    let raw = data.unwrap().to_vec();
                    let id = self.next_handle - 1;
                    if let Some((parent, name)) = self.pending_upload.take() {
                        let o = self.objects.get_mut(&id).unwrap();
                        o.parent = parent;
                        o.name = name;
                        o.data = raw;
                    }
                    self.push_ok(tx, &[]);
                }
                OP_SET_OBJECT_PROP_VALUE => {
                    let id = params[0];
                    let mut r = Reader::new(data.unwrap());
                    let new_name = r.ptp_string().unwrap();
                    self.objects.get_mut(&id).unwrap().name = new_name;
                    self.push_ok(tx, &[]);
                }
                OP_MOVE_OBJECT => {
                    let id = params[0];
                    let new_parent = params[2];
                    self.objects.get_mut(&id).unwrap().parent = new_parent;
                    self.push_ok(tx, &[]);
                }
                OP_DELETE_OBJECT => {
                    self.objects.remove(&params[0]);
                    self.push_ok(tx, &[]);
                }
                _ => self.push_container(CONTAINER_RESPONSE, RESP_OPERATION_NOT_SUPPORTED, tx, &[]),
            }
        }
    }

    impl UsbBulk for MockMtp {
        fn bulk_write(&mut self, data: &[u8], _timeout_ms: u32) -> Result<usize> {
            if data.is_empty() {
                return Ok(0);
            }
            if let Some(mut pending) = self.pending_op.take() {
                if pending.buf.is_empty() && data.len() >= HEADER_LEN {
                    let total = u32::from_le_bytes(data[0..4].try_into().unwrap()) as usize;
                    let ctype = u16::from_le_bytes(data[4..6].try_into().unwrap());
                    assert_eq!(ctype, CONTAINER_DATA);
                    pending.want = total - HEADER_LEN;
                    pending.buf.extend_from_slice(&data[HEADER_LEN..]);
                } else {
                    pending.buf.extend_from_slice(data);
                }
                if pending.buf.len() >= pending.want {
                    pending.buf.truncate(pending.want);
                    self.handle_cmd(pending.op, pending.tx, &pending.params, Some(&pending.buf));
                } else {
                    self.pending_op = Some(pending);
                }
                return Ok(data.len());
            }
            let ctype = u16::from_le_bytes(data[4..6].try_into().unwrap());
            assert_eq!(ctype, CONTAINER_COMMAND);
            let op = u16::from_le_bytes(data[6..8].try_into().unwrap());
            let tx = u32::from_le_bytes(data[8..12].try_into().unwrap());
            let params: Vec<u32> = data[HEADER_LEN..]
                .as_chunks::<4>()
                .0
                .iter()
                .map(|c| u32::from_le_bytes(*c))
                .collect();
            if matches!(
                op,
                OP_SEND_OBJECT_INFO | OP_SEND_OBJECT | OP_SET_OBJECT_PROP_VALUE
            ) {
                self.pending_op = Some(PendingOp {
                    op,
                    tx,
                    params,
                    buf: Vec::new(),
                    want: 0,
                });
            } else {
                self.handle_cmd(op, tx, &params, None);
            }
            Ok(data.len())
        }

        fn bulk_read(&mut self, buf: &mut [u8], _timeout_ms: u32) -> Result<usize> {
            let Some(mut front) = self.rx_queue.pop_front() else {
                return Ok(0);
            };
            let take = buf.len().min(front.len());
            buf[..take].copy_from_slice(&front[..take]);
            if take < front.len() {
                self.rx_queue.push_front(front.split_off(take));
            }
            Ok(take)
        }

        fn max_packet_size(&self) -> usize {
            self.mps
        }

        fn clear_halt(&mut self) {}
    }

    #[test]
    fn truncated_or_underreported_handle_counts_are_not_empty_directories() {
        for count in [0u32, 2, 4_000_000] {
            let mut data = count.to_le_bytes().to_vec();
            data.extend_from_slice(&11u32.to_le_bytes());
            assert!(Reader::new(&data).u32_array().is_err());
        }
    }

    #[test]
    fn ptp_changed_upload_does_not_delete_an_unrelated_reported_handle() {
        let mut usb = MockMtp::new();
        usb.reported_handle = Some(11);
        let mut session = Session::open(Box::new(usb)).unwrap();
        let p = Progress::default();
        assert!(
            session
                .send_object(
                    0x0001_0001,
                    10,
                    "new.sfs_tmp",
                    3,
                    SystemTime::UNIX_EPOCH,
                    &mut &b"grew"[..],
                    &p.cancel,
                    &p.bytes
                )
                .is_err()
        );
        assert!(
            session
                .get_object_handles(0x0001_0001, 10)
                .unwrap()
                .contains(&11)
        );
    }

    #[test]
    fn ptp_download_streams_and_enforces_the_preview_size() {
        let session = Session::open(Box::new(MockMtp::new())).unwrap();
        let mut device = Mtp::from_session(session, 0x0001_0001);
        let p = Progress::default();
        let mut data = Vec::new();
        let file = "DCIM/photo.jpg";
        assert!(device.download(file, &mut data, 18, &p).is_err());
        assert!(data.is_empty());
        assert_eq!(p.read.load(Relaxed), 0);
        let hash = device.download(file, &mut data, 19, &p).unwrap();
        assert_eq!(data, b"hello-mtp-pure-rust");
        assert_eq!(hash, transfer::digest(&data));
        assert_eq!(p.read.load(Relaxed), 19);
        let mut short = [0u8; 3];
        assert!(device.download(file, &mut &mut short[..], 19, &p).is_err());
    }

    #[test]
    fn ptp_preflight_reads_siblings_once_per_root_and_phase() {
        let session = Session::open(Box::new(MockMtp::new())).unwrap();
        let mut device = Mtp::from_session(session, 0x0001_0001);
        let p = Progress::default();
        let photo = device.stat("DCIM/photo.jpg").unwrap().unwrap();
        let mut calls = 0;
        let mut read = || {
            calls += 1;
            device.preview("DCIM", &p)
        };
        let cache = Preview::default();
        let path = Path::new("DCIM/photo.jpg");
        let absent = Path::new("DCIM/absent");
        assert!(cache.matches(0, path, None, || bail!("offline")).is_err());
        assert_eq!(
            cache.matches(0, path, Some(&photo), &mut read).unwrap(),
            Some(true)
        );
        assert_eq!(
            cache.matches(0, absent, None, &mut read).unwrap(),
            Some(true)
        );
        assert_eq!(
            cache
                .matches(0, Path::new("DCIM/huge.mkv"), None, &mut read)
                .unwrap(),
            Some(false)
        );
        assert_eq!(
            cache.matches(1, path, Some(&photo), &mut read).unwrap(),
            Some(true)
        );
        assert_eq!(
            Preview::default()
                .matches(0, path, Some(&photo), &mut read)
                .unwrap(),
            Some(true)
        );
        assert_eq!(calls, 3);
    }

    #[test]
    fn ptp_preview_checks_names_and_revalidates_ancestors() {
        let p = Progress::default();
        let session = Session::open(Box::new(MockMtp::new())).unwrap();
        let mut device = Mtp::from_session(session, 0x0001_0001);
        let entries = device.preview("DCIM", &p).unwrap().unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[&names::canonical("PHOTO.JPG")].size, 19);
        assert!(device.preview("absent", &p).unwrap().unwrap().is_empty());
        device.rename("DCIM", "Other").unwrap();
        assert!(device.preview("DCIM", &p).unwrap().unwrap().is_empty());
        assert!(device.stat("DCIM/photo.jpg").unwrap().is_none());
        let mut usb = MockMtp::new();
        usb.objects.get_mut(&12).unwrap().name = "PHOTO.JPG".into();
        let session = Session::open(Box::new(usb)).unwrap();
        let mut ambiguous = Mtp::from_session(session, 0x0001_0001);
        assert!(ambiguous.preview("DCIM", &p).is_err());
    }

    #[test]
    fn ptp_cached_directory_must_still_match_the_requested_path() {
        let session = Session::open(Box::new(MockMtp::new())).unwrap();
        let mut device = PtpMtp::from_session(session, 0x0001_0001);
        let p = Progress::default();
        device.list("", &p).unwrap();
        device.session.rename_object(10, "Other").unwrap();
        assert!(device.list("DCIM", &p).is_err());
    }

    #[test]
    fn ptp_rejects_reserved_handles_and_cross_storage_entries() {
        let mut usb = MockMtp::new();
        for handle in [0, ROOT_HANDLE] {
            usb.objects.insert(
                handle,
                MockObj {
                    parent: 10,
                    format: FORMAT_UNDEFINED,
                    name: format!("reserved-{handle}"),
                    data: Vec::new(),
                    fake_64_size: None,
                },
            );
        }
        let mut session = Session::open(Box::new(usb)).unwrap();
        for handle in [0, ROOT_HANDLE] {
            assert!(session.delete_object(handle).is_err());
        }
        assert!(session.get_object_handles(0x0001_0001, 10).is_err());
        let mut wrong_storage = Mtp::from_session(session, 0x0001_0002);
        assert!(wrong_storage.list("", &Progress::default()).is_err());
    }

    #[test]
    fn ptp_rejects_cancelled_or_resized_download_before_writing() {
        let mut session = Session::open(Box::new(MockMtp::new())).unwrap();
        let mut dst = Vec::new();
        let cancel = AtomicBool::new(true);
        assert!(
            session
                .get_object_to_writer(11, Some(19), &mut dst, &cancel)
                .is_err()
        );
        cancel.store(false, Relaxed);
        assert!(
            session
                .get_object_to_writer(11, Some(1), &mut dst, &cancel)
                .is_err()
        );
        assert!(dst.is_empty());
    }

    #[test]
    fn ptp_staging_collision_leaves_existing_contents_intact() {
        let session = Session::open(Box::new(MockMtp::new())).unwrap();
        let mut device = Mtp::from_session(session, 0x0001_0001);
        let p = Progress::default();
        let path = "DCIM/photo.jpg";
        let stamp = remote_stamp(false, 3, SystemTime::UNIX_EPOCH);
        let error = device
            .upload(path, &mut &b"new"[..], &stamp, &p, &p.bytes)
            .unwrap_err();
        assert!(!Remote::should_cleanup_stage(&error.context("staging")));
        let mut contents = Vec::new();
        device
            .open(path, &p)
            .unwrap()
            .read_to_end(&mut contents)
            .unwrap();
        assert_eq!(contents, b"hello-mtp-pure-rust");
        assert!(device.open("DCIM/huge.mkv", &p).is_err());
    }

    #[test]
    fn ptp_names_round_trip_without_truncation() {
        let valid = "📷".repeat(127);
        let mut bytes = Vec::new();
        write_ptp_string(&mut bytes, &valid).unwrap();
        assert_eq!(Reader::new(&bytes).ptp_string().unwrap(), valid);
        let invalid = format!("x{valid}");
        let mut session = Session::open(Box::new(MockMtp::new())).unwrap();
        assert!(session.rename_object(11, &invalid).is_err());
        assert_eq!(session.get_object_info(11).unwrap().filename, "photo.jpg");
        assert!(session.create_folder(0x0001_0001, 10, &invalid).is_err());
        assert!(Reader::new(&[2, 0, 0xd8, 0, 0]).ptp_string().is_err());
    }

    #[test]
    fn pure_rust_ptp_mtp_end_to_end_protocol_roundtrip() {
        let mut s = Session::open(Box::new(MockMtp::new())).unwrap();
        let dev = s.get_device_info().unwrap();
        assert_eq!(dev.model, "Pixel 8");
        assert_eq!(dev.serial, "SER12345");
        assert_eq!(s.get_friendly_name().as_deref(), Some("My Pixel"));

        let storages = s.get_storage_ids().unwrap();
        assert_eq!(storages, vec![0x0001_0001]);
        let st = s.get_storage_info(storages[0]).unwrap();
        assert_eq!(st.description, "Internal shared storage");
        assert!(st.volume_label.is_empty());
        assert!(st.max_capacity >= st.free_space);
        assert_eq!(st.free_space, 64_000_000_000);

        let root = s.get_object_handles(st.id, ROOT_HANDLE).unwrap();
        assert_eq!(root, vec![10]);
        let dcim = s.get_object_info(10).unwrap();
        assert!(dcim.is_dir());
        assert_eq!(dcim.filename, "DCIM");

        // Verify 64-bit >4GB ObjectSize fallback
        let huge = s.get_object_info(12).unwrap();
        assert_eq!(huge.size, 5_000_000_000);

        // Stream download
        let mut out = Vec::new();
        let cancel = AtomicBool::new(false);
        let n = s
            .get_object_to_writer(11, Some(19), &mut out, &cancel)
            .unwrap();
        assert_eq!(n, 19);
        assert_eq!(out, b"hello-mtp-pure-rust");

        // Create folder + Upload exact ZLP-boundary payload (512 - 12 = 500 bytes)
        let sub = s.create_folder(st.id, 10, "Exports").unwrap();
        let payload = vec![0xABu8; 500];
        let counter = AtomicU64::new(0);
        let (uploaded, sent, digest) = s
            .send_object(
                st.id,
                sub,
                "exact.bin",
                payload.len() as u64,
                SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_123),
                &mut payload.as_slice(),
                &cancel,
                &counter,
            )
            .unwrap();
        assert_eq!(sent, 500);
        assert_eq!(counter.load(Relaxed), 500);
        assert_eq!(digest, transfer::digest(&payload));

        // Rename + Move + Read back + Delete
        s.rename_object(uploaded, "renamed.bin").unwrap();
        assert_eq!(s.get_object_info(uploaded).unwrap().filename, "renamed.bin");
        s.move_object(uploaded, st.id, 10).unwrap();
        let mut readback = Vec::new();
        s.get_object_to_writer(uploaded, Some(payload.len() as u64), &mut readback, &cancel)
            .unwrap();
        assert_eq!(readback, payload);
        s.delete_object(uploaded).unwrap();
        assert!(!s.get_object_handles(st.id, 10).unwrap().contains(&uploaded));
    }

    #[test]
    fn ptp_datetime_parser_handles_utc_fraction_and_offsets() {
        let t1 = parse_ptp_datetime("20260102T030405Z").unwrap();
        assert_eq!(
            t1.duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs(),
            Utc.with_ymd_and_hms(2026, 1, 2, 3, 4, 5)
                .unwrap()
                .timestamp() as u64
        );
        let t2 = parse_ptp_datetime("20260102T110405.5+0800").unwrap();
        assert_eq!(t1, t2);
        assert_eq!(parse_ptp_datetime("20260101T220405-0500"), Some(t1));
        assert!(format_ptp_datetime(t1).ends_with('Z'));
        assert_eq!(parse_ptp_datetime(&format_ptp_datetime(t1)), Some(t1));
        let local_expected = Local
            .with_ymd_and_hms(2026, 1, 2, 3, 4, 5)
            .earliest()
            .unwrap()
            .timestamp();
        let local_t = parse_ptp_datetime("20260102T030405").unwrap();
        assert_eq!(
            local_t
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_secs() as i64,
            local_expected
        );
        for suffix in [".", ".Z", "+2400", "-0360", "+0800x", "UTC", "+02"] {
            assert!(
                parse_ptp_datetime(&format!("20260102T030405{suffix}")).is_none(),
                "{suffix}"
            );
        }
        assert!(parse_ptp_datetime("invalid").is_none());
        // Non-ASCII garbage must never panic on byte-index slicing
        assert!(parse_ptp_datetime("中文日期2026T123456").is_none());
    }

    #[test]
    fn send_object_coalesces_short_reads_into_full_usb_chunks() {
        struct RecordingUsb {
            inner: MockMtp,
            writes: std::sync::Arc<std::sync::Mutex<Vec<usize>>>,
        }
        impl UsbBulk for RecordingUsb {
            fn bulk_write(&mut self, data: &[u8], timeout_ms: u32) -> Result<usize> {
                self.writes.lock().unwrap().push(data.len());
                self.inner.bulk_write(data, timeout_ms)
            }
            fn bulk_read(&mut self, buf: &mut [u8], timeout_ms: u32) -> Result<usize> {
                self.inner.bulk_read(buf, timeout_ms)
            }
            fn max_packet_size(&self) -> usize {
                self.inner.max_packet_size()
            }
            fn clear_halt(&mut self) {
                self.inner.clear_halt();
            }
        }
        struct TrickleReader<'a> {
            rest: &'a [u8],
            step: usize,
        }
        impl Read for TrickleReader<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let take = self.rest.len().min(self.step).min(buf.len());
                buf[..take].copy_from_slice(&self.rest[..take]);
                self.rest = &self.rest[take..];
                Ok(take)
            }
        }

        let writes = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let usb = RecordingUsb {
            inner: MockMtp::new(),
            writes: writes.clone(),
        };
        let mut s = Session::open(Box::new(usb)).unwrap();
        writes.lock().unwrap().clear();

        let payload: Vec<u8> = (0..(CHUNK_SIZE * 2 + 100))
            .map(|i| (i % 251) as u8)
            .collect();
        let mut reader = TrickleReader {
            rest: &payload,
            step: 137,
        };
        let cancel = AtomicBool::new(false);
        let counter = AtomicU64::new(0);
        let (handle, sent, digest) = s
            .send_object(
                0x0001_0001,
                10,
                "chunked.bin",
                payload.len() as u64,
                SystemTime::UNIX_EPOCH,
                &mut reader,
                &cancel,
                &counter,
            )
            .unwrap();
        assert_eq!(sent, payload.len() as u64);
        assert_eq!(counter.load(Relaxed), payload.len() as u64);
        assert_eq!(digest, transfer::digest(&payload));

        // The last 3 bulk_write calls belong to the OP_SEND_OBJECT data phase:
        // two full CHUNK_SIZE buffers followed by the final tail (HEADER_LEN + 100).
        let recorded = writes.lock().unwrap();
        let data_writes = &recorded[recorded.len() - 3..];
        assert_eq!(data_writes, &[CHUNK_SIZE, CHUNK_SIZE, HEADER_LEN + 100]);
        drop(recorded);

        let mut readback = Vec::new();
        s.get_object_to_writer(handle, Some(payload.len() as u64), &mut readback, &cancel)
            .unwrap();
        assert_eq!(readback, payload);
    }

    #[test]
    fn coalesced_fixed_length_data_and_response_preserves_trailing_response() {
        struct RawScriptUsb {
            mps: usize,
            rx: VecDeque<Vec<u8>>,
        }
        impl UsbBulk for RawScriptUsb {
            fn bulk_write(&mut self, data: &[u8], _timeout_ms: u32) -> Result<usize> {
                Ok(data.len())
            }
            fn bulk_read(&mut self, buf: &mut [u8], _timeout_ms: u32) -> Result<usize> {
                let Some(mut front) = self.rx.pop_front() else {
                    return Ok(0);
                };
                let take = buf.len().min(front.len());
                buf[..take].copy_from_slice(&front[..take]);
                if take < front.len() {
                    self.rx.push_front(front.split_off(take));
                }
                Ok(take)
            }
            fn max_packet_size(&self) -> usize {
                self.mps
            }
            fn clear_halt(&mut self) {}
        }

        let make_pkt = |total_len: u32, ctype: u16, code: u16, tx: u32, body: &[u8]| {
            let mut pkt = Vec::with_capacity(HEADER_LEN + body.len());
            pkt.extend_from_slice(&total_len.to_le_bytes());
            pkt.extend_from_slice(&ctype.to_le_bytes());
            pkt.extend_from_slice(&code.to_le_bytes());
            pkt.extend_from_slice(&tx.to_le_bytes());
            pkt.extend_from_slice(body);
            pkt
        };

        // 1. Fixed-length exact-MPS (512B = 12 header + 500 payload) Data + 12B Response
        //    coalesced into a SINGLE bulk_read (no ZLP), for get_object_to_writer (tx=2).
        let file_payload: Vec<u8> = (0..500).map(|i| (i % 251) as u8).collect();
        let mut coalesced_file = make_pkt(512, CONTAINER_DATA, OP_GET_OBJECT, 2, &file_payload);
        coalesced_file.extend_from_slice(&make_pkt(12, CONTAINER_RESPONSE, RESP_OK, 2, &[]));

        // 2. Fixed-length exact-MPS Data + Response coalesced in one bulk_read for
        //    command_get_data / finish_container (tx=3: get_storage_ids returning 124 u32s = 500B).
        let mut ids_payload = Vec::with_capacity(500);
        ids_payload.extend_from_slice(&124u32.to_le_bytes());
        for i in 0..124u32 {
            ids_payload.extend_from_slice(&i.to_le_bytes());
        }
        assert_eq!(ids_payload.len(), 500);
        let mut coalesced_meta = make_pkt(512, CONTAINER_DATA, OP_GET_STORAGE_IDS, 3, &ids_payload);
        coalesced_meta.extend_from_slice(&make_pkt(12, CONTAINER_RESPONSE, RESP_OK, 3, &[]));

        let usb = RawScriptUsb {
            mps: 512,
            rx: VecDeque::from([coalesced_file, coalesced_meta]),
        };
        let mut session = Session::from_usb_for_test(Box::new(usb));
        let cancel = AtomicBool::new(false);

        let mut out = Vec::new();
        let got = session
            .get_object_to_writer(11, Some(500), &mut out, &cancel)
            .unwrap();
        assert_eq!(got, 500);
        assert_eq!(out, file_payload);

        let ids = session.get_storage_ids().unwrap();
        assert_eq!(ids.len(), 124);
        assert_eq!(ids[0], 0);
        assert_eq!(ids[123], 123);
    }

    #[test]
    fn streaming_u32_max_handles_split_header_and_sub_16k_full_mps_reads() {
        struct RawScriptUsb {
            mps: usize,
            rx: VecDeque<Vec<u8>>,
        }
        impl UsbBulk for RawScriptUsb {
            fn bulk_write(&mut self, data: &[u8], _timeout_ms: u32) -> Result<usize> {
                Ok(data.len())
            }
            fn bulk_read(&mut self, buf: &mut [u8], _timeout_ms: u32) -> Result<usize> {
                let Some(mut front) = self.rx.pop_front() else {
                    return Ok(0);
                };
                let take = buf.len().min(front.len());
                buf[..take].copy_from_slice(&front[..take]);
                if take < front.len() {
                    self.rx.push_front(front.split_off(take));
                }
                Ok(take)
            }
            fn max_packet_size(&self) -> usize {
                self.mps
            }
            fn clear_halt(&mut self) {}
        }

        let make_hdr = |total_len: u32, ctype: u16, code: u16, tx: u32| {
            let mut pkt = Vec::with_capacity(HEADER_LEN);
            pkt.extend_from_slice(&total_len.to_le_bytes());
            pkt.extend_from_slice(&ctype.to_le_bytes());
            pkt.extend_from_slice(&code.to_le_bytes());
            pkt.extend_from_slice(&tx.to_le_bytes());
            pkt
        };

        let chunk1 = vec![0x11u8; 512];
        let chunk2 = vec![0x22u8; 512];
        let chunk3 = vec![0x33u8; 512];
        let tail = vec![0x44u8; 100];

        // Case 1 (tx=2): split 12-byte 0xFFFF_FFFF header + three 512B full-MPS chunks
        // with known expected_size=1536, followed by ZLP and Response.
        // Case 2 (tx=3): split 12-byte 0xFFFF_FFFF header + two 512B chunks + 100B short
        // packet with expected_size=None, followed by Response.
        // Case 3 (tx=4): split 12-byte 0xFFFF_FFFF header for a 0-byte payload immediately
        // followed by Response (no ZLP).
        let rx = VecDeque::from([
            // tx=2
            make_hdr(u32::MAX, CONTAINER_DATA, OP_GET_OBJECT, 2),
            chunk1.clone(),
            chunk2.clone(),
            chunk3.clone(),
            Vec::new(), // ZLP
            make_hdr(12, CONTAINER_RESPONSE, RESP_OK, 2),
            // tx=3
            make_hdr(u32::MAX, CONTAINER_DATA, OP_GET_OBJECT, 3),
            chunk1.clone(),
            chunk2.clone(),
            tail.clone(),
            make_hdr(12, CONTAINER_RESPONSE, RESP_OK, 3),
            // tx=4
            make_hdr(u32::MAX, CONTAINER_DATA, OP_GET_OBJECT, 4),
            make_hdr(12, CONTAINER_RESPONSE, RESP_OK, 4),
        ]);
        let mut session = Session::from_usb_for_test(Box::new(RawScriptUsb { mps: 512, rx }));
        let cancel = AtomicBool::new(false);

        let mut out1 = Vec::new();
        let n1 = session
            .get_object_to_writer(12, Some(1536), &mut out1, &cancel)
            .unwrap();
        assert_eq!(n1, 1536);
        assert_eq!(&out1[0..512], &chunk1[..]);
        assert_eq!(&out1[512..1024], &chunk2[..]);
        assert_eq!(&out1[1024..1536], &chunk3[..]);

        let mut out2 = Vec::new();
        let n2 = session
            .get_object_to_writer(12, None, &mut out2, &cancel)
            .unwrap();
        assert_eq!(n2, 1124);
        assert_eq!(&out2[0..512], &chunk1[..]);
        assert_eq!(&out2[512..1024], &chunk2[..]);
        assert_eq!(&out2[1024..1124], &tail[..]);

        let mut out3 = Vec::new();
        let n3 = session
            .get_object_to_writer(12, None, &mut out3, &cancel)
            .unwrap();
        assert_eq!(n3, 0);
        assert!(out3.is_empty());
    }

    #[test]
    fn finish_container_rejects_short_header_and_abort_marks_session_closed() {
        use std::sync::Arc;
        struct ScriptUsb {
            rx: VecDeque<Vec<u8>>,
            flip_cancel: Option<Arc<AtomicBool>>,
        }
        impl UsbBulk for ScriptUsb {
            fn bulk_write(&mut self, data: &[u8], _timeout_ms: u32) -> Result<usize> {
                Ok(data.len())
            }
            fn bulk_read(&mut self, buf: &mut [u8], _timeout_ms: u32) -> Result<usize> {
                let Some(pkt) = self.rx.pop_front() else {
                    return Ok(0);
                };
                if let Some(flag) = &self.flip_cancel {
                    flag.store(true, Relaxed);
                }
                let n = pkt.len().min(buf.len());
                buf[..n].copy_from_slice(&pkt[..n]);
                Ok(n)
            }
            fn max_packet_size(&self) -> usize {
                512
            }
            fn clear_halt(&mut self) {}
        }
        let make_hdr = |len: u32, ctype: u16, code: u16, tx: u32| -> Vec<u8> {
            let mut b = Vec::with_capacity(12);
            b.extend_from_slice(&len.to_le_bytes());
            b.extend_from_slice(&ctype.to_le_bytes());
            b.extend_from_slice(&code.to_le_bytes());
            b.extend_from_slice(&tx.to_le_bytes());
            b
        };
        let rx = VecDeque::from(vec![make_hdr(4, CONTAINER_DATA, OP_GET_OBJECT, 2)]);
        let mut session = Session::from_usb_for_test(Box::new(ScriptUsb {
            rx,
            flip_cancel: None,
        }));
        assert!(session.finish_container(4, Vec::new(), 1024, 2).is_err());

        // Mid-transfer cancel (after DATA header is received) must clear session_open
        // so Drop never sends OP_CLOSE_SESSION into an active data phase.
        let cancel = Arc::new(AtomicBool::new(false));
        let rx2 = VecDeque::from(vec![make_hdr(12 + 4096, CONTAINER_DATA, OP_GET_OBJECT, 2)]);
        let mut session2 = Session::from_usb_for_test(Box::new(ScriptUsb {
            rx: rx2,
            flip_cancel: Some(cancel.clone()),
        }));
        session2.session_open = true;
        let mut out = Vec::new();
        assert!(
            session2
                .get_object_to_writer(1, Some(4096), &mut out, &cancel)
                .is_err()
        );
        assert!(!session2.session_open);
    }

    #[test]
    fn list_directory_objects_batches_with_prop_list_and_backfills_missing_entries() {
        let make_pkt = |ctype: u16, code: u16, tx: u32, body: &[u8]| {
            let total = (HEADER_LEN + body.len()) as u32;
            let mut pkt = Vec::with_capacity(total as usize);
            pkt.extend_from_slice(&total.to_le_bytes());
            pkt.extend_from_slice(&ctype.to_le_bytes());
            pkt.extend_from_slice(&code.to_le_bytes());
            pkt.extend_from_slice(&tx.to_le_bytes());
            pkt.extend_from_slice(body);
            pkt
        };
        let push_prop = |out: &mut Vec<u8>, handle: u32, prop: u16, dt: u16, val: &[u8]| {
            out.extend_from_slice(&handle.to_le_bytes());
            out.extend_from_slice(&prop.to_le_bytes());
            out.extend_from_slice(&dt.to_le_bytes());
            out.extend_from_slice(val);
        };
        let ptp_str = |s: &str| {
            let mut v = Vec::new();
            write_ptp_string(&mut v, s).unwrap();
            v
        };

        type OpLog = std::sync::Arc<std::sync::Mutex<Vec<(u16, Vec<u32>)>>>;
        struct BatchUsb {
            ops_seen: OpLog,
            rx: VecDeque<Vec<u8>>,
        }
        impl UsbBulk for BatchUsb {
            fn bulk_write(&mut self, data: &[u8], _timeout_ms: u32) -> Result<usize> {
                if data.len() >= HEADER_LEN {
                    let ctype = u16::from_le_bytes([data[4], data[5]]);
                    if ctype == CONTAINER_COMMAND {
                        let code = u16::from_le_bytes([data[6], data[7]]);
                        let params = data[HEADER_LEN..]
                            .as_chunks::<4>()
                            .0
                            .iter()
                            .map(|c| u32::from_le_bytes(*c))
                            .collect();
                        self.ops_seen.lock().unwrap().push((code, params));
                    }
                }
                Ok(data.len())
            }
            fn bulk_read(&mut self, buf: &mut [u8], _timeout_ms: u32) -> Result<usize> {
                let Some(mut front) = self.rx.pop_front() else {
                    return Ok(0);
                };
                let take = buf.len().min(front.len());
                buf[..take].copy_from_slice(&front[..take]);
                if take < front.len() {
                    self.rx.push_front(front.split_off(take));
                }
                Ok(take)
            }
            fn max_packet_size(&self) -> usize {
                512
            }
            fn clear_halt(&mut self) {}
        }

        // tx=2: GetObjectHandles(storage=1, parent=10) -> [101, 102, 103]
        let mut handles_body = Vec::new();
        handles_body.extend_from_slice(&3u32.to_le_bytes());
        for h in [101u32, 102, 103] {
            handles_body.extend_from_slice(&h.to_le_bytes());
        }

        // tx=3: GetObjectPropList(handle=10, fmt=0, prop=0xFFFF_FFFF, grp=0, depth=1)
        // - handle 999 (foreign, ignored, with an array property to exercise skip_prop_value)
        // - handle 101: >4 GiB file (5 GiB) + unknown u16 array prop + DateModified
        // - handle 102: directory (FORMAT_ASSOCIATION)
        // - handle 103: intentionally omitted -> triggers per-handle GetObjectInfo backfill (tx=4)
        let mut props_body = Vec::new();
        props_body.extend_from_slice(&10u32.to_le_bytes()); // 10 property tuples
        // 1) foreign handle 999 with uint16 array (0x4004) of 2 items
        let mut arr = Vec::new();
        arr.extend_from_slice(&2u32.to_le_bytes());
        arr.extend_from_slice(&0x1234u16.to_le_bytes());
        arr.extend_from_slice(&0x5678u16.to_le_bytes());
        push_prop(&mut props_body, 999, 0xDC99, 0x4004, &arr);
        // 2-7) handle 101 (5 GiB file)
        let five_gib: u64 = 5 * 1024 * 1024 * 1024;
        push_prop(
            &mut props_body,
            101,
            PROP_STORAGE_ID,
            0x0006,
            &1u32.to_le_bytes(),
        );
        push_prop(
            &mut props_body,
            101,
            PROP_PARENT_OBJECT,
            0x0006,
            &10u32.to_le_bytes(),
        );
        push_prop(
            &mut props_body,
            101,
            PROP_OBJECT_FORMAT,
            0x0004,
            &FORMAT_UNDEFINED.to_le_bytes(),
        );
        push_prop(
            &mut props_body,
            101,
            PROP_OBJECT_SIZE,
            0x0008,
            &five_gib.to_le_bytes(),
        );
        push_prop(
            &mut props_body,
            101,
            PROP_OBJECT_FILE_NAME,
            DATATYPE_STR,
            &ptp_str("big.mkv"),
        );
        push_prop(
            &mut props_body,
            101,
            PROP_DATE_MODIFIED,
            DATATYPE_STR,
            &ptp_str("20250601T120000Z"),
        );
        // 8-10) handle 102 (folder)
        push_prop(
            &mut props_body,
            102,
            PROP_OBJECT_FORMAT,
            0x0004,
            &FORMAT_ASSOCIATION.to_le_bytes(),
        );
        push_prop(
            &mut props_body,
            102,
            PROP_OBJECT_FILE_NAME,
            DATATYPE_STR,
            &ptp_str("docs"),
        );
        push_prop(&mut props_body, 102, 0xDC8B, 0x0004, &7u16.to_le_bytes()); // unknown scalar skipped

        // tx=4: GetObjectInfo(103) backfill
        let info103 = encode_object_info(
            1,
            FORMAT_UNDEFINED,
            42,
            10,
            0,
            "missing.txt",
            SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000),
        )
        .unwrap();

        let ops_seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let usb = BatchUsb {
            ops_seen: ops_seen.clone(),
            rx: VecDeque::from([
                make_pkt(CONTAINER_DATA, OP_GET_OBJECT_HANDLES, 2, &handles_body),
                make_pkt(CONTAINER_RESPONSE, RESP_OK, 2, &[]),
                make_pkt(CONTAINER_DATA, OP_GET_OBJECT_PROP_LIST, 3, &props_body),
                make_pkt(CONTAINER_RESPONSE, RESP_OK, 3, &[]),
                make_pkt(CONTAINER_DATA, OP_GET_OBJECT_INFO, 4, &info103),
                make_pkt(CONTAINER_RESPONSE, RESP_OK, 4, &[]),
            ]),
        };
        let mut session = Session::from_usb_for_test(Box::new(usb));
        session.caps.prop_list_supported = true;

        let items = session.list_directory_objects(1, 10, None).unwrap();
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].0, 101);
        assert_eq!(items[0].1.filename, "big.mkv");
        assert_eq!(items[0].1.size, five_gib);
        assert!(!items[0].1.is_dir());
        assert_eq!(items[1].0, 102);
        assert_eq!(items[1].1.filename, "docs");
        assert!(items[1].1.is_dir());
        assert_eq!(items[2].0, 103);
        assert_eq!(items[2].1.filename, "missing.txt");
        assert_eq!(items[2].1.size, 42);

        // Exactly 3 commands: GetObjectHandles, ONE GetObjectPropList, and ONE backfill GetObjectInfo(103).
        let ops = ops_seen.lock().unwrap();
        assert_eq!(ops.len(), 3);
        assert_eq!(ops[0].0, OP_GET_OBJECT_HANDLES);
        assert_eq!(
            ops[1],
            (OP_GET_OBJECT_PROP_LIST, vec![10, 0, 0xFFFF_FFFF, 0, 1])
        );
        assert_eq!(ops[2], (OP_GET_OBJECT_INFO, vec![103]));
    }

    #[test]
    fn list_directory_objects_latches_fallback_on_error_and_respects_quirk_devices() {
        assert!(has_broken_prop_list_quirk(
            Some((0x1949, 0x0004)),
            "Amazon",
            "Kindle"
        ));
        assert!(has_broken_prop_list_quirk(
            Some((0x057e, 0x2000)),
            "Nintendo",
            "Switch"
        ));
        assert!(has_broken_prop_list_quirk(
            Some((0x091e, 0x4b48)),
            "Garmin",
            "Fenix"
        ));
        assert!(!has_broken_prop_list_quirk(
            Some((0x18d1, 0x4ee1)),
            "Google",
            "Pixel 9"
        ));

        let make_pkt = |ctype: u16, code: u16, tx: u32, body: &[u8]| {
            let total = (HEADER_LEN + body.len()) as u32;
            let mut pkt = Vec::with_capacity(total as usize);
            pkt.extend_from_slice(&total.to_le_bytes());
            pkt.extend_from_slice(&ctype.to_le_bytes());
            pkt.extend_from_slice(&code.to_le_bytes());
            pkt.extend_from_slice(&tx.to_le_bytes());
            pkt.extend_from_slice(body);
            pkt
        };
        struct ScriptUsb(VecDeque<Vec<u8>>);
        impl UsbBulk for ScriptUsb {
            fn bulk_write(&mut self, data: &[u8], _timeout_ms: u32) -> Result<usize> {
                Ok(data.len())
            }
            fn bulk_read(&mut self, buf: &mut [u8], _timeout_ms: u32) -> Result<usize> {
                let Some(mut front) = self.0.pop_front() else {
                    return Ok(0);
                };
                let take = buf.len().min(front.len());
                buf[..take].copy_from_slice(&front[..take]);
                if take < front.len() {
                    self.0.push_front(front.split_off(take));
                }
                Ok(take)
            }
            fn max_packet_size(&self) -> usize {
                512
            }
            fn clear_halt(&mut self) {}
        }

        let mut handles = Vec::new();
        handles.extend_from_slice(&3u32.to_le_bytes());
        for h in [1u32, 2, 3] {
            handles.extend_from_slice(&h.to_le_bytes());
        }
        let info = |name: &str, parent: u32| {
            encode_object_info(
                1,
                FORMAT_UNDEFINED,
                10,
                parent,
                0,
                name,
                SystemTime::UNIX_EPOCH,
            )
            .unwrap()
        };

        // Root directory: GetObjectPropList returns RESP_OPERATION_NOT_SUPPORTED.
        // Should latch `root_prop_list_broken = true` while keeping `prop_list_supported = true`.
        let mut session = Session::from_usb_for_test(Box::new(ScriptUsb(VecDeque::from([
            // tx=2: GetObjectHandles(root)
            make_pkt(CONTAINER_DATA, OP_GET_OBJECT_HANDLES, 2, &handles),
            make_pkt(CONTAINER_RESPONSE, RESP_OK, 2, &[]),
            // tx=3: GetObjectPropList(0, ...) fails
            make_pkt(CONTAINER_RESPONSE, RESP_OPERATION_NOT_SUPPORTED, 3, &[]),
            // tx=4,5,6: fallback GetObjectInfo
            make_pkt(CONTAINER_DATA, OP_GET_OBJECT_INFO, 4, &info("a", 0)),
            make_pkt(CONTAINER_RESPONSE, RESP_OK, 4, &[]),
            make_pkt(CONTAINER_DATA, OP_GET_OBJECT_INFO, 5, &info("b", 0)),
            make_pkt(CONTAINER_RESPONSE, RESP_OK, 5, &[]),
            make_pkt(CONTAINER_DATA, OP_GET_OBJECT_INFO, 6, &info("c", 0)),
            make_pkt(CONTAINER_RESPONSE, RESP_OK, 6, &[]),
            // tx=7: Subdir GetObjectHandles(parent=50)
            make_pkt(CONTAINER_DATA, OP_GET_OBJECT_HANDLES, 7, &handles),
            make_pkt(CONTAINER_RESPONSE, RESP_OK, 7, &[]),
            // tx=8: Subdir GetObjectPropList returns error -> latches prop_list_supported = false
            make_pkt(CONTAINER_RESPONSE, RESP_GENERAL_ERROR, 8, &[]),
            // tx=9,10,11: fallback GetObjectInfo
            make_pkt(CONTAINER_DATA, OP_GET_OBJECT_INFO, 9, &info("x", 50)),
            make_pkt(CONTAINER_RESPONSE, RESP_OK, 9, &[]),
            make_pkt(CONTAINER_DATA, OP_GET_OBJECT_INFO, 10, &info("y", 50)),
            make_pkt(CONTAINER_RESPONSE, RESP_OK, 10, &[]),
            make_pkt(CONTAINER_DATA, OP_GET_OBJECT_INFO, 11, &info("z", 50)),
            make_pkt(CONTAINER_RESPONSE, RESP_OK, 11, &[]),
        ]))));
        session.caps.prop_list_supported = true;

        let root_items = session
            .list_directory_objects(1, ROOT_HANDLE, None)
            .unwrap();
        assert_eq!(root_items.len(), 3);
        assert!(session.caps.root_prop_list_broken);
        assert!(session.caps.prop_list_supported);

        let sub_items = session.list_directory_objects(1, 50, None).unwrap();
        assert_eq!(sub_items.len(), 3);
        assert!(!session.caps.prop_list_supported);
    }

    #[test]
    fn abort_transaction_sends_ptp_cancel_polls_status_and_resets_when_stuck() {
        use std::sync::{Arc, Mutex};

        #[derive(Clone, Debug, PartialEq, Eq)]
        struct CtrlCall {
            req_type: u8,
            req: u8,
            index: u16,
            payload: Vec<u8>,
        }
        struct CtrlMockUsb {
            iface: u16,
            calls: Arc<Mutex<Vec<CtrlCall>>>,
            status_replies: VecDeque<Result<Vec<u8>>>,
            halted: Arc<AtomicBool>,
        }
        impl UsbBulk for CtrlMockUsb {
            fn bulk_write(&mut self, data: &[u8], _timeout_ms: u32) -> Result<usize> {
                Ok(data.len())
            }
            fn bulk_read(&mut self, _buf: &mut [u8], _timeout_ms: u32) -> Result<usize> {
                Ok(0)
            }
            fn max_packet_size(&self) -> usize {
                512
            }
            fn clear_halt(&mut self) {
                self.halted.store(true, Relaxed);
            }
            fn interface_number(&self) -> u16 {
                self.iface
            }
            fn control_transfer(
                &mut self,
                request_type: u8,
                request: u8,
                _value: u16,
                index: u16,
                data: &mut [u8],
                _timeout_ms: u32,
            ) -> Result<usize> {
                self.calls.lock().unwrap().push(CtrlCall {
                    req_type: request_type,
                    req: request,
                    index,
                    payload: data.to_vec(),
                });
                if request == SICD_REQ_GET_DEVICE_STATUS {
                    let reply = self
                        .status_replies
                        .pop_front()
                        .unwrap_or_else(|| bail!("no status"))?;
                    let n = reply.len().min(data.len());
                    data[..n].copy_from_slice(&reply[..n]);
                    return Ok(n);
                }
                Ok(data.len())
            }
        }

        // Case A: Cancel succeeds -> GetDeviceStatus returns BUSY then OK -> NO Reset needed.
        let calls_a = Arc::new(Mutex::new(Vec::new()));
        let halted_a = Arc::new(AtomicBool::new(false));
        let busy_reply = [
            4,
            0,
            (RESP_DEVICE_BUSY & 0xFF) as u8,
            (RESP_DEVICE_BUSY >> 8) as u8,
        ];
        let ok_reply = [4, 0, (RESP_OK & 0xFF) as u8, (RESP_OK >> 8) as u8];
        let mut s_a = Session::from_usb_for_test(Box::new(CtrlMockUsb {
            iface: 2,
            calls: calls_a.clone(),
            status_replies: VecDeque::from([Ok(busy_reply.to_vec()), Ok(ok_reply.to_vec())]),
            halted: halted_a.clone(),
        }));
        s_a.session_open = true;
        s_a.abort_transaction(0x1122_3344);
        assert!(!s_a.session_open);
        assert!(halted_a.load(Relaxed));
        let log_a = calls_a.lock().unwrap();
        assert_eq!(log_a.len(), 3); // Cancel + 2x GetDeviceStatus, no Reset
        assert_eq!(log_a[0].req_type, 0x21);
        assert_eq!(log_a[0].req, SICD_REQ_CANCEL);
        assert_eq!(log_a[0].index, 2);
        assert_eq!(log_a[0].payload, vec![0x01, 0x40, 0x44, 0x33, 0x22, 0x11]);
        assert_eq!(log_a[1].req, SICD_REQ_GET_DEVICE_STATUS);
        assert_eq!(log_a[2].req, SICD_REQ_GET_DEVICE_STATUS);

        // Case B: GetDeviceStatus errors -> falls back to Device Reset (0x21/0x66).
        let calls_b = Arc::new(Mutex::new(Vec::new()));
        let halted_b = Arc::new(AtomicBool::new(false));
        let mut s_b = Session::from_usb_for_test(Box::new(CtrlMockUsb {
            iface: 1,
            calls: calls_b.clone(),
            status_replies: VecDeque::from([Err(anyhow::anyhow!("stall"))]),
            halted: halted_b.clone(),
        }));
        s_b.abort_transaction(7);
        assert!(halted_b.load(Relaxed));
        let log_b = calls_b.lock().unwrap();
        assert_eq!(log_b.len(), 3); // Cancel + GetDeviceStatus(err) + Reset
        assert_eq!(log_b[2].req_type, 0x21);
        assert_eq!(log_b[2].req, SICD_REQ_RESET);
        assert_eq!(log_b[2].index, 1);
    }

    #[test]
    fn zero_byte_get_object_accepts_immediate_resp_ok_without_data_container() {
        let make_hdr = |ctype: u16, code: u16, tx: u32| {
            let mut b = Vec::with_capacity(12);
            b.extend_from_slice(&12u32.to_le_bytes());
            b.extend_from_slice(&ctype.to_le_bytes());
            b.extend_from_slice(&code.to_le_bytes());
            b.extend_from_slice(&tx.to_le_bytes());
            b
        };
        struct ScriptUsb(VecDeque<Vec<u8>>);
        impl UsbBulk for ScriptUsb {
            fn bulk_write(&mut self, data: &[u8], _timeout_ms: u32) -> Result<usize> {
                Ok(data.len())
            }
            fn bulk_read(&mut self, buf: &mut [u8], _timeout_ms: u32) -> Result<usize> {
                let Some(pkt) = self.0.pop_front() else {
                    return Ok(0);
                };
                let n = pkt.len().min(buf.len());
                buf[..n].copy_from_slice(&pkt[..n]);
                Ok(n)
            }
            fn max_packet_size(&self) -> usize {
                512
            }
            fn clear_halt(&mut self) {}
        }

        let mut session = Session::from_usb_for_test(Box::new(ScriptUsb(VecDeque::from([
            make_hdr(CONTAINER_RESPONSE, RESP_OK, 2),
            make_hdr(CONTAINER_RESPONSE, RESP_OK, 3),
        ]))));
        let cancel = AtomicBool::new(false);
        let mut out = Vec::new();
        assert_eq!(
            session
                .get_object_to_writer(10, Some(0), &mut out, &cancel)
                .unwrap(),
            0
        );
        assert!(out.is_empty());
        // If caller expected non-zero bytes, immediate RESP_OK without DATA must fail!
        assert!(
            session
                .get_object_to_writer(11, Some(10), &mut out, &cancel)
                .is_err()
        );
    }

    #[test]
    fn send_object_prop_list_retries_without_date_modified_and_latches() {
        use std::sync::{Arc, Mutex};
        let make_resp = |code: u16, tx: u32, params: &[u32]| {
            let total = (HEADER_LEN + params.len() * 4) as u32;
            let mut b = Vec::with_capacity(total as usize);
            b.extend_from_slice(&total.to_le_bytes());
            b.extend_from_slice(&CONTAINER_RESPONSE.to_le_bytes());
            b.extend_from_slice(&code.to_le_bytes());
            b.extend_from_slice(&tx.to_le_bytes());
            for &p in params {
                b.extend_from_slice(&p.to_le_bytes());
            }
            b
        };
        struct PropListMockUsb {
            prop_counts: Arc<Mutex<Vec<u32>>>,
            rx: VecDeque<Vec<u8>>,
        }
        impl UsbBulk for PropListMockUsb {
            fn bulk_write(&mut self, data: &[u8], _timeout_ms: u32) -> Result<usize> {
                if data.len() >= HEADER_LEN + 4 {
                    let ctype = u16::from_le_bytes([data[4], data[5]]);
                    let code = u16::from_le_bytes([data[6], data[7]]);
                    if ctype == CONTAINER_DATA && code == OP_SEND_OBJECT_PROP_LIST {
                        let count = u32::from_le_bytes(data[12..16].try_into().unwrap());
                        self.prop_counts.lock().unwrap().push(count);
                    }
                }
                Ok(data.len())
            }
            fn bulk_read(&mut self, buf: &mut [u8], _timeout_ms: u32) -> Result<usize> {
                let Some(pkt) = self.rx.pop_front() else {
                    return Ok(0);
                };
                let n = pkt.len().min(buf.len());
                buf[..n].copy_from_slice(&pkt[..n]);
                Ok(n)
            }
            fn max_packet_size(&self) -> usize {
                512
            }
            fn clear_halt(&mut self) {}
        }

        let prop_counts = Arc::new(Mutex::new(Vec::new()));
        let mut session = Session::from_usb_for_test(Box::new(PropListMockUsb {
            prop_counts: prop_counts.clone(),
            rx: VecDeque::from([
                // tx=2: SendObjectPropList with DateModified rejected
                make_resp(RESP_INVALID_OBJECT_PROP_CODE, 2, &[]),
                // tx=3: retry SendObjectPropList without DateModified succeeds -> handle 77
                make_resp(RESP_OK, 3, &[1, 10, 77]),
            ]),
        }));
        let cancel = AtomicBool::new(false);
        let counter = AtomicU64::new(0);
        // Empty reader triggers premature EOF right after SendObjectPropList succeeds,
        // without needing to stream 4 GiB in a unit test!
        let mut empty_src: &[u8] = &[];
        let err = session
            .send_object(
                1,
                10,
                "huge.iso",
                MAX_PTP32_SEND_SIZE + 1024,
                SystemTime::UNIX_EPOCH,
                &mut empty_src,
                &cancel,
                &counter,
            )
            .unwrap_err();
        assert!(err.to_string().contains("提前结束"));
        assert!(session.caps.send_prop_list_no_date);
        assert_eq!(*prop_counts.lock().unwrap(), vec![2, 1]);
    }

    #[test]
    fn device_busy_response_retries_automatically_and_align_bulk_in_len_is_mps_aligned() {
        let make_pkt = |ctype: u16, code: u16, tx: u32, body: &[u8]| {
            let total = (HEADER_LEN + body.len()) as u32;
            let mut pkt = Vec::with_capacity(total as usize);
            pkt.extend_from_slice(&total.to_le_bytes());
            pkt.extend_from_slice(&ctype.to_le_bytes());
            pkt.extend_from_slice(&code.to_le_bytes());
            pkt.extend_from_slice(&tx.to_le_bytes());
            pkt.extend_from_slice(body);
            pkt
        };
        struct BusyUsb(VecDeque<Vec<u8>>);
        impl UsbBulk for BusyUsb {
            fn bulk_write(&mut self, data: &[u8], _timeout_ms: u32) -> Result<usize> {
                Ok(data.len())
            }
            fn bulk_read(&mut self, buf: &mut [u8], _timeout_ms: u32) -> Result<usize> {
                let Some(pkt) = self.0.pop_front() else {
                    return Ok(0);
                };
                let n = pkt.len().min(buf.len());
                buf[..n].copy_from_slice(&pkt[..n]);
                Ok(n)
            }
            fn max_packet_size(&self) -> usize {
                512
            }
            fn clear_halt(&mut self) {}
        }

        let mut ids_body = Vec::new();
        ids_body.extend_from_slice(&1u32.to_le_bytes());
        ids_body.extend_from_slice(&0x0001_0001u32.to_le_bytes());

        let mut session = Session::from_usb_for_test(Box::new(BusyUsb(VecDeque::from([
            // delete_object: tx=2 BUSY -> tx=3 OK
            make_pkt(CONTAINER_RESPONSE, RESP_DEVICE_BUSY, 2, &[]),
            make_pkt(CONTAINER_RESPONSE, RESP_OK, 3, &[]),
            // get_storage_ids: tx=4 BUSY -> tx=5 DATA + OK
            make_pkt(CONTAINER_RESPONSE, RESP_DEVICE_BUSY, 4, &[]),
            make_pkt(CONTAINER_DATA, OP_GET_STORAGE_IDS, 5, &ids_body),
            make_pkt(CONTAINER_RESPONSE, RESP_OK, 5, &[]),
        ]))));

        session.delete_object(42).unwrap();
        assert_eq!(session.get_storage_ids().unwrap(), vec![0x0001_0001]);

        for mps in [64usize, 512, 1024, 1000] {
            for want in [1u64, 100, 512, 1000, 20_000, 500_000] {
                let aligned = align_bulk_in_len(want, mps, CHUNK_SIZE);
                assert_eq!(aligned % mps, 0);
                assert!(aligned <= CHUNK_SIZE);
                assert!(aligned >= mps);
            }
        }
    }
}
