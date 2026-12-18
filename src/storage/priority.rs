// Only run on disposable pool threads. A normal user may be unable to
// restore nice values, so never lower a caller or a shared Rayon worker.
pub(super) fn lower() {
    #[cfg(target_os = "linux")]
    {
        const IOPRIO_WHO_PROCESS: libc::c_int = 1;
        const IOPRIO_CLASS_IDLE: libc::c_int = 3 << 13;
        // SAFETY: Clear errno before calling getpriority because -1 is a valid
        // nice value; only check errno when getpriority returns -1.
        unsafe {
            *libc::__errno_location() = 0;
            let current = libc::getpriority(libc::PRIO_PROCESS, 0);
            let err = *libc::__errno_location();
            if err == 0 && current < 10 {
                libc::setpriority(libc::PRIO_PROCESS, 0, 10);
            }
            // IOPRIO_CLASS_IDLE for the current thread. Some schedulers ignore this.
            libc::syscall(
                libc::SYS_ioprio_set,
                IOPRIO_WHO_PROCESS,
                0,
                IOPRIO_CLASS_IDLE,
            );
        }
    }
    #[cfg(windows)]
    // SAFETY: Win32 thread priority API called for the current thread handle.
    unsafe {
        use windows_sys::Win32::System::Threading::*;
        SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN);
    }
    #[cfg(target_os = "macos")]
    // SAFETY: Standard macOS libpthread QoS setter for the calling thread.
    unsafe {
        unsafe extern "C" {
            fn pthread_set_qos_class_self_np(class: u32, relative: i32) -> i32;
        }
        const QOS_CLASS_BACKGROUND: u32 = 0x09;
        pthread_set_qos_class_self_np(QOS_CLASS_BACKGROUND, 0);
    }
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn priority_is_local_to_worker() {
    let nice = || unsafe { libc::getpriority(libc::PRIO_PROCESS, 0) };
    let before = nice();
    let worker = std::thread::spawn(move || {
        lower();
        nice()
    })
    .join()
    .unwrap();
    assert_eq!(worker, before.max(10));
    assert_eq!(nice(), before);
}
