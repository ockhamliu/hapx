// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Civil-time arithmetic for the report's timestamps and default file name.
//!
//! The report carries two clocks and they are not interchangeable:
//!
//! * **wall clock** — RFC 3339 UTC instants in `manifest.json`, so a reader can
//!   correlate a report with logs from another machine;
//! * **monotonic time** — milliseconds since the capture started, in the manifest
//!   and in every sample/span, so the timeline cannot jump when the system clock
//!   is adjusted.
//!
//! The default file name embeds the **local** civil time plus the numeric UTC
//! offset (`20261028T153012.123+0800`), which is what makes two reports from
//! different time zones distinguishable without opening them. On a platform
//! where this module cannot read the local offset it falls back to UTC and says
//! `+0000` rather than inventing an offset.
//!
//! DateTime::from_timestamp-style conversion needs a calendar, and this crate
//! does not depend on a date library for one file name: [`civil_from_days`] is
//! the public-domain proleptic-Gregorian algorithm, tested against known dates
//! (including leap days and the pre-1970 negative branch) in this module.

use std::time::{SystemTime, UNIX_EPOCH};

/// A civil (wall-clock) date and time, without a time zone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Civil {
    pub(crate) year: i64,
    pub(crate) month: u32,
    pub(crate) day: u32,
    pub(crate) hour: u32,
    pub(crate) minute: u32,
    pub(crate) second: u32,
}

/// The local civil reading of one instant, with its UTC offset and milliseconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LocalStamp {
    pub(crate) civil: Civil,
    pub(crate) millis: u32,
    /// Seconds east of UTC (`+0800` is `28_800`).
    pub(crate) offset_seconds: i32,
}

/// Days since 1970-01-01 to a proleptic Gregorian `(year, month, day)`.
///
/// Howard Hinnant's `civil_from_days`: exact for every `i64` day count, and
/// correct for negative values (instants before the epoch).
pub(crate) fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let shifted = days + 719_468;
    let era = if shifted >= 0 {
        shifted
    } else {
        shifted - 146_096
    } / 146_097;
    let day_of_era = shifted - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * month_prime + 2) / 5 + 1) as u32;
    let month = if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    } as u32;
    (year + i64::from(month <= 2), month, day)
}

/// The UTC civil reading of one Unix timestamp.
pub(crate) fn civil_from_unix(seconds: i64) -> Civil {
    let days = seconds.div_euclid(86_400);
    let within_day = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    Civil {
        year,
        month,
        day,
        hour: (within_day / 3_600) as u32,
        minute: (within_day % 3_600 / 60) as u32,
        second: (within_day % 60) as u32,
    }
}

/// The local civil reading of `now`, with milliseconds and the UTC offset.
pub(crate) fn local_stamp(now: SystemTime) -> LocalStamp {
    let since_epoch = now.duration_since(UNIX_EPOCH).unwrap_or_default();
    let millis = since_epoch.subsec_millis();
    #[cfg(unix)]
    {
        let seconds = libc::time_t::try_from(since_epoch.as_secs()).unwrap_or(libc::time_t::MAX);
        let mut broken_down = std::mem::MaybeUninit::<libc::tm>::zeroed();
        // SAFETY: `broken_down` is valid writable storage for one `libc::tm`, and
        // `seconds` is a plain timestamp. `localtime_r` writes only that struct
        // and returns null on failure, which is checked before the result is read.
        let filled = unsafe { libc::localtime_r(&seconds, broken_down.as_mut_ptr()) };
        if !filled.is_null() {
            // SAFETY: a non-null return means the whole struct was written.
            let broken_down = unsafe { broken_down.assume_init() };
            let civil = Civil {
                year: i64::from(broken_down.tm_year) + 1_900,
                month: u32::try_from(broken_down.tm_mon + 1).unwrap_or(0),
                day: u32::try_from(broken_down.tm_mday).unwrap_or(0),
                hour: u32::try_from(broken_down.tm_hour).unwrap_or(0),
                minute: u32::try_from(broken_down.tm_min).unwrap_or(0),
                second: u32::try_from(broken_down.tm_sec).unwrap_or(0),
            };
            if (1..=12).contains(&civil.month) && (1..=31).contains(&civil.day) {
                return LocalStamp {
                    civil,
                    millis,
                    offset_seconds: i32::try_from(broken_down.tm_gmtoff).unwrap_or(0),
                };
            }
        }
    }
    // Unsupported platform or an unreadable local zone: UTC is the honest
    // fallback, and the offset token says `+0000` rather than pretending.
    LocalStamp {
        civil: civil_from_unix(i64::try_from(since_epoch.as_secs()).unwrap_or(i64::MAX)),
        millis,
        offset_seconds: 0,
    }
}

/// The numeric UTC offset as a file-name token: `+0800`, `-0530`, `+0000`.
pub(crate) fn offset_token(offset_seconds: i32) -> String {
    let sign = if offset_seconds < 0 { '-' } else { '+' };
    let magnitude = offset_seconds.unsigned_abs();
    let hours = magnitude / 3_600;
    let minutes = magnitude % 3_600 / 60;
    format!("{sign}{hours:02}{minutes:02}")
}

impl LocalStamp {
    /// `20261028T153012.123+0800` — the default report name's time token.
    pub(crate) fn file_token(&self) -> String {
        format!(
            "{:04}{:02}{:02}T{:02}{:02}{:02}.{:03}{}",
            self.civil.year,
            self.civil.month,
            self.civil.day,
            self.civil.hour,
            self.civil.minute,
            self.civil.second,
            self.millis,
            offset_token(self.offset_seconds)
        )
    }
}

/// An RFC 3339 UTC instant with milliseconds: `2026-10-28T07:30:12.123Z`.
pub(crate) fn rfc3339_utc(now: SystemTime) -> String {
    let since_epoch = now.duration_since(UNIX_EPOCH).unwrap_or_default();
    let civil = civil_from_unix(i64::try_from(since_epoch.as_secs()).unwrap_or(i64::MAX));
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        civil.year,
        civil.month,
        civil.day,
        civil.hour,
        civil.minute,
        civil.second,
        since_epoch.subsec_millis()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// The local reading of `seconds`, as `local_stamp` would produce it.
    fn stamp(seconds: u64, millis: u32, offset_seconds: i32) -> LocalStamp {
        LocalStamp {
            civil: civil_from_unix(i64::try_from(seconds).unwrap() + i64::from(offset_seconds)),
            millis,
            offset_seconds,
        }
    }

    #[test]
    fn the_civil_calendar_matches_known_dates() {
        for (days, expected) in [
            (0, (1970, 1, 1)),
            (19_000, (2022, 1, 8)),
            (20_000, (2024, 10, 4)),
            (11_016, (2000, 2, 29)),
            (-1, (1969, 12, 31)),
            (-719_468, (0, 3, 1)),
        ] {
            assert_eq!(civil_from_days(days), expected, "day {days}");
        }
    }

    #[test]
    fn a_leap_day_survives_the_conversion() {
        // 2024-02-29T23:59:59Z
        let civil = civil_from_unix(1_709_251_199);
        assert_eq!(
            civil,
            Civil {
                year: 2024,
                month: 2,
                day: 29,
                hour: 23,
                minute: 59,
                second: 59
            }
        );
    }

    #[test]
    fn the_file_token_is_the_documented_shape() {
        // 2026-10-28T07:30:12.123Z, as seen at +0800.
        let east = stamp(1_793_172_612, 123, 8 * 3_600);
        assert_eq!(east.file_token(), "20261028T153012.123+0800");
        let west = stamp(1_793_172_612, 7, -5 * 3_600);
        assert_eq!(west.file_token(), "20261028T023012.007-0500");
    }

    #[test]
    fn the_offset_token_is_signed_and_padded() {
        assert_eq!(offset_token(0), "+0000");
        assert_eq!(offset_token(8 * 3_600), "+0800");
        assert_eq!(offset_token(-(3 * 3_600 + 30 * 60)), "-0330");
        assert_eq!(offset_token(45 * 60), "+0045");
    }

    #[test]
    fn rfc3339_is_utc_with_milliseconds() {
        let instant = UNIX_EPOCH + Duration::from_millis(1_793_172_612_123);
        assert_eq!(rfc3339_utc(instant), "2026-10-28T07:30:12.123Z");
    }

    #[test]
    fn a_pre_epoch_instant_does_not_panic() {
        // `duration_since` fails before the epoch; the fallback is the epoch.
        let instant = UNIX_EPOCH - Duration::from_secs(5);
        assert_eq!(rfc3339_utc(instant), "1970-01-01T00:00:00.000Z");
    }
}
