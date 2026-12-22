//! Darwin getattrlistbulk returns packed records, with fields omitted when
//! unsupported. Only publish a complete local APFS listing. On any doubt,
//! reopen with read_dir so the normal per-item and retry logic still applies.
use super::*;
use std::{ffi::OsString, num::NonZeroU64, os::unix::ffi::OsStrExt};

// Darwin sys/attr.h. Keep the decoder testable without the Darwin SDK.
const COMMON: u32 = 0x8000_0000 | 1 | 8 | 0x400 | 0x40000 | 0x0200_0000;
const ERROR: u32 = 0x2000_0000;
const DIRECTORY: u32 = 4;
const FILE: u32 = 1 | 0x200;
const SF_FIRMLINK: u32 = 0x0080_0000;
const SF_DATALESS: u32 = 0x4000_0000;
const UF_COMPRESSED: u32 = 0x20;

// Keep the pre-EOF buffer compact even when a directory has millions of names.
#[derive(Clone, Copy)]
struct Item {
    dir: bool,
    size: u64,
    modified: SystemTime,
    inode: NonZeroU64,
    single_file: bool,
}

impl Item {
    fn stamp(self) -> Stamp {
        if self.single_file {
            Stamp::local(false, self.size, self.modified, Some(self.inode))
        } else {
            Stamp::local(self.dir, self.size, self.modified, None).with_preview_id(Some(self.inode))
        }
    }
}

#[cfg(target_os = "macos")]
pub(super) fn directory(
    path: &Path,
    p: &Progress,
) -> Option<impl Iterator<Item = (OsString, Stamp)>> {
    use std::os::unix::{fs::OpenOptionsExt, io::AsRawFd};
    const {
        assert!(
            COMMON
                == libc::ATTR_CMN_RETURNED_ATTRS
                    | libc::ATTR_CMN_NAME
                    | libc::ATTR_CMN_OBJTYPE
                    | libc::ATTR_CMN_MODTIME
                    | libc::ATTR_CMN_FLAGS
                    | libc::ATTR_CMN_FILEID
        );
        assert!(DIRECTORY == libc::ATTR_DIR_MOUNTSTATUS);
        assert!(UF_COMPRESSED == libc::UF_COMPRESSED);
        assert!(FILE == libc::ATTR_FILE_LINKCOUNT | libc::ATTR_FILE_DATALENGTH);
    }
    let dir = File::options()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
        .ok()?;
    if !crate::storage::local_apfs(&dir) {
        return None;
    }
    let mut attrs = libc::attrlist {
        bitmapcount: libc::ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: COMMON | ERROR,
        volattr: 0,
        dirattr: DIRECTORY,
        fileattr: FILE,
        forkattr: 0,
    };
    thread_local! {
        static BUFFER: std::cell::RefCell<Vec<u32>> = std::cell::RefCell::new(vec![0; 16 * 1024]);
    }
    BUFFER.with_borrow_mut(|words| {
        // SAFETY: `words` is a live Vec<u32> (4-byte aligned as required by
        // getattrlistbulk), reinterpreted as a 64 KiB byte buffer.
        let buffer: &mut [u8] = unsafe {
            std::slice::from_raw_parts_mut(words.as_mut_ptr().cast::<u8>(), words.len() * 4)
        };
        let mut entries = HashMap::<OsString, Item>::new();
        loop {
            p.check().ok()?;
            // SAFETY: the directory handle, attribute request and full writable
            // buffer remain live for this synchronous call.
            let count = unsafe {
                libc::getattrlistbulk(
                    dir.as_raw_fd(),
                    std::ptr::from_mut(&mut attrs).cast(),
                    buffer.as_mut_ptr().cast(),
                    buffer.len(),
                    0,
                )
            };
            if count == 0 {
                // Confirm an empty directory before planning mirror deletions.
                return (!entries.is_empty())
                    .then_some(entries.into_iter().map(|(name, item)| (name, item.stamp())));
            }
            add_page(&mut entries, buffer, count.try_into().ok()?)?;
        }
    })
}

fn word(data: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_ne_bytes(
        data.get(offset..offset + 4)?.try_into().ok()?,
    ))
}
fn wide(data: &[u8], offset: usize) -> Option<u64> {
    Some(u64::from_ne_bytes(
        data.get(offset..offset + 8)?.try_into().ok()?,
    ))
}

fn add_page(entries: &mut HashMap<OsString, Item>, mut page: &[u8], count: usize) -> Option<()> {
    for _ in 0..count {
        let len = word(page, 0)? as usize;
        let record = page.get(..len)?;
        page = &page[len..];
        // length, then attribute_set_t (common, volume, directory, file, fork).
        let common = word(record, 4)?;
        if common & !ERROR != COMMON || word(record, 8)? != 0 || word(record, 20)? != 0 {
            return None;
        }
        let start = if common & ERROR != 0 {
            if word(record, 24)? != 0 {
                return None;
            }
            28
        } else {
            24
        };
        // Offsets are relative to attrreference_t, not to the record start.
        // Fields are packed on four-byte boundaries, even for 64-bit values.
        let fields = record.get(start..)?;
        let offset = word(fields, 0)? as usize;
        let length = word(fields, 4)? as usize;
        let kind = word(fields, 8)?;
        let secs = wide(fields, 12)? as i64;
        let nanos = u32::try_from(wide(fields, 20)?).ok()?;
        // Use ordinary metadata for firmlinks, cloud placeholders and
        // transparent compression, where stored and logical sizes may differ.
        if nanos >= 1_000_000_000
            || word(fields, 28)? & (SF_FIRMLINK | SF_DATALESS | UF_COMPRESSED) != 0
        {
            return None;
        }
        let modified = if secs < 0 {
            SystemTime::UNIX_EPOCH.checked_sub(Duration::from_secs(secs.unsigned_abs()))?
        } else {
            SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(secs as u64))?
        }
        .checked_add(Duration::from_nanos(nanos.into()))?;
        let inode = NonZeroU64::new(wide(fields, 32)?)?;
        let item = match (kind, word(record, 12)?, word(record, 16)?) {
            // VREG: st_size is the data fork, not the sum of all forks.
            (1, 0, FILE) if offset >= 52 => {
                let links = word(fields, 40)?;
                let size = wide(fields, 44)?;
                if links == 0 || size > i64::MAX as u64 {
                    return None;
                }
                Item {
                    dir: false,
                    size,
                    modified,
                    inode,
                    single_file: links == 1,
                }
            }
            // VDIR: mounted roots and automount triggers need a fresh lookup.
            (2, DIRECTORY, 0) if offset >= 44 && word(fields, 40)? == 0 => Item {
                dir: true,
                size: 0,
                modified,
                inode,
                single_file: false,
            },
            _ => return None,
        };
        let name = fields
            .get(offset..offset.checked_add(length)?)?
            .strip_suffix(&[0])?;
        if matches!(name, b"" | b"." | b"..") || name.contains(&0) || name.contains(&b'/') {
            return None;
        }
        let name = std::ffi::OsStr::from_bytes(name).to_owned();
        if entries.insert(name, item).is_some() {
            return None;
        }
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    fn put(data: &mut [u8], at: usize, value: u32) {
        data[at..at + 4].copy_from_slice(&value.to_ne_bytes());
    }

    // Two Darwin records, with and without the optional error field.
    fn record(dir: bool) -> Vec<u8> {
        let mut data = vec![0; 88];
        put(&mut data, 0, 88);
        put(&mut data, 4, if dir { COMMON | ERROR } else { COMMON });
        if dir {
            put(&mut data, 12, DIRECTORY);
        } else {
            put(&mut data, 16, FILE);
        }
        let start = if dir { 28 } else { 24 };
        let fields = &mut data[start..];
        let offset = if dir { 44 } else { 52 };
        let name = if dir { "目录" } else { "file" };
        put(fields, 0, offset as u32);
        put(fields, 4, (name.len() + 1) as u32);
        put(fields, 8, if dir { 2 } else { 1 });
        fields[12..20].copy_from_slice(&(-1_i64).to_ne_bytes());
        fields[20..28].copy_from_slice(&123_456_789_u64.to_ne_bytes());
        fields[32..40].copy_from_slice(&123_u64.to_ne_bytes());
        if !dir {
            put(fields, 40, 1);
            fields[44..52].copy_from_slice(&5_000_000_000_u64.to_ne_bytes());
        }
        fields[offset..offset + name.len()].copy_from_slice(name.as_bytes());
        data
    }

    #[test]
    fn packed_times_sizes_and_hard_links_match_local_stamps() {
        let mut entries = HashMap::new();
        add_page(&mut entries, &[record(false), record(true)].concat(), 2).unwrap();
        let modified = SystemTime::UNIX_EPOCH - Duration::from_nanos(876_543_211);
        assert_eq!(
            entries[OsStr::new("file")].stamp(),
            Stamp::local(false, 5_000_000_000, modified, NonZeroU64::new(123))
        );
        assert_eq!(
            entries[OsStr::new("目录")].stamp(),
            Stamp::local(true, 0, modified, None).with_preview_id(NonZeroU64::new(123))
        );
        let mut linked = record(false);
        put(&mut linked, 64, 2);
        entries.clear();
        add_page(&mut entries, &linked, 1).unwrap();
        assert!(entries[OsStr::new("file")].stamp().file_id.is_none());
        assert!(add_page(&mut entries, &linked, 1).is_none());
    }

    #[test]
    fn malformed_or_special_records_force_a_fresh_walk() {
        for (dir, offset, value) in [
            (false, 0, 12),
            (false, 0, u32::MAX),
            (false, 4, COMMON ^ 8),
            (false, 16, 1),
            (false, 24, 0),
            (false, 28, u32::MAX),
            (false, 32, 5),
            (false, 44, 1_000_000_000),
            (false, 52, SF_FIRMLINK),
            (false, 52, SF_DATALESS),
            (false, 52, UF_COMPRESSED),
            (false, 64, 0),
            (false, 76, 0),
            (false, 76, u32::from_ne_bytes(*b"../a")),
            (true, 24, 13),
            (true, 68, 1),
        ] {
            let mut bad = record(dir);
            put(&mut bad, offset, value);
            assert!(
                add_page(&mut HashMap::new(), &bad, 1).is_none(),
                "{dir} {offset}"
            );
        }
        let file = record(false);
        for end in 0..file.len() {
            assert!(add_page(&mut HashMap::new(), &file[..end], 1).is_none());
        }
        assert!(add_page(&mut HashMap::new(), &file, 2).is_none());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn apfs_matches_read_dir_over_multiple_pages() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path();
        if !crate::storage::local_apfs(&File::open(path).unwrap()) {
            return;
        }
        let progress = Progress::default();
        assert!(directory(path, &progress).is_none());
        fs::create_dir(path.join("target")).unwrap();
        for i in 0..1000 {
            fs::write(path.join(format!("编译-{i:04}.rs")), i.to_string()).unwrap();
        }
        fs::hard_link(path.join("编译-0000.rs"), path.join("alias")).unwrap();
        let batch: HashMap<_, _> = directory(path, &progress).expect("APFS metadata").collect();
        let reference: HashMap<_, _> = fs::read_dir(path)
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                (
                    entry.file_name(),
                    Stamp::read(&entry.metadata().unwrap()).unwrap(),
                )
            })
            .collect();
        assert_eq!(batch, reference);
        std::os::unix::fs::symlink("missing", path.join("link")).unwrap();
        assert!(directory(path, &progress).is_none());
    }
}
