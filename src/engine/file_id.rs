//! Stable hints from the filesystem. Zero and missing IDs are equivalent.
//! Keep the device out of the on-disk value so a remount can still match.
use super::*;
use std::num::NonZeroU64;

pub(super) type FileId = Option<NonZeroU64>;

#[cfg(unix)]
pub(super) fn metadata(meta: &Metadata) -> FileId {
    use std::os::unix::fs::MetadataExt;
    if meta.is_file() && meta.nlink() == 1 {
        NonZeroU64::new(meta.ino())
    } else {
        None
    }
}

#[cfg(not(unix))]
pub(super) fn metadata(_: &Metadata) -> FileId {
    None
}

// The v11 history has room for one 64-bit fingerprint. Keep ordinary
// NTFS indices unchanged. On ReFS both halves matter. The fingerprint
// only nominates a move, which still needs uniqueness and file checks.
#[cfg(any(windows, test))]
fn windows_print(id: [u8; 16]) -> FileId {
    let raw = u128::from_le_bytes(id);
    if matches!(raw, 0 | u128::MAX) || raw == u64::MAX as u128 {
        return None;
    }
    let value = if raw >> 64 == 0 {
        raw as u64
    } else {
        twox_hash::XxHash3_128::oneshot(&id) as u64
    };
    NonZeroU64::new(value)
}

#[cfg(windows)]
pub(super) fn wide(file: &File) -> Option<(u64, [u8; 16])> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::*;
    let mut id = FILE_ID_INFO::default();
    // SAFETY: the output buffer and borrowed handle live through the query.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileIdInfo,
            std::ptr::from_mut(&mut id).cast(),
            std::mem::size_of_val(&id) as u32,
        )
    };
    (ok != 0 && windows_print(id.FileId.Identifier).is_some())
        .then_some((id.VolumeSerialNumber, id.FileId.Identifier))
}

#[cfg(windows)]
fn file_info(
    file: &File,
    single_link: bool,
) -> Option<windows_sys::Win32::Storage::FileSystem::BY_HANDLE_FILE_INFORMATION> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
        GetFileInformationByHandle,
    };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: The borrowed handle and the output structure live through the call.
    let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) };
    let links_ok = if single_link {
        info.nNumberOfLinks == 1
    } else {
        info.nNumberOfLinks >= 1
    };
    (ok != 0
        && links_ok
        && info.dwFileAttributes & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT) == 0)
        .then_some(info)
}

#[cfg(windows)]
fn single_info(
    file: &File,
) -> Option<windows_sys::Win32::Storage::FileSystem::BY_HANDLE_FILE_INFORMATION> {
    file_info(file, true)
}

#[cfg(windows)]
fn handle_id(file: &File, single_link: bool) -> FileId {
    let info = file_info(file, single_link)?;
    if let Some((_, id)) = wide(file) {
        return windows_print(id);
    }
    // On ReFS a legacy index may be the low half of several file IDs.
    if on_refs(file) {
        return None;
    }
    let raw = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
    windows_print(u128::from(raw).to_le_bytes())
}

#[cfg(windows)]
pub(super) fn handle(file: &File) -> FileId {
    handle_id(file, true)
}

#[cfg(windows)]
pub(super) fn exact_handle(file: &File) -> FileId {
    handle_id(file, false)
}

#[cfg(windows)]
fn open_entry(path: &Path) -> std::io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
    File::options()
        .access_mode(0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

#[cfg(windows)]
pub(super) fn single(path: &Path) -> std::io::Result<bool> {
    Ok(single_info(&open_entry(path)?).is_some())
}

#[cfg(windows)]
pub(super) fn exact_at(path: &Path) -> FileId {
    exact_handle(&open_entry(path).ok()?)
}

#[cfg(windows)]
pub(super) fn at(path: &Path) -> FileId {
    handle(&open_entry(path).ok()?)
}

// Windows DirEntry metadata lacks an index. Read all IDs for the directory
// in blocks, avoiding an extra file open for each entry on network shares.
// Some filesystems do not implement this class. The main scan stays usable.
#[cfg(windows)]
pub(super) fn directory(
    path: &Path,
    p: &Progress,
) -> Option<HashMap<std::ffi::OsString, NonZeroU64>> {
    enumerate(path, p, true).or_else(|| enumerate(path, p, false))
}

#[cfg(windows)]
std::thread_local! {
    static ENUM_BUF: std::cell::RefCell<(Vec<u8>, Vec<u16>)> =
        std::cell::RefCell::new((vec![0u8; 64 * 1024], Vec::with_capacity(260)));
}

#[cfg(windows)]
fn enumerate(
    path: &Path,
    p: &Progress,
    extended: bool,
) -> Option<HashMap<std::ffi::OsString, NonZeroU64>> {
    use std::{
        ffi::OsString,
        mem::offset_of,
        os::windows::{ffi::OsStringExt, fs::OpenOptionsExt, io::AsRawHandle},
    };
    use windows_sys::Win32::{
        Foundation::ERROR_NO_MORE_FILES,
        Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_ID_BOTH_DIR_INFO as Info,
            FILE_ID_EXTD_DIR_INFO as Wide, FILE_LIST_DIRECTORY, FileIdBothDirectoryInfo,
            FileIdExtdDirectoryInfo, GetFileInformationByHandleEx,
        },
    };
    let dir = File::options()
        .access_mode(FILE_LIST_DIRECTORY)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        .ok()?;
    if !extended && on_refs(&dir) {
        return None;
    }
    let mut ids = HashMap::new();
    let (class, name_offset, length, id_offset, width) = if extended {
        (
            FileIdExtdDirectoryInfo,
            offset_of!(Wide, FileName),
            offset_of!(Wide, FileNameLength),
            offset_of!(Wide, FileId),
            16,
        )
    } else {
        (
            FileIdBothDirectoryInfo,
            offset_of!(Info, FileName),
            offset_of!(Info, FileNameLength),
            offset_of!(Info, FileId),
            8,
        )
    };
    // Some SMB implementations repeat a page of invalid IDs forever.
    // Track entries without usable IDs too, and fall back to the normal
    // scan if enumeration makes no progress.
    let mut missing = std::collections::HashSet::new();
    let mut any_id = false;
    ENUM_BUF.with(|cell| {
        let mut guard = cell.borrow_mut();
        let (buf, name_buf) = &mut *guard;
        if buf.len() != 64 * 1024 {
            buf.resize(64 * 1024, 0);
        }
        loop {
            p.check().ok()?;
            // SAFETY: Both handles remain live. Only the allocated bytes of buf
            // are writable. Parse fields as byte slices to avoid alignment casts.
            let ok = unsafe {
                GetFileInformationByHandleEx(
                    dir.as_raw_handle(),
                    class,
                    buf.as_mut_ptr().cast(),
                    buf.len() as u32,
                )
            };
            if ok == 0 {
                return (std::io::Error::last_os_error().raw_os_error()
                    == Some(ERROR_NO_MORE_FILES as i32)
                    && (!extended || any_id))
                    .then_some(ids);
            }
            let mut data = buf.as_slice();
            loop {
                let next = u32::from_le_bytes(data.get(..4)?.try_into().ok()?) as usize;
                let bytes =
                    u32::from_le_bytes(data.get(length..length + 4)?.try_into().ok()?) as usize;
                let end = name_offset.checked_add(bytes)?;
                if bytes == 0 || !bytes.is_multiple_of(2) || (next != 0 && next < end) {
                    return None;
                }
                let mut raw = [0; 16];
                raw[..width].copy_from_slice(data.get(id_offset..id_offset + width)?);
                name_buf.clear();
                let chunks = data.get(name_offset..end)?.as_chunks::<2>().0;
                name_buf.reserve(chunks.len());
                for s in chunks {
                    let unit = u16::from_le_bytes([s[0], s[1]]);
                    if unit == 0 {
                        return None;
                    }
                    name_buf.push(unit);
                }
                let name = OsString::from_wide(name_buf);
                if let Some(id) = windows_print(raw) {
                    any_id = true;
                    if missing.contains(&name) || ids.insert(name, id).is_some() {
                        return None;
                    }
                } else if ids.contains_key(&name) || !missing.insert(name) {
                    return None;
                }
                if next == 0 {
                    break;
                }
                data = data.get(next..)?;
            }
        }
    })
}

#[test]
fn wide_windows_indices_preserve_ntfs_and_reject_sentinels() {
    for value in [0, u64::MAX as u128, u128::MAX] {
        assert!(windows_print(value.to_le_bytes()).is_none());
    }
    let ntfs = 0x00010000_00001234u128;
    assert_eq!(
        windows_print(ntfs.to_le_bytes()).unwrap().get(),
        ntfs as u64
    );
    let refs = |high: u128| windows_print(((high << 64) | ntfs).to_le_bytes()).unwrap();
    assert_ne!(refs(1), refs(2));
}

#[cfg(windows)]
#[test]
fn directory_and_open_file_agree_for_move_detection() {
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("École 文件.txt");
    fs::write(&file, b"fingerprint").unwrap();
    let ids = directory(root.path(), &Progress::default()).unwrap();
    let id = at(&file).unwrap();
    assert_eq!(ids.get(file.file_name().unwrap()), Some(&id));
    let renamed = root.path().join("moved.txt");
    fs::rename(&file, &renamed).unwrap();
    assert_eq!(at(&renamed), Some(id));
    assert!(single(&renamed).unwrap());
    fs::hard_link(&renamed, &file).unwrap();
    assert!(!single(&renamed).unwrap());
    assert!(at(&file).is_none());
}

#[cfg(windows)]
pub(super) fn on_refs(file: &File) -> bool {
    use std::{os::windows::io::AsRawHandle, ptr::null_mut};
    use windows_sys::Win32::Storage::FileSystem::GetVolumeInformationByHandleW;
    let mut name = [0u16; 32];
    // SAFETY: The file handle stays open. Only the file-system name is
    // requested, in a writable buffer of the indicated UTF-16 length.
    let ok = unsafe {
        GetVolumeInformationByHandleW(
            file.as_raw_handle(),
            null_mut(),
            0,
            null_mut(),
            null_mut(),
            null_mut(),
            name.as_mut_ptr(),
            name.len() as u32,
        )
    };
    ok != 0
        && name[4] == 0
        && name[..4].iter().zip(*b"ReFS").all(|(&unit, expected)| {
            u8::try_from(unit).is_ok_and(|b| b.eq_ignore_ascii_case(&expected))
        })
}

// A foreign paired database stores only a 64-bit fingerprint. Some ReFS
// producers use a different mapping. Require a real 128-bit index on an
// identified ReFS volume before considering the content fallback.
#[cfg(windows)]
pub(super) fn refs_index(path: &Path) -> bool {
    open_entry(path).is_ok_and(|file| {
        single_info(&file).is_some()
            && wide(&file).is_some_and(|(_, id)| u128::from_le_bytes(id) >> 64 != 0)
            && on_refs(&file)
    })
}
