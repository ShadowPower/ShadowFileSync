//! One non-persistent, writer-free VSS snapshot per source volume and sync.
//! The COM apartment and all its interfaces stay on their owning thread.
use super::*;
use std::{
    ffi::OsString,
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    },
    ptr::null_mut,
    sync::{Arc, Mutex, mpsc},
    thread::JoinHandle,
};
use winapi::um::{combaseapi::*, objbase::COINIT_MULTITHREADED, vsbackup::*, vss::*, vsserror::*};
use windows_sys::Win32::Storage::FileSystem::*;

#[derive(Default)]
pub(super) struct Cache(Mutex<HashMap<OsString, Arc<Mutex<Option<Snapshot>>>>>);
pub(super) struct Scope<'a>(&'a Cache);
impl Drop for Scope<'_> {
    fn drop(&mut self) {
        let entries: Vec<_> = self.0.0.lock_ok().drain().map(|(_, v)| v).collect();
        for slot in entries {
            slot.lock_ok().take();
        }
    }
}
impl Cache {
    pub fn scope(&self) -> Scope<'_> {
        Scope(self)
    }
}

struct Snapshot {
    device: PathBuf,
    release: Option<mpsc::Sender<()>>,
    worker: Option<JoinHandle<()>>,
}
impl Drop for Snapshot {
    fn drop(&mut self) {
        self.release.take();
        if let Some(thread) = self.worker.take() {
            let _ = thread.join();
        }
    }
}

fn check(hr: i32, op: &str) -> Result<()> {
    ensure!(
        hr >= 0,
        "VSS {op} 失败 (HRESULT 0x{hr:08X})，请检查卷影复制服务及备份权限"
    );
    Ok(())
}
struct Apartment;
impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe {
            CoUninitialize();
        }
    }
}
struct Backup(*mut IVssBackupComponents);
impl Drop for Backup {
    fn drop(&mut self) {
        unsafe {
            (*self.0).Release();
        }
    }
}
struct Pending(*mut IVssAsync);
impl Drop for Pending {
    fn drop(&mut self) {
        unsafe {
            (*self.0).Release();
        }
    }
}

fn create(volume: &OsString, cancel: &AtomicBool) -> Result<(PathBuf, Backup)> {
    let mut name: Vec<_> = volume.encode_wide().chain([0]).collect();
    // SAFETY: This worker has initialized COM. Out pointers are used only after
    // successful calls. Release the operation before releasing the requestor.
    unsafe {
        let mut raw = null_mut();
        check(
            CreateVssBackupComponents(&mut raw),
            "CreateVssBackupComponents",
        )?;
        ensure!(!raw.is_null(), "CreateVssBackupComponents 返回空指针");
        let backup = Backup(raw);
        let api = &*raw;
        check(api.InitializeForBackup(null_mut()), "InitializeForBackup")?;
        check(
            api.SetContext(VSS_CTX_FILE_SHARE_BACKUP as i32),
            "SetContext",
        )?;
        check(
            api.SetBackupState(false, false, VSS_BT_COPY, false),
            "SetBackupState",
        )?;
        let mut set = std::mem::zeroed();
        check(api.StartSnapshotSet(&mut set), "StartSnapshotSet")?;
        let mut id = std::mem::zeroed();
        check(
            api.AddToSnapshotSet(name.as_mut_ptr(), std::mem::zeroed(), &mut id),
            "AddToSnapshotSet",
        )?;
        let mut op = null_mut();
        check(api.DoSnapshotSet(&mut op), "DoSnapshotSet")?;
        ensure!(!op.is_null(), "DoSnapshotSet 返回空指针");
        let _pending = Pending(op);
        let started = std::time::Instant::now();
        loop {
            if cancel.load(Relaxed) {
                (*op).Cancel();
                bail!("卷影复制已取消");
            }
            let mut status = 0;
            check((*op).QueryStatus(&mut status, null_mut()), "QueryStatus")?;
            match status {
                VSS_S_ASYNC_PENDING if started.elapsed() >= Duration::from_secs(300) => {
                    (*op).Cancel();
                    bail!("等待 VSS 创建卷影副本超过 5 分钟，已请求取消");
                }
                VSS_S_ASYNC_PENDING => std::thread::sleep(Duration::from_millis(100)),
                VSS_S_ASYNC_FINISHED => break,
                _ => bail!("VSS DoSnapshotSet 未完成 (HRESULT 0x{status:08X})"),
            }
        }
        let mut prop: VSS_SNAPSHOT_PROP = std::mem::zeroed();
        check(
            api.GetSnapshotProperties(id, &mut prop),
            "GetSnapshotProperties",
        )?;
        let ptr = prop.m_pwszSnapshotDeviceObject;
        let device = if ptr.is_null() {
            None
        } else {
            let mut n = 0;
            while *ptr.add(n) != 0 {
                n += 1;
            }
            Some(OsString::from_wide(std::slice::from_raw_parts(ptr, n)))
        };
        VssFreeSnapshotProperties(&mut prop);
        let device = device.context("VSS 未返回快照路径")?;
        ensure!(
            device
                .to_string_lossy()
                .starts_with(r"\\?\GLOBALROOT\Device\"),
            "VSS 快照设备路径无效"
        );
        Ok((PathBuf::from(device), backup))
    }
}

fn apartment() -> Result<Apartment> {
    unsafe {
        check(
            CoInitializeEx(null_mut(), COINIT_MULTITHREADED),
            "CoInitializeEx",
        )?;
        let apartment = Apartment;
        // Packet privacy, impersonation. COM security is process-wide and may
        // already have been initialized by a desktop framework.
        let hr = CoInitializeSecurity(
            null_mut(),
            -1,
            null_mut(),
            null_mut(),
            6,
            3,
            null_mut(),
            0,
            null_mut(),
        );
        if hr != winapi::shared::winerror::RPC_E_TOO_LATE {
            check(hr, "CoInitializeSecurity")?;
        }
        Ok(apartment)
    }
}

impl Snapshot {
    fn new(volume: OsString, p: &Progress) -> Result<Self> {
        let (reply, result) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let stop = cancel.clone();
        let worker = std::thread::Builder::new()
            .name("VSS".into())
            .spawn(move || {
                let run = || -> Result<()> {
                    let _apartment = apartment()?;
                    let (device, _backup) = create(&volume, &stop)?;
                    if reply.send(Ok(device)).is_ok() {
                        let _ = wait.recv();
                    }
                    Ok(())
                };
                if let Err(e) = run() {
                    let _ = reply.send(Err(e));
                }
            })?;
        let mut snapshot = Self {
            device: PathBuf::new(),
            release: Some(release),
            worker: Some(worker),
        };
        loop {
            match result.recv_timeout(Duration::from_millis(100)) {
                Ok(device) => {
                    snapshot.device = device?;
                    return Ok(snapshot);
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => bail!("VSS 工作线程已退出"),
                Err(_) => {
                    if p.cancel.load(Relaxed) || p.lock_lost.load(Relaxed) {
                        cancel.store(true, Relaxed);
                        p.check()?;
                    }
                }
            }
        }
    }
}

fn resolve(file: &File) -> Result<(OsString, PathBuf)> {
    let mut buf = vec![0u16; 32768];
    // A metadata-only handle resolves junctions and mounted folders, even
    // when the live file denies data sharing. UNC volumes have no local GUID.
    let n = unsafe {
        GetFinalPathNameByHandleW(
            file.as_raw_handle(),
            buf.as_mut_ptr(),
            buf.len() as u32,
            VOLUME_NAME_GUID,
        )
    } as usize;
    if n == 0 {
        return Err(std::io::Error::last_os_error()).context("无法解析本地 VSS 卷");
    }
    ensure!(n < buf.len(), "卷影路径过长");
    let path = PathBuf::from(OsString::from_wide(&buf[..n]));
    let mut parts = path.components();
    let Some(std::path::Component::Prefix(prefix)) = parts.next() else {
        bail!("缺少卷标识");
    };
    let mut volume = prefix.as_os_str().to_owned();
    ensure!(
        volume.to_string_lossy().starts_with(r"\\?\Volume{")
            && parts.next() == Some(std::path::Component::RootDir),
        "卷影复制仅支持本地卷"
    );
    volume.push("\\");
    let rel = parts.as_path();
    ensure!(
        !rel.as_os_str().is_empty()
            && rel
                .components()
                .all(|c| matches!(c, std::path::Component::Normal(_))),
        "无效的快照相对路径"
    );
    Ok((volume, rel.to_owned()))
}

pub(super) fn locked(error: &anyhow::Error) -> bool {
    error.is::<transfer::SourceRead>()
        && matches!(
            error
                .downcast_ref::<std::io::Error>()
                .and_then(std::io::Error::raw_os_error),
            Some(32 | 33)
        )
}

pub(super) fn source(src: &Path, stamp: &Stamp, p: &Progress) -> Result<PathBuf> {
    p.check()?;
    let live = File::options()
        .access_mode(0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(src)?;
    let live_meta = live.metadata()?;
    ensure!(
        live_meta.is_file() && live_meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
        "源文件包含重解析点或已改变"
    );
    let (volume, rel) = resolve(&live)?;
    let slot = {
        let mut cache = p.snapshots.0.lock_ok();
        p.check()?;
        cache
            .entry(volume.clone())
            .or_insert_with(|| Arc::new(Mutex::new(None)))
            .clone()
    };
    let mut guard = slot.lock_ok();
    p.check()?;
    if guard.is_none() {
        *guard = Some(Snapshot::new(volume, p)?);
    }
    let mut path = guard.as_ref().unwrap().device.clone();
    drop(guard);
    for part in rel.components() {
        path.push(part);
        ensure!(
            fs::symlink_metadata(&path)?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
            "快照中存在重解析点，已停止复制"
        );
    }
    let file = File::options()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(&path)?;
    let meta = file.metadata()?;
    let live_id = file_id::exact_handle(&live);
    let snap_id = file_id::exact_handle(&file);
    let wide_matches = match (file_id::wide(&live), file_id::wide(&file)) {
        (Some((_, a)), Some((_, b))) => a == b,
        _ => true,
    };
    ensure!(
        meta.is_file()
            && meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
            && Stamp::read(&meta)?.same(stamp)
            && live_id.is_some()
            && live_id == snap_id
            && wide_matches
            && stamp.file_id.is_none_or(|id| Some(id) == snap_id),
        "快照与预览不一致，请重新比较"
    );
    Ok(path)
}
