//! Transaction information is read from the existing handle on every call.
mk_tests_default! {
    use crate::{prelude::*, FbError, SimpleConnection, SimpleTransaction, Transaction, TransactionInfo};
    use rsfbclient_core::TransactionConfiguration;

    fn check<T: Queryable>(db: &mut T, info: TransactionInfo) -> Result<(), FbError> {
        let row: Option<(i64,)> = db.query_first("select current_transaction from rdb$database", ())?;
        assert_eq!(row, Some((info.id as i64,)));
        assert!(info.oldest_interesting <= info.id);
        assert!(info.oldest_snapshot <= info.id);
        assert!(info.oldest_active <= info.id);
        Ok(())
    }

    #[test]
    fn default_transaction_is_never_started_or_replaced() -> Result<(), FbError> {
        let mut db = cbuilder().connect()?;
        assert!(db.transaction_info().is_err());
        db.begin_transaction()?;
        let info = db.transaction_info()?;
        check(&mut db, info)?;
        assert_eq!(info, db.transaction_info()?);
        db.rollback()?;
        assert!(db.transaction_info().is_err());
        let mut simple = SimpleConnection::from(db);
        simple.begin_transaction()?;
        let other = simple.transaction_info()?;
        check(&mut simple, other)?;
        assert_ne!(info.id, other.id);
        simple.commit()?;
        assert!(simple.transaction_info().is_err());
        simple.close()
    }

    #[test]
    fn explicit_transactions_and_retaining() -> Result<(), FbError> {
        let mut db = cbuilder().connect()?;
        let mut tr = Transaction::new(&mut db, TransactionConfiguration::default())?;
        let before = tr.transaction_info()?;
        check(&mut tr, before)?;
        tr.commit_retaining()?;
        let retained = tr.transaction_info()?;
        check(&mut tr, retained)?;
        tr.rollback()?;
        let mut simple = SimpleConnection::from(db);
        let mut tr = SimpleTransaction::new(&mut simple, TransactionConfiguration::default())?;
        let other = tr.transaction_info()?;
        check(&mut tr, other)?;
        tr.rollback()?;
        simple.close()
    }
}
