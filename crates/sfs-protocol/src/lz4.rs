//! Fast pure-Rust LZ4 block compression and decompression with strict bounds checking.
//! Implements the standard LZ4 block format for high-throughput LAN metadata and file framing.
use anyhow::{Result, bail, ensure};
use std::cell::RefCell;

const MIN_MATCH: usize = 4;
const LAST_LITERALS: usize = 5;
const MF_LIMIT: usize = 12;
const HASH_LOG: usize = 14;
const HASH_SIZE: usize = 1 << HASH_LOG;
const MAX_DISTANCE: usize = 65535;

struct ScratchTable {
    epoch: u32,
    entries: Box<[u32; HASH_SIZE]>,
}

impl ScratchTable {
    fn new() -> Self {
        Self {
            epoch: 1,
            entries: vec![0u32; HASH_SIZE].into_boxed_slice().try_into().unwrap(),
        }
    }

    fn begin(&mut self, len: usize) -> u32 {
        let span = u32::try_from(len).unwrap_or(u32::MAX).saturating_add(1);
        if self.epoch.checked_add(span).is_none() {
            self.entries.fill(0);
            self.epoch = 1;
        }
        let epoch = self.epoch;
        self.epoch = epoch.wrapping_add(span);
        epoch
    }
}

thread_local! {
    static LZ4_TABLE: RefCell<ScratchTable> = RefCell::new(ScratchTable::new());
    static LZ4_OUT: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

#[inline(always)]
fn read_u32_le(src: &[u8], pos: usize) -> u32 {
    u32::from_le_bytes([src[pos], src[pos + 1], src[pos + 2], src[pos + 3]])
}

#[inline(always)]
fn hash4(v: u32) -> usize {
    ((v.wrapping_mul(2654435761)) >> (32 - HASH_LOG)) as usize
}

#[inline(always)]
fn write_len(out: &mut Vec<u8>, mut len: usize) {
    while len >= 255 {
        out.push(255);
        len -= 255;
    }
    out.push(len as u8);
}

/// Compress `src` using the standard LZ4 block format.
pub fn compress(src: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let _ = compress_with_prefix_into(src, 0, usize::MAX, &mut out);
    out
}

/// Compress `src` into `out` reserving `prefix` leading zero bytes.
/// Returns `false` and aborts early if the output reaches `max_out` bytes,
/// avoiding wasted CPU and allocations on incompressible data.
fn compress_with_prefix_into(
    src: &[u8],
    prefix: usize,
    max_out: usize,
    out: &mut Vec<u8>,
) -> bool {
    out.clear();
    if src.is_empty() {
        return prefix <= max_out;
    }
    let reserve_len = if max_out == usize::MAX {
        prefix + src.len() + (src.len() / 255) + 16
    } else {
        max_out.saturating_add(64)
    };
    if out.capacity() < reserve_len {
        out.reserve(reserve_len);
    }
    out.resize(prefix, 0);
    if src.len() < MF_LIMIT {
        emit_last_literals(out, src);
        return out.len() <= max_out;
    }

    LZ4_TABLE.with(|cell| {
        let mut scratch = cell.borrow_mut();
        let epoch = scratch.begin(src.len());
        let table = &mut *scratch.entries;
        let mut pos = 0usize;
        let mut anchor = 0usize;
        let mflimit = src.len() - MF_LIMIT;
        let match_limit = src.len() - LAST_LITERALS;

        table[hash4(read_u32_le(src, 0))] = epoch;
        pos += 1;

        while pos <= mflimit {
            let mut step = 1usize;
            let mut search_match_nb = 1usize << 6;
            let mut match_pos = 0usize;
            let mut found = false;

            while pos <= mflimit {
                let seq = read_u32_le(src, pos);
                let h = hash4(seq);
                let stored = table[h];
                table[h] = epoch + pos as u32;
                if stored >= epoch {
                    let candidate = (stored - epoch) as usize;
                    if pos > candidate
                        && pos - candidate <= MAX_DISTANCE
                        && read_u32_le(src, candidate) == seq
                    {
                        match_pos = candidate;
                        found = true;
                        break;
                    }
                }
                pos += step;
                search_match_nb += 1;
                step = search_match_nb >> 6;
            }

            if !found {
                break;
            }

            while pos > anchor && match_pos > 0 && src[pos - 1] == src[match_pos - 1] {
                pos -= 1;
                match_pos -= 1;
            }

            let mut match_len = MIN_MATCH;
            while pos + match_len + 8 <= match_limit {
                let i = pos + match_len;
                let j = match_pos + match_len;
                let a = u64::from_le_bytes(src[i..i + 8].try_into().unwrap());
                let b = u64::from_le_bytes(src[j..j + 8].try_into().unwrap());
                if a != b {
                    match_len += (a ^ b).trailing_zeros() as usize / 8;
                    break;
                }
                match_len += 8;
            }
            while pos + match_len < match_limit
                && src[pos + match_len] == src[match_pos + match_len]
            {
                match_len += 1;
            }

            let lit_len = pos - anchor;
            if out.len().saturating_add(lit_len + 4) > max_out {
                return false;
            }
            let offset = (pos - match_pos) as u16;
            let ml_code = match_len - MIN_MATCH;

            let token = ((lit_len.min(15) as u8) << 4) | (ml_code.min(15) as u8);
            out.push(token);
            if lit_len >= 15 {
                write_len(out, lit_len - 15);
            }
            out.extend_from_slice(&src[anchor..pos]);
            out.extend_from_slice(&offset.to_le_bytes());
            if ml_code >= 15 {
                write_len(out, ml_code - 15);
            }
            if out.len() > max_out {
                return false;
            }

            pos += match_len;
            anchor = pos;
            if pos <= mflimit {
                table[hash4(read_u32_le(src, pos - 2))] = epoch + (pos - 2) as u32;
            }
        }

        let rem_lits = src.len() - anchor;
        if out.len().saturating_add(rem_lits + 1) > max_out {
            return false;
        }
        emit_last_literals(out, &src[anchor..]);
        out.len() <= max_out
    })
}

fn emit_last_literals(out: &mut Vec<u8>, lits: &[u8]) {
    let lit_len = lits.len();
    let token = (lit_len.min(15) as u8) << 4;
    out.push(token);
    if lit_len >= 15 {
        write_len(out, lit_len - 15);
    }
    out.extend_from_slice(lits);
}

/// Decompress an LZ4 block into `out` (reusing its existing heap capacity) with a strict max cap.
pub fn decompress_into(src: &[u8], max_output: usize, out: &mut Vec<u8>) -> Result<()> {
    out.clear();
    if src.is_empty() {
        return Ok(());
    }
    let want_cap = max_output.min(4 * 1024 * 1024);
    if out.capacity() < want_cap {
        out.reserve(want_cap);
    }
    let mut pos = 0usize;

    while pos < src.len() {
        let token = src[pos];
        pos += 1;

        let mut lit_len = (token >> 4) as usize;
        if lit_len == 15 {
            loop {
                ensure!(pos < src.len(), "LZ4 数据截断（字面量长度）");
                let extra = src[pos] as usize;
                pos += 1;
                lit_len = lit_len
                    .checked_add(extra)
                    .ok_or_else(|| anyhow::anyhow!("LZ4 字面量长度溢出"))?;
                ensure!(
                    out.len().saturating_add(lit_len) <= max_output,
                    "LZ4 解压超出大小上限"
                );
                if extra < 255 {
                    break;
                }
            }
        }

        ensure!(
            pos.checked_add(lit_len).is_some_and(|end| end <= src.len()),
            "LZ4 数据截断（字面量内容）"
        );
        ensure!(
            out.len()
                .checked_add(lit_len)
                .is_some_and(|end| end <= max_output),
            "LZ4 解压超出大小上限"
        );
        out.extend_from_slice(&src[pos..pos + lit_len]);
        pos += lit_len;

        if pos == src.len() {
            break;
        }

        ensure!(pos + 2 <= src.len(), "LZ4 数据截断（偏移量）");
        let offset = u16::from_le_bytes([src[pos], src[pos + 1]]) as usize;
        pos += 2;
        ensure!(offset > 0 && offset <= out.len(), "LZ4 匹配偏移量无效");

        let mut match_len = ((token & 0x0f) as usize) + MIN_MATCH;
        if (token & 0x0f) == 15 {
            loop {
                ensure!(pos < src.len(), "LZ4 数据截断（匹配长度）");
                let extra = src[pos] as usize;
                pos += 1;
                match_len = match_len
                    .checked_add(extra)
                    .ok_or_else(|| anyhow::anyhow!("LZ4 匹配长度溢出"))?;
                ensure!(
                    out.len().saturating_add(match_len) <= max_output,
                    "LZ4 解压超出大小上限"
                );
                if extra < 255 {
                    break;
                }
            }
        }

        ensure!(
            out.len()
                .checked_add(match_len)
                .is_some_and(|end| end <= max_output),
            "LZ4 解压超出大小上限"
        );

        let match_start = out.len() - offset;
        if offset >= match_len {
            out.extend_from_within(match_start..match_start + match_len);
        } else {
            // Non-zeroing doubling copy for overlapping RLE matches
            out.reserve(match_len);
            let mut remaining = match_len;
            let mut span = offset;
            while remaining > 0 {
                let take = span.min(remaining);
                out.extend_from_within(match_start..match_start + take);
                remaining -= take;
                span *= 2;
            }
        }
    }

    if out.len() > max_output {
        bail!("LZ4 解压超出大小上限");
    }
    Ok(())
}

/// Decompress an LZ4 block with a strict maximum output size cap.
pub fn decompress(src: &[u8], max_output: usize) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    decompress_into(src, max_output, &mut out)?;
    Ok(out)
}

/// Compress only if LZ4 shrinks the payload by at least 10% and >= 64 bytes.
pub fn compress_if_smaller(src: &[u8]) -> Option<Vec<u8>> {
    compress_prefixed_if_smaller(src, 0)
}

/// Same as `compress_if_smaller`, reserving `prefix` leading bytes for framing headers.
/// Uses a thread-local scratch buffer and early-aborts incompressible inputs with zero heap allocs.
pub fn compress_prefixed_if_smaller(src: &[u8], prefix: usize) -> Option<Vec<u8>> {
    if src.len() < 256 {
        return None;
    }
    let max_body = (src.len().saturating_sub(65)).min((src.len() * 9).saturating_sub(1) / 10);
    if max_body == 0 {
        return None;
    }
    let max_out = prefix.saturating_add(max_body);
    LZ4_OUT.with(|cell| {
        let mut scratch = cell.borrow_mut();
        let res = if compress_with_prefix_into(src, prefix, max_out, &mut scratch) {
            let body = scratch.len() - prefix;
            if body + 64 < src.len() && body * 10 < src.len() * 9 {
                let mut result = Vec::with_capacity(scratch.len());
                result.extend_from_slice(&scratch);
                Some(result)
            } else {
                None
            }
        } else {
            None
        };
        // Cap long-lived thread-local scratch memory at 2 MiB so huge ScanChunks don't pin 14 MiB.
        if scratch.capacity() > 2 * 1024 * 1024 {
            scratch.clear();
            scratch.shrink_to(2 * 1024 * 1024);
        }
        res
    })
}

/// Skip LZ4 compression on already-compressed media, archive, disk image, model, and mobile formats.
pub fn is_precompressed_name(name: &str) -> bool {
    let Some((_, ext)) = name.rsplit_once('.') else {
        return false;
    };
    let mut lower = [0u8; 16];
    let bytes = ext.as_bytes();
    if bytes.is_empty() || bytes.len() > lower.len() {
        return false;
    }
    for (dst, &b) in lower.iter_mut().zip(bytes) {
        *dst = b.to_ascii_lowercase();
    }
    matches!(
        &lower[..bytes.len()],
        b"zip"
            | b"gz"
            | b"tgz"
            | b"bz2"
            | b"xz"
            | b"zst"
            | b"lz4"
            | b"lzma"
            | b"lzo"
            | b"7z"
            | b"rar"
            | b"br"
            | b"cab"
            | b"msi"
            | b"apk"
            | b"aab"
            | b"xapk"
            | b"apks"
            | b"obb"
            | b"ipa"
            | b"jar"
            | b"whl"
            | b"deb"
            | b"rpm"
            | b"dmg"
            | b"iso"
            | b"img"
            | b"qcow2"
            | b"vmdk"
            | b"nupkg"
            | b"vsix"
            | b"appimage"
            | b"flatpak"
            | b"snap"
            | b"png"
            | b"jpg"
            | b"jpeg"
            | b"webp"
            | b"gif"
            | b"avif"
            | b"heic"
            | b"heif"
            | b"jxl"
            | b"dng"
            | b"cr2"
            | b"nef"
            | b"arw"
            | b"mp4"
            | b"mkv"
            | b"mov"
            | b"webm"
            | b"avi"
            | b"m4v"
            | b"3gp"
            | b"ts"
            | b"m2ts"
            | b"flv"
            | b"wmv"
            | b"mpg"
            | b"mpeg"
            | b"vob"
            | b"ogv"
            | b"mp3"
            | b"aac"
            | b"m4a"
            | b"ogg"
            | b"opus"
            | b"flac"
            | b"wma"
            | b"alac"
            | b"ape"
            | b"wv"
            | b"mka"
            | b"woff"
            | b"woff2"
            | b"pdf"
            | b"docx"
            | b"xlsx"
            | b"pptx"
            | b"odt"
            | b"ods"
            | b"odp"
            | b"epub"
            | b"parquet"
            | b"gguf"
            | b"safetensors"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_text_binary_and_rle_patterns() {
        let cases: Vec<Vec<u8>> = vec![
            Vec::new(),
            b"abc".to_vec(),
            vec![0xAA; 100_000],
            b"ShadowFileSync v2 fast LAN sync protocol! ".repeat(500),
            (0..65536).map(|i| ((i * 37) ^ (i >> 5)) as u8).collect(),
        ];
        for data in cases {
            let enc = compress(&data);
            let dec = decompress(&enc, data.len()).unwrap();
            assert_eq!(dec, data);
        }
    }

    #[test]
    fn precompressed_extension_detection_includes_mobile_formats() {
        for name in ["photo.HEIC", "app.apk", "video.MP4", "archive.zst"] {
            assert!(is_precompressed_name(name), "{name}");
        }
        for name in ["notes.txt", "source.rs", "dump.sql", "README"] {
            assert!(!is_precompressed_name(name), "{name}");
        }
    }
}
