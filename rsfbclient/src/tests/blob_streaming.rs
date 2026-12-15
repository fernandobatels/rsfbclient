mk_tests_default! {
    use crate::{
        BlobFetchMode, BlobReadOptions, BlobReference, FbError, Queryable, SimpleConnection,
    };

    #[test]
    fn retaining_keeps_scalar_pages_with_deferred_fetch_enabled() -> Result<(), FbError> {
        let mut conn: SimpleConnection = cbuilder().connect()?.into();
        for commit in [true, false] {
            conn.begin_transaction()?;
            conn.set_blob_fetch_mode(BlobFetchMode::Deferred)?;
            let mut query = conn.query_paged(
                "select 1 as id from rdb$database union all select 2 from rdb$database order by 1",
                vec![],
            )?;
            let (rows, more) = query.fetch(1)?;
            assert!(more);
            assert_eq!(rows[0].get::<i32>(0)?, 1);
            let cursor = query.pause();
            conn.set_blob_fetch_mode(BlobFetchMode::Eager)?;
            if commit { conn.commit_retaining()?; } else { conn.rollback_retaining()?; }
            let (rows, more) = conn.resume_paged_query(cursor).fetch(1)?;
            assert!(!more);
            assert_eq!(rows[0].get::<i32>(0)?, 2);
            conn.rollback()?;
        }
        Ok(())
    }

    #[test]
    fn streams_deferred_binary_blobs_in_the_owning_transaction() -> Result<(), FbError> {
        let mut conn: SimpleConnection = cbuilder().connect()?.into();
        let sql = "SELECT CAST(? AS BLOB SUB_TYPE BINARY) FROM RDB$DATABASE";
        let payload: Vec<u8> = (0..97).collect::<Vec<_>>().repeat(2300);
        assert!(conn.set_blob_fetch_mode(BlobFetchMode::Deferred).is_err());
        let eager: Option<(Vec<u8>,)> = conn.query_first(sql, (payload.clone(),))?;
        assert_eq!(eager.unwrap().0, payload);

        conn.begin_transaction()?;
        assert_eq!(conn.set_blob_fetch_mode(BlobFetchMode::Deferred)?, BlobFetchMode::Eager);
        let (locator,): (BlobReference,) = conn.query_first(sql, (payload.clone(),))?.unwrap();
        assert!(!locator.is_text());
        let mut blob = conn.blob(locator)?;
        let mut preview = Vec::new();
        let limited = blob.stream_to(
            BlobReadOptions { max_bytes: Some(111), text_utf8: false },
            &mut preview,
            &mut || false,
        )?;
        assert_eq!(preview, payload[..111]);
        assert_eq!(limited.bytes, 111);
        assert!(!limited.complete);

        let mut sink = Vec::new();
        assert!(blob.stream_to(BlobReadOptions::default(), &mut sink, &mut || true).is_err());
        assert!(sink.is_empty());
        struct RejectWrites;
        impl std::io::Write for RejectWrites {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::ErrorKind::BrokenPipe.into())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        assert!(blob.stream_to(BlobReadOptions::default(), &mut RejectWrites, &mut || false).is_err());
        let all = blob.stream_to(BlobReadOptions::default(), &mut sink, &mut || false)?;
        assert_eq!(all.bytes, payload.len() as u64);
        assert!(all.complete);
        assert_eq!(sink, payload);
        drop(blob);

        let mut other: SimpleConnection = cbuilder().connect()?.into();
        other.begin_transaction()?;
        assert!(other.blob(locator).is_err());
        other.rollback()?;
        conn.rollback_retaining()?;
        assert!(conn.blob(locator).is_err());
        conn.rollback()?;
        assert!(conn.blob(locator).is_err());
        let eager: Option<(Vec<u8>,)> = conn.query_first(sql, (payload.clone(),))?;
        assert_eq!(eager.unwrap().0, payload);
        Ok(())
    }

    #[test]
    fn typed_transaction_binds_only_its_own_blob_locators() -> Result<(), FbError> {
        let mut conn = cbuilder().connect()?;
        conn.begin_transaction()?;
        conn.set_blob_fetch_mode(BlobFetchMode::Deferred)?;
        let sql = "SELECT CAST('owned' AS BLOB SUB_TYPE BINARY) FROM RDB$DATABASE";
        let (locator,): (BlobReference,) = conn.query_first(sql, ())?.unwrap();
        conn.with_transaction(|tx| {
            let mut bytes = Vec::new();
            tx.blob(locator)?.stream_to(BlobReadOptions::default(), &mut bytes, &mut || false)?;
            assert_eq!(bytes, b"owned");
            Ok(())
        })?;
        conn.commit()?;
        conn.begin_transaction()?;
        assert!(conn.blob(locator).is_err());
        conn.rollback()
    }

    #[test]
    fn retaining_a_transaction_invalidates_paused_deferred_blob_cursors() -> Result<(), FbError> {
        let mut conn: SimpleConnection = cbuilder().connect()?.into();
        conn.begin_transaction()?;
        conn.set_blob_fetch_mode(BlobFetchMode::Deferred)?;
        let mut page = conn.query_paged(
            "SELECT CAST('abc' AS BLOB SUB_TYPE BINARY) FROM RDB$DATABASE UNION ALL              SELECT CAST('def' AS BLOB SUB_TYPE BINARY) FROM RDB$DATABASE",
            Vec::new(),
        )?;
        let (rows, more) = page.fetch(1)?;
        assert!(more);
        let blob: BlobReference = rows[0].get(0)?;
        let paused = page.pause();
        assert_eq!(conn.set_blob_fetch_mode(BlobFetchMode::Eager)?, BlobFetchMode::Deferred);
        let mut sink = Vec::new();
        conn.blob(blob)?.stream_to(BlobReadOptions::default(), &mut sink, &mut || false)?;
        assert_eq!(sink, b"abc");
        conn.commit_retaining()?;
        assert!(conn.resume_paged_query(paused).fetch(1).is_err());
        assert!(conn.blob(blob).is_err());
        conn.rollback()
    }

    #[test]
    fn streams_transcoded_text_and_keeps_null_distinct_from_empty() -> Result<(), FbError> {
        let mut conn: SimpleConnection = cbuilder().charset(crate::charset::ISO_8859_1).connect()?.into();
        conn.begin_transaction()?;
        conn.set_blob_fetch_mode(BlobFetchMode::Deferred)?;
        conn.with_query_cursor(
            "SELECT CAST('té' AS BLOB SUB_TYPE TEXT CHARACTER SET ISO8859_1),              CAST('' AS BLOB SUB_TYPE BINARY), CAST(NULL AS BLOB SUB_TYPE BINARY) FROM RDB$DATABASE",
            |_, cursor| {
                let row = cursor.fetch()?.unwrap();
                let blob: BlobReference = row.get(0)?;
                assert!(blob.is_text());
                let mut raw = Vec::new();
                cursor.blob(blob)?.stream_to(BlobReadOptions::default(), &mut raw, &mut || false)?;
                assert_eq!(raw, b"t\xe9");
                let mut utf8 = Vec::new();
                cursor.blob(blob)?.stream_to(
                    BlobReadOptions { text_utf8: true, max_bytes: None },
                    &mut utf8,
                    &mut || false,
                )?;
                assert_eq!(utf8, "té".as_bytes());
                let empty: BlobReference = row.get(1)?;
                let mut sink = Vec::new();
                let summary = cursor.blob(empty)?.stream_to(BlobReadOptions::default(), &mut sink, &mut || false)?;
                assert!(summary.complete);
                assert!(sink.is_empty());
                assert_eq!(row.get::<Option<BlobReference>>(2)?, None);
                Ok(())
            },
        )?;
        conn.rollback()
    }
}
