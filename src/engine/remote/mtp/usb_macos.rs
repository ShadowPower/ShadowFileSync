//! Pure-Rust macOS USB bulk transport over Apple's built-in `IOKit.framework`.
//!
//! Zero external dependencies: links only Apple's system `IOKit` and
//! `CoreFoundation` frameworks (no `libmtp`, no `libusb`, no Homebrew).
//! Plugs directly into `ptp::Session` via the `UsbBulk` trait.

use super::ptp::UsbBulk;
use anyhow::{Context, Result, bail};
use std::{
    ffi::{CStr, c_char, c_void},
    ptr,
    sync::atomic::{AtomicBool, Ordering::Relaxed},
    time::{Duration, Instant},
};

type CFTypeRef = *const c_void;
type CFAllocatorRef = *const c_void;
type CFStringRef = *const c_void;
type CFNumberRef = *const c_void;
type CFMutableDictionaryRef = *mut c_void;
type CFUUIDRef = *const c_void;

type KernReturn = i32;
type IOReturn = i32;
type MachPort = u32;
type IOObject = u32;
type IOIterator = u32;
type IOService = u32;

const KERN_SUCCESS: KernReturn = 0;
const K_IO_RETURN_SUCCESS: IOReturn = 0;
const K_IO_RETURN_EXCLUSIVE_ACCESS: IOReturn = 0xE000_02C5_u32 as i32;
const K_IO_USB_TRANSACTION_TIMEOUT: IOReturn = 0xE000_4051_u32 as i32;
const K_IO_MASTER_PORT_DEFAULT: MachPort = 0;

const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
const K_CF_NUMBER_SINT64_TYPE: isize = 4;

const K_IO_USB_FIND_INTERFACE_DONT_CARE: u16 = 0xFFFF;
const K_USB_OUT: u8 = 0;
const K_USB_IN: u8 = 1;
const K_USB_BULK: u8 = 2;
const K_USB_INTERRUPT: u8 = 3;

const MAX_BULK_CHUNK: usize = 64 * 1024;

#[repr(C)]
#[derive(Clone, Copy)]
struct CFUUIDBytes {
    b: [u8; 16],
}

#[repr(C)]
struct IOUSBFindInterfaceRequest {
    b_interface_class: u16,
    b_interface_sub_class: u16,
    b_interface_protocol: u16,
    b_alternate_setting: u16,
}

#[repr(C)]
struct IOUSBDevRequestTO {
    bm_request_type: u8,
    b_request: u8,
    w_value: u16,
    w_index: u16,
    w_length: u16,
    p_data: *mut c_void,
    w_len_done: u32,
    no_data_timeout: u32,
    completion_timeout: u32,
}

/// Minimal `IUNKNOWN_C_GUTS` prefix shared by `IOCFPlugInInterface`.
#[repr(C)]
struct IOCFPlugInInterface {
    _reserved: *mut c_void,
    query_interface:
        unsafe extern "C" fn(this: *mut c_void, iid: CFUUIDBytes, ppv: *mut *mut c_void) -> i32,
    _add_ref: unsafe extern "C" fn(this: *mut c_void) -> u32,
    release: unsafe extern "C" fn(this: *mut c_void) -> u32,
}

/// `IOUSBDeviceStruct187` vtable prefix (stable since macOS 10.2).
#[repr(C)]
struct IOUSBDeviceInterface187 {
    _reserved: *mut c_void,
    _query_interface: *const c_void,
    _add_ref: *const c_void,
    release: unsafe extern "C" fn(this: *mut c_void) -> u32,
    _create_device_async_event_source: *const c_void,
    _get_device_async_event_source: *const c_void,
    _create_device_async_port: *const c_void,
    _get_device_async_port: *const c_void,
    usb_device_open: unsafe extern "C" fn(this: *mut c_void) -> IOReturn,
    usb_device_close: unsafe extern "C" fn(this: *mut c_void) -> IOReturn,
    _get_device_class: *const c_void,
    _get_device_sub_class: *const c_void,
    _get_device_protocol: *const c_void,
    _get_device_vendor: *const c_void,
    _get_device_product: *const c_void,
    _get_device_release_number: *const c_void,
    _get_device_address: *const c_void,
    _get_device_bus_power_available: *const c_void,
    _get_device_speed: *const c_void,
    _get_number_of_configurations: *const c_void,
    _get_location_id: *const c_void,
    _get_configuration_descriptor_ptr: *const c_void,
    _get_configuration: *const c_void,
    _set_configuration: *const c_void,
    _get_bus_frame_number: *const c_void,
    _reset_device: *const c_void,
    _device_request: *const c_void,
    _device_request_async: *const c_void,
    create_interface_iterator: unsafe extern "C" fn(
        this: *mut c_void,
        req: *mut IOUSBFindInterfaceRequest,
        iter: *mut IOIterator,
    ) -> IOReturn,
    _usb_device_open_seize: *const c_void,
    device_request_to:
        unsafe extern "C" fn(this: *mut c_void, req: *mut IOUSBDevRequestTO) -> IOReturn,
}

/// `IOUSBInterfaceStruct190` vtable prefix (stable since macOS 10.2).
#[repr(C)]
struct IOUSBInterfaceInterface190 {
    _reserved: *mut c_void,
    _query_interface: *const c_void,
    _add_ref: *const c_void,
    release: unsafe extern "C" fn(this: *mut c_void) -> u32,
    _create_interface_async_event_source: *const c_void,
    _get_interface_async_event_source: *const c_void,
    _create_interface_async_port: *const c_void,
    _get_interface_async_port: *const c_void,
    usb_interface_open: unsafe extern "C" fn(this: *mut c_void) -> IOReturn,
    usb_interface_close: unsafe extern "C" fn(this: *mut c_void) -> IOReturn,
    get_interface_class: unsafe extern "C" fn(this: *mut c_void, cls: *mut u8) -> IOReturn,
    get_interface_sub_class: unsafe extern "C" fn(this: *mut c_void, sub: *mut u8) -> IOReturn,
    get_interface_protocol: unsafe extern "C" fn(this: *mut c_void, proto: *mut u8) -> IOReturn,
    _get_device_vendor: *const c_void,
    _get_device_product: *const c_void,
    _get_device_release_number: *const c_void,
    _get_configuration_value: *const c_void,
    get_interface_number: unsafe extern "C" fn(this: *mut c_void, num: *mut u8) -> IOReturn,
    _get_alternate_setting: *const c_void,
    get_num_endpoints: unsafe extern "C" fn(this: *mut c_void, num: *mut u8) -> IOReturn,
    _get_location_id: *const c_void,
    _get_device: *const c_void,
    _set_alternate_interface: *const c_void,
    _get_bus_frame_number: *const c_void,
    _control_request: *const c_void,
    _control_request_async: *const c_void,
    get_pipe_properties: unsafe extern "C" fn(
        this: *mut c_void,
        pipe_ref: u8,
        direction: *mut u8,
        number: *mut u8,
        transfer_type: *mut u8,
        max_packet_size: *mut u16,
        interval: *mut u8,
    ) -> IOReturn,
    _get_pipe_status: *const c_void,
    abort_pipe: unsafe extern "C" fn(this: *mut c_void, pipe_ref: u8) -> IOReturn,
    _reset_pipe: *const c_void,
    _clear_pipe_stall: *const c_void,
    _read_pipe: *const c_void,
    _write_pipe: *const c_void,
    _read_pipe_async: *const c_void,
    _write_pipe_async: *const c_void,
    _read_isoch_pipe_async: *const c_void,
    _write_isoch_pipe_async: *const c_void,
    control_request_to: unsafe extern "C" fn(
        this: *mut c_void,
        pipe_ref: u8,
        req: *mut IOUSBDevRequestTO,
    ) -> IOReturn,
    _control_request_async_to: *const c_void,
    read_pipe_to: unsafe extern "C" fn(
        this: *mut c_void,
        pipe_ref: u8,
        buf: *mut c_void,
        size: *mut u32,
        no_data_timeout: u32,
        completion_timeout: u32,
    ) -> IOReturn,
    write_pipe_to: unsafe extern "C" fn(
        this: *mut c_void,
        pipe_ref: u8,
        buf: *mut c_void,
        size: u32,
        no_data_timeout: u32,
        completion_timeout: u32,
    ) -> IOReturn,
    _read_pipe_async_to: *const c_void,
    _write_pipe_async_to: *const c_void,
    _get_interface_string_index: *const c_void,
    _usb_interface_open_seize: *const c_void,
    clear_pipe_stall_both_ends: unsafe extern "C" fn(this: *mut c_void, pipe_ref: u8) -> IOReturn,
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(cf: CFTypeRef);
    fn CFGetTypeID(cf: CFTypeRef) -> usize;
    fn CFStringGetTypeID() -> usize;
    fn CFNumberGetTypeID() -> usize;
    fn CFStringCreateWithCString(
        alloc: CFAllocatorRef,
        c_str: *const c_char,
        encoding: u32,
    ) -> CFStringRef;
    fn CFStringGetCString(
        the_string: CFStringRef,
        buffer: *mut c_char,
        buffer_size: isize,
        encoding: u32,
    ) -> u8;
    fn CFNumberGetValue(number: CFNumberRef, the_type: isize, value_ptr: *mut c_void) -> u8;
    fn CFUUIDGetConstantUUIDWithBytes(
        alloc: CFAllocatorRef,
        b0: u8,
        b1: u8,
        b2: u8,
        b3: u8,
        b4: u8,
        b5: u8,
        b6: u8,
        b7: u8,
        b8: u8,
        b9: u8,
        b10: u8,
        b11: u8,
        b12: u8,
        b13: u8,
        b14: u8,
        b15: u8,
    ) -> CFUUIDRef;
    fn CFUUIDGetUUIDBytes(uuid: CFUUIDRef) -> CFUUIDBytes;
}

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOServiceMatching(name: *const c_char) -> CFMutableDictionaryRef;
    fn IOServiceGetMatchingServices(
        main_port: MachPort,
        matching: CFMutableDictionaryRef,
        existing: *mut IOIterator,
    ) -> KernReturn;
    fn IOIteratorNext(iterator: IOIterator) -> IOObject;
    fn IOObjectRelease(object: IOObject) -> KernReturn;
    fn IORegistryEntryCreateCFProperty(
        entry: IOObject,
        key: CFStringRef,
        allocator: CFAllocatorRef,
        options: u32,
    ) -> CFTypeRef;
    fn IOCreatePlugInInterfaceForService(
        service: IOService,
        plugin_type: CFUUIDRef,
        interface_type: CFUUIDRef,
        the_interface: *mut *mut *mut IOCFPlugInInterface,
        the_score: *mut i32,
    ) -> KernReturn;
}

fn uuid_ref(bytes: [u8; 16]) -> CFUUIDRef {
    unsafe {
        CFUUIDGetConstantUUIDWithBytes(
            ptr::null(),
            bytes[0],
            bytes[1],
            bytes[2],
            bytes[3],
            bytes[4],
            bytes[5],
            bytes[6],
            bytes[7],
            bytes[8],
            bytes[9],
            bytes[10],
            bytes[11],
            bytes[12],
            bytes[13],
            bytes[14],
            bytes[15],
        )
    }
}

const UUID_CF_PLUGIN_INTERFACE: [u8; 16] = [
    0xC2, 0x44, 0xE8, 0x58, 0x10, 0x9C, 0x11, 0xD4, 0x91, 0xD4, 0x00, 0x50, 0xE4, 0xC6, 0x42, 0x6F,
];
const UUID_USB_DEVICE_USER_CLIENT: [u8; 16] = [
    0x9D, 0xC7, 0xB7, 0x80, 0x9E, 0xC0, 0x11, 0xD4, 0xA5, 0x4F, 0x00, 0x0A, 0x27, 0x05, 0x28, 0x61,
];
const UUID_USB_INTERFACE_USER_CLIENT: [u8; 16] = [
    0x2D, 0x97, 0x86, 0xC6, 0x9E, 0xF3, 0x11, 0xD4, 0xAD, 0x51, 0x00, 0x0A, 0x27, 0x05, 0x28, 0x61,
];
const UUID_USB_DEVICE_INTERFACE_187: [u8; 16] = [
    0x3C, 0x9E, 0xE1, 0xEB, 0x24, 0x02, 0x11, 0xB2, 0x8E, 0x7E, 0x00, 0x0A, 0x27, 0x80, 0x1E, 0x86,
];
const UUID_USB_INTERFACE_INTERFACE_190: [u8; 16] = [
    0x8F, 0xDB, 0x84, 0x55, 0x74, 0xA6, 0x11, 0xD6, 0x97, 0xB1, 0x00, 0x30, 0x65, 0xD3, 0x60, 0x8E,
];

fn cf_str_prop(entry: IOObject, key: &CStr) -> String {
    unsafe {
        let cf_key =
            CFStringCreateWithCString(ptr::null(), key.as_ptr(), K_CF_STRING_ENCODING_UTF8);
        if cf_key.is_null() {
            return String::new();
        }
        let val = IORegistryEntryCreateCFProperty(entry, cf_key, ptr::null(), 0);
        CFRelease(cf_key);
        if val.is_null() {
            return String::new();
        }
        let out = if CFGetTypeID(val) == CFStringGetTypeID() {
            let mut buf = [0u8; 256];
            if CFStringGetCString(
                val,
                buf.as_mut_ptr() as *mut c_char,
                buf.len() as isize,
                K_CF_STRING_ENCODING_UTF8,
            ) != 0
            {
                CStr::from_ptr(buf.as_ptr() as *const c_char)
                    .to_string_lossy()
                    .trim()
                    .to_owned()
            } else {
                String::new()
            }
        } else {
            String::new()
        };
        CFRelease(val);
        out
    }
}

fn cf_u32_prop(entry: IOObject, key: &CStr) -> Option<u32> {
    unsafe {
        let cf_key =
            CFStringCreateWithCString(ptr::null(), key.as_ptr(), K_CF_STRING_ENCODING_UTF8);
        if cf_key.is_null() {
            return None;
        }
        let val = IORegistryEntryCreateCFProperty(entry, cf_key, ptr::null(), 0);
        CFRelease(cf_key);
        if val.is_null() {
            return None;
        }
        let out = if CFGetTypeID(val) == CFNumberGetTypeID() {
            let mut num: i64 = 0;
            if CFNumberGetValue(
                val,
                K_CF_NUMBER_SINT64_TYPE,
                &mut num as *mut i64 as *mut c_void,
            ) != 0
            {
                // IOKit encodes 32-bit locationID as kCFNumberSInt32Type, which
                // sign-extends values >= 0x8000_0000 when read as SInt64.
                (i64::from(i32::MIN)..=i64::from(u32::MAX))
                    .contains(&num)
                    .then_some(num as u32)
            } else {
                None
            }
        } else {
            None
        };
        CFRelease(val);
        out
    }
}

unsafe fn query_device_interface(service: IOService) -> Option<*mut *mut IOUSBDeviceInterface187> {
    let mut plugin: *mut *mut IOCFPlugInInterface = ptr::null_mut();
    let mut score: i32 = 0;
    let kr = unsafe {
        IOCreatePlugInInterfaceForService(
            service,
            uuid_ref(UUID_USB_DEVICE_USER_CLIENT),
            uuid_ref(UUID_CF_PLUGIN_INTERFACE),
            &mut plugin,
            &mut score,
        )
    };
    if kr != KERN_SUCCESS || plugin.is_null() {
        return None;
    }
    let mut dev: *mut c_void = ptr::null_mut();
    let iid = unsafe { CFUUIDGetUUIDBytes(uuid_ref(UUID_USB_DEVICE_INTERFACE_187)) };
    let res = unsafe { ((**plugin).query_interface)(plugin as *mut c_void, iid, &mut dev) };
    unsafe { ((**plugin).release)(plugin as *mut c_void) };
    if res != 0 || dev.is_null() {
        return None;
    }
    Some(dev as *mut *mut IOUSBDeviceInterface187)
}

unsafe fn query_usb_interface(service: IOService) -> Option<*mut *mut IOUSBInterfaceInterface190> {
    let mut plugin: *mut *mut IOCFPlugInInterface = ptr::null_mut();
    let mut score: i32 = 0;
    let kr = unsafe {
        IOCreatePlugInInterfaceForService(
            service,
            uuid_ref(UUID_USB_INTERFACE_USER_CLIENT),
            uuid_ref(UUID_CF_PLUGIN_INTERFACE),
            &mut plugin,
            &mut score,
        )
    };
    if kr != KERN_SUCCESS || plugin.is_null() {
        return None;
    }
    let mut intf: *mut c_void = ptr::null_mut();
    let iid = unsafe { CFUUIDGetUUIDBytes(uuid_ref(UUID_USB_INTERFACE_INTERFACE_190)) };
    let res = unsafe { ((**plugin).query_interface)(plugin as *mut c_void, iid, &mut intf) };
    unsafe { ((**plugin).release)(plugin as *mut c_void) };
    if res != 0 || intf.is_null() {
        return None;
    }
    Some(intf as *mut *mut IOUSBInterfaceInterface190)
}

unsafe fn probe_ms_os_mtp_ifaces(dev: *mut *mut IOUSBDeviceInterface187) -> Option<Vec<u8>> {
    // IOKit requires USBDeviceOpen before DeviceRequestTO on most macOS versions.
    let opened = unsafe { ((**dev).usb_device_open)(dev as *mut c_void) } == K_IO_RETURN_SUCCESS;
    let result = (|| {
        let mut buf = [0u8; 64];
        let mut req = IOUSBDevRequestTO {
            bm_request_type: 0x80,
            b_request: 0x06,
            w_value: 0x03EE,
            w_index: 0,
            w_length: buf.len() as u16,
            p_data: buf.as_mut_ptr() as *mut c_void,
            w_len_done: 0,
            no_data_timeout: 500,
            completion_timeout: 500,
        };
        let kr = unsafe { ((**dev).device_request_to)(dev as *mut c_void, &mut req) };
        if kr != K_IO_RETURN_SUCCESS || req.w_len_done < 18 || buf[1] != 0x03 {
            return None;
        }
        let msft100: [u8; 14] = [
            b'M', 0, b'S', 0, b'F', 0, b'T', 0, b'1', 0, b'0', 0, b'0', 0,
        ];
        if buf[2..16] != msft100 {
            return None;
        }
        let vendor_code = buf[16];
        let mut compat = [0u8; 256];
        let mut compat_req = IOUSBDevRequestTO {
            bm_request_type: 0xC0,
            b_request: vendor_code,
            w_value: 0,
            w_index: 0x0004,
            w_length: compat.len() as u16,
            p_data: compat.as_mut_ptr() as *mut c_void,
            w_len_done: 0,
            no_data_timeout: 500,
            completion_timeout: 500,
        };
        let kr2 = unsafe { ((**dev).device_request_to)(dev as *mut c_void, &mut compat_req) };
        if kr2 != K_IO_RETURN_SUCCESS || compat_req.w_len_done < 40 {
            return None;
        }
        let got = (compat_req.w_len_done as usize).min(compat.len());
        let count = usize::from(compat[8]);
        let ifaces: Vec<u8> = compat[16..got]
            .as_chunks::<24>()
            .0
            .iter()
            .take(count)
            .filter(|sec| sec[2..6] == *b"MTP\0")
            .map(|sec| sec[0])
            .collect();
        (!ifaces.is_empty()).then_some(ifaces)
    })();
    if opened {
        unsafe { ((**dev).usb_device_close)(dev as *mut c_void) };
    }
    result
}

#[derive(Clone, Debug)]
pub(super) struct MacUsbCandidate {
    pub location_id: u32,
    pub vendor_id: u16,
    pub product_id: u16,
    pub product: String,
    pub serial: String,
    pub needs_os_desc_probe: bool,
}

fn find_matching_services() -> IOIterator {
    for class_name in [c"IOUSBHostDevice", c"IOUSBDevice"] {
        let matching = unsafe { IOServiceMatching(class_name.as_ptr()) };
        if matching.is_null() {
            continue;
        }
        let mut iter: IOIterator = 0;
        let kr =
            unsafe { IOServiceGetMatchingServices(K_IO_MASTER_PORT_DEFAULT, matching, &mut iter) };
        if kr == KERN_SUCCESS && iter != 0 {
            return iter;
        }
    }
    0
}

fn inspect_device_for_mtp(service: IOService) -> Option<bool> {
    let dev = unsafe { query_device_interface(service) }?;
    let mut req = IOUSBFindInterfaceRequest {
        b_interface_class: K_IO_USB_FIND_INTERFACE_DONT_CARE,
        b_interface_sub_class: K_IO_USB_FIND_INTERFACE_DONT_CARE,
        b_interface_protocol: K_IO_USB_FIND_INTERFACE_DONT_CARE,
        b_alternate_setting: K_IO_USB_FIND_INTERFACE_DONT_CARE,
    };
    let mut if_iter: IOIterator = 0;
    let kr =
        unsafe { ((**dev).create_interface_iterator)(dev as *mut c_void, &mut req, &mut if_iter) };
    let mut result = None;
    if kr == K_IO_RETURN_SUCCESS && if_iter != 0 {
        loop {
            let if_service = unsafe { IOIteratorNext(if_iter) };
            if if_service == 0 {
                break;
            }
            if let Some(intf) = unsafe { query_usb_interface(if_service) } {
                let mut cls = 0u8;
                let mut sub = 0u8;
                let mut proto = 0u8;
                unsafe {
                    let _ = ((**intf).get_interface_class)(intf as *mut c_void, &mut cls);
                    let _ = ((**intf).get_interface_sub_class)(intf as *mut c_void, &mut sub);
                    let _ = ((**intf).get_interface_protocol)(intf as *mut c_void, &mut proto);
                    ((**intf).release)(intf as *mut c_void);
                }
                if cls == 0x06 && sub == 0x01 && proto == 0x01 {
                    result = Some(false);
                    unsafe { IOObjectRelease(if_service) };
                    break;
                }
                if cls == 0xFF && sub != 0x42 && result.is_none() {
                    result = Some(true);
                }
            }
            unsafe { IOObjectRelease(if_service) };
        }
        unsafe { IOObjectRelease(if_iter) };
    }
    unsafe { ((**dev).release)(dev as *mut c_void) };
    result
}

pub(super) fn discover_candidates() -> Vec<MacUsbCandidate> {
    let iter = find_matching_services();
    if iter == 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    loop {
        let service = unsafe { IOIteratorNext(iter) };
        if service == 0 {
            break;
        }
        let location_id = cf_u32_prop(service, c"locationID").unwrap_or(0);
        let vendor_id = cf_u32_prop(service, c"idVendor").unwrap_or(0) as u16;
        let product_id = cf_u32_prop(service, c"idProduct").unwrap_or(0) as u16;
        if location_id != 0
            && vendor_id != 0
            && let Some(needs_os_desc_probe) = inspect_device_for_mtp(service)
        {
            let product = cf_str_prop(service, c"USB Product Name");
            let serial = cf_str_prop(service, c"USB Serial Number");
            out.push(MacUsbCandidate {
                location_id,
                vendor_id,
                product_id,
                product,
                serial,
                needs_os_desc_probe,
            });
        }
        unsafe { IOObjectRelease(service) };
    }
    unsafe { IOObjectRelease(iter) };
    out.sort_by_key(|c| c.location_id);
    out
}

pub(super) struct MacUsb {
    intf: *mut *mut IOUSBInterfaceInterface190,
    interface_num: u8,
    pipe_in: u8,
    pipe_out: u8,
    max_packet: usize,
    vendor_id: u16,
    product_id: u16,
}

// SAFETY: `IOUSBInterfaceInterface190` is owned exclusively by `MacUsb` and
// accessed only through `&mut self` (serialized by `Remote`'s MTP connection lock).
unsafe impl Send for MacUsb {}

impl Drop for MacUsb {
    fn drop(&mut self) {
        if !self.intf.is_null() {
            unsafe {
                let _ = ((**self.intf).usb_interface_close)(self.intf as *mut c_void);
                ((**self.intf).release)(self.intf as *mut c_void);
            }
            self.intf = ptr::null_mut();
        }
    }
}

impl MacUsb {
    pub(super) fn open(cand: &MacUsbCandidate) -> Result<Option<Self>> {
        let iter = find_matching_services();
        if iter == 0 {
            return Ok(None);
        }
        let mut target_service: IOService = 0;
        loop {
            let service = unsafe { IOIteratorNext(iter) };
            if service == 0 {
                break;
            }
            let loc = cf_u32_prop(service, c"locationID").unwrap_or(0);
            if loc == cand.location_id {
                target_service = service;
                break;
            }
            unsafe { IOObjectRelease(service) };
        }
        unsafe { IOObjectRelease(iter) };
        if target_service == 0 {
            return Ok(None);
        }

        let dev = unsafe { query_device_interface(target_service) };
        unsafe { IOObjectRelease(target_service) };
        let Some(dev) = dev else {
            return Ok(None);
        };

        let mtp_vendor_ifaces = if cand.needs_os_desc_probe {
            match unsafe { probe_ms_os_mtp_ifaces(dev) } {
                Some(v) => v,
                None => {
                    unsafe { ((**dev).release)(dev as *mut c_void) };
                    return Ok(None);
                }
            }
        } else {
            Vec::new()
        };

        let mut req = IOUSBFindInterfaceRequest {
            b_interface_class: K_IO_USB_FIND_INTERFACE_DONT_CARE,
            b_interface_sub_class: K_IO_USB_FIND_INTERFACE_DONT_CARE,
            b_interface_protocol: K_IO_USB_FIND_INTERFACE_DONT_CARE,
            b_alternate_setting: K_IO_USB_FIND_INTERFACE_DONT_CARE,
        };
        let mut if_iter: IOIterator = 0;
        let kr = unsafe {
            ((**dev).create_interface_iterator)(dev as *mut c_void, &mut req, &mut if_iter)
        };
        unsafe { ((**dev).release)(dev as *mut c_void) };
        if kr != K_IO_RETURN_SUCCESS || if_iter == 0 {
            return Ok(None);
        }

        let mut open_err: Option<anyhow::Error> = None;
        let mut opened: Option<Self> = None;
        loop {
            let if_service = unsafe { IOIteratorNext(if_iter) };
            if if_service == 0 {
                break;
            }
            let intf = unsafe { query_usb_interface(if_service) };
            unsafe { IOObjectRelease(if_service) };
            let Some(intf) = intf else {
                continue;
            };
            let mut cls = 0u8;
            let mut sub = 0u8;
            let mut proto = 0u8;
            let mut if_num = 0u8;
            unsafe {
                let _ = ((**intf).get_interface_class)(intf as *mut c_void, &mut cls);
                let _ = ((**intf).get_interface_sub_class)(intf as *mut c_void, &mut sub);
                let _ = ((**intf).get_interface_protocol)(intf as *mut c_void, &mut proto);
                let _ = ((**intf).get_interface_number)(intf as *mut c_void, &mut if_num);
            }
            let is_mtp_if = (cls == 0x06 && sub == 0x01 && proto == 0x01)
                || (cand.needs_os_desc_probe
                    && cls == 0xFF
                    && sub != 0x42
                    && mtp_vendor_ifaces.contains(&if_num));
            if !is_mtp_if {
                unsafe { ((**intf).release)(intf as *mut c_void) };
                continue;
            }

            let open_kr = unsafe { ((**intf).usb_interface_open)(intf as *mut c_void) };
            if open_kr != K_IO_RETURN_SUCCESS {
                unsafe { ((**intf).release)(intf as *mut c_void) };
                if open_kr == K_IO_RETURN_EXCLUSIVE_ACCESS {
                    open_err = Some(anyhow::anyhow!(
                        "MTP USB 接口被 macOS 系统进程占用（常见为 PTPCamera / 图像捕捉 / Android File Transfer）。请先关闭相关应用或运行 `killall PTPCamera` 后重试"
                    ));
                } else {
                    open_err = Some(anyhow::anyhow!(
                        "打开 macOS IOKit USB 接口失败（IOReturn=0x{:08x}）",
                        open_kr as u32
                    ));
                }
                continue;
            }

            let mut num_eps = 0u8;
            let _ = unsafe { ((**intf).get_num_endpoints)(intf as *mut c_void, &mut num_eps) };
            let mut pipe_in = 0u8;
            let mut pipe_out = 0u8;
            let mut has_intr = false;
            let mut max_packet = 512usize;
            for pipe_ref in 1..=num_eps {
                let mut dir = 0u8;
                let mut num = 0u8;
                let mut xfer = 0u8;
                let mut mps = 0u16;
                let mut interval = 0u8;
                let pkr = unsafe {
                    ((**intf).get_pipe_properties)(
                        intf as *mut c_void,
                        pipe_ref,
                        &mut dir,
                        &mut num,
                        &mut xfer,
                        &mut mps,
                        &mut interval,
                    )
                };
                if pkr != K_IO_RETURN_SUCCESS {
                    continue;
                }
                if xfer == K_USB_BULK && dir == K_USB_IN && pipe_in == 0 {
                    pipe_in = pipe_ref;
                    if mps > 0 {
                        max_packet = mps as usize;
                    }
                } else if xfer == K_USB_BULK && dir == K_USB_OUT && pipe_out == 0 {
                    pipe_out = pipe_ref;
                    if mps > 0 {
                        max_packet = mps as usize;
                    }
                } else if xfer == K_USB_INTERRUPT && dir == K_USB_IN {
                    has_intr = true;
                }
            }
            if pipe_in != 0 && pipe_out != 0 && (has_intr || !cand.needs_os_desc_probe) {
                opened = Some(Self {
                    intf,
                    interface_num: if_num,
                    pipe_in,
                    pipe_out,
                    max_packet,
                    vendor_id: cand.vendor_id,
                    product_id: cand.product_id,
                });
                break;
            }
            unsafe {
                let _ = ((**intf).usb_interface_close)(intf as *mut c_void);
                ((**intf).release)(intf as *mut c_void);
            }
        }
        unsafe { IOObjectRelease(if_iter) };

        if let Some(usb) = opened {
            return Ok(Some(usb));
        }
        if let Some(err) = open_err {
            return Err(err);
        }
        Ok(None)
    }
}

impl UsbBulk for MacUsb {
    fn bulk_write(&mut self, data: &[u8], timeout_ms: u32) -> Result<usize> {
        self.bulk_write_cancellable(data, timeout_ms, None)
    }

    fn bulk_read(&mut self, buf: &mut [u8], timeout_ms: u32) -> Result<usize> {
        self.bulk_read_cancellable(buf, timeout_ms, None)
    }

    fn bulk_write_cancellable(
        &mut self,
        data: &[u8],
        timeout_ms: u32,
        cancel: Option<&AtomicBool>,
    ) -> Result<usize> {
        if cancel.is_some_and(|c| c.load(Relaxed)) {
            bail!("操作已取消");
        }
        if data.is_empty() {
            // IOKit WritePipeTO rejects a NULL buffer pointer with kIOReturnBadArgument
            // even for a 0-length ZLP; pass a valid stack pointer with size 0.
            let mut zlp = [0u8; 1];
            let kr = unsafe {
                ((**self.intf).write_pipe_to)(
                    self.intf as *mut c_void,
                    self.pipe_out,
                    zlp.as_mut_ptr() as *mut c_void,
                    0,
                    timeout_ms,
                    timeout_ms,
                )
            };
            if kr != K_IO_RETURN_SUCCESS {
                bail!("macOS USB 零长度包写入失败（IOReturn=0x{:08x}）", kr as u32);
            }
            return Ok(0);
        }
        let mut total = 0usize;
        while total < data.len() {
            if cancel.is_some_and(|c| c.load(Relaxed)) {
                bail!("操作已取消");
            }
            let chunk = &data[total..(total + MAX_BULK_CHUNK).min(data.len())];
            let kr = unsafe {
                ((**self.intf).write_pipe_to)(
                    self.intf as *mut c_void,
                    self.pipe_out,
                    chunk.as_ptr() as *mut c_void,
                    chunk.len() as u32,
                    timeout_ms,
                    timeout_ms,
                )
            };
            if kr == K_IO_USB_TRANSACTION_TIMEOUT {
                bail!("macOS USB 批量写入超时（{timeout_ms} ms）");
            }
            if kr != K_IO_RETURN_SUCCESS {
                bail!("macOS USB 批量写入失败（IOReturn=0x{:08x}）", kr as u32);
            }
            total += chunk.len();
        }
        Ok(total)
    }

    fn bulk_read_cancellable(
        &mut self,
        buf: &mut [u8],
        timeout_ms: u32,
        cancel: Option<&AtomicBool>,
    ) -> Result<usize> {
        let deadline = Instant::now() + Duration::from_millis(u64::from(timeout_ms));
        loop {
            if cancel.is_some_and(|c| c.load(Relaxed)) {
                bail!("操作已取消");
            }
            let rem_ms = deadline
                .saturating_duration_since(Instant::now())
                .as_millis()
                .min(u128::from(u32::MAX)) as u32;
            let slice_ms = if cancel.is_some() {
                rem_ms.clamp(1, 500)
            } else {
                rem_ms.max(1)
            };
            let mut len = buf.len().min(MAX_BULK_CHUNK) as u32;
            let kr = unsafe {
                ((**self.intf).read_pipe_to)(
                    self.intf as *mut c_void,
                    self.pipe_in,
                    buf.as_mut_ptr() as *mut c_void,
                    &mut len,
                    slice_ms,
                    slice_ms,
                )
            };
            if kr == K_IO_RETURN_SUCCESS {
                return Ok(len as usize);
            }
            if kr == K_IO_USB_TRANSACTION_TIMEOUT {
                if len > 0 {
                    return Ok(len as usize);
                }
                if cancel.is_some_and(|c| c.load(Relaxed)) {
                    bail!("操作已取消");
                }
                if Instant::now() < deadline && cancel.is_some() {
                    continue;
                }
                bail!("macOS USB 批量读取超时（{timeout_ms} ms）");
            }
            bail!("macOS USB 批量读取失败（IOReturn=0x{:08x}）", kr as u32);
        }
    }

    fn control_transfer(
        &mut self,
        request_type: u8,
        request: u8,
        value: u16,
        index: u16,
        data: &mut [u8],
        timeout_ms: u32,
    ) -> Result<usize> {
        let w_length = u16::try_from(data.len()).context("USB 控制传输数据过长")?;
        let mut dummy = 0u8;
        let ptr = if data.is_empty() {
            (&mut dummy as *mut u8).cast()
        } else {
            data.as_mut_ptr().cast()
        };
        let mut req = IOUSBDevRequestTO {
            bm_request_type: request_type,
            b_request: request,
            w_value: value,
            w_index: index,
            w_length,
            p_data: ptr,
            w_len_done: 0,
            no_data_timeout: timeout_ms,
            completion_timeout: timeout_ms,
        };
        let kr =
            unsafe { ((**self.intf).control_request_to)(self.intf as *mut c_void, 0, &mut req) };
        if kr != K_IO_RETURN_SUCCESS {
            bail!("macOS USB 控制传输失败（IOReturn=0x{:08x}）", kr as u32);
        }
        Ok(req.w_len_done as usize)
    }

    fn interface_number(&self) -> u16 {
        u16::from(self.interface_num)
    }

    fn usb_ids(&self) -> Option<(u16, u16)> {
        Some((self.vendor_id, self.product_id))
    }

    fn max_packet_size(&self) -> usize {
        self.max_packet
    }

    fn clear_halt(&mut self) {
        unsafe {
            let _ = ((**self.intf).abort_pipe)(self.intf as *mut c_void, self.pipe_in);
            let _ = ((**self.intf).abort_pipe)(self.intf as *mut c_void, self.pipe_out);
            let _ =
                ((**self.intf).clear_pipe_stall_both_ends)(self.intf as *mut c_void, self.pipe_in);
            let _ =
                ((**self.intf).clear_pipe_stall_both_ends)(self.intf as *mut c_void, self.pipe_out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn macos_iokit_abi_sizes() {
        let ptr = std::mem::size_of::<*const c_void>();
        assert_eq!(std::mem::size_of::<CFUUIDBytes>(), 16);
        assert_eq!(std::mem::size_of::<IOUSBFindInterfaceRequest>(), 8);
        assert_eq!(std::mem::size_of::<IOUSBDevRequestTO>(), 32);
        // Verify exact IOUSBDeviceStruct187 and IOUSBInterfaceStruct190 vtable slots
        // against Apple's <IOKit/usb/IOUSBLib.h>.
        assert_eq!(
            std::mem::offset_of!(IOUSBDeviceInterface187, create_interface_iterator),
            28 * ptr
        );
        assert_eq!(
            std::mem::offset_of!(IOUSBDeviceInterface187, device_request_to),
            30 * ptr
        );
        assert_eq!(
            std::mem::offset_of!(IOUSBInterfaceInterface190, get_pipe_properties),
            26 * ptr
        );
        assert_eq!(
            std::mem::offset_of!(IOUSBInterfaceInterface190, abort_pipe),
            28 * ptr
        );
        assert_eq!(
            std::mem::offset_of!(IOUSBInterfaceInterface190, control_request_to),
            37 * ptr
        );
        assert_eq!(
            std::mem::offset_of!(IOUSBInterfaceInterface190, read_pipe_to),
            39 * ptr
        );
        assert_eq!(
            std::mem::offset_of!(IOUSBInterfaceInterface190, write_pipe_to),
            40 * ptr
        );
        assert_eq!(
            std::mem::offset_of!(IOUSBInterfaceInterface190, clear_pipe_stall_both_ends),
            45 * ptr
        );
    }
}
