//! Reader for paired FreeFileSync v11 databases. Numeric fields
//! are little-endian. A shared session spans both files and can be reversed.
mod writer;
use super::*;
use flate2::read::ZlibDecoder;
use std::time::UNIX_EPOCH;

const FILE_LIMIT: u64 = 256 * 1024 * 1024;
const EXPANDED_LIMIT: u64 = 512 * 1024 * 1024;
const MAX_ITEMS: usize = 2_000_000;

pub(super) struct Source {
    files: [Database; 2],
    common: Option<Vec<u8>>,
    pub(super) token: Option<Digest>,
    pub(super) imported: bool,
    pub(super) pending: bool,
}

struct Database {
    server: Option<std::sync::Arc<remote::Remote>>,
    path: PathBuf,
    revision: Option<Digest>,
}

impl Database {
    // Keep the bytes only when rebuilding a container. Verification still
    // reads the complete database at each lock and publication boundary.
    fn check(&self, p: &Progress, capture: Option<&mut Vec<u8>>) -> Result<()> {
        if let Some(server) = &self.server {
            let (path, revision) = read_remote(server, p, capture)?;
            ensure!(
                path.as_ref().is_none_or(|v| v == &self.path) && revision == self.revision,
                "远程配对历史已变化，请重新比较"
            );
            return Ok(());
        }
        let path = locate(self.path.parent().unwrap())?;
        let revision = path
            .as_deref()
            .map(|file| read_db(file, p, capture))
            .transpose()?;
        ensure!(
            path.as_ref().is_none_or(|v| v == &self.path) && revision == self.revision,
            "FreeFileSync 同步历史已变化，请重新比较：{}",
            self.path.display()
        );
        Ok(())
    }
}

impl Source {
    pub fn verify(&self, p: &Progress) -> Result<()> {
        let (r0, r1) = rayon::join(
            || self.files[0].check(p, None),
            || self.files[1].check(p, None),
        );
        r0?;
        r1?;
        Ok(())
    }
}

fn token(id: &[u8], a: &[u8], b: &[u8]) -> Digest {
    let parts = [
        transfer::digest(id),
        transfer::digest(a),
        transfer::digest(b),
    ];
    transfer::digest(&parts.concat())
}

// A lead-only opaque session is never a common pair in FreeFileSync.
// Its suffix is the primary session ID. Bind the contents to BOTH streams
// so replacing a pair cannot silently reuse an unrelated hash table.
const HASH_PREFIXES: [&[u8]; 2] = [b"ShadowFileSync/Hash/v1\0", b"ShadowFileSync/LinkHash/v1\0"];

fn bindings(base: Digest) -> [Digest; 2] {
    [base, transfer::digest(&[HASH_PREFIXES[1], &base].concat())]
}

// Preserve the existing revision when no link table is present.
fn shared_token(base: Digest, hashes: [&[u8]; 2]) -> Digest {
    let mut revision = base;
    for (prefix, table) in HASH_PREFIXES.into_iter().zip(hashes) {
        if !table.is_empty() {
            let domain = if prefix == HASH_PREFIXES[0] {
                &[][..]
            } else {
                prefix
            };
            revision = transfer::digest(&[domain, &revision, &transfer::digest(table)].concat());
        }
    }
    revision
}

fn read_db(path: &Path, p: &Progress, capture: Option<&mut Vec<u8>>) -> Result<Digest> {
    let meta = fs::symlink_metadata(path)?;
    ensure!(
        meta.is_file() && !special(&meta) && meta.len() <= FILE_LIMIT,
        "不支持的历史文件或文件过大：{}",
        path.display()
    );
    let Some(raw) = capture else {
        return digest_file(path, meta.len(), p);
    };
    raw.reserve(meta.len() as usize + 1);
    crate::safety::open_read_nofollow(path)?
        .take(FILE_LIMIT + 1)
        .read_to_end(raw)?;
    ensure!(raw.len() as u64 == meta.len(), "读取期间历史文件长度改变");
    Ok(transfer::digest(raw))
}

fn locate(root: &Path) -> Result<Option<PathBuf>> {
    let mut selected = None;
    for name in [".sync.ffs_db", "sync.ffs_db"] {
        let path = root.join(name);
        match fs::symlink_metadata(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
            Ok(meta) => ensure!(
                !special(&meta) && meta.is_file(),
                "历史路径必须是普通文件：{}",
                path.display()
            ),
        }
        ensure!(
            selected.is_none(),
            "同一目录中有两份 FreeFileSync 历史，无法确定基准"
        );
        selected = Some(path);
    }
    Ok(selected)
}

fn read_remote(
    server: &remote::Remote,
    p: &Progress,
    capture: Option<&mut Vec<u8>>,
) -> Result<(Option<PathBuf>, Option<Digest>)> {
    if let Some(peer) = &server.peer {
        return Ok(
            match peer
                .session()?
                .read_record(&peer.root_wire, false, capture, p)?
            {
                Some((path, digest)) => (Some(PathBuf::from(path)), Some(digest)),
                None => (None, None),
            },
        );
    }
    // MLST 550 can mean either a missing file or a permissions failure.
    // A visible database must never be replaced on the latter response.
    let entries = if server.address.protocol == remote::Protocol::Ftp
        && server.stat(Path::new(""))?.is_some()
    {
        server.list(Path::new(""), p)?
    } else {
        Vec::new()
    };
    let mut chosen = None;
    for name in [".sync.ffs_db", "sync.ffs_db"] {
        let path = Path::new(name);
        if let Some(stamp) = server.stat(path)? {
            ensure!(
                chosen.is_none()
                    && !stamp.dir
                    && stamp.extra().link.is_none()
                    && stamp.size <= FILE_LIMIT,
                "远程历史重复、类型错误或过大"
            );
            chosen = Some((path, stamp));
        } else {
            ensure!(
                !entries.iter().any(|(n, _)| n.eq_ignore_ascii_case(name)),
                "远程历史不可访问，请检查权限"
            );
        }
    }
    let Some((path, stamp)) = chosen else {
        return Ok((None, None));
    };
    let revision = if let Some(bytes) = capture {
        bytes.reserve(stamp.size as usize);
        server.download(path, bytes, stamp.size, p)?
    } else {
        server.download(path, &mut std::io::sink(), stamp.size, p)?
    };
    server.validate(path, Some(&stamp), false, p)?;
    Ok((Some(path.to_owned()), Some(revision)))
}

pub(super) fn load(
    roots: &[PathBuf; 2],
    anchors: &[roots::Anchor; 2],
    p: &Progress,
    prior: Option<Digest>,
    portable: bool,
) -> Result<(Option<History>, Source)> {
    let read = |i: usize| -> Result<_> {
        let server = anchors[i].server.clone();
        let mut bytes = Vec::new();
        let (path, revision) = if roots[i] != anchors[i].path() {
            (None, None)
        } else if let Some(remote) = &server {
            read_remote(remote, p, Some(&mut bytes))?
        } else {
            let path = locate(&roots[i])?;
            let digest = path
                .as_deref()
                .map(|file| read_db(file, p, Some(&mut bytes)))
                .transpose()?;
            (path, digest)
        };
        let path = path.unwrap_or_else(|| {
            let base = if server.is_some() {
                Path::new("")
            } else {
                &roots[i]
            };
            base.join(if cfg!(windows) {
                "sync.ffs_db"
            } else {
                ".sync.ffs_db"
            })
        });
        Ok((
            Database {
                path,
                server,
                revision,
            },
            revision.map(|_| bytes),
        ))
    };
    let (r0, r1) = rayon::join(|| read(0), || read(1));
    let ((left, a), (right, b)) = (r0?, r1?);
    let files = [left, right];
    let raw = if !portable && (a.is_none() || b.is_none()) {
        [None, None]
    } else {
        [a, b]
    };
    let mut source = Source {
        files,
        common: None,
        token: None,
        imported: false,
        pending: false,
    };
    let [a, b] = raw
        .each_ref()
        .map(|v| v.as_deref().map(sessions).transpose());
    let first = a?.unwrap_or_default();
    let second = b?.unwrap_or_default();
    let mut matches = first.iter().filter_map(|(id, &(lead, part))| {
        let &(other, rest) = second.get(id)?;
        (lead != other).then_some(if lead {
            (*id, part, rest, false)
        } else {
            (*id, rest, part, true)
        })
    });
    let Some((key, left, right, swap)) = matches.next() else {
        ensure!(
            prior.is_none(),
            "上次写回的双向历史丢失或不再配对，请检查原目录和数据库"
        );
        return Ok((None, source));
    };
    ensure!(
        matches.next().is_none(),
        "FreeFileSync 两侧历史存在多个匹配会话"
    );
    source.common = Some(key.to_vec());
    let base = token(key, left, right);
    let lead = if swap { &second } else { &first };
    let mut hashes = [&[][..]; 2];
    if key.len() == 16 {
        for (i, binding) in bindings(base).iter().enumerate() {
            let id = [HASH_PREFIXES[i], key].concat();
            if let Some(&(flag, data)) = lead.get(id.as_slice()) {
                ensure!(
                    flag && data.starts_with(binding)
                        && data.len() > 16
                        && (data.len() - 16).is_multiple_of(20)
                        && data.len() <= 16 + MAX_ITEMS * 20,
                    "配对历史摘要表与主会话不匹配"
                );
                hashes[i] = &data[16..];
            }
        }
    }
    source.token = Some(shared_token(base, hashes));
    // Keep our sub-second timestamps and content digests while the two
    // external halves are unchanged, even when the user swaps the pair.
    if source.token == prior {
        return Ok((None, source));
    }
    let history = decode(left, right, swap, hashes, p)?;
    source.imported = true;
    Ok((Some(history), source))
}

#[derive(Clone, Copy)]
struct Bytes<'a>(&'a [u8]);
impl<'a> Bytes<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let (head, tail) = self.0.split_at_checked(n).context("同步历史意外截断")?;
        self.0 = tail;
        Ok(head)
    }
    fn int(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into()?))
    }
    fn wide(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into()?))
    }
    fn blob(&mut self) -> Result<&'a [u8]> {
        let n = self.int()?;
        self.take(n as usize)
    }
}
type Sessions<'a> = HashMap<&'a [u8], (bool, &'a [u8])>;
fn sessions(raw: &[u8]) -> Result<Sessions<'_>> {
    let (payload, tail) = raw.split_at_checked(raw.len().saturating_sub(4)).unwrap();
    ensure!(
        crc32fast::hash(payload) == Bytes(tail).int()?,
        "同步历史 CRC32 校验失败"
    );
    let mut reader = Bytes(payload);
    ensure!(
        reader.take(13)? == b"FreeFileSync\0" && reader.int()? == 11,
        "不支持该 FreeFileSync 数据库格式"
    );
    let mut out = HashMap::new();
    let count = reader.int()?;
    ensure!(count <= 65536, "历史会话数过多");
    for _ in 0..count {
        let id = reader.blob()?;
        let flag = reader.take(1)?[0];
        ensure!(!id.is_empty() && flag <= 1, "无效的同步会话");
        ensure!(
            out.insert(id, (flag == 1, reader.blob()?)).is_none(),
            "重复的同步会话"
        );
    }
    ensure!(reader.0.is_empty(), "历史文件包含多余数据");
    Ok(out)
}

fn decode(a: &[u8], b: &[u8], swap: bool, hashes: [&[u8]; 2], p: &Progress) -> Result<History> {
    let mut a = Bytes(a);
    let mut b = Bytes(b);
    let version = a.int()?;
    ensure!(
        b.int()? == version && (3..=6).contains(&version),
        "不支持或不一致的同步历史数据流"
    );
    let modern = version == 6;
    if !modern {
        let declared_a = a.wide()?;
        ensure!(declared_a == a.0.len() as u64, "历史数据流长度不一致");
        let declared_b = b.wide()?;
        ensure!(declared_b == b.0.len() as u64, "历史数据流长度不一致");
    }
    let mut joined = Vec::with_capacity(a.0.len() + b.0.len());
    joined.extend_from_slice(a.0);
    joined.extend_from_slice(b.0);
    let mut reader = Bytes(&joined);
    let col_count = if modern { 6 } else { 3 };
    let mut specs = Vec::with_capacity(col_count);
    let mut budget = EXPANDED_LIMIT;
    for _ in 0..col_count {
        p.check()?;
        let mut compressed = Bytes(reader.blob()?);
        if compressed.0.is_empty() {
            specs.push((0u64, &[][..]));
        } else {
            let size = compressed.wide()?;
            budget = budget.checked_sub(size).context("解压历史数据超过上限")?;
            specs.push((size, compressed.0));
        }
    }
    ensure!(reader.0.is_empty(), "历史数据流包含多余数据");
    let columns: Vec<Vec<u8>> = specs
        .into_par_iter()
        .map(|(size, data)| -> Result<Vec<u8>> {
            p.check()?;
            if data.is_empty() {
                return Ok(Vec::new());
            }
            let cap = (size as usize).min(data.len().saturating_mul(128).max(4096));
            let mut plain = Vec::with_capacity(cap);
            let mut decoder = ZlibDecoder::new(data);
            decoder.by_ref().take(size + 1).read_to_end(&mut plain)?;
            ensure!(
                plain.len() as u64 == size && decoder.total_in() == data.len() as u64,
                "历史数据块校验失败"
            );
            Ok(plain)
        })
        .collect::<Result<Vec<_>>>()?;
    let estimated = if modern {
        (columns[5].len() / 4 + (columns[4].len() / 12).saturating_sub(1)).min(MAX_ITEMS)
    } else {
        (columns[0].len() / 16).min(MAX_ITEMS)
    };
    let mut table = Table {
        cols: columns.iter().map(|v| Bytes(v)).collect(),
        version,
        swap,
        items: 0,
        hashes: hashes.map(Bytes),
        indices: [0; 2],
    };
    let mut history = HashMap::with_capacity(estimated);
    table.read_tree(&mut history, p)?;
    ensure!(
        table.hashes.iter().all(|table| table.0.is_empty())
            && table.cols.iter().all(|v| v.0.is_empty()),
        "同步历史列长度异常"
    );
    Ok(history)
}

// Older versions interleave scalar values in two columns. Version 6 splits
// those by field, so the tree reader only needs a column mapping.
struct Table<'a> {
    cols: Vec<Bytes<'a>>,
    version: u32,
    swap: bool,
    items: usize,
    hashes: [Bytes<'a>; 2],
    indices: [u32; 2],
}
impl<'a> Table<'a> {
    fn field(&mut self, index: usize) -> &mut Bytes<'a> {
        let n = if self.version == 6 {
            index
        } else {
            [0, 2, 2, 1, 1, 1][index]
        };
        &mut self.cols[n]
    }
    fn next_name(&mut self, parent: &Path) -> Result<&'a str> {
        let names = &mut self.cols[0];
        let raw = if self.version == 6 {
            let n = names
                .0
                .iter()
                .position(|x| *x == 0)
                .context("缺少文件名结束符")?;
            &names.take(n + 1)?[..n]
        } else {
            names.blob()?
        };
        let name = std::str::from_utf8(raw)?;
        ensure!(
            !name.is_empty()
                && name != "."
                && name != ".."
                && !name.contains(['/', '\\', '\0'])
                && matches!(
                    Path::new(name).components().next(),
                    Some(std::path::Component::Normal(_))
                ),
            "历史文件名无效"
        );
        ensure!(parent.as_os_str().len() + raw.len() < 32768, "历史路径超长");
        Ok(name)
    }

    fn file(&mut self, size: u64, link: bool) -> Result<Stamp> {
        let time = self.field(1).wide()? as i64;
        let file_id = if link {
            None
        } else if self.version == 3 {
            // Legacy Unix records stored a device number (32 or 64 bits)
            // followed by the 64-bit inode. Ignore unfamiliar layouts.
            let record = self.field(2).blob()?;
            match record.len() {
                12 | 16 => std::num::NonZeroU64::new(u64::from_le_bytes(
                    record[record.len() - 8..].try_into()?,
                )),
                _ => None,
            }
        } else {
            std::num::NonZeroU64::new(self.field(2).wide()?)
        };
        let d = Duration::from_secs(time.unsigned_abs());
        let modified = if time < 0 {
            UNIX_EPOCH.checked_sub(d)
        } else {
            UNIX_EPOCH.checked_add(d)
        }
        .context("历史时间无效")?;
        Ok(Stamp {
            size,
            modified,
            file_id,
            dir: false,
            hash: None,
            extra: None,
            seconds_only: true,
            document: None,
            foreign_link: false,
            compared_content: false,
        })
    }

    fn count(&mut self) -> Result<usize> {
        let count = self.field(4).int()? as usize;
        self.items = self.items.checked_add(count).context("历史记录数溢出")?;
        ensure!(self.items <= MAX_ITEMS, "同步历史记录过多");
        Ok(count)
    }

    fn read_tree(&mut self, out: &mut History, p: &Progress) -> Result<()> {
        // The wire format is depth-first. Only the remaining sibling counts
        // need to be stacked. Reuse a single path for the current parent.
        let mut parent = PathBuf::new();
        let mut remaining = Vec::new();
        let mut path_budget = EXPANDED_LIMIT;
        loop {
            for link in [false, true] {
                for _ in 0..self.count()? {
                    p.check()?;
                    let name = self.next_name(&parent)?;
                    let path = parent.join(name);
                    path_budget = path_budget
                        .checked_sub(path.as_os_str().len() as u64)
                        .context("历史路径总长度过大")?;
                    let mode = self.field(5).int()?;
                    ensure!(mode <= 2, "历史比较方式无效");
                    let size = if link { 0 } else { self.field(3).wide()? };
                    let mut pair = [self.file(size, link)?, self.file(size, link)?];
                    for stamp in &mut pair {
                        stamp.foreign_link = link;
                        stamp.compared_content = mode == 1 || (link && mode == 2);
                    }
                    let i = usize::from(link);
                    let mut next = self.hashes[i];
                    if !next.0.is_empty() {
                        let index = next.int()?;
                        ensure!(index >= self.indices[i], "历史摘要序号重复或顺序错误");
                        if index == self.indices[i] {
                            ensure!(mode == 1, "非内容比较记录包含摘要");
                            let digest: Digest = next.take(16)?.try_into()?;
                            for stamp in &mut pair {
                                stamp.hash = Some(digest);
                            }
                            self.hashes[i] = next;
                        }
                    }
                    self.indices[i] += 1;
                    if self.swap {
                        pair.swap(0, 1);
                    }
                    ensure!(out.insert(path, pair).is_none(), "历史记录存在重复路径");
                }
            }
            remaining.push(self.count()?);
            while remaining.last() == Some(&0) {
                remaining.pop();
                parent.pop();
            }
            let Some(siblings) = remaining.last_mut() else {
                return Ok(());
            };
            p.check()?;
            *siblings -= 1;
            let name = self.next_name(&parent)?;
            parent.push(name);
            path_budget = path_budget
                .checked_sub(parent.as_os_str().len() as u64)
                .context("历史路径总长度过大")?;
            if self.version <= 4 {
                self.field(4).int()?;
            }
            let dirs = std::array::from_fn(|_| Stamp {
                size: 0,
                dir: true,
                file_id: None,
                modified: UNIX_EPOCH,
                hash: None,
                extra: None,
                seconds_only: true,
                document: None,
                foreign_link: false,
                compared_content: false,
            });
            ensure!(
                out.insert(parent.clone(), dirs).is_none(),
                "历史记录存在重复路径"
            );
        }
    }
}

#[test]
fn streaming_verification_covers_the_entire_database() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("sync.ffs_db");
    let p = Progress::default();
    for len in [0, 1, 256 * 1024, 256 * 1024 + 13] {
        let bytes = (0..len).map(|i| (i % 251) as u8).collect::<Vec<_>>();
        fs::write(&path, &bytes).unwrap();
        let mut captured = Vec::new();
        let revision = read_db(&path, &p, Some(&mut captured)).unwrap();
        assert_eq!(captured, bytes);
        assert_eq!(read_db(&path, &p, None).unwrap(), revision);
        assert!(digest_file(&path, len as u64 + 1, &p).is_err());
        if len != 0 {
            assert!(digest_file(&path, len as u64 - 1, &p).is_err());
            let db = Database {
                server: None,
                path: path.clone(),
                revision: Some(revision),
            };
            captured[len - 1] ^= 1;
            fs::write(&path, captured).unwrap();
            assert!(db.check(&p, None).is_err());
        }
    }
}
