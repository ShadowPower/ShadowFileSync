//! Keep the machine awake during comparison and sync, including retries.
//! Never keep the display awake or hold an assertion while watching for changes.
#[cfg(windows)]
mod platform {
    use windows_sys::Win32::System::Power::*;
    // Execution state belongs to the calling thread.
    pub struct Activity(EXECUTION_STATE, std::marker::PhantomData<*mut ()>);
    pub fn begin() -> Activity {
        let old = unsafe { SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED) };
        if old == 0 {
            eprintln!("无法暂时阻止系统休眠");
        }
        Activity(old, std::marker::PhantomData)
    }
    impl Drop for Activity {
        fn drop(&mut self) {
            if self.0 != 0 {
                unsafe {
                    // Transient display and user activity flags must never
                    // turn into a persistent assertion when the job ends.
                    SetThreadExecutionState(if self.0 & ES_CONTINUOUS == 0 {
                        ES_CONTINUOUS
                    } else {
                        self.0
                    });
                }
            }
        }
    }
    #[test]
    fn nested_activity_restores_thread_state() {
        let outer = begin();
        assert_ne!(outer.0, 0);
        assert_ne!(begin().0 & ES_SYSTEM_REQUIRED, 0);
        let previous = outer.0;
        drop(outer);
        assert_eq!(
            begin().0,
            if previous & ES_CONTINUOUS == 0 {
                ES_CONTINUOUS
            } else {
                previous
            }
        );
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use objc2::{
        rc::{Retained, autoreleasepool},
        runtime::{NSObjectProtocol, ProtocolObject},
    };
    use objc2_foundation::{NSActivityOptions, NSProcessInfo, NSString};

    pub struct Activity(Retained<ProtocolObject<dyn NSObjectProtocol>>);
    pub fn begin() -> Activity {
        autoreleasepool(|_| {
            Activity(
                NSProcessInfo::processInfo().beginActivityWithOptions_reason(
                    NSActivityOptions::UserInitiated,
                    &NSString::from_str("ShadowFileSync file comparison and synchronization"),
                ),
            )
        })
    }
    impl Drop for Activity {
        fn drop(&mut self) {
            // SAFETY: This is the token returned by this process, ended exactly once.
            autoreleasepool(|_| unsafe { NSProcessInfo::processInfo().endActivity(&self.0) });
        }
    }
    #[test]
    fn activities_can_overlap_on_worker_thread() {
        std::thread::spawn(|| {
            let first = begin();
            let second = begin();
            drop(first);
            drop(second);
        })
        .join()
        .unwrap();
    }
}
pub(super) use platform::begin;
