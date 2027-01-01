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
    let mut copied = 0;
    while copied < size {
        p.check()?;
        let len = (size - copied).min(policy.buffer.max(1024 * 1024) as u64);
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
    if policy.relation != crate::storage::Relation::Shared || size < 1024 * 1024 {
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
