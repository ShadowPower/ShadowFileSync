//! Fast pure-Rust LZ4 block compression and decompression with strict bounds checking.
//! Implements the standard LZ4 block format for high-throughput LAN metadata and small-file framing.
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
#[cfg(test)]
pub fn compress(src: &[u8]) -> Vec<u8> {
    compress_with_prefix(src, 0)
}

fn compress_with_prefix(src: &[u8], prefix: usize) -> Vec<u8> {
    if src.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(prefix + src.len() + (src.len() / 255) + 16);
    out.resize(prefix, 0);
    if src.len() < MF_LIMIT {
        emit_last_literals(&mut out, src);
        return out;
    }

    LZ4_TABLE.with(|cell| {
        let mut scratch = cell.borrow_mut();
        let epoch = scratch.begin(src.len());
        let table = &mut *scratch.entries;
        let mut pos = 0usize;
        let mut anchor = 0usize;
        let mflimit = src.len() - MF_LIMIT;
        let match_limit = src.len() - LAST_LITERALS;

        // Seed position 0 in hash table and advance to 1.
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

            // Extend match backwards while possible.
            while pos > anchor && match_pos > 0 && src[pos - 1] == src[match_pos - 1] {
                pos -= 1;
                match_pos -= 1;
            }

            // Extend match forwards up to match_limit.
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
            let offset = (pos - match_pos) as u16;
            let ml_code = match_len - MIN_MATCH;

            let token = ((lit_len.min(15) as u8) << 4) | (ml_code.min(15) as u8);
            out.push(token);
            if lit_len >= 15 {
                write_len(&mut out, lit_len - 15);
            }
            out.extend_from_slice(&src[anchor..pos]);
            out.extend_from_slice(&offset.to_le_bytes());
            if ml_code >= 15 {
                write_len(&mut out, ml_code - 15);
            }

            pos += match_len;
            anchor = pos;
            if pos <= mflimit {
                table[hash4(read_u32_le(src, pos - 2))] = epoch + (pos - 2) as u32;
            }
        }

        emit_last_literals(&mut out, &src[anchor..]);
    });
    out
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

/// Decompress an LZ4 block with a strict maximum output size cap.
pub fn decompress(src: &[u8], max_output: usize) -> Result<Vec<u8>> {
    if src.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::with_capacity(max_output.min(4 * 1024 * 1024));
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

        let start = out.len() - offset;
        if offset >= match_len {
            out.extend_from_within(start..start + match_len);
        } else {
            // Copy whole repetitions of the available prefix, doubling
            // the usable length each time even for a one-byte run.
            out.reserve(match_len);
            let mut remaining = match_len;
            while remaining > 0 {
                let n = remaining.min(out.len() - start);
                out.extend_from_within(start..start + n);
                remaining -= n;
            }
        }
    }

    if pos != src.len() {
        bail!("LZ4 块尾部存在未解析数据");
    }
    Ok(out)
}

/// Compress only if the result shrinks the payload by at least 12%.
pub fn compress_if_smaller(src: &[u8]) -> Option<Vec<u8>> {
    compress_prefixed_if_smaller(src, 0)
}

/// Reserve header space so the caller can send the block in a single write.
pub fn compress_prefixed_if_smaller(src: &[u8], prefix: usize) -> Option<Vec<u8>> {
    if src.len() < 128 {
        return None;
    }
    let compressed = compress_with_prefix(src, prefix);
    if (compressed.len() - prefix) * 100 < src.len() * 88 {
        Some(compressed)
    } else {
        None
    }
}

/// Quick check whether a filename is an already-compressed format where LZ4 wastes CPU.
pub fn is_precompressed_name(name: &str) -> bool {
    let Some((_, ext)) = name.rsplit_once('.') else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "zip"
            | "gz"
            | "tgz"
            | "bz2"
            | "xz"
            | "zst"
            | "lz4"
            | "7z"
            | "rar"
            | "jpg"
            | "jpeg"
            | "png"
            | "webp"
            | "heic"
            | "heif"
            | "avif"
            | "gif"
            | "mp4"
            | "mkv"
            | "mov"
            | "avi"
            | "webm"
            | "m4v"
            | "mp3"
            | "aac"
            | "m4a"
            | "ogg"
            | "opus"
            | "flac"
            | "pdf"
            | "docx"
            | "xlsx"
            | "pptx"
            | "apk"
            | "ipa"
            | "dmg"
            | "whl"
            | "jar"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_various_payloads() {
        let cases: Vec<Vec<u8>> = vec![
            vec![],
            vec![42],
            b"short".to_vec(),
            b"hello world hello world hello world hello world".to_vec(),
            vec![b'A'; 100_000],
            (0..200_000u32)
                .map(|i| ((i.wrapping_mul(17) ^ (i >> 3)) & 0xff) as u8)
                .collect(),
            b"ShadowFileSync/dir/subdir/file_0001.txt\n".repeat(4000),
        ];
        for data in cases {
            let enc = compress(&data);
            let dec = decompress(&enc, data.len().max(1)).unwrap();
            assert_eq!(dec, data);
        }
    }

    #[test]
    fn rejects_corrupt_and_oversized_inputs() {
        // Zero offset is invalid
        assert!(decompress(&[0x10, b'a', 0x00, 0x00], 1024).is_err());
        // Offset larger than current output
        assert!(decompress(&[0x10, b'a', 0x05, 0x00], 1024).is_err());
        // Truncated literal
        assert!(decompress(&[0x50, b'a', b'b'], 1024).is_err());
        // Output exceeds cap
        let big = compress(&vec![b'x'; 50_000]);
        assert!(decompress(&big, 1024).is_err());
    }

    #[test]
    fn precompressed_extension_detection() {
        assert!(is_precompressed_name("photo.JPG"));
        assert!(is_precompressed_name("archive.tar.zst"));
        assert!(!is_precompressed_name("notes.txt"));
        assert!(!is_precompressed_name("Makefile"));
    }

    #[test]
    fn thread_local_scratch_table_wraps_epoch_cleanly() {
        LZ4_TABLE.with(|cell| {
            cell.borrow_mut().epoch = u32::MAX - 64;
        });
        let a = b"alpha-beta-gamma-delta-".repeat(128);
        let b = b"1234567890-repeating-block-".repeat(128);
        for data in [&a, &b, &a] {
            let enc = compress(data);
            assert_eq!(decompress(&enc, data.len()).unwrap(), *data);
        }
    }
}
