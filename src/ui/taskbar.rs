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
    pub(super) fn cache_taskbar_hwnd(&mut self, ui: &Ui<'_>) {
        if self.main_hwnd.is_some() {
            return;
        }
        use cpui::raw_window_handle::{HasWindowHandle, RawWindowHandle};
        if let Ok(handle) = ui.window_handle()
            && let RawWindowHandle::Win32(raw) = handle.as_raw()
        {
            self.main_hwnd = Some(raw.hwnd.get());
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
    }
}

#[cfg(windows)]
pub(super) fn release_cached() {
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
        self.indicator = state;
        let hwnd = hwnd as _;
        let (flags, percent) = match state {
            Status::Idle => (TBPF_NOPROGRESS, None),
            Status::Busy => (TBPF_INDETERMINATE, None),
            Status::Running(n) => (TBPF_NORMAL, Some(n)),
            Status::Paused(n) => (TBPF_PAUSED, n),
            Status::Error => (TBPF_ERROR, None),
        };
        win::BAR.with(|cell| {
            let mut slot = cell.borrow_mut();
            if slot.is_none() {
                // SAFETY: Initialize STA COM on this UI thread once and cache ITaskbarList3.
                unsafe {
                    let hr = CoInitializeEx(null_mut(), COINIT_APARTMENTTHREADED);
                    if hr < 0 {
                        return;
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
                            return;
                        }
                    } else {
                        CoUninitialize();
                        return;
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
            }
        });
    }
}
