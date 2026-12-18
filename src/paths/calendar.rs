//! Match zen/resolve_path.cpp. Week numbers use ISO 8601, but %WeekDay%
//! is one-based relative to the first day configured in the user's locale.
use super::Instant;
use chrono::Datelike;
use std::sync::LazyLock;

struct Calendar {
    first: u32, // Monday = 0
    months: [String; 12],
    days: [String; 7], // Sunday first, like strftime %w
}

impl Default for Calendar {
    fn default() -> Self {
        Self {
            first: 0,
            months: [
                "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
            ]
            .map(str::to_owned),
            days: ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"].map(str::to_owned),
        }
    }
}

static LOCAL: LazyLock<Calendar> = LazyLock::new(|| {
    let mut cal = Calendar::default();
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        // Use a private locale object. setlocale would also change numeric
        // and time parsing in other threads. glibc langinfo.h defines the
        // _NL_TIME_FIRST_WEEKDAY item at LC_TIME index 104.
        const FIRST: libc::nl_item = libc::ABDAY_1 + 104;
        // SAFETY: the locale is live until all strings have been copied.
        unsafe {
            let locale = libc::newlocale(libc::LC_TIME_MASK, c"".as_ptr(), std::ptr::null_mut());
            if !locale.is_null() {
                let first = libc::nl_langinfo_l(FIRST, locale);
                if !first.is_null() {
                    cal.sunday_based((*first as u8) as u32);
                }
                for (base, names) in [
                    (libc::ABDAY_1, cal.days.as_mut_slice()),
                    (libc::ABMON_1, cal.months.as_mut_slice()),
                ] {
                    for (i, name) in names.iter_mut().enumerate() {
                        let ptr = libc::nl_langinfo_l(base + i as libc::nl_item, locale);
                        if !ptr.is_null()
                            && let Ok(text) = std::ffi::CStr::from_ptr(ptr).to_str()
                            && !text.is_empty()
                        {
                            *name = text.to_owned();
                        }
                    }
                }
                libc::freelocale(locale);
            }
        }
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Globalization::*;
        let query = |kind| {
            let mut buf = [0u16; 128];
            // SAFETY: NULL means user locale. Count is in UTF-16 code units.
            let n = unsafe {
                GetLocaleInfoEx(std::ptr::null(), kind, buf.as_mut_ptr(), buf.len() as i32)
            };
            if n <= 1 {
                return None;
            }
            String::from_utf16(&buf[..n as usize - 1]).ok()
        };
        if let Some(n) = query(LOCALE_IFIRSTDAYOFWEEK)
            .and_then(|s| s.parse::<u32>().ok())
            .filter(|n| *n < 7)
        {
            cal.first = n;
        }
        for (i, name) in cal.days.iter_mut().enumerate() {
            if let Some(v) = query(LOCALE_SABBREVDAYNAME1 + (i as u32 + 6) % 7) {
                *name = v;
            }
        }
        for (i, name) in cal.months.iter_mut().enumerate() {
            if let Some(v) = query(LOCALE_SABBREVMONTHNAME1 + i as u32) {
                *name = v;
            }
        }
    }
    #[cfg(target_os = "macos")]
    objc2::rc::autoreleasepool(|_| {
        let calendar = objc2_foundation::NSCalendar::currentCalendar();
        cal.sunday_based(calendar.firstWeekday() as u32);
        for (names, symbols) in [
            (cal.days.as_mut_slice(), calendar.shortWeekdaySymbols()),
            (cal.months.as_mut_slice(), calendar.shortMonthSymbols()),
        ] {
            if symbols.count() == names.len() {
                for (i, name) in names.iter_mut().enumerate() {
                    *name = symbols.objectAtIndex(i).to_string();
                }
            }
        }
    });
    cal
});
impl Calendar {
    #[cfg(any(
        test,
        target_os = "macos",
        all(target_os = "linux", target_env = "gnu")
    ))]
    fn sunday_based(&mut self, n: u32) {
        if (1..=7).contains(&n) {
            self.first = (n + 5) % 7;
        }
    }
    fn weekday(&self, at: Instant) -> u32 {
        (at.weekday().num_days_from_monday() + 7 - self.first) % 7 + 1
    }
}
pub(super) fn symbol(name: &str, at: Instant) -> Option<String> {
    match name {
        "weekday" => Some(LOCAL.weekday(at).to_string()),
        "weekdayname" => Some(LOCAL.days[at.weekday().num_days_from_sunday() as usize].clone()),
        "monthname" => Some(LOCAL.months[at.month0() as usize].clone()),
        _ => None,
    }
}

#[test]
fn locale_first_day_renumbers_sunday() {
    use chrono::{Local, TimeZone};
    let at = Local.with_ymd_and_hms(2021, 1, 3, 12, 0, 0).unwrap();
    let mut calendar = Calendar::default();
    for (first, expected) in [(2, 7), (1, 1), (7, 2)] {
        calendar.sunday_based(first);
        assert_eq!(calendar.weekday(at), expected);
    }
}
