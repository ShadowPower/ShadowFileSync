use super::*;
use std::{
    mem::offset_of,
    mem::size_of,
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    ptr,
};
use windows_sys::Win32::{
    Foundation::INVALID_HANDLE_VALUE,
    Storage::FileSystem::*,
    System::{IO::DeviceIoControl, Ioctl::*},
};

#[allow(clippy::large_enum_variant)]
enum WideBuf {
    Stack([u16; 260]),
    Heap(Vec<u16>),
}
impl WideBuf {
    fn as_ptr(&self) -> *const u16 {
        match self {
            Self::Stack(buf) => buf.as_ptr(),
            Self::Heap(buf) => buf.as_ptr(),
        }
    }
    fn as_slice(&self) -> &[u16] {
        match self {
            Self::Stack(buf) => buf,
            Self::Heap(buf) => buf,
        }
    }
}

fn encode_wide_nul(path: &Path) -> WideBuf {
    let mut stack = [0u16; 260];
    let mut i = 0;
    let mut iter = path.as_os_str().encode_wide();
    while let Some(u) = iter.next() {
        if i + 1 < stack.len() {
            stack[i] = u;
            i += 1;
        } else {
            let mut heap = Vec::with_capacity(stack.len() * 2);
            heap.extend_from_slice(&stack[..i]);
            heap.push(u);
            heap.extend(iter);
            heap.push(0);
            return WideBuf::Heap(heap);
        }
    }
    stack[i] = 0;
    WideBuf::Stack(stack)
}

fn volume_path_name(path: &WideBuf) -> Option<WideBuf> {
    let mut stack = [0u16; 260];
    // SAFETY: input is NUL terminated and stack is a writable wide buffer.
    if unsafe { GetVolumePathNameW(path.as_ptr(), stack.as_mut_ptr(), stack.len() as u32) } != 0 {
        return Some(WideBuf::Stack(stack));
    }
    let mut heap = vec![0u16; 32768];
    // SAFETY: input is NUL terminated and heap is a writable wide buffer.
    if unsafe { GetVolumePathNameW(path.as_ptr(), heap.as_mut_ptr(), heap.len() as u32) } != 0 {
        return Some(WideBuf::Heap(heap));
    }
    None
}

#[allow(clippy::large_enum_variant)]
enum IoBuf {
    Stack([u8; 1024], usize),
    Heap(Vec<u8>),
}
impl std::ops::Deref for IoBuf {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        match self {
            Self::Stack(buf, len) => &buf[..*len],
            Self::Heap(buf) => buf,
        }
    }
}

fn query(handle: &OwnedHandle, property: Option<STORAGE_PROPERTY_ID>) -> Option<IoBuf> {
    let q = STORAGE_PROPERTY_QUERY {
        PropertyId: property.unwrap_or_default(),
        QueryType: PropertyStandardQuery,
        ..Default::default()
    };
    let (code, input, sz) = if property.is_some() {
        (
            IOCTL_STORAGE_QUERY_PROPERTY,
            ptr::from_ref(&q).cast(),
            size_of::<STORAGE_PROPERTY_QUERY>() as u32,
        )
    } else {
        (IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS, ptr::null(), 0)
    };
    let mut stack = [0u8; 1024];
    let mut read = 0;
    // SAFETY: Both buffers remain live for this synchronous call. Output is
    // parsed as bytes so malformed or truncated descriptors are rejected.
    let ok = unsafe {
        DeviceIoControl(
            handle.as_raw_handle(),
            code,
            input,
            sz,
            stack.as_mut_ptr().cast(),
            stack.len() as u32,
            &mut read,
            ptr::null_mut(),
        )
    };
    if ok != 0 {
        return Some(IoBuf::Stack(stack, (read as usize).min(stack.len())));
    }
    let mut bytes = vec![0u8; 8192];
    read = 0;
    // SAFETY: Both buffers remain live for this synchronous call. Output is
    // parsed as bytes so malformed or truncated descriptors are rejected.
    let ok = unsafe {
        DeviceIoControl(
            handle.as_raw_handle(),
            code,
            input,
            sz,
            bytes.as_mut_ptr().cast(),
            bytes.len() as u32,
            &mut read,
            ptr::null_mut(),
        )
    };
    if ok == 0 {
        return None;
    }
    bytes.truncate(read as usize);
    Some(IoBuf::Heap(bytes))
}
fn number(data: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        data.get(offset..offset + 4)?.try_into().ok()?,
    ))
}

#[allow(clippy::large_enum_variant)]
enum ResolvedVolume {
    Network(Option<String>),
    Local { name: String, guid_nul: [u16; 128] },
}

fn resolve_volume(root: &Path) -> Option<ResolvedVolume> {
    // UNC shares do not need to support volume-management APIs.
    if let Some(volume) = share::unc_key(root) {
        return Some(ResolvedVolume::Network(Some(volume)));
    }
    let path = encode_wide_nul(root);
    let mount = volume_path_name(&path)?;
    // SAFETY: GetVolumePathNameW succeeded and NUL-terminated the output.
    if unsafe { GetDriveTypeW(mount.as_ptr()) } == 4 {
        let slice = mount.as_slice();
        let volume = share::mapped_key(root).or_else(|| {
            Some(String::from_utf16_lossy(
                &slice[..slice.iter().position(|&x| x == 0)?],
            ))
        });
        return Some(ResolvedVolume::Network(volume));
    }
    let mut volume = [0u16; 128];
    // SAFETY: mount is NUL terminated and volume has the advertised capacity.
    if unsafe {
        GetVolumeNameForVolumeMountPointW(mount.as_ptr(), volume.as_mut_ptr(), volume.len() as u32)
    } == 0
    {
        return None;
    }
    let end = volume.iter().position(|&v| v == 0)?.checked_sub(1)?;
    volume[end] = 0;
    Some(ResolvedVolume::Local {
        name: String::from_utf16_lossy(&volume[..end]),
        guid_nul: volume,
    })
}

pub(super) fn volume_identity(root: &Path) -> Option<(Option<String>, bool)> {
    match resolve_volume(root)? {
        ResolvedVolume::Network(volume) => Some((volume, true)),
        ResolvedVolume::Local { name, .. } => Some((Some(name), false)),
    }
}

pub(super) fn probe(root: &Path) -> Option<Device> {
    let (name, volume) = match resolve_volume(root)? {
        ResolvedVolume::Network(volume) => {
            return Some(Device {
                kind: Medium::Network,
                volume,
                ..Default::default()
            });
        }
        ResolvedVolume::Local { name, guid_nul } => (name, guid_nul),
    };
    let mut device = Device {
        volume: Some(name),
        ..Default::default()
    };
    // SAFETY: Open the volume GUID for metadata only, without its trailing slash.
    let raw = unsafe {
        CreateFileW(
            volume.as_ptr(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            ptr::null(),
            OPEN_EXISTING,
            0,
            ptr::null_mut(),
        )
    };
    if raw == INVALID_HANDLE_VALUE {
        return Some(device);
    }
    // SAFETY: The new non-invalid handle is owned here and closed once.
    let handle = unsafe { OwnedHandle::from_raw_handle(raw) };
    if let Some(data) = query(&handle, None) {
        let count = number(&data, 0).unwrap_or_default() as usize;
        for i in 0..count {
            let offset = offset_of!(VOLUME_DISK_EXTENTS, Extents) + i * size_of::<DISK_EXTENT>();
            let Some(n) = number(&data, offset) else {
                break;
            };
            device.disks.push(n.to_string());
        }
    }
    let bus = query(&handle, Some(StorageDeviceProperty))
        .and_then(|v| number(&v, offset_of!(STORAGE_DEVICE_DESCRIPTOR, BusType)));
    let penalty = query(&handle, Some(StorageDeviceSeekPenaltyProperty)).and_then(|v| {
        v.get(offset_of!(
            DEVICE_SEEK_PENALTY_DESCRIPTOR,
            IncursSeekPenalty
        ))
        .copied()
    });
    device.kind = if bus == Some(BusTypeNvme as u32) {
        Medium::Nvme
    } else {
        match penalty {
            Some(1) => Medium::Hdd,
            Some(0) => Medium::Ssd,
            _ => Medium::Auto,
        }
    };
    Some(device)
}

pub(super) fn mounts(label: &str) -> Vec<std::path::PathBuf> {
    // SAFETY: GetLogicalDrives has no arguments or preconditions.
    let drives = unsafe { GetLogicalDrives() };
    let target = label.to_lowercase();
    let mut matched = Vec::new();
    for i in 0..26 {
        if drives & (1 << i) == 0 {
            continue;
        }
        let letter = b'A' + i;
        let wide = [letter as u16, b':' as u16, b'\\' as u16, 0];
        let mut name = [0u16; 261];
        // SAFETY: The drive root is NUL-terminated, name has the indicated
        // capacity, and all unused optional output pointers are null.
        let success = unsafe {
            GetVolumeInformationW(
                wide.as_ptr(),
                name.as_mut_ptr(),
                name.len() as u32,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                0,
            )
        };
        if success != 0
            && let Some(end) = name.iter().position(|c| *c == 0)
            && String::from_utf16_lossy(&name[..end]).to_lowercase() == target
        {
            matched.push(format!("{}:\\", char::from(letter)).into());
        }
    }
    matched
}
