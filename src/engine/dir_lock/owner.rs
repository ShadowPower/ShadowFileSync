//! Local fast path corresponding to getProcessStatus in base/dir_lock.cpp.
//! The v3 session field was zero in older ShadowFileSync markers. Salt the
//! local scope with the random lock ID so no stable account tag is published.
use sha2::{Digest, Sha256};

pub(super) fn session(id: &[u8; 16]) -> Option<u64> {
    let mut hash = Sha256::new();
    hash.update(b"ShadowFileSync/owner/v1");
    hash.update(id);
    hash.update(std::env::consts::OS);
    scope(&mut hash)?;
    Some(u64::from_le_bytes(hash.finalize()[..8].try_into().ok()?))
}

pub(super) fn exited(id: &[u8; 16], tag: u64, pid: u64) -> bool {
    tag != 0 && pid != 0 && session(id) == Some(tag) && gone(pid)
}

#[cfg(target_os = "linux")]
fn scope(hash: &mut Sha256) -> Option<()> {
    use std::os::unix::fs::MetadataExt;
    // A process outside the current PID namespace may appear to be missing.
    let boot = std::fs::read("/proc/sys/kernel/random/boot_id").ok()?;
    if boot.len() < 36 {
        return None;
    }
    hash.update(boot);
    hash.update(
        std::fs::metadata("/proc/self/ns/pid")
            .ok()?
            .ino()
            .to_le_bytes(),
    );
    // SAFETY: geteuid has no arguments or failure cases.
    hash.update(unsafe { libc::geteuid() }.to_le_bytes());
    Some(())
}

#[cfg(target_os = "macos")]
fn scope(hash: &mut Sha256) -> Option<()> {
    let mut boot = [0u8; 64];
    let mut len = boot.len();
    // SAFETY: the output buffer has len bytes. No new value is supplied.
    let rc = unsafe {
        libc::sysctlbyname(
            c"kern.bootsessionuuid".as_ptr(),
            boot.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || len < 36 {
        return None;
    }
    hash.update(boot.get(..len)?);
    // SAFETY: geteuid has no arguments or failure cases.
    hash.update(unsafe { libc::geteuid() }.to_le_bytes());
    Some(())
}

#[cfg(unix)]
fn gone(pid: u64) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // SAFETY: positive PID, signal zero only tests existence. In particular
    // EPERM does not establish that the process exited.
    unsafe {
        libc::kill(pid, 0) != 0
            && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
    }
}

#[cfg(windows)]
fn scope(hash: &mut Sha256) -> Option<()> {
    use windows_sys::Win32::System::WindowsProgramming::{GetComputerNameW, GetUserNameW};
    for get in [GetComputerNameW, GetUserNameW] {
        let mut name = [0u16; 257];
        let mut len = name.len() as u32;
        // SAFETY: len is the writable buffer size in UTF-16 code units.
        if unsafe { get(name.as_mut_ptr(), &mut len) } == 0 || len == 0 {
            return None;
        }
        hash.update(len.to_le_bytes());
        for unit in name.get(..len as usize)? {
            hash.update(unit.to_le_bytes());
        }
    }
    Some(())
}

#[cfg(windows)]
fn gone(pid: u64) -> bool {
    use windows_sys::Win32::{
        Foundation::{CloseHandle, ERROR_INVALID_PARAMETER, GetLastError, WAIT_OBJECT_0},
        System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject},
    };
    let Ok(pid) = u32::try_from(pid) else {
        return false;
    };
    // SAFETY: request only wait access and close the handle on every
    // successful open. Access denied and wait failures are inconclusive.
    unsafe {
        let handle = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
        if handle.is_null() {
            return GetLastError() == ERROR_INVALID_PARAMETER;
        }
        let result = WaitForSingleObject(handle, 0);
        CloseHandle(handle);
        result == WAIT_OBJECT_0
    }
}
