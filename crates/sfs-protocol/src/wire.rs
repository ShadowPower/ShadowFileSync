//! ShadowFileSync Peer-to-Peer Protocol v2 (`SFS2`).
//!
//! Design goals:
//! - Future-proof across Linux, macOS, Windows, Android, and iOS (explicit platform & storage capabilities).
//! - Minimal RTT & zero head-of-line blocking:
//!   - 0-RTT pipelined `DataAuth` + first transfer request on data lanes.
//!   - Full-duplex unified pipelined lanes handling BOTH small files (`FileInline`) and large files
//!     (`FileBegin` + `FileChunk` + `FileCommit`) concurrently with asynchronous `CreditGrant` and `FileReceipt`.
//!   - Zero commit/verification bubbles: sender immediately starts file N+1 after emitting `FileCommit(N)`
//!     while receiver flushes, optionally read-back verifies, and atomically publishes file N in parallel.
//!   - Zero-re-read large-file resume via retained `XxHash3_128` state and sender checkpoints.
use crate::identity::{AccessScope, DeviceForm, PeerOs};
use crate::lz4;
use crate::types::{Deletion, Filters, IGNORE_FILES, LinkMode, Medium, Style, valid_name};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::{IoSlice, Read, Write};

pub const PROTOCOL_VERSION: u8 = 2;
pub const FRAME_MAGIC: u8 = 0x53; // 'S'
pub const HEADER_LEN: usize = 12;
pub const MAX_FRAME_LEN: usize = 16 * 1024 * 1024; // 16 MiB wire cap
pub const MAX_UNCOMPRESSED_LEN: usize = 32 * 1024 * 1024; // 32 MiB decompressed cap
pub const SMALL_FILE_THRESHOLD: u64 = 2 * 1024 * 1024; // 2 MiB inline threshold

pub const FLAG_LZ4: u16 = 0x0001;
pub const FLAG_EOS: u16 = 0x0002;
pub const FLAG_ERROR: u16 = 0x0004;
/// Signals receiver to truncate staged file to offset 0 instead of resuming.
pub const FLAG_RESET_OFFSET: u16 = 0x0008;
pub const FLAG_CHECK_NAMES: u16 = 0x0010;
/// Signals receiver that an explicit ack/credit pulse is desired if quiet.
pub const FLAG_CREDIT_HINT: u16 = 0x0020;

// Capabilities bitmask (u64) exchanged in Hello/HelloAck.
pub const CAP_FAST_SCAN: u64 = 1 << 0;
pub const CAP_REMOTE_HASH: u64 = 1 << 1;
pub const CAP_REMOTE_TRASH: u64 = 1 << 2;
pub const CAP_DELTA_SYNC: u64 = 1 << 3;
pub const CAP_FS_WATCH: u64 = 1 << 4;
pub const CAP_LZ4: u64 = 1 << 5;
/// Unified full-duplex pipelined transfer engine (small + large files, async credits & receipts).
pub const CAP_V2_PIPELINE: u64 = 1 << 6;
/// Direct quick file/folder send & receive support (mobile & desktop interoperable).
pub const CAP_QUICK_TRANSFER: u64 = 1 << 7;
/// Local filesystem supports POSIX/Windows symlinks.
pub const CAP_SYMLINKS: u64 = 1 << 8;
/// Local filesystem supports POSIX mode bits (`chmod`).
pub const CAP_POSIX_MODE: u64 = 1 << 9;
/// Local filesystem supports OS advisory file locking (`flock` / `LockFileEx`).
pub const CAP_NATIVE_LOCK: u64 = 1 << 10;
/// Device uses scoped/virtualized root paths (future Android SAF / iOS Files sandbox).
pub const CAP_SCOPED_STORAGE: u64 = 1 << 11;

pub const MAX_STREAM_METADATA: usize = 2 * 1024 * 1024;
pub const MAX_VALIDATE_ITEMS: usize = 32768;

/// Platform-appropriate capabilities advertised by the current host OS.
pub fn local_capabilities() -> u64 {
    let mut caps = CAP_FAST_SCAN
        | CAP_REMOTE_HASH
        | CAP_DELTA_SYNC
        | CAP_LZ4
        | CAP_V2_PIPELINE
        | CAP_QUICK_TRANSFER;
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        caps |= CAP_REMOTE_TRASH | CAP_FS_WATCH | CAP_SYMLINKS | CAP_NATIVE_LOCK;
    }
    #[cfg(all(unix, not(any(target_os = "android", target_os = "ios"))))]
    {
        caps |= CAP_POSIX_MODE;
    }
    #[cfg(target_os = "android")]
    {
        // Android direct storage supports advisory locking inside writable dirs,
        // while shared FUSE storage does not support trash, symlinks, or chmod.
        caps |= CAP_NATIVE_LOCK;
    }
    #[cfg(target_os = "ios")]
    {
        caps |= CAP_SCOPED_STORAGE;
    }
    caps
}

pub fn check_protocol(version: u8, capabilities: u64) -> Result<()> {
    ensure!(
        version == PROTOCOL_VERSION,
        "联机协议版本不一致，请将两台设备更新至相同版本（本机 v{PROTOCOL_VERSION}，对端 v{version}）"
    );
    ensure!(
        capabilities & CAP_V2_PIPELINE == CAP_V2_PIPELINE,
        "对端缺少 v2 全双工流水线协议支持，请将两台设备更新至最新版本"
    );
    Ok(())
}

/// Storage backend model reported per root so desktop & mobile clients adapt safely
/// (including future Android SAF and iOS App Sandbox / Security-Scoped Bookmarks).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StorageKind {
    #[default]
    NativePosix,
    NativeWindows,
    AndroidShared,
    ScopedVirtual,
}

/// Per-root filesystem capabilities probed by `ProbeRoot` so clients never trigger
/// unsupported chmod/symlink/recycle/mtime-precision errors on Android or iOS.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RootCapabilities {
    pub storage_kind: StorageKind,
    pub case_sensitive: bool,
    pub mtime_granularity_ns: u32,
    pub supports_set_mtime: bool,
    pub supports_unix_mode: bool,
    pub supports_symlinks: bool,
    pub supports_trash: bool,
    pub supports_file_id: bool,
    pub supports_atomic_replace: bool,
}

impl Default for RootCapabilities {
    fn default() -> Self {
        #[cfg(windows)]
        {
            Self {
                storage_kind: StorageKind::NativeWindows,
                case_sensitive: false,
                mtime_granularity_ns: 100,
                supports_set_mtime: true,
                supports_unix_mode: false,
                supports_symlinks: true,
                supports_trash: true,
                supports_file_id: true,
                supports_atomic_replace: true,
            }
        }
        #[cfg(target_os = "android")]
        {
            Self {
                storage_kind: StorageKind::AndroidShared,
                case_sensitive: false,
                mtime_granularity_ns: 1_000_000_000,
                supports_set_mtime: true,
                supports_unix_mode: false,
                supports_symlinks: false,
                supports_trash: false,
                supports_file_id: false,
                supports_atomic_replace: true,
            }
        }
        #[cfg(target_os = "ios")]
        {
            Self {
                storage_kind: StorageKind::ScopedVirtual,
                case_sensitive: false,
                mtime_granularity_ns: 1,
                supports_set_mtime: true,
                supports_unix_mode: false,
                supports_symlinks: false,
                supports_trash: false,
                supports_file_id: false,
                supports_atomic_replace: true,
            }
        }
        #[cfg(not(any(windows, target_os = "android", target_os = "ios")))]
        {
            Self {
                storage_kind: StorageKind::NativePosix,
                case_sensitive: cfg!(target_os = "linux"),
                mtime_granularity_ns: 1,
                supports_set_mtime: true,
                supports_unix_mode: true,
                supports_symlinks: true,
                supports_trash: true,
                supports_file_id: true,
                supports_atomic_replace: true,
            }
        }
    }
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

    // --- v2 Unified Full-Duplex Pipelined Data Plane ---
    TransferOpen = 60,
    FetchOpen = 61,
    FileInline = 62,
    FileBegin = 63,
    FileChunk = 64,
    FileCommit = 65,
    FileReceipt = 66,
    CreditGrant = 67,
    ResumeQuery = 68,
    ResumeInfo = 69,
    DeltaSigReq = 70,
    DeltaSigResp = 71,
    DeltaPatchFrame = 72,
    StreamRelease = 73,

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
            60 => Self::TransferOpen,
            61 => Self::FetchOpen,
            62 => Self::FileInline,
            63 => Self::FileBegin,
            64 => Self::FileChunk,
            65 => Self::FileCommit,
            66 => Self::FileReceipt,
            67 => Self::CreditGrant,
            68 => Self::ResumeQuery,
            69 => Self::ResumeInfo,
            70 => Self::DeltaSigReq,
            71 => Self::DeltaSigResp,
            72 => Self::DeltaPatchFrame,
            73 => Self::StreamRelease,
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

/// Process counters for isolated loopback benchmarks, counting frames and wire bytes
/// after compression (excluding TLS and TCP framing).
/// Compiled out as a zero-cost no-op in release builds unless `traffic-stats` is enabled.
pub mod traffic {
    #[cfg(any(test, feature = "traffic-stats"))]
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    #[cfg(any(test, feature = "traffic-stats"))]
    static COUNTS: [AtomicU64; 256] = [const { AtomicU64::new(0) }; 256];
    #[cfg(any(test, feature = "traffic-stats"))]
    static BYTES: AtomicU64 = AtomicU64::new(0);

    #[inline(always)]
    pub fn record(kind: super::MsgType, bytes: usize) {
        #[cfg(any(test, feature = "traffic-stats"))]
        {
            COUNTS[kind as usize].fetch_add(1, Relaxed);
            BYTES.fetch_add(bytes as u64, Relaxed);
        }
        #[cfg(not(any(test, feature = "traffic-stats")))]
        {
            let _ = (kind, bytes);
        }
    }

    pub fn take() -> (u64, u64, Vec<(super::MsgType, u64)>) {
        #[cfg(any(test, feature = "traffic-stats"))]
        {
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
        #[cfg(not(any(test, feature = "traffic-stats")))]
        {
            (0, 0, Vec::new())
        }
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

/// Write `hdr` followed by `payload` via `write_vectored` so buffered/TLS writers coalesce
/// the 12-byte header with the start of `payload` instead of emitting a runt 12-byte TLS record.
fn write_all_vectored_pair(w: &mut impl Write, hdr: &[u8], payload: &[u8]) -> std::io::Result<()> {
    let mut h = hdr;
    let mut p = payload;
    while !h.is_empty() || !p.is_empty() {
        let res = if !h.is_empty() {
            w.write_vectored(&[IoSlice::new(h), IoSlice::new(p)])
        } else {
            w.write(p)
        };
        let n = match res {
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "failed to write whole vectored frame",
            ));
        }
        if n < h.len() {
            h = &h[n..];
        } else {
            let rem = n - h.len();
            h = &[];
            p = &p[rem..];
        }
    }
    Ok(())
}

/// Pre-compress `payload` into a ready-to-write framed buffer `[Header | raw_len | lz4_body]`
/// on a producer thread so LZ4 runs in parallel with TLS encryption/socket I/O and never compresses twice.
pub fn try_build_lz4_frame(
    msg_type: MsgType,
    mut flags: u16,
    stream_id: u32,
    payload: &[u8],
) -> Result<Option<Vec<u8>>> {
    ensure!(
        payload.len() <= MAX_UNCOMPRESSED_LEN,
        "联机数据帧解压前长度超出 32 MiB 上限（{} 字节）",
        payload.len()
    );
    let Some(mut buf) = lz4::compress_prefixed_if_smaller(payload, HEADER_LEN + 4) else {
        return Ok(None);
    };
    let wire_len = buf.len() - HEADER_LEN;
    ensure!(
        wire_len <= MAX_FRAME_LEN,
        "联机数据帧超出 16 MiB 上限（{wire_len} 字节）"
    );
    flags |= FLAG_LZ4;
    buf[0] = FRAME_MAGIC;
    buf[1] = msg_type as u8;
    buf[2..4].copy_from_slice(&flags.to_le_bytes());
    buf[4..8].copy_from_slice(&stream_id.to_le_bytes());
    buf[8..12].copy_from_slice(&(wire_len as u32).to_le_bytes());
    buf[HEADER_LEN..HEADER_LEN + 4].copy_from_slice(&(payload.len() as u32).to_le_bytes());
    Ok(Some(buf))
}

/// Write a frame already built by `try_build_lz4_frame` directly to the stream.
pub fn queue_preframed(w: &mut impl Write, msg_type: MsgType, wire_frame: &[u8]) -> Result<()> {
    traffic::record(msg_type, wire_frame.len());
    w.write_all(wire_frame)?;
    Ok(())
}

/// Append one independently decodable frame to a buffered stream.
/// Callers flush before waiting for credits or end of stream.
pub fn queue_payload(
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
    traffic::record(msg_type, HEADER_LEN + wire_len);

    if let Some(mut buf) = compressed {
        buf[..HEADER_LEN].copy_from_slice(&hdr);
        buf[HEADER_LEN..HEADER_LEN + 4].copy_from_slice(&(payload.len() as u32).to_le_bytes());
        w.write_all(&buf)?;
    } else if wire_len <= 2048 {
        let mut buf = [0u8; HEADER_LEN + 2048];
        buf[..HEADER_LEN].copy_from_slice(&hdr);
        buf[HEADER_LEN..HEADER_LEN + wire_len].copy_from_slice(payload);
        w.write_all(&buf[..HEADER_LEN + wire_len])?;
    } else {
        write_all_vectored_pair(w, &hdr, payload)?;
    }
    Ok(())
}

pub fn read_frame(r: &mut impl Read) -> Result<Frame> {
    read_frame_with_pool(r, |_| None)
}

/// Read one pre-authentication frame with tight caps on both wire and decompressed payload
/// sizes so unauthenticated peers cannot trigger 32 MiB LZ4 memory amplification.
pub fn read_frame_capped(
    r: &mut impl Read,
    max_wire_len: usize,
    max_uncompressed_len: usize,
) -> Result<Frame> {
    let mut hdr = [0u8; HEADER_LEN];
    r.read_exact(&mut hdr)?;
    read_frame_after_header_capped(r, hdr, max_wire_len, max_uncompressed_len, |_| None)
}

/// Read one frame, optionally borrowing a pre-allocated buffer from `take_buf` for large
/// uncompressed frames (`FileChunk`) to avoid per-chunk heap allocation and zero-fill.
pub fn read_frame_with_pool(
    r: &mut impl Read,
    take_buf: impl FnMut(usize) -> Option<Vec<u8>>,
) -> Result<Frame> {
    let mut hdr = [0u8; HEADER_LEN];
    r.read_exact(&mut hdr)?;
    read_frame_after_header_with_pool(r, hdr, take_buf)
}

pub fn read_frame_after_header(r: &mut impl Read, hdr: [u8; HEADER_LEN]) -> Result<Frame> {
    read_frame_after_header_with_pool(r, hdr, |_| None)
}

thread_local! {
    static LZ4_RX_SCRATCH: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
}

pub fn read_frame_after_header_with_pool(
    r: &mut impl Read,
    hdr: [u8; HEADER_LEN],
    take_buf: impl FnMut(usize) -> Option<Vec<u8>>,
) -> Result<Frame> {
    read_frame_after_header_capped(r, hdr, MAX_FRAME_LEN, MAX_UNCOMPRESSED_LEN, take_buf)
}

fn read_frame_after_header_capped(
    r: &mut impl Read,
    hdr: [u8; HEADER_LEN],
    max_wire_len: usize,
    max_uncompressed_len: usize,
    mut take_buf: impl FnMut(usize) -> Option<Vec<u8>>,
) -> Result<Frame> {
    ensure!(hdr[0] == FRAME_MAGIC, "联机协议魔数无效");
    let msg_type = MsgType::from_u8(hdr[1])?;
    let flags = u16::from_le_bytes([hdr[2], hdr[3]]);
    let stream_id = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]);
    let body_len = u32::from_le_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]) as usize;
    let wire_cap = max_wire_len.min(MAX_FRAME_LEN);
    let raw_cap = max_uncompressed_len.min(MAX_UNCOMPRESSED_LEN);
    ensure!(
        body_len <= wire_cap,
        "收到超出上限的联机帧（{body_len} 字节）"
    );

    let payload = if body_len == 0 {
        ensure!(flags & FLAG_LZ4 == 0, "LZ4 压缩帧缺少原始长度");
        Vec::new()
    } else if flags & FLAG_LZ4 != 0 {
        ensure!(body_len >= 4, "LZ4 压缩帧缺少原始长度");
        LZ4_RX_SCRATCH.with(|cell| -> Result<Vec<u8>> {
            let mut scratch = cell.borrow_mut();
            if scratch.len() < body_len {
                scratch.resize(body_len, 0);
            }
            let body = &mut scratch[..body_len];
            let read_res = r.read_exact(body);
            if let Err(e) = read_res {
                if scratch.capacity() > 2 * 1024 * 1024 {
                    scratch.clear();
                    scratch.shrink_to(2 * 1024 * 1024);
                }
                return Err(e.into());
            }
            let expected_len = u32::from_le_bytes([body[0], body[1], body[2], body[3]]) as usize;
            ensure!(
                expected_len <= raw_cap,
                "LZ4 声明解压长度超限（{expected_len} 字节）"
            );
            let mut decoded = take_buf(expected_len).unwrap_or_default();
            let dec_res = lz4::decompress_into(&body[4..], expected_len, &mut decoded);
            if scratch.capacity() > 2 * 1024 * 1024 {
                scratch.clear();
                scratch.shrink_to(2 * 1024 * 1024);
            }
            dec_res?;
            ensure!(decoded.len() == expected_len, "LZ4 解压后长度不匹配");
            Ok(decoded)
        })?
    } else {
        let mut body = if let Some(mut recycled) = take_buf(body_len) {
            if recycled.len() < body_len {
                recycled.resize(body_len, 0);
            } else {
                recycled.truncate(body_len);
            }
            recycled
        } else {
            vec![0u8; body_len]
        };
        r.read_exact(&mut body)?;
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
    pub capabilities: u64,
    pub device_id: String,
    pub device_name: String,
    pub os: PeerOs,
    #[serde(default)]
    pub form: DeviceForm,
    pub app_version: String,
    #[serde(default)]
    pub listen_port: u16,
    #[serde(default)]
    pub client_trusts_peer: bool,
    /// Local transfer memory ceiling in bytes for mutual budget negotiation.
    #[serde(default)]
    pub max_buffer_bytes: u32,
    /// Local preferred maximum parallel data lanes (e.g. 6 on desktop, 4 on mobile).
    #[serde(default)]
    pub max_lanes: u8,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HelloAckMsg {
    pub protocol_version: u8,
    pub capabilities: u64,
    pub device_id: String,
    pub device_name: String,
    pub os: PeerOs,
    #[serde(default)]
    pub form: DeviceForm,
    pub app_version: String,
    pub authorized: bool,
    pub read_only: bool,
    pub restricted: bool,
    pub session_token: String,
    /// Peer's transfer memory ceiling in bytes for mutual budget negotiation.
    #[serde(default)]
    pub max_buffer_bytes: u32,
    /// Peer's preferred maximum parallel data lanes.
    #[serde(default)]
    pub max_lanes: u8,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PairRequestMsg {
    pub device_name: String,
    pub os: PeerOs,
    #[serde(default)]
    pub form: DeviceForm,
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
    /// When false (v2 data lanes), client immediately pipelines the first transfer frame
    /// without waiting for `DataAuthAck` (saves 1 full RTT per lane).
    #[serde(default)]
    pub expect_ack: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LaneKind {
    /// Unified v2 full-duplex transfer lane (handles both small and large files).
    Transfer,
    /// Control stream replacement after network interruption.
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
    Music,
    Videos,
    Camera,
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
    #[serde(default)]
    pub form: DeviceForm,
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
    #[serde(default)]
    pub ancestor_id: Option<(u64, u64)>,
    pub missing_suffix: Vec<String>,
    pub os: PeerOs,
    pub medium: Medium,
    pub case_sensitive: bool,
    pub mtime_granularity_ns: u32,
    pub free_bytes: u64,
    pub read_only: bool,
    #[serde(default)]
    pub capabilities: RootCapabilities,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ScanTreeReq {
    pub root_path: String,
    pub filters: Filters,
    pub link_mode: LinkMode,
    pub need_file_id: bool,
    pub sub_path: String,
    #[serde(default)]
    pub non_recursive: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BatchHashReq {
    pub root_path: String,
    pub items: Vec<HashItemReq>,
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
    #[serde(default)]
    pub require_absent: bool,
    #[serde(default)]
    pub continue_on_error: bool,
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
    #[serde(default)]
    pub continue_on_error: bool,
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

// --- v2 Unified Full-Duplex Transfer Payloads ---

/// Opens a unified upload pipeline on a data lane. Both small files (`FileInline`) and
/// large files (`FileBegin` -> `FileChunk` / `DeltaPatchFrame` -> `FileCommit`) flow
/// through the same full-duplex lane without per-file RTT or commit bubbles.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TransferOpenReq {
    pub retry: bool,
    #[serde(default)]
    pub retain: bool,
    #[serde(default)]
    pub verify: bool,
    #[serde(default)]
    pub continue_on_error: bool,
    #[serde(default)]
    pub expected: HashMap<u32, FileExpectation>,
    pub root_path: String,
    pub deletion: Deletion,
    pub version_folder: String,
    pub version_style: Style,
    pub timestamp_tag: String,
    /// Deduplicated directory table: index = dir_id (0 = root "").
    pub dirs: Vec<String>,
    /// Initial sender window budget (bytes) for this lane.
    #[serde(default)]
    pub initial_window_bytes: u32,
}

/// Opens a unified download pipeline on a data lane. Handles both small files (returned as
/// `FileInline`) and large files (returned as `FileBegin` + `FileChunk` + `FileCommit`),
/// with optional per-item resume offsets and asynchronous `CreditGrant` backpressure.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FetchOpenReq {
    pub window_bytes: u32,
    pub root_path: String,
    pub dirs: Vec<String>,
    pub files: Vec<FetchItem>,
    #[serde(default = "default_true")]
    pub allow_lz4: bool,
    #[serde(default)]
    pub continue_on_error: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FetchItem {
    pub op_id: u32,
    pub dir_id: u32,
    pub name: String,
    pub offset: u64,
    #[serde(default)]
    pub expected_file_id: u64,
    pub source: DownloadSource,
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

/// Sent ONLY on reconnect/retry of an interrupted large file (0 RTT on fresh transfers).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ResumeQueryReq {
    #[serde(default)]
    pub stream_id: u32,
    pub root_path: String,
    pub rel_path: String,
    pub transfer_token: String,
    pub expected_size: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ResumeInfoResp {
    /// Already committed & published? Return the retained outcome immediately.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed: Option<BatchOpOutcome>,
    /// Non-zero if receiver still holds an in-progress stage with retained `XxHash3_128` state.
    pub resume_offset: u64,
    /// Digest of the trailing up to 64 KiB for integrity confirmation before resuming.
    pub resume_tail_hash: Option<[u8; 16]>,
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
    pub fn rest(&self) -> &'a [u8] {
        &self.buf[self.pos..]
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

// --- v2 Compact Large-File Pipeline Records ---

pub const BEGIN_FLAG_REPLACE: u8 = 1 << 0;
pub const BEGIN_FLAG_DELTA: u8 = 1 << 1;
pub const BEGIN_FLAG_RESET_OFFSET: u8 = 1 << 2;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileBeginRecord {
    pub op_id: u32,
    pub dir_id: u32,
    pub name: String,
    pub size: u64,
    pub mtime_sec: i64,
    pub mtime_nsec: u32,
    pub mode: u32,
    pub file_id: u64,
    pub flags: u8,
    pub resume_offset: u64,
    pub transfer_token: String,
}

pub fn encode_file_begin(rec: &FileBeginRecord) -> Vec<u8> {
    let mut w = BinWriter::with_capacity(64 + rec.name.len() + rec.transfer_token.len());
    w.put_u32(rec.op_id);
    w.put_varu64(rec.dir_id as u64);
    w.put_str(&rec.name);
    w.put_varu64(rec.size);
    w.put_vari64(rec.mtime_sec);
    w.put_varu64(rec.mtime_nsec as u64);
    w.put_varu64(rec.mode as u64);
    w.put_varu64(rec.file_id);
    w.put_u8(rec.flags);
    w.put_varu64(rec.resume_offset);
    w.put_str(&rec.transfer_token);
    w.into_inner()
}

pub fn decode_file_begin(bytes: &[u8]) -> Result<FileBeginRecord> {
    let mut r = BinReader::new(bytes);
    let op_id = r.get_u32()?;
    let dir_id = u32::try_from(r.get_varu64()?)?;
    let name = r.get_str()?;
    let size = r.get_varu64()?;
    let mtime_sec = r.get_vari64()?;
    let mtime_nsec = u32::try_from(r.get_varu64()?)?;
    let mode = u32::try_from(r.get_varu64()?)?;
    let file_id = r.get_varu64()?;
    let flags = r.get_u8()?;
    let resume_offset = r.get_varu64()?;
    let transfer_token = r.get_str()?;
    ensure!(valid_name(&name), "联机大文件名无效");
    ensure!(mtime_nsec < 1_000_000_000, "远程修改时间无效");
    ensure!(resume_offset <= size, "续传偏移超过文件大小");
    ensure!(r.remaining() == 0, "FileBegin 包含多余数据");
    Ok(FileBeginRecord {
        op_id,
        dir_id,
        name,
        size,
        mtime_sec,
        mtime_nsec,
        mode,
        file_id,
        flags,
        resume_offset,
        transfer_token,
    })
}

/// Binary layout of `FileChunk`: `op_id: u32 (LE)` + `offset: u64 (LE)` + raw chunk bytes.
/// Fixed 12-byte header lets receiver slice `payload[12..]` with zero extra allocation!
pub const FILE_CHUNK_HDR_LEN: usize = 12;

pub fn encode_file_chunk_into(dst: &mut Vec<u8>, op_id: u32, offset: u64, data: &[u8]) {
    dst.clear();
    dst.reserve(FILE_CHUNK_HDR_LEN + data.len());
    dst.extend_from_slice(&op_id.to_le_bytes());
    dst.extend_from_slice(&offset.to_le_bytes());
    dst.extend_from_slice(data);
}

pub fn decode_file_chunk(payload: &[u8]) -> Result<(u32, u64, &[u8])> {
    ensure!(payload.len() >= FILE_CHUNK_HDR_LEN, "FileChunk 头部不完整");
    let op_id = u32::from_le_bytes(payload[0..4].try_into()?);
    let offset = u64::from_le_bytes(payload[4..12].try_into()?);
    Ok((op_id, offset, &payload[12..]))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileCommitRecord {
    pub op_id: u32,
    pub total_size: u64,
    pub xxh3_128: [u8; 16],
}

pub fn encode_file_commit(rec: &FileCommitRecord) -> Vec<u8> {
    let mut out = Vec::with_capacity(28);
    out.extend_from_slice(&rec.op_id.to_le_bytes());
    out.extend_from_slice(&rec.total_size.to_le_bytes());
    out.extend_from_slice(&rec.xxh3_128);
    out
}

pub fn decode_file_commit(bytes: &[u8]) -> Result<FileCommitRecord> {
    ensure!(bytes.len() == 28, "FileCommit 长度无效");
    Ok(FileCommitRecord {
        op_id: u32::from_le_bytes(bytes[0..4].try_into()?),
        total_size: u64::from_le_bytes(bytes[4..12].try_into()?),
        xxh3_128: bytes[12..28].try_into()?,
    })
}

/// Asynchronous credit grant frame payload (`bytes_delta: u32`, `window_ceiling: u32`).
/// `window_ceiling == 0` means keep current window ceiling.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CreditGrantRecord {
    pub bytes_delta: u32,
    pub window_ceiling: u32,
}

pub fn encode_credit_grant(rec: CreditGrantRecord) -> [u8; 8] {
    let mut out = [0u8; 8];
    out[0..4].copy_from_slice(&rec.bytes_delta.to_le_bytes());
    out[4..8].copy_from_slice(&rec.window_ceiling.to_le_bytes());
    out
}

pub fn decode_credit_grant(bytes: &[u8]) -> Result<CreditGrantRecord> {
    ensure!(bytes.len() == 8, "CreditGrant 长度无效");
    Ok(CreditGrantRecord {
        bytes_delta: u32::from_le_bytes(bytes[0..4].try_into()?),
        window_ceiling: u32::from_le_bytes(bytes[4..8].try_into()?),
    })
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
            rel_path.is_empty() || rel_path.split('/').all(valid_name),
            "联机目录相对路径无效"
        );
        let rule_count = r.get_varu64()?;
        ensure!(rule_count <= 8, "忽略文件数量无效");
        let mut rules = Vec::with_capacity(rule_count as usize);
        for _ in 0..rule_count {
            let name = r.get_str()?;
            ensure!(
                name == "CACHEDIR.TAG" || IGNORE_FILES.iter().any(|(n, _)| name == *n),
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
            ensure!(
                (name.is_empty() && flags == SCAN_FLAG_SCAN_ERROR) || valid_name(&name),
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

// --- Small-File Inline Record (`FileInline`) & Asynchronous Receipt (`FileReceipt`) ---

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

    pub fn into_parts(self) -> (Vec<u8>, usize) {
        (self.payload, self.data_start)
    }
}

pub fn encode_stream_file(
    input: &mut impl Read,
    op_id: u32,
    dir_id: u32,
    name: &str,
    modified: (i64, u32),
    mode: u32,
    size: u64,
) -> Result<(Vec<u8>, [u8; 16])> {
    ensure!(size <= SMALL_FILE_THRESHOLD, "联机小文件超过大小限制");
    let size_usize = size as usize;
    // Allocate 1 extra sentinel byte so EOF verification completes inside the same `read()`
    // syscall as the file body (1 syscall instead of 2 for every small file!).
    let mut w = BinWriter::with_capacity(64 + name.len() + size_usize + 1);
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
    payload.resize(data_start + size_usize + 1, 0);
    let mut filled = 0usize;
    while filled <= size_usize {
        match input.read(&mut payload[data_start + filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        }
    }
    ensure!(filled == size_usize, "读取时文件长度改变：{name}");
    payload.truncate(data_start + size_usize);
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
    ensure!(valid_name(&name), "联机文件名无效");
    ensure!(mtime_nsec < 1_000_000_000, "远程修改时间无效");
    ensure!(
        r.remaining() == 0 && size as u64 <= SMALL_FILE_THRESHOLD,
        "联机小文件记录无效"
    );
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
    } else if it.archive.is_some() && !it.error.is_empty() {
        5u8
    } else if it.skipped && !it.error.is_empty() {
        6u8
    } else if !it.error.is_empty() {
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
        if let Some(a) = &it.archive {
            w.put_varu64(u64::from(a.offset));
            w.put_fixed(&a.hash);
        }
        if matches!(status, 4..=6) {
            w.put_str(&it.error);
        }
    } else {
        w.put_str(&it.error);
    }
}

pub fn decode_batch_ack(bytes: &[u8]) -> Result<Vec<BatchOpOutcome>> {
    let mut r = BinReader::new(bytes);
    let n = usize::try_from(r.get_varu64()?)?;
    ensure!(n <= 100_000, "FileReceipt 条目数超限");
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
    ensure!(status <= 6, "无效的批量确认状态");
    let ok = status != 0;
    let skipped = matches!(status, 2 | 6);
    if ok {
        let published_mtime_sec = r.get_vari64()?;
        let published_mtime_nsec = u32::try_from(r.get_varu64()?)?;
        ensure!(published_mtime_nsec < 1_000_000_000, "无效的批量确认时间");
        let published_file_id = r.get_varu64()?;
        let archive = if matches!(status, 3 | 5) {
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
            error: if matches!(status, 4..=6) {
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeltaOp<'a> {
    CopyOld { offset: u64, len: u32 },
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
    fn v2_protocol_checks_version_and_pipeline_capability() {
        let caps = local_capabilities();
        check_protocol(PROTOCOL_VERSION, caps).unwrap();
        check_protocol(PROTOCOL_VERSION, caps | (1u64 << 63)).unwrap();
        assert!(check_protocol(1, caps).is_err());
        assert!(check_protocol(PROTOCOL_VERSION, caps & !CAP_V2_PIPELINE).is_err());
        assert!(check_protocol(PROTOCOL_VERSION + 1, caps).is_err());
    }

    #[test]
    fn v2_large_file_pipeline_records_roundtrip() {
        let begin = FileBeginRecord {
            op_id: 42,
            dir_id: 3,
            name: "video.mp4".into(),
            size: 500_000_000,
            mtime_sec: 1_750_000_000,
            mtime_nsec: 123_456_789,
            mode: 0o644,
            file_id: 9999,
            flags: BEGIN_FLAG_REPLACE,
            resume_offset: 64 * 1024 * 1024,
            transfer_token: "tok-abc123".into(),
        };
        let enc = encode_file_begin(&begin);
        assert_eq!(decode_file_begin(&enc).unwrap(), begin);

        let mut chunk_buf = Vec::new();
        encode_file_chunk_into(&mut chunk_buf, 42, 1024 * 1024, b"payload-bytes");
        let (op_id, offset, data) = decode_file_chunk(&chunk_buf).unwrap();
        assert_eq!(
            (op_id, offset, data),
            (42, 1024 * 1024, b"payload-bytes".as_slice())
        );

        let commit = FileCommitRecord {
            op_id: 42,
            total_size: 500_000_000,
            xxh3_128: [0xAB; 16],
        };
        assert_eq!(
            decode_file_commit(&encode_file_commit(&commit)).unwrap(),
            commit
        );

        let grant = CreditGrantRecord {
            bytes_delta: 4 * 1024 * 1024,
            window_ceiling: 32 * 1024 * 1024,
        };
        assert_eq!(
            decode_credit_grant(&encode_credit_grant(grant)).unwrap(),
            grant
        );
    }

    #[test]
    fn frame_roundtrip_with_lz4() {
        let payload = b"ShadowFileSync v2 fast framing payload! ".repeat(200);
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
}
