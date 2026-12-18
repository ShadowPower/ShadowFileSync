//! NTFS named data streams belong to the staged file and move with it.
//! Only enumerate the source, never invent stream names from job input.
use super::*;
use std::{
    ffi::OsString,
    io::Error,
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        fs::OpenOptionsExt,
    },
};
use windows_sys::Win32::{
    Foundation::{
        ERROR_HANDLE_EOF, ERROR_INVALID_FUNCTION, ERROR_INVALID_PARAMETER, ERROR_NOT_SUPPORTED,
        HANDLE, INVALID_HANDLE_VALUE,
    },
    Storage::FileSystem::*,
};

struct Search(HANDLE);
impl Drop for Search {
    fn drop(&mut self) {
        unsafe {
            FindClose(self.0);
        }
    }
}

fn list(path: &Path) -> Result<Vec<(OsString, u64)>> {
    let name: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut data = WIN32_FIND_STREAM_DATA::default();
    // SAFETY: name is NUL-terminated. The record and search handle outlive each call.
    let handle = unsafe {
        FindFirstStreamW(
            name.as_ptr(),
            FindStreamInfoStandard,
            std::ptr::from_mut(&mut data).cast(),
            0,
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        let e = Error::last_os_error();
        return match e.raw_os_error().map(|v| v as u32) {
            Some(
                ERROR_HANDLE_EOF
                | ERROR_NOT_SUPPORTED
                | ERROR_INVALID_FUNCTION
                | ERROR_INVALID_PARAMETER,
            ) => Ok(vec![]),
            _ => Err(e).context("无法枚举备用数据流"),
        };
    }
    let handle = Search(handle);
    let mut entries = Vec::new();
    loop {
        let end = data
            .cStreamName
            .iter()
            .position(|c| *c == 0)
            .context("数据流名称过长")?;
        let raw = &data.cStreamName[..end];
        if !raw.iter().copied().eq("::$DATA".encode_utf16()) {
            let name = OsString::from_wide(raw);
            let text = name.to_string_lossy();
            let stream = text
                .strip_prefix(':')
                .and_then(|s| s.strip_suffix(":$DATA"))
                .context("不支持的数据流类型")?;
            ensure!(
                !stream.is_empty() && !stream.contains([':', '/', '\\']),
                "无效的数据流名称"
            );
            entries.push((name, u64::try_from(data.StreamSize)?));
        }
        if unsafe { FindNextStreamW(handle.0, std::ptr::from_mut(&mut data).cast()) } == 0 {
            let e = Error::last_os_error();
            ensure!(
                e.raw_os_error() == Some(ERROR_HANDLE_EOF as i32),
                "读取备用数据流失败：{e}"
            );
            break;
        }
    }
    entries.sort_unstable();
    Ok(entries)
}

// FFS 14.11: skip ADS rejected by ReFS. A rejection on the destination
// is not evidence that a source read, permission or media failure is safe.
// Verified transfers (including version backup and restore) stay strict.
fn stream_limit(code: Option<i32>, verified: bool, refs: impl FnOnce() -> bool) -> bool {
    use windows_sys::Win32::Foundation::{ERROR_FILE_SYSTEM_LIMITATION, ERROR_FILE_TOO_LARGE};
    !verified
        && matches!(
            code.map(|n| n as u32),
            Some(
                ERROR_NOT_SUPPORTED
                    | ERROR_INVALID_FUNCTION
                    | ERROR_FILE_TOO_LARGE
                    | ERROR_FILE_SYSTEM_LIMITATION
            )
        )
        && refs()
}

use file_id::on_refs;

#[test]
fn refs_stream_limit_only_relaxes_unverified_destination_capability_errors() {
    use windows_sys::Win32::Foundation::*;
    for code in [
        ERROR_NOT_SUPPORTED,
        ERROR_FILE_TOO_LARGE,
        ERROR_FILE_SYSTEM_LIMITATION,
        ERROR_INVALID_FUNCTION,
    ] {
        assert!(stream_limit(Some(code as i32), false, || true));
        assert!(!stream_limit(Some(code as i32), false, || false));
        assert!(!stream_limit(Some(code as i32), true, || true));
    }
    for code in [
        ERROR_ACCESS_DENIED,
        ERROR_DISK_FULL,
        ERROR_CRC,
        ERROR_SHARING_VIOLATION,
        ERROR_ALREADY_EXISTS,
    ] {
        assert!(!stream_limit(Some(code as i32), false, || panic!(
            "not a stream limit"
        )));
    }
}

pub(super) fn copy(
    src: &Path,
    input: &File,
    tmp: &tempfile::NamedTempFile,
    options: &Options,
    p: &Progress,
    buffer: usize,
) -> Result<Vec<OsString>> {
    let entries = list(src)?;
    if entries.is_empty() {
        return Ok(Vec::new());
    }
    let identity = |file: &File| same_file::Handle::from_file(file.try_clone()?);
    let source = identity(input)?;
    let target = identity(tmp.as_file())?;
    let mut skipped = Vec::new();
    let mut expected = Vec::with_capacity(entries.len());
    let refs = !options.verify && on_refs(tmp.as_file());
    let can_omit = |err: &Error| {
        stream_limit(err.raw_os_error(), options.verify, || {
            on_refs(tmp.as_file())
        })
    };
    for (name, size) in &entries {
        p.check()?;
        let mut from = src.as_os_str().to_owned();
        from.push(name);
        let mut to = tmp.path().as_os_str().to_owned();
        to.push(name);
        let mut reader = File::options()
            .read(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(from)
            .context(SourceRead)?;
        ensure!(identity(&reader)? == source, "读取备用数据流时源文件被替换");
        let mut open = File::options();
        open.read(true).write(true).create_new(true);
        if refs {
            open.access_mode(FILE_GENERIC_READ | FILE_GENERIC_WRITE | DELETE);
        }
        let opened = open.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT).open(&to);
        let mut writer = match opened {
            Ok(writer) => writer,
            Err(e) if can_omit(&e) => {
                skipped.push(name.clone());
                continue;
            }
            Err(e) => {
                return Err(e).with_context(|| {
                    format!(
                        "无法保留备用数据流 {}，请检查目标卷支持",
                        name.to_string_lossy()
                    )
                });
            }
        };
        ensure!(identity(&writer)? == target, "暂存文件被替换");
        if let Err(error) = stream(&mut reader, Some(&mut writer), p, buffer, false, *size) {
            if !error.is::<SourceRead>() && error.downcast_ref::<Error>().is_some_and(can_omit) {
                // A stream can hit its size limit after a partial write.
                // Mark just this stream for deletion through its open handle.
                discard_stream(&writer)?;
                drop(writer);
                skipped.push(name.clone());
                continue;
            }
            return Err(error);
        }
        expected.push((name.clone(), *size));
        if options.flush || options.verify {
            writer.sync_all()?;
        }
        if options.verify {
            verify_bytes(&mut reader, &mut writer, p, buffer)?;
        }
    }
    ensure!(
        list(src)? == entries && list(tmp.path())? == expected,
        "备用数据流在复制期间发生变化"
    );
    Ok(skipped)
}

fn discard_stream(writer: &File) -> Result<()> {
    use std::os::windows::io::AsRawHandle;
    let disposition = FILE_DISPOSITION_INFO { DeleteFile: true };
    // SAFETY: The stream was created exclusively on the staging file.
    // The structure is valid through the synchronous kernel call.
    let ok = unsafe {
        SetFileInformationByHandle(
            writer.as_raw_handle(),
            FileDispositionInfo,
            std::ptr::from_ref(&disposition).cast(),
            std::mem::size_of_val(&disposition) as u32,
        )
    };
    if ok == 0 {
        return Err(Error::last_os_error()).context("无法清除未写完的备用数据流");
    }
    Ok(())
}

// NTFS allocates sparse ranges in 64 KiB units. Keep hashing and verifying
// the entire logical stream even when the destination skips zero runs.
pub(super) struct Sparse<'a>(pub(super) &'a mut File);
impl Write for Sparse<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        const BLOCK: usize = 65536;
        static ZERO: [u8; BLOCK] = [0; BLOCK];
        let zero = |chunk: &[u8]| chunk == &ZERO[..chunk.len()];
        let hole = zero(&bytes[..bytes.len().min(BLOCK)]);
        let len = bytes
            .chunks(BLOCK)
            .take_while(|chunk| zero(chunk) == hole)
            .map(<[u8]>::len)
            .sum::<usize>();
        if hole {
            self.0.seek_relative(len as i64)?;
            Ok(len)
        } else {
            self.0.write(&bytes[..len])
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

pub(super) fn enable_sparse(input: &File, output: &File) -> Result<bool> {
    use std::os::windows::{fs::MetadataExt, io::AsRawHandle};
    use windows_sys::Win32::System::{IO::DeviceIoControl, Ioctl::FSCTL_SET_SPARSE};
    if input.metadata()?.file_attributes() & FILE_ATTRIBUTE_SPARSE_FILE == 0 {
        return Ok(false);
    }
    let mut returned = 0;
    // SAFETY: Synchronous ioctl, no data buffers. Unsupported targets receive
    // a regular copy, with the same content and verification policy.
    Ok(unsafe {
        DeviceIoControl(
            output.as_raw_handle(),
            FSCTL_SET_SPARSE,
            std::ptr::null(),
            0,
            std::ptr::null_mut(),
            0,
            &mut returned,
            std::ptr::null_mut(),
        )
    } != 0)
}

#[test]
fn sparse_writes_preserve_data_islands_and_final_hole() {
    let mut file = tempfile::tempfile().unwrap();
    let mut data = vec![0; 65536 * 6 + 177];
    data[65536] = 1;
    data[65536 * 4 - 1] = 2;
    Sparse(&mut file).write_all(&data).unwrap();
    file.set_len(data.len() as u64).unwrap();
    file.rewind().unwrap();
    let mut actual = Vec::new();
    file.read_to_end(&mut actual).unwrap();
    assert!(data == actual);
}

// Do not write plaintext to a staging file before checking that the
// destination honored FILE_ATTRIBUTE_ENCRYPTED. EFS uses the current user's
// certificate. This is a logical copy, not a raw backup of the source keys.
pub(super) fn ensure_encryption(input: &File, tmp: &mut tempfile::NamedTempFile) -> Result<()> {
    use std::os::windows::fs::MetadataExt;
    let encrypted = |file: &File| -> std::io::Result<bool> {
        Ok(file.metadata()?.file_attributes() & FILE_ATTRIBUTE_ENCRYPTED != 0)
    };
    if !encrypted(input)? || encrypted(tmp.as_file())? {
        return Ok(());
    }
    let dir = tmp.path().parent().context("缺少暂存目录")?;
    let secure = tempfile::Builder::new()
        .prefix(".shadow-")
        .suffix(".sfs_tmp")
        .make_in(dir, |path| {
            File::options()
                .read(true)
                .write(true)
                .create_new(true)
                .attributes(FILE_ATTRIBUTE_ENCRYPTED)
                .open(path)
        })
        .context("无法在目标卷创建 EFS 加密暂存文件")?;
    ensure!(
        encrypted(secure.as_file())?,
        "目标卷未启用 EFS 加密，已停止写入"
    );
    *tmp = secure;
    Ok(())
}

#[test]
fn discard_incomplete_ads_keeps_main_and_other_streams() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test");
    let keep = dir.path().join("test:keep");
    let partial = dir.path().join("test:incomplete");
    fs::write(&path, b"main").unwrap();
    fs::write(&keep, b"keep").unwrap();
    let mut stream = File::options()
        .create_new(true)
        .access_mode(FILE_GENERIC_READ | FILE_GENERIC_WRITE | DELETE)
        .open(&partial)
        .unwrap();
    stream.write_all(b"partial").unwrap();
    discard_stream(&stream).unwrap();
    drop(stream);
    assert_eq!(fs::read(&path).unwrap(), b"main");
    assert_eq!(fs::read(&keep).unwrap(), b"keep");
    assert_eq!(
        fs::read(&partial).unwrap_err().kind(),
        std::io::ErrorKind::NotFound
    );
}
