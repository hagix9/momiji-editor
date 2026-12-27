// SPDX-License-Identifier: Apache-2.0
//! The date and time of the user's time zone, for showing when something was kept.
#![allow(unsafe_code)]

/// `2026-12-26 10:03:05` in local time, or `None` for a time the OS cannot convert.
#[cfg(unix)]
pub fn local_date_time(unix_secs: u64) -> Option<String> {
    let secs = libc::time_t::try_from(unix_secs).ok()?;
    let mut tm = std::mem::MaybeUninit::<libc::tm>::zeroed();
    // SAFETY: both pointers are valid for the call; the result is used only when it succeeded.
    let tm = unsafe {
        if libc::localtime_r(&secs, tm.as_mut_ptr()).is_null() {
            return None;
        }
        tm.assume_init()
    };
    Some(format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        i64::from(tm.tm_year) + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    ))
}

/// `2026-12-26 10:03:05` in local time, or `None` for a time the OS cannot convert.
#[cfg(windows)]
pub fn local_date_time(unix_secs: u64) -> Option<String> {
    use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows_sys::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};
    // From 1601 to 1970, in seconds; a FILETIME counts 100 ns.
    let ticks = unix_secs
        .checked_add(11_644_473_600)?
        .checked_mul(10_000_000)?;
    let file_time = FILETIME {
        dwLowDateTime: ticks as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    };
    // SAFETY: SYSTEMTIME is plain numbers; every pointer is valid for its call, and the null
    // time zone means the current one.
    let local = unsafe {
        let mut utc: SYSTEMTIME = std::mem::zeroed();
        let mut local: SYSTEMTIME = std::mem::zeroed();
        if FileTimeToSystemTime(&file_time, &mut utc) == 0
            || SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc, &mut local) == 0
        {
            return None;
        }
        local
    };
    Some(format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        local.wYear, local.wMonth, local.wDay, local.wHour, local.wMinute, local.wSecond
    ))
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_time_is_shown_as_date_and_time_and_an_impossible_one_is_not() {
        // Within a day of UTC, whatever the time zone of the machine is.
        let shown = super::local_date_time(1_798_243_385).unwrap();
        assert_eq!(shown.len(), 19);
        assert!(
            ["2026-12-25 ", "2026-12-26 ", "2026-12-27 "]
                .iter()
                .any(|day| shown.starts_with(day)),
            "{shown}"
        );
        // Every time zone in use differs from UTC by a multiple of 15 minutes.
        assert!(shown.ends_with(":05"), "{shown}");
        assert_eq!(super::local_date_time(u64::MAX), None);
    }
}
