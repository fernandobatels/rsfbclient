//! Access plans: the plan of a prepared statement, and the plan of the
//! statement that runs, read just before it executes.
mk_tests_default! {
    use crate::{prelude::*, Connection, EngineVersion, FbError, SystemInfos, Transaction};
    use rsfbclient_core::FirebirdClient;

    const TABLE: &str = "RECREATE TABLE RSFB_PLAN (ID INTEGER NOT NULL, NAME VARCHAR(20), \
                         CONSTRAINT RSFB_PLAN_PK PRIMARY KEY (ID))";
    const BY_ID: &str = "SELECT ID, NAME FROM RSFB_PLAN WHERE ID = ?";

    fn setup<C: FirebirdClient>(conn: &mut Connection<C>) -> Result<(), FbError> {
        conn.execute(TABLE, ())?;
        conn.execute("INSERT INTO RSFB_PLAN (ID, NAME) VALUES (1, 'one')", ())?;
        conn.execute("INSERT INTO RSFB_PLAN (ID, NAME) VALUES (2, 'two')", ())?;
        Ok(())
    }

    fn teardown() -> Result<(), FbError> {
        let mut conn = cbuilder().connect()?;
        conn.execute("DROP TABLE RSFB_PLAN", ())?;
        Ok(())
    }

    #[test]
    fn prepared_plan_names_the_index_and_the_scan() -> Result<(), FbError> {
        let mut conn = cbuilder().connect()?;
        setup(&mut conn)?;

        let by_id = conn.statement_plan(BY_ID, false)?;
        let legacy = by_id.plan.expect("a SELECT has a plan");
        assert!(legacy.starts_with("PLAN"), "{legacy}");
        assert!(legacy.contains("RSFB_PLAN_PK"), "{legacy}");

        let full = conn.statement_plan("SELECT * FROM RSFB_PLAN", false)?;
        let legacy = full.plan.expect("a SELECT has a plan");
        assert!(legacy.contains("NATURAL"), "{legacy}");

        if conn.server_engine()? >= EngineVersion::V3 {
            let explained = by_id.explained.expect("Firebird 3+ explains the plan");
            assert!(explained.contains("RSFB_PLAN_PK"), "{explained}");
        } else {
            assert!(by_id.explained.is_none());
        }

        // Named parameters are parsed when asked to.
        let named = conn.statement_plan("SELECT NAME FROM RSFB_PLAN WHERE ID = :id", true)?;
        assert!(named.plan.is_some());

        // Preparing for the plan does not run the statement.
        conn.statement_plan("DELETE FROM RSFB_PLAN", false)?;
        let left: Vec<(i32,)> = conn.query("SELECT ID FROM RSFB_PLAN", ())?;
        assert_eq!(left.len(), 2);

        conn.close()?;
        teardown()
    }

    #[test]
    fn query_with_plan_returns_rows_and_the_plan_that_ran() -> Result<(), FbError> {
        let mut conn = cbuilder().connect()?;
        setup(&mut conn)?;

        let prepared = conn.statement_plan(BY_ID, false)?;
        let (rows, plan): (Vec<(i32, String)>, _) = conn.query_with_plan(BY_ID, (2,))?;
        assert_eq!(rows, vec![(2, "two".to_string())]);
        assert_eq!(plan?, prepared);

        // The second run takes the statement from the cache and still reads
        // its plan.
        let (rows, plan): (Vec<(i32, String)>, _) = conn.query_with_plan(BY_ID, (1,))?;
        assert_eq!(rows, vec![(1, "one".to_string())]);
        assert_eq!(plan?, prepared);

        let (iter, plan) = conn.query_iter_with_plan::<_, (i32, String)>(BY_ID, (1,))?;
        let rows = iter.collect::<Result<Vec<_>, _>>()?;
        assert_eq!(rows.len(), 1);
        assert_eq!(plan?, prepared);

        conn.close()?;
        teardown()
    }

    #[test]
    fn execute_with_plan_returns_the_affected_rows_and_the_plan() -> Result<(), FbError> {
        let mut conn = cbuilder().connect()?;
        setup(&mut conn)?;

        let (affected, plan) =
            conn.execute_with_plan("UPDATE RSFB_PLAN SET NAME = 'uno' WHERE ID = ?", (1,))?;
        assert_eq!(affected, 1);
        let legacy = plan?.plan.expect("an UPDATE with a WHERE has a plan");
        assert!(legacy.contains("RSFB_PLAN_PK"), "{legacy}");

        let name: Option<(String,)> =
            conn.query_first("SELECT NAME FROM RSFB_PLAN WHERE ID = 1", ())?;
        assert_eq!(name, Some(("uno".to_string(),)));

        conn.close()?;
        teardown()
    }

    #[test]
    fn plans_are_read_inside_an_explicit_transaction() -> Result<(), FbError> {
        let mut conn = cbuilder().connect()?;
        setup(&mut conn)?;

        {
            let mut tr = Transaction::new(&mut conn, TransactionConfiguration::default())?;
            let (affected, plan) = tr.execute_with_plan("DELETE FROM RSFB_PLAN WHERE ID = ?", (2,))?;
            assert_eq!(affected, 1);
            assert!(plan?.plan.is_some());

            let (rows, plan): (Vec<(i32,)>, _) = tr.query_with_plan("SELECT ID FROM RSFB_PLAN", ())?;
            assert_eq!(rows, vec![(1,)]);
            let legacy = plan?.plan.expect("a SELECT has a plan");
            assert!(legacy.contains("NATURAL"), "{legacy}");

            let (iter, plan) = tr.query_iter_with_plan::<_, (i32,)>(BY_ID, (1,))?;
            assert_eq!(iter.count(), 1);
            assert!(plan?.plan.is_some());

            tr.rollback()?;
        }

        // The rollback kept the deleted row.
        let rows: Vec<(i32,)> = conn.query("SELECT ID FROM RSFB_PLAN", ())?;
        assert_eq!(rows.len(), 2);

        conn.close()?;
        teardown()
    }

    #[test]
    fn simple_connection_and_transaction_forward_the_plan() -> Result<(), FbError> {
        let mut conn: crate::SimpleConnection = cbuilder().connect()?.into();
        conn.execute(TABLE, ())?;
        conn.execute("INSERT INTO RSFB_PLAN (ID, NAME) VALUES (1, 'one')", ())?;

        let (rows, plan): (Vec<(i32, String)>, _) = conn.query_with_plan(BY_ID, (1,))?;
        assert_eq!(rows.len(), 1);
        assert!(plan?.plan.is_some());

        let (affected, plan) = conn.execute_with_plan("UPDATE RSFB_PLAN SET NAME = NAME", ())?;
        assert_eq!(affected, 1);
        assert!(plan?.plan.is_some());

        {
            let mut tr =
                crate::SimpleTransaction::new(&mut conn, TransactionConfiguration::default())?;
            let (iter, plan) = tr.query_iter_with_plan::<_, (i32, String)>(BY_ID, (1,))?;
            assert_eq!(iter.count(), 1);
            assert!(plan?.plan.is_some());
            let (rows, plan): (Vec<(i32,)>, _) = tr.query_with_plan("SELECT ID FROM RSFB_PLAN", ())?;
            assert_eq!(rows.len(), 1);
            assert!(plan?.plan.is_some());
            let (affected, plan) = tr.execute_with_plan("DELETE FROM RSFB_PLAN", ())?;
            assert_eq!(affected, 1);
            assert!(plan?.plan.is_some());
            tr.rollback()?;
        }

        conn.close()?;
        teardown()
    }

    #[test]
    fn a_failed_statement_fails_before_any_plan() -> Result<(), FbError> {
        let mut conn = cbuilder().connect()?;
        let error = conn
            .query_with_plan::<_, (i32,)>("SELECT ID FROM RSFB_PLAN_MISSING", ())
            .err();
        assert!(error.is_some(), "an unknown table fails the prepare");
        Ok(())
    }
}
