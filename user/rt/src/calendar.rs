//! Dates and times of day from Unix time, for programs that show the
//! wall clock (the clock app). No time zones: the time is whatever the
//! real-time clock holds (UTC, or local time with QEMU's `-rtc
//! base=localtime`).

use core::fmt;

/// A moment, broken down.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Civil {
    pub year: i64,
    pub month: u32,
    pub day: u32,
    /// 0 is Monday.
    pub weekday: u32,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
}

/// Seconds since 1970-01-01 00:00:00, broken down (Howard Hinnant's
/// `civil_from_days`).
pub fn civil(unix_s: u64) -> Civil {
    let days = (unix_s / 86_400) as i64;
    let s = (unix_s % 86_400) as u32;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    Civil {
        year: yoe + era * 400 + (month <= 2) as i64,
        month,
        day,
        // 1970-01-01 was a Thursday.
        weekday: ((days + 3).rem_euclid(7)) as u32,
        hour: s / 3600,
        minute: s / 60 % 60,
        second: s % 60,
    }
}

pub const WEEKDAYS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
pub const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

impl fmt::Display for Civil {
    /// `2026-12-15 10:08:30`.
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{}-{:02}-{:02} {:02}:{:02}:{:02}", self.year, self.month, self.day, self.hour, self.minute, self.second)
    }
}

/// Nanoseconds since 1970 now, given the Unix time in nanoseconds at
/// timer tick 0 (`epoch_ns`, from the starter's `#clock`) and the
/// timebase.
pub fn now_ns(epoch_ns: u64, timebase: u64) -> u64 {
    let (t, tb) = (crate::time(), timebase.max(1));
    epoch_ns + (t / tb) * 1_000_000_000 + (t % tb) * 1_000_000_000 / tb
}
