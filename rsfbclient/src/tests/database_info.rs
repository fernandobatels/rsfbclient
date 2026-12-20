//! The database information a health check reads, in one request.
mk_tests_default! {
    use crate::{prelude::*, EngineVersion, FbError, SimpleConnection, SystemInfos};
    use rsfbclient_core::{dbinfo::parse_db_info, ibase};

    #[test]
    fn database_info_decodes_the_header_and_the_counters() -> Result<(), FbError> {
        let mut conn = cbuilder().connect()?;
        let info = conn.database_info()?;

        let page_size = info.page_size.expect("every server answers the page size");
        assert!(page_size.is_power_of_two() && page_size >= 1024, "{page_size}");
        let ods = info.ods_major.expect("every server answers the ODS");
        assert!(ods >= 11, "ODS {ods}");
        assert!(info.ods_minor.is_some());
        assert_eq!(info.sql_dialect, Some(3));

        let oldest = info.oldest_transaction.expect("oldest transaction");
        let active = info.oldest_active.expect("oldest active");
        let next = info.next_transaction.expect("next transaction");
        assert!(oldest <= active && active <= next, "{oldest} {active} {next}");
        assert!(info.attachment_id.is_some());
        assert!(info.creation_date.is_some());
        assert!(!info.user_names.is_empty(), "this attachment is listed");
        assert!(!info.versions.is_empty());
        if conn.server_engine()? >= EngineVersion::V3 {
            assert!(info.versions.iter().any(|v| v.contains("Firebird")), "{:?}", info.versions);
        }

        // The raw reply is the stream the fields came from.
        assert_eq!(info.raw.last(), Some(&(ibase::isc_info_end as u8)));
        let items = parse_db_info(&info.raw);
        assert!(!items.is_empty());

        conn.close()
    }

    #[test]
    fn database_info_counts_this_attachment_reads() -> Result<(), FbError> {
        let mut conn = cbuilder().connect()?;
        let before = conn.database_info()?;
        let _: Vec<(String,)> = conn.query("SELECT RDB$RELATION_NAME FROM RDB$RELATIONS", ())?;
        let after = conn.database_info()?;
        assert!(after.fetches >= before.fetches, "{:?} {:?}", before.fetches, after.fetches);
        assert_eq!(after.attachment_id, before.attachment_id);
        conn.close()
    }

    #[test]
    fn simple_connection_reads_it_inside_a_transaction() -> Result<(), FbError> {
        let mut conn: SimpleConnection = cbuilder().connect()?.into();
        conn.begin_transaction()?;
        let current = "SELECT CURRENT_TRANSACTION FROM RDB$DATABASE";
        let before: Option<(i64,)> = conn.query_first(current, ())?;
        let info = conn.database_info()?;
        assert!(info.page_size.is_some());
        // Asking does not start, end or change the open transaction.
        assert_eq!(conn.query_first::<_, (i64,)>(current, ())?, before);
        conn.rollback()?;
        conn.close()
    }
}
