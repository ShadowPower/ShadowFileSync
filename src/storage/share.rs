//! Resolve UNC volume and path aliases without changing user-facing names.
use std::path::{Component, Path, PathBuf, Prefix};

pub(crate) fn connection(letter: u8) -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::NetworkManagement::WNet::WNetGetConnectionW;
    let drive = [letter as u16, b':' as u16, 0];
    let mut buf = vec![0u16; 512];
    loop {
        let mut size = buf.len() as u32;
        // SAFETY: drive is NUL terminated and size is in UTF-16 code units.
        match unsafe { WNetGetConnectionW(drive.as_ptr(), buf.as_mut_ptr(), &mut size) } {
            0 => {
                let end = buf.iter().position(|v| *v == 0)?;
                return Some(std::ffi::OsString::from_wide(&buf[..end]).into());
            }
            windows_sys::Win32::Foundation::ERROR_MORE_DATA
                if size as usize > buf.len() && size <= 32768 =>
            {
                buf.resize(size as usize, 0)
            }
            _ => return None,
        }
    }
}

pub(crate) fn prefix(path: &Path) -> Option<Prefix<'_>> {
    match path.components().next()? {
        Component::Prefix(p) if path.is_absolute() => Some(p.kind()),
        _ => None,
    }
}

pub(crate) fn expanded(path: &Path, lookup: fn(u8) -> Option<PathBuf>) -> Option<PathBuf> {
    let mut root = match prefix(path)? {
        Prefix::Disk(d) | Prefix::VerbatimDisk(d) => {
            let mapped = lookup(d)?;
            if !matches!(prefix(&mapped)?, Prefix::UNC(..) | Prefix::VerbatimUNC(..)) {
                return None;
            }
            expanded(&mapped, |_| None)?
        }
        Prefix::UNC(host, share) | Prefix::VerbatimUNC(host, share) => {
            let mut name = std::ffi::OsString::from(r"\\");
            name.push(host);
            name.push(r"\");
            name.push(share);
            PathBuf::from(name)
        }
        _ => return None,
    };
    root.extend(path.components().skip(2));
    Some(root)
}

pub(super) fn unc_key(path: &Path) -> Option<String> {
    match prefix(path)? {
        Prefix::UNC(host, share) | Prefix::VerbatimUNC(host, share) => {
            Some(super::share_key(host.to_str()?, share.to_str()?))
        }
        _ => None,
    }
}

pub(super) fn mapped_key(path: &Path) -> Option<String> {
    unc_key(&expanded(path, connection)?)
}

#[test]
fn mapped_drive_and_unc_use_one_volume_even_for_nested_mappings() {
    let mapped = expanded(Path::new(r"Z:\Album"), |_| {
        Some(PathBuf::from(r"\\nas\Team Share\Docs"))
    })
    .unwrap();
    let expected = unc_key(&mapped).unwrap();
    for name in [r"\\NAS\team share\", r"\\?\UNC\Nas\TEAM SHARE\Other"] {
        let path = Path::new(name);
        assert_eq!(unc_key(path).as_deref(), Some(expected.as_str()));
        let device = super::windows::probe(path).unwrap();
        assert_eq!(device.kind, super::Medium::Network);
        assert_eq!(device.volume.as_deref(), Some(expected.as_str()));
    }
    assert_ne!(unc_key(Path::new(r"\\nas\other")), Some(expected));
    assert!(unc_key(Path::new(r"C:\work")).is_none());
}
