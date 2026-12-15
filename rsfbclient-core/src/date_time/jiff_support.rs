//! `jiff` integration, enabled by the `jiff` feature.

use jiff::civil::{Date, DateTime, Time};

use super::{
    decode_date_parts, decode_time_parts, encode_date_parts, encode_time_parts, FbTimestamp,
    ZonedTimestamp, FRACTION_TO_NANOS,
};
use crate::{
    error::{err_column_null, err_type_conv},
    ibase, Column, ColumnToVal, FbError, IntoParam, SqlType,
};

fn to_jiff_date(date: ibase::ISC_DATE) -> Result<Date, FbError> {
    let (year, month, day) = decode_date_parts(date);
    i16::try_from(year)
        .ok()
        .and_then(|year| Date::new(year, month as i8, day as i8).ok())
        .ok_or_else(|| "Invalid Firebird date".into())
}

fn to_jiff_time(time: ibase::ISC_TIME) -> Result<Time, FbError> {
    let (hour, minute, second, fraction) = decode_time_parts(time);
    let hour = i8::try_from(hour).map_err(|_| FbError::from("Invalid Firebird time"))?;
    Time::new(
        hour,
        minute as i8,
        second as i8,
        (fraction * FRACTION_TO_NANOS) as i32,
    )
    .map_err(|_| "Invalid Firebird time".into())
}

fn from_jiff_date(date: Date) -> ibase::ISC_DATE {
    encode_date_parts(
        i32::from(date.year()),
        date.month() as u32,
        date.day() as u32,
    )
}

fn from_jiff_time(time: Time) -> ibase::ISC_TIME {
    encode_time_parts(
        time.hour() as u32,
        time.minute() as u32,
        time.second() as u32,
        time.subsec_nanosecond() as u32 / FRACTION_TO_NANOS,
    )
}

impl TryFrom<FbTimestamp> for DateTime {
    type Error = FbError;

    fn try_from(ts: FbTimestamp) -> Result<Self, Self::Error> {
        Ok(DateTime::from_parts(
            to_jiff_date(ts.date)?,
            to_jiff_time(ts.time)?,
        ))
    }
}

impl TryFrom<FbTimestamp> for Date {
    type Error = FbError;

    fn try_from(ts: FbTimestamp) -> Result<Self, Self::Error> {
        to_jiff_date(ts.date)
    }
}

impl TryFrom<FbTimestamp> for Time {
    type Error = FbError;

    fn try_from(ts: FbTimestamp) -> Result<Self, Self::Error> {
        to_jiff_time(ts.time)
    }
}

impl From<DateTime> for FbTimestamp {
    fn from(dt: DateTime) -> Self {
        FbTimestamp::new(from_jiff_date(dt.date()), from_jiff_time(dt.time()))
    }
}

impl From<Date> for FbTimestamp {
    /// The date at midnight
    fn from(date: Date) -> Self {
        FbTimestamp::new(from_jiff_date(date), 0)
    }
}

impl TryFrom<ZonedTimestamp> for jiff::Timestamp {
    type Error = FbError;

    /// The instant of a Firebird zoned timestamp.
    fn try_from(zoned: ZonedTimestamp) -> Result<Self, Self::Error> {
        let utc = DateTime::try_from(zoned.utc_timestamp())?;
        jiff::tz::Offset::UTC
            .to_timestamp(utc)
            .map_err(|e| FbError::from(e.to_string()))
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
        SqlType::Timestamp(self.into())
    }
}

impl IntoParam for Time {
    fn into_param(self) -> SqlType {
        // Mimics firebird conversion
        let now = jiff::Timestamp::now();
        let today = jiff::tz::Offset::UTC.to_datetime(now).date();
        today.to_datetime(self).into_param()
    }
}

impl ColumnToVal<Date> for Column {
    fn to_val(self) -> Result<Date, FbError> {
        match self.value {
            SqlType::Timestamp(ts) => ts.try_into(),

            SqlType::Null => Err(err_column_null("jiff::civil::Date")),

            col => err_type_conv(col, "jiff::civil::Date"),
        }
    }
}

impl ColumnToVal<Time> for Column {
    fn to_val(self) -> Result<Time, FbError> {
        match self.value {
            SqlType::Timestamp(ts) => ts.try_into(),

            SqlType::Null => Err(err_column_null("jiff::civil::Time")),

            col => err_type_conv(col, "jiff::civil::Time"),
        }
    }
}

impl ColumnToVal<DateTime> for Column {
    fn to_val(self) -> Result<DateTime, FbError> {
        match self.value {
            SqlType::Timestamp(ts) => ts.try_into(),

            SqlType::Null => Err(err_column_null("jiff::civil::DateTime")),

            col => err_type_conv(col, "jiff::civil::DateTime"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::civil::{date, time};

    #[test]
    fn round_trip() {
        let dt = date(2010, 10, 10).at(10, 11, 12, 123_400_000);

        let ts = FbTimestamp::from(dt);
        assert_eq!(ts.date_parts(), (2010, 10, 10));
        assert_eq!(ts.time_parts(), (10, 11, 12, 1_234));
        assert_eq!(DateTime::try_from(ts).unwrap(), dt);
        assert_eq!(Date::try_from(ts).unwrap(), date(2010, 10, 10));
        assert_eq!(Time::try_from(ts).unwrap(), time(10, 11, 12, 123_400_000));
    }

    #[test]
    fn epoch() {
        assert_eq!(
            Date::try_from(FbTimestamp::new(0, 0)).unwrap(),
            date(1858, 11, 17)
        );
    }

    #[test]
    fn date_param_is_midnight() {
        match date(2009, 8, 7).into_param() {
            SqlType::Timestamp(ts) => {
                assert_eq!(ts.date_parts(), (2009, 8, 7));
                assert_eq!(ts.time, 0);
            }
            other => panic!("unexpected {other:?}"),
        }
        match time(11, 22, 33, 400_000).into_param() {
            SqlType::Timestamp(ts) => assert_eq!(ts.time_parts(), (11, 22, 33, 4)),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn zoned_instant() {
        let zoned = ZonedTimestamp {
            utc_date: 0,
            utc_time: 3_600 * ibase::ISC_TIME_SECONDS_PRECISION,
            zone_id: 0,
            offset_minutes: 0,
        };
        let expected: jiff::Timestamp = "1858-11-17T01:00:00Z".parse().unwrap();
        assert_eq!(jiff::Timestamp::try_from(zoned).unwrap(), expected);
    }

    #[test]
    fn out_of_range_returns_error() {
        assert!(Date::try_from(FbTimestamp::new(i32::MAX, 0)).is_err());
        let bad_time = 86_400 * ibase::ISC_TIME_SECONDS_PRECISION;
        assert!(Time::try_from(FbTimestamp::new(0, bad_time)).is_err());
    }
}
