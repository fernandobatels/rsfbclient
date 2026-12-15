//! `chrono` integration, enabled by the `chrono` feature.

use chrono::{Datelike, NaiveDate, NaiveDateTime, NaiveTime, Timelike};

use super::{
    decode_date_parts, decode_time_parts, encode_date_parts, encode_time_parts, FbTimestamp,
    ZonedTimestamp, FRACTION_TO_NANOS,
};
use crate::{
    error::{err_column_null, err_type_conv},
    ibase, Column, ColumnToVal, FbError, IntoParam, SqlType,
};

fn to_naive_date(date: ibase::ISC_DATE) -> Result<NaiveDate, FbError> {
    let (year, month, day) = decode_date_parts(date);
    NaiveDate::from_ymd_opt(year, month, day).ok_or_else(|| "Invalid Firebird date".into())
}

fn to_naive_time(time: ibase::ISC_TIME) -> Result<NaiveTime, FbError> {
    let (hour, minute, second, fraction) = decode_time_parts(time);
    NaiveTime::from_hms_nano_opt(hour, minute, second, fraction * FRACTION_TO_NANOS)
        .ok_or_else(|| "Invalid Firebird time".into())
}

fn from_naive_date(date: NaiveDate) -> ibase::ISC_DATE {
    encode_date_parts(date.year(), date.month(), date.day())
}

fn from_naive_time(time: NaiveTime) -> ibase::ISC_TIME {
    // A leap second has nanosecond() >= 1_000_000_000; keep it inside the second
    let fraction =
        (time.nanosecond() / FRACTION_TO_NANOS).min(ibase::ISC_TIME_SECONDS_PRECISION - 1);
    encode_time_parts(time.hour(), time.minute(), time.second(), fraction)
}

impl TryFrom<FbTimestamp> for NaiveDateTime {
    type Error = FbError;

    fn try_from(ts: FbTimestamp) -> Result<Self, Self::Error> {
        Ok(to_naive_date(ts.date)?.and_time(to_naive_time(ts.time)?))
    }
}

impl TryFrom<FbTimestamp> for NaiveDate {
    type Error = FbError;

    fn try_from(ts: FbTimestamp) -> Result<Self, Self::Error> {
        to_naive_date(ts.date)
    }
}

impl TryFrom<FbTimestamp> for NaiveTime {
    type Error = FbError;

    fn try_from(ts: FbTimestamp) -> Result<Self, Self::Error> {
        to_naive_time(ts.time)
    }
}

impl From<NaiveDateTime> for FbTimestamp {
    fn from(dt: NaiveDateTime) -> Self {
        FbTimestamp::new(from_naive_date(dt.date()), from_naive_time(dt.time()))
    }
}

impl From<NaiveDate> for FbTimestamp {
    /// The date at midnight
    fn from(date: NaiveDate) -> Self {
        FbTimestamp::new(from_naive_date(date), 0)
    }
}

impl ZonedTimestamp {
    /// Convert the Firebird UTC day and ticks to a UTC date and time.
    pub fn utc(self) -> Result<NaiveDateTime, FbError> {
        let ts = self.utc_timestamp();
        let date = to_naive_date(ts.date)
            .map_err(|_| FbError::from("Invalid Firebird zoned timestamp date"))?;
        let time = to_naive_time(ts.time)
            .map_err(|_| FbError::from("Invalid Firebird zoned timestamp time"))?;
        Ok(date.and_time(time))
    }
}

/// Fallibly convert a Firebird numeric day to a [`NaiveDate`].
///
/// Returns an [`FbError`] if `date` falls outside the range supported by `chrono`.
pub fn try_decode_date(date: ibase::ISC_DATE) -> Result<NaiveDate, FbError> {
    to_naive_date(date)
}

/// Convert a numeric day to a date. (Ported from the firebird source)
///
/// Unlike [`ColumnToVal::to_val`] and `NaiveDate::try_from(FbTimestamp)`, this
/// helper panics on out-of-range values; prefer [`try_decode_date`] for fallible
/// conversion.
///
/// # Panics
/// If the day is outside of the range supported by `chrono`.
pub fn decode_date(date: ibase::ISC_DATE) -> NaiveDate {
    try_decode_date(date).expect("Firebird date out of range")
}

/// Convert a date to a numeric day. (Ported from the firebird source)
pub fn encode_date(date: NaiveDate) -> ibase::ISC_DATE {
    from_naive_date(date)
}

/// Fallibly convert a Firebird numeric time to a [`NaiveTime`].
///
/// Returns an [`FbError`] if `time` is not a valid time of day (`>= 24h`).
pub fn try_decode_time(time: ibase::ISC_TIME) -> Result<NaiveTime, FbError> {
    to_naive_time(time)
}

/// Convert a numeric time to a time of day. (Ported from the firebird source)
///
/// Unlike [`ColumnToVal::to_val`] and `NaiveTime::try_from(FbTimestamp)`, this
/// helper panics on invalid times; prefer [`try_decode_time`] for fallible
/// conversion.
///
/// # Panics
/// If the time is not a valid time of day.
pub fn decode_time(time: ibase::ISC_TIME) -> NaiveTime {
    try_decode_time(time).expect("Firebird time out of range")
}

/// Convert a time of day to a numeric time. (Ported from the firebird source)
pub fn encode_time(time: NaiveTime) -> ibase::ISC_TIME {
    from_naive_time(time)
}

/// Fallibly convert a Firebird numeric timestamp to a [`NaiveDateTime`].
///
/// Returns an [`FbError`] if the date or time component is out of range.
pub fn try_decode_timestamp(ts: ibase::ISC_TIMESTAMP) -> Result<NaiveDateTime, FbError> {
    FbTimestamp::from(ts).try_into()
}

/// Convert a numeric timestamp to a DateTime.
///
/// Unlike [`ColumnToVal::to_val`] and `NaiveDateTime::try_from(FbTimestamp)`,
/// this helper panics on out-of-range values; prefer [`try_decode_timestamp`]
/// for fallible conversion.
///
/// # Panics
/// If the timestamp is outside of the range supported by `chrono`.
pub fn decode_timestamp(ts: ibase::ISC_TIMESTAMP) -> NaiveDateTime {
    decode_date(ts.timestamp_date).and_time(decode_time(ts.timestamp_time))
}

/// Convert a DateTime to a numeric timestamp
pub fn encode_timestamp(dt: NaiveDateTime) -> ibase::ISC_TIMESTAMP {
    FbTimestamp::from(dt).into()
}

impl IntoParam for NaiveDateTime {
    fn into_param(self) -> SqlType {
        SqlType::Timestamp(self.into())
    }
}

impl IntoParam for NaiveDate {
    fn into_param(self) -> SqlType {
        // Mimics firebird conversion
        SqlType::Timestamp(self.into())
    }
}

impl IntoParam for NaiveTime {
    fn into_param(self) -> SqlType {
        // Mimics firebird conversion
        chrono::Utc::now().date_naive().and_time(self).into_param()
    }
}

impl ColumnToVal<NaiveDate> for Column {
    fn to_val(self) -> Result<NaiveDate, FbError> {
        match self.value {
            SqlType::Timestamp(ts) => ts.try_into(),

            SqlType::Null => Err(err_column_null("NaiveDate")),

            col => err_type_conv(col, "NaiveDate"),
        }
    }
}

impl ColumnToVal<NaiveTime> for Column {
    fn to_val(self) -> Result<NaiveTime, FbError> {
        match self.value {
            SqlType::Timestamp(ts) => ts.try_into(),

            SqlType::Null => Err(err_column_null("NaiveTime")),

            col => err_type_conv(col, "NaiveTime"),
        }
    }
}

impl ColumnToVal<NaiveDateTime> for Column {
    fn to_val(self) -> Result<NaiveDateTime, FbError> {
        match self.value {
            SqlType::Timestamp(ts) => ts.try_into(),

            SqlType::Null => Err(err_column_null("NaiveDateTime")),

            col => err_type_conv(col, "NaiveDateTime"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let dt = NaiveDate::from_ymd_opt(2010, 10, 10)
            .unwrap()
            .and_hms_micro_opt(10, 11, 12, 123_400)
            .unwrap();

        let ts = FbTimestamp::from(dt);
        assert_eq!(ts.date_parts(), (2010, 10, 10));
        assert_eq!(ts.time_parts(), (10, 11, 12, 1_234));
        assert_eq!(NaiveDateTime::try_from(ts).unwrap(), dt);
        assert_eq!(ts.to_string(), dt.to_string());
        assert_eq!(decode_timestamp(encode_timestamp(dt)), dt);
    }

    #[test]
    fn date_param_is_midnight() {
        let date = NaiveDate::from_ymd_opt(2009, 8, 7).unwrap();
        match date.into_param() {
            SqlType::Timestamp(ts) => {
                assert_eq!(ts.date_parts(), (2009, 8, 7));
                assert_eq!(ts.time, 0);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn zoned_utc() {
        let zoned = ZonedTimestamp {
            utc_date: 0,
            utc_time: 3_600 * ibase::ISC_TIME_SECONDS_PRECISION,
            zone_id: 0,
            offset_minutes: 0,
        };
        let expected = NaiveDate::from_ymd_opt(1858, 11, 17)
            .unwrap()
            .and_hms_opt(1, 0, 0)
            .unwrap();
        assert_eq!(zoned.utc().unwrap(), expected);
    }

    #[test]
    fn try_decode_rejects_out_of_range() {
        let dt = NaiveDate::from_ymd_opt(2024, 2, 29)
            .unwrap()
            .and_hms_opt(23, 59, 59)
            .unwrap();
        let raw = encode_timestamp(dt);
        assert_eq!(try_decode_date(raw.timestamp_date).unwrap(), dt.date());
        assert_eq!(try_decode_time(raw.timestamp_time).unwrap(), dt.time());
        assert_eq!(try_decode_timestamp(raw).unwrap(), dt);

        assert!(try_decode_date(i32::MAX).is_err());
        let bad_time = 86_400 * ibase::ISC_TIME_SECONDS_PRECISION;
        assert!(try_decode_time(bad_time).is_err());
        let bad_ts = ibase::ISC_TIMESTAMP {
            timestamp_date: 0,
            timestamp_time: bad_time,
        };
        assert!(try_decode_timestamp(bad_ts).is_err());
    }
}
