//! Unix seconds in portable histories are signed. Preserve the existing
//! SystemTime JSON representation for non-negative times and use the same
//! floor-to-second convention as the portable history for older timestamps.
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[cfg(windows)]
pub(super) const WINDOWS_EPOCH_DIFF_100NS: u64 = 116_444_736_000_000_000;

#[cfg(windows)]
pub(super) fn from_windows_ticks(ticks: u64) -> Option<SystemTime> {
    let delta = ticks.abs_diff(WINDOWS_EPOCH_DIFF_100NS);
    let duration = Duration::new(delta / 10_000_000, ((delta % 10_000_000) * 100) as u32);
    if ticks < WINDOWS_EPOCH_DIFF_100NS {
        UNIX_EPOCH.checked_sub(duration)
    } else {
        UNIX_EPOCH.checked_add(duration)
    }
}

#[derive(Serialize, Deserialize)]
struct Parts {
    secs_since_epoch: i64,
    nanos_since_epoch: u32,
}

impl From<SystemTime> for Parts {
    fn from(t: SystemTime) -> Self {
        let (secs_since_epoch, nanos_since_epoch) = match t.duration_since(UNIX_EPOCH) {
            Ok(d) => (d.as_secs() as i64, d.subsec_nanos()),
            Err(e) => {
                let d = e.duration();
                // -0.75 seconds is represented by (-1, 250_000_000).
                let seconds = -(d.as_secs() as i128);
                match d.subsec_nanos() {
                    0 => (seconds as i64, 0),
                    ns => ((seconds - 1) as i64, 1_000_000_000 - ns),
                }
            }
        };
        Self {
            secs_since_epoch,
            nanos_since_epoch,
        }
    }
}

pub(super) fn seconds(t: SystemTime) -> i64 {
    Parts::from(t).secs_since_epoch
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn from_unix_timespec(secs: i64, nsec: i64) -> Option<SystemTime> {
    let ns = u32::try_from(nsec).ok()?;
    if ns >= 1_000_000_000 {
        return None;
    }
    if secs >= 0 {
        UNIX_EPOCH.checked_add(Duration::new(secs as u64, ns))
    } else if ns == 0 {
        UNIX_EPOCH.checked_sub(Duration::from_secs(secs.unsigned_abs()))
    } else {
        UNIX_EPOCH.checked_sub(Duration::new(secs.unsigned_abs() - 1, 1_000_000_000 - ns))
    }
}

pub(super) fn serialize<S: Serializer>(t: &SystemTime, serializer: S) -> Result<S::Ok, S::Error> {
    Parts::from(*t).serialize(serializer)
}

pub(super) fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<SystemTime, D::Error> {
    let Parts {
        secs_since_epoch: s,
        nanos_since_epoch: ns,
    } = Parts::deserialize(d)?;
    if ns >= 1_000_000_000 {
        return Err(D::Error::custom("无效的纳秒时间"));
    }
    let t = if s >= 0 {
        UNIX_EPOCH.checked_add(Duration::new(s as u64, ns))
    } else if ns == 0 {
        UNIX_EPOCH.checked_sub(Duration::from_secs(s.unsigned_abs()))
    } else {
        UNIX_EPOCH.checked_sub(Duration::new(s.unsigned_abs() - 1, 1_000_000_000 - ns))
    };
    t.ok_or_else(|| D::Error::custom("时间超出系统范围"))
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;

    #[test]
    fn from_unix_timespec_matches_parts_and_rejects_invalid_nsec() {
        for (sec, nsec) in [
            (0i64, 0i64),
            (1_700_000_000, 123_456_789),
            (-1, 0),
            (-1, 250_000_000),
            (-86_400, 999_999_999),
        ] {
            let t = from_unix_timespec(sec, nsec).unwrap();
            let parts = Parts::from(t);
            assert_eq!(parts.secs_since_epoch, sec);
            assert_eq!(parts.nanos_since_epoch, nsec as u32);
        }
        assert!(from_unix_timespec(0, -1).is_none());
        assert!(from_unix_timespec(0, 1_000_000_000).is_none());
    }
}
