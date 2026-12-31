//! Windows native WPD (Windows Portable Devices) COM backend.
//!
//! Uses the built-in Windows WPD API (`PortableDeviceApi.dll`) via `windows`
//! 0.62 — the same native mechanism used by FreeFileSync on Windows. Zero
//! `libmtp.dll`, zero `libusb`, zero WinUSB driver swap required.
//!
//! All COM objects live on a dedicated MTA worker thread so `WpdMtp` is
//! naturally `Send` and immune to UI-thread STA apartment mismatches.

use super::{DeviceInfo, Digest, StorageInfo, clean_rel};
use crate::engine::{
    names,
    remote::{Address, Progress, Stamp, remote_stamp},
    timestamp::{WINDOWS_EPOCH_DIFF_100NS, from_windows_ticks},
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use std::{
    collections::HashMap,
    ffi::c_void,
    fs::File,
    io::{Read, Seek, SeekFrom, Write},
    ptr,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use twox_hash::XxHash3_128;
use windows::{
    Win32::{
        Devices::PortableDevices::{
            IPortableDevice, IPortableDeviceContent, IPortableDeviceDataStream,
            IPortableDeviceKeyCollection, IPortableDeviceManager,
            IPortableDevicePropVariantCollection, IPortableDeviceProperties, IPortableDeviceValues,
            PORTABLE_DEVICE_DELETE_NO_RECURSION, PortableDevice, PortableDeviceKeyCollection,
            PortableDeviceManager, PortableDevicePropVariantCollection, PortableDeviceValues,
            WPD_CLIENT_MAJOR_VERSION, WPD_CLIENT_MINOR_VERSION, WPD_CLIENT_NAME,
            WPD_CLIENT_REVISION, WPD_CONTENT_TYPE_FOLDER, WPD_CONTENT_TYPE_FUNCTIONAL_OBJECT,
            WPD_CONTENT_TYPE_GENERIC_FILE, WPD_DEVICE_OBJECT_ID, WPD_FUNCTIONAL_CATEGORY_STORAGE,
            WPD_FUNCTIONAL_OBJECT_CATEGORY, WPD_OBJECT_CONTENT_TYPE, WPD_OBJECT_DATE_MODIFIED,
            WPD_OBJECT_ID, WPD_OBJECT_NAME, WPD_OBJECT_ORIGINAL_FILE_NAME, WPD_OBJECT_PARENT_ID,
            WPD_OBJECT_SIZE, WPD_RESOURCE_DEFAULT, WPD_STORAGE_CAPACITY,
            WPD_STORAGE_FREE_SPACE_IN_BYTES,
        },
        Foundation::{FILETIME, PROPERTYKEY, RPC_E_CHANGED_MODE, S_FALSE, S_OK},
        System::{
            Com::{
                CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
                CoTaskMemFree, CoUninitialize, IStream, STGC_DEFAULT, STGM_READ,
                StructuredStorage::{
                    InitPropVariantFromFileTime, PROPVARIANT, PVCHF_DEFAULT, PropVariantChangeType,
                    PropVariantClear, PropVariantToFileTime,
                },
            },
            Variant::{PSTF_UTC, VT_DATE, VT_ERROR},
        },
    },
    core::{HRESULT, IUnknown, Interface, PCWSTR, PWSTR},
};

const IO_BUF: usize = 64 * 1024;

struct Wide(Vec<u16>);

impl Wide {
    fn new(s: &str) -> Self {
        Self(s.encode_utf16().chain(std::iter::once(0)).collect())
    }

    fn pcwstr(&self) -> PCWSTR {
        PCWSTR::from_raw(self.0.as_ptr())
    }
}

struct ComGuard(bool);

impl ComGuard {
    fn init_mta() -> Result<Self> {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr == S_OK || hr == S_FALSE {
            Ok(Self(true))
        } else if hr == RPC_E_CHANGED_MODE {
            Ok(Self(false))
        } else {
            Err(anyhow!("初始化 Windows COM 失败：{hr:?}"))
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

unsafe fn take_cotask_pwstr(pw: PWSTR) -> String {
    if pw.is_null() {
        return String::new();
    }
    let s = unsafe { String::from_utf16_lossy(pw.as_wide()) };
    unsafe { CoTaskMemFree(Some(pw.0 as *const _)) };
    s
}

fn filetime_to_system_time(ft: FILETIME) -> SystemTime {
    let ticks = ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64);
    from_windows_ticks(ticks).unwrap_or(UNIX_EPOCH)
}

fn system_time_to_filetime(t: SystemTime) -> Option<FILETIME> {
    let nanos = match t.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_nanos() as i128,
        Err(e) => -(e.duration().as_nanos() as i128),
    };
    let ticks = u64::try_from(i128::from(WINDOWS_EPOCH_DIFF_100NS) + nanos.div_euclid(100)).ok()?;
    Some(FILETIME {
        dwLowDateTime: ticks as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    })
}

fn wpd_string(vals: &IPortableDeviceValues, key: *const PROPERTYKEY) -> Option<String> {
    let pw = unsafe { vals.GetStringValue(key) }.ok()?;
    let s = unsafe { take_cotask_pwstr(pw) };
    (!s.is_empty()).then_some(s)
}

unsafe fn co_create<T: Interface>(clsid: *const windows::core::GUID) -> windows::core::Result<T> {
    unsafe { CoCreateInstance(clsid, None::<&IUnknown>, CLSCTX_INPROC_SERVER) }
}

fn make_client_info() -> Result<IPortableDeviceValues> {
    unsafe {
        let info: IPortableDeviceValues = co_create(&PortableDeviceValues)?;
        let name = Wide::new("ShadowFileSync");
        info.SetStringValue(&WPD_CLIENT_NAME, name.pcwstr())?;
        info.SetUnsignedIntegerValue(&WPD_CLIENT_MAJOR_VERSION, 1)?;
        info.SetUnsignedIntegerValue(&WPD_CLIENT_MINOR_VERSION, 0)?;
        info.SetUnsignedIntegerValue(&WPD_CLIENT_REVISION, 0)?;
        Ok(info)
    }
}

fn make_id_collection(obj_id: &str) -> Result<IPortableDevicePropVariantCollection> {
    unsafe {
        let coll: IPortableDevicePropVariantCollection =
            co_create(&PortableDevicePropVariantCollection)?;
        // Populate a COM-owned VT_LPWSTR PROPVARIANT via IPortableDeviceValues.
        let holder: IPortableDeviceValues = co_create(&PortableDeviceValues)?;
        let wide = Wide::new(obj_id);
        holder.SetStringValue(&WPD_OBJECT_ID, wide.pcwstr())?;
        let mut pv = holder.GetValue(&WPD_OBJECT_ID)?;
        let res = coll.Add(&pv);
        let _ = PropVariantClear(&mut pv);
        res?;
        Ok(coll)
    }
}

fn check_prop_variant_results(results: Option<IPortableDevicePropVariantCollection>) -> Result<()> {
    let Some(coll) = results else {
        return Ok(());
    };
    let mut count = 0u32;
    unsafe { coll.GetCount(ptr::from_mut(&mut count).cast_const()) }
        .context("读取 WPD 操作结果数量失败")?;
    for i in 0..count {
        let mut pv = PROPVARIANT::default();
        unsafe { coll.GetAt(i, ptr::from_mut(&mut pv).cast_const()) }
            .context("读取 WPD 操作结果失败")?;
        let err_hr = unsafe {
            (pv.Anonymous.Anonymous.vt == VT_ERROR)
                .then(|| HRESULT(pv.Anonymous.Anonymous.Anonymous.scode))
        };
        let _ = unsafe { PropVariantClear(&mut pv) };
        if let Some(hr) = err_hr {
            hr.ok()
                .with_context(|| format!("WPD 操作子项失败：{hr:?}"))?;
        }
    }
    Ok(())
}

fn wpd_delete(
    content: &IPortableDeviceContent,
    options: u32,
    coll: &IPortableDevicePropVariantCollection,
) -> Result<()> {
    let mut raw_results: *mut c_void = ptr::null_mut();
    let hr = unsafe {
        (Interface::vtable(content).Delete)(
            content.as_raw(),
            options,
            coll.as_raw(),
            &mut raw_results,
        )
    };
    let results = (!raw_results.is_null())
        .then(|| unsafe { IPortableDevicePropVariantCollection::from_raw(raw_results) });
    hr.ok()?;
    check_prop_variant_results(results)?;
    ensure!(hr != S_FALSE, "WPD 删除对象未成功（S_FALSE）");
    Ok(())
}

fn wpd_move(
    content: &IPortableDeviceContent,
    coll: &IPortableDevicePropVariantCollection,
    dst: PCWSTR,
) -> Result<()> {
    let mut raw_results: *mut c_void = ptr::null_mut();
    let hr = unsafe {
        (Interface::vtable(content).Move)(content.as_raw(), coll.as_raw(), dst, &mut raw_results)
    };
    let results = (!raw_results.is_null())
        .then(|| unsafe { IPortableDevicePropVariantCollection::from_raw(raw_results) });
    hr.ok()?;
    check_prop_variant_results(results)?;
    ensure!(hr != S_FALSE, "WPD 移动对象未成功（S_FALSE）");
    Ok(())
}

fn wpd_set_string_prop(
    props: &IPortableDeviceProperties,
    obj_id: PCWSTR,
    key: *const PROPERTYKEY,
    value: PCWSTR,
) -> Result<()> {
    let vals: IPortableDeviceValues = unsafe { co_create(&PortableDeviceValues) }?;
    unsafe { vals.SetStringValue(key, value) }?;
    let mut raw_results: *mut c_void = ptr::null_mut();
    let hr = unsafe {
        (Interface::vtable(props).SetValues)(
            props.as_raw(),
            obj_id,
            vals.as_raw(),
            &mut raw_results,
        )
    };
    let results =
        (!raw_results.is_null()).then(|| unsafe { IPortableDeviceValues::from_raw(raw_results) });
    hr.ok()?;
    if let Some(res) = results {
        if let Ok(prop_hr) = unsafe { res.GetErrorValue(key) } {
            prop_hr.ok()?;
        } else if let Ok(mut pv) = unsafe { res.GetValue(key) } {
            let err_hr = unsafe {
                (pv.Anonymous.Anonymous.vt == VT_ERROR)
                    .then(|| HRESULT(pv.Anonymous.Anonymous.Anonymous.scode))
            };
            let _ = unsafe { PropVariantClear(&mut pv) };
            if let Some(prop_hr) = err_hr {
                prop_hr.ok()?;
            }
        }
    }
    ensure!(hr != S_FALSE, "WPD 属性更新未成功（S_FALSE）");
    Ok(())
}

fn enum_child_ids(content: &IPortableDeviceContent, parent_id: PCWSTR) -> Result<Vec<String>> {
    let enumerator = unsafe { content.EnumObjects(0, parent_id, None::<&IPortableDeviceValues>) }
        .context("枚举 WPD 子对象失败")?;
    let mut out = Vec::new();
    let mut batch = [PWSTR::null(); 64];
    loop {
        let mut fetched = 0u32;
        let hr = unsafe { enumerator.Next(&mut batch, &mut fetched) };
        let before = out.len();
        for pw in batch.iter_mut().take(fetched as usize) {
            let id = unsafe { take_cotask_pwstr(*pw) };
            *pw = PWSTR::null();
            if !id.is_empty() {
                out.push(id);
            }
        }
        hr.ok().context("枚举 WPD 子对象中断")?;
        ensure!(
            out.len() - before == fetched as usize,
            "WPD 返回了无效的对象标识"
        );
        if hr != S_OK || fetched == 0 {
            break;
        }
    }
    Ok(out)
}

fn query_device_string(f: impl Fn(PWSTR, *mut u32) -> windows::core::Result<()>) -> Option<String> {
    let mut len = 0u32;
    f(PWSTR::null(), &mut len).ok()?;
    if len == 0 {
        return None;
    }
    let mut buf = vec![0u16; len as usize];
    f(PWSTR::from_raw(buf.as_mut_ptr()), &mut len).ok()?;
    let trimmed = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    let s = String::from_utf16_lossy(&buf[..trimmed]).trim().to_owned();
    (!s.is_empty()).then_some(s)
}

struct EnumeratedDevice {
    pnp_id: String,
    info: DeviceInfo,
    storage_ids: Vec<(String, String)>,
}

fn enumerate_wpd_devices() -> Result<Vec<EnumeratedDevice>> {
    let _com = ComGuard::init_mta()?;
    let manager: IPortableDeviceManager = unsafe { co_create(&PortableDeviceManager) }
        .context("创建 Windows PortableDeviceManager 失败")?;

    let mut count = 0u32;
    unsafe { manager.GetDevices(ptr::null_mut(), &mut count) }.context("查询 WPD 设备数量失败")?;
    if count == 0 {
        return Ok(Vec::new());
    }
    let mut raw_ids = vec![PWSTR::null(); count as usize];
    unsafe { manager.GetDevices(raw_ids.as_mut_ptr(), &mut count) }
        .context("获取 WPD 设备列表失败")?;

    let mut pnp_ids = Vec::with_capacity(count as usize);
    for pw in raw_ids.into_iter().take(count as usize) {
        let id = unsafe { take_cotask_pwstr(pw) };
        if !id.is_empty() {
            pnp_ids.push(id);
        }
    }

    let client_info = make_client_info()?;
    let mut out = Vec::new();
    for pnp_id in pnp_ids {
        let pnp_w = Wide::new(&pnp_id);
        let friendly = query_device_string(|buf, len| unsafe {
            manager.GetDeviceFriendlyName(pnp_w.pcwstr(), buf, len)
        });
        let desc = query_device_string(|buf, len| unsafe {
            manager.GetDeviceDescription(pnp_w.pcwstr(), buf, len)
        });
        let name = friendly
            .clone()
            .or_else(|| desc.clone())
            .unwrap_or_else(|| pnp_id.clone());
        let model = desc.unwrap_or_else(|| name.clone());

        let Ok(device) = (unsafe { co_create::<IPortableDevice>(&PortableDevice) }) else {
            continue;
        };
        if unsafe { device.Open(pnp_w.pcwstr(), &client_info) }.is_err() {
            continue;
        }
        let Ok(content) = (unsafe { device.Content() }) else {
            continue;
        };
        let Ok(props) = (unsafe { content.Properties() }) else {
            continue;
        };
        let Ok(top_ids) = enum_child_ids(&content, WPD_DEVICE_OBJECT_ID) else {
            continue;
        };
        let Ok(keys) =
            (unsafe { co_create::<IPortableDeviceKeyCollection>(&PortableDeviceKeyCollection) })
        else {
            continue;
        };
        unsafe {
            let _ = keys.Add(&WPD_OBJECT_NAME);
            let _ = keys.Add(&WPD_OBJECT_CONTENT_TYPE);
            let _ = keys.Add(&WPD_FUNCTIONAL_OBJECT_CATEGORY);
            let _ = keys.Add(&WPD_STORAGE_CAPACITY);
            let _ = keys.Add(&WPD_STORAGE_FREE_SPACE_IN_BYTES);
        }

        let mut storages = Vec::new();
        let mut storage_ids = Vec::new();
        for (idx, obj_id) in top_ids.into_iter().enumerate() {
            let obj_w = Wide::new(&obj_id);
            let Ok(vals) = (unsafe { props.GetValues(obj_w.pcwstr(), &keys) }) else {
                continue;
            };
            let content_type = unsafe { vals.GetGuidValue(&WPD_OBJECT_CONTENT_TYPE) }.ok();
            let category = unsafe { vals.GetGuidValue(&WPD_FUNCTIONAL_OBJECT_CATEGORY) }.ok();
            let is_storage = content_type == Some(WPD_CONTENT_TYPE_FUNCTIONAL_OBJECT)
                && category == Some(WPD_FUNCTIONAL_CATEGORY_STORAGE);
            if !is_storage {
                continue;
            }
            let sname = wpd_string(&vals, &WPD_OBJECT_NAME).unwrap_or_else(|| obj_id.clone());
            let total_bytes =
                unsafe { vals.GetUnsignedLargeIntegerValue(&WPD_STORAGE_CAPACITY) }.unwrap_or(0);
            let free_bytes =
                unsafe { vals.GetUnsignedLargeIntegerValue(&WPD_STORAGE_FREE_SPACE_IN_BYTES) }
                    .unwrap_or(0);
            storages.push(StorageInfo {
                id: (idx as u32).saturating_add(1),
                name: sname.clone(),
                free_bytes,
                total_bytes,
            });
            storage_ids.push((sname, obj_id));
        }
        let _ = unsafe { device.Close() };
        out.push(EnumeratedDevice {
            pnp_id: pnp_id.clone(),
            info: DeviceInfo {
                name,
                model,
                serial: pnp_id,
                storages,
            },
            storage_ids,
        });
    }
    Ok(out)
}

pub(super) fn list_devices() -> Result<Vec<DeviceInfo>> {
    thread::spawn(|| enumerate_wpd_devices().map(|v| v.into_iter().map(|d| d.info).collect()))
        .join()
        .map_err(|_| anyhow!("WPD 设备枚举线程异常终止"))?
}

// Drop order matters: COM interfaces MUST be released before `ComGuard` calls
// `CoUninitialize()`, so `_com` MUST remain the last field.
struct WpdSession {
    item_keys: IPortableDeviceKeyCollection,
    props: IPortableDeviceProperties,
    content: IPortableDeviceContent,
    _device: IPortableDevice,
    storage_id: String,
    folders: HashMap<String, String>,
    _com: ComGuard,
}

impl WpdSession {
    fn connect(want_device: &str, want_storage: &str) -> Result<Self> {
        let com = ComGuard::init_mta()?;
        let devices = enumerate_wpd_devices()?;
        let mut matched: Option<(String, String, String)> = None;
        for dev in devices {
            let name_ok = want_device.is_empty()
                || dev.info.name.eq_ignore_ascii_case(want_device)
                || dev.info.model.eq_ignore_ascii_case(want_device)
                || dev.info.serial.eq_ignore_ascii_case(want_device)
                || dev.pnp_id.eq_ignore_ascii_case(want_device);
            if !name_ok {
                continue;
            }
            let storage = if want_storage.is_empty() {
                ensure!(
                    dev.storage_ids.len() <= 1,
                    "WPD 设备包含多个存储位置，请明确指定存储名称：{}",
                    dev.info.name
                );
                dev.storage_ids.first()
            } else {
                let mut found = dev
                    .storage_ids
                    .iter()
                    .filter(|(s, _)| s.eq_ignore_ascii_case(want_storage));
                let first = found.next();
                ensure!(
                    found.next().is_none(),
                    "WPD 设备存在同名存储位置，请明确区分：{want_storage}"
                );
                first
            };
            if let Some((_, storage_id)) = storage {
                ensure!(
                    matched.is_none(),
                    "找到多个匹配的 Windows WPD 设备，请使用更具体的设备名称或序列号：{want_device}"
                );
                matched = Some((dev.info.name, dev.pnp_id, storage_id.clone()));
            }
        }
        if let Some((dev_name, pnp_id, storage_id)) = matched {
            let device: IPortableDevice = unsafe { co_create(&PortableDevice) }?;
            let client_info = make_client_info()?;
            let pnp_w = Wide::new(&pnp_id);
            unsafe { device.Open(pnp_w.pcwstr(), &client_info) }
                .with_context(|| format!("打开 WPD 设备失败：{dev_name}"))?;
            let content = unsafe { device.Content() }?;
            let props = unsafe { content.Properties() }?;
            let item_keys: IPortableDeviceKeyCollection =
                unsafe { co_create(&PortableDeviceKeyCollection) }?;
            unsafe {
                item_keys.Add(&WPD_OBJECT_NAME)?;
                item_keys.Add(&WPD_OBJECT_PARENT_ID)?;
                item_keys.Add(&WPD_OBJECT_ORIGINAL_FILE_NAME)?;
                item_keys.Add(&WPD_OBJECT_CONTENT_TYPE)?;
                item_keys.Add(&WPD_OBJECT_SIZE)?;
                item_keys.Add(&WPD_OBJECT_DATE_MODIFIED)?;
            }
            let mut folders = HashMap::new();
            folders.insert(String::new(), storage_id.clone());
            return Ok(Self {
                _com: com,
                _device: device,
                content,
                props,
                item_keys,
                storage_id,
                folders,
            });
        }
        bail!(
            "未找到匹配的 Windows WPD 设备或存储位置：{want_device}/{want_storage}（请确认手机已解锁并切换为「文件传输 / MTP」）"
        )
    }

    fn read_object_meta(&self, obj_id: &str, parent_id: &str) -> Result<(String, Stamp)> {
        let obj_w = Wide::new(obj_id);
        let vals = unsafe { self.props.GetValues(obj_w.pcwstr(), &self.item_keys) }?;
        ensure!(
            wpd_string(&vals, &WPD_OBJECT_PARENT_ID).as_deref() == Some(parent_id),
            "WPD 对象父目录已改变，请重新比较"
        );
        let name = wpd_string(&vals, &WPD_OBJECT_ORIGINAL_FILE_NAME)
            .or_else(|| wpd_string(&vals, &WPD_OBJECT_NAME));
        let name = name.context("WPD 设备未返回对象名称")?;
        ensure!(super::valid_name(&name), "WPD 设备返回了无效的文件名");
        let content_type = unsafe { vals.GetGuidValue(&WPD_OBJECT_CONTENT_TYPE) }?;
        let is_dir = content_type == WPD_CONTENT_TYPE_FOLDER
            || content_type == WPD_CONTENT_TYPE_FUNCTIONAL_OBJECT;
        let size = if is_dir {
            0
        } else {
            unsafe { vals.GetUnsignedLargeIntegerValue(&WPD_OBJECT_SIZE) }?
        };
        let modified = unsafe { vals.GetValue(&WPD_OBJECT_DATE_MODIFIED) }
            .ok()
            .and_then(|mut pv| {
                let ft = unsafe { PropVariantToFileTime(&pv, PSTF_UTC) }.ok();
                let _ = unsafe { PropVariantClear(&mut pv) };
                ft
            })
            .map(filetime_to_system_time)
            .unwrap_or(UNIX_EPOCH);
        Ok((name, remote_stamp(is_dir, size, modified)))
    }

    fn children(&self, parent_id: &str) -> Result<Vec<(String, String, Stamp)>> {
        self.read_children(parent_id, None)
    }

    fn read_children(
        &self,
        parent_id: &str,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<(String, String, Stamp)>> {
        let parent_w = Wide::new(parent_id);
        let ids = enum_child_ids(&self.content, parent_w.pcwstr())?;
        let mut out = Vec::with_capacity(ids.len());
        let mut seen = std::collections::HashSet::with_capacity(ids.len());
        for id in ids {
            ensure!(
                !cancel.is_some_and(|c| c.load(Ordering::Relaxed)),
                "操作已取消"
            );
            let (name, stamp) = self.read_object_meta(&id, parent_id)?;
            ensure!(
                seen.insert(names::canonical(&name)),
                "WPD 目录存在重名或仅大小写不同的条目：{name}"
            );
            out.push((id, name, stamp));
        }
        Ok(out)
    }

    fn resolve_dir(&mut self, path: &str, allow_cache: bool) -> Result<Option<String>> {
        let parts = clean_rel(path);
        let mut cur_id = self.storage_id.clone();
        let mut cur_key = String::new();
        for part in parts {
            let part_key = names::canonical(part);
            if !cur_key.is_empty() {
                cur_key.push('/');
            }
            cur_key.push_str(&part_key);
            if allow_cache && let Some(cached) = self.folders.get(&cur_key).cloned() {
                // Sessions are pooled. A cached object ID can become stale if the
                // folder was deleted, renamed, moved, or replaced; treat any error
                // or mismatch as a cache miss and re-resolve from `cur_id`.
                if let Ok((name, stamp)) = self.read_object_meta(&cached, &cur_id)
                    && stamp.dir
                    && names::canonical(&name) == part_key
                {
                    cur_id = cached;
                    continue;
                }
                self.invalidate_key(&cur_key);
            }
            let entries = self.children(&cur_id)?;
            let found = entries
                .into_iter()
                .find(|(_, name, st)| st.dir && names::canonical(name) == part_key);
            let Some((id, _, _)) = found else {
                self.invalidate_key(&cur_key);
                return Ok(None);
            };
            if self
                .folders
                .insert(cur_key.clone(), id.clone())
                .is_some_and(|old| old != id)
            {
                self.invalidate_descendants(&cur_key);
            }
            cur_id = id;
        }
        Ok(Some(cur_id))
    }

    fn find_entry(
        &mut self,
        path: &str,
        allow_cache: bool,
    ) -> Result<Option<(String, String, Stamp)>> {
        let parts = clean_rel(path);
        let Some((leaf, parents)) = parts.split_last() else {
            return Ok(Some((
                self.storage_id.clone(),
                self.storage_id.clone(),
                remote_stamp(true, 0, UNIX_EPOCH),
            )));
        };
        let Some(parent_id) = self.resolve_dir(&parents.join("/"), allow_cache)? else {
            return Ok(None);
        };
        let entries = self.children(&parent_id)?;
        let leaf_key = names::canonical(leaf);
        Ok(entries
            .into_iter()
            .find(|(_, name, _)| names::canonical(name) == leaf_key)
            .map(|(id, _, st)| (id, parent_id, st)))
    }

    fn invalidate_key(&mut self, key: &str) {
        if key.is_empty() {
            self.folders.clear();
            self.folders.insert(String::new(), self.storage_id.clone());
        } else {
            let prefix = format!("{key}/");
            self.folders
                .retain(|k, _| k.is_empty() || (k != key && !k.starts_with(&prefix)));
        }
    }

    fn invalidate_descendants(&mut self, key: &str) {
        if key.is_empty() {
            self.folders.clear();
            self.folders.insert(String::new(), self.storage_id.clone());
        } else {
            let prefix = format!("{key}/");
            self.folders.retain(|k, _| !k.starts_with(&prefix));
        }
    }

    fn invalidate(&mut self, path: &str) {
        let key = super::canonical_path_key(&clean_rel(path));
        self.invalidate_key(&key);
    }

    fn list(&mut self, path: &str, cancel: &AtomicBool) -> Result<DirectoryEntries> {
        ensure!(!cancel.load(Ordering::Relaxed), "操作已取消");
        let Some(dir_id) = self.resolve_dir(path, true)? else {
            bail!("MTP 目录不存在：{path}");
        };
        let entries = self.read_children(&dir_id, Some(cancel))?;
        let prefix = super::canonical_path_key(&clean_rel(path));
        let mut out = Vec::with_capacity(entries.len());
        for (id, name, stamp) in entries {
            ensure!(!cancel.load(Ordering::Relaxed), "操作已取消");
            if stamp.dir {
                let name_key = names::canonical(&name);
                let child_key = if prefix.is_empty() {
                    name_key
                } else {
                    format!("{prefix}/{name_key}")
                };
                if self
                    .folders
                    .insert(child_key.clone(), id.clone())
                    .is_some_and(|old| old != id)
                {
                    self.invalidate_descendants(&child_key);
                }
            }
            out.push((name, Some(stamp)));
        }
        Ok(out)
    }

    fn stat(&mut self, path: &str) -> Result<Option<Stamp>> {
        Ok(self.find_entry(path, false)?.map(|(_, _, st)| st))
    }

    fn read_into(
        &mut self,
        path: &str,
        cancel: &AtomicBool,
        mut write: impl FnMut(&[u8]) -> Result<()>,
    ) -> Result<()> {
        let Some((id, _, st)) = self.find_entry(path, false)? else {
            bail!("MTP 文件不存在：{path}");
        };
        ensure!(!st.dir, "不能按文件读取 MTP 目录：{path}");
        let resources = unsafe { self.content.Transfer() }?;
        let id_w = Wide::new(&id);
        let mut opt_buf = 0u32;
        let mut stream_opt: Option<IStream> = None;
        unsafe {
            resources.GetStream(
                id_w.pcwstr(),
                &WPD_RESOURCE_DEFAULT,
                STGM_READ.0,
                &mut opt_buf,
                &mut stream_opt,
            )
        }
        .with_context(|| format!("打开 WPD 文件流失败：{path}"))?;
        let stream = stream_opt.context("WPD 未返回可读数据流")?;
        let buf_len = (opt_buf as usize).clamp(16 * 1024, 256 * 1024);
        let mut buf = vec![0u8; buf_len];
        let mut remaining = st.size;
        loop {
            ensure!(!cancel.load(Ordering::Relaxed), "操作已取消");
            let mut read_bytes = 0u32;
            let hr = unsafe {
                stream.Read(
                    buf.as_mut_ptr() as *mut _,
                    buf.len() as u32,
                    Some(&mut read_bytes),
                )
            };
            hr.ok()
                .with_context(|| format!("读取 WPD 文件流失败：{path}"))?;
            if read_bytes == 0 {
                break;
            }
            remaining = remaining
                .checked_sub(u64::from(read_bytes))
                .context("WPD 文件大小已改变")?;
            write(&buf[..read_bytes as usize])?;
        }
        ensure!(remaining == 0, "WPD 文件下载长度与设备报告不一致：{path}");
        Ok(())
    }

    fn open(&mut self, path: &str, cancel: &AtomicBool) -> Result<File> {
        let mut temp = tempfile::tempfile()?;
        self.read_into(path, cancel, |chunk| Ok(temp.write_all(chunk)?))?;
        temp.seek(SeekFrom::Start(0))?;
        Ok(temp)
    }

    fn upload_stream(
        &mut self,
        path: &str,
        size: u64,
        modified: SystemTime,
        chunks: mpsc::Receiver<Result<Vec<u8>, String>>,
        cancel: &AtomicBool,
    ) -> Result<u64> {
        let parts = clean_rel(path);
        let Some((leaf, parents)) = parts.split_last() else {
            bail!("MTP 目标路径无效：{path}");
        };
        ensure!(!cancel.load(Ordering::Relaxed), "操作已取消");
        let parent_id = self
            .resolve_dir(&parents.join("/"), false)?
            .with_context(|| format!("MTP 父目录不存在：{}", parents.join("/")))?;
        let leaf_key = names::canonical(leaf);
        let existing = self
            .read_children(&parent_id, Some(cancel))?
            .into_iter()
            .any(|(_, name, _)| names::canonical(&name) == leaf_key);
        ensure!(!existing, super::StageOccupied);

        let obj_vals: IPortableDeviceValues = unsafe { co_create(&PortableDeviceValues) }?;
        let parent_w = Wide::new(&parent_id);
        let name_w = Wide::new(leaf);
        unsafe {
            obj_vals.SetStringValue(&WPD_OBJECT_PARENT_ID, parent_w.pcwstr())?;
            obj_vals.SetStringValue(&WPD_OBJECT_NAME, name_w.pcwstr())?;
            obj_vals.SetStringValue(&WPD_OBJECT_ORIGINAL_FILE_NAME, name_w.pcwstr())?;
            obj_vals.SetUnsignedLargeIntegerValue(&WPD_OBJECT_SIZE, size)?;
            obj_vals.SetGuidValue(&WPD_OBJECT_CONTENT_TYPE, &WPD_CONTENT_TYPE_GENERIC_FILE)?;
            if modified != UNIX_EPOCH
                && let Some(ft) = system_time_to_filetime(modified)
                && let Ok(pv_ft) = InitPropVariantFromFileTime(&ft)
            {
                let mut pv_date = PROPVARIANT::default();
                if PropVariantChangeType(&mut pv_date, &pv_ft, PVCHF_DEFAULT, VT_DATE).is_ok() {
                    let _ = obj_vals.SetValue(&WPD_OBJECT_DATE_MODIFIED, &pv_date);
                    let _ = PropVariantClear(&mut pv_date);
                } else {
                    let _ = obj_vals.SetValue(&WPD_OBJECT_DATE_MODIFIED, &pv_ft);
                }
            }
        }

        let mut stream_opt: Option<IStream> = None;
        let mut opt_buf = 0u32;
        unsafe {
            self.content.CreateObjectWithPropertiesAndData(
                &obj_vals,
                &mut stream_opt,
                &mut opt_buf,
                ptr::null_mut(),
            )
        }
        .with_context(|| format!("创建 WPD 写入流失败：{path}"))?;
        let stream = stream_opt.context("WPD 未返回可写数据流")?;

        let mut sent = 0u64;
        for item in chunks {
            if cancel.load(Ordering::Relaxed) {
                if let Ok(ds) = stream.cast::<IPortableDeviceDataStream>() {
                    let _ = unsafe { ds.Cancel() };
                }
                bail!("操作已取消");
            }
            let chunk = match item {
                Ok(b) => b,
                Err(msg) => {
                    if let Ok(ds) = stream.cast::<IPortableDeviceDataStream>() {
                        let _ = unsafe { ds.Cancel() };
                    }
                    bail!("{msg}");
                }
            };
            let mut off = 0usize;
            while off < chunk.len() {
                let mut written = 0u32;
                let hr = unsafe {
                    stream.Write(
                        chunk[off..].as_ptr() as *const _,
                        (chunk.len() - off) as u32,
                        Some(&mut written),
                    )
                };
                if let Err(e) = hr.ok() {
                    if let Ok(ds) = stream.cast::<IPortableDeviceDataStream>() {
                        let _ = unsafe { ds.Cancel() };
                    }
                    return Err(e).with_context(|| format!("写入 WPD 数据流失败：{path}"));
                }
                if written == 0 {
                    if let Ok(ds) = stream.cast::<IPortableDeviceDataStream>() {
                        let _ = unsafe { ds.Cancel() };
                    }
                    bail!("WPD 数据流写入进度停滞：{path}");
                }
                off += written as usize;
                sent += written as u64;
            }
        }
        if cancel.load(Ordering::Relaxed) {
            if let Ok(ds) = stream.cast::<IPortableDeviceDataStream>() {
                let _ = unsafe { ds.Cancel() };
            }
            bail!("操作已取消");
        }
        if sent != size {
            if let Ok(ds) = stream.cast::<IPortableDeviceDataStream>() {
                let _ = unsafe { ds.Cancel() };
            }
            bail!("上传源文件大小已变化（预期 {size} 字节，实际读取 {sent} 字节）");
        }
        unsafe { stream.Commit(STGC_DEFAULT) }
            .with_context(|| format!("提交 WPD 写入流失败：{path}"))?;
        Ok(sent)
    }

    fn create_dir(&mut self, path: &str) -> Result<()> {
        let parts = clean_rel(path);
        let Some((leaf, parents)) = parts.split_last() else {
            bail!("MTP 目录路径无效：{path}");
        };
        let parent_id = self
            .resolve_dir(&parents.join("/"), false)?
            .with_context(|| format!("MTP 父目录不存在：{}", parents.join("/")))?;
        let leaf_key = names::canonical(leaf);
        if self
            .children(&parent_id)?
            .into_iter()
            .any(|(_, name, _)| names::canonical(&name) == leaf_key)
        {
            bail!("MTP 目标已存在：{path}");
        }
        let obj_vals: IPortableDeviceValues = unsafe { co_create(&PortableDeviceValues) }?;
        let parent_w = Wide::new(&parent_id);
        let name_w = Wide::new(leaf);
        unsafe {
            obj_vals.SetStringValue(&WPD_OBJECT_PARENT_ID, parent_w.pcwstr())?;
            obj_vals.SetStringValue(&WPD_OBJECT_NAME, name_w.pcwstr())?;
            obj_vals.SetStringValue(&WPD_OBJECT_ORIGINAL_FILE_NAME, name_w.pcwstr())?;
            obj_vals.SetGuidValue(&WPD_OBJECT_CONTENT_TYPE, &WPD_CONTENT_TYPE_FOLDER)?;
        }
        let mut created = PWSTR::null();
        unsafe {
            self.content
                .CreateObjectWithPropertiesOnly(&obj_vals, &mut created)
        }
        .with_context(|| format!("创建 WPD 目录失败：{path}"))?;
        let created_id = unsafe { take_cotask_pwstr(created) };
        if !created_id.is_empty() {
            let key = super::canonical_path_key(&parts);
            if self
                .folders
                .insert(key.clone(), created_id.clone())
                .is_some_and(|old| old != created_id)
            {
                self.invalidate_descendants(&key);
            }
        }
        Ok(())
    }

    fn remove_file(&mut self, path: &str) -> Result<()> {
        let Some((id, _, st)) = self.find_entry(path, false)? else {
            bail!("MTP 文件不存在：{path}");
        };
        ensure!(!st.dir, "不能按文件删除 MTP 目录：{path}");
        let coll = make_id_collection(&id)?;
        let res = wpd_delete(
            &self.content,
            PORTABLE_DEVICE_DELETE_NO_RECURSION.0 as u32,
            &coll,
        )
        .with_context(|| format!("删除 WPD 文件失败：{path}"));
        if res.is_err() {
            self.invalidate(path);
        }
        res
    }

    fn remove_dir(&mut self, path: &str) -> Result<()> {
        let Some((id, _, st)) = self.find_entry(path, false)? else {
            bail!("MTP 目录不存在：{path}");
        };
        ensure!(id != self.storage_id, "不能删除 MTP 存储根目录");
        ensure!(st.dir, "路径不是 MTP 目录：{path}");
        ensure!(
            self.children(&id)?.is_empty(),
            "MTP 目录非空，拒绝删除：{path}"
        );
        let coll = make_id_collection(&id)?;
        let res = wpd_delete(
            &self.content,
            PORTABLE_DEVICE_DELETE_NO_RECURSION.0 as u32,
            &coll,
        )
        .with_context(|| format!("删除 WPD 目录失败：{path}"));
        self.invalidate(path);
        res
    }

    fn rename(&mut self, from: &str, to: &str) -> Result<()> {
        self.invalidate(from);
        self.invalidate(to);
        let Some((id, from_parent, _)) = self.find_entry(from, false)? else {
            bail!("MTP 源路径不存在：{from}");
        };
        ensure!(id != self.storage_id, "不能移动 MTP 存储根目录");
        let to_parts = clean_rel(to);
        let Some((to_leaf, to_parents)) = to_parts.split_last() else {
            bail!("MTP 目标路径无效：{to}");
        };
        let to_parent = self
            .resolve_dir(&to_parents.join("/"), false)?
            .with_context(|| format!("MTP 目标父目录不存在：{}", to_parents.join("/")))?;
        let from_parts = clean_rel(from);
        let from_leaf = from_parts.last().copied().unwrap_or("");
        let same_case_folded_leaf = names::canonical(from_leaf) == names::canonical(to_leaf);
        let to_children = self.children(&to_parent)?;
        let to_leaf_key = names::canonical(to_leaf);
        if !(from_parent == to_parent && same_case_folded_leaf) {
            ensure!(
                !to_children
                    .iter()
                    .any(|(_, name, _)| names::canonical(name) == to_leaf_key),
                "MTP 目标已存在：{to}"
            );
        }
        let set_name =
            |props: &IPortableDeviceProperties, obj_id: &str, new_name: &str| -> Result<()> {
                let id_w = Wide::new(obj_id);
                let name_w = Wide::new(new_name);
                if wpd_set_string_prop(
                    props,
                    id_w.pcwstr(),
                    &WPD_OBJECT_ORIGINAL_FILE_NAME,
                    name_w.pcwstr(),
                )
                .is_err()
                {
                    wpd_set_string_prop(props, id_w.pcwstr(), &WPD_OBJECT_NAME, name_w.pcwstr())
                        .with_context(|| format!("重命名 WPD 对象失败：{from} -> {to}"))?;
                }
                Ok(())
            };
        let do_move =
            |content: &IPortableDeviceContent, obj_id: &str, dst_parent: &str| -> Result<()> {
                let coll = make_id_collection(obj_id)?;
                let dst_w = Wide::new(dst_parent);
                wpd_move(content, &coll, dst_w.pcwstr())
                    .with_context(|| format!("移动 WPD 对象失败：{from} -> {to}"))
            };
        if from_parent != to_parent {
            let from_leaf_key = names::canonical(from_leaf);
            let from_leaf_occupied_in_dest = !same_case_folded_leaf
                && to_children
                    .iter()
                    .any(|(_, name, _)| names::canonical(name) == from_leaf_key);
            if from_leaf_occupied_in_dest {
                let from_children = self.children(&from_parent)?;
                let rename_target = if from_children
                    .iter()
                    .any(|(_, name, _)| names::canonical(name) == to_leaf_key)
                {
                    let mut bytes = [0u8; 8];
                    getrandom::fill(&mut bytes).context("无法生成临时名称")?;
                    let hex = bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
                    Some(format!(".shadow-mv-{hex}.sfs_tmp"))
                } else {
                    None
                };
                let intermediate = rename_target.as_deref().unwrap_or(to_leaf);
                set_name(&self.props, &id, intermediate)?;
                if let Err(err) = do_move(&self.content, &id, &to_parent) {
                    let _ = set_name(&self.props, &id, from_leaf);
                    return Err(err);
                }
                if rename_target.is_some()
                    && let Err(err) = set_name(&self.props, &id, to_leaf)
                {
                    if do_move(&self.content, &id, &from_parent).is_ok() {
                        let _ = set_name(&self.props, &id, from_leaf);
                    }
                    return Err(err);
                }
            } else {
                do_move(&self.content, &id, &to_parent)?;
                if from_leaf != *to_leaf
                    && let Err(err) = set_name(&self.props, &id, to_leaf)
                {
                    let _ = do_move(&self.content, &id, &from_parent);
                    return Err(err);
                }
            }
        } else if from_leaf != *to_leaf {
            set_name(&self.props, &id, to_leaf)?;
        }
        self.invalidate(from);
        self.invalidate(to);
        Ok(())
    }
}

type DirectoryEntries = Vec<(String, Option<Stamp>)>;

enum Cmd {
    List {
        path: String,
        cancel: Arc<AtomicBool>,
        reply: mpsc::Sender<Result<DirectoryEntries>>,
    },
    Preview {
        path: String,
        cancel: Arc<AtomicBool>,
        reply: mpsc::Sender<Result<super::Entries>>,
    },
    Stat {
        path: String,
        reply: mpsc::Sender<Result<Option<Stamp>>>,
    },
    Open {
        path: String,
        cancel: Arc<AtomicBool>,
        reply: mpsc::Sender<Result<File>>,
    },
    Download {
        path: String,
        cancel: Arc<AtomicBool>,
        chunks: mpsc::SyncSender<Vec<u8>>,
        reply: mpsc::Sender<Result<()>>,
    },
    Upload {
        path: String,
        size: u64,
        modified: SystemTime,
        chunks: mpsc::Receiver<Result<Vec<u8>, String>>,
        cancel: Arc<AtomicBool>,
        reply: mpsc::Sender<Result<u64>>,
    },
    CreateDir {
        path: String,
        reply: mpsc::Sender<Result<()>>,
    },
    RemoveFile {
        path: String,
        reply: mpsc::Sender<Result<()>>,
    },
    RemoveDir {
        path: String,
        reply: mpsc::Sender<Result<()>>,
    },
    Rename {
        from: String,
        to: String,
        reply: mpsc::Sender<Result<()>>,
    },
}

pub(super) struct WpdMtp {
    tx: Option<mpsc::Sender<Cmd>>,
    worker: Option<JoinHandle<()>>,
}

impl Drop for WpdMtp {
    fn drop(&mut self) {
        self.tx.take();
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}

impl WpdMtp {
    pub(super) fn connect(addr: &Address) -> Result<Self> {
        let want_device = addr.host.trim().to_owned();
        let want_storage = addr.user.trim().to_owned();
        let (init_tx, init_rx) = mpsc::channel::<Result<()>>();
        let (cmd_tx, cmd_rx) = mpsc::channel::<Cmd>();
        let worker = thread::spawn(move || {
            let mut session = match WpdSession::connect(&want_device, &want_storage) {
                Ok(s) => {
                    let _ = init_tx.send(Ok(()));
                    s
                }
                Err(e) => {
                    let _ = init_tx.send(Err(e));
                    return;
                }
            };
            while let Ok(cmd) = cmd_rx.recv() {
                match cmd {
                    Cmd::List {
                        path,
                        cancel,
                        reply,
                    } => {
                        let _ = reply.send(session.list(&path, &cancel));
                    }
                    Cmd::Preview {
                        path,
                        cancel,
                        reply,
                    } => {
                        let result = session.resolve_dir(&path, false).and_then(|parent| {
                            let Some(parent) = parent else {
                                return Ok(HashMap::new());
                            };
                            let entries = session.read_children(&parent, Some(&cancel))?;
                            Ok(entries
                                .into_iter()
                                .map(|(_, name, stamp)| (names::canonical(&name), stamp))
                                .collect())
                        });
                        let _ = reply.send(result);
                    }
                    Cmd::Stat { path, reply } => {
                        let _ = reply.send(session.stat(&path));
                    }
                    Cmd::Open {
                        path,
                        cancel,
                        reply,
                    } => {
                        let _ = reply.send(session.open(&path, &cancel));
                    }
                    Cmd::Download {
                        path,
                        cancel,
                        chunks,
                        reply,
                    } => {
                        let result = session.read_into(&path, &cancel, |bytes| {
                            chunks
                                .send(bytes.to_vec())
                                .map_err(|_| anyhow!("WPD 下载已中止"))
                        });
                        drop(chunks);
                        let _ = reply.send(result);
                    }
                    Cmd::Upload {
                        path,
                        size,
                        modified,
                        chunks,
                        cancel,
                        reply,
                    } => {
                        let _ = reply
                            .send(session.upload_stream(&path, size, modified, chunks, &cancel));
                    }
                    Cmd::CreateDir { path, reply } => {
                        let _ = reply.send(session.create_dir(&path));
                    }
                    Cmd::RemoveFile { path, reply } => {
                        let _ = reply.send(session.remove_file(&path));
                    }
                    Cmd::RemoveDir { path, reply } => {
                        let _ = reply.send(session.remove_dir(&path));
                    }
                    Cmd::Rename { from, to, reply } => {
                        let _ = reply.send(session.rename(&from, &to));
                    }
                }
            }
        });
        init_rx
            .recv()
            .map_err(|_| anyhow!("WPD 工作线程初始化意外中止"))??;
        Ok(Self {
            tx: Some(cmd_tx),
            worker: Some(worker),
        })
    }

    fn send(&self, cmd: Cmd) -> Result<()> {
        self.tx
            .as_ref()
            .context("WPD 会话已关闭")?
            .send(cmd)
            .map_err(|_| anyhow!("WPD 工作线程已退出"))
    }

    fn wait_cancellable<T>(
        rx: &mpsc::Receiver<Result<T>>,
        cancel: &AtomicBool,
        p: &Progress,
    ) -> Result<T> {
        loop {
            if p.cancel.load(Ordering::Relaxed) {
                cancel.store(true, Ordering::Relaxed);
            }
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(res) => return res,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => bail!("WPD 会话意外中断"),
            }
        }
    }

    pub(super) fn list(&mut self, path: &str, p: &Progress) -> Result<DirectoryEntries> {
        p.check()?;
        let cancel = Arc::new(AtomicBool::new(false));
        let (reply, rx) = mpsc::channel();
        self.send(Cmd::List {
            path: path.to_owned(),
            cancel: Arc::clone(&cancel),
            reply,
        })?;
        Self::wait_cancellable(&rx, &cancel, p)
    }

    pub(super) fn preview(&mut self, path: &str, p: &Progress) -> Result<super::Entries> {
        p.check()?;
        let cancel = Arc::new(AtomicBool::new(false));
        let (reply, rx) = mpsc::channel();
        self.send(Cmd::Preview {
            path: path.to_owned(),
            cancel: Arc::clone(&cancel),
            reply,
        })?;
        Self::wait_cancellable(&rx, &cancel, p)
    }

    pub(super) fn stat(&mut self, path: &str) -> Result<Option<Stamp>> {
        let (reply, rx) = mpsc::channel();
        self.send(Cmd::Stat {
            path: path.to_owned(),
            reply,
        })?;
        rx.recv().map_err(|_| anyhow!("WPD 会话意外中断"))?
    }

    pub(super) fn download(&mut self, path: &str, dst: &mut dyn Write, p: &Progress) -> Result<()> {
        p.check()?;
        // Keep COM on its owning thread. Bound queued data to two chunks.
        let (chunks, data) = mpsc::sync_channel(2);
        let (reply, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        self.send(Cmd::Download {
            path: path.to_owned(),
            cancel: Arc::clone(&cancel),
            chunks,
            reply,
        })?;
        loop {
            if p.cancel.load(Ordering::Relaxed) {
                cancel.store(true, Ordering::Relaxed);
            }
            match data.recv_timeout(Duration::from_millis(50)) {
                Ok(chunk) => dst.write_all(&chunk)?,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        Self::wait_cancellable(&rx, &cancel, p)
    }

    pub(super) fn open(&mut self, path: &str, p: &Progress) -> Result<File> {
        p.check()?;
        let cancel = Arc::new(AtomicBool::new(false));
        let (reply, rx) = mpsc::channel();
        self.send(Cmd::Open {
            path: path.to_owned(),
            cancel: Arc::clone(&cancel),
            reply,
        })?;
        Self::wait_cancellable(&rx, &cancel, p)
    }

    pub(super) fn upload(
        &mut self,
        path: &str,
        src: &mut dyn Read,
        stamp: &Stamp,
        p: &Progress,
        counter: &AtomicU64,
    ) -> Result<(u64, Digest)> {
        let cancel = Arc::new(AtomicBool::new(false));
        let (chunk_tx, chunk_rx) = mpsc::sync_channel::<Result<Vec<u8>, String>>(4);
        let (reply, rx) = mpsc::channel();
        self.send(Cmd::Upload {
            path: path.to_owned(),
            size: stamp.size,
            modified: stamp.modified,
            chunks: chunk_rx,
            cancel: Arc::clone(&cancel),
            reply,
        })?;

        let mut hasher = XxHash3_128::new();
        let mut buf = vec![0u8; IO_BUF];
        let mut read_err: Option<anyhow::Error> = None;
        let mut total_read = 0u64;
        loop {
            if let Err(e) = p.check() {
                cancel.store(true, Ordering::Relaxed);
                read_err = Some(e);
                break;
            }
            match src.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    total_read = total_read.saturating_add(n as u64);
                    if total_read > stamp.size {
                        cancel.store(true, Ordering::Relaxed);
                        let msg = format!("上传源文件大小已增长（预期 {} 字节）", stamp.size);
                        let _ = chunk_tx.try_send(Err(msg.clone()));
                        read_err = Some(anyhow::anyhow!(msg));
                        break;
                    }
                    let slice = &buf[..n];
                    hasher.write(slice);
                    counter.fetch_add(n as u64, Ordering::Relaxed);
                    let mut pending = Ok(slice.to_vec());
                    let mut disconnected = false;
                    loop {
                        match chunk_tx.try_send(pending) {
                            Ok(()) => break,
                            Err(mpsc::TrySendError::Full(val)) => {
                                if let Err(e) = p.check() {
                                    cancel.store(true, Ordering::Relaxed);
                                    read_err = Some(e);
                                    disconnected = true;
                                    break;
                                }
                                pending = val;
                                thread::sleep(Duration::from_millis(10));
                            }
                            Err(mpsc::TrySendError::Disconnected(_)) => {
                                disconnected = true;
                                break;
                            }
                        }
                    }
                    if disconnected {
                        break;
                    }
                }
                Err(e) => {
                    cancel.store(true, Ordering::Relaxed);
                    let msg = format!("读取源文件失败：{e}");
                    let _ = chunk_tx.try_send(Err(msg));
                    read_err =
                        Some(anyhow::Error::from(e).context(crate::engine::transfer::SourceRead));
                    break;
                }
            }
        }
        drop(chunk_tx);
        let result = Self::wait_cancellable(&rx, &cancel, p);
        let sent = match (result, read_err) {
            (Err(e), _) if e.is::<super::StageOccupied>() => return Err(e),
            (_, Some(e)) => return Err(e),
            (result, None) => result?,
        };
        Ok((sent, hasher.finish_128().to_le_bytes()))
    }

    pub(super) fn create_dir(&mut self, path: &str) -> Result<()> {
        let (reply, rx) = mpsc::channel();
        self.send(Cmd::CreateDir {
            path: path.to_owned(),
            reply,
        })?;
        rx.recv().map_err(|_| anyhow!("WPD 会话意外中断"))?
    }

    pub(super) fn remove_file(&mut self, path: &str) -> Result<()> {
        let (reply, rx) = mpsc::channel();
        self.send(Cmd::RemoveFile {
            path: path.to_owned(),
            reply,
        })?;
        rx.recv().map_err(|_| anyhow!("WPD 会话意外中断"))?
    }

    pub(super) fn remove_dir(&mut self, path: &str) -> Result<()> {
        let (reply, rx) = mpsc::channel();
        self.send(Cmd::RemoveDir {
            path: path.to_owned(),
            reply,
        })?;
        rx.recv().map_err(|_| anyhow!("WPD 会话意外中断"))?
    }

    pub(super) fn rename(&mut self, from: &str, to: &str) -> Result<()> {
        let (reply, rx) = mpsc::channel();
        self.send(Cmd::Rename {
            from: from.to_owned(),
            to: to.to_owned(),
            reply,
        })?;
        rx.recv().map_err(|_| anyhow!("WPD 会话意外中断"))?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filetime_roundtrip_utc() {
        let delta = Duration::new(1_700_000_000, 123_456_700);
        for t in [UNIX_EPOCH - delta, UNIX_EPOCH, UNIX_EPOCH + delta] {
            let ft = system_time_to_filetime(t).unwrap();
            assert_eq!(filetime_to_system_time(ft), t);
        }
    }
}
