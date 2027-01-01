//! A single bounded thread-local buffer for hashing, copying and verification.
use super::*;
use std::{cell::RefCell, io::Seek};
use twox_hash::XxHash3_128;
#[cfg(windows)]
mod efs;
#[cfg(windows)]
mod streams;

// Distinguish source locks from errors on the temporary destination. The
// latter must never trigger a snapshot, even if Windows reports code 32.
#[derive(Debug)]
pub(super) struct SourceRead;
impl std::fmt::Display for SourceRead {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("读取源文件失败")
    }
}
pub(super) type Digest = [u8; 16];

pub(super) fn digest(bytes: &[u8]) -> Digest {
    XxHash3_128::oneshot(bytes).to_le_bytes()
}

pub(super) fn key(value: &impl Serialize) -> Result<String> {
    Ok(format!(
        "{:032x}",
        XxHash3_128::oneshot(&serde_json::to_vec(value)?)
    ))
}

thread_local! {
    static SCRATCH:RefCell<Vec<u8>>=const{RefCell::new(Vec::new())};
    static PIPELINE_POOL:RefCell<Vec<Vec<u8>>>=const{RefCell::new(Vec::new())};
}

fn open_input(path: &Path) -> std::io::Result<File> {
    open_input_with_meta(path).map(|(file, _)| file)
}

fn open_input_with_meta(path: &Path) -> std::io::Result<(File, Metadata)> {
    let mut opts = File::options();
    opts.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_FLAG_SEQUENTIAL_SCAN,
        };
        opts.custom_flags(FILE_FLAG_SEQUENTIAL_SCAN | FILE_FLAG_OPEN_REPARSE_POINT);
        let file = opts.open(path)?;
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        let meta = file.metadata()?;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "拒绝通过重解析点打开文件",
            ));
        }
        Ok((file, meta))
    }
    #[cfg(not(windows))]
    crate::safety::open_nofollow_with_meta(path, &mut opts)
}
pub(crate) fn drop_page_cache(file: &File) {
    #[cfg(target_os = "linux")]
    {
        let _ = rustix::fs::fadvise(file, 0, None, rustix::fs::Advice::DontNeed);
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd;
        unsafe {
            libc::fcntl(file.as_raw_fd(), libc::F_NOCACHE, 1);
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let _ = file;
}

#[cfg(windows)]
#[allow(
    clippy::permissions_set_readonly_false,
    reason = "Windows-only DOS read-only attribute, never Unix permissions"
)]
pub(crate) fn clear_readonly(path: &Path) {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
        FILE_WRITE_ATTRIBUTES,
    };
    // A second pathname lookup after inspecting permissions could follow
    // a newly substituted link. Read and update the same handle instead.
    if let Ok(file) = File::options()
        .access_mode(FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        && let Ok(meta) = file.metadata()
        && !special(&meta)
        && meta.permissions().readonly()
    {
        let mut perms = meta.permissions();
        perms.set_readonly(false);
        let _ = file.set_permissions(perms);
    }
}

pub(super) fn fingerprint(path: &Path, p: &Progress, buffer: usize) -> Result<Digest> {
    let (mut input, meta) = open_input_with_meta(path).context(SourceRead)?;
    let len = meta.len();
    Ok(stream(&mut input, None, p, buffer, true, len)?.unwrap())
}

// The opened file and its directory entry must still match the object
// inspected by preflight. In particular a long hash can span a user pause.
pub(super) fn fingerprint_checked(
    path: &Path,
    before: &Metadata,
    p: &Progress,
    buffer: usize,
) -> Result<Digest> {
    let (mut file, opened) = open_input_with_meta(path).context(SourceRead)?;
    let unchanged = |m: &Metadata| -> Result<()> {
        let same = m.is_file()
            && !special(m)
            && m.len() == before.len()
            && m.modified()? == before.modified()?;
        #[cfg(unix)]
        let same = {
            use std::os::unix::fs::MetadataExt;
            same && (m.dev(), m.ino()) == (before.dev(), before.ino())
        };
        ensure!(same, "校验期间文件已改变：{}", path.display());
        Ok(())
    };
    unchanged(&opened)?;
    let hash = stream(&mut file, None, p, buffer, true, before.len())?.unwrap();
    unchanged(&fs::symlink_metadata(path)?)?;
    #[cfg(windows)]
    ensure!(
        same_file::Handle::from_file(file)? == same_file::Handle::from_path(path)?,
        "校验期间文件已被替换：{}",
        path.display()
    );
    Ok(hash)
}

// Peer comparison, retention and read-back use the same bounded scratch
// buffer. Read exactly the advertised size, even if a writer keeps appending.
pub(crate) fn peer_hash(
    file: &mut File,
    size: u64,
    dual: bool,
    mut progress: impl FnMut(u64) -> Result<()>,
) -> Result<(Digest, Option<[u8; 32]>)> {
    use sha2::{Digest as _, Sha256};
    const BLOCK: usize = 256 * 1024;
    progress(0)?;
    SCRATCH.with_borrow_mut(|scratch| {
        let capacity = size.min(BLOCK as u64) as usize;
        if scratch.len() < capacity {
            scratch.resize(capacity, 0);
        }
        let result = if size <= BLOCK as u64 {
            let bytes = &mut scratch[..capacity];
            file.read_exact(bytes)?;
            progress(size)?;
            (digest(bytes), dual.then(|| Sha256::digest(bytes).into()))
        } else {
            let mut xxh = XxHash3_128::new();
            let mut sha = dual.then(Sha256::new);
            let mut remaining = size;
            while remaining > 0 {
                let n = remaining.min(BLOCK as u64) as usize;
                let bytes = &mut scratch[..n];
                file.read_exact(bytes)?;
                xxh.write(bytes);
                if let Some(sha) = &mut sha {
                    sha.update(bytes);
                }
                remaining -= n as u64;
                progress(n as u64)?;
            }
            (
                xxh.finish_128().to_le_bytes(),
                sha.map(|s| s.finalize().into()),
            )
        };
        ensure!(file.read(&mut [0])? == 0, "哈希读取期间文件已改变");
        Ok(result)
    })
}

// Use the length observed during enumeration. stream checks both premature
// EOF and growth, even if the file changed before we opened it.
pub(super) fn fingerprint_sized(
    path: &Path,
    size: u64,
    p: &Progress,
    buffer: usize,
) -> Result<Digest> {
    let mut input = open_input(path).context(SourceRead)?;
    Ok(stream(&mut input, None, p, buffer, true, size)?.unwrap())
}

pub(super) fn verify_file_digest(
    file: &mut File,
    expected: Digest,
    expected_len: u64,
    p: &Progress,
    buffer: usize,
) -> Result<()> {
    file.rewind()?;
    #[cfg(target_os = "linux")]
    if expected_len >= 8 * 1024 * 1024 {
        let _ = rustix::fs::fadvise(&*file, 0, None, rustix::fs::Advice::Sequential);
    }
    let buffer = expected_len.min(buffer as u64).max(8192) as usize;
    let mut scratch = SCRATCH.take();
    let result = (|| {
        if scratch.len() < buffer {
            scratch.resize(buffer, 0);
        }
        let buf = &mut scratch[..buffer];
        let mut hasher = XxHash3_128::new();
        let mut done = 0u64;
        loop {
            p.check()?;
            let n = match file.read(buf) {
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                n => n?,
            };
            if n == 0 {
                break;
            }
            done += n as u64;
            ensure!(done <= expected_len, "校验时文件长度改变");
            hasher.write(&buf[..n]);
            p.verified.fetch_add(n as u64, Relaxed);
        }
        ensure!(done == expected_len, "校验时文件长度改变");
        ensure!(
            hasher.finish_128().to_le_bytes() == expected,
            "文件内容校验不匹配"
        );
        Ok(())
    })();
    SCRATCH.set(scratch);
    result
}

/// Compare a same-sized pair and record its fingerprints in the same pass.
/// A shared prefix only needs one hasher. Fork it at the first different
/// block so future two-way comparisons still have a digest for each side.
pub(super) fn exact_pair(
    paths: [PathBuf; 2],
    size: u64,
    policy: Policy,
    p: &Progress,
) -> Result<[Digest; 2]> {
    p.check()?;
    let [a, b] = paths
        .each_ref()
        .map(|path| open_input(path).with_context(|| path.display().to_string()));
    let result = exact_streams(&mut a?, &mut b?, size, policy, p);
    result.with_context(|| {
        format!(
            "逐字节比较失败：{} 与 {}",
            paths[0].display(),
            paths[1].display()
        )
    })
}

pub(super) fn exact_row(
    rows: [&Row; 2],
    state: &PairState,
    policy: Policy,
    p: &Progress,
) -> Result<[Digest; 2]> {
    let size = rows[0].sides[0].as_ref().unwrap().size;
    if state.server(0).is_none() && state.server(1).is_none() {
        return exact_pair(
            std::array::from_fn(|side| rows[side].physical(state, side, false)),
            size,
            policy,
            p,
        );
    }
    let read = |side: usize, f: &mut dyn FnMut(&mut (dyn Read + Send)) -> Result<[Digest; 2]>| {
        if let Some(server) = state.server(side) {
            server.read_stream_with_progress(rows[side].path(side), p, f)
        } else {
            f(&mut open_input(&rows[side].physical(state, side, false))?)
        }
    };
    let mut compare =
        |a: &mut (dyn Read + Send)| read(1, &mut |b| exact_streams(a, b, size, policy, p));
    if let (Some(source), Some(target)) = (state.server(0), state.server(1)) {
        source.read_for_transfer(target, rows[0].path(0), size, p, compare)
    } else {
        read(0, &mut compare)
    }
    .with_context(|| format!("逐字节比较失败：{}", rows[0].path(0).display()))
}

fn exact_streams<A: Read + Send + ?Sized, B: Read + Send + ?Sized>(
    a: &mut A,
    b: &mut B,
    size: u64,
    policy: Policy,
    p: &Progress,
) -> Result<[Digest; 2]> {
    let parallel = policy.parallel_reads(size);
    let block = size.min((policy.buffer / 2) as u64).max(1) as usize;
    // A worker waiting on join can run another comparison. Release the
    // thread-local borrow before joining, including on a single CPU.
    let mut scratch = SCRATCH.take();
    if scratch.len() < 2 * block {
        scratch.resize(2 * block, 0);
    }
    let result = (|| -> Result<[Digest; 2]> {
        let (l, r) = scratch[..2 * block].split_at_mut(block);
        if !parallel && size <= block as u64 {
            p.check()?;
            let (l, r) = (&mut l[..size as usize], &mut r[..size as usize]);
            a.read_exact(l)?;
            b.read_exact(r)?;
            p.read.fetch_add(2 * size, Relaxed);
            ensure!(
                a.read(&mut [0])? == 0 && b.read(&mut [0])? == 0,
                "逐字节比较时文件长度改变"
            );
            let first = digest(l);
            if l == r {
                return Ok([first; 2]);
            }
            let second = digest(r);
            ensure!(first != second, "内容不同但摘要相同，已停止比较");
            return Ok([first, second]);
        }
        let mut left = XxHash3_128::new();
        let mut right = None;
        let mut remaining = size;
        while remaining > 0 {
            p.check()?;
            let n = remaining.min(block as u64) as usize;
            let (l, r) = (&mut l[..n], &mut r[..n]);
            if parallel {
                let (x, y) = rayon::join(|| a.read_exact(l), || b.read_exact(r));
                x?;
                y?;
            } else {
                a.read_exact(l)?;
                b.read_exact(r)?;
            }
            p.read.fetch_add(2 * n as u64, Relaxed);
            if right.is_none() && l != r {
                right = Some(left.clone());
            }
            left.write(l);
            if let Some(hash) = &mut right {
                hash.write(r);
            }
            remaining -= n as u64;
        }
        ensure!(
            a.read(&mut [0])? == 0 && b.read(&mut [0])? == 0,
            "逐字节比较时文件长度改变"
        );
        let first = left.finish_128().to_le_bytes();
        let second = if let Some(other) = right {
            let second = other.finish_128().to_le_bytes();
            ensure!(first != second, "内容不同但摘要相同，已停止比较");
            second
        } else {
            first
        };
        Ok([first, second])
    })();
    SCRATCH.set(scratch);
    result
}

// Read back the staged data before publishing it. Exact comparison also
// detects a mismatched length, including an unexpected trailing byte.
pub(super) fn verify_bytes(
    source: &mut File,
    copy: &mut File,
    p: &Progress,
    capacity: usize,
) -> Result<()> {
    let _verify = p.verifying();
    source.rewind()?;
    copy.rewind()?;
    let len = source.metadata()?.len();
    ensure!(copy.metadata()?.len() == len, "写入后校验失败，长度不一致");
    let chunk = (capacity / 2)
        .min(len.min(usize::MAX as u64) as usize)
        .max(4096);
    SCRATCH.with_borrow_mut(|scratch| -> Result<()> {
        if scratch.len() < 2 * chunk {
            scratch.resize(2 * chunk, 0);
        }
        let (left, right) = scratch[..2 * chunk].split_at_mut(chunk);
        let mut offset = 0;
        while offset < len {
            p.check()?;
            let count = (len - offset).min(chunk as u64) as usize;
            source.read_exact(&mut left[..count]).context(SourceRead)?;
            copy.read_exact(&mut right[..count])?;
            ensure!(
                left[..count] == right[..count],
                "写入后校验失败，偏移 {offset} 字节处的数据块不同"
            );
            offset += count as u64;
            p.verified.fetch_add(count as u64, Relaxed);
        }
        ensure!(
            source.read(&mut [0]).context(SourceRead)? == 0 && copy.read(&mut [0])? == 0,
            "校验时文件长度改变"
        );
        Ok(())
    })
}

// Link and metadata staging may share a parent with other writers.
// TempDir's recursive cleanup could otherwise erase unrelated children.
pub(super) struct StageDir {
    dir: tempfile::TempDir,
    #[cfg(unix)]
    identity: (u64, u64),
    #[cfg(not(unix))]
    identity: Option<same_file::Handle>,
    #[cfg(windows)]
    released_id: FileId,
    #[cfg(windows)]
    released: bool,
    published: bool,
}
impl StageDir {
    pub fn new(target: &Path) -> Result<Self> {
        let mut dir = tempfile::Builder::new()
            .prefix(".shadow-")
            .suffix(".sfs_tmp")
            .tempdir_in(target.parent().context("缺少目标目录")?)?;
        dir.disable_cleanup(true);
        #[cfg(unix)]
        let identity = {
            use std::os::unix::fs::MetadataExt;
            let meta = fs::symlink_metadata(dir.path())?;
            (meta.dev(), meta.ino())
        };
        #[cfg(not(unix))]
        let identity = Some(same_file::Handle::from_path(dir.path())?);
        Ok(Self {
            dir,
            identity,
            #[cfg(windows)]
            released_id: None,
            #[cfg(windows)]
            released: false,
            published: false,
        })
    }
    pub fn path(&self) -> &Path {
        self.dir.path()
    }
    pub fn verify(&self) -> Result<()> {
        self.verify_inner(false)
    }
    fn verify_inner(&self, cleanup: bool) -> Result<()> {
        let meta = fs::symlink_metadata(self.path())?;
        #[cfg(unix)]
        let same = {
            use std::os::unix::fs::MetadataExt;
            let _ = cleanup;
            meta.is_dir() && (meta.dev(), meta.ino()) == self.identity
        };
        #[cfg(not(unix))]
        let same = meta.is_dir()
            && match &self.identity {
                Some(id) => same_file::Handle::from_path(self.path()).is_ok_and(|h| h == *id),
                #[cfg(windows)]
                None => {
                    if self.released_id.is_some() {
                        self.released_id == file_id::dir_at(self.path())
                    } else {
                        cleanup && self.released
                    }
                }
                #[cfg(not(windows))]
                None => {
                    let _ = cleanup;
                    false
                }
            };
        ensure!(same, "暂存目录已被替换");
        Ok(())
    }
    pub fn publish(&mut self, dst: &Path) -> Result<()> {
        self.verify()?;
        ensure!(
            fs::read_dir(self.path())?.next().is_none(),
            "暂存目录内出现未知文件"
        );
        #[cfg(windows)]
        {
            self.released_id = self
                .identity
                .as_ref()
                .and_then(|h| file_id::dir_handle(h.as_file()));
            self.released = true;
            drop(self.identity.take());
        }
        moves::rename(self.path(), dst)?;
        self.published = true;
        Ok(())
    }
}
impl Drop for StageDir {
    fn drop(&mut self) {
        if !self.published && self.verify_inner(true).is_ok() {
            #[cfg(not(unix))]
            drop(self.identity.take());
            #[cfg(windows)]
            clear_readonly(self.path());
            let _ = fs::remove_dir(self.path());
        }
    }
}

// Prior to Staged::capture the writer handle is still open. Only clean
// its original directory entry on a read error, cancellation or disk fault.
pub(crate) struct StageFile(Option<tempfile::NamedTempFile>);

impl std::ops::Deref for StageFile {
    type Target = tempfile::NamedTempFile;
    fn deref(&self) -> &Self::Target {
        self.0.as_ref().unwrap()
    }
}
impl std::ops::DerefMut for StageFile {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.0.as_mut().unwrap()
    }
}
impl Write for StageFile {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.as_file_mut().write(data)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.as_file_mut().flush()
    }
}
impl StageFile {
    pub(crate) fn in_dir(dir: &Path) -> Result<Self> {
        create_stage(dir).map(|file| Self(Some(file)))
    }

    pub(super) fn into_inner(mut self) -> tempfile::NamedTempFile {
        self.0.take().unwrap()
    }
    pub(super) fn verify_name(&self) -> Result<()> {
        self.check_identity(&self.as_file().metadata()?).map(|_| ())
    }

    fn check_identity(&self, original: &Metadata) -> Result<Metadata> {
        let meta = fs::symlink_metadata(self.path())?;
        ensure!(meta.is_file() && !special(&meta), "暂存路径类型已改变");
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            ensure!(
                (original.dev(), original.ino()) == (meta.dev(), meta.ino()),
                "暂存文件已被替换"
            );
        }
        #[cfg(windows)]
        ensure!(
            same_file::Handle::from_file(self.as_file().try_clone()?)?
                == same_file::Handle::from_path(self.path())?,
            "暂存文件已被替换"
        );
        #[cfg(not(unix))]
        let _ = original;
        Ok(meta)
    }
}
impl Drop for StageFile {
    fn drop(&mut self) {
        if self.0.is_some() {
            if self.verify_name().is_err() {
                self.disable_cleanup(true);
            } else {
                #[cfg(windows)]
                clear_readonly(self.path());
            }
        }
    }
}

pub(super) fn stage(target: &Path) -> Result<StageFile> {
    StageFile::in_dir(target.parent().context("缺少目标目录")?)
}

fn create_stage(dir: &Path) -> Result<tempfile::NamedTempFile> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(".shadow-").suffix(".sfs_tmp");
    #[cfg(windows)]
    {
        // tempfile's Windows persist resets ALL attributes to NORMAL to
        // clear TEMPORARY. Create ordinary files for attribute-safe rename.
        Ok(builder.make_in(dir, |path| {
            File::options()
                .read(true)
                .write(true)
                .create_new(true)
                .open(path)
        })?)
    }
    #[cfg(not(windows))]
    Ok(builder.tempfile_in(dir)?)
}

pub(super) struct Options {
    pub verify: bool,
    pub flush: bool,
    pub metadata: crate::model::MetadataOptions,
}

pub(super) struct CopyOutput {
    // Keep the actual input handle only when a batched read-back has no
    // `source_hash` (e.g., Btrfs reflink) and must fall back to `verify_bytes`.
    #[cfg(target_os = "linux")]
    pub input: Option<File>,
    #[cfg(any(target_os = "linux", test))]
    pub source_hash: Option<Digest>,
    pub meta: Metadata,
    pub omitted: Vec<std::ffi::OsString>,
}

fn validate_source(src: &Path, input_meta: &Metadata, stamp: &Stamp) -> Result<()> {
    #[cfg(unix)]
    if let Some(id) = stamp.file_id.or(stamp.extra().preview_id) {
        use std::os::unix::fs::MetadataExt;
        ensure!(
            id.get() == input_meta.ino(),
            "源文件已被替换，请重新比较：{}",
            src.display()
        );
    }
    ensure!(
        !special(input_meta) && Stamp::read(input_meta)?.same(stamp),
        "比较后路径已改变，请重新比较：{}",
        src.display()
    );
    Ok(())
}

fn preallocate(output: &File, size: u64) {
    if size < 256 * 1024 {
        return;
    }
    // On Linux, ext4/XFS/Btrfs already batch sequential extents via delayed
    // allocation (`delalloc`), whereas `fallocate(KEEP_SIZE)` zero-fills RAM
    // pages upfront on `tmpfs` and causes synchronous extent-tree stalls on
    // `btrfs`. Preallocation is therefore enabled only on Windows/macOS where
    // NTFS/HFS+ benefit from reserving contiguous clusters before writes.
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd;
        let Ok(length) = libc::off_t::try_from(size) else {
            return;
        };
        let mut store = libc::fstore_t {
            fst_flags: libc::F_ALLOCATECONTIG | libc::F_ALLOCATEALL,
            fst_posmode: libc::F_PEOFPOSMODE,
            fst_offset: 0,
            fst_length: length,
            fst_bytesalloc: 0,
        };
        // SAFETY: `output` is a live descriptor and `store` is a valid `fstore_t`.
        if unsafe { libc::fcntl(output.as_raw_fd(), libc::F_PREALLOCATE, &mut store) } == -1 {
            store.fst_flags = libc::F_ALLOCATEALL;
            store.fst_bytesalloc = 0;
            let _ = unsafe { libc::fcntl(output.as_raw_fd(), libc::F_PREALLOCATE, &mut store) };
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_ALLOCATION_INFO, FileAllocationInfo, SetFileInformationByHandle,
        };
        let Ok(allocation) = i64::try_from(size) else {
            return;
        };
        let info = FILE_ALLOCATION_INFO {
            AllocationSize: allocation,
        };
        // SAFETY: `output` is a live handle and `info` stays valid through this synchronous call.
        let _ = unsafe {
            SetFileInformationByHandle(
                output.as_raw_handle(),
                FileAllocationInfo,
                std::ptr::from_ref(&info).cast(),
                std::mem::size_of::<FILE_ALLOCATION_INFO>() as u32,
            )
        };
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    let _ = output;
}

#[cfg(any(target_os = "macos", test))]
fn is_fcntl_sync_unsupported(err: &std::io::Error, enotty: i32) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::Unsupported | std::io::ErrorKind::InvalidInput
    ) || err.raw_os_error() == Some(enotty)
}

#[cfg(any(target_os = "macos", test))]
fn retry_eintr(mut op: impl FnMut() -> std::io::Result<()>) -> std::io::Result<()> {
    loop {
        match op() {
            Ok(()) => return Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
}

#[cfg(any(target_os = "macos", test))]
fn flush_barrier_then_fsync(
    barrier: impl FnMut() -> std::io::Result<()>,
    fsync: impl FnMut() -> std::io::Result<()>,
    enotty: i32,
) -> std::io::Result<()> {
    match retry_eintr(barrier) {
        Ok(()) => Ok(()),
        Err(err) if is_fcntl_sync_unsupported(&err, enotty) => retry_eintr(fsync),
        Err(err) => Err(err),
    }
}

#[cfg(target_os = "macos")]
fn flush_file_data(file: &File) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    let fd = file.as_raw_fd();
    // Issue a drive-level write-ordering barrier (`F_BARRIERFSYNC`) without
    // `F_FULLFSYNC`'s full drive-cache flush stall, falling back to `fsync` on
    // mounts that do not support `F_BARRIERFSYNC`.
    flush_barrier_then_fsync(
        || {
            // SAFETY: `fd` belongs to the live `file` descriptor for this synchronous call.
            if unsafe { libc::fcntl(fd, libc::F_BARRIERFSYNC) } == 0 {
                Ok(())
            } else {
                Err(std::io::Error::last_os_error())
            }
        },
        || {
            // SAFETY: `fd` belongs to the live `file` descriptor for this synchronous call.
            if unsafe { libc::fsync(fd) } == 0 {
                Ok(())
            } else {
                Err(std::io::Error::last_os_error())
            }
        },
        libc::ENOTTY,
    )
}

#[cfg(target_os = "macos")]
fn sync_file_durable(file: &File) -> std::io::Result<()> {
    // Degrade cleanly as `F_FULLFSYNC` (`sync_all`) -> `F_BARRIERFSYNC` -> `fsync`.
    match file.sync_all() {
        Ok(()) => Ok(()),
        Err(err) if is_fcntl_sync_unsupported(&err, libc::ENOTTY) => flush_file_data(file),
        Err(err) => Err(err),
    }
}

pub(super) fn read_buffered_small(
    src: &Path,
    stamp: &Stamp,
    verify_source: bool,
    p: &Progress,
) -> Result<Option<(Vec<u8>, Metadata)>> {
    p.check()?;
    let (mut input, input_meta) = open_input_with_meta(src).context(SourceRead)?;
    if verify_source {
        validate_source(src, &input_meta, stamp)?;
    }
    ensure!(
        input_meta.is_file() && !special(&input_meta),
        "源文件不是普通文件：{}",
        src.display()
    );
    ensure!(input_meta.len() == stamp.size, "读取时文件长度改变");
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_ATTRIBUTE_COMPRESSED, FILE_ATTRIBUTE_ENCRYPTED, FILE_ATTRIBUTE_SPARSE_FILE,
        };
        if input_meta.file_attributes()
            & (FILE_ATTRIBUTE_ENCRYPTED | FILE_ATTRIBUTE_SPARSE_FILE | FILE_ATTRIBUTE_COMPRESSED)
            != 0
            || streams::has_alternate_streams(&input, src)?
        {
            return Ok(None);
        }
    }
    let size = usize::try_from(stamp.size).context("文件过大，无法缓冲读取")?;
    p.check()?;
    let mut bytes = vec![0u8; size];
    if !bytes.is_empty() {
        input.read_exact(&mut bytes).context(SourceRead)?;
    }
    loop {
        match input.read(&mut [0]) {
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Ok(0) => break,
            Ok(_) => bail!("读取时文件长度改变"),
            Err(e) => return Err(e).context(SourceRead),
        }
    }
    if let Some(expected) = stamp.hash {
        let actual = digest(&bytes);
        p.read.fetch_add(stamp.size, Relaxed);
        ensure!(actual == expected, "源文件内容已改变");
    }
    p.check()?;
    Ok(Some((bytes, input_meta)))
}

pub(super) fn write_buffered_small(
    bytes: &[u8],
    input_meta: &Metadata,
    tmp: &mut tempfile::NamedTempFile,
    stamp: &Stamp,
    flush: bool,
    p: &Progress,
) -> Result<Metadata> {
    p.check()?;
    ensure!(bytes.len() as u64 == stamp.size, "写入字节数与预览不一致");
    let output = tmp.as_file_mut();
    if !bytes.is_empty() {
        output.write_all(bytes)?;
    }
    permissions::copy_basic_with_meta(input_meta, output, stamp.modified)?;
    if flush {
        #[cfg(target_os = "macos")]
        sync_file_durable(output)?;
        #[cfg(not(target_os = "macos"))]
        output.sync_all()?;
    } else {
        #[cfg(target_os = "macos")]
        flush_file_data(output)?;
    }
    let meta = output.metadata()?;
    ensure!(meta.len() == stamp.size, "写入字节数与预览不一致");
    if !bytes.is_empty() {
        p.bytes.fetch_add(bytes.len() as u64, Relaxed);
    }
    Ok(meta)
}

pub(super) fn copy(
    src: &Path,
    tmp: &mut tempfile::NamedTempFile,
    stamp: &Stamp,
    policy: Policy,
    options: Options,
    p: &Progress,
) -> Result<Vec<std::ffi::OsString>> {
    copy_staged(src, tmp, stamp, policy, options, false, p).map(|out| out.omitted)
}

pub(super) fn copy_staged(
    src: &Path,
    tmp: &mut tempfile::NamedTempFile,
    stamp: &Stamp,
    policy: Policy,
    options: Options,
    verify_source: bool,
    p: &Progress,
) -> Result<CopyOutput> {
    copy_staged_hashed(
        src,
        tmp,
        stamp,
        policy,
        options,
        verify_source,
        false,
        policy.workers <= 1,
        p,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn copy_staged_hashed(
    src: &Path,
    tmp: &mut tempfile::NamedTempFile,
    stamp: &Stamp,
    policy: Policy,
    options: Options,
    verify_source: bool,
    hash_source: bool,
    allow_pipeline: bool,
    p: &Progress,
) -> Result<CopyOutput> {
    let (mut input, input_meta) = open_input_with_meta(src).context(SourceRead)?;
    if verify_source {
        validate_source(src, &input_meta, stamp)?;
    }
    #[cfg(windows)]
    streams::ensure_encryption(&input_meta, tmp)?;
    #[cfg(windows)]
    if options.metadata.permissions {
        efs::copy_users(src, &input, &input_meta, tmp)?;
    }
    let output = tmp.as_file_mut();
    #[cfg(target_os = "macos")]
    if options.verify || stamp.size >= 8 * 1024 * 1024 {
        use std::os::fd::AsRawFd;
        // F_NOCACHE is a per-handle hint. Unsupported mounts can ignore it.
        for file in [&input, &*output] {
            unsafe {
                libc::fcntl(file.as_raw_fd(), libc::F_NOCACHE, 1);
            }
        }
    }
    let want_hash = stamp.hash.is_some() || options.verify || hash_source;
    let minimum = 128 * 1024;
    #[cfg(target_os = "linux")]
    let minimum = if policy.reflink { 4096 } else { minimum };
    #[cfg(windows)]
    permissions::compression(&input_meta, output);
    #[cfg(windows)]
    let sparse = streams::enable_sparse(&input_meta, output)?;
    #[cfg(not(windows))]
    let sparse = false;
    let native = if !sparse && policy.native && stamp.hash.is_none() && stamp.size >= minimum {
        #[cfg(target_os = "linux")]
        {
            if want_hash {
                // Keep instant Btrfs CoW reflink, but skip copy_file_range so
                // `stream_to_file` computes XXH3-128 in one pass.
                native::try_reflink(&input, output, stamp.size, policy, p)?
            } else {
                native::copy(&mut input, output, stamp.size, policy, p)?
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            if want_hash {
                0
            } else {
                native::copy(&mut input, output, stamp.size, policy, p)?
            }
        }
    } else {
        0
    };
    let source_hash = if native != 0 && native == stamp.size {
        None
    } else {
        let remaining = stamp.size - native;
        let compute_hash = want_hash && native == 0;
        if !sparse && native == 0 {
            preallocate(output, stamp.size);
        }
        #[cfg(windows)]
        if sparse {
            let mut holes = streams::Sparse(output);
            stream(
                &mut input,
                Some(&mut holes),
                p,
                policy.buffer,
                compute_hash,
                remaining,
            )?
        } else {
            stream_to_file(
                &mut input,
                output,
                p,
                policy,
                compute_hash,
                remaining,
                allow_pipeline,
            )?
        }
        #[cfg(not(windows))]
        {
            stream_to_file(
                &mut input,
                output,
                p,
                policy,
                compute_hash,
                remaining,
                allow_pipeline,
            )?
        }
    };
    p.check()?;
    if let Some(expected) = stamp.hash {
        ensure!(source_hash == Some(expected), "源文件内容已改变");
    }
    if sparse {
        // Seeking across a trailing hole does not extend the logical EOF.
        output.set_len(stamp.size)?;
    }
    #[cfg(windows)]
    let omitted = streams::copy(src, &input, tmp, &options, p, policy.buffer)?;
    #[cfg(not(windows))]
    let omitted = Vec::new();
    #[cfg(windows)]
    let output = tmp.as_file_mut();
    let finalize = (|| -> Result<Metadata> {
        permissions::copy_with_meta(
            &input,
            &input_meta,
            output,
            options.metadata,
            Some(stamp.modified),
        )?;
        if options.flush || options.verify {
            #[cfg(target_os = "macos")]
            sync_file_durable(output)?;
            #[cfg(not(target_os = "macos"))]
            output.sync_all()?;
        } else {
            #[cfg(target_os = "macos")]
            flush_file_data(output)?;
        }
        let meta = output.metadata()?;
        ensure!(meta.len() == stamp.size, "写入字节数与预览不一致");
        if options.verify {
            drop_page_cache(output);
            if let Some(expected) = source_hash {
                let _verify = p.verifying();
                verify_file_digest(output, expected, stamp.size, p, policy.buffer)?;
            } else {
                verify_bytes(&mut input, output, p, policy.buffer)?;
            }
        }
        Ok(meta)
    })();
    let meta = finalize?;
    Ok(CopyOutput {
        #[cfg(target_os = "linux")]
        input: if source_hash.is_some() {
            None
        } else {
            Some(input)
        },
        #[cfg(any(target_os = "linux", test))]
        source_hash,
        meta,
        omitted,
    })
}

pub(super) const PIPELINE_THRESHOLD: u64 = 4 * 1024 * 1024;
const HDD_BURST_MAX: usize = 64 * 1024 * 1024;

fn check_eof_no_growth(input: &mut File) -> Result<()> {
    loop {
        match input.read(&mut [0]) {
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Ok(0) => return Ok(()),
            Ok(_) => bail!("读取时文件增长"),
            Err(e) => return Err(e).context(SourceRead),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamMode {
    Single,
    HddBurst,
    Pipelined,
}

fn select_stream_mode(policy: Policy, size: u64, allow_pipeline: bool) -> StreamMode {
    if size < PIPELINE_THRESHOLD {
        return StreamMode::Single;
    }
    let shared_hdd = policy.relation == crate::storage::Relation::Shared
        && (policy.left == crate::storage::Medium::Hdd
            || policy.right == crate::storage::Medium::Hdd);
    if shared_hdd && (allow_pipeline || policy.workers <= 1) {
        StreamMode::HddBurst
    } else if !shared_hdd && (allow_pipeline || policy.workers <= 1) {
        StreamMode::Pipelined
    } else {
        StreamMode::Single
    }
}

fn stream_to_file(
    input: &mut File,
    output: &mut File,
    p: &Progress,
    policy: Policy,
    hash: bool,
    size: u64,
    allow_pipeline: bool,
) -> Result<Option<Digest>> {
    match select_stream_mode(policy, size, allow_pipeline) {
        StreamMode::HddBurst => stream_hdd_burst(input, output, p, policy, hash, size),
        StreamMode::Pipelined => stream_pipelined(input, output, p, policy, hash, size),
        StreamMode::Single => {
            // For sub-threshold files, or when multiple rayon workers are already
            // copying large files concurrently, keep each worker single-threaded
            // with its L2/L3-hot `SCRATCH` buffer to avoid 2x thread
            // oversubscription, cross-core cache migration, or allocating
            // `workers * HDD_BURST_MAX` concurrently on a shared HDD.
            stream(input, Some(output), p, policy.buffer, hash, size)
        }
    }
}

// Same-disk HDD copy: absorb up to 64 MiB sequentially before switching
// the actuator to the destination write, while still checking cancellation
// every 1-4 MiB chunk.
fn stream_hdd_burst(
    input: &mut File,
    output: &mut File,
    p: &Progress,
    policy: Policy,
    hash: bool,
    size: u64,
) -> Result<Option<Digest>> {
    p.check()?;
    #[cfg(target_os = "linux")]
    let _ = rustix::fs::fadvise(&*input, 0, None, rustix::fs::Advice::Sequential);
    let chunk = policy.buffer.clamp(1 << 20, 4 << 20);
    let burst_cap = size.min(HDD_BURST_MAX as u64) as usize;
    let mut buf = vec![0u8; burst_cap];
    let mut hasher = hash.then(XxHash3_128::new);
    let mut remaining = size;
    while remaining > 0 {
        let target = remaining.min(burst_cap as u64) as usize;
        let mut filled = 0;
        while filled < target {
            p.check()?;
            let end = (filled + chunk).min(target);
            let n = match input.read(&mut buf[filled..end]) {
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                n => n.context(SourceRead)?,
            };
            if n == 0 {
                bail!("读取时文件缩短");
            }
            if let Some(h) = &mut hasher {
                h.write(&buf[filled..filled + n]);
                p.read.fetch_add(n as u64, Relaxed);
            }
            filled += n;
        }
        remaining -= filled as u64;
        if remaining == 0 {
            check_eof_no_growth(input)?;
        }
        let mut written = 0;
        while written < filled {
            p.check()?;
            let end = (written + chunk).min(filled);
            output.write_all(&buf[written..end])?;
            p.bytes.fetch_add((end - written) as u64, Relaxed);
            written = end;
        }
    }
    Ok(hasher.map(|h| h.finish_128().to_le_bytes()))
}

// FastCopy-style bounded producer-consumer pipeline overlapping source
// reads (+ on-the-fly XXH3-128 hashing) with sequential destination writes.
// Reuses compact L2/L3-cache-friendly buffers from `PIPELINE_POOL` to avoid
// per-file mmap/zero-fault/munmap overhead.
fn stream_pipelined(
    input: &mut File,
    output: &mut File,
    p: &Progress,
    policy: Policy,
    hash: bool,
    size: u64,
) -> Result<Option<Digest>> {
    p.check()?;
    let chunk = policy.buffer.clamp(512 << 10, 2 << 20);
    let slots = size.div_ceil(chunk as u64).clamp(2, 4) as usize;
    let mut cached = PIPELINE_POOL.take();
    let (free_tx, free_rx) = crossbeam_channel::bounded::<Vec<u8>>(slots);
    let (full_tx, full_rx) = crossbeam_channel::bounded::<(Vec<u8>, usize)>(slots);
    for _ in 0..slots {
        let mut buf = cached.pop().unwrap_or_default();
        if buf.len() != chunk {
            buf.resize(chunk, 0);
        }
        let _ = free_tx.send(buf);
    }
    let stop_reader = std::sync::atomic::AtomicBool::new(false);
    let stop_reader_ref = &stop_reader;
    let spawned = {
        let reader_input = &mut *input;
        let free_rx_ref = &free_rx;
        std::thread::scope(|scope| -> Option<Result<Option<Digest>>> {
            let reader = match std::thread::Builder::new()
                .name("sync-read".into())
                .spawn_scoped(scope, move || -> Result<Option<Digest>> {
                    #[cfg(target_os = "linux")]
                    let _ = rustix::fs::fadvise(
                        &*reader_input,
                        0,
                        None,
                        rustix::fs::Advice::Sequential,
                    );
                    let mut hasher = hash.then(XxHash3_128::new);
                    let mut remaining = size;
                    while remaining > 0 {
                        if stop_reader_ref.load(std::sync::atomic::Ordering::Acquire) {
                            return Ok(None);
                        }
                        p.check()?;
                        let Ok(mut buf) = free_rx_ref.recv() else {
                            return Ok(None);
                        };
                        if stop_reader_ref.load(std::sync::atomic::Ordering::Acquire) {
                            return Ok(None);
                        }
                        let want = remaining.min(buf.len() as u64) as usize;
                        let mut filled = 0;
                        while filled < want {
                            if stop_reader_ref.load(std::sync::atomic::Ordering::Acquire) {
                                return Ok(None);
                            }
                            p.check()?;
                            let n = match reader_input.read(&mut buf[filled..want]) {
                                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                                n => n.context(SourceRead)?,
                            };
                            if n == 0 {
                                bail!("读取时文件缩短");
                            }
                            filled += n;
                        }
                        remaining -= filled as u64;
                        if let Some(h) = &mut hasher {
                            h.write(&buf[..filled]);
                            p.read.fetch_add(filled as u64, Relaxed);
                        }
                        if remaining == 0 {
                            check_eof_no_growth(reader_input)?;
                        }
                        if full_tx.send((buf, filled)).is_err() {
                            return Ok(None);
                        }
                    }
                    Ok(hasher.map(|h| h.finish_128().to_le_bytes()))
                }) {
                Ok(handle) => handle,
                Err(_) => return None,
            };
            let mut written = 0u64;
            let write_res: Result<()> = (|| {
                while let Ok((buf, n)) = full_rx.recv() {
                    p.check()?;
                    output.write_all(&buf[..n])?;
                    written += n as u64;
                    p.bytes.fetch_add(n as u64, Relaxed);
                    let _ = free_tx.send(buf);
                }
                Ok(())
            })();
            // Immediately stop the reader and close both channels so a reader
            // blocked on either `free_rx.recv()` or `full_tx.send()` wakes up.
            stop_reader.store(true, std::sync::atomic::Ordering::Release);
            drop(full_rx);
            drop(free_tx);
            let read_res = match reader.join() {
                Ok(res) => res,
                Err(payload) => std::panic::resume_unwind(payload),
            };
            Some(match (read_res, write_res) {
                (Err(read_err), _) => Err(read_err),
                (Ok(_), Err(write_err)) => Err(write_err),
                (Ok(digest), Ok(())) => {
                    if written == size {
                        Ok(digest)
                    } else {
                        Err(anyhow::anyhow!("写入字节数与预览不一致"))
                    }
                }
            })
        })
    };
    while let Ok(buf) = free_rx.try_recv() {
        if cached.len() < 4 {
            cached.push(buf);
        }
    }
    cached.truncate(4);
    PIPELINE_POOL.set(cached);
    match spawned {
        Some(res) => res,
        None => stream(input, Some(output), p, policy.buffer, hash, size),
    }
}

fn stream(
    input: &mut File,
    mut out: Option<&mut dyn Write>,
    p: &Progress,
    capacity: usize,
    hash: bool,
    size: u64,
) -> Result<Option<Digest>> {
    let length = (size.min(capacity as u64) as usize).max(8192);
    #[cfg(target_os = "linux")]
    if size >= 8 * 1024 * 1024 {
        let _ = rustix::fs::fadvise(&*input, 0, None, rustix::fs::Advice::Sequential);
    }
    SCRATCH.with_borrow_mut(|scratch| -> Result<Option<Digest>> {
        if scratch.len() < length {
            scratch.resize(length, 0)
        }
        let buf = &mut scratch[..length];
        // For a small file a single complete buffer can use XXH3's
        // one-shot SIMD implementation without a streaming state.
        if size <= length as u64 {
            p.check()?;
            let bytes = &mut buf[..size as usize];
            input.read_exact(bytes).context(SourceRead)?;
            ensure!(
                input.read(&mut [0]).context(SourceRead)? == 0,
                "读取时文件长度改变"
            );
            if let Some(file) = out {
                file.write_all(bytes)?;
                p.bytes.fetch_add(size, Relaxed);
            }
            if hash {
                p.read.fetch_add(size, Relaxed);
            }
            return Ok(hash.then(|| digest(bytes)));
        }
        let mut fast = hash.then(XxHash3_128::new);
        let mut remaining = size;
        loop {
            p.check()?;
            let n = match input.read(buf) {
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                n => n.context(SourceRead)?,
            };
            if n == 0 {
                ensure!(remaining == 0, "读取时文件缩短");
                break;
            }
            remaining = remaining.checked_sub(n as u64).context("读取时文件增长")?;
            let bytes = &buf[..n];
            if let Some(h) = &mut fast {
                p.read.fetch_add(n as u64, Relaxed);
                h.write(bytes)
            }
            if let Some(file) = &mut out {
                file.write_all(bytes)?;
                p.bytes.fetch_add(n as u64, Relaxed);
            }
        }
        Ok(fast.map(|h| h.finish_128().to_le_bytes()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_block_comparison_rejects_short_and_trailing_bytes_on_either_side() {
        let dir = tempfile::tempdir().unwrap();
        let policy = Policy::for_roots(dir.path(), dir.path(), &Default::default());
        let p = Progress::default();
        let compare =
            |mut a: &[u8], mut b: &[u8], size| exact_streams(&mut a, &mut b, size, policy, &p);
        assert_eq!(compare(b"", b"", 0).unwrap(), [digest(b""); 2]);
        assert_eq!(
            compare(b"ab", b"ac", 2).unwrap(),
            [digest(b"ab"), digest(b"ac")]
        );
        for changed in [b"a".as_slice(), b"abc"] {
            assert!(compare(changed, b"ab", 2).is_err());
            assert!(compare(b"ab", changed, 2).is_err());
        }
    }

    #[test]
    fn peer_hash_reuses_scratch_and_rejects_incomplete_input() {
        use sha2::{Digest as _, Sha256};
        let mut f = tempfile::tempfile().unwrap();
        for len in [262145, 0, 262144, 17, 524288] {
            let bytes: Vec<_> = (0..len).map(|i| (i % 251) as u8).collect();
            f.set_len(0).unwrap();
            f.rewind().unwrap();
            f.write_all(&bytes).unwrap();
            for dual in [false, true] {
                f.rewind().unwrap();
                let mut read = 0;
                let result = peer_hash(&mut f, len, dual, |n| {
                    read += n;
                    Ok(())
                })
                .unwrap();
                assert_eq!(read, len);
                assert_eq!(
                    result,
                    (digest(&bytes), dual.then(|| Sha256::digest(&bytes).into()))
                );
            }
            f.rewind().unwrap();
            assert!(peer_hash(&mut f, len + 1, true, |_| Ok(())).is_err());
            if len > 0 {
                f.rewind().unwrap();
                assert!(peer_hash(&mut f, len - 1, false, |_| Ok(())).is_err());
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn checked_digest_rejects_replaced_entry_with_identical_bytes_and_time() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("target");
        fs::write(&path, b"same").unwrap();
        let before = fs::symlink_metadata(&path).unwrap();
        fs::rename(&path, dir.path().join("original")).unwrap();
        fs::write(&path, b"same").unwrap();
        File::open(&path)
            .unwrap()
            .set_modified(before.modified().unwrap())
            .unwrap();
        assert!(fingerprint_checked(&path, &before, &Progress::default(), 8192).is_err());
    }

    #[test]
    fn scan_hash_rejects_length_changes_before_open() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        let p = Progress::default();
        for size in [0, 17, 32769] {
            let data = vec![1; size];
            file.as_file_mut().set_len(0).unwrap();
            file.as_file_mut().rewind().unwrap();
            file.write_all(&data).unwrap();
            let hash = |len| fingerprint_sized(file.path(), len, &p, 8192);
            assert_eq!(hash(size as u64).unwrap(), digest(&data));
            assert!(hash(size as u64 + 1).is_err());
            if size > 0 {
                assert!(hash(size as u64 - 1).is_err());
            }
        }
    }

    #[test]
    fn buffered_tail_after_partial_kernel_copy() {
        let bytes = (0..131103).map(|n| (n % 251) as u8).collect::<Vec<_>>();
        let mut input = tempfile::tempfile().unwrap();
        let mut output = tempfile::tempfile().unwrap();
        input.write_all(&bytes).unwrap();
        let offset = 131072;
        output.write_all(&bytes[..offset]).unwrap();
        input.seek(std::io::SeekFrom::Start(offset as u64)).unwrap();
        let p = Progress::default();
        stream(
            &mut input,
            Some(&mut output),
            &p,
            65536,
            false,
            (bytes.len() - offset) as u64,
        )
        .unwrap();
        assert_eq!(p.bytes.load(Relaxed), 31);
        verify_bytes(&mut input, &mut output, &p, 65536).unwrap();
    }

    fn test_policy(
        dir: &Path,
        left: crate::storage::Medium,
        right: crate::storage::Medium,
        relation: crate::storage::Relation,
        workers: usize,
        buffer: usize,
    ) -> Policy {
        let mut policy = Policy::for_roots(dir, dir, &Default::default());
        policy.left = left;
        policy.right = right;
        policy.relation = relation;
        policy.workers = workers;
        policy.buffer = buffer;
        policy.native = false;
        #[cfg(target_os = "linux")]
        {
            policy.reflink = false;
        }
        policy
    }

    #[test]
    fn stream_to_file_pipelined_copies_hashes_and_rejects_size_changes() {
        let dir = tempfile::tempdir().unwrap();
        let policy = test_policy(
            dir.path(),
            crate::storage::Medium::Nvme,
            crate::storage::Medium::Nvme,
            crate::storage::Relation::Separate,
            4,
            1 << 20,
        );
        let len = 5 * 1024 * 1024 + 123;
        let data: Vec<u8> = (0..len).map(|i| ((i * 31 + 7) % 251) as u8).collect();
        let expected = digest(&data);

        let mut input = tempfile::tempfile().unwrap();
        input.write_all(&data).unwrap();

        for want_hash in [true, false] {
            input.rewind().unwrap();
            let mut output = tempfile::tempfile().unwrap();
            let p = Progress::default();
            let got = stream_to_file(
                &mut input,
                &mut output,
                &p,
                policy,
                want_hash,
                len as u64,
                true,
            )
            .unwrap();
            assert_eq!(got, want_hash.then_some(expected));
            assert_eq!(p.bytes.load(Relaxed), len as u64);
            assert_eq!(p.read.load(Relaxed), if want_hash { len as u64 } else { 0 });
            output.rewind().unwrap();
            let mut copied = Vec::with_capacity(len);
            output.read_to_end(&mut copied).unwrap();
            assert_eq!(copied, data);
        }

        // Truncated source (expected more bytes than available).
        input.rewind().unwrap();
        let mut out_short = tempfile::tempfile().unwrap();
        assert!(
            stream_to_file(
                &mut input,
                &mut out_short,
                &Progress::default(),
                policy,
                true,
                len as u64 + 1,
                true,
            )
            .is_err()
        );

        // Grown source (trailing byte beyond expected length).
        input.rewind().unwrap();
        let mut out_grown = tempfile::tempfile().unwrap();
        assert!(
            stream_to_file(
                &mut input,
                &mut out_grown,
                &Progress::default(),
                policy,
                true,
                len as u64 - 1,
                true,
            )
            .is_err()
        );

        // Cancellation returns promptly without hanging.
        input.rewind().unwrap();
        let mut out_cancel = tempfile::tempfile().unwrap();
        let p = Progress::default();
        p.cancel.store(true, Relaxed);
        assert!(
            stream_to_file(
                &mut input,
                &mut out_cancel,
                &p,
                policy,
                true,
                len as u64,
                true,
            )
            .is_err()
        );
    }

    #[test]
    fn stream_to_file_hdd_burst_copies_hashes_and_rejects_size_changes() {
        let dir = tempfile::tempdir().unwrap();
        let policy = test_policy(
            dir.path(),
            crate::storage::Medium::Hdd,
            crate::storage::Medium::Hdd,
            crate::storage::Relation::Shared,
            1,
            2 << 20,
        );
        let len = 5 * 1024 * 1024 + 77;
        let data: Vec<u8> = (0..len).map(|i| ((i * 17 + 13) % 251) as u8).collect();
        let expected = digest(&data);

        let mut input = tempfile::tempfile().unwrap();
        input.write_all(&data).unwrap();

        for want_hash in [true, false] {
            input.rewind().unwrap();
            let mut output = tempfile::tempfile().unwrap();
            let p = Progress::default();
            let got = stream_to_file(
                &mut input,
                &mut output,
                &p,
                policy,
                want_hash,
                len as u64,
                true,
            )
            .unwrap();
            assert_eq!(got, want_hash.then_some(expected));
            assert_eq!(p.bytes.load(Relaxed), len as u64);
            assert_eq!(p.read.load(Relaxed), if want_hash { len as u64 } else { 0 });
            output.rewind().unwrap();
            let mut copied = Vec::with_capacity(len);
            output.read_to_end(&mut copied).unwrap();
            assert_eq!(copied, data);
        }

        // Truncated and grown inputs must both fail.
        input.rewind().unwrap();
        let mut out_short = tempfile::tempfile().unwrap();
        assert!(
            stream_to_file(
                &mut input,
                &mut out_short,
                &Progress::default(),
                policy,
                true,
                len as u64 + 1,
                true,
            )
            .is_err()
        );
        input.rewind().unwrap();
        let mut out_grown = tempfile::tempfile().unwrap();
        assert!(
            stream_to_file(
                &mut input,
                &mut out_grown,
                &Progress::default(),
                policy,
                true,
                len as u64 - 1,
                true,
            )
            .is_err()
        );
    }

    #[test]
    fn copy_staged_hashed_verifies_single_side_and_detects_tampering() {
        let dir = tempfile::tempdir().unwrap();
        let policy = test_policy(
            dir.path(),
            crate::storage::Medium::Nvme,
            crate::storage::Medium::Nvme,
            crate::storage::Relation::Separate,
            2,
            1 << 20,
        );
        for len in [13 * 1024 + 5, 5 * 1024 * 1024 + 37] {
            let src = dir.path().join(format!("src-{len}"));
            let dst = dir.path().join(format!("dst-{len}"));
            let data: Vec<u8> = (0..len).map(|i| ((i * 29 + 3) % 251) as u8).collect();
            fs::write(&src, &data).unwrap();
            let expected = digest(&data);
            let stamp = Stamp::read(&fs::metadata(&src).unwrap()).unwrap();
            let mut tmp = stage(&dst).unwrap();
            let p = Progress::default();
            let out = copy_staged_hashed(
                &src,
                &mut tmp,
                &stamp,
                policy,
                Options {
                    verify: true,
                    flush: false,
                    metadata: Default::default(),
                },
                true,
                false,
                true,
                &p,
            )
            .unwrap();
            assert_eq!(out.source_hash, Some(expected));
            assert_eq!(p.verified.load(Relaxed), len as u64);
            #[cfg(target_os = "linux")]
            assert!(out.input.is_none());
            assert_eq!(fs::read(tmp.path()).unwrap(), data);

            // Tampering with staged content must be detected by verify_file_digest.
            let file = tmp.as_file_mut();
            file.seek(std::io::SeekFrom::Start(len as u64 / 2)).unwrap();
            let mut byte = [0u8; 1];
            file.read_exact(&mut byte).unwrap();
            file.seek(std::io::SeekFrom::Start(len as u64 / 2)).unwrap();
            file.write_all(&[byte[0] ^ 0xFF]).unwrap();
            assert!(
                verify_file_digest(
                    file,
                    expected,
                    len as u64,
                    &Progress::default(),
                    policy.buffer
                )
                .is_err()
            );

            // A mismatched expected stamp hash must reject the copy.
            let mut bad_stamp = stamp.clone();
            bad_stamp.hash = Some(digest(b"wrong"));
            let mut tmp_bad = stage(&dst).unwrap();
            assert!(
                copy_staged_hashed(
                    &src,
                    &mut tmp_bad,
                    &bad_stamp,
                    policy,
                    Options {
                        verify: true,
                        flush: false,
                        metadata: Default::default(),
                    },
                    true,
                    false,
                    true,
                    &Progress::default(),
                )
                .is_err()
            );
        }
    }

    #[test]
    fn read_and_write_buffered_small_roundtrip_preserves_bytes_time_and_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let target_time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_123);

        for (name, payload) in [
            ("empty", b"".as_slice()),
            ("small", b"hello fastcopy small batch payload"),
        ] {
            let src = dir.path().join(format!("src-{name}"));
            let dst = dir.path().join(format!("dst-{name}"));
            fs::write(&src, payload).unwrap();
            File::options()
                .write(true)
                .open(&src)
                .unwrap()
                .set_modified(target_time)
                .unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&src, fs::Permissions::from_mode(0o640)).unwrap();
            }

            let mut stamp = Stamp::read(&fs::metadata(&src).unwrap()).unwrap();
            stamp.hash = Some(digest(payload));
            let p = Progress::default();
            let (bytes, input_meta) = read_buffered_small(&src, &stamp, true, &p)
                .unwrap()
                .unwrap();
            assert_eq!(bytes, payload);
            assert_eq!(p.read.load(Relaxed), payload.len() as u64);

            let mut tmp = stage(&dst).unwrap();
            let written_meta =
                write_buffered_small(&bytes, &input_meta, &mut tmp, &stamp, true, &p).unwrap();
            assert_eq!(written_meta.len(), payload.len() as u64);
            assert_eq!(p.bytes.load(Relaxed), payload.len() as u64);
            assert_eq!(fs::read(tmp.path()).unwrap(), payload);
            assert_eq!(written_meta.modified().unwrap(), stamp.modified);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(written_meta.permissions().mode() & 0o777, 0o640);
            }

            // Mismatched hash must be rejected.
            let mut wrong_hash = stamp.clone();
            wrong_hash.hash = Some(digest(b"different"));
            assert!(read_buffered_small(&src, &wrong_hash, true, &Progress::default()).is_err());
        }

        // Source modified after scan must fail verify_source check.
        let src = dir.path().join("changed");
        fs::write(&src, b"before").unwrap();
        let stamp = Stamp::read(&fs::metadata(&src).unwrap()).unwrap();
        fs::write(&src, b"after!").unwrap();
        File::options()
            .write(true)
            .open(&src)
            .unwrap()
            .set_modified(stamp.modified + Duration::from_secs(2))
            .unwrap();
        assert!(read_buffered_small(&src, &stamp, true, &Progress::default()).is_err());
    }

    #[test]
    fn stream_to_file_shared_hdd_multi_worker_falls_back_to_single_buffer() {
        let dir = tempfile::tempdir().unwrap();
        let multi = test_policy(
            dir.path(),
            crate::storage::Medium::Hdd,
            crate::storage::Medium::Hdd,
            crate::storage::Relation::Shared,
            4,
            1 << 20,
        );
        let solo = test_policy(
            dir.path(),
            crate::storage::Medium::Hdd,
            crate::storage::Medium::Hdd,
            crate::storage::Relation::Shared,
            1,
            1 << 20,
        );
        let len = 5 * 1024 * 1024 + 53;
        assert_eq!(
            select_stream_mode(multi, len as u64, false),
            StreamMode::Single
        );
        assert_eq!(
            select_stream_mode(multi, len as u64, true),
            StreamMode::HddBurst
        );
        assert_eq!(
            select_stream_mode(solo, len as u64, false),
            StreamMode::HddBurst
        );

        let data: Vec<u8> = (0..len).map(|i| ((i * 23 + 11) % 251) as u8).collect();
        let expected = digest(&data);
        let mut input = tempfile::tempfile().unwrap();
        input.write_all(&data).unwrap();

        for want_hash in [true, false] {
            input.rewind().unwrap();
            let mut output = tempfile::tempfile().unwrap();
            let p = Progress::default();
            let got = stream_to_file(
                &mut input,
                &mut output,
                &p,
                multi,
                want_hash,
                len as u64,
                false,
            )
            .unwrap();
            assert_eq!(got, want_hash.then_some(expected));
            assert_eq!(p.bytes.load(Relaxed), len as u64);
            assert_eq!(p.read.load(Relaxed), if want_hash { len as u64 } else { 0 });
            output.rewind().unwrap();
            let mut copied = Vec::with_capacity(len);
            output.read_to_end(&mut copied).unwrap();
            assert_eq!(copied, data);
        }

        // Truncated and grown inputs still fail on the single-buffer path.
        input.rewind().unwrap();
        let mut out_short = tempfile::tempfile().unwrap();
        assert!(
            stream_to_file(
                &mut input,
                &mut out_short,
                &Progress::default(),
                multi,
                true,
                len as u64 + 1,
                false,
            )
            .is_err()
        );
        input.rewind().unwrap();
        let mut out_grown = tempfile::tempfile().unwrap();
        assert!(
            stream_to_file(
                &mut input,
                &mut out_grown,
                &Progress::default(),
                multi,
                true,
                len as u64 - 1,
                false,
            )
            .is_err()
        );
    }

    #[test]
    fn read_buffered_small_rejects_mismatched_length_and_non_file_without_verify_source() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("short");
        fs::write(&src, b"hello").unwrap();
        let actual_stamp = Stamp::read(&fs::metadata(&src).unwrap()).unwrap();

        // Both off-by-one mismatches and huge sizes fail before buffer allocation.
        for bad_size in [actual_stamp.size + 1, actual_stamp.size - 1, u64::MAX] {
            let mut mismatched = actual_stamp.clone();
            mismatched.size = bad_size;
            let err =
                read_buffered_small(&src, &mismatched, false, &Progress::default()).unwrap_err();
            assert!(
                err.to_string().contains("读取时文件长度改变"),
                "unexpected error for size {bad_size}: {err:#}"
            );
        }

        let subdir = dir.path().join("subdir");
        fs::create_dir(&subdir).unwrap();
        let mut dir_stamp = actual_stamp.clone();
        dir_stamp.size = fs::metadata(&subdir).unwrap().len();
        assert!(read_buffered_small(&subdir, &dir_stamp, false, &Progress::default()).is_err());
    }

    #[test]
    fn write_buffered_small_does_not_count_bytes_on_post_write_failure() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let dst = dir.path().join("dst");
        let payload = b"hello";
        fs::write(&src, payload).unwrap();
        let input_meta = fs::metadata(&src).unwrap();
        let stamp = Stamp::read(&input_meta).unwrap();

        for flush in [false, true] {
            let mut tmp = stage(&dst).unwrap();
            tmp.write_all(b"!").unwrap();
            let p = Progress::default();
            let err = write_buffered_small(payload, &input_meta, &mut tmp, &stamp, flush, &p)
                .unwrap_err();
            assert!(
                err.to_string().contains("写入字节数与预览不一致"),
                "unexpected error for flush={flush}: {err:#}"
            );
            assert_eq!(p.bytes.load(Relaxed), 0);
        }
    }

    #[test]
    fn flush_barrier_then_fsync_retries_eintr_falls_back_on_unsupported_and_propagates_hard_errors()
    {
        const TEST_ENOTTY: i32 = 25;

        // 1. Barrier succeeds after EINTR retries without invoking fsync.
        let mut barrier_calls = 0;
        let mut fsync_calls = 0;
        flush_barrier_then_fsync(
            || {
                barrier_calls += 1;
                if barrier_calls < 3 {
                    Err(std::io::Error::from(std::io::ErrorKind::Interrupted))
                } else {
                    Ok(())
                }
            },
            || {
                fsync_calls += 1;
                Ok(())
            },
            TEST_ENOTTY,
        )
        .unwrap();
        assert_eq!(barrier_calls, 3);
        assert_eq!(fsync_calls, 0);

        // 2. Unsupported, InvalidInput, and ENOTTY fall back to EINTR-retrying fsync.
        let enotty_err = std::io::Error::from_raw_os_error(TEST_ENOTTY);
        assert!(
            !matches!(
                enotty_err.kind(),
                std::io::ErrorKind::Unsupported | std::io::ErrorKind::InvalidInput
            ),
            "TEST_ENOTTY must exercise the raw_os_error fallback branch"
        );
        let fallback_errors = [
            || std::io::Error::new(std::io::ErrorKind::Unsupported, "enotsup"),
            || std::io::Error::new(std::io::ErrorKind::InvalidInput, "einval"),
            || std::io::Error::from_raw_os_error(TEST_ENOTTY),
        ];
        for make_err in fallback_errors {
            let mut barrier_calls = 0;
            let mut fsync_calls = 0;
            flush_barrier_then_fsync(
                || {
                    barrier_calls += 1;
                    if barrier_calls == 1 {
                        Err(std::io::Error::from(std::io::ErrorKind::Interrupted))
                    } else {
                        Err(make_err())
                    }
                },
                || {
                    fsync_calls += 1;
                    if fsync_calls == 1 {
                        Err(std::io::Error::from(std::io::ErrorKind::Interrupted))
                    } else {
                        Ok(())
                    }
                },
                TEST_ENOTTY,
            )
            .unwrap();
            assert_eq!(barrier_calls, 2);
            assert_eq!(fsync_calls, 2);
        }

        // 3. Fallback fsync errors propagate directly without retrying barrier.
        let mut barrier_calls = 0;
        let mut fsync_calls = 0;
        let err = flush_barrier_then_fsync(
            || {
                barrier_calls += 1;
                Err(std::io::Error::new(
                    std::io::ErrorKind::Unsupported,
                    "enotsup",
                ))
            },
            || {
                fsync_calls += 1;
                Err(std::io::Error::new(
                    std::io::ErrorKind::StorageFull,
                    "enospc",
                ))
            },
            TEST_ENOTTY,
        )
        .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::StorageFull);
        assert_eq!(barrier_calls, 1);
        assert_eq!(fsync_calls, 1);

        // 4. Hard errors (EIO/ENOSPC/EBADF/EPERM) propagate directly without fsync fallback.
        let hard_errors = [
            std::io::Error::new(std::io::ErrorKind::StorageFull, "enospc"),
            std::io::Error::other("eio"),
            std::io::Error::new(std::io::ErrorKind::PermissionDenied, "eperm"),
            std::io::Error::from_raw_os_error(9), // EBADF on Unix
        ];
        for hard_err in hard_errors {
            let expected_kind = hard_err.kind();
            let expected_raw = hard_err.raw_os_error();
            let mut err_slot = Some(hard_err);
            let mut fsync_calls = 0;
            let got = flush_barrier_then_fsync(
                || Err(err_slot.take().unwrap()),
                || {
                    fsync_calls += 1;
                    Ok(())
                },
                TEST_ENOTTY,
            )
            .unwrap_err();
            assert_eq!(got.kind(), expected_kind);
            assert_eq!(got.raw_os_error(), expected_raw);
            assert_eq!(fsync_calls, 0);
        }

        // 5. Predicate rejects Interrupted and unrelated raw errnos.
        assert!(!is_fcntl_sync_unsupported(
            &std::io::Error::from(std::io::ErrorKind::Interrupted),
            TEST_ENOTTY
        ));
        assert!(!is_fcntl_sync_unsupported(
            &std::io::Error::from_raw_os_error(TEST_ENOTTY + 1),
            TEST_ENOTTY
        ));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_flush_and_durable_sync_succeed_on_regular_file() {
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(b"barrier-sync-test").unwrap();
        flush_file_data(&file).unwrap();
        sync_file_durable(&file).unwrap();
    }
}

#[test]
fn failed_copy_preserves_replacement_before_capture() {
    let tmp = tempfile::tempdir().unwrap();
    let mut file = stage(&tmp.path().join("dest")).unwrap();
    file.write_all(b"unfinished").unwrap();
    let path = file.path().to_owned();
    fs::rename(&path, tmp.path().join("moved")).unwrap();
    fs::write(&path, b"other writer").unwrap();
    drop(file);
    assert_eq!(fs::read(path).unwrap(), b"other writer");
}

#[test]
fn directory_stage_rejects_unexpected_children_without_removing_them() {
    let temp = tempfile::tempdir().unwrap();
    let dst = temp.path().join("target");
    let mut stage = StageDir::new(&dst).unwrap();
    let other = stage.path().join("unexpected");
    fs::write(&other, b"keep").unwrap();
    assert!(stage.publish(&dst).is_err());
    drop(stage);
    assert!(!dst.exists());
    assert_eq!(fs::read(other).unwrap(), b"keep");
}
