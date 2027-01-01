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
pub(crate) fn dir_handle(file: &File) -> FileId {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
        GetFileInformationByHandle,
    };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: The borrowed handle and the output structure live through the call.
    let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) };
    if ok == 0
        || info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY == 0
        || info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
    {
        return None;
    }
    if let Some((_, id)) = wide(file) {
        return windows_print(id);
    }
    if on_refs(file) {
        return None;
    }
    let raw = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
    windows_print(u128::from(raw).to_le_bytes())
}

#[cfg(windows)]
pub(super) fn dir_at(path: &Path) -> FileId {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    };
    let dir = File::options()
        .access_mode(0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .ok()?;
    dir_handle(&dir)
}

#[cfg(windows)]
pub(super) fn entry_meta_and_id(path: &Path, is_dir: bool) -> std::io::Result<(Metadata, FileId)> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    };
    let file = File::options()
        .access_mode(0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let meta = file.metadata()?;
    let id = if special(&meta) || meta.is_dir() != is_dir {
        None
    } else if is_dir {
        dir_handle(&file)
    } else {
        exact_handle(&file)
    };
    Ok((meta, id))
}

#[cfg(windows)]
pub(super) fn at(path: &Path) -> FileId {
    handle(&open_entry(path).ok()?)
}

// A missing device probe also reports network_volume=false. Require a
// positively identified local drive before relying on batch metadata.
#[cfg(windows)]
pub(super) fn local_drive(path: &Path) -> bool {
    use std::path::Prefix;
    use windows_sys::Win32::{
        Storage::FileSystem::GetDriveTypeW,
        System::WindowsProgramming::{DRIVE_FIXED, DRIVE_RAMDISK, DRIVE_REMOVABLE},
    };
    let Some(Prefix::Disk(letter) | Prefix::VerbatimDisk(letter)) =
        crate::storage::share::prefix(path)
    else {
        return false;
    };
    let root = [letter as u16, b':' as u16, b'\\' as u16, 0];
    // SAFETY: root is a NUL-terminated UTF-16 drive root.
    matches!(
        unsafe { GetDriveTypeW(root.as_ptr()) },
        DRIVE_FIXED | DRIVE_RAMDISK | DRIVE_REMOVABLE
    )
}

// Keep only the fields used by a local stamp while validating a whole
// directory. Never emit a partial page to the scanner before EOF.
#[cfg(windows)]
pub(super) struct Directory {
    pub entries: HashMap<std::ffi::OsString, DirectoryEntry>,
    pub plain: bool,
}

#[cfg(windows)]
pub(super) struct DirectoryEntry {
    pub id: FileId,
    dir: bool,
    size: u64,
    modified: SystemTime,
}

#[cfg(windows)]
impl DirectoryEntry {
    pub fn stamp(self, parent: &Path, name: &std::ffi::OsStr) -> Stamp {
        if self.dir {
            let id = self.id.or_else(|| dir_at(&parent.join(name)));
            Stamp::local(true, 0, self.modified, None).with_preview_id(id)
        } else {
            let id = self.id.or_else(|| exact_at(&parent.join(name)));
            Stamp::local(false, self.size, self.modified, id)
        }
    }
}

#[cfg(windows)]
pub(super) fn directory(path: &Path, p: &Progress, local: bool) -> Option<Directory> {
    enumerate(path, p, true, local).or_else(|| {
        p.check().ok()?;
        enumerate(path, p, false, local)
    })
}

#[cfg(windows)]
std::thread_local! {
    static ENUM_BUF: std::cell::RefCell<(Vec<u64>, Vec<u16>)> =
        std::cell::RefCell::new((vec![0u64; 8 * 1024], Vec::with_capacity(260)));
}

#[cfg(windows)]
fn enumerate(path: &Path, p: &Progress, extended: bool, local: bool) -> Option<Directory> {
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    use windows_sys::Win32::{
        Foundation::ERROR_NO_MORE_FILES,
        Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_LIST_DIRECTORY, FileIdBothDirectoryInfo,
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
    let mut batch = Directory {
        entries: HashMap::new(),
        plain: local,
    };
    let class = if extended {
        FileIdExtdDirectoryInfo
    } else {
        FileIdBothDirectoryInfo
    };
    ENUM_BUF.with(|cell| {
        let mut guard = cell.borrow_mut();
        let (words, name_buf) = &mut *guard;
        if words.len() != 8 * 1024 {
            words.resize(8 * 1024, 0);
        }
        // SAFETY: `words` is a live Vec<u64> (8-byte aligned as required by
        // FileId*DirectoryInfo), reinterpreted as a 64 KiB byte buffer.
        let buf: &mut [u8] = unsafe {
            std::slice::from_raw_parts_mut(words.as_mut_ptr().cast::<u8>(), words.len() * 8)
        };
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
                if std::io::Error::last_os_error().raw_os_error()
                    != Some(ERROR_NO_MORE_FILES as i32)
                {
                    return None;
                }
                batch.entries.remove(std::ffi::OsStr::new("."));
                batch.entries.remove(std::ffi::OsStr::new(".."));
                // Confirm empty results with read_dir before inferring deletions.
                if batch.entries.is_empty() {
                    batch.plain = false;
                } else if !batch.entries.values().any(|item| item.id.is_some()) {
                    return None;
                }
                return Some(batch);
            }
            batch.add_page(buf, name_buf, extended)?;
        }
    })
}

#[cfg(windows)]
impl Directory {
    fn add_page(&mut self, mut data: &[u8], name_buf: &mut Vec<u16>, extended: bool) -> Option<()> {
        use std::{ffi::OsString, mem::offset_of, os::windows::ffi::OsStringExt};
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_ID_BOTH_DIR_INFO as Info,
            FILE_ID_EXTD_DIR_INFO as Wide,
        };
        // The two layouts share the prefix up to and including EaSize.
        const {
            assert!(offset_of!(Info, LastWriteTime) == offset_of!(Wide, LastWriteTime));
            assert!(offset_of!(Info, EndOfFile) == offset_of!(Wide, EndOfFile));
            assert!(offset_of!(Info, FileAttributes) == offset_of!(Wide, FileAttributes));
        }
        let (name_offset, length, id_offset, width) = if extended {
            (
                offset_of!(Wide, FileName),
                offset_of!(Wide, FileNameLength),
                offset_of!(Wide, FileId),
                16,
            )
        } else {
            (
                offset_of!(Info, FileName),
                offset_of!(Info, FileNameLength),
                offset_of!(Info, FileId),
                8,
            )
        };
        loop {
            let next = u32::from_le_bytes(data.get(..4)?.try_into().ok()?) as usize;
            let bytes = u32::from_le_bytes(data.get(length..length + 4)?.try_into().ok()?) as usize;
            let end = name_offset.checked_add(bytes)?;
            if bytes == 0
                || !bytes.is_multiple_of(2)
                || (next != 0 && (next < end || !next.is_multiple_of(8)))
            {
                return None;
            }
            let mut raw = [0; 16];
            raw[..width].copy_from_slice(data.get(id_offset..id_offset + width)?);
            name_buf.clear();
            let chunks = data.get(name_offset..end)?.as_chunks::<2>().0;
            name_buf.reserve(chunks.len());
            for s in chunks {
                let unit = u16::from_le_bytes([s[0], s[1]]);
                if matches!(unit, 0 | 47 | 92) {
                    return None;
                }
                name_buf.push(unit);
            }
            let name = OsString::from_wide(name_buf);
            let id = windows_print(raw);

            let attrs = offset_of!(Info, FileAttributes);
            let attrs = u32::from_le_bytes(data.get(attrs..attrs + 4)?.try_into().ok()?);
            // Reparse points need the existing link-aware metadata checks.
            // On shares only use IDs as hints, as before.
            self.plain &= attrs != 0 && attrs & FILE_ATTRIBUTE_REPARSE_POINT == 0;
            let size = offset_of!(Info, EndOfFile);
            let size = i64::from_le_bytes(data.get(size..size + 8)?.try_into().ok()?);
            let time = offset_of!(Info, LastWriteTime);
            let time = i64::from_le_bytes(data.get(time..time + 8)?.try_into().ok()?);
            let item = DirectoryEntry {
                id,
                dir: attrs & FILE_ATTRIBUTE_DIRECTORY != 0,
                size: size.try_into().ok()?,
                modified: timestamp::from_windows_ticks(time.try_into().ok()?)?,
            };
            // Reject duplicates, including a stalled SMB server repeating a page.
            if self.entries.insert(name, item).is_some() {
                return None;
            }
            if next == 0 {
                return Some(());
            }
            data = data.get(next..)?;
        }
    }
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
    let ids = directory(root.path(), &Progress::default(), true).unwrap();
    assert!(ids.plain);
    let id = at(&file).unwrap();
    assert_eq!(ids.entries[file.file_name().unwrap()].id, Some(id));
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

#[cfg(windows)]
#[test]
fn batch_matches_read_dir_across_pages_and_file_types() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let progress = Progress::default();
    assert!(!directory(root, &progress, true).is_some_and(|d| d.plain));
    fs::create_dir(root.join("target")).unwrap();
    let original = root.join("原文件.dat");
    fs::write(&original, b"contents").unwrap();
    fs::hard_link(&original, root.join("also.dat")).unwrap();
    for i in 0..1100 {
        let file = root.join(format!("编译缓存-{i:04}-🦀.rs"));
        fs::write(&file, i.to_string()).unwrap();
        if i == 0 {
            File::options()
                .write(true)
                .open(&file)
                .unwrap()
                .set_modified(SystemTime::UNIX_EPOCH + Duration::new(1_700_000_000, 123_456_700))
                .unwrap();
        }
    }
    let reference: HashMap<_, _> = fs::read_dir(root)
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            let mut stamp = Stamp::read(&entry.metadata().unwrap()).unwrap();
            if stamp.dir {
                stamp = stamp.with_preview_id(dir_at(&entry.path()));
            } else {
                stamp.file_id = exact_at(&entry.path());
            }
            (entry.file_name(), stamp)
        })
        .collect();
    assert_eq!(reference.len(), 1103);
    let mut checked = 0;
    for extended in [true, false] {
        // Some drivers support only one of the two information classes.
        let Some(batch) = enumerate(root, &progress, extended, true) else {
            continue;
        };
        assert!(batch.plain);
        assert_eq!(batch.entries.len(), reference.len());
        for (name, entry) in batch.entries {
            assert_eq!(entry.stamp(root, &name), reference[&name], "{name:?}");
        }
        checked += 1;
    }
    assert!(checked > 0);
    let shared = directory(root, &progress, false).unwrap();
    assert!(!shared.plain);
    assert_eq!(shared.entries.len(), reference.len());
    progress.cancel.store(true, Relaxed);
    assert!(directory(root, &progress, true).is_none());
}

#[cfg(windows)]
#[test]
fn batch_rejects_malformed_pages_and_falls_back_for_links() {
    use std::mem::offset_of;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_ID_EXTD_DIR_INFO as Info,
    };
    let mut record = [0u8; offset_of!(Info, FileName) + 2];
    record[offset_of!(Info, FileNameLength)] = 2;
    record[offset_of!(Info, FileName)] = b'x';
    record[offset_of!(Info, FileId)] = 1;
    record[offset_of!(Info, FileAttributes)] = 0x20;
    let fresh = || Directory {
        entries: HashMap::new(),
        plain: true,
    };
    let mut name = Vec::new();
    let mut batch = fresh();
    batch.add_page(&record, &mut name, true).unwrap();
    assert!(batch.plain);
    assert!(batch.add_page(&record, &mut name, true).is_none());
    for (offset, byte) in [
        (0, 8),
        (0, 248),
        (offset_of!(Info, FileNameLength), 1),
        (offset_of!(Info, FileNameLength), 4),
        (offset_of!(Info, FileName), 0),
        (offset_of!(Info, FileName), b'\\'),
        (offset_of!(Info, FileName), b'/'),
    ] {
        let mut bad = record;
        bad[offset] = byte;
        assert!(fresh().add_page(&bad, &mut name, true).is_none());
    }
    let mut links = fresh();
    let attr = offset_of!(Info, FileAttributes);
    record[attr..attr + 4].copy_from_slice(&FILE_ATTRIBUTE_REPARSE_POINT.to_le_bytes());
    links.add_page(&record, &mut name, true).unwrap();
    assert!(!links.plain);
    assert!(!local_drive(Path::new(r"\\?\UNC\server\share\docs")));
    assert!(!local_drive(Path::new(r"\\server\share")));
}
