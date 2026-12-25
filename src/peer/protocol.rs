//! Binary wire framing and RPC message definitions for ShadowFileSync Peer-to-Peer protocol v1.
//! Hot-path payloads (ScanChunk, SmallFile, FileAck, HashChunk, FileDataChunk, DeltaPatch)
//! use compact binary encoding + optional LZ4 compression to eliminate per-file RTT and JSON overhead.
use super::identity::{AccessScope, PeerOs};
use super::lz4;
use crate::model::{Deletion, Filters, LinkMode, Style};
use crate::storage::Medium;
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};

pub const PROTOCOL_VERSION: u8 = 1;
pub const FRAME_MAGIC: u8 = 0x53; // 'S'
pub const HEADER_LEN: usize = 12;
pub const MAX_FRAME_LEN: usize = 16 * 1024 * 1024; // 16 MiB wire cap
pub const MAX_UNCOMPRESSED_LEN: usize = 32 * 1024 * 1024; // 32 MiB decompressed cap

pub const FLAG_LZ4: u16 = 0x0001;
pub const FLAG_EOS: u16 = 0x0002;
pub const FLAG_ERROR: u16 = 0x0004;
/// Signals receiver to truncate staged file to offset 0 instead of resuming.
pub const FLAG_RESET_OFFSET: u16 = 0x0008;
pub const FLAG_CHECK_NAMES: u16 = 0x0010;

// Capabilities bitmask exchanged in Hello/HelloAck.
pub const CAP_FAST_SCAN: u32 = 1 << 0;
pub const CAP_REMOTE_HASH: u32 = 1 << 2;
pub const CAP_REMOTE_TRASH: u32 = 1 << 3;
pub const CAP_DELTA_SYNC: u32 = 1 << 4;
pub const CAP_FS_WATCH: u32 = 1 << 5;
pub const CAP_LZ4: u32 = 1 << 6;
/// Independent file records and asynchronous publication receipts.
/// Use a distinct bit because earlier v1 builds advertised bits 0 through 8.
pub const CAP_FILE_STREAM: u32 = 1 << 9;
/// Limit indexed names and receipt metadata per stream, independently of data size.
pub const MAX_STREAM_METADATA: usize = 2 * 1024 * 1024;
pub const MAX_VALIDATE_ITEMS: usize = 32768;

pub const ALL_CAPABILITIES: u32 = CAP_FAST_SCAN
    | CAP_FILE_STREAM
    | CAP_REMOTE_HASH
    | CAP_REMOTE_TRASH
    | CAP_DELTA_SYNC
    | CAP_FS_WATCH
    | CAP_LZ4;

pub fn check_protocol(version: u8, capabilities: u32) -> Result<()> {
    ensure!(
        version == PROTOCOL_VERSION,
        "联机协议版本不一致，请将两台设备更新至相同版本（本机 v{PROTOCOL_VERSION}，对端 v{version}）"
    );
    ensure!(
        capabilities & CAP_FILE_STREAM == CAP_FILE_STREAM,
        "联机传输格式不一致，请在两台设备上重新下载并安装最新版本"
    );
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum MsgType {
    Hello = 1,
    HelloAck = 2,
    PairRequest = 3,
    PairDecision = 4,
    DataAuth = 5,
    DataAuthAck = 6,

    Ping = 10,
    Pong = 11,
    Cancel = 12,
    StatusEvent = 13,
    Disconnect = 14,

    GetRoots = 20,
    GetRootsResp = 21,
    ListDir = 22,
    ListDirResp = 23,
    Mkdir = 24,
    MkdirResp = 25,

    ProbeRoot = 30,
    ProbeRootResp = 31,
    ScanTree = 32,
    ScanChunk = 33,
    BatchHash = 34,
    HashChunk = 35,
    ReadRecord = 36,
    ReadRecordResp = 37,

    AcquireLock = 40,
    AcquireLockResp = 41,
    ReleaseLock = 42,
    BatchValidate = 43,
    BatchValidateResp = 44,
    BatchMkdir = 45,
    BatchMkdirResp = 46,
    BatchMove = 47,
    BatchMoveResp = 48,
    BatchDelete = 49,
    BatchDeleteResp = 50,
    FlushVolumes = 51,
    FlushVolumesResp = 52,
    StatPath = 53,
    StatPathResp = 54,
    CheckNames = 55,
    CheckNamesResp = 56,

    StreamPutInit = 60,
    SmallFile = 61,
    FileAck = 62,
    StreamGetInit = 63,
    PutFileInit = 64,
    PutFileInitResp = 65,
    FileDataChunk = 66,
    PutFileFinish = 67,
    GetFileInit = 68,
    GetFileInitResp = 69,
    DeltaSigReq = 70,
    DeltaSigResp = 71,
    DeltaPatchFrame = 72,
    PutFileFinishResp = 73,
    DataAck = 74,
    StreamRelease = 75,

    WatchStart = 80,
    WatchEvent = 81,
    WatchStop = 82,
}

impl MsgType {
    pub fn from_u8(v: u8) -> Result<Self> {
        Ok(match v {
            1 => Self::Hello,
            2 => Self::HelloAck,
            3 => Self::PairRequest,
            4 => Self::PairDecision,
            5 => Self::DataAuth,
            6 => Self::DataAuthAck,
            10 => Self::Ping,
            11 => Self::Pong,
            12 => Self::Cancel,
            13 => Self::StatusEvent,
            14 => Self::Disconnect,
            20 => Self::GetRoots,
            21 => Self::GetRootsResp,
            22 => Self::ListDir,
            23 => Self::ListDirResp,
            24 => Self::Mkdir,
            25 => Self::MkdirResp,
            30 => Self::ProbeRoot,
            31 => Self::ProbeRootResp,
            32 => Self::ScanTree,
            33 => Self::ScanChunk,
            34 => Self::BatchHash,
            35 => Self::HashChunk,
            36 => Self::ReadRecord,
            37 => Self::ReadRecordResp,
            40 => Self::AcquireLock,
            41 => Self::AcquireLockResp,
            42 => Self::ReleaseLock,
            43 => Self::BatchValidate,
            44 => Self::BatchValidateResp,
            45 => Self::BatchMkdir,
            46 => Self::BatchMkdirResp,
            47 => Self::BatchMove,
            48 => Self::BatchMoveResp,
            49 => Self::BatchDelete,
            50 => Self::BatchDeleteResp,
            51 => Self::FlushVolumes,
            52 => Self::FlushVolumesResp,
            53 => Self::StatPath,
            54 => Self::StatPathResp,
            55 => Self::CheckNames,
            56 => Self::CheckNamesResp,
            60 => Self::StreamPutInit,
            61 => Self::SmallFile,
            62 => Self::FileAck,
            63 => Self::StreamGetInit,
            64 => Self::PutFileInit,
            65 => Self::PutFileInitResp,
            66 => Self::FileDataChunk,
            67 => Self::PutFileFinish,
            68 => Self::GetFileInit,
            69 => Self::GetFileInitResp,
            70 => Self::DeltaSigReq,
            71 => Self::DeltaSigResp,
            72 => Self::DeltaPatchFrame,
            73 => Self::PutFileFinishResp,
            74 => Self::DataAck,
            75 => Self::StreamRelease,
            80 => Self::WatchStart,
            81 => Self::WatchEvent,
            82 => Self::WatchStop,
            other => bail!("未知联机消息类型：{other}"),
        })
    }
}

#[derive(Clone, Debug)]
pub struct Frame {
    pub msg_type: MsgType,
    pub flags: u16,
    pub stream_id: u32,
    pub payload: Vec<u8>,
}

impl Frame {
    pub fn is_eos(&self) -> bool {
        self.flags & FLAG_EOS != 0
    }
    pub fn is_error(&self) -> bool {
        self.flags & FLAG_ERROR != 0
    }
    pub fn json<T: Serialize>(msg_type: MsgType, stream_id: u32, value: &T) -> Result<Self> {
        Ok(Self {
            msg_type,
            flags: 0,
            stream_id,
            payload: serde_json::to_vec(value)?,
        })
    }
    pub fn error(
        msg_type: MsgType,
        stream_id: u32,
        code: &str,
        message: impl Into<String>,
    ) -> Self {
        let err = ErrorPayload {
            code: code.to_owned(),
            message: message.into(),
        };
        Self {
            msg_type,
            flags: FLAG_ERROR | FLAG_EOS,
            stream_id,
            payload: serde_json::to_vec(&err).unwrap_or_default(),
        }
    }
    pub fn decode_json<T: for<'de> Deserialize<'de>>(&self) -> Result<T> {
        if self.is_error() {
            let err: ErrorPayload = serde_json::from_slice(&self.payload).unwrap_or(ErrorPayload {
                code: "ERR_REMOTE".into(),
                message: String::from_utf8_lossy(&self.payload).into_owned(),
            });
            bail!("{} ({})", err.message, err.code);
        }
        serde_json::from_slice(&self.payload).context("解析联机响应 JSON 失败")
    }
    pub fn check_error(&self) -> Result<()> {
        if self.is_error() {
            let err: ErrorPayload = serde_json::from_slice(&self.payload).unwrap_or(ErrorPayload {
                code: "ERR_REMOTE".into(),
                message: String::from_utf8_lossy(&self.payload).into_owned(),
            });
            bail!("{} ({})", err.message, err.code);
        }
        Ok(())
    }
}

/// Process counters for isolated, single-test loopback benchmarks, including
/// framing in both directions after compression, excluding TLS and TCP.
#[cfg(test)]
pub mod traffic {
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    static COUNTS: [AtomicU64; 256] = [const { AtomicU64::new(0) }; 256];
    static BYTES: AtomicU64 = AtomicU64::new(0);

    pub(super) fn record(kind: super::MsgType, bytes: usize) {
        COUNTS[kind as usize].fetch_add(1, Relaxed);
        BYTES.fetch_add(bytes as u64, Relaxed);
    }

    pub fn take() -> (u64, u64, Vec<(super::MsgType, u64)>) {
        let counts: Vec<_> = COUNTS
            .iter()
            .enumerate()
            .filter_map(|(i, c)| {
                let n = c.swap(0, Relaxed);
                (n > 0).then(|| (super::MsgType::from_u8(i as u8).unwrap(), n))
            })
            .collect();
        (
            counts.iter().map(|(_, n)| n).sum(),
            BYTES.swap(0, Relaxed),
            counts,
        )
    }
}

pub fn write_frame(w: &mut impl Write, frame: &Frame, allow_lz4: bool) -> Result<()> {
    write_payload(
        w,
        frame.msg_type,
        frame.flags,
        frame.stream_id,
        &frame.payload,
        allow_lz4,
    )
}

/// File streams can reuse their read buffer even when a chunk is incompressible.
pub fn write_payload(
    w: &mut impl Write,
    msg_type: MsgType,
    flags: u16,
    stream_id: u32,
    payload: &[u8],
    allow_lz4: bool,
) -> Result<()> {
    queue_payload(w, msg_type, flags, stream_id, payload, allow_lz4)?;
    w.flush()?;
    Ok(())
}

/// Append one independently decodable frame to a buffered stream. Callers
/// must flush before waiting for input, credit or the end of the stream.
pub(super) fn queue_payload(
    w: &mut impl Write,
    msg_type: MsgType,
    mut flags: u16,
    stream_id: u32,
    payload: &[u8],
    allow_lz4: bool,
) -> Result<()> {
    ensure!(
        payload.len() <= MAX_UNCOMPRESSED_LEN,
        "联机数据帧解压前长度超出 32 MiB 上限（{} 字节）",
        payload.len()
    );
    flags &= !FLAG_LZ4;
    let compressed = if allow_lz4 {
        lz4::compress_prefixed_if_smaller(payload, HEADER_LEN + 4)
    } else {
        None
    };
    let wire_len = if let Some(buf) = &compressed {
        flags |= FLAG_LZ4;
        buf.len() - HEADER_LEN
    } else {
        payload.len()
    };
    ensure!(
        wire_len <= MAX_FRAME_LEN,
        "联机数据帧超出 16 MiB 上限（{wire_len} 字节）"
    );

    let mut hdr = [0u8; HEADER_LEN];
    hdr[0] = FRAME_MAGIC;
    hdr[1] = msg_type as u8;
    hdr[2..4].copy_from_slice(&flags.to_le_bytes());
    hdr[4..8].copy_from_slice(&stream_id.to_le_bytes());
    hdr[8..12].copy_from_slice(&(wire_len as u32).to_le_bytes());
    #[cfg(test)]
    traffic::record(msg_type, HEADER_LEN + wire_len);
    // A separate tiny header write would cause rustls to send another record.
    if let Some(mut buf) = compressed {
        buf[..HEADER_LEN].copy_from_slice(&hdr);
        buf[HEADER_LEN..HEADER_LEN + 4].copy_from_slice(&(payload.len() as u32).to_le_bytes());
        w.write_all(&buf)?;
    } else if wire_len <= 2048 {
        let mut buf = [0; HEADER_LEN + 2048];
        buf[..HEADER_LEN].copy_from_slice(&hdr);
        buf[HEADER_LEN..HEADER_LEN + wire_len].copy_from_slice(payload);
        w.write_all(&buf[..HEADER_LEN + wire_len])?;
    } else {
        w.write_all(&hdr)?;
        w.write_all(payload)?;
    }
    Ok(())
}

pub fn read_frame(r: &mut impl Read) -> Result<Frame> {
    let mut hdr = [0u8; HEADER_LEN];
    r.read_exact(&mut hdr)?;
    read_frame_after_header(r, hdr)
}

/// Non-desynchronizing pollable frame read on a `PeerStream`.
/// Reads byte 0 with `idle_timeout`; returns `Ok(None)` ONLY if 0 bytes arrived before
/// `idle_timeout`. Once byte 0 arrives, switches read timeout to `frame_timeout` to read the
/// remaining 11 header bytes and body, then restores `idle_timeout`.
pub fn read_frame_poll(
    stream: &mut super::transport::PeerStream,
    idle_timeout: std::time::Duration,
    frame_timeout: std::time::Duration,
) -> Result<Option<Frame>> {
    let _ = stream.set_read_timeout(Some(idle_timeout));
    let mut first = [0u8; 1];
    loop {
        match stream.read(&mut first) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "联机对端已关闭连接",
                )
                .into());
            }
            Ok(1) => break,
            Ok(_) => unreachable!(),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                return Ok(None);
            }
            Err(e) => return Err(e.into()),
        }
    }
    let _ = stream.set_read_timeout(Some(frame_timeout));
    let mut hdr = [0u8; HEADER_LEN];
    hdr[0] = first[0];
    let res = (|| -> Result<Frame> {
        stream.read_exact(&mut hdr[1..])?;
        read_frame_after_header(stream, hdr)
    })();
    let _ = stream.set_read_timeout(Some(idle_timeout));
    res.map(Some)
}

fn read_frame_after_header(r: &mut impl Read, hdr: [u8; HEADER_LEN]) -> Result<Frame> {
    ensure!(hdr[0] == FRAME_MAGIC, "联机协议魔数无效");
    let msg_type = MsgType::from_u8(hdr[1])?;
    let flags = u16::from_le_bytes([hdr[2], hdr[3]]);
    let stream_id = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]);
    let body_len = u32::from_le_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]) as usize;
    ensure!(
        body_len <= MAX_FRAME_LEN,
        "收到超出上限的联机帧（{body_len} 字节）"
    );

    let mut body = vec![0u8; body_len];
    if body_len > 0 {
        r.read_exact(&mut body)?;
    }

    let payload = if flags & FLAG_LZ4 != 0 {
        ensure!(body.len() >= 4, "LZ4 压缩帧缺少原始长度");
        let expected_len = u32::from_le_bytes([body[0], body[1], body[2], body[3]]) as usize;
        ensure!(
            expected_len <= MAX_UNCOMPRESSED_LEN,
            "LZ4 声明解压长度超限（{expected_len} 字节）"
        );
        let decoded = lz4::decompress(&body[4..], expected_len)?;
        ensure!(decoded.len() == expected_len, "LZ4 解压后长度不匹配");
        decoded
    } else {
        body
    };

    Ok(Frame {
        msg_type,
        flags: flags & !FLAG_LZ4,
        stream_id,
        payload,
    })
}

// --- Structured Control RPC Payloads ---

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ErrorPayload {
    pub code: String,
    pub message: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HelloMsg {
    pub protocol_version: u8,
    pub capabilities: u32,
    pub device_id: String,
    pub device_name: String,
    pub os: PeerOs,
    pub app_version: String,
    #[serde(default)]
    pub listen_port: u16,
    /// True only if the client already locally trusts this server's Ed25519 pubkey.
    /// When false, the server MUST require interactive SAS pairing instead of auto-authorizing.
    #[serde(default)]
    pub client_trusts_peer: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HelloAckMsg {
    pub protocol_version: u8,
    pub capabilities: u32,
    pub device_id: String,
    pub device_name: String,
    pub os: PeerOs,
    pub app_version: String,
    /// True if peer already trusts us and authorized immediately without user prompt.
    pub authorized: bool,
    pub read_only: bool,
    pub restricted: bool,
    /// One-time token for opening parallel data TCP lanes on the same listen port.
    pub session_token: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PairRequestMsg {
    pub device_name: String,
    pub os: PeerOs,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PairDecisionMsg {
    pub accepted: bool,
    pub read_only: bool,
    pub restricted: bool,
    pub session_token: String,
    pub reason: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DataAuthMsg {
    pub session_token: String,
    pub lane_kind: LaneKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LaneKind {
    FileStream,
    LargeFile,
    ResumeControl,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DataAuthAckMsg {
    pub ok: bool,
    pub message: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StatusEventMsg {
    pub read_only: bool,
    pub access_scope: AccessScope,
    pub message: String,
}

// --- Remote Directory Browser Payloads ---

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct QuickLocation {
    pub label: String,
    pub kind: QuickKind,
    pub path: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum QuickKind {
    Home,
    Desktop,
    Documents,
    Downloads,
    Pictures,
    Root,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VolumeEntry {
    pub name: String,
    pub path: String,
    pub medium: Medium,
    pub total_bytes: u64,
    pub free_bytes: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GetRootsResp {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_page: Option<ListDirResp>,
    pub os: PeerOs,
    pub device_name: String,
    pub read_only: bool,
    pub restricted: bool,
    pub default_path: String,
    pub quick: Vec<QuickLocation>,
    pub volumes: Vec<VolumeEntry>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ListDirReq {
    pub path: String,
    pub include_files: bool,
    pub include_hidden: bool,
    /// When true (sync engine calls), return all entries without the 20,000 UI browser cap.
    #[serde(default)]
    pub unlimited: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DirEntryItem {
    pub name: String,
    pub is_dir: bool,
    pub is_symlink: bool,
    pub hidden: bool,
    pub readable: bool,
    pub size: u64,
    pub modified_sec: i64,
    #[serde(default)]
    pub modified_nsec: u32,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ListDirResp {
    pub canonical_path: String,
    pub parent_path: Option<String>,
    pub entries: Vec<DirEntryItem>,
    pub truncated: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MkdirReq {
    pub parent_path: String,
    pub name: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MkdirResp {
    pub created_path: String,
}

// --- Sync Engine Control Payloads ---

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProbeRootReq {
    pub path: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProbeRootResp {
    pub exists: bool,
    pub is_dir: bool,
    pub existing_ancestor: String,
    /// Volume and directory identity of the existing ancestor, when available.
    #[serde(default)]
    pub ancestor_id: Option<(u64, u64)>,
    pub missing_suffix: Vec<String>,
    pub os: PeerOs,
    pub medium: Medium,
    pub case_sensitive: bool,
    pub mtime_granularity_ns: u32,
    pub free_bytes: u64,
    pub read_only: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ScanTreeReq {
    pub root_path: String,
    pub filters: Filters,
    pub link_mode: LinkMode,
    pub need_file_id: bool,
    /// Optional single-file/subset relative prefix (empty = full tree).
    pub sub_path: String,
    /// If true, list only the single target directory without descending into subdirectories.
    #[serde(default)]
    pub non_recursive: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BatchHashReq {
    pub root_path: String,
    pub items: Vec<HashItemReq>,
    /// If true, compute xxHash3_128 + SHA-256 (48 bytes) for paranoid exact-content mode.
    pub dual_hash: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HashItemReq {
    pub expected_file_id: u64,
    pub item_id: u32,
    pub rel_path: String,
    pub expected_size: u64,
    pub expected_mtime_sec: i64,
    pub expected_mtime_nsec: u32,
}

/// A record probe has a fixed set of names. Only a caller rebuilding a
/// database requests bytes. Large records use the normal streaming window.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReadRecordReq {
    pub root_path: String,
    pub catalog: bool,
    pub capture: bool,
}

pub const INLINE_RECORD: u64 = 2 * 1024 * 1024;
pub const PEER_CATALOG: &str = ".shadowfilesync/retention-v1.json";
impl ReadRecordReq {
    pub fn paths(&self) -> &'static [&'static str] {
        if self.catalog {
            &[PEER_CATALOG]
        } else {
            &[".sync.ffs_db", "sync.ffs_db"]
        }
    }
    pub fn limit(&self) -> u64 {
        if self.catalog { 64 << 20 } else { 256 << 20 }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AcquireLockReq {
    pub root_path: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AcquireLockResp {
    pub lock_id: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReleaseLockReq {
    pub lock_id: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StatPathReq {
    pub root_path: String,
    pub rel_path: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StatPathResp {
    pub exists: bool,
    pub is_dir: bool,
    pub is_symlink: bool,
    pub size: u64,
    pub mtime_sec: i64,
    pub mtime_nsec: u32,
    pub file_id: u64,
    pub link_target: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ValidateItemReq {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_hash: Option<[u8; 16]>,
    #[serde(default)]
    pub expected_file_id: u64,
    pub op_id: u32,
    pub rel_path: String,
    pub expect_exists: bool,
    pub expect_dir: bool,
    pub expect_size: u64,
    pub expect_mtime_sec: i64,
    pub expect_mtime_nsec: u32,
    pub seconds_only: bool,
    #[serde(default)]
    pub expect_symlink: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BatchValidateReq {
    pub root_path: String,
    pub items: Vec<ValidateItemReq>,
}

/// Missing entries only need a path and
/// flags, and the ordered requests normally have implicit sequential IDs.
impl BatchValidateReq {
    pub fn encode(&self) -> Vec<u8> {
        let mut w = BinWriter::with_capacity(self.items.len() * 32);
        w.put_str(&self.root_path);
        w.put_varu64(self.items.len() as u64);
        for (index, item) in self.items.iter().enumerate() {
            let explicit_id = item.op_id as usize != index;
            let flags = u8::from(item.expect_exists)
                | (u8::from(item.expect_dir) << 1)
                | (u8::from(item.expect_symlink) << 2)
                | (u8::from(item.seconds_only) << 3)
                | (u8::from(explicit_id) << 4)
                | (u8::from(item.expected_hash.is_some()) << 5);
            w.put_u8(flags);
            if explicit_id {
                w.put_u32(item.op_id);
            }
            w.put_str(&item.rel_path);
            if let Some(digest) = item.expected_hash {
                w.put_fixed(&digest);
            }
            if item.expect_exists {
                w.put_varu64(item.expect_size);
                w.put_vari64(item.expect_mtime_sec);
                w.put_varu64(item.expect_mtime_nsec.into());
                w.put_varu64(item.expected_file_id);
            }
        }
        w.into_inner()
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let mut r = BinReader::new(bytes);
        let root_path = r.get_str()?;
        let count = r.get_varu64()?;
        ensure!(count <= MAX_VALIDATE_ITEMS as u64, "预检条目过多");
        let mut items = Vec::with_capacity(count as usize);
        for index in 0..count {
            let flags = r.get_u8()?;
            ensure!(flags & !63 == 0, "预检标志无效");
            let op_id = if flags & 16 != 0 {
                r.get_u32()?
            } else {
                index as u32
            };
            let rel_path = r.get_str()?;
            let expect_exists = flags & 1 != 0;
            let expected_hash = if flags & 32 != 0 {
                ensure!(flags & 15 == 1, "文件摘要预检标志无效");
                Some(r.get_fixed::<16>()?)
            } else {
                None
            };
            let (expect_size, expect_mtime_sec, expect_mtime_nsec, expected_file_id) =
                if expect_exists {
                    (
                        r.get_varu64()?,
                        r.get_vari64()?,
                        u32::try_from(r.get_varu64()?)?,
                        r.get_varu64()?,
                    )
                } else {
                    (0, 0, 0, 0)
                };
            ensure!(expect_mtime_nsec < 1_000_000_000, "预检时间无效");
            items.push(ValidateItemReq {
                expected_hash,
                op_id,
                rel_path,
                expect_exists,
                expect_dir: flags & 2 != 0,
                expect_symlink: flags & 4 != 0,
                seconds_only: flags & 8 != 0,
                expect_size,
                expect_mtime_sec,
                expect_mtime_nsec,
                expected_file_id,
            });
        }
        ensure!(r.remaining() == 0, "预检数据长度无效");
        Ok(Self { root_path, items })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ValidateMismatch {
    pub op_id: u32,
    pub reason: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BatchValidateResp {
    pub mismatches: Vec<ValidateMismatch>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BatchMkdirReq {
    // Synchronization creates a directory known to be absent. An implicit
    // parent, or a request from an older controller, may already exist.
    #[serde(default)]
    pub require_absent: bool,
    pub root_path: String,
    pub rel_dirs: Vec<(u32, String)>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ArchiveReceipt {
    pub offset: u16,
    pub hash: [u8; 16],
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BatchOpOutcome {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive: Option<ArchiveReceipt>,
    pub op_id: u32,
    pub ok: bool,
    #[serde(default)]
    pub skipped: bool,
    pub error: String,
    pub published_mtime_sec: i64,
    pub published_mtime_nsec: u32,
    pub published_file_id: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FileExpectation {
    pub size: u64,
    pub mtime_sec: i64,
    pub mtime_nsec: u32,
    pub file_id: u64,
    pub hash: Option<[u8; 16]>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BatchMoveItem {
    #[serde(default)]
    pub expected: Option<FileExpectation>,
    pub op_id: u32,
    pub from_rel: String,
    pub to_rel: String,
    pub is_dir: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BatchMoveReq {
    pub root_path: String,
    pub items: Vec<BatchMoveItem>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BatchDeleteItem {
    #[serde(default)]
    pub expected_file_id: u64,
    #[serde(default)]
    pub expected_hash: Option<[u8; 16]>,
    pub op_id: u32,
    pub rel_path: String,
    pub is_dir: bool,
    pub expected_size: u64,
    pub expected_mtime_sec: i64,
    pub expected_mtime_nsec: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BatchDeleteReq {
    #[serde(default)]
    pub retain: bool,
    pub root_path: String,
    pub deletion: Deletion,
    pub version_folder: String,
    pub version_style: Style,
    pub timestamp_tag: String,
    pub items: Vec<BatchDeleteItem>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FlushVolumesReq {
    pub root_paths: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FlushVolumesResp {
    pub ok: bool,
    pub error: String,
}

// --- Data Lane Transfer Control Payloads ---

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StreamPutInitReq {
    pub retry: bool,
    #[serde(default)]
    pub retain: bool,
    #[serde(default)]
    pub verify: bool,
    #[serde(default)]
    pub expected: std::collections::HashMap<u32, FileExpectation>,
    pub root_path: String,
    pub deletion: Deletion,
    pub version_folder: String,
    pub version_style: Style,
    pub timestamp_tag: String,
    /// Directory table: index = dir_id (0 = root "").
    pub dirs: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StreamGetInitReq {
    pub window_bytes: u32,
    pub root_path: String,
    pub dirs: Vec<String>,
    pub files: Vec<StreamGetItem>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StreamGetItem {
    pub op_id: u32,
    pub dir_id: u32,
    pub name: String,
    pub expected_size: u64,
    #[serde(rename = "id")]
    pub expected_file_id: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PutFileInitReq {
    /// A new, unique transfer starts sending immediately. Reconnects must
    /// query the retained receipt or resume offset before sending any bytes.
    pub fresh: bool,
    #[serde(default)]
    pub retain: bool,
    #[serde(default)]
    pub verify: bool,
    #[serde(default)]
    pub expected: Option<FileExpectation>,
    pub root_path: String,
    pub rel_path: String,
    pub size: u64,
    pub mtime_sec: i64,
    pub mtime_nsec: u32,
    pub mode: u32,
    pub replace_existing: bool,
    pub transfer_token: String,
    pub want_delta: bool,
    pub deletion: Deletion,
    pub version_folder: String,
    pub version_style: Style,
    pub timestamp_tag: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PutFileInitResp {
    /// Non-zero if resuming an existing staged temp file with matching transfer_token.
    pub resume_offset: u64,
    /// Digest of the last up to 64 KiB of the staged file for resume integrity verification.
    pub resume_tail_hash: Option<[u8; 16]>,
    /// True if existing destination file qualifies for block-level delta sync.
    pub can_delta: bool,
    pub existing_size: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PutFileFinishReq {
    pub total_size: u64,
    pub xxh3_128: [u8; 16],
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum DownloadSource {
    Size(u64),
    Preview(FileExpectation),
}

impl DownloadSource {
    pub fn size(&self) -> u64 {
        match self {
            Self::Size(size) => *size,
            Self::Preview(file) => file.size,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GetFileInitReq {
    pub window_bytes: u32,
    pub root_path: String,
    pub rel_path: String,
    pub offset: u64,
    pub source: DownloadSource,
    pub allow_lz4: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GetFileInitResp {
    #[serde(default)]
    pub file_id: u64,
    pub size: u64,
    pub mtime_sec: i64,
    pub mtime_nsec: u32,
    pub mode: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DeltaSigReq {
    pub root_path: String,
    pub rel_path: String,
    pub block_size: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DeltaSigResp {
    pub file_size: u64,
    pub block_size: u32,
    /// One 16-byte xxHash3_128 digest per block of the existing file.
    pub block_hashes: Vec<[u8; 16]>,
}

#[allow(dead_code)]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WatchStartReq {
    pub root_path: String,
}

#[allow(dead_code)]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WatchEventMsg {
    pub root_path: String,
    pub changed_rel_paths: Vec<String>,
    pub overflow: bool,
}

// --- Compact Binary Encoding for Hot Paths ---

pub struct BinWriter(pub Vec<u8>);

impl BinWriter {
    pub fn with_capacity(cap: usize) -> Self {
        Self(Vec::with_capacity(cap))
    }
    pub fn put_u8(&mut self, v: u8) {
        self.0.push(v);
    }
    pub fn put_u32(&mut self, v: u32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    pub fn put_varu64(&mut self, mut v: u64) {
        while v >= 0x80 {
            self.0.push((v as u8 & 0x7f) | 0x80);
            v >>= 7;
        }
        self.0.push(v as u8);
    }
    pub fn put_vari64(&mut self, v: i64) {
        // ZigZag encoding for compact signed timestamps
        let zz = ((v << 1) ^ (v >> 63)) as u64;
        self.put_varu64(zz);
    }
    pub fn put_str(&mut self, s: &str) {
        self.put_varu64(s.len() as u64);
        self.0.extend_from_slice(s.as_bytes());
    }
    pub fn put_bytes(&mut self, b: &[u8]) {
        self.put_varu64(b.len() as u64);
        self.0.extend_from_slice(b);
    }
    pub fn put_fixed<const N: usize>(&mut self, b: &[u8; N]) {
        self.0.extend_from_slice(b);
    }
    pub fn into_inner(self) -> Vec<u8> {
        self.0
    }
}

pub struct BinReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> BinReader<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }
    pub fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }
    pub fn get_u8(&mut self) -> Result<u8> {
        ensure!(self.pos < self.buf.len(), "二进制流意外结束");
        let v = self.buf[self.pos];
        self.pos += 1;
        Ok(v)
    }
    pub fn get_u32(&mut self) -> Result<u32> {
        ensure!(self.pos + 4 <= self.buf.len(), "二进制流意外结束(u32)");
        let v = u32::from_le_bytes(self.buf[self.pos..self.pos + 4].try_into()?);
        self.pos += 4;
        Ok(v)
    }
    pub fn get_varu64(&mut self) -> Result<u64> {
        let mut out = 0u64;
        let mut shift = 0u32;
        loop {
            let b = self.get_u8()?;
            ensure!(shift < 63 || (shift == 63 && b <= 1), "varint 溢出");
            out |= ((b & 0x7f) as u64) << shift;
            if b & 0x80 == 0 {
                return Ok(out);
            }
            shift += 7;
        }
    }
    pub fn get_vari64(&mut self) -> Result<i64> {
        let zz = self.get_varu64()?;
        Ok(((zz >> 1) as i64) ^ (-((zz & 1) as i64)))
    }
    pub fn get_str(&mut self) -> Result<String> {
        let b = self.get_bytes()?;
        String::from_utf8(b.to_vec()).context("无效 UTF-8 字符串")
    }
    pub fn get_bytes(&mut self) -> Result<&'a [u8]> {
        let len = usize::try_from(self.get_varu64()?)?;
        ensure!(
            self.pos
                .checked_add(len)
                .is_some_and(|e| e <= self.buf.len()),
            "二进制切片越界"
        );
        let slice = &self.buf[self.pos..self.pos + len];
        self.pos += len;
        Ok(slice)
    }
    pub fn get_fixed<const N: usize>(&mut self) -> Result<[u8; N]> {
        ensure!(self.pos + N <= self.buf.len(), "二进制定长读取越界");
        let arr: [u8; N] = self.buf[self.pos..self.pos + N].try_into()?;
        self.pos += N;
        Ok(arr)
    }
}

// --- ScanChunk Binary Record ---

pub const SCAN_FLAG_DIR: u8 = 1 << 0;
pub const SCAN_FLAG_SYMLINK: u8 = 1 << 1;
pub const SCAN_FLAG_SYMLINK_DIR: u8 = 1 << 2;
pub const SCAN_FLAG_SPECIAL: u8 = 1 << 3;
pub const SCAN_FLAG_EXCLUDED: u8 = 1 << 4;
pub const SCAN_FLAG_SCAN_ERROR: u8 = 1 << 5;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScanDirBatch {
    pub dir_id: u32,
    pub parent_dir_id: u32,
    pub rel_path: String,
    pub entries: Vec<ScanEntry>,
    /// SHA-256 of enabled ignore files, or of the 43-byte cache marker header.
    pub rules: Vec<(String, [u8; 32])>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScanEntry {
    pub name: String,
    pub flags: u8,
    pub size: u64,
    pub mtime_sec: i64,
    pub mtime_nsec: u32,
    pub file_id: u64,
    pub link_target: Option<String>,
    /// Populated when SCAN_FLAG_EXCLUDED or SCAN_FLAG_SCAN_ERROR is set.
    pub reason: Option<String>,
}

pub fn encode_scan_chunk(batches: &[ScanDirBatch]) -> Vec<u8> {
    let mut w = BinWriter::with_capacity(batches.len() * 256);
    w.put_varu64(batches.len() as u64);
    for b in batches {
        w.put_varu64(b.dir_id as u64);
        w.put_varu64(b.parent_dir_id as u64);
        w.put_str(&b.rel_path);
        w.put_varu64(b.rules.len() as u64);
        for (name, hash) in &b.rules {
            w.put_str(name);
            w.put_fixed(hash);
        }
        w.put_varu64(b.entries.len() as u64);
        for e in &b.entries {
            w.put_str(&e.name);
            w.put_u8(e.flags);
            w.put_varu64(e.size);
            w.put_vari64(e.mtime_sec);
            w.put_varu64(e.mtime_nsec as u64);
            w.put_varu64(e.file_id);
            if e.flags & SCAN_FLAG_SYMLINK != 0 {
                w.put_str(e.link_target.as_deref().unwrap_or(""));
            }
            if e.flags & (SCAN_FLAG_EXCLUDED | SCAN_FLAG_SCAN_ERROR) != 0 {
                w.put_str(e.reason.as_deref().unwrap_or(""));
            }
        }
    }
    w.into_inner()
}

pub fn decode_scan_chunk(bytes: &[u8]) -> Result<Vec<ScanDirBatch>> {
    let mut r = BinReader::new(bytes);
    let count = usize::try_from(r.get_varu64()?)?;
    ensure!(count <= 250_000, "ScanChunk 目录数超限");
    let mut out = Vec::with_capacity(count.min(r.remaining().min(4096)));
    for _ in 0..count {
        let dir_id = u32::try_from(r.get_varu64()?)?;
        let parent_dir_id = u32::try_from(r.get_varu64()?)?;
        let rel_path = r.get_str()?;
        ensure!(
            rel_path.is_empty() || rel_path.split('/').all(crate::engine::remote::valid_name),
            "联机目录相对路径无效"
        );
        let count = r.get_varu64()?;
        ensure!(count <= 8, "忽略文件数量无效");
        let mut rules = Vec::with_capacity(count as usize);
        for _ in 0..count {
            let name = r.get_str()?;
            ensure!(
                name == "CACHEDIR.TAG"
                    || crate::model::IGNORE_FILES.iter().any(|(n, _)| name == *n),
                "忽略文件名称无效"
            );
            rules.push((name, r.get_fixed::<32>()?));
        }
        let n = usize::try_from(r.get_varu64()?)?;
        ensure!(n <= 1_000_000, "ScanChunk 条目数超限");
        let mut entries = Vec::with_capacity(n.min(r.remaining().min(4096)));
        for _ in 0..n {
            let name = r.get_str()?;
            let flags = r.get_u8()?;
            // Only a directory-level error may omit the leaf name. Never
            // let a listing supply a path in place of a single child.
            ensure!(
                (name.is_empty() && flags == SCAN_FLAG_SCAN_ERROR)
                    || crate::engine::remote::valid_name(&name),
                "联机扫描文件名无效"
            );
            let size = r.get_varu64()?;
            let mtime_sec = r.get_vari64()?;
            let mtime_nsec = u32::try_from(r.get_varu64()?)?;
            ensure!(mtime_nsec < 1_000_000_000, "远程修改时间无效");
            let file_id = r.get_varu64()?;
            let link_target = if flags & SCAN_FLAG_SYMLINK != 0 {
                let s = r.get_str()?;
                (!s.is_empty()).then_some(s)
            } else {
                None
            };
            let reason = if flags & (SCAN_FLAG_EXCLUDED | SCAN_FLAG_SCAN_ERROR) != 0 {
                Some(r.get_str()?)
            } else {
                None
            };
            entries.push(ScanEntry {
                name,
                flags,
                size,
                mtime_sec,
                mtime_nsec,
                file_id,
                link_target,
                reason,
            });
        }
        out.push(ScanDirBatch {
            rules,
            dir_id,
            parent_dir_id,
            rel_path,
            entries,
        });
    }
    ensure!(r.remaining() == 0, "联机数据中存在多余记录");
    Ok(out)
}

// --- BatchHash Result Chunk ---

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HashResultItem {
    pub item_id: u32,
    pub ok: bool,
    pub xxh3_128: [u8; 16],
    pub sha256: Option<[u8; 32]>,
    pub error: String,
}

pub fn encode_hash_chunk(items: &[HashResultItem]) -> Vec<u8> {
    let mut w = BinWriter::with_capacity(items.len() * 24);
    w.put_varu64(items.len() as u64);
    for it in items {
        w.put_u32(it.item_id);
        let flags = u8::from(it.ok) | (u8::from(it.sha256.is_some()) << 1);
        w.put_u8(flags);
        if it.ok {
            w.put_fixed(&it.xxh3_128);
            if let Some(s) = &it.sha256 {
                w.put_fixed(s);
            }
        } else {
            w.put_str(&it.error);
        }
    }
    w.into_inner()
}

pub fn decode_hash_chunk(bytes: &[u8]) -> Result<Vec<HashResultItem>> {
    let mut r = BinReader::new(bytes);
    let n = usize::try_from(r.get_varu64()?)?;
    ensure!(n <= 100_000, "HashChunk 条目数超限");
    let mut out = Vec::with_capacity(n.min(r.remaining().min(4096)));
    for _ in 0..n {
        let item_id = r.get_u32()?;
        let flags = r.get_u8()?;
        let ok = flags & 1 != 0;
        let has_sha = flags & 2 != 0;
        if ok {
            let xxh3_128 = r.get_fixed::<16>()?;
            let sha256 = if has_sha {
                Some(r.get_fixed::<32>()?)
            } else {
                None
            };
            out.push(HashResultItem {
                item_id,
                ok: true,
                xxh3_128,
                sha256,
                error: String::new(),
            });
        } else {
            let error = r.get_str()?;
            out.push(HashResultItem {
                item_id,
                ok: false,
                xxh3_128: [0; 16],
                sha256: None,
                error,
            });
        }
    }
    ensure!(r.remaining() == 0, "联机数据中存在多余记录");
    Ok(out)
}

// --- Small-File SmallFile & FileAck ---

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StreamFile {
    pub op_id: u32,
    pub dir_id: u32,
    pub name: String,
    pub mtime_sec: i64,
    pub mtime_nsec: u32,
    pub mode: u32,
    pub xxh3_128: [u8; 16],
    payload: Vec<u8>,
    data_start: usize,
}

impl StreamFile {
    pub fn data(&self) -> &[u8] {
        &self.payload[self.data_start..]
    }
}

// Read directly into the v1 record kept for transmission and replay.
// The fixed-width digest can be filled in after the final byte is read.
pub fn encode_stream_file(
    input: &mut impl Read,
    op_id: u32,
    dir_id: u32,
    name: &str,
    modified: (i64, u32),
    mode: u32,
    size: u64,
) -> Result<(Vec<u8>, [u8; 16])> {
    ensure!(size <= 2 << 20, "联机小文件超过大小限制");
    let mut w = BinWriter::with_capacity(64 + name.len() + size as usize);
    w.put_u32(op_id);
    w.put_varu64(dir_id as u64);
    w.put_str(name);
    w.put_vari64(modified.0);
    w.put_varu64(modified.1 as u64);
    w.put_varu64(mode as u64);
    let digest_start = w.0.len();
    w.put_fixed(&[0; 16]);
    w.put_varu64(size);
    let mut payload = w.into_inner();
    let data_start = payload.len();
    payload.resize(data_start + size as usize, 0);
    input.read_exact(&mut payload[data_start..])?;
    ensure!(input.read(&mut [0])? == 0, "读取时文件长度改变：{name}");
    let digest = twox_hash::XxHash3_128::oneshot(&payload[data_start..]).to_le_bytes();
    payload[digest_start..digest_start + 16].copy_from_slice(&digest);
    Ok((payload, digest))
}

pub fn decode_stream_file(payload: Vec<u8>) -> Result<StreamFile> {
    let mut r = BinReader::new(&payload);
    let op_id = r.get_u32()?;
    let dir_id = u32::try_from(r.get_varu64()?)?;
    let name = r.get_str()?;
    let mtime_sec = r.get_vari64()?;
    let mtime_nsec = u32::try_from(r.get_varu64()?)?;
    let mode = u32::try_from(r.get_varu64()?)?;
    let xxh3_128 = r.get_fixed::<16>()?;
    let size = r.get_bytes()?.len();
    ensure!(crate::engine::remote::valid_name(&name), "联机文件名无效");
    ensure!(mtime_nsec < 1_000_000_000, "远程修改时间无效");
    ensure!(r.remaining() == 0 && size <= 2 << 20, "联机小文件记录无效");
    // A validated record ends with exactly the declared file bytes.
    Ok(StreamFile {
        op_id,
        dir_id,
        name,
        mtime_sec,
        mtime_nsec,
        mode,
        xxh3_128,
        data_start: payload.len() - size,
        payload,
    })
}

pub fn encode_batch_ack(items: &[BatchOpOutcome]) -> Vec<u8> {
    let mut w = BinWriter::with_capacity(items.len() * 28 + 8);
    w.put_varu64(items.len() as u64);
    for it in items {
        put_outcome(&mut w, it);
    }
    w.into_inner()
}

pub fn encode_file_ack(item: &BatchOpOutcome) -> Vec<u8> {
    let mut w = BinWriter::with_capacity(40);
    put_outcome(&mut w, item);
    w.into_inner()
}

fn put_outcome(w: &mut BinWriter, it: &BatchOpOutcome) {
    w.put_u32(it.op_id);
    let status = if !it.ok {
        0u8
    } else if !it.error.is_empty() {
        // A committed change with a cleanup warning is never retryable.
        4u8
    } else if it.archive.is_some() {
        3u8
    } else if it.skipped {
        2u8
    } else {
        1u8
    };
    w.put_u8(status);
    if it.ok {
        w.put_vari64(it.published_mtime_sec);
        w.put_varu64(it.published_mtime_nsec as u64);
        w.put_varu64(it.published_file_id);
        if status == 4 {
            w.put_str(&it.error);
        } else if let Some(a) = &it.archive {
            w.put_varu64(u64::from(a.offset));
            w.put_fixed(&a.hash);
        }
    } else {
        w.put_str(&it.error);
    }
}

pub fn decode_batch_ack(bytes: &[u8]) -> Result<Vec<BatchOpOutcome>> {
    let mut r = BinReader::new(bytes);
    let n = usize::try_from(r.get_varu64()?)?;
    ensure!(n <= 100_000, "FileAck 条目数超限");
    let mut out = Vec::with_capacity(n.min(r.remaining().min(4096)));
    for _ in 0..n {
        out.push(get_outcome(&mut r)?);
    }
    ensure!(r.remaining() == 0, "批量确认包含多余数据");
    Ok(out)
}

pub fn decode_file_ack(bytes: &[u8]) -> Result<BatchOpOutcome> {
    let mut r = BinReader::new(bytes);
    let item = get_outcome(&mut r)?;
    ensure!(r.remaining() == 0, "联机文件确认包含多余数据");
    Ok(item)
}

fn get_outcome(r: &mut BinReader<'_>) -> Result<BatchOpOutcome> {
    let op_id = r.get_u32()?;
    let status = r.get_u8()?;
    ensure!(status <= 4, "无效的批量确认状态");
    let ok = status != 0;
    let skipped = status == 2;
    if ok {
        let published_mtime_sec = r.get_vari64()?;
        let published_mtime_nsec = u32::try_from(r.get_varu64()?)?;
        ensure!(published_mtime_nsec < 1_000_000_000, "无效的批量确认时间");
        let published_file_id = r.get_varu64()?;
        let archive = if status == 3 {
            let offset = u16::try_from(r.get_varu64()?)?;
            ensure!(offset < 3600, "无效的存档时间");
            Some(ArchiveReceipt {
                offset,
                hash: r.get_fixed::<16>()?,
            })
        } else {
            None
        };
        Ok(BatchOpOutcome {
            archive,
            op_id,
            ok: true,
            skipped,
            error: if status == 4 {
                r.get_str()?
            } else {
                String::new()
            },
            published_mtime_sec,
            published_mtime_nsec,
            published_file_id,
        })
    } else {
        let error = r.get_str()?;
        Ok(BatchOpOutcome {
            archive: None,
            op_id,
            ok: false,
            skipped: false,
            error,
            published_mtime_sec: 0,
            published_mtime_nsec: 0,
            published_file_id: 0,
        })
    }
}

pub fn encode_delta_sig(sig: &DeltaSigResp) -> Vec<u8> {
    let mut w = BinWriter::with_capacity(16 + sig.block_hashes.len() * 16);
    w.put_varu64(sig.file_size);
    w.put_u32(sig.block_size);
    w.put_varu64(sig.block_hashes.len() as u64);
    for h in &sig.block_hashes {
        w.put_fixed(h);
    }
    w.into_inner()
}

pub fn decode_delta_sig(bytes: &[u8]) -> Result<DeltaSigResp> {
    let mut r = BinReader::new(bytes);
    let file_size = r.get_varu64()?;
    let block_size = r.get_u32()?;
    let n = usize::try_from(r.get_varu64()?)?;
    ensure!(
        (16 * 1024..=1024 * 1024).contains(&block_size)
            && n <= 250_000
            && n * 16 == r.remaining()
            && file_size.div_ceil(block_size as u64) == n as u64,
        "DeltaSig 块数量无效"
    );
    let mut block_hashes = Vec::with_capacity(n);
    for _ in 0..n {
        block_hashes.push(r.get_fixed::<16>()?);
    }
    Ok(DeltaSigResp {
        file_size,
        block_size,
        block_hashes,
    })
}

// --- Delta Patch Ops (for large-file incremental updates) ---

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeltaOp<'a> {
    /// Copy `len` bytes from the existing destination file starting at `offset`.
    CopyOld { offset: u64, len: u32 },
    /// Write literal new bytes.
    Literal(std::borrow::Cow<'a, [u8]>),
}

pub fn encode_delta_ops(ops: &[DeltaOp<'_>]) -> Vec<u8> {
    let literals: usize = ops
        .iter()
        .map(|op| match op {
            DeltaOp::CopyOld { .. } => 0,
            DeltaOp::Literal(data) => data.len(),
        })
        .sum();
    let mut w = BinWriter::with_capacity(literals + ops.len() * 16 + 8);
    w.put_varu64(ops.len() as u64);
    for op in ops {
        match op {
            DeltaOp::CopyOld { offset, len } => {
                w.put_u8(0);
                w.put_varu64(*offset);
                w.put_varu64(*len as u64);
            }
            DeltaOp::Literal(data) => {
                w.put_u8(1);
                w.put_bytes(data);
            }
        }
    }
    w.into_inner()
}

pub fn decode_delta_ops(bytes: &[u8]) -> Result<Vec<DeltaOp<'_>>> {
    let mut r = BinReader::new(bytes);
    let n = usize::try_from(r.get_varu64()?)?;
    ensure!(n <= 100_000, "DeltaOp 数量超限");
    let mut out = Vec::with_capacity(n.min(r.remaining().min(4096)));
    for _ in 0..n {
        match r.get_u8()? {
            0 => {
                let offset = r.get_varu64()?;
                let len = u32::try_from(r.get_varu64()?)?;
                out.push(DeltaOp::CopyOld { offset, len });
            }
            1 => {
                out.push(DeltaOp::Literal(r.get_bytes()?.into()));
            }
            tag => bail!("未知 DeltaOp 类型：{tag}"),
        }
    }
    ensure!(r.remaining() == 0, "差分补丁包含多余数据");
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn handshake_requires_matching_protocol_version_and_file_stream() {
        check_protocol(1, ALL_CAPABILITIES).unwrap();
        check_protocol(PROTOCOL_VERSION, ALL_CAPABILITIES | (1 << 31)).unwrap();
        assert!(check_protocol(PROTOCOL_VERSION, ALL_CAPABILITIES & !CAP_FILE_STREAM).is_err());
        assert!(check_protocol(1, (1 << 9) - 1).is_err());
        assert!(check_protocol(0, ALL_CAPABILITIES).is_err());
        assert!(check_protocol(PROTOCOL_VERSION + 1, ALL_CAPABILITIES).is_err());
    }

    #[test]
    fn archived_and_committed_with_warning_are_successful_receipts() {
        let saved = BatchOpOutcome {
            op_id: 1,
            ok: true,
            skipped: false,
            archive: Some(ArchiveReceipt {
                offset: 23,
                hash: [77; 16],
            }),
            published_mtime_sec: -1,
            published_mtime_nsec: 1234,
            published_file_id: 41,
            error: String::new(),
        };
        let warning = BatchOpOutcome {
            op_id: 2,
            archive: None,
            error: "recycle failed".into(),
            ..saved.clone()
        };
        let encoded = encode_batch_ack(&[saved.clone(), warning]);
        let decoded = decode_batch_ack(&encoded).unwrap();
        assert_eq!(decoded.len(), 2);
        assert!(decoded.iter().all(|o| o.ok && !o.skipped));
        let archive = decoded[0].archive.as_ref().unwrap();
        assert_eq!((archive.offset, archive.hash), (23, [77; 16]));
        assert_eq!(decoded[1].error, "recycle failed");
        assert!(decoded[1].archive.is_none());
        assert!(decode_batch_ack(&encoded[..encoded.len() - 1]).is_err());
        let invalid = BatchOpOutcome {
            archive: Some(ArchiveReceipt {
                offset: 3600,
                hash: [0; 16],
            }),
            ..saved
        };
        assert!(decode_batch_ack(&encode_batch_ack(&[invalid])).is_err());
    }

    #[test]
    fn frame_roundtrip_with_and_without_lz4() {
        let payload = b"ShadowFileSync fast peer framing test payload! ".repeat(200);
        let frame = Frame {
            msg_type: MsgType::ScanChunk,
            flags: FLAG_EOS,
            stream_id: 42,
            payload: payload.clone(),
        };
        let mut wire = Vec::new();
        write_frame(&mut wire, &frame, true).unwrap();
        assert!(wire.len() < payload.len() / 2);

        let decoded = read_frame(&mut Cursor::new(wire)).unwrap();
        assert_eq!(decoded.msg_type, MsgType::ScanChunk);
        assert!(decoded.is_eos());
        assert_eq!(decoded.stream_id, 42);
        assert_eq!(decoded.payload, payload);
    }

    #[test]
    fn scan_chunk_and_single_file_roundtrip() {
        let batches = vec![ScanDirBatch {
            rules: vec![(".gitignore".into(), [8; 32])],
            dir_id: 1,
            parent_dir_id: 0,
            rel_path: "sub/dir".into(),
            entries: vec![
                ScanEntry {
                    name: "hello.txt".into(),
                    flags: 0,
                    size: 12345,
                    mtime_sec: 1700000000,
                    mtime_nsec: 123_456_789,
                    file_id: 99,
                    link_target: None,
                    reason: None,
                },
                ScanEntry {
                    name: "link".into(),
                    flags: SCAN_FLAG_SYMLINK,
                    size: 0,
                    mtime_sec: -500,
                    mtime_nsec: 0,
                    file_id: 0,
                    link_target: Some("../target".into()),
                    reason: None,
                },
            ],
        }];
        let enc = encode_scan_chunk(&batches);
        assert_eq!(decode_scan_chunk(&enc).unwrap(), batches);
        for invalid in ["", ".", "..", "a/b", "dir\\leaf", "/abs"] {
            let mut bad = batches.clone();
            bad[0].entries[0].name = invalid.to_owned();
            assert!(decode_scan_chunk(&encode_scan_chunk(&bad)).is_err());
        }
        let mut bad = batches.clone();
        bad[0].rel_path = "../sub".into();
        assert!(decode_scan_chunk(&encode_scan_chunk(&bad)).is_err());
        let mut failed = batches;
        failed[0].entries[0].name.clear();
        failed[0].entries[0].flags = SCAN_FLAG_SCAN_ERROR;
        assert!(decode_scan_chunk(&encode_scan_chunk(&failed)).is_ok());

        let encode = |name: &str| {
            encode_stream_file(
                &mut &[1u8, 2, 3, 4][..],
                7,
                2,
                name,
                (1700000123, 999),
                0o644,
                4,
            )
            .unwrap()
            .0
        };
        let encoded = encode("a.bin");
        assert!(decode_stream_file([encoded.as_slice(), &encoded].concat()).is_err());
        for name in ["", ".", "..", "dir/file", "dir\\file"] {
            assert!(decode_stream_file(encode(name)).is_err());
        }

        let ops = vec![
            DeltaOp::CopyOld {
                offset: 65536,
                len: 65536,
            },
            DeltaOp::Literal(b"changed bytes".as_slice().into()),
        ];
        let mut wire = encode_delta_ops(&ops);
        let decoded = decode_delta_ops(&wire).unwrap();
        assert_eq!(decoded, ops);
        assert!(matches!(
            decoded[1],
            DeltaOp::Literal(std::borrow::Cow::Borrowed(_))
        ));
        wire.push(0);
        assert!(decode_delta_ops(&wire).is_err());
        let mut invalid = BinWriter::with_capacity(16);
        invalid.put_varu64(1);
        invalid.put_u8(0);
        invalid.put_varu64(0);
        invalid.put_varu64(1 << 32);
        assert!(decode_delta_ops(&invalid.0).is_err());
    }
}

#[test]
fn small_file_wire_layout_and_exact_read_boundaries() {
    for size in [0, 1, 127, 128, 16383, 16384, 2 << 20] {
        let data: Vec<_> = (0..size).map(|i| (i % 251) as u8).collect();
        let encode = |len| {
            encode_stream_file(
                &mut data.as_slice(),
                7,
                256,
                "目录.bin",
                (-17, 999_999_999),
                0o644,
                len,
            )
        };
        let (encoded, hash) = encode(size).unwrap();
        assert_eq!(hash, twox_hash::XxHash3_128::oneshot(&data).to_le_bytes());
        let mut legacy = BinWriter::with_capacity(64);
        legacy.put_u32(7);
        legacy.put_varu64(256);
        legacy.put_str("目录.bin");
        legacy.put_vari64(-17);
        legacy.put_varu64(999_999_999);
        legacy.put_varu64(0o644);
        legacy.put_fixed(&hash);
        legacy.put_bytes(&data);
        assert_eq!(encoded, legacy.into_inner());
        let ptr = encoded.as_ptr();
        let decoded = decode_stream_file(encoded).unwrap();
        assert_eq!(decoded.payload.as_ptr(), ptr);
        assert_eq!(decoded.data(), data);
        assert_eq!(decoded.xxh3_128, hash);
        assert!(encode(size + 1).is_err());
        if size > 0 {
            assert!(encode(size - 1).is_err());
        }
    }
}
