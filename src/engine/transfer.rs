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
            let n = file.read(buf)?;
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
                        self.released_id == file_id::exact_at(self.path())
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
                .and_then(|h| file_id::handle(h.as_file()));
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

    // Keep the writer open for resumable peer transfers. A failed rename
    // returns ownership to this guard, including its identity-aware cleanup.
    pub(crate) fn persist_checked(
        mut self,
        dst: &Path,
        replace: bool,
        sealed: &Metadata,
    ) -> Result<File> {
        self.check_sealed(sealed)?;
        let file = self.0.take().unwrap();
        let result = if replace {
            file.persist(dst)
        } else {
            file.persist_noclobber(dst)
        };
        result.map_err(|error| {
            self.0 = Some(error.file);
            error.error.into()
        })
    }

    pub(crate) fn check_sealed(&self, sealed: &Metadata) -> Result<()> {
        let named = self.check_identity(sealed)?;
        ensure!(
            named.len() == sealed.len() && named.modified()? == sealed.modified()?,
            "暂存文件发生变化，请重新比较"
        );
        Ok(())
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
    // Keep the actual input handle until a batched read-back completes.
    #[cfg(target_os = "linux")]
    pub input: File,
    pub meta: Metadata,
    pub omitted: Vec<std::ffi::OsString>,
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
    let (mut input, input_meta) = open_input_with_meta(src).context(SourceRead)?;
    if verify_source {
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
            !special(&input_meta) && Stamp::read(&input_meta)?.same(stamp),
            "比较后路径已改变，请重新比较：{}",
            src.display()
        );
    }
    #[cfg(windows)]
    streams::ensure_encryption(&input, tmp)?;
    #[cfg(windows)]
    if options.metadata.permissions {
        efs::copy_users(src, &input, tmp)?;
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
    let minimum = 128 * 1024;
    #[cfg(target_os = "linux")]
    let minimum = if policy.reflink { 4096 } else { minimum };
    #[cfg(windows)]
    permissions::compression(&input_meta, output);
    #[cfg(windows)]
    let sparse = streams::enable_sparse(&input, output)?;
    #[cfg(not(windows))]
    let sparse = false;
    let native = if !sparse && policy.native && stamp.hash.is_none() && stamp.size >= minimum {
        native::copy(&mut input, output, stamp.size, policy, p)?
    } else {
        0
    };
    let hash = if native != 0 && native == stamp.size {
        None
    } else {
        #[cfg(windows)]
        let mut holes;
        #[cfg(windows)]
        let sink: &mut dyn Write = if sparse {
            holes = streams::Sparse(output);
            &mut holes
        } else {
            output
        };
        #[cfg(not(windows))]
        let sink = &mut *output;
        stream(
            &mut input,
            Some(sink),
            p,
            policy.buffer,
            stamp.hash.is_some(),
            stamp.size - native,
        )?
    };
    p.check()?;
    ensure!(hash == stamp.hash, "源文件内容已改变");
    if sparse {
        // Seeking across a trailing hole does not extend the logical EOF.
        output.set_len(stamp.size)?;
    }
    #[cfg(windows)]
    ensure!(
        output.metadata()?.len() == stamp.size,
        "写入字节数与预览不一致"
    );
    #[cfg(windows)]
    let omitted = streams::copy(src, &input, tmp, &options, p, policy.buffer)?;
    #[cfg(not(windows))]
    let omitted = Vec::new();
    #[cfg(windows)]
    let output = tmp.as_file_mut();
    // Some Windows implementations reset DOS flags when setting time.
    // Apply attributes last, including read-only, before sealing the file.
    #[cfg(windows)]
    output.set_modified(stamp.modified)?;
    let finalize = (|| -> Result<Metadata> {
        permissions::copy_with_meta(&input, &input_meta, output, options.metadata)?;
        #[cfg(not(windows))]
        output.set_modified(stamp.modified)?;
        if options.flush || options.verify {
            output.sync_all()?;
        }
        let meta = output.metadata()?;
        ensure!(meta.len() == stamp.size, "写入字节数与预览不一致");
        if options.verify {
            drop_page_cache(output);
            verify_bytes(&mut input, output, p, policy.buffer)?;
        }
        Ok(meta)
    })();
    let meta = finalize?;
    Ok(CopyOutput {
        #[cfg(target_os = "linux")]
        input,
        meta,
        omitted,
    })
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
