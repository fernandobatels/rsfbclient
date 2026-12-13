//! Firebird `DATE`, `TIME` and `TIMESTAMP` values.
//!
//! Values are carried by [`FbTimestamp`], a crate-owned representation of
//! Firebird's `ISC_TIMESTAMP` that does not depend on any date/time crate.
//! Conversions to and from third-party types are available behind features:
//!
//! - `chrono` (enabled by default): `chrono::NaiveDate`, `NaiveTime` and `NaiveDateTime`
//! - `jiff`: `jiff::civil::Date`, `Time` and `DateTime`

use std::fmt;

use crate::{
    error::{err_column_null, err_type_conv},
    ibase, Column, ColumnToVal, FbError, IntoParam, SqlType,
};

#[cfg(feature = "chrono")]
mod chrono_support;
#[cfg(feature = "chrono")]
pub use chrono_support::*;

#[cfg(feature = "jiff")]
mod jiff_support;

/// Number of `ISC_TIME` units (1/10000 s) in a day.
const TICKS_PER_DAY: u32 = 86_400 * ibase::ISC_TIME_SECONDS_PRECISION;

/// Nanoseconds in one `ISC_TIME` unit.
#[allow(dead_code)] // only used by the optional date/time integrations
const FRACTION_TO_NANOS: u32 = 1_000_000_000 / ibase::ISC_TIME_SECONDS_PRECISION;

/// A Firebird `TIMESTAMP` value (also used for `DATE` and `TIME` columns and
/// parameters), stored exactly as Firebird encodes it.
///
/// This type does not depend on any date/time crate. Enable the `chrono` or
/// `jiff` feature to convert it to and from those crates' types, or use
/// [`FbTimestamp::from_parts`], [`FbTimestamp::date_parts`] and
/// [`FbTimestamp::time_parts`] directly.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FbTimestamp {
    /// Days since 1858-11-17 (Firebird `ISC_DATE`).
    pub date: ibase::ISC_DATE,
    /// Time of day in units of 1/10000 second (Firebird `ISC_TIME`).
    pub time: ibase::ISC_TIME,
}

impl FbTimestamp {
    /// Build a timestamp from Firebird's raw date and time encodings.
    pub const fn new(date: ibase::ISC_DATE, time: ibase::ISC_TIME) -> Self {
        Self { date, time }
    }

    /// Build a timestamp from calendar fields, validating them.
    ///
    /// `fraction` is expressed in 1/10000 of a second, Firebird's time precision.
    /// Returns `None` for an invalid date or time of day.
    pub fn from_parts(
        year: i32,
        month: u32,
        day: u32,
        hour: u32,
        minute: u32,
        second: u32,
        fraction: u32,
    ) -> Option<Self> {
        if !is_valid_date(year, month, day)
            || hour > 23
            || minute > 59
            || second > 59
            || fraction >= ibase::ISC_TIME_SECONDS_PRECISION
        {
            return None;
        }

        Some(Self {
            date: encode_date_parts(year, month, day),
            time: encode_time_parts(hour, minute, second, fraction),
        })
    }

    /// The calendar date as `(year, month, day)`.
    pub fn date_parts(self) -> (i32, u32, u32) {
        decode_date_parts(self.date)
    }

    /// The time of day as `(hour, minute, second, fraction)`, with `fraction`
    /// in 1/10000 of a second.
    pub fn time_parts(self) -> (u32, u32, u32, u32) {
        decode_time_parts(self.time)
    }

    /// The same date at midnight.
    pub const fn at_midnight(self) -> Self {
        Self {
            date: self.date,
            time: 0,
        }
    }
}

impl From<ibase::ISC_TIMESTAMP> for FbTimestamp {
    fn from(ts: ibase::ISC_TIMESTAMP) -> Self {
        Self {
            date: ts.timestamp_date,
            time: ts.timestamp_time,
        }
    }
}

impl From<FbTimestamp> for ibase::ISC_TIMESTAMP {
    fn from(ts: FbTimestamp) -> Self {
        ibase::ISC_TIMESTAMP {
            timestamp_date: ts.date,
            timestamp_time: ts.time,
        }
    }
}

/// Formats as `YYYY-MM-DD HH:MM:SS`, followed by `.fff` or `.ffffff` when the
/// fraction is not zero (the same output as `chrono::NaiveDateTime`).
impl fmt::Display for FbTimestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (year, month, day) = self.date_parts();
        let (hour, minute, second, fraction) = self.time_parts();

        if (0..=9999).contains(&year) {
            write!(f, "{year:04}")?;
        } else {
            write!(f, "{year:+05}")?;
        }
        write!(f, "-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}")?;

        // 1/10000 s precision: either whole milliseconds or 100 microsecond steps
        if fraction == 0 {
            Ok(())
        } else if fraction % 10 == 0 {
            write!(f, ".{:03}", fraction / 10)
        } else {
            write!(f, ".{:06}", fraction * 100)
        }
    }
}

impl IntoParam for FbTimestamp {
    fn into_param(self) -> SqlType {
        SqlType::Timestamp(self)
    }
}

impl ColumnToVal<FbTimestamp> for Column {
    fn to_val(self) -> Result<FbTimestamp, FbError> {
        match self.value {
            SqlType::Timestamp(ts) => Ok(ts),

            SqlType::Null => Err(err_column_null("FbTimestamp")),

            col => err_type_conv(col, "FbTimestamp"),
        }
    }
}

/// Firebird 4+ TIME WITH TIME ZONE, including the server-resolved offset.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct ZonedTime {
    /// UTC ticks in units of 100 microseconds since midnight.
    pub utc_time: u32,
    pub zone_id: u16,
    pub offset_minutes: i16,
}

/// Firebird's extended zoned timestamp. Its fields preserve both the instant
/// and the server's zone identifier, including the offset during a DST fold.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct ZonedTimestamp {
    pub utc_date: i32,
    pub utc_time: u32,
    pub zone_id: u16,
    pub offset_minutes: i16,
}

impl ZonedTimestamp {
    /// The UTC date and time of this instant, without the zone.
    pub const fn utc_timestamp(self) -> FbTimestamp {
        FbTimestamp::new(self.utc_date, self.utc_time)
    }
}

fn is_leap_year(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn is_valid_date(year: i32, month: u32, day: u32) -> bool {
    let days_in_month = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => return false,
    };

    (1..=days_in_month).contains(&day)
}

/// Convert a numeric day to `(year, month, day)`. (Ported from the firebird source)
///
/// Calenders are divided into 4 year cycles: 3 non-leap years, and 1 leap year.
/// Each cycle takes 365*4 + 1 == 1461 days.
/// There is a further cycle of 100 4 year cycles.
/// Every 100 years, the normally expected leap year is not present. Every 400 years it is.
/// This cycle takes 100 * 1461 - 3 == 146097 days.
/// The origin of the constant 2400001 is unknown.
/// The origin of the constant 1721119 is unknown.
/// The difference between 2400001 and 1721119 is the
/// number of days from 0/0/0000 to our base date of 11/xx/1858 (678882)
/// The origin of the constant 153 is unknown.
///
/// This whole routine has problems with ndates less than -678882 (Approx 2/1/0000).
pub fn decode_date_parts(date: ibase::ISC_DATE) -> (i32, u32, u32) {
    let mut nday = date as i64;

    nday += 2400001 - 1721119;

    let century = (4 * nday - 1) / 146097;
    nday = 4 * nday - 1 - 146097 * century;

    let mut day = nday / 4;
    nday = (4 * day + 3) / 1461;
    day = 4 * day + 3 - 1461 * nday;
    day = (day + 4) / 4;

    let mut month = (5 * day - 3) / 153;
    day = 5 * day - 3 - 153 * month;
    day = (day + 5) / 5;

    let mut year = 100 * century + nday;

    if month < 10 {
        month += 3;
    } else {
        month -= 9;
        year += 1;
    };

    (year as i32, month as u32, day as u32)
}

/// Convert a `(year, month, day)` to a numeric day. (Ported from the firebird source)
pub fn encode_date_parts(year: i32, month: u32, day: u32) -> ibase::ISC_DATE {
    let day = day as i64;
    let mut month = month as i64;
    let mut year = year as i64;

    if month > 2 {
        month -= 3;
    } else {
        month += 9;
        year -= 1;
    }

    let c = year / 100;
    let ya = year - 100 * c;

    ((146097 * c) / 4 + (1461 * ya) / 4 + (153 * month + 2) / 5 + day + 1721119 - 2400001)
        as ibase::ISC_DATE
}

/// Convert a numeric time to `(hours, minutes, seconds, fraction)`, with the
/// fraction in 1/10000 of a second. (Ported from the firebird source)
pub fn decode_time_parts(time: ibase::ISC_TIME) -> (u32, u32, u32, u32) {
    let mut ntime = time % TICKS_PER_DAY;

    let hours = ntime / (3600 * ibase::ISC_TIME_SECONDS_PRECISION);
    ntime %= 3600 * ibase::ISC_TIME_SECONDS_PRECISION;

    let minutes = ntime / (60 * ibase::ISC_TIME_SECONDS_PRECISION);
    ntime %= 60 * ibase::ISC_TIME_SECONDS_PRECISION;

    let seconds = ntime / ibase::ISC_TIME_SECONDS_PRECISION;

    let fraction = ntime % ibase::ISC_TIME_SECONDS_PRECISION;

    (hours, minutes, seconds, fraction)
}

/// Convert `(hours, minutes, seconds, fraction)` to a numeric time, with the
/// fraction in 1/10000 of a second. (Ported from the firebird source)
pub fn encode_time_parts(hours: u32, minutes: u32, seconds: u32, fraction: u32) -> ibase::ISC_TIME {
    ((hours * 60 + minutes) * 60 + seconds) * ibase::ISC_TIME_SECONDS_PRECISION + fraction
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn firebird_epoch() {
        assert_eq!(decode_date_parts(0), (1858, 11, 17));
        assert_eq!(encode_date_parts(1858, 11, 17), 0);
    }

    #[test]
    fn date_round_trip() {
        for date in [-678_575, -1, 0, 1, 51_544, 58_849, 2_973_483] {
            let (y, m, d) = decode_date_parts(date);
            assert!(is_valid_date(y, m, d), "{date} -> {y}-{m}-{d}");
            assert_eq!(encode_date_parts(y, m, d), date);
        }
    }

    #[test]
    fn time_round_trip() {
        for time in [0, 1, 9_999, 10_000, 456_789_012, TICKS_PER_DAY - 1] {
            let (h, m, s, f) = decode_time_parts(time);
            assert_eq!(encode_time_parts(h, m, s, f), time);
        }
    }

    #[test]
    fn from_parts_validates() {
        assert!(FbTimestamp::from_parts(2024, 2, 29, 23, 59, 59, 9_999).is_some());
        assert!(FbTimestamp::from_parts(2023, 2, 29, 0, 0, 0, 0).is_none());
        assert!(FbTimestamp::from_parts(1900, 2, 29, 0, 0, 0, 0).is_none());
        assert!(FbTimestamp::from_parts(2024, 13, 1, 0, 0, 0, 0).is_none());
        assert!(FbTimestamp::from_parts(2024, 1, 1, 24, 0, 0, 0).is_none());
        assert!(FbTimestamp::from_parts(2024, 1, 1, 0, 0, 0, 10_000).is_none());

        let ts = FbTimestamp::from_parts(2010, 10, 10, 10, 11, 12, 1_234).unwrap();
        assert_eq!(ts.date_parts(), (2010, 10, 10));
        assert_eq!(ts.time_parts(), (10, 11, 12, 1_234));
    }

    #[test]
    fn display() {
        let ts = |f| FbTimestamp::from_parts(2010, 10, 10, 1, 2, 3, f).unwrap();
        assert_eq!(ts(0).to_string(), "2010-10-10 01:02:03");
        assert_eq!(ts(1_230).to_string(), "2010-10-10 01:02:03.123");
        assert_eq!(ts(1_234).to_string(), "2010-10-10 01:02:03.123400");
    }
}
