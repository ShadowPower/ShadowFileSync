//! Copy into an already opened, private staging file. Return the amount
//! copied with both cursors positioned for a buffered tail if needed.
use super::*;

#[cfg(target_os = "linux")]
pub(super) fn try_reflink(
    input: &File,
    output: &mut File,
    size: u64,
    policy: Policy,
    p: &Progress,
) -> Result<u64> {
    // Reflink only into empty private files. A full clone has no buffered
    // tail. Keep larger transfers chunked so they can be cancelled.
    if !policy.reflink || size > 256 * 1024 * 1024 {
        return Ok(0);
    }
    p.check()?;
    match rustix::fs::ioctl_ficlone(&*output, input) {
        Ok(()) => {
            p.bytes.fetch_add(size, Relaxed);
            p.native_bytes.fetch_add(size, Relaxed);
            Ok(size)
        }
        Err(rustix::io::Errno::NOTSUP | rustix::io::Errno::XDEV | rustix::io::Errno::INVAL) => {
            Ok(0)
        }
        Err(_) => {
            if output.metadata()?.len() != 0 {
                output.set_len(0)?;
            }
            Ok(0)
        }
    }
}

#[cfg(target_os = "linux")]
fn copy_file_range_chunk(policy: Policy) -> u64 {
    use crate::storage::Medium;
    let fast_local = matches!(policy.left, Medium::Nvme | Medium::Ssd | Medium::Ram)
        && matches!(policy.right, Medium::Nvme | Medium::Ssd | Medium::Ram)
        && !policy.network_volume.contains(&true)
        && !policy.manual;
    if fast_local {
        policy.buffer.max(8 * 1024 * 1024) as u64
    } else {
        policy.buffer as u64
    }
}

#[cfg(target_os = "linux")]
pub(super) fn copy(
    input: &mut File,
    output: &mut File,
    size: u64,
    policy: Policy,
    p: &Progress,
) -> Result<u64> {
    let cloned = try_reflink(input, output, size, policy, p)?;
    if cloned != 0 {
        return Ok(cloned);
    }
    if size < 128 * 1024 {
        return Ok(0);
    }
    if size >= 8 * 1024 * 1024 {
        let _ = rustix::fs::fadvise(&*input, 0, None, rustix::fs::Advice::Sequential);
    }
    let mut copied = 0;
    let chunk = copy_file_range_chunk(policy);
    while copied < size {
        p.check()?;
        let len = (size - copied).min(chunk);
        match rustix::fs::copy_file_range(&*input, None, &*output, None, len as usize) {
            Ok(0) => break,
            Ok(n) => {
                copied += n as u64;
                p.bytes.fetch_add(n as u64, Relaxed);
                p.native_bytes.fetch_add(n as u64, Relaxed);
            }
            Err(rustix::io::Errno::INTR) => continue,
            Err(_) => break,
        }
    }
    Ok(copied)
}

#[cfg(target_os = "macos")]
pub(super) fn copy(
    input: &mut File,
    output: &mut File,
    size: u64,
    _policy: Policy,
    p: &Progress,
) -> Result<u64> {
    use std::{io::Seek, os::fd::AsRawFd};
    // Keep very large transfers interruptible using the chunked path.
    if size > 64 * 1024 * 1024 {
        return Ok(0);
    }
    p.check()?;
    // SAFETY: fcopyfile runs synchronously on our live, distinct descriptors.
    let result = unsafe {
        libc::fcopyfile(
            input.as_raw_fd(),
            output.as_raw_fd(),
            std::ptr::null_mut(),
            libc::COPYFILE_DATA,
        )
    };
    if result != 0 || output.metadata()?.len() != size {
        output.set_len(0)?;
        input.rewind()?;
        output.rewind()?;
        return Ok(0);
    }
    p.bytes.fetch_add(size, Relaxed);
    p.native_bytes.fetch_add(size, Relaxed);
    Ok(size)
}

#[cfg(windows)]
fn supports_block_refcounting(file: &File) -> bool {
    use std::{os::windows::io::AsRawHandle, ptr};
    use windows_sys::Win32::{
        Storage::FileSystem::GetVolumeInformationByHandleW,
        System::SystemServices::FILE_SUPPORTS_BLOCK_REFCOUNTING,
    };
    let mut flags = 0u32;
    // SAFETY: `file` stays open and `flags` is a valid writable `u32` for this synchronous call.
    let ok = unsafe {
        GetVolumeInformationByHandleW(
            file.as_raw_handle(),
            ptr::null_mut(),
            0,
            ptr::null_mut(),
            ptr::null_mut(),
            &mut flags,
            ptr::null_mut(),
            0,
        )
    };
    ok != 0 && (flags & FILE_SUPPORTS_BLOCK_REFCOUNTING) != 0
}

#[cfg(windows)]
pub(super) fn copy(
    input: &mut File,
    output: &mut File,
    size: u64,
    policy: Policy,
    p: &Progress,
) -> Result<u64> {
    use std::{
        io::{Seek, SeekFrom},
        mem::size_of,
        os::windows::io::AsRawHandle,
        ptr,
    };
    use windows_sys::Win32::System::{
        IO::DeviceIoControl,
        Ioctl::{DUPLICATE_EXTENTS_DATA, FSCTL_DUPLICATE_EXTENTS_TO_FILE},
    };
    if policy.relation != crate::storage::Relation::Shared
        || size < 1024 * 1024
        || !supports_block_refcounting(output)
    {
        return Ok(0);
    }
    // Extent cloning is supported by some Windows volumes, including ReFS.
    // The OS checks that both handles belong to the same compatible volume.
    let aligned = size / 65536 * 65536;
    if output.set_len(aligned).is_err() {
        return Ok(0);
    }
    let mut copied = 0;
    while copied < aligned {
        p.check()?;
        let block = (aligned - copied).min(256 * 1024 * 1024);
        let args = DUPLICATE_EXTENTS_DATA {
            FileHandle: input.as_raw_handle(),
            SourceFileOffset: copied as i64,
            TargetFileOffset: copied as i64,
            ByteCount: block as i64,
        };
        let mut returned = 0;
        // SAFETY: the handles and stack arguments stay valid for the synchronous call.
        let ok = unsafe {
            DeviceIoControl(
                output.as_raw_handle(),
                FSCTL_DUPLICATE_EXTENTS_TO_FILE,
                ptr::from_ref(&args).cast(),
                size_of::<DUPLICATE_EXTENTS_DATA>() as u32,
                ptr::null_mut(),
                0,
                &mut returned,
                ptr::null_mut(),
            )
        };
        if ok == 0 {
            break;
        }
        copied += block;
        p.bytes.fetch_add(block, Relaxed);
        p.native_bytes.fetch_add(block, Relaxed);
    }
    if copied < aligned {
        output.set_len(copied)?;
    }
    input.seek(SeekFrom::Start(copied))?;
    output.seek(SeekFrom::Start(copied))?;
    Ok(copied)
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub(super) fn copy(_: &mut File, _: &mut File, _: u64, _: Policy, _: &Progress) -> Result<u64> {
    Ok(0)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::storage::{Medium, Relation};

    fn policy(
        left: Medium,
        right: Medium,
        network_volume: [bool; 2],
        buffer: usize,
        manual: bool,
    ) -> Policy {
        Policy {
            reflink: false,
            network_volume,
            left,
            right,
            relation: Relation::Separate,
            workers: 4,
            buffer,
            native: true,
            manual,
        }
    }

    #[test]
    fn copy_file_range_chunk_applies_8mib_floor_only_for_auto_fast_local_media() {
        const MIB: usize = 1024 * 1024;
        // Fast local auto policies get the 8 MiB floor.
        for (l, r) in [
            (Medium::Nvme, Medium::Nvme),
            (Medium::Ssd, Medium::Nvme),
            (Medium::Ram, Medium::Ssd),
        ] {
            assert_eq!(
                copy_file_range_chunk(policy(l, r, [false, false], MIB, false)),
                (8 * MIB) as u64
            );
            // Larger buffer than 8 MiB is preserved.
            assert_eq!(
                copy_file_range_chunk(policy(l, r, [false, false], 16 * MIB, false)),
                (16 * MIB) as u64
            );
        }
        // Network, Auto, Hdd, network_volume=true, or manual tuning keep `policy.buffer`.
        for p in [
            policy(Medium::Network, Medium::Nvme, [false, false], MIB, false),
            policy(Medium::Nvme, Medium::Auto, [false, false], MIB, false),
            policy(Medium::Hdd, Medium::Ssd, [false, false], 2 * MIB, false),
            policy(Medium::Nvme, Medium::Nvme, [false, true], MIB, false),
            policy(Medium::Nvme, Medium::Nvme, [false, false], 256 * 1024, true),
        ] {
            assert_eq!(copy_file_range_chunk(p), p.buffer as u64);
        }
    }
}
