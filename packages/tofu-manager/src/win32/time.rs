//! Win32 UTC/local civil time conversion without MSVCRT ABI drift.

use super::process::Bool;
use std::ffi::c_void;
use std::ptr::null;

pub const UNIX_EPOCH_FILETIME_100NS: u64 = 116_444_736_000_000_000;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct FileTime {
    pub low: u32,
    pub high: u32,
}

impl FileTime {
    pub fn as_u64(self) -> u64 {
        ((self.high as u64) << 32) | (self.low as u64)
    }

    pub fn from_u64(value: u64) -> Self {
        Self {
            low: value as u32,
            high: (value >> 32) as u32,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct SystemTime {
    pub year: u16,
    pub month: u16,
    pub day_of_week: u16,
    pub day: u16,
    pub hour: u16,
    pub minute: u16,
    pub second: u16,
    pub milliseconds: u16,
}

#[link(name = "kernel32")]
extern "system" {
    fn FileTimeToSystemTime(file_time: *const FileTime, system_time: *mut SystemTime) -> Bool;
    fn SystemTimeToFileTime(system_time: *const SystemTime, file_time: *mut FileTime) -> Bool;
    fn SystemTimeToTzSpecificLocalTime(
        tz_info: *const c_void,
        universal_time: *const SystemTime,
        local_time: *mut SystemTime,
    ) -> Bool;
    fn TzSpecificLocalTimeToSystemTime(
        tz_info: *const c_void,
        local_time: *const SystemTime,
        universal_time: *mut SystemTime,
    ) -> Bool;
}

pub fn utc_system_time(epoch_seconds: i64) -> Option<SystemTime> {
    let ticks = if epoch_seconds >= 0 {
        UNIX_EPOCH_FILETIME_100NS.checked_add((epoch_seconds as u64).checked_mul(10_000_000)?)?
    } else {
        UNIX_EPOCH_FILETIME_100NS
            .checked_sub(epoch_seconds.unsigned_abs().checked_mul(10_000_000)?)?
    };
    let ft = FileTime::from_u64(ticks);
    let mut st = SystemTime::default();
    if unsafe { FileTimeToSystemTime(&ft, &mut st) } == 0 {
        return None;
    }
    Some(st)
}

/// Return `(local_system_time, utc_offset_seconds)` for a Unix timestamp.
pub fn local_system_time(epoch_seconds: i64) -> Option<(SystemTime, i64)> {
    let utc_st = utc_system_time(epoch_seconds)?;
    let mut local_st = SystemTime::default();
    if unsafe { SystemTimeToTzSpecificLocalTime(null(), &utc_st, &mut local_st) } == 0 {
        return None;
    }
    let mut utc_ft = FileTime::default();
    let mut local_ft = FileTime::default();
    let offset = if unsafe { SystemTimeToFileTime(&utc_st, &mut utc_ft) } != 0
        && unsafe { SystemTimeToFileTime(&local_st, &mut local_ft) } != 0
    {
        (local_ft.as_u64() as i128 - utc_ft.as_u64() as i128) / 10_000_000
    } else {
        0
    };
    Some((local_st, offset as i64))
}

/// Convert a local civil timestamp to Unix epoch seconds (Windows counterpart of `mktime`).
pub fn local_to_epoch_seconds(
    year: i32,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    second: u32,
) -> Option<i64> {
    let local_st = SystemTime {
        year: u16::try_from(year).ok()?,
        month: u16::try_from(month).ok()?,
        day_of_week: 0,
        day: u16::try_from(day).ok()?,
        hour: u16::try_from(hour).ok()?,
        minute: u16::try_from(minute).ok()?,
        second: u16::try_from(second).ok()?,
        milliseconds: 0,
    };
    let mut utc_st = SystemTime::default();
    if unsafe { TzSpecificLocalTimeToSystemTime(null(), &local_st, &mut utc_st) } == 0 {
        return None;
    }
    let mut utc_ft = FileTime::default();
    if unsafe { SystemTimeToFileTime(&utc_st, &mut utc_ft) } == 0 {
        return None;
    }
    Some(((utc_ft.as_u64() as i128 - UNIX_EPOCH_FILETIME_100NS as i128) / 10_000_000) as i64)
}
