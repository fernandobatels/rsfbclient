//!
//! Rust Firebird Client
//!
//! Transaction functions
//!

use rsfbclient_core::{
    FbError, FirebirdClient, FromRow, IntoParams, TrOp, TransactionConfiguration,
};
use std::marker;
use std::mem;

use super::{connection::Connection, statement::Statement};
use crate::{
    connection::stmt_cache::StmtCache, connection::stmt_cache::StmtCacheData,
    statement::StatementData, Execute, Queryable,
};

mod simple;
pub use simple::SimpleTransaction;

mod builder;
pub use builder::{transaction_builder, TransactionConfigurationBuilder};

pub struct Transaction<'c, C>
where
    C: FirebirdClient,
{
    pub(crate) data: TransactionData<C>,
    pub(crate) conn: &'c mut Connection<C>,
}

impl<'c, C: FirebirdClient> Transaction<'c, C> {
    /// Start a new transaction
    pub fn new(
        conn: &'c mut Connection<C>,
        confs: TransactionConfiguration,
    ) -> Result<Self, FbError> {
        let data = TransactionData::new(conn, confs, None)?;

        Ok(Transaction { data, conn })
    }

    /// Commit the current transaction changes
    pub fn commit(mut self) -> Result<(), FbError> {
        let result = self.data.commit(self.conn);

        if result.is_ok() {
            mem::forget(self);
        } else {
            let _ = self.rollback();
        }

        result
    }

    /// Commit the current transaction changes, but allowing to reuse the transaction
    pub fn commit_retaining(&mut self) -> Result<(), FbError> {
        self.data.commit_retaining(self.conn)
    }

    /// Rollback the current transaction changes, but allowing to reuse the transaction
    pub fn rollback_retaining(&mut self) -> Result<(), FbError> {
        self.data.rollback_retaining(self.conn)
    }

    /// Rollback the current transaction changes
    pub fn rollback(mut self) -> Result<(), FbError> {
        let result = self.data.rollback(self.conn);
        mem::forget(self);
        result
    }

    /// Execute the statement without returning any row
    pub fn execute_immediate(&mut self, sql: &str) -> Result<(), FbError> {
        self.data.execute_immediate(self.conn, sql)
    }

    /// Stream a deferred BLOB from this transaction. Locators from other
    /// transactions, or from before a retaining commit or rollback, are rejected.
    pub fn stream_blob(
        &mut self,
        blob: rsfbclient_core::BlobReference,
        options: rsfbclient_core::BlobReadOptions,
        writer: &mut dyn std::io::Write,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Result<rsfbclient_core::BlobReadSummary, FbError> {
        if !blob.belongs_to(self.data.blob_scope) {
            return Err("The BLOB locator does not belong to this transaction".into());
        }
        self.conn.cli.stream_blob(
            &mut self.conn.handle,
            &mut self.data.handle,
            blob,
            options,
            writer,
            cancelled,
        )
    }

    /// Prepare a new statement for execute
    pub fn prepare<'t>(
        &'t mut self,
        sql: &str,
        named_params: bool,
    ) -> Result<Statement<'c, 't, C>, FbError> {
        Statement::prepare(self, sql, named_params)
    }
}

impl<'c, C: FirebirdClient> Drop for Transaction<'c, C> {
    fn drop(&mut self) {
        self.data.rollback(self.conn).ok();
    }
}

/// Variant of the `StatementIter` that uses the statement cache
pub struct StmtIter<'c, 'a, R, C>
where
    C: FirebirdClient,
{
    /// Statement cache data. Wrapped in option to allow taking the value to send back to the cache
    stmt_cache_data: Option<StmtCacheData<StatementData<C>>>,

    /// Transaction needs to be alive for the fetch to work
    tr: &'a mut Transaction<'c, C>,

    _marker: marker::PhantomData<R>,
}

impl<R, C> Drop for StmtIter<'_, '_, R, C>
where
    C: FirebirdClient,
{
    fn drop(&mut self) {
        let mut stmt_cache_data = self.stmt_cache_data.take().unwrap();

        if stmt_cache_data.stmt.close_cursor(self.tr.conn).is_ok() {
            // Only cache statements whose cursor was closed successfully.
            StmtCache::insert_and_close(self.tr.conn, stmt_cache_data).ok();
        } else {
            // A statement with an uncertain cursor state must not be reused.
            stmt_cache_data.stmt.close(self.tr.conn).ok();
        }
    }
}

impl<R, C> Iterator for StmtIter<'_, '_, R, C>
where
    R: FromRow,
    C: FirebirdClient,
{
    type Item = Result<R, FbError>;

    fn next(&mut self) -> Option<Self::Item> {
        self.stmt_cache_data
            .as_mut()
            .unwrap()
            .stmt
            .fetch(self.tr.conn, &mut self.tr.data)
            .and_then(|row| row.map(FromRow::try_from).transpose())
            .transpose()
    }
}

impl<'c, C: FirebirdClient> Transaction<'c, C> {
    pub(crate) fn query_iter_with_columns<'a, P, R>(
        &'a mut self,
        sql: &str,
        params: P,
        columns: Option<&mut Vec<String>>,
    ) -> Result<Box<dyn Iterator<Item = Result<R, FbError>> + 'a>, FbError>
    where
        P: IntoParams,
        R: FromRow + 'static,
    {
        let params = params.to_params();

        // Get a statement from the cache
        let mut stmt_cache_data = StmtCache::get_or_prepare(self, sql, params.named())?;

        match stmt_cache_data
            .stmt
            .query(self.conn, &mut self.data, params)
        {
            Ok(_) => {
                if let Some(columns) = columns {
                    *columns = self
                        .conn
                        .cli
                        .output_column_names(&stmt_cache_data.stmt.handle);
                }
                let iter = StmtIter {
                    stmt_cache_data: Some(stmt_cache_data),
                    tr: self,
                    _marker: Default::default(),
                };

                Ok(Box::new(iter))
            }
            Err(e) => {
                // A statement that failed to open its cursor must not be reused.
                stmt_cache_data.stmt.close(self.conn).ok();

                Err(e)
            }
        }
    }
}

impl<C: FirebirdClient> Queryable for Transaction<'_, C> {
    fn query_iter<'a, P, R>(
        &'a mut self,
        sql: &str,
        params: P,
    ) -> Result<Box<dyn Iterator<Item = Result<R, FbError>> + 'a>, FbError>
    where
        P: IntoParams,
        R: FromRow + 'static,
    {
        self.query_iter_with_columns(sql, params, None)
    }
}

impl<C: FirebirdClient> Execute for Transaction<'_, C> {
    fn execute<P>(&mut self, sql: &str, params: P) -> Result<usize, FbError>
    where
        P: IntoParams,
    {
        let params = params.to_params();

        // Get a statement from the cache
        let mut stmt_cache_data = StmtCache::get_or_prepare(self, sql, params.named())?;

        // Do not return now in case of error, because we need to return the statement to the cache
        let res = stmt_cache_data
            .stmt
            .execute(self.conn, &mut self.data, params);

        match res {
            Ok(value) => {
                StmtCache::insert_and_close(self.conn, stmt_cache_data)?;
                Ok(value)
            }
            Err(error) => {
                stmt_cache_data.stmt.close(self.conn).ok();
                Err(error)
            }
        }
    }

    fn execute_returnable<P, R>(&mut self, sql: &str, params: P) -> Result<R, FbError>
    where
        P: IntoParams,
        R: FromRow + 'static,
    {
        let params = params.to_params();

        // Get a statement from the cache
        let mut stmt_cache_data = StmtCache::get_or_prepare(self, sql, params.named())?;

        // Do not return now in case of error, because we need to return the statement to the cache
        let res = stmt_cache_data
            .stmt
            .execute2(self.conn, &mut self.data, params);

        match res {
            Ok(row) => {
                StmtCache::insert_and_close(self.conn, stmt_cache_data)?;
                FromRow::try_from(row)
            }
            Err(error) => {
                stmt_cache_data.stmt.close(self.conn).ok();
                Err(error)
            }
        }
    }
}

#[derive(Debug)]
/// Low level transaction handler.
///
/// Needs to be closed calling `rollback` before dropping.
pub struct TransactionData<C: FirebirdClient> {
    pub(crate) handle: C::TrHandle,
    pub(crate) configuration: TransactionConfiguration,
    pub(crate) blob_scope: rsfbclient_core::BlobScope,
    pub(crate) has_deferred_blobs: bool,
}

impl<C: FirebirdClient> TransactionData<C>
where
    C::TrHandle: Send,
{
    /// Start a new transaction
    pub(crate) fn new(
        conn: &mut Connection<C>,
        confs: TransactionConfiguration,
        reserved_table: Option<&str>,
    ) -> Result<Self, FbError> {
        let handle = match reserved_table {
            Some(table) => conn
                .cli
                .begin_transaction_reserving(&mut conn.handle, confs, table),
            None => conn.cli.begin_transaction(&mut conn.handle, confs),
        }?;

        Ok(Self {
            handle,
            configuration: confs,
            blob_scope: rsfbclient_core::BlobScope::default(),
            has_deferred_blobs: false,
        })
    }

    /// Execute the statement without returning any row
    fn execute_immediate(&mut self, conn: &mut Connection<C>, sql: &str) -> Result<(), FbError> {
        conn.cli
            .exec_immediate(&mut conn.handle, &mut self.handle, conn.dialect, sql)
    }

    /// Commit the current transaction changes, not allowing to reuse the transaction
    pub fn commit(&mut self, conn: &mut Connection<C>) -> Result<(), FbError> {
        conn.cli
            .transaction_operation(&mut self.handle, TrOp::Commit)
    }

    /// Commit the current transaction changes, but allowing to reuse the transaction
    pub fn commit_retaining(&mut self, conn: &mut Connection<C>) -> Result<(), FbError> {
        conn.cli
            .transaction_operation(&mut self.handle, TrOp::CommitRetaining)?;
        self.blob_scope = rsfbclient_core::BlobScope::default();
        Ok(())
    }

    /// Rollback the current transaction changes, but allowing to reuse the transaction
    pub fn rollback_retaining(&mut self, conn: &mut Connection<C>) -> Result<(), FbError> {
        conn.cli
            .transaction_operation(&mut self.handle, TrOp::RollbackRetaining)?;
        self.blob_scope = rsfbclient_core::BlobScope::default();
        Ok(())
    }

    /// Rollback the transaction, invalidating it
    pub fn rollback(&mut self, conn: &mut Connection<C>) -> Result<(), FbError> {
        conn.cli
            .transaction_operation(&mut self.handle, TrOp::Rollback)
    }

    /// Creates a transaction from this handle
    pub fn into_transaction(self, conn: &mut Connection<C>) -> Transaction<C> {
        Transaction { data: self, conn }
    }

    /// Extracts the `TransactionData` from the transaction
    pub fn from_transaction(tr: Transaction<C>) -> Self {
        let tr = mem::ManuallyDrop::new(tr);

        // Make a copy the handler. Is safe as the original copy cant be dropped as it is inside the `ManuallyDrop`
        unsafe { std::ptr::read(&tr.data) }
    }
}
