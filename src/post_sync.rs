//! Post-sync commands are local desktop preferences or explicit CLI flags.
//! They never travel with a portable Job or become active on task import.
use crate::{
    engine::Progress,
    model::{PostSync, When},
};
use anyhow::{Context, Result, ensure};
use std::{
    process::{Command, Stdio},
    sync::atomic::Ordering::Relaxed,
    time::{Duration, Instant},
};

// A detached descendant may inherit stderr indefinitely. Drain available
// bytes on the waiting thread instead of leaving a blocking reader behind.
fn wait_with_stderr(child: &mut std::process::Child, p: &Progress) -> Result<()> {
    use std::io::{ErrorKind, Read};
    const MAX_STDERR: usize = 64 * 1024;
    let mut pipe = child.stderr.take().context("无法读取程序错误输出")?;
    #[cfg(unix)]
    {
        use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
        fcntl_setfl(&pipe, fcntl_getfl(&pipe)? | OFlags::NONBLOCK)?;
    }
    let mut stderr = Vec::new();
    let mut buf = [0; 8192];
    loop {
        let status = child.try_wait()?;
        if status.is_some_and(|s| s.success()) {
            return Ok(());
        }
        ensure!(!p.cancel.load(Relaxed), "操作已取消");
        // Bound each drain even for a continuously writing process.
        let mut drained = 0;
        while drained < MAX_STDERR {
            #[cfg(windows)]
            {
                use std::{os::windows::io::AsRawHandle, ptr::null_mut};
                use windows_sys::Win32::System::Pipes::PeekNamedPipe;
                let mut available = 0;
                // SAFETY: the pipe is live and has one reader. No data buffer is passed.
                let ok = unsafe {
                    PeekNamedPipe(
                        pipe.as_raw_handle(),
                        null_mut(),
                        0,
                        null_mut(),
                        &mut available,
                        null_mut(),
                    )
                };
                if ok == 0 {
                    let error = std::io::Error::last_os_error();
                    if error.kind() == ErrorKind::BrokenPipe {
                        break;
                    }
                    return Err(error.into());
                }
                if available == 0 {
                    break;
                }
            }
            let n = match pipe.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::BrokenPipe) => {
                    break;
                }
                Err(e) => return Err(e.into()),
            };
            drained += n;
            stderr.extend_from_slice(&buf[..n.min(MAX_STDERR - stderr.len())]);
        }
        if let Some(status) = status {
            let text = String::from_utf8_lossy(&stderr);
            let detail = text.trim();
            if detail.is_empty() {
                anyhow::bail!("程序返回 {status}");
            }
            anyhow::bail!("程序返回 {status}：{detail}");
        }
        if drained == 0 {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl PostSync {
    pub fn validate(&self) -> Result<()> {
        if self.enabled {
            crate::external::post_arguments(&self.command)?;
        }
        self.validate_mail()
    }
    pub fn finish(&self, name: &str, p: &Progress, sync: Result<()>) -> Result<()> {
        self.finish_mode(name, p, sync, false)
    }
    pub fn finish_blocking(&self, name: &str, p: &Progress, sync: Result<()>) -> Result<()> {
        self.finish_mode(name, p, sync, true)
    }
    fn finish_mode(&self, name: &str, p: &Progress, sync: Result<()>, wait: bool) -> Result<()> {
        let notification = self.notify(name, p, sync.is_ok());
        let sync = self.finish_command(name, p, sync, wait);
        match (sync, notification) {
            (sync, Ok(())) => sync,
            (Ok(()), Err(err)) => Err(err).context("同步已完成，邮件通知失败"),
            (Err(sync), Err(err)) => Err(sync).context(format!("邮件通知也失败了，{err:#}")),
        }
    }
    fn finish_command(&self, name: &str, p: &Progress, sync: Result<()>, wait: bool) -> Result<()> {
        if !self.enabled
            || p.cancel.load(Relaxed)
            || !matches!(
                (self.when, sync.is_ok()),
                (When::Completion, _) | (When::Success, true) | (When::Errors, false)
            )
        {
            return sync;
        }
        let result = self.run(name, sync.is_ok(), wait, p);
        match (sync, result) {
            (sync, Ok(())) => sync,
            (Ok(()), Err(error)) => Err(error).context("文件同步已完成，但同步后命令失败"),
            (Err(sync), Err(error)) => Err(sync).context(format!("同步后命令也失败了，{error:#}")),
        }
    }
    fn run(&self, name: &str, success: bool, wait: bool, p: &Progress) -> Result<()> {
        let args = crate::external::post_arguments(&self.command)?;
        let mut command = Command::new(&args[0]);
        crate::safety::scrub_sfs_env(&mut command);
        command
            .args(&args[1..])
            .env("SFS_JOB_NAME", name)
            .env("SFS_SYNC_RESULT", if success { "success" } else { "error" })
            .stdin(Stdio::null())
            .stdout(Stdio::null());
        if wait {
            let mut child = command
                .stderr(Stdio::piped())
                .spawn()
                .context("无法启动指定程序")?;
            let result = wait_with_stderr(&mut child, p);
            if result.is_err() && !matches!(child.try_wait(), Ok(Some(_))) {
                let _ = child.kill();
                let _ = child.wait();
            }
            return result;
        }
        let mut child = command
            .stderr(Stdio::null())
            .spawn()
            .context("无法启动指定程序")?;
        let start = Instant::now();
        loop {
            if let Some(status) = child.try_wait()? {
                ensure!(status.success(), "程序返回 {status}");
                return Ok(());
            }
            if start.elapsed() >= Duration::from_millis(250) {
                let cmd_name = args[0].to_string_lossy().into_owned();
                crate::safety::reap_post_command(child, cmd_name)?;
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    #[test]
    fn inherited_stderr_does_not_block_post_command_completion() {
        for code in [0, 1] {
            let post = PostSync {
                enabled: true,
                command: format!(r#"/bin/sh -c "sleep 3 & exit {code}""#),
                ..Default::default()
            };
            let start = Instant::now();
            let result = post.finish_blocking("test", &Progress::default(), Ok(()));
            assert_eq!(result.is_ok(), code == 0);
            assert!(start.elapsed() < Duration::from_secs(2));
        }
    }

    #[cfg(unix)]
    #[test]
    fn post_command_drains_large_stderr_and_limits_the_error_detail() {
        let post = PostSync {
            enabled: true,
            command: r#"/bin/sh -c "echo marker >&2; head -c 262144 /dev/zero >&2; exit 1""#.into(),
            ..Default::default()
        };
        let err = post
            .finish_blocking("test", &Progress::default(), Ok(()))
            .unwrap_err();
        let message = format!("{err:#}");
        assert!(message.contains("marker"));
        assert!(message.len() < 66 * 1024);
    }

    #[test]
    fn cancelled_and_unmatched_runs_do_not_start_the_command() {
        let p = Progress::default();
        let mut post = PostSync {
            enabled: true,
            command: "nonexistent-shadowfilesync-test-program".into(),
            when: When::Errors,
            ..Default::default()
        };
        assert!(post.finish("test", &p, Ok(())).is_ok());
        post.when = When::Success;
        assert!(post.finish("test", &p, Ok(())).is_err());
        p.cancel.store(true, Relaxed);
        assert!(post.finish("test", &p, Ok(())).is_ok());
    }

    #[test]
    fn stopped_on_difference_still_triggers_error_post_command_and_preserves_marker() {
        let p = Progress::default();
        let post = PostSync {
            enabled: true,
            command: "nonexistent-shadowfilesync-test-program".into(),
            when: When::Errors,
            ..Default::default()
        };
        let err = post
            .finish_blocking(
                "test",
                &p,
                Err(anyhow::Error::new(crate::batch::StoppedOnDifference)),
            )
            .unwrap_err();
        assert!(!p.cancel.load(Relaxed));
        assert!(crate::batch::is_stopped_on_difference(&err));
        assert!(format!("{err:#}").contains("同步后命令也失败了"));
    }
}
