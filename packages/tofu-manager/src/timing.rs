//! Wall and monotonic clocks.

use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// `time.time()`.
pub fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs_f64())
        .unwrap_or(0.0)
}

/// A monotonic deadline helper.
#[derive(Clone, Copy, Debug)]
pub struct Deadline(Instant);

impl Deadline {
    pub fn after(seconds: f64) -> Self {
        Deadline(Instant::now() + std::time::Duration::from_secs_f64(seconds.max(0.0)))
    }

    pub fn expired(&self) -> bool {
        Instant::now() >= self.0
    }

    pub fn remaining(&self) -> f64 {
        self.0
            .saturating_duration_since(Instant::now())
            .as_secs_f64()
    }
}

pub fn sleep(seconds: f64) {
    std::thread::sleep(std::time::Duration::from_secs_f64(seconds.max(0.0)));
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CivilTime {
    pub year: i32,
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
    pub utc_offset_seconds: i64,
}

/// Broken-down local wall-clock time for a Unix timestamp.
pub fn local_civil(seconds: i64) -> Option<CivilTime> {
    #[cfg(unix)]
    {
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        let time = seconds as libc::time_t;
        if unsafe { libc::localtime_r(&time, &mut tm) }.is_null() {
            return None;
        }
        Some(CivilTime {
            year: tm.tm_year + 1900,
            month: (tm.tm_mon + 1) as u32,
            day: tm.tm_mday as u32,
            hour: tm.tm_hour as u32,
            minute: tm.tm_min as u32,
            second: tm.tm_sec as u32,
            utc_offset_seconds: tm.tm_gmtoff as i64,
        })
    }
    #[cfg(windows)]
    {
        let (st, offset) = crate::win32::local_system_time(seconds)?;
        Some(CivilTime {
            year: i32::from(st.year),
            month: u32::from(st.month),
            day: u32::from(st.day),
            hour: u32::from(st.hour),
            minute: u32::from(st.minute),
            second: u32::from(st.second),
            utc_offset_seconds: offset,
        })
    }
}

/// Broken-down UTC wall-clock time for a Unix timestamp.
pub fn utc_civil(seconds: i64) -> Option<CivilTime> {
    #[cfg(unix)]
    {
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        let time = seconds as libc::time_t;
        if unsafe { libc::gmtime_r(&time, &mut tm) }.is_null() {
            return None;
        }
        Some(CivilTime {
            year: tm.tm_year + 1900,
            month: (tm.tm_mon + 1) as u32,
            day: tm.tm_mday as u32,
            hour: tm.tm_hour as u32,
            minute: tm.tm_min as u32,
            second: tm.tm_sec as u32,
            utc_offset_seconds: 0,
        })
    }
    #[cfg(windows)]
    {
        let st = crate::win32::utc_system_time(seconds)?;
        Some(CivilTime {
            year: i32::from(st.year),
            month: u32::from(st.month),
            day: u32::from(st.day),
            hour: u32::from(st.hour),
            minute: u32::from(st.minute),
            second: u32::from(st.second),
            utc_offset_seconds: 0,
        })
    }
}

/// Local civil timestamp to Unix epoch seconds (`mktime` equivalent).
pub fn local_epoch_seconds(
    year: i32,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    second: u32,
) -> Option<i64> {
    #[cfg(unix)]
    {
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        tm.tm_year = year - 1900;
        tm.tm_mon = month as i32 - 1;
        tm.tm_mday = day as i32;
        tm.tm_hour = hour as i32;
        tm.tm_min = minute as i32;
        tm.tm_sec = second as i32;
        tm.tm_isdst = -1;
        let epoch = unsafe { libc::mktime(&mut tm) };
        (epoch >= 0).then_some(epoch as i64)
    }
    #[cfg(windows)]
    {
        crate::win32::local_to_epoch_seconds(year, month, day, hour, minute, second)
    }
}
