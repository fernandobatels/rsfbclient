//! Firebird 4 introduced DECFLOAT and temporal values with time zones.
mk_tests_default! {
    use crate::{prelude::*, EngineVersion, FbError, Row, SystemInfos};
    use rsfbclient_core::ibase;

    #[test]
    fn exact_zoned_time_round_trips_across_midnight() -> Result<(), FbError> {
        use crate::ZonedTime;
        let mut conn = cbuilder().exact_zoned_times(true).connect()?;
        if conn.server_engine()? < EngineVersion::V4 {
            return Ok(());
        }
        let sql = "select time '01:02:03.1234 +03:00', cast(null as time with time zone) from rdb$database";
        let (time, null): (ZonedTime, Option<ZonedTime>) = conn.query_first(sql, ())?.unwrap();
        assert_eq!(time.utc_time, (22 * 3600 + 2 * 60 + 3) * 10000 + 1234);
        assert_eq!(time.offset_minutes, 180);
        assert!(null.is_none());
        let bind = "select cast(? as time with time zone) from rdb$database";
        assert_eq!(conn.query_first::<_, (ZonedTime,)>(bind, (time,))?, Some((time,)));
        Ok(())
    }

    #[test]
    fn exact_zoned_timestamps_distinguish_the_repeated_local_hour() -> Result<(), FbError> {
        use crate::ZonedTimestamp;
        let mut conn = cbuilder().exact_zoned_timestamps(true).connect()?;
        if conn.server_engine()? < EngineVersion::V4 {
            return Ok(());
        }

        let sql = "SELECT             TIMESTAMP '2024-10-27 00:30:00.1234 UTC' AT TIME ZONE 'Europe/Prague',             TIMESTAMP '2024-10-27 01:30:00.1234 UTC' AT TIME ZONE 'Europe/Prague',             CAST(NULL AS TIMESTAMP WITH TIME ZONE) FROM RDB$DATABASE";
        let (early, late, null): (ZonedTimestamp, ZonedTimestamp, Option<ZonedTimestamp>) =
            conn.query_first(sql, ())?.unwrap();
        assert_eq!(early.zone_id, late.zone_id);
        assert_eq!((early.offset_minutes, late.offset_minutes), (120, 60));
        assert!(null.is_none());
        let expected = chrono::NaiveDate::from_ymd_opt(2024, 10, 27).unwrap()
            .and_hms_micro_opt(0, 30, 0, 123_400).unwrap();
        assert_eq!(early.utc()?, expected);
        assert_eq!(late.utc()? - early.utc()?, chrono::Duration::hours(1));

        let bind = "SELECT CAST(? AS TIMESTAMP WITH TIME ZONE) FROM RDB$DATABASE";
        for value in [early, late] {
            assert_eq!(conn.query_first::<_, (ZonedTimestamp,)>(bind, (value,))?, Some((value,)));
        }
        Ok(())
    }

    #[test]
    fn extended_scalars_keep_server_text_and_original_types() -> Result<(), FbError> {
        let mut conn = cbuilder().connect()?;
        if conn.server_engine()? < EngineVersion::V4 {
            return Ok(());
        }

        let expressions = [
            ("CAST('1234.567890123456' AS DECFLOAT(16))", ibase::SQL_DEC16),
            ("CAST('123456789012345678901234567890.1234' AS DECFLOAT(34))", ibase::SQL_DEC34),
            ("TIME '12:30:00.1234 Europe/Prague'", ibase::SQL_TIME_TZ),
            ("TIMESTAMP '2025-01-01 12:30:00.1234 Europe/Prague'", ibase::SQL_TIMESTAMP_TZ),
            ("CAST(NULL AS DECFLOAT(34))", ibase::SQL_DEC34),
        ];
        for (expression, kind) in expressions {
            let sql = format!(
                "SELECT {expression}, CAST({expression} AS VARCHAR(128)) FROM RDB$DATABASE"
            );
            let row: Row = conn.query_first(&sql, ())?.expect("one row");
            assert_eq!(row.cols[0].raw_type, kind);
            let actual = row.get::<Option<String>>(0)?;
            let expected = row.get::<Option<String>>(1)?;
            if kind == ibase::SQL_TIMESTAMP_TZ {
                // Older engines can render the date differently in an output
                // descriptor and an explicit CAST. Compare the parsed date and
                // the unchanged fractional seconds and time zone separately.
                let actual = actual.as_deref().unwrap();
                let expected = expected.as_deref().unwrap();
                let (actual_date, actual_time) = actual.split_once(' ').unwrap();
                let (expected_date, expected_time) = expected.split_once(' ').unwrap();
                let parse_date = |date: &str| {
                    chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d")
                        .or_else(|_| chrono::NaiveDate::parse_from_str(date, "%d-%b-%Y"))
                        .unwrap()
                };
                assert_eq!(parse_date(actual_date), parse_date(expected_date));
                assert_eq!(actual_time, expected_time);
            } else {
                assert_eq!(actual, expected);
            }
        }

        let exact: (String,) = conn.query_first(
            "SELECT CAST('123456789012345678901234567890.1234' AS DECFLOAT(34)) FROM RDB$DATABASE", (),
        )?.expect("one row");
        assert_eq!(exact.0, "123456789012345678901234567890.1234");
        Ok(())
    }
}
