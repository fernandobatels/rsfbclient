//! The server reports the access plan of a prepared statement without running it.
mk_tests_default! {
    use crate::{prelude::*, FbError, PlanFormat, SimpleConnection};

    #[test]
    fn statement_plan_names_the_index_without_executing() -> Result<(), FbError> {
        let mut conn: SimpleConnection = cbuilder().connect()?.into();
        conn.execute("RECREATE TABLE RSFB_PLAN (ID INTEGER NOT NULL PRIMARY KEY, NAME VARCHAR(20))", ())?;
        let _ = conn.execute("DROP SEQUENCE RSFB_PLAN_PROBE", ());
        conn.execute("CREATE SEQUENCE RSFB_PLAN_PROBE", ())?;

        // GEN_ID would advance the sequence if the statement ran.
        let sql = "SELECT NAME, GEN_ID(RSFB_PLAN_PROBE, 1) FROM RSFB_PLAN WHERE ID = 1";

        let brief = conn.statement_plan(sql, PlanFormat::Brief)?.expect("a select has a plan");
        assert!(brief.starts_with("PLAN"), "{}", brief);
        assert!(brief.contains("RSFB_PLAN"), "{}", brief);
        assert!(brief.contains("INDEX"), "{}", brief);

        let detailed = conn
            .statement_plan(sql, PlanFormat::Detailed)?
            .expect("a select has a plan");
        assert!(detailed.contains("Select Expression"), "{}", detailed);
        assert!(detailed.contains("Unique Scan"), "{}", detailed);

        let (probe,): (i64,) = conn
            .query_first("SELECT GEN_ID(RSFB_PLAN_PROBE, 0) FROM RDB$DATABASE", ())?
            .unwrap();
        assert_eq!(0, probe);

        // DDL has no plan
        assert_eq!(
            None,
            conn.statement_plan("CREATE TABLE RSFB_PLAN_NONE (A INTEGER)", PlanFormat::Brief)?
        );

        // The connection keeps working after the info requests
        let (one,): (i32,) = conn.query_first("SELECT 1 FROM RDB$DATABASE", ())?.unwrap();
        assert_eq!(1, one);

        Ok(())
    }
}
