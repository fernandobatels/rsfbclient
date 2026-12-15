use std::fmt;

use crate::ibase;

#[cfg(any(feature = "chrono", feature = "jiff"))]
use crate::FbError;

#[cfg(any(feature = "chrono", feature = "jiff"))]
use crate::{
    error::{err_column_null, err_type_conv},
    Column, ColumnToVal, IntoParam, SqlType,
};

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
    /// The UTC instant as a library independent timestamp.
    pub fn utc_timestamp(self) -> FbTimestamp {
        FbTimestamp {
            date: self.utc_date,
            time: self.utc_time,
        }
    }

    /// Convert the Firebird UTC day and ticks to a UTC date and time.
    #[cfg(feature = "chrono")]
    pub fn utc(self) -> Result<chrono::NaiveDateTime, FbError> {
        self.utc_timestamp()
            .try_into_chrono()
            .ok_or_else(|| "Invalid Firebird zoned timestamp".into())
    }

    /// Convert the Firebird UTC day and ticks to a UTC civil date and time.
    #[cfg(feature = "jiff")]
    pub fn utc_jiff(self) -> Result<jiff::civil::DateTime, FbError> {
        self.utc_timestamp()
            .try_into_jiff()
            .ok_or_else(|| "Invalid Firebird zoned timestamp".into())
    }
}

/// A Firebird `TIMESTAMP` (or the date and time of a `DATE` / `TIME`) in the
/// server's own representation, independent of any date and time library.
///
/// `date` counts the days since 1858-11-17 and `time` counts the ticks
/// (1/10000 s) since midnight, as in `ISC_TIMESTAMP`. Convert it to and from
/// `chrono` or `jiff` types with the features of the same name.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FbTimestamp {
    /// Days since 1858-11-17.
    pub date: ibase::ISC_DATE,
    /// Ticks (1/10000 s) since midnight.
    pub time: ibase::ISC_TIME,
}

const FRACTION_TO_NANOS: u32 = 1e9 as u32 / ibase::ISC_TIME_SECONDS_PRECISION;

impl FbTimestamp {
    /// Build from a proleptic Gregorian calendar date and a time of day.
    /// `ticks` is the fraction of the second in 1/10000 s. Returns `None` for
    /// a part out of range or a day the month does not have.
    pub fn from_parts(
        year: i32,
        month: u32,
        day: u32,
        hour: u32,
        minute: u32,
        second: u32,
        ticks: u32,
    ) -> Option<Self> {
        if !(1..=12).contains(&month)
            || day == 0
            || day > days_in_month(year, month)
            || hour > 23
            || minute > 59
            || second > 59
            || ticks >= ibase::ISC_TIME_SECONDS_PRECISION
        {
            return None;
        }
        Some(Self {
            date: encode_date(year, month, day),
            time: ((hour * 60 + minute) * 60 + second) * ibase::ISC_TIME_SECONDS_PRECISION + ticks,
        })
    }

    /// The `(year, month, day)` of the date.
    pub fn ymd(&self) -> (i32, u32, u32) {
        decode_date(self.date)
    }

    /// The `(hour, minute, second, ticks)` of the time of day, where `ticks`
    /// is the fraction of the second in 1/10000 s.
    pub fn hmsf(&self) -> (u32, u32, u32, u32) {
        decode_time(self.time)
    }
}

impl fmt::Display for FbTimestamp {
    /// `YYYY-MM-DD HH:MM:SS`, with the fraction (3 or 6 digits) only when it
    /// is not zero.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (year, month, day) = self.ymd();
        let (hour, minute, second, ticks) = self.hmsf();
        write!(
            f,
            "{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}"
        )?;
        if ticks != 0 {
            let nanos = ticks * FRACTION_TO_NANOS;
            if nanos / 1_000_000 * 1_000_000 == nanos {
                write!(f, ".{:03}", nanos / 1_000_000)?;
            } else {
                write!(f, ".{:06}", nanos / 1_000)?;
            }
        }
        Ok(())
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

/// Convert a numeric day to (year, month, day). (Ported from the firebird source)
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
fn decode_date(date: ibase::ISC_DATE) -> (i32, u32, u32) {
    // In i64, so a day count that is not a valid Firebird date cannot overflow
    let mut nday = i64::from(date);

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

fn days_in_month(year: i32, month: u32) -> u32 {
    match month {
        4 | 6 | 9 | 11 => 30,
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        _ => 31,
    }
}

/// Convert (year, month, day) to a numeric day (Ported from the firebird source)
fn encode_date(year: i32, month: u32, day: u32) -> ibase::ISC_DATE {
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

/// Convert a numeric time to (hours, minutes, seconds, ticks)
fn decode_time(time: ibase::ISC_TIME) -> (u32, u32, u32, u32) {
    let mut ntime = time;

    let hours = ntime / (3600 * ibase::ISC_TIME_SECONDS_PRECISION);
    ntime %= 3600 * ibase::ISC_TIME_SECONDS_PRECISION;

    let minutes = ntime / (60 * ibase::ISC_TIME_SECONDS_PRECISION);
    ntime %= 60 * ibase::ISC_TIME_SECONDS_PRECISION;

    let seconds = ntime / ibase::ISC_TIME_SECONDS_PRECISION;

    (
        hours,
        minutes,
        seconds,
        ntime % ibase::ISC_TIME_SECONDS_PRECISION,
    )
}

#[cfg(feature = "chrono")]
mod chrono_impl {
    use chrono::{Datelike, NaiveDate, NaiveDateTime, NaiveTime, Timelike};

    use super::*;

    impl FbTimestamp {
        /// Convert to a `chrono` value, or `None` when out of its range.
        pub fn try_into_chrono(self) -> Option<NaiveDateTime> {
            let (year, month, day) = self.ymd();
            let (hour, minute, second, ticks) = self.hmsf();
            NaiveDate::from_ymd_opt(year, month, day)?.and_hms_nano_opt(
                hour,
                minute,
                second,
                ticks * FRACTION_TO_NANOS,
            )
        }
    }

    impl From<NaiveDateTime> for FbTimestamp {
        fn from(dt: NaiveDateTime) -> Self {
            Self {
                date: encode_date(dt.year(), dt.month(), dt.day()),
                time: ((dt.hour() * 60 + dt.minute()) * 60 + dt.second())
                    * ibase::ISC_TIME_SECONDS_PRECISION
                    + dt.nanosecond() / FRACTION_TO_NANOS,
            }
        }
    }

    impl IntoParam for NaiveDateTime {
        fn into_param(self) -> SqlType {
            SqlType::Timestamp(self.into())
        }
    }

    impl IntoParam for NaiveDate {
        fn into_param(self) -> SqlType {
            // Mimics firebird conversion
            self.and_time(NaiveTime::MIN).into_param()
        }
    }

    impl IntoParam for NaiveTime {
        fn into_param(self) -> SqlType {
            // Mimics firebird conversion
            chrono::Utc::now().date_naive().and_time(self).into_param()
        }
    }

    fn timestamp(col: Column, ty: &str) -> Result<NaiveDateTime, FbError> {
        match col.value {
            SqlType::Timestamp(ts) => ts
                .try_into_chrono()
                .ok_or_else(|| format!("Firebird timestamp {ts} out of the {ty} range").into()),

            SqlType::Null => Err(err_column_null(ty)),

            col => err_type_conv(col, ty),
        }
    }

    impl ColumnToVal<NaiveDate> for Column {
        fn to_val(self) -> Result<NaiveDate, FbError> {
            timestamp(self, "NaiveDate").map(|ts| ts.date())
        }
    }

    impl ColumnToVal<NaiveTime> for Column {
        fn to_val(self) -> Result<NaiveTime, FbError> {
            timestamp(self, "NaiveTime").map(|ts| ts.time())
        }
    }

    impl ColumnToVal<NaiveDateTime> for Column {
        fn to_val(self) -> Result<NaiveDateTime, FbError> {
            timestamp(self, "NaiveDateTime")
        }
    }
}

#[cfg(feature = "jiff")]
mod jiff_impl {
    use jiff::civil::{Date, DateTime, Time};

    use super::*;

    impl FbTimestamp {
        /// Convert to a `jiff` civil value, or `None` when out of its range.
        pub fn try_into_jiff(self) -> Option<DateTime> {
            let (year, month, day) = self.ymd();
            let (hour, minute, second, ticks) = self.hmsf();
            DateTime::new(
                i16::try_from(year).ok()?,
                i8::try_from(month).ok()?,
                i8::try_from(day).ok()?,
                hour as i8,
                minute as i8,
                second as i8,
                (ticks * FRACTION_TO_NANOS) as i32,
            )
            .ok()
        }
    }

    impl From<DateTime> for FbTimestamp {
        fn from(dt: DateTime) -> Self {
            Self {
                date: encode_date(i32::from(dt.year()), dt.month() as u32, dt.day() as u32),
                time: ((dt.hour() as u32 * 60 + dt.minute() as u32) * 60 + dt.second() as u32)
                    * ibase::ISC_TIME_SECONDS_PRECISION
                    + dt.subsec_nanosecond() as u32 / FRACTION_TO_NANOS,
            }
        }
    }

    impl IntoParam for DateTime {
        fn into_param(self) -> SqlType {
            SqlType::Timestamp(self.into())
        }
    }

    impl IntoParam for Date {
        fn into_param(self) -> SqlType {
            // Mimics firebird conversion
            self.to_datetime(Time::midnight()).into_param()
        }
    }

    impl IntoParam for Time {
        fn into_param(self) -> SqlType {
            // Mimics firebird conversion
            jiff::tz::Offset::UTC
                .to_datetime(jiff::Timestamp::now())
                .date()
                .to_datetime(self)
                .into_param()
        }
    }

    fn timestamp(col: Column, ty: &str) -> Result<DateTime, FbError> {
        match col.value {
            SqlType::Timestamp(ts) => ts
                .try_into_jiff()
                .ok_or_else(|| format!("Firebird timestamp {ts} out of the {ty} range").into()),

            SqlType::Null => Err(err_column_null(ty)),

            col => err_type_conv(col, ty),
        }
    }

    impl ColumnToVal<Date> for Column {
        fn to_val(self) -> Result<Date, FbError> {
            timestamp(self, "jiff::civil::Date").map(|ts| ts.date())
        }
    }

    impl ColumnToVal<Time> for Column {
        fn to_val(self) -> Result<Time, FbError> {
            timestamp(self, "jiff::civil::Time").map(|ts| ts.time())
        }
    }

    impl ColumnToVal<DateTime> for Column {
        fn to_val(self) -> Result<DateTime, FbError> {
            timestamp(self, "jiff::civil::DateTime")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parts_round_trip() {
        let ts = FbTimestamp::from_parts(2024, 2, 29, 23, 59, 58, 1234).unwrap();
        assert_eq!(ts.ymd(), (2024, 2, 29));
        assert_eq!(ts.hmsf(), (23, 59, 58, 1234));
        assert_eq!(ts.to_string(), "2024-02-29 23:59:58.123400");
        assert!(FbTimestamp::from_parts(2024, 13, 1, 0, 0, 0, 0).is_none());
        assert!(FbTimestamp::from_parts(2023, 2, 29, 0, 0, 0, 0).is_none());
        assert!(FbTimestamp::from_parts(1900, 2, 29, 0, 0, 0, 0).is_none());
        assert!(FbTimestamp::from_parts(2000, 2, 29, 0, 0, 0, 0).is_some());
        assert!(FbTimestamp::from_parts(2024, 4, 31, 0, 0, 0, 0).is_none());
        assert!(FbTimestamp::from_parts(2024, 1, 1, 0, 0, 0, 10_000).is_none());
    }

    #[test]
    fn epoch_is_day_zero() {
        let ts = FbTimestamp::from_parts(1858, 11, 17, 0, 0, 0, 0).unwrap();
        assert_eq!(ts, FbTimestamp::default());
        assert_eq!(ts.to_string(), "1858-11-17 00:00:00");
        assert_eq!(
            FbTimestamp::from_parts(1858, 11, 17, 1, 2, 3, 5000)
                .unwrap()
                .to_string(),
            "1858-11-17 01:02:03.500"
        );
    }

    #[test]
    fn firebird_range_round_trips() {
        // 0001-01-01 and 9999-12-31, the limits of a Firebird DATE
        let first = FbTimestamp::from_parts(1, 1, 1, 0, 0, 0, 0).unwrap();
        let last = FbTimestamp::from_parts(9999, 12, 31, 23, 59, 59, 9999).unwrap();
        assert_eq!((first.date, last.date), (-678_575, 2_973_483));
        for date in (first.date..=last.date).step_by(97) {
            let (year, month, day) = FbTimestamp { date, time: 0 }.ymd();
            let back = FbTimestamp::from_parts(year, month, day, 0, 0, 0, 0);
            assert_eq!(back.map(|ts| ts.date), Some(date));
        }
        assert_eq!(last.to_string(), "9999-12-31 23:59:59.999900");
    }

    #[test]
    fn invalid_values_do_not_panic() {
        for date in [i32::MIN, -1_000_000, i32::MAX] {
            let ts = FbTimestamp {
                date,
                time: u32::MAX,
            };
            let _ = ts.to_string();
            #[cfg(feature = "chrono")]
            assert_eq!(ts.try_into_chrono(), None);
            #[cfg(feature = "jiff")]
            assert_eq!(ts.try_into_jiff(), None);
        }
    }

    #[cfg(feature = "chrono")]
    #[test]
    fn chrono_round_trip() {
        let dt = chrono::NaiveDate::from_ymd_opt(1999, 12, 31)
            .unwrap()
            .and_hms_nano_opt(10, 20, 30, 400_000_000)
            .unwrap();
        let ts = FbTimestamp::from(dt);
        assert_eq!(ts.try_into_chrono(), Some(dt));
        assert_eq!(ts.to_string(), dt.to_string().replace(".400000000", ".400"));
    }

    #[cfg(feature = "jiff")]
    #[test]
    fn jiff_round_trip() {
        let dt = jiff::civil::date(1999, 12, 31).at(10, 20, 30, 400_000_000);
        let ts = FbTimestamp::from(dt);
        assert_eq!(ts.try_into_jiff(), Some(dt));
        assert_eq!(ts.to_string(), "1999-12-31 10:20:30.400");
        #[cfg(feature = "chrono")]
        assert_eq!(ts.try_into_chrono().map(FbTimestamp::from), Some(ts));
    }
}
