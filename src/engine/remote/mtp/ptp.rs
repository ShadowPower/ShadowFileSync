//! Pure-Rust PTP / MTP 1.1 wire protocol engine (ISO 15740 + Microsoft MTP 1.1).
//!
//! Operates over any `UsbBulk` transport with zero C library dependencies.
//! Supports 64-bit object sizes (>4 GiB), USB bulk ZLP termination, streaming
//! upload/download with cooperative cancellation and single-pass XXH3 hashing.
use super::*;
use chrono::{NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Utc};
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

// Standard Object Formats & Association Types
pub(super) const FORMAT_UNDEFINED: u16 = 0x3000;
pub(super) const FORMAT_ASSOCIATION: u16 = 0x3001;
const ASSOC_GENERIC_FOLDER: u16 = 0x0001;

// MTP Property Codes
const PROP_DEVICE_FRIENDLY_NAME: u16 = 0xD402;
const PROP_OBJECT_SIZE: u16 = 0xDC04;
const PROP_OBJECT_FILE_NAME: u16 = 0xDC07;

pub(super) const ROOT_HANDLE: u32 = 0xFFFF_FFFF;
const HEADER_LEN: usize = 12;
const DEFAULT_TIMEOUT_MS: u32 = 30_000;
const CHUNK_SIZE: usize = 16 * 1024;

pub(super) trait UsbBulk: Send {
    fn bulk_write(&mut self, data: &[u8], timeout_ms: u32) -> Result<usize>;
    fn bulk_read(&mut self, buf: &mut [u8], timeout_ms: u32) -> Result<usize>;
    fn max_packet_size(&self) -> usize;
    fn clear_halt(&mut self);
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

pub(super) struct Session {
    usb: Box<dyn UsbBulk>,
    tx_id: u32,
    session_open: bool,
    timeout_ms: u32,
}

impl Drop for Session {
    fn drop(&mut self) {
        if self.session_open {
            let _ = self.close_session();
        }
    }
}

impl Session {
    pub fn open(usb: Box<dyn UsbBulk>) -> Result<Self> {
        let mut s = Self {
            usb,
            tx_id: 0,
            session_open: false,
            timeout_ms: DEFAULT_TIMEOUT_MS,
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

    fn write_all_usb(&mut self, mut data: &[u8]) -> Result<()> {
        while !data.is_empty() {
            let n = self.usb.bulk_write(data, self.timeout_ms)?;
            ensure!(n > 0, "USB Bulk 写入返回 0 字节");
            data = &data[n..];
        }
        Ok(())
    }

    fn maybe_send_zlp(&mut self, total_bytes: u64) -> Result<()> {
        let mps = self.usb.max_packet_size().max(64) as u64;
        if total_bytes > 0 && total_bytes.is_multiple_of(mps) {
            let _ = self.usb.bulk_write(&[], self.timeout_ms);
        }
        Ok(())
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

    fn read_container_packet(&mut self) -> Result<(u32, u16, u16, u32, Vec<u8>)> {
        let mut buf = vec![0u8; CHUNK_SIZE];
        let mut got = 0usize;
        let mut skipped_zlp = false;
        while got < HEADER_LEN {
            let n = self.usb.bulk_read(&mut buf[got..], self.timeout_ms)?;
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
        mut payload: Vec<u8>,
        max_bytes: usize,
    ) -> Result<Vec<u8>> {
        if total_len == u32::MAX {
            // Streaming container: a Bulk IN URB completes early on short packet or ZLP,
            // so only continue reading when the previous read filled the entire CHUNK_SIZE.
            let first_len = HEADER_LEN + payload.len();
            if first_len == CHUNK_SIZE {
                let mut chunk = vec![0u8; CHUNK_SIZE];
                loop {
                    let n = self.usb.bulk_read(&mut chunk, self.timeout_ms)?;
                    if n == 0 {
                        break;
                    }
                    ensure!(
                        payload.len() + n <= max_bytes,
                        "MTP 响应数据包超过上限（{max_bytes} 字节）"
                    );
                    payload.extend_from_slice(&chunk[..n]);
                    if n < CHUNK_SIZE {
                        break;
                    }
                }
            }
            return Ok(payload);
        }
        let want = (total_len as usize).saturating_sub(HEADER_LEN);
        ensure!(
            want <= max_bytes,
            "MTP 响应数据包超过上限（{max_bytes} 字节）"
        );
        if payload.len() > want {
            payload.truncate(want);
            return Ok(payload);
        }
        payload.reserve(want - payload.len());
        let mut chunk = vec![0u8; CHUNK_SIZE];
        while payload.len() < want {
            let rem = want - payload.len();
            let ask = rem.min(chunk.len());
            let n = self.usb.bulk_read(&mut chunk[..ask], self.timeout_ms)?;
            ensure!(n > 0, "MTP 数据包传输中断");
            payload.extend_from_slice(&chunk[..n]);
        }
        // Consume ZLP if exact multiple of max packet size? Most responders either
        // send exact length or ZLP; reading next container handles any empty packet.
        Ok(payload)
    }

    fn read_response(&mut self, expected_tx: u32) -> Result<Response> {
        let (total_len, ctype, code, tx_id, first) = self.read_container_packet()?;
        if ctype == CONTAINER_RESPONSE {
            let payload = self.finish_container(total_len, first, 4096)?;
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
        let tx = self.next_tx();
        let resp = self.command_only_raw(opcode, params, tx)?;
        ensure!(
            resp.code == RESP_OK,
            "MTP 操作 0x{opcode:04x} 失败：{}",
            response_name(resp.code)
        );
        Ok(resp)
    }

    fn command_get_data(&mut self, opcode: u16, params: &[u32]) -> Result<Vec<u8>> {
        let tx = self.next_tx();
        self.send_command(opcode, params, tx)?;
        let (total_len, ctype, code, rx_tx, first) = self.read_container_packet()?;
        if ctype == CONTAINER_RESPONSE {
            let _ = self.finish_container(total_len, first, 4096)?;
            bail!("MTP 操作 0x{opcode:04x} 失败：{}", response_name(code));
        }
        ensure!(
            ctype == CONTAINER_DATA,
            "期望 MTP Data 容器，收到类型 0x{ctype:04x}"
        );
        ensure!(rx_tx == tx, "MTP 数据事务编号不匹配");
        let data = self.finish_container(total_len, first, 64 * 1024 * 1024)?;
        let resp = self.read_response(tx)?;
        ensure!(
            resp.code == RESP_OK,
            "MTP 操作 0x{opcode:04x} 失败：{}",
            response_name(resp.code)
        );
        Ok(data)
    }

    fn command_send_data(
        &mut self,
        opcode: u16,
        params: &[u32],
        payload: &[u8],
    ) -> Result<Response> {
        let tx = self.next_tx();
        self.send_command(opcode, params, tx)?;
        self.send_data_bytes(opcode, tx, payload)?;
        let resp = self.read_response(tx)?;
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
        let _operations = r.u16_array()?;
        let _events = r.u16_array()?;
        let _device_props = r.u16_array()?;
        let _capture_formats = r.u16_array()?;
        let _image_formats = r.u16_array()?;
        let _manufacturer = r.ptp_string()?;
        let model = r.ptp_string()?;
        let _version = r.ptp_string()?;
        let serial = r.ptp_string().unwrap_or_default();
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
        Reader::new(&data).u32_array()
    }

    pub fn get_object_info(&mut self, handle: u32) -> Result<ObjectInfoData> {
        let data = self.command_get_data(OP_GET_OBJECT_INFO, &[handle])?;
        let mut r = Reader::new(&data);
        let _storage_id = r.u32()?;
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
        let _parent = r.u32()?;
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

    pub fn get_object_to_writer(
        &mut self,
        handle: u32,
        dst: &mut dyn Write,
        cancel: &AtomicBool,
    ) -> Result<u64> {
        let tx = self.next_tx();
        self.send_command(OP_GET_OBJECT, &[handle], tx)?;
        let (total_len, ctype, code, rx_tx, first) = self.read_container_packet()?;
        if ctype == CONTAINER_RESPONSE {
            let _ = self.finish_container(total_len, first, 4096)?;
            bail!("读取 MTP 文件失败：{}", response_name(code));
        }
        ensure!(ctype == CONTAINER_DATA && rx_tx == tx, "MTP 文件数据头无效");
        let mut written = 0u64;
        if total_len == u32::MAX {
            let first_len = HEADER_LEN + first.len();
            dst.write_all(&first)?;
            written += first.len() as u64;
            if first_len == CHUNK_SIZE {
                let mut chunk = vec![0u8; CHUNK_SIZE];
                loop {
                    if cancel.load(Relaxed) {
                        self.usb.clear_halt();
                        bail!("操作已取消");
                    }
                    let n = self.usb.bulk_read(&mut chunk, self.timeout_ms)?;
                    if n == 0 {
                        break;
                    }
                    dst.write_all(&chunk[..n])?;
                    written += n as u64;
                    if n < CHUNK_SIZE {
                        break;
                    }
                }
            }
        } else {
            let want = (total_len as u64).saturating_sub(HEADER_LEN as u64);
            let initial = (first.len() as u64).min(want) as usize;
            dst.write_all(&first[..initial])?;
            written += initial as u64;
            let mut chunk = vec![0u8; CHUNK_SIZE];
            while written < want {
                if cancel.load(Relaxed) {
                    self.usb.clear_halt();
                    bail!("操作已取消");
                }
                let ask = (want - written).min(chunk.len() as u64) as usize;
                let n = self.usb.bulk_read(&mut chunk[..ask], self.timeout_ms)?;
                ensure!(n > 0, "MTP 文件下载中断");
                dst.write_all(&chunk[..n])?;
                written += n as u64;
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
        let new_handle = resp.params.get(2).copied().unwrap_or(0);

        let tx = self.next_tx();
        self.send_command(OP_SEND_OBJECT, &[], tx)?;
        let header_len = u32::try_from(size.saturating_add(HEADER_LEN as u64)).unwrap_or(u32::MAX);
        let mut header = [0u8; HEADER_LEN];
        header[0..4].copy_from_slice(&header_len.to_le_bytes());
        header[4..6].copy_from_slice(&CONTAINER_DATA.to_le_bytes());
        header[6..8].copy_from_slice(&OP_SEND_OBJECT.to_le_bytes());
        header[8..12].copy_from_slice(&tx.to_le_bytes());

        let mut buf = vec![0u8; CHUNK_SIZE];
        buf[..HEADER_LEN].copy_from_slice(&header);
        let mut first_fill = HEADER_LEN;
        let mut sent = 0u64;
        let mut hasher = twox_hash::XxHash3_128::default();

        // Fill the first packet with header + initial file bytes
        while first_fill < buf.len() && sent < size {
            if cancel.load(Relaxed) {
                self.usb.clear_halt();
                bail!("操作已取消");
            }
            let ask = (size - sent).min((buf.len() - first_fill) as u64) as usize;
            let n = src.read(&mut buf[first_fill..first_fill + ask])?;
            if n == 0 {
                break;
            }
            hasher.write(&buf[first_fill..first_fill + n]);
            first_fill += n;
            sent += n as u64;
            counter.fetch_add(n as u64, Relaxed);
        }
        self.write_all_usb(&buf[..first_fill])?;

        while sent < size {
            let want = (size - sent).min(buf.len() as u64) as usize;
            let mut filled = 0usize;
            while filled < want {
                if cancel.load(Relaxed) {
                    self.usb.clear_halt();
                    bail!("操作已取消");
                }
                let n = src.read(&mut buf[filled..want])?;
                if n == 0 {
                    break;
                }
                hasher.write(&buf[filled..filled + n]);
                filled += n;
                sent += n as u64;
                counter.fetch_add(n as u64, Relaxed);
            }
            if filled < want {
                break;
            }
            self.write_all_usb(&buf[..filled])?;
        }
        if sent < size {
            self.usb.clear_halt();
            bail!("上传源文件提前结束（预期 {size} 字节，实际读取 {sent} 字节）");
        }
        self.maybe_send_zlp(sent.saturating_add(HEADER_LEN as u64))?;
        let send_resp = self.read_response(tx)?;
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
        ensure!(handle != 0, "MTP 设备未返回新目录句柄");
        Ok(handle)
    }

    pub fn delete_object(&mut self, handle: u32) -> Result<()> {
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
        ensure!(len <= 4_000_000, "MTP u32 数组长度越界");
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
    dt.format("%Y%m%dT%H%M%S").to_string()
}

fn parse_ptp_datetime(raw: &str) -> Option<SystemTime> {
    // Format: YYYYMMDDTHHMMSS[.s][Z|+HHMM|-HHMM]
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
    let offset_secs = match tz_tail.as_bytes() {
        b"" | b"Z" | b"z" => 0,
        [sign @ (b'+' | b'-'), digits @ ..]
            if digits.len() == 4 && digits.iter().all(u8::is_ascii_digit) =>
        {
            let th: i64 = tz_tail[1..3].parse().ok()?;
            let tm: i64 = tz_tail[3..5].parse().ok()?;
            if th >= 24 || tm >= 60 {
                return None;
            }
            let seconds = th * 3600 + tm * 60;
            if *sign == b'-' { -seconds } else { seconds }
        }
        _ => return None,
    };
    let utc = Utc.from_utc_datetime(&ndt).timestamp() - offset_secs;
    if utc >= 0 {
        Some(SystemTime::UNIX_EPOCH + Duration::from_secs(utc as u64))
    } else {
        SystemTime::UNIX_EPOCH.checked_sub(Duration::from_secs(utc.unsigned_abs()))
    }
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
    use std::collections::{HashMap, VecDeque};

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
                    self.push_ok(tx, &[params[0], parent, id]);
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
        let n = s.get_object_to_writer(11, &mut out, &cancel).unwrap();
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
        s.get_object_to_writer(uploaded, &mut readback, &cancel)
            .unwrap();
        assert_eq!(readback, payload);
        s.delete_object(uploaded).unwrap();
        assert!(!s.get_object_handles(st.id, 10).unwrap().contains(&uploaded));
    }

    #[test]
    fn ptp_datetime_parser_handles_utc_fraction_and_offsets() {
        let t1 = parse_ptp_datetime("20260102T030405").unwrap();
        assert_eq!(
            t1.duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs(),
            Utc.with_ymd_and_hms(2026, 1, 2, 3, 4, 5)
                .unwrap()
                .timestamp() as u64
        );
        let t2 = parse_ptp_datetime("20260102T110405.5+0800").unwrap();
        assert_eq!(t1, t2);
        assert_eq!(parse_ptp_datetime("20260101T220405-0500"), Some(t1));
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
        s.get_object_to_writer(handle, &mut readback, &cancel)
            .unwrap();
        assert_eq!(readback, payload);
    }
}
