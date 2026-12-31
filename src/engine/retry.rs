//! Retry reads, revalidated directory creation and private staging. A failed unlink
//! or empty-directory removal requires revalidation before every retry.
//! File moves require intact originals and vacant destinations before retry.
//! Never replay an archive update or a partially committed sync.
use super::*;
use std::io::ErrorKind;
use std::time::Instant;

#[derive(Debug)]
pub(super) struct RateLimited {
    pub retry_after: Option<Duration>,
}

impl std::fmt::Display for RateLimited {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Drive 限制了请求频率")
    }
}
impl std::error::Error for RateLimited {}

#[derive(Debug)]
pub(super) struct DrivePermissionDenied;

impl std::fmt::Display for DrivePermissionDenied {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("没有读取此 Drive 项目的权限")
    }
}
impl std::error::Error for DrivePermissionDenied {}

#[derive(Debug)]
pub(super) struct DriveAuthRefreshed(pub(super) anyhow::Error);

impl std::fmt::Display for DriveAuthRefreshed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Google Drive 授权令牌已刷新，正在重试")
    }
}
impl std::error::Error for DriveAuthRefreshed {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.0.as_ref())
    }
}

pub(super) fn is_drive_auth_refreshed(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| cause.is::<DriveAuthRefreshed>())
}

pub(super) fn drive_io_failure(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause.is::<RateLimited>()
            || cause.is::<DriveAuthRefreshed>()
            || matches!(
                cause.downcast_ref::<ureq::Error>(),
                Some(
                    ureq::Error::StatusCode(408 | 429 | 500 | 502 | 503 | 504)
                        | ureq::Error::Timeout(_)
                        | ureq::Error::Io(_)
                )
            )
    })
}

pub(super) fn sftp_interrupted(err: &ssh2::Error) -> bool {
    matches!(
        err.code(),
        ssh2::ErrorCode::Session(-7 | -9 | -13 | -30 | -43) | ssh2::ErrorCode::SFTP(6 | 7)
    )
}

fn io_retryable(io: &std::io::Error) -> bool {
    matches!(
        io.kind(),
        ErrorKind::Interrupted
            | ErrorKind::TimedOut
            | ErrorKind::WouldBlock
            | ErrorKind::NotConnected
            | ErrorKind::ConnectionAborted
            | ErrorKind::ConnectionReset
            | ErrorKind::ConnectionRefused
            | ErrorKind::NetworkUnreachable
            | ErrorKind::NetworkDown
            | ErrorKind::HostUnreachable
            | ErrorKind::BrokenPipe
            | ErrorKind::ResourceBusy
            | ErrorKind::StaleNetworkFileHandle
            | ErrorKind::PermissionDenied
            | ErrorKind::NotFound
    )
}

pub(super) fn retryable(error: &anyhow::Error) -> bool {
    if error.chain().any(|cause| {
        cause
            .downcast_ref::<ssh2::Error>()
            .is_some_and(sftp_interrupted)
    }) {
        return true;
    }
    if drive_io_failure(error) {
        return true;
    }
    if let Some(ftp) = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<suppaftp::FtpError>())
    {
        return match ftp {
            // suppaftp reports an empty reply as BadResponse and EOF inside
            // MLST as a connection error. Remote::with discards that connection.
            suppaftp::FtpError::BadResponse => true,
            suppaftp::FtpError::ConnectionError(e) if e.kind() == ErrorKind::UnexpectedEof => true,
            suppaftp::FtpError::ConnectionError(e) => io_retryable(e),
            suppaftp::FtpError::UnexpectedResponse(reply) => {
                use suppaftp::Status::*;
                matches!(
                    reply.status,
                    NotAvailable
                        | CannotOpenDataConnection
                        | TransferAborted
                        | HostUnavailable
                        | RequestFileActionIgnored
                        | ActionAborted
                        | RequestedActionNotTaken
                )
            }
            _ => false,
        };
    }
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<std::io::Error>())
        .is_some_and(io_retryable)
}

fn backoff_delay(base_secs: u32, attempt: u32, error: &anyhow::Error) -> Duration {
    if is_drive_auth_refreshed(error) {
        return Duration::ZERO;
    }
    let hinted = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<RateLimited>())
        .and_then(|r| r.retry_after);
    if base_secs == 0 && hinted.is_none() {
        return Duration::ZERO;
    }
    let exp_mult = 1u64.checked_shl(attempt.min(4)).unwrap_or(16);
    let base_ms = u64::from(base_secs)
        .saturating_mul(1000)
        .saturating_mul(exp_mult)
        .min(60_000);
    // Add up to 25% deterministic/random jitter to prevent thundering herd.
    let mut jitter_bytes = [0u8; 2];
    let jitter_ms = if base_ms > 0 && getrandom::fill(&mut jitter_bytes).is_ok() {
        let cap = (base_ms / 4).max(1);
        u64::from(u16::from_le_bytes(jitter_bytes)) % cap
    } else {
        0
    };
    let computed = Duration::from_millis(base_ms.saturating_add(jitter_ms));
    hinted.map_or(computed, |h| h.min(Duration::from_secs(120)).max(computed))
}

pub(super) fn run<T>(job: &Job, p: &Progress, mut attempt: impl FnMut() -> Result<T>) -> Result<T> {
    let mut retries = 0;
    let mut auth_refreshed_retry_used = false;
    loop {
        p.check()?;
        match attempt() {
            Ok(value) => return Ok(value),
            Err(error) if !auth_refreshed_retry_used && is_drive_auth_refreshed(&error) => {
                auth_refreshed_retry_used = true;
                continue;
            }
            Err(error) if retries < job.retry_count && retryable(&error) => {
                let delay = backoff_delay(job.retry_delay, retries, &error);
                let start = Instant::now();
                p.waiting.fetch_add(1, Relaxed);
                let mut slept = false;
                while !p.cancel.load(Relaxed)
                    && !p.lock_lost.load(Relaxed)
                    && start.elapsed() < delay
                {
                    if !slept {
                        slept = true;
                        p.bump_wait_epoch();
                    }
                    std::thread::sleep(
                        delay
                            .saturating_sub(start.elapsed())
                            .min(Duration::from_millis(80)),
                    );
                }
                p.waiting.fetch_sub(1, Relaxed);
                if slept {
                    p.bump_wait_epoch();
                }
                p.check()?;
                retries += 1;
                p.retries.fetch_add(1, Relaxed);
            }
            Err(error) if retries > 0 => {
                return Err(error).with_context(|| format!("重试 {retries} 次后仍未完成"));
            }
            Err(error) => return Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn retry_stops_on_success_or_permanent_failure_and_honors_limit() {
        let p = Progress::default();
        let job = Job {
            retry_count: 2,
            retry_delay: 0,
            ..Job::default()
        };
        let mut attempts = 0;
        run(&job, &p, || {
            attempts += 1;
            if attempts == 1 {
                return Err(std::io::Error::from(ErrorKind::TimedOut)).context("reading");
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(attempts, 2);
        for (kind, expected) in [
            (ErrorKind::InvalidInput, 1),
            (ErrorKind::ConnectionReset, 3),
        ] {
            let mut attempts = 0;
            let result = run::<()>(&job, &p, || {
                attempts += 1;
                Err(std::io::Error::from(kind).into())
            });
            assert!(result.is_err());
            assert_eq!(attempts, expected);
        }
        assert_eq!(p.retries.load(Relaxed), 3);
    }
    #[test]
    fn cancellation_interrupts_long_retry_delay() {
        let p = Progress::default();
        let job = Job {
            retry_count: 5,
            retry_delay: 60,
            ..Job::default()
        };
        let result = run::<()>(&job, &p, || {
            p.cancel.store(true, Relaxed);
            Err(std::io::Error::from(ErrorKind::WouldBlock).into())
        });
        assert!(result.unwrap_err().to_string().contains("取消"));
        assert_eq!(p.waiting.load(Relaxed), 0);
        assert_eq!(p.retries.load(Relaxed), 0);
    }

    #[test]
    fn wait_epoch_increments_on_retry_sleep() {
        let p = Progress::default();
        let job = Job {
            retry_count: 2,
            retry_delay: 0,
            ..Job::default()
        };
        let before = p.wait_epoch();
        let mut attempts = 0;
        run(&job, &p, || {
            attempts += 1;
            if attempts == 1 {
                return Err(anyhow::Error::new(RateLimited {
                    retry_after: Some(Duration::from_millis(15)),
                }));
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(attempts, 2);
        assert_eq!(p.retries.load(Relaxed), 1);
        assert!(
            p.wait_epoch() >= before + 2,
            "expected wait_epoch to advance on retry sleep entry and exit"
        );
    }

    #[test]
    fn drive_auth_refreshed_gets_one_free_immediate_retry_even_when_retry_count_is_zero() {
        let p = Progress::default();
        let job = Job {
            retry_count: 0,
            retry_delay: 60,
            ..Job::default()
        };
        let before_wait = p.wait_epoch();
        let mut attempts = 0;
        run(&job, &p, || {
            attempts += 1;
            if attempts == 1 {
                return Err(anyhow::Error::new(DriveAuthRefreshed(anyhow::Error::new(
                    ureq::Error::StatusCode(401),
                ))));
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(attempts, 2);
        assert_eq!(p.retries.load(Relaxed), 0);
        assert_eq!(p.wait_epoch(), before_wait);

        // If DriveAuthRefreshed persists, stop after the single free retry.
        let mut attempts = 0;
        let err = run::<()>(&job, &p, || {
            attempts += 1;
            Err(anyhow::Error::new(DriveAuthRefreshed(anyhow::Error::new(
                ureq::Error::StatusCode(401),
            ))))
        })
        .unwrap_err();
        assert!(is_drive_auth_refreshed(&err));
        assert_eq!(attempts, 2);
        assert_eq!(p.retries.load(Relaxed), 0);

        // Free auth retry must not consume regular retry budget.
        let job_with_budget = Job {
            retry_count: 1,
            retry_delay: 0,
            ..Job::default()
        };
        let mut attempts = 0;
        run(&job_with_budget, &p, || {
            attempts += 1;
            match attempts {
                1 => Err(anyhow::Error::new(DriveAuthRefreshed(anyhow::Error::new(
                    ureq::Error::StatusCode(401),
                )))),
                2 => Err(std::io::Error::from(ErrorKind::TimedOut).into()),
                _ => Ok(()),
            }
        })
        .unwrap();
        assert_eq!(attempts, 3);
        assert_eq!(p.retries.load(Relaxed), 1);
    }
}
