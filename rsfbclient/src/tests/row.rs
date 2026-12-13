//!
//! Rust Firebird Client
//!
//! Fetched rows tests
//!

mk_tests_default! {
    use crate::{prelude::*, FbError, Row, EngineVersion, SystemInfos};
    use rsfbclient_core::ColumnToVal;
    use std::str;
    use rand::{distributions::Standard, Rng};

    #[test]
    fn completed_rows_are_delivered_before_a_fetch_error() -> Result<(), FbError> {
        let mut conn = cbuilder().connect()?;
        for blob in [false, true] {
            let sql = if blob {
                "EXECUTE BLOCK RETURNS (N INT, B BLOB SUB_TYPE TEXT) AS BEGIN N=7;B='first';SUSPEND;N=8;B='second';SUSPEND;N=1/0;SUSPEND;END"
            } else {
                "EXECUTE BLOCK RETURNS (N INT) AS BEGIN N=7;SUSPEND;N=8;SUSPEND;N=1/0;SUSPEND;END"
            };
            let mut rows = conn.query_iter::<_, Row>(sql, ())?;
            for expected in [7i32, 8] { assert_eq!(rows.next().unwrap()?.get::<i32>(0)?, expected); }
            assert!(matches!(rows.next(), Some(Err(FbError::Sql { .. }))));
            drop(rows);
            assert_eq!(conn.query_first::<_, (i32,)>("SELECT 42 FROM RDB$DATABASE", ())?, Some((42,)));
        }
        Ok(())
    }

    #[test]
    fn complete_column_aliases() -> Result<(), FbError> {
        let mut conn = cbuilder().connect()?;
        if conn.server_engine()? < EngineVersion::V4 { return Ok(()); }
        for alias in ["a".repeat(31), "a".repeat(63), "Ж".repeat(63), format!("{}Ж", "a".repeat(30))] {
            let row: Row = conn.query_first(&format!("SELECT 1 AS \"{alias}\", 2 AS \"{alias}\" FROM RDB$DATABASE"), ())?.unwrap();
            assert_eq!(row.cols.len(), 2);
            for column in row.cols { assert_eq!(&*column.name, alias); }
        }
        Ok(())
    }

    #[test]
    fn execute2_without_output_keeps_the_connection_synchronized() -> Result<(), FbError> {
        let mut conn = cbuilder().connect()?;
        let row: Row = conn.execute_returnable("EXECUTE BLOCK AS BEGIN END", ())?;
        assert!(row.cols.is_empty());
        let failure = conn.execute_returnable::<_, Row>("EXECUTE BLOCK RETURNS (N INT) AS BEGIN N=1/0; END", ());
        assert!(matches!(failure, Err(FbError::Sql { .. })));
        assert_eq!(conn.query_first::<_, (i32,)>("SELECT 42 FROM RDB$DATABASE", ())?, Some((42,)));
        Ok(())
    }

    #[test]
    fn long_sql_is_never_truncated_to_a_u16_length() -> Result<(), FbError> {
        let mut conn = cbuilder().connect()?;
        if conn.server_engine()? <= EngineVersion::V2 { return Ok(()); }
        for padding in [65535, 65536, 200000] {
            let sql = format!("{}SELECT 42 FROM RDB$DATABASE", " ".repeat(padding));
            assert_eq!(conn.query_first::<_, (i32,)>(&sql, ())?, Some((42,)));
            conn.with_transaction(|tr| tr.execute_immediate(&format!("{}EXECUTE BLOCK AS BEGIN END", " ".repeat(padding))))?;
        }
        Ok(())
    }

    // Batch-fetch regression (FB_FETCH_BATCH in the pure_rust backend): fetch
    // more rows than one batch to CROSS batch boundaries. Validates count AND
    // order — order catches any framing drift between op_fetch responses
    // (batch continuation, end-of-batch, end-of-cursor).
    #[test]
    fn fetch_batches_crossing_boundary() -> Result<(), FbError> {
        let mut conn = cbuilder().connect()?;

        // Generate 1..=500 without needing a table (crosses the default batch of 200).
        let sql = "EXECUTE BLOCK RETURNS (n int) AS
                   DECLARE i int = 0;
                   BEGIN
                     WHILE (i < 500) DO BEGIN
                       i = i + 1;
                       n = i;
                       SUSPEND;
                     END
                   END";

        let rows: Vec<(i32,)> = conn.query(sql, ())?;

        assert_eq!(500, rows.len());
        for (idx, (n,)) in rows.iter().enumerate() {
            assert_eq!(idx as i32 + 1, *n);
        }

        Ok(())
    }

    #[test]
    fn execute_affected_rows() -> Result<(), FbError> {
        let mut conn = cbuilder().connect()?;

        conn.execute("DROP TABLE EAFFECTEDROW", ()).ok();
        conn.execute("CREATE TABLE EAFFECTEDROW (id int)", ())?;

        let affected = conn.execute("insert into EAFFECTEDROW (id) values (10)", ())?;
        assert_eq!(1, affected);

        let affected = conn.execute("insert into EAFFECTEDROW (id) select 11 from RDB$DATABASE union all select 12 from RDB$DATABASE", ())?;
        assert_eq!(2, affected);

        let affected = conn.execute("update EAFFECTEDROW set id = 50", ())?;
        assert_eq!(3, affected);

        let affected = conn.execute("delete from EAFFECTEDROW", ())?;
        assert_eq!(3, affected);

        Ok(())
    }

    #[test]
    fn native_error_messages_keep_the_complete_utf8_text() -> Result<(), FbError> {
        let mut conn = cbuilder().connect()?;
        let message = format!("{}-END", "Ж".repeat(300));
        // Firebird 2.5 truncates its PSQL stack server-side at 1 KiB.
        // Newer engines must still exercise fb_interpret buffer growth past 1 KiB.
        let depth = if conn.server_engine()? <= EngineVersion::V2 { 8 } else { 30 };
        conn.with_transaction(|tr| {
            tr.execute_immediate("CREATE EXCEPTION LONG_MESSAGE_TEST 'test'")?;
            let error = tr.execute_immediate(&format!("EXECUTE BLOCK AS BEGIN EXCEPTION LONG_MESSAGE_TEST '{message}'; END")).unwrap_err();
            assert!(error.to_string().contains(&message), "{error}");
            tr.execute_immediate("CREATE PROCEDURE NATIVE_LONG_STACK_TEST (N INTEGER) AS BEGIN IF (N = 0) THEN EXCEPTION LONG_MESSAGE_TEST; ELSE EXECUTE PROCEDURE NATIVE_LONG_STACK_TEST (N - 1); END")?;
            let error = tr.execute_immediate(&format!("EXECUTE PROCEDURE NATIVE_LONG_STACK_TEST({depth})")).unwrap_err().to_string();
            assert!(error.matches("NATIVE_LONG_STACK_TEST").count() == depth + 1, "{error}");
            tr.execute_immediate("DROP PROCEDURE NATIVE_LONG_STACK_TEST")?;
            tr.execute_immediate("DROP EXCEPTION LONG_MESSAGE_TEST")?;
            Ok(())
        })
    }

    #[test]
    fn execute_procedure() -> Result<(), FbError> {
        let mut conn = cbuilder().connect()?;

        if conn.server_engine()? <= EngineVersion::V2 {
            return Ok(());
        }

        let ddl_procedure = "create or alter procedure get_value()
                                returns (val int not null)
                                as
                                begin
                                    val = 150;
                                    suspend;
                                end;";
        conn.execute(ddl_procedure, ())?;

        // Using select
        let (val,): (i32,) = conn.query_first("select p.val from get_value p", ())?
            .unwrap();
        assert_eq!(150, val);

        // Using exec proc
        let (val,): (i32,) = conn.execute_returnable("execute procedure get_value", ())?;
        assert_eq!(150, val);

        Ok(())
    }

    #[test]
    #[allow(clippy::float_cmp)]
    fn execute_block() -> Result<(), FbError> {
        let mut conn = cbuilder().connect()?;

        let sql = "execute block (x double precision = ?, y double precision = ?)
                    returns (gmean double precision)
                    as
                    begin
                        gmean = sqrt(x*y);
                        suspend;
                    end";

        // with execute_returnable
        let (sqrt,): (f64,) = conn.execute_returnable(sql, (10, 20))?;
        assert_eq!(14.142135623730951, sqrt);

        // with query
        let (sqrt,): (f64,) = conn.query_first(sql, (10, 20))?
            .unwrap();
        assert_eq!(14.142135623730951, sqrt);

        Ok(())
    }

    #[test]
    fn insert_returning() -> Result<(), FbError> {
        let mut conn = cbuilder().connect()?;

        conn.execute("DROP TABLE RINSERT_RETURNING", ()).ok();
        conn.execute("CREATE TABLE RINSERT_RETURNING (id int, name varchar(10))", ())?;

        let returning: (i32, String,) = conn.execute_returnable("insert into rinsert_returning (id, name) values (10, 'abc 132') returning id, name", ())?;

        assert_eq!((10, "abc 132".to_string(),), returning);

        conn.with_transaction(|tr| {
            let id: (i32,) = tr.execute_returnable("insert into rinsert_returning (id) values (11) returning id", ())?;

            assert_eq!((11,), id);

            Ok(())
        })?;

        Ok(())
    }

    #[test]
    #[allow(clippy::bool_assert_comparison)]
    fn boolean() -> Result<(), FbError> {
        let mut conn = cbuilder().connect()?;

        if conn.server_engine()? <= EngineVersion::V2 {
            return Ok(());
        }

        let (a, b,): (bool, bool,) = conn.query_first("select false, true from rdb$database;", ())?
            .unwrap();

        assert_eq!(false, a);
        assert_eq!(true, b);

        Ok(())
    }

    #[test]
    fn blob_binary_subtype() -> Result<(), FbError> {
        let mut conn = cbuilder().connect()?;

        let (a,): (Vec<u8>,) = conn.query_first("select cast(x'61626320c3a462c3a720313233' as blob SUB_TYPE 0) from rdb$database;", ())?
            .unwrap();

        assert_eq!(13, a.len());
        assert_eq!("abc äbç 123", str::from_utf8(&a).expect("Invalid UTF-8 sequence"));

        Ok(())
    }

    #[test]
    fn blob_text_subtype() -> Result<(), FbError> {
        let mut conn = cbuilder().connect()?;

        let (a,): (String,) = conn.query_first("select cast('abc äbç 123' as BLOB sub_type 1) from rdb$database", ())?
            .unwrap();

        assert_eq!("abc äbç 123", a);

        // With a big string....

        let (b,): (String,) = conn.query_first("select cast('Mussum Ipsum, cacilds vidis litro abertis. Admodum accumsan disputationi eu sit. Vide electram sadipscing et per. Delegadis gente finis, bibendum egestas augue arcu ut est. Paisis, filhis, espiritis santis. Quem manda na minha terra sou euzis!' as BLOB sub_type 1) from rdb$database", ())?
            .unwrap();

        assert_eq!("Mussum Ipsum, cacilds vidis litro abertis. Admodum accumsan disputationi eu sit. Vide electram sadipscing et per. Delegadis gente finis, bibendum egestas augue arcu ut est. Paisis, filhis, espiritis santis. Quem manda na minha terra sou euzis!", b);


        Ok(())
    }

    #[test]
    fn big_blob_binary() -> Result<(), FbError> {
        let mut conn = cbuilder().connect()?;

        let rvec: Vec<u8> = rand::thread_rng()
            .sample_iter(Standard)
            .take(1024 * 1024)
            .collect();

        conn.execute("DROP TABLE RBIGBLOBBIN", ()).ok();
        conn.execute("CREATE TABLE RBIGBLOBBIN (content blob sub_type 0)", ())?;

        conn.execute("insert into rbigblobbin (content) values (?)", (&rvec,))?;

        let (s,): (Vec<u8>,) = conn.query_first("select content from rbigblobbin", ())?.unwrap();

        assert_eq!(rvec, s);

        Ok(())
    }

    #[test]
    fn big_blob_text() -> Result<(), FbError> {
        let mut conn = cbuilder().connect()?;

        let rstr: String = rand::thread_rng()
            .sample_iter::<char, _>(Standard)
            .take(1024 * 1024)
            .collect();

        conn.execute("DROP TABLE RBIGBLOBTEXT", ()).ok();
        conn.execute("CREATE TABLE RBIGBLOBTEXT (content blob sub_type 1 character set utf8)", ())?;

        conn.execute("insert into rbigblobtext (content) values (?)", (&rstr,))?;

        let (s,): (String,) = conn.query_first("select content from rbigblobtext", ())?.unwrap();

        assert_eq!(rstr, s);

        Ok(())
    }

    #[test]
    fn custom_negative_blob_subtypes_preserve_binary_data() -> Result<(), FbError> {
        let mut conn = cbuilder().connect()?;
        for subtype in [i16::MIN, -1, 0] {
            // Small values can be inlined by protocol 19; large ones use BLOB reads.
            for length in [7, 100_000] {
                let payload: Vec<u8> = [0u8, 255, 128, 0, 1, 2, 3].into_iter().cycle().take(length).collect();
                let sql = format!("SELECT CAST(? AS BLOB SUB_TYPE {subtype}) FROM RDB$DATABASE");
                let (actual,): (Vec<u8>,) = conn.query_first(&sql, (&payload,))?.unwrap();
                assert_eq!(actual, payload, "subtype {subtype}, length {length}");
                let sql = format!("SELECT CAST(NULL AS BLOB SUB_TYPE {subtype}) FROM RDB$DATABASE");
                let (actual,): (Option<Vec<u8>>,) = conn.query_first(&sql, ())?.unwrap();
                assert_eq!(actual, None);
            }
        }
        let (text,): (String,) = conn.query_first("SELECT CAST('text' AS BLOB SUB_TYPE TEXT) FROM RDB$DATABASE", ())?.unwrap();
        assert_eq!(text, "text");
        Ok(())
    }

    #[test]
    fn blob_custom_subtype() -> Result<(), FbError> {
        let mut conn = cbuilder().connect()?;

        let (a,): (Option<Vec<u8>>,) = conn.query_first("select cast(null as blob SUB_TYPE -1) from rdb$database;", ())?
            .unwrap();

        assert_eq!(None, a);

        Ok(())
    }

    // fernandobatels/rsfbclient#197: reading a text blob that has a character set through
    // `cast(... as blob sub_type 0)` on a UTF8 connection to Firebird 5.0.3+ never reaches
    // isc_segstr_eof in fbclient (FirebirdSQL/firebird#9234). The driver must return an
    // error instead of reading memory until the process dies, and the connection must
    // stay usable afterwards.
    #[test]
    fn blob_cast_to_binary_from_text_with_charset() -> Result<(), FbError> {
        let mut conn = cbuilder().connect()?;

        conn.execute("DROP TABLE RBLOBCASTBIN", ()).ok();
        conn.execute("CREATE TABLE RBLOBCASTBIN (content blob sub_type 1 character set iso8859_1)", ())?;
        conn.execute("insert into rblobcastbin (content) values ('ABCDEFGHIJ')", ())?;

        let read = conn.query_first::<_, (Vec<u8>,)>("select cast(content as blob sub_type 0) from rblobcastbin", ());
        match read {
            Ok(row) => assert_eq!(Some((b"ABCDEFGHIJ".to_vec(),)), row),
            Err(FbError::Other(msg)) => assert!(msg.contains("issues/197"), "unexpected error: {}", msg),
            Err(e) => return Err(e),
        }

        let (one,): (i32,) = conn.query_first("select 1 from rdb$database", ())?.unwrap();
        assert_eq!(1, one);

        Ok(())
    }

    // A text blob the server transliterates to the connection charset (iso8859_1 column
    // read on the UTF8 connection) must still come whole: the bounds that stop a runaway
    // read must not stop a healthy one.
    #[test]
    fn big_blob_text_transliterated() -> Result<(), FbError> {
        let mut conn = cbuilder().connect()?;

        // About 300 KB of text with accents: 1 byte per char in iso8859_1, up to 2 in UTF-8
        let text: String = "Ação, café, maçã, pingüim, Übergröße. ".repeat(8000);

        conn.execute("DROP TABLE RBIGBLOBLATIN", ()).ok();
        conn.execute("CREATE TABLE RBIGBLOBLATIN (content blob sub_type 1 character set iso8859_1)", ())?;

        conn.execute("insert into rbigbloblatin (content) values (?)", (&text,))?;

        let (s,): (String,) = conn.query_first("select content from rbigbloblatin", ())?.unwrap();

        assert_eq!(text, s);

        Ok(())
    }

    #[test]
    #[cfg(feature = "chrono")]
    fn dates() -> Result<(), FbError> {
        use chrono::{NaiveDate, NaiveDateTime, NaiveTime};

        let mut conn = cbuilder().connect()?;

        let (a, b, c): (NaiveDate, NaiveDateTime, NaiveTime) = conn
                .query_first(
                    "select cast('2010-10-10' as date), cast('2010-10-10 10:10:10' as TIMESTAMP), cast('10:10:10' as TIME) from rdb$database",
                    (),
                )?
                .unwrap();
        let day = NaiveDate::from_ymd_opt(2010, 10, 10).unwrap();
        assert_eq!(day, a);
        assert_eq!(day.and_hms_opt(10, 10, 10).unwrap(), b);
        assert_eq!(NaiveTime::from_hms_opt(10, 10, 10).unwrap(), c);

        Ok(())
    }

    #[test]
    #[cfg(feature = "jiff")]
    fn dates_jiff() -> Result<(), FbError> {
        use jiff::civil::{date, time, Date, DateTime, Time};

        let mut conn = cbuilder().connect()?;

        let (a, b, c): (Date, DateTime, Time) = conn
                .query_first(
                    "select cast('2010-10-10' as date), cast('2010-10-10 10:10:10.1234' as TIMESTAMP), cast('10:10:10' as TIME) from rdb$database",
                    (),
                )?
                .unwrap();
        assert_eq!(date(2010, 10, 10), a);
        assert_eq!(date(2010, 10, 10).at(10, 10, 10, 123_400_000), b);
        assert_eq!(time(10, 10, 10, 0), c);

        Ok(())
    }

    #[test]
    fn dates_fb_timestamp() -> Result<(), FbError> {
        use crate::FbTimestamp;

        let mut conn = cbuilder().connect()?;

        let (a, b, c): (FbTimestamp, FbTimestamp, FbTimestamp) = conn
                .query_first(
                    "select cast('2010-10-10' as date), cast('2010-10-10 10:10:10.1234' as TIMESTAMP), cast('10:10:10' as TIME) from rdb$database",
                    (),
                )?
                .unwrap();
        assert_eq!(a.date_parts(), (2010, 10, 10));
        assert_eq!(b, FbTimestamp::from_parts(2010, 10, 10, 10, 10, 10, 1_234).unwrap());
        assert_eq!(b.to_string(), "2010-10-10 10:10:10.123400");
        assert_eq!(c.time_parts(), (10, 10, 10, 0));

        Ok(())
    }

    #[test]
    fn strings() -> Result<(), FbError> {
        let mut conn = cbuilder().connect()?;

        let (a, b): (String, String) = conn
            .query_first(
                "select cast('firebird' as varchar(8)), cast('firebird' as char(8)) from rdb$database",
                (),
            )?
            .unwrap();
        assert_eq!("firebird".to_string(), a);
        assert_eq!("firebird".to_string(), b);

        let (a, b): (String, String) = conn
                .query_first(
                    "select cast('firebird' as varchar(10)), cast('firebird' as char(10)) from rdb$database",
                    (),
                )?
                .unwrap();
        assert_eq!("firebird".to_string(), a);
        assert_eq!("firebird  ".to_string(), b);

        Ok(())
    }

    #[test]
    #[cfg(all(feature = "native_client", not(feature = "pure_rust")))]
    fn unsupported_column_drops_prepared_statement_handle() -> Result<(), FbError> {
        let mut conn = cbuilder().connect()?;

        if conn.server_engine()? < EngineVersion::V5 {
            return Ok(());
        }

        for attempt in 0..1_100 {
            let result: Result<Option<(Vec<u8>,)>, FbError> = conn.query_first(
                "select rdb$validation_blr from rdb$fields where 1=0",
                (),
            );
            let error = result.expect_err("Custom positive BLOB subtype must remain unsupported");
            let message = error.to_string();
            assert!(
                message.contains("Unsupported column type (520 2"),
                "unexpected error at attempt {attempt}: {message}"
            );
        }

        let (value,): (i64,) = conn
            .query_first("select 1 from rdb$database", ())?
            .expect("query after prepare errors must return one row");
        assert_eq!(value, 1);

        Ok(())
    }

    #[test]
    #[allow(clippy::float_cmp, clippy::excessive_precision)]
    fn fixed_points() -> Result<(), FbError> {
        let mut conn = cbuilder().connect()?;

        let (a, b): (f32, f32) = conn
            .query_first(
                "select cast(100 as numeric(3, 2)), cast(100 as decimal(3, 2)) from rdb$database",
                (),
            )?
            .unwrap();
        assert_eq!(100.0, a);
        assert_eq!(100.0, b);

        let (a, b): (f32, f32) = conn
                .query_first(
                    "select cast(2358.35321 as numeric(5, 5)), cast(2358.35321 as decimal(5, 5)) from rdb$database",
                    ()
                )?
                .unwrap();
        assert_eq!(2358.35321, a);
        assert_eq!(2358.35321, b);

        let (a, b): (f64, f64) = conn
                .query_first(
                    "select cast(2358.78353211234 as numeric(11, 11)), cast(2358.78353211234 as decimal(11, 11)) from rdb$database",
                    ()
                )?
                .unwrap();
        assert_eq!(2358.78353211234, a);
        assert_eq!(2358.78353211234, b);

        Ok(())
    }

    #[test]
    #[allow(clippy::float_cmp)]
    #[cfg(all(feature = "native_client", not(feature = "pure_rust")))]
    fn int128_and_decimal_28_mapping() -> Result<(), FbError> {
        let mut conn = cbuilder().connect()?;

        if conn.server_engine()? < EngineVersion::V5 {
            return Ok(());
        }

        conn.execute("set bind of int128 to native", ())?;

        let expected_int128 = 123456789012345678901234567890_i128;
        let (positive, negative): (i128, i128) = conn
            .query_first(
                "select cast(123456789012345678901234567890 as int128), cast(-123456789012345678901234567890 as int128) from rdb$database",
                (),
            )?
            .expect("INT128 query must return one row");
        assert_eq!(positive, expected_int128);
        assert_eq!(negative, -expected_int128);

        let (parameter,): (i128,) = conn
            .query_first("select cast(? as int128) from rdb$database", (expected_int128,))?
            .expect("INT128 parameter query must return one row");
        assert_eq!(parameter, expected_int128);

        let (decimal_28, expected_decimal_28): (f64, f64) = conn
            .query_first(
                "select cast(1.2345 as decimal(28,4)), cast(cast(1.2345 as decimal(28,4)) as double precision) from rdb$database",
                (),
            )?
            .expect("DECIMAL(28,4) query must return one row");
        assert_eq!(decimal_28, expected_decimal_28);

        Ok(())
    }

    #[test]
    #[allow(clippy::float_cmp)]
    fn float_points() -> Result<(), FbError> {
        let mut conn = cbuilder().connect()?;

        let (a, b): (f32, f64) = conn
            .query_first(
                "select cast(100 as float), cast(100 as double precision) from rdb$database",
                (),
            )?
            .unwrap();
        assert_eq!(100.0, a);
        assert_eq!(100.0, b);

        let (a, b): (f32, f64) = conn
            .query_first(
                "select cast(2358.35 as float), cast(2358.35 as double precision) from rdb$database",
                (),
            )?
            .unwrap();
        assert_eq!(2358.35, a);
        assert_eq!(2358.35, b);

        // We use fixed values instead of f64::MAX/MIN, because the supported ranges in rust and firebird aren't the same.
        let (min, max): (f64, f64) = conn.query_first("select cast(2.225E-300 as double precision), cast(1.797e300 as double precision) from RDB$DATABASE", ())?
                .unwrap();
        assert_eq!(2.225e-300, min);
        assert_eq!(1.797e300, max);

        // We use fixed values instead of f32::MAX/MIN, because the supported ranges in rust and firebird aren't the same.
        let (min, max): (f32, f32) = conn
            .query_first(
                "select cast(1.175E-38 as float), cast(3.402E38 as float) from RDB$DATABASE",
                (),
            )?
            .unwrap();
        assert_eq!(1.175E-38, min);
        assert_eq!(3.402E38, max);

        Ok(())
    }

    #[test]
    fn ints() -> Result<(), FbError> {
        let mut conn = cbuilder().connect()?;

        let (a, b, c): (i32, i16, i64) = conn
            .query_first(
                "select cast(100 as int), cast(100 as smallint), cast(100 as bigint) from rdb$database",
                (),
            )?
            .unwrap();
        assert_eq!(100, a);
        assert_eq!(100, b);
        assert_eq!(100, c);

        let (a, b, c): (i32, i16, i64) = conn
                .query_first(
                    "select cast(2358 as int), cast(2358 as smallint), cast(2358 as bigint) from rdb$database",
                    ()
                )?
                .unwrap();
        assert_eq!(2358, a);
        assert_eq!(2358, b);
        assert_eq!(2358, c);

        let (min, max): (i64, i64) = conn.query_first("select cast(-9223372036854775808 as bigint), cast(9223372036854775807 as bigint) from RDB$DATABASE", ())?
                .unwrap();
        assert_eq!(i64::MIN, min);
        assert_eq!(i64::MAX, max);

        let (min, max): (i32, i32) = conn
            .query_first(
                "select cast(-2147483648 as int), cast(2147483647 as int) from RDB$DATABASE",
                (),
            )?
            .unwrap();
        assert_eq!(i32::MIN, min);
        assert_eq!(i32::MAX, max);

        let (min, max): (i16, i16) = conn
            .query_first(
                "select cast(-32768 as bigint), cast(32767 as bigint) from RDB$DATABASE",
                (),
            )?
            .unwrap();
        assert_eq!(i16::MIN, min);
        assert_eq!(i16::MAX, max);

        Ok(())
    }

    #[test]
    fn lots_of_columns() -> Result<(), FbError> {
        let mut conn = cbuilder().connect()?;

        let vals = -250..250;

        let sql = format!(
            "select {} from rdb$database",
            vals.clone().fold(String::new(), |mut acc, v| {
                if acc.is_empty() {
                    acc += &format!("{}", v);
                } else {
                    acc += &format!(", {}", v);
                }
                acc
            })
        );

        let resp: Row = conn.query_first(&sql, ())?.expect("No row returned");

        assert_eq!(vals.clone().count(), resp.cols.len());

        for (res, col) in vals.zip(resp.cols) {
            let col: i64 = col.to_val()?;

            assert_eq!(res, col);
        }

        Ok(())
    }
    #[test]
    fn raw_type () -> Result<(), FbError> {
        let mut conn = cbuilder().connect()?;

        let row: Row = conn
            .query_first(
                "select cast('firebird' as varchar(8)), cast('firebird' as char(8)) from rdb$database",
                (),
            )?
            .unwrap();
        assert_eq!(2, row.cols.len());

        assert_eq!(448, row.cols.first().unwrap().raw_type);

        Ok(())
    }
}

/// The zero-copy streaming path only exists on the pure-rust backend, so it
/// cannot be generated for every client like the tests above.
#[cfg(feature = "pure_rust")]
mod raw_stream {
    use crate::{prelude::*, FbError, RawValue, Row, SqlType};

    /// 250 rows (crossing the default fetch batch of 200) with one column of each
    /// type the raw path supports, and every fifth row all null.
    const ROWS: &str = "EXECUTE BLOCK RETURNS (n int, s varchar(20), d double precision,
                                               b boolean, ts timestamp) AS
                        DECLARE i int = 0;
                        BEGIN
                          WHILE (i < 250) DO BEGIN
                            i = i + 1;
                            IF (MOD(i, 5) = 0) THEN BEGIN
                              n = NULL; s = NULL; d = NULL; b = NULL; ts = NULL;
                            END ELSE BEGIN
                              n = i;
                              s = 'ação ' || i;
                              d = CAST(i AS DOUBLE PRECISION) / 4;
                              b = MOD(i, 2) = 0;
                              ts = DATEADD(i SECOND TO TIMESTAMP '2020-01-01 12:00:00');
                            END
                            SUSPEND;
                          END
                        END";

    fn render_column(col: &crate::Column) -> Result<String, FbError> {
        Ok(match &col.value {
            SqlType::Null => "null".to_string(),
            SqlType::Text(t) => t.clone(),
            SqlType::Integer(i) => i.to_string(),
            SqlType::Floating(f) => f.to_string(),
            SqlType::Decimal(d) => d.to_string(),
            SqlType::Boolean(b) => b.to_string(),
            SqlType::Timestamp(ts) => ts.to_string(),
            other => return Err(format!("unexpected column {:?}", other).into()),
        })
    }

    fn render_raw(value: &RawValue) -> Result<String, FbError> {
        Ok(match value {
            RawValue::Null => "null".to_string(),
            RawValue::Octets(bytes) => format!("{bytes:?}"),
            RawValue::Text(bytes) => std::str::from_utf8(bytes)
                .map_err(|e| FbError::from(e.to_string()))?
                .to_string(),
            RawValue::Integer(i) => i.to_string(),
            RawValue::Int128(i) => i.to_string(),
            RawValue::Floating(f) => f.to_string(),
            RawValue::Decimal(d) => d.to_string(),
            RawValue::Boolean(b) => b.to_string(),
            RawValue::Timestamp(ts) => ts.to_string(),
            RawValue::ZonedTime(time) => time.utc_time.to_string(),
            RawValue::ZonedTimestamp(ts) => ts.utc_timestamp().to_string(),
        })
    }

    #[test]
    fn stream_raw_matches_the_column_api() -> Result<(), FbError> {
        let mut conn = crate::builder_pure_rust().connect()?;

        let mut expected: Vec<Vec<String>> = Vec::new();
        for row in conn.query_iter::<(), Row>(ROWS, ())? {
            expected.push(
                row?.cols
                    .iter()
                    .map(render_column)
                    .collect::<Result<_, FbError>>()?,
            );
        }

        let mut streamed: Vec<Vec<String>> = Vec::new();
        conn.stream_raw(ROWS, |row| {
            streamed.push(row.iter().map(render_raw).collect::<Result<_, FbError>>()?);

            Ok(())
        })?;

        assert_eq!(250, streamed.len());
        assert_eq!(expected, streamed);

        // The rows above only prove the two paths agree, so make sure they are not
        // agreeing on nothing: every kind must have shown up.
        assert_eq!(
            vec!["1", "ação 1", "0.25", "false", "2020-01-01 12:00:01"],
            streamed[0]
        );
        assert_eq!(vec!["null"; 5], streamed[4]);

        Ok(())
    }

    #[test]
    fn stream_raw_rejects_blob_columns() -> Result<(), FbError> {
        let mut conn = crate::builder_pure_rust().connect()?;

        let res = conn.stream_raw(
            "select cast('abc' as blob sub_type 1) from rdb$database",
            |_| Ok(()),
        );

        assert!(res.is_err(), "a blob column must not be streamed raw");

        Ok(())
    }
}
