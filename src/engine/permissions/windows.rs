//! Apply owner, primary group and discretionary ACL to a staged object.
//! Reopen the same object for writes. Do not resolve a second path or follow
//! a symlink when the request concerns the link itself.
use super::*;
use std::{
    io::Error,
    os::windows::{
        fs::OpenOptionsExt,
        io::{AsRawHandle, FromRawHandle},
    },
    ptr::null_mut,
};
use windows_sys::Win32::{
    Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE, LUID, LocalFree},
    Security::{
        ACL, AdjustTokenPrivileges,
        Authorization::{GetSecurityInfo, SE_FILE_OBJECT, SetSecurityInfo},
        DACL_SECURITY_INFORMATION, EqualSid, GROUP_SECURITY_INFORMATION,
        GetSecurityDescriptorControl, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW,
        OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION,
        PROTECTED_SACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SACL_SECURITY_INFORMATION,
        SE_DACL_PROTECTED, SE_PRIVILEGE_ENABLED, SE_SACL_PROTECTED, TOKEN_ADJUST_PRIVILEGES,
        TOKEN_PRIVILEGES, TOKEN_QUERY, UNPROTECTED_DACL_SECURITY_INFORMATION,
        UNPROTECTED_SACL_SECURITY_INFORMATION,
    },
    Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, READ_CONTROL, ReOpenFile, WRITE_DAC,
        WRITE_OWNER,
    },
    System::{
        SystemServices::ACCESS_SYSTEM_SECURITY,
        Threading::{GetCurrentProcess, OpenProcessToken},
    },
};

fn try_enable_privilege(token: HANDLE, name: &str) {
    let wide: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
    let mut luid = LUID {
        LowPart: 0,
        HighPart: 0,
    };
    // SAFETY: `wide` is NUL-terminated UTF-16 and `luid` is a valid out-pointer.
    if unsafe { LookupPrivilegeValueW(std::ptr::null(), wide.as_ptr(), &mut luid) } == 0 {
        return;
    }
    let tp = TOKEN_PRIVILEGES {
        PrivilegeCount: 1,
        Privileges: [LUID_AND_ATTRIBUTES {
            Luid: luid,
            Attributes: SE_PRIVILEGE_ENABLED,
        }],
    };
    // SAFETY: `token` is a valid process token opened with TOKEN_ADJUST_PRIVILEGES
    // and `tp` is a properly initialized single-privilege TOKEN_PRIVILEGES struct.
    unsafe {
        let _ = AdjustTokenPrivileges(
            token,
            0,
            &tp,
            std::mem::size_of::<TOKEN_PRIVILEGES>() as u32,
            null_mut(),
            null_mut(),
        );
    }
}

fn enable_privileges(audit: bool) {
    static BASE: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    static AUDIT: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    let run = |names: &[&str]| {
        let mut token: HANDLE = null_mut();
        // SAFETY: `GetCurrentProcess` returns a pseudo-handle; `token` receives an owned handle.
        if unsafe {
            OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
                &mut token,
            )
        } != 0
        {
            for name in names {
                try_enable_privilege(token, name);
            }
            // SAFETY: `token` was successfully opened by `OpenProcessToken`.
            unsafe {
                let _ = CloseHandle(token);
            }
        }
    };
    BASE.get_or_init(|| {
        run(&[
            "SeBackupPrivilege",
            "SeRestorePrivilege",
            "SeTakeOwnershipPrivilege",
        ]);
    });
    if audit {
        AUDIT.get_or_init(|| run(&["SeSecurityPrivilege"]));
    }
}

const FLAGS: u32 = FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT;

pub(super) fn open(path: &Path, link: bool) -> Result<File> {
    enable_privileges(false);
    let file = File::options()
        .access_mode(READ_CONTROL | FILE_READ_ATTRIBUTES)
        .custom_flags(FLAGS)
        .open(path)?;
    let meta = file.metadata()?;
    ensure!(
        if link {
            meta.is_symlink()
        } else {
            meta.is_dir() && !special(&meta)
        },
        "复制访问权限时对象已改变：{}",
        path.display()
    );
    Ok(file)
}

pub(super) fn open_writable_directory(path: &Path) -> Result<File> {
    enable_privileges(false);
    let file = File::options()
        .read(true)
        .write(true)
        .custom_flags(FLAGS)
        .open(path)?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_dir() && !special(&meta),
        "复制访问权限时对象已改变：{}",
        path.display()
    );
    Ok(file)
}

struct Security {
    descriptor: PSECURITY_DESCRIPTOR,
    owner: PSID,
    group: PSID,
    acl: *mut ACL,
    audit: *mut ACL,
}

impl Drop for Security {
    fn drop(&mut self) {
        // SAFETY: GetSecurityInfo allocates one descriptor. The other
        // pointers borrow that allocation and are never freed separately.
        unsafe {
            LocalFree(self.descriptor);
        }
    }
}

impl Security {
    fn read(file: &File, audit: bool) -> Result<Self> {
        let mut data = Self {
            descriptor: null_mut(),
            owner: null_mut(),
            group: null_mut(),
            acl: null_mut(),
            audit: null_mut(),
        };
        let mut flags =
            OWNER_SECURITY_INFORMATION | GROUP_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION;
        let handle;
        let file = if audit {
            flags |= SACL_SECURITY_INFORMATION;
            handle = reopen(file, READ_CONTROL | ACCESS_SYSTEM_SECURITY)
                .context("无法读取 SACL，需要系统安全访问权")?;
            &handle
        } else {
            file
        };
        // SAFETY: The handle and all out-parameters are live during this call.
        let error = unsafe {
            GetSecurityInfo(
                file.as_raw_handle(),
                SE_FILE_OBJECT,
                flags,
                &mut data.owner,
                &mut data.group,
                &mut data.acl,
                &mut data.audit,
                &mut data.descriptor,
            )
        };
        if error != 0 {
            return Err(Error::from_raw_os_error(error as i32)).context("无法读取访问权限");
        }
        ensure!(
            !data.descriptor.is_null() && !data.owner.is_null() && !data.group.is_null(),
            "文件系统未提供完整的所有者和组信息"
        );
        Ok(data)
    }
}

pub(super) fn copy(input: &File, output: &File, audit: bool) -> Result<()> {
    enable_privileges(audit);
    let src = Security::read(input, audit)?;
    let dst = Security::read(output, false)?;
    ensure!(!src.acl.is_null(), "无法安全复制空访问控制列表");
    let mut control = 0;
    let mut revision = 0;
    // SAFETY: src owns the descriptor. EqualSid receives valid, non-null
    // SIDs and all borrowed data remains live until SetSecurityInfo returns.
    let (owner, group) = unsafe {
        if GetSecurityDescriptorControl(src.descriptor, &mut control, &mut revision) == 0 {
            return Err(Error::last_os_error()).context("无法读取权限继承状态");
        }
        (
            EqualSid(src.owner, dst.owner) == 0,
            EqualSid(src.group, dst.group) == 0,
        )
    };
    let mut fields = DACL_SECURITY_INFORMATION
        | if control & SE_DACL_PROTECTED != 0 {
            PROTECTED_DACL_SECURITY_INFORMATION
        } else {
            UNPROTECTED_DACL_SECURITY_INFORMATION
        };
    if owner {
        fields |= OWNER_SECURITY_INFORMATION;
    }
    if group {
        fields |= GROUP_SECURITY_INFORMATION;
    }
    let mut access = READ_CONTROL | WRITE_DAC | if owner || group { WRITE_OWNER } else { 0 };
    if audit {
        fields |= SACL_SECURITY_INFORMATION
            | if control & SE_SACL_PROTECTED != 0 {
                PROTECTED_SACL_SECURITY_INFORMATION
            } else {
                UNPROTECTED_SACL_SECURITY_INFORMATION
            };
        access |= ACCESS_SYSTEM_SECURITY;
    }
    let target = reopen(output, access).context("无法写入所有者或访问权限")?;
    // SAFETY: All pointers belong to the source descriptor held above.
    let error = unsafe {
        SetSecurityInfo(
            target.as_raw_handle(),
            SE_FILE_OBJECT,
            fields,
            if owner { src.owner } else { null_mut() },
            if group { src.group } else { null_mut() },
            src.acl,
            src.audit,
        )
    };
    if error != 0 {
        return Err(Error::from_raw_os_error(error as i32))
            .context("无法保留所有者、组和访问控制列表");
    }
    Ok(())
}

pub(super) fn reopen(output: &File, access: u32) -> Result<File> {
    // SAFETY: Borrow the original handle and take ownership only of the newly
    // opened handle. No privilege adjustment is attempted.
    let raw = unsafe {
        ReOpenFile(
            output.as_raw_handle(),
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            FLAGS,
        )
    };
    if raw == INVALID_HANDLE_VALUE {
        return Err(Error::last_os_error().into());
    }
    // SAFETY: ReOpenFile returned a new valid owned handle.
    Ok(unsafe { File::from_raw_handle(raw) })
}

// FILE_BASIC_INFO cannot enable sparse, compressed or encrypted files.
// Leave these capabilities to their respective filesystem operations.
pub(super) fn attributes(source: &Metadata, output: &File) -> Result<()> {
    use std::os::windows::fs::MetadataExt;
    use windows_sys::Win32::Storage::FileSystem::*;
    let attrs = source.file_attributes()
        & (FILE_ATTRIBUTE_ARCHIVE
            | FILE_ATTRIBUTE_HIDDEN
            | FILE_ATTRIBUTE_READONLY
            | FILE_ATTRIBUTE_SYSTEM
            | FILE_ATTRIBUTE_NOT_CONTENT_INDEXED);
    let info = FILE_BASIC_INFO {
        FileAttributes: if attrs == 0 {
            if source.is_dir() {
                FILE_ATTRIBUTE_DIRECTORY
            } else {
                FILE_ATTRIBUTE_NORMAL
            }
        } else {
            attrs
        },
        ..Default::default()
    };
    // SAFETY: The input record and borrowed destination remain live for
    // this synchronous call. Zero timestamps preserve the previous values.
    if unsafe {
        SetFileInformationByHandle(
            output.as_raw_handle(),
            FileBasicInfo,
            std::ptr::from_ref(&info).cast(),
            std::mem::size_of_val(&info) as u32,
        )
    } == 0
    {
        return Err(Error::last_os_error()).context("无法保留文件属性");
    }
    Ok(())
}

// EAs are separate from named data streams. Both handles refer to the
// original open objects. The source may be a directory, which we open
// with only metadata access elsewhere.
pub(super) fn extended(input: &File, output: &File) -> Result<()> {
    use windows_sys::{
        Wdk::Storage::FileSystem::{NtQueryEaFile, NtSetEaFile},
        Win32::{
            Foundation::*,
            Storage::FileSystem::{FILE_READ_EA, FILE_WRITE_EA},
            System::IO::IO_STATUS_BLOCK,
        },
    };
    let input = reopen(input, FILE_READ_EA).context("无法读取 NTFS 扩展属性")?;
    let mut status = IO_STATUS_BLOCK::default();
    // FILE_FULL_EA_INFORMATION records require 4-byte alignment. Query the
    // full list, restarting after overflow rather than accepting a prefix.
    let mut words = vec![0u32; 1024];
    loop {
        let capacity = std::mem::size_of_val(words.as_slice());
        // SAFETY: ReOpenFile does not use FILE_FLAG_OVERLAPPED. Both file
        // operations are synchronous and the buffer lives through completion.
        let code = unsafe {
            NtQueryEaFile(
                input.as_raw_handle(),
                &mut status,
                words.as_mut_ptr().cast(),
                capacity as u32,
                false,
                std::ptr::null(),
                0,
                std::ptr::null(),
                true,
            )
        };
        match code {
            STATUS_NO_EAS_ON_FILE | STATUS_NO_MORE_EAS | STATUS_EAS_NOT_SUPPORTED => return Ok(()),
            STATUS_BUFFER_TOO_SMALL | STATUS_BUFFER_OVERFLOW if capacity < 256 * 1024 => {
                words.resize(words.len() * 2, 0);
                continue;
            }
            STATUS_SUCCESS => (),
            _ => bail!("读取 NTFS 扩展属性失败 (NTSTATUS 0x{code:08X})"),
        }
        let size = status.Information;
        if size == 0 {
            return Ok(());
        }
        ensure!(size <= capacity && size >= 9, "NTFS 扩展属性长度无效");
        let dest = reopen(output, FILE_WRITE_EA).context("无法写入 NTFS 扩展属性")?;
        // SAFETY: The system populated exactly size bytes in this aligned
        // allocation. Forward them unchanged to the new staged object only.
        let code = unsafe {
            NtSetEaFile(
                dest.as_raw_handle(),
                &mut status,
                words.as_ptr().cast(),
                size as u32,
            )
        };
        ensure!(
            code == STATUS_SUCCESS,
            "写入 NTFS 扩展属性失败 (NTSTATUS 0x{code:08X})"
        );
        return Ok(());
    }
}

// Mark an empty staged directory before it is published. Files created
// beneath it will inherit EFS, including files added after this run.
pub(super) fn encrypt_directory(path: &Path) -> Result<()> {
    use std::os::windows::{ffi::OsStrExt, fs::MetadataExt};
    use windows_sys::Win32::Storage::FileSystem::{EncryptFileW, FILE_ATTRIBUTE_ENCRYPTED};
    let encrypted = || -> Result<bool> {
        let meta = fs::symlink_metadata(path)?;
        ensure!(meta.is_dir() && !special(&meta), "加密目标目录已改变");
        Ok(meta.file_attributes() & FILE_ATTRIBUTE_ENCRYPTED != 0)
    };
    if !encrypted()? {
        let wide: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
        // SAFETY: The UTF-16 buffer is terminated and lives through this call.
        if unsafe { EncryptFileW(wide.as_ptr()) } == 0 {
            return Err(Error::last_os_error()).context("无法在目标卷启用 EFS 目录加密");
        }
        ensure!(encrypted()?, "目标目录未启用 EFS 加密");
    }
    Ok(())
}

#[test]
#[ignore = "Requires an EFS-capable NTFS volume and user certificate"]
fn new_directories_encrypt_future_children() {
    use std::os::windows::fs::MetadataExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_ENCRYPTED;
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("source");
    let target = root.path().join("target");
    fs::create_dir(&source).unwrap();
    encrypt_directory(&source).unwrap();
    directory(
        &source,
        &target,
        Default::default(),
        &Directories::default(),
    )
    .unwrap();
    let file = target.join("new");
    fs::write(&file, b"test").unwrap();
    for path in [target, file] {
        assert_ne!(
            fs::metadata(path).unwrap().file_attributes() & FILE_ATTRIBUTE_ENCRYPTED,
            0
        );
    }
}

// Apply compression to an empty staging file or a newly created directory.
// Never clear inherited encryption to obtain compression. Like sparse files,
// fall back to an ordinary copy on volumes without the filesystem control.
pub(in crate::engine) fn compression(source: &Metadata, output: &File) {
    use std::os::windows::fs::MetadataExt;
    use windows_sys::Win32::{
        Storage::FileSystem::*,
        System::{IO::DeviceIoControl, Ioctl::FSCTL_SET_COMPRESSION},
    };
    if source.file_attributes() & FILE_ATTRIBUTE_COMPRESSED == 0
        || !output.metadata().is_ok_and(|m| {
            m.file_attributes()
                & (FILE_ATTRIBUTE_COMPRESSED
                    | FILE_ATTRIBUTE_ENCRYPTED
                    | FILE_ATTRIBUTE_REPARSE_POINT)
                == 0
        })
    {
        return;
    }
    let apply = |target: &File| -> bool {
        let format = COMPRESSION_FORMAT_DEFAULT;
        let mut returned = 0;
        // SAFETY: synchronous control with a live USHORT input and no output.
        unsafe {
            DeviceIoControl(
                target.as_raw_handle(),
                FSCTL_SET_COMPRESSION,
                std::ptr::from_ref(&format).cast(),
                std::mem::size_of_val(&format) as u32,
                null_mut(),
                0,
                &mut returned,
                null_mut(),
            ) != 0
        }
    };
    if !apply(output)
        && source.is_dir()
        && let Ok(dir) = reopen(output, FILE_GENERIC_READ | FILE_GENERIC_WRITE)
    {
        let _ = apply(&dir);
    }
}
