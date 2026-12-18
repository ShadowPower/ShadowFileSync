//! Unix seconds in portable histories are signed. Preserve the existing
//! SystemTime JSON representation for non-negative times and use the same
//! floor-to-second convention as the portable history for older timestamps.
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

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
