//! Reflect the same phase and counters in the shell as in the progress panel.
//! The shell is optional (e.g. Windows PE). A missing indicator never stops a job.
use super::*;

#[derive(Default, PartialEq, Eq, Clone, Copy)]
pub(super) enum Status {
    #[default]
    Idle,
    Busy,
    Running(u8),
    Paused(Option<u8>),
    Error,
}

impl Desktop {
    fn shell_status(&self) -> Status {
        let Some(w) = &self.work else {
            return Status::Idle;
        };
        let p = &w.progress;
        if p.file_issue().is_some() {
            return Status::Error;
        }
        let total = self.results.totals;
        let percent = (!w.live && p.phase() == engine::Phase::Transferring && total.count > 0)
            .then(|| {
                (meter::fraction(total, p.bytes.load(Relaxed), p.done.load(Relaxed)) * 100.).round()
                    as u8
            });
        if p.paused() || p.waiting.load(Relaxed) > 0 || p.offline.lock_ok().is_some() {
            return Status::Paused(percent);
        }
        if w.live && p.phase() == engine::Phase::Scanning {
            return Status::Idle;
        }
        percent.map_or(Status::Busy, Status::Running)
    }

    #[cfg(target_os = "macos")]
    pub(super) fn update_dock(&mut self) {
        use objc2_foundation::{MainThreadMarker, NSString};
        let state = self.shell_status();
        if state == self.indicator {
            return;
        }
        let Some(main) = MainThreadMarker::new() else {
            return;
        };
        let label = match state {
            Status::Idle => None,
            Status::Running(n) => Some(format!("{n}%")),
            Status::Paused(Some(n)) => Some(format!("Ⅱ {n}%")),
            Status::Paused(None) => Some("Ⅱ".into()),
            Status::Busy => Some("…".into()),
            Status::Error => Some("!".into()),
        };
        let tile = objc2_app_kit::NSApplication::sharedApplication(main).dockTile();
        tile.setBadgeLabel(label.as_deref().map(NSString::from_str).as_deref());
        self.indicator = state;
    }

    #[cfg(windows)]
    pub(super) fn init_window_icon(&mut self, ui: &Ui<'_>) {
        use cpui::raw_window_handle::{HasWindowHandle, RawWindowHandle};
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            GWLP_HINSTANCE, GetWindowLongPtrW, ICON_BIG, ICON_SMALL, LoadIconW, SendMessageW,
            WM_GETICON, WM_SETICON,
        };
        let Ok(RawWindowHandle::Win32(raw)) = ui.window_handle().map(|handle| handle.as_raw())
        else {
            return;
        };
        let slot = if ui.window() == cpui::Window::MAIN {
            &mut self.main_hwnd
        } else {
            &mut self.settings_hwnd
        };
        if *slot == Some(raw.hwnd.get()) {
            return;
        }
        *slot = Some(raw.hwnd.get());
        // winit sets ICON_SMALL only. Use the shared resource from build.rs
        // for Alt+Tab, falling back to the window's icon on builds without RC.
        // SAFETY: the UI owns this live HWND. LoadIconW returns a shared icon,
        // and the fallback icon remains owned by winit for the window lifetime.
        unsafe {
            let hwnd = raw.hwnd.get() as _;
            let instance = GetWindowLongPtrW(hwnd, GWLP_HINSTANCE);
            let mut icon = LoadIconW(instance as _, std::ptr::without_provenance(1)) as isize;
            if icon == 0 {
                icon = SendMessageW(hwnd, WM_GETICON, ICON_SMALL as usize, 0);
            }
            if icon != 0 {
                SendMessageW(hwnd, WM_SETICON, ICON_BIG as usize, icon);
            }
        }
    }
}

#[cfg(windows)]
mod win {
    use std::cell::RefCell;
    use winapi::um::shobjidl_core::ITaskbarList3;

    pub(super) struct CachedBar {
        pub(super) bar: *mut ITaskbarList3,
    }

    // Do not implement Drop with COM Release/CoUninitialize here: thread_local
    // destructors run during thread/DllMain teardown after the UI event loop
    // has torn down OLE/COM. Instead, `release_cached()` releases explicitly
    // before main-window close.
    thread_local! {
        pub(super) static BAR: RefCell<Option<CachedBar>> = const { RefCell::new(None) };
        pub(super) static RELEASED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }
}

#[cfg(windows)]
pub(super) fn release_cached() {
    win::RELEASED.with(|r| r.set(true));
    win::BAR.with(|cell| {
        if let Some(cached) = cell.borrow_mut().take() {
            // SAFETY: Explicitly released on the UI thread before main-window shutdown.
            unsafe {
                if !cached.bar.is_null() {
                    (*cached.bar).Release();
                }
                winapi::um::combaseapi::CoUninitialize();
            }
        }
    });
}

impl Desktop {
    #[cfg(windows)]
    pub(super) fn update_taskbar(&mut self) {
        use std::ptr::null_mut;
        use winapi::{
            Interface,
            shared::wtypesbase::CLSCTX_INPROC_SERVER,
            um::{
                combaseapi::{CoCreateInstance, CoInitializeEx, CoUninitialize},
                objbase::COINIT_APARTMENTTHREADED,
                shobjidl_core::*,
            },
        };
        if win::RELEASED.with(|r| r.get()) {
            return;
        }
        let state = if self.tray.request || self.tray.is_hidden() {
            Status::Idle
        } else {
            self.shell_status()
        };
        if state == self.indicator {
            return;
        }
        let Some(hwnd) = self.main_hwnd else {
            return;
        };
        let hwnd = hwnd as _;
        let (flags, percent) = match state {
            Status::Idle => (TBPF_NOPROGRESS, None),
            Status::Busy => (TBPF_INDETERMINATE, None),
            Status::Running(n) => (TBPF_NORMAL, Some(n)),
            Status::Paused(n) => (TBPF_PAUSED, n),
            Status::Error => (TBPF_ERROR, None),
        };
        let updated = win::BAR.with(|cell| {
            let mut slot = cell.borrow_mut();
            if slot.is_none() {
                // SAFETY: Initialize STA COM on this UI thread once and cache ITaskbarList3.
                unsafe {
                    let hr = CoInitializeEx(null_mut(), COINIT_APARTMENTTHREADED);
                    if hr < 0 {
                        return false;
                    }
                    let mut ptr = null_mut();
                    if CoCreateInstance(
                        &CLSID_TaskbarList,
                        null_mut(),
                        CLSCTX_INPROC_SERVER,
                        &ITaskbarList3::uuidof(),
                        &mut ptr,
                    ) >= 0
                        && !ptr.is_null()
                    {
                        let bar = ptr.cast::<ITaskbarList3>();
                        if (*bar).HrInit() >= 0 {
                            *slot = Some(win::CachedBar { bar });
                        } else {
                            (*bar).Release();
                            CoUninitialize();
                            return false;
                        }
                    } else {
                        CoUninitialize();
                        return false;
                    }
                }
            }
            if let Some(cached) = slot.as_ref() {
                // SAFETY: `cached.bar` is a valid initialized `ITaskbarList3` on the UI thread.
                unsafe {
                    let bar = &*cached.bar;
                    if let Some(value) = percent {
                        bar.SetProgressValue(hwnd, value.into(), 100);
                    }
                    bar.SetProgressState(hwnd, flags);
                }
                true
            } else {
                false
            }
        });
        if updated {
            self.indicator = state;
        }
    }
}
