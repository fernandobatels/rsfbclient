//!
//! Rust Firebird Client
//!
//! Connection functions
//!
use rsfbclient_core::{
    Dialect, FbError, FirebirdClient, FirebirdClientDbEvents, FirebirdClientDbOps, FromRow,
    IntoParams, TransactionConfiguration,
};
use std::{marker, mem};

use crate::{
    query::{plan_not_read, PlanRead, Queryable},
    statement::StatementData,
    transaction::TransactionData,
    Execute, Transaction,
};
use stmt_cache::{StmtCache, StmtCacheData};

pub mod builders {

    #![allow(unused_imports)]
    use super::{
        super::{charset, Charset},
        Connection, ConnectionConfiguration, Dialect, FbError, FirebirdClient,
        FirebirdClientFactory,
    };

    #[cfg(feature = "native_client")]
    mod builder_native;
    #[cfg(feature = "native_client")]
    pub use builder_native::*;

    #[cfg(feature = "pure_rust")]
    mod builder_pure_rust;
    #[cfg(feature = "pure_rust")]
    pub use builder_pure_rust::*;
}

mod array;
pub use array::{Array, ArrayReadContext};

mod blob;
pub use blob::Blob;

mod cancellation;
pub(crate) mod conn_string;
pub use cancellation::{AttachmentInterrupt, StatementCancelHandle};

pub(crate) mod stmt_cache;

pub(crate) mod simple;
pub use simple::{QueryCursor, SimpleConnection};

mod paged;
pub use paged::{PagedQuery, PausedPagedQuery};

/// A generic factory for creating multiple preconfigured instances of a particular client implementation
/// Intended mainly for use by connection pool
pub trait FirebirdClientFactory {
    type C: FirebirdClient;

    /// Construct a new instance of a client
    fn new_instance(&self) -> Result<Self::C, FbError>;

    /// Pull the connection configuration details out as a borrow
    fn get_conn_conf(
        &self,
    ) -> &ConnectionConfiguration<<Self::C as FirebirdClientDbOps>::AttachmentConfig>;
}

/// Generic aggregate of configuration data for firebird db Connections
/// The data required for forming connections is partly client-implementation-dependent
#[derive(Clone)]
pub struct ConnectionConfiguration<A> {
    attachment_conf: A,
    dialect: Dialect,
    no_db_triggers: bool,
    exact_zoned_times: bool,
    exact_zoned_timestamps: bool,
    stmt_cache_size: usize,
    transaction_conf: TransactionConfiguration,
}

impl<A: Default> Default for ConnectionConfiguration<A> {
    fn default() -> Self {
        Self {
            attachment_conf: Default::default(),
            dialect: Dialect::D3,
            stmt_cache_size: 20,
            transaction_conf: TransactionConfiguration::default(),
            no_db_triggers: false,
            exact_zoned_times: false,
            exact_zoned_timestamps: false,
        }
    }
}

/// A connection to a firebird database
pub struct Connection<C: FirebirdClient> {
    /// Database handler
    pub(crate) handle: <C as FirebirdClientDbOps>::DbHandle,

    /// Firebird dialect for the statements
    pub(crate) dialect: Dialect,

    /// Cache for the prepared statements
    pub(crate) stmt_cache: StmtCache<StatementData<C>>,
    pub(crate) parameter_adapter: Option<&'static dyn crate::ParameterAdapter>,
    pub(crate) last_prepare_time: Option<std::time::Duration>,

    /// Default transaction to be used when no explicit
    /// transaction is used
    pub(crate) def_tr: Option<TransactionData<C>>,

    /// Prepared statements to release when their paged cursors are closed.
    paged_statements: Vec<paged::PagedStatement<C>>,

    /// If true, methods in `Queryable` and `Executable` should not
    /// automatically commit and rollback
    pub(crate) in_transaction: bool,

    cleanup_started: bool,
    /// Firebird client
    pub(crate) cli: C,

    /// Default configuration for new transactions
    pub(crate) def_confs_tr: TransactionConfiguration,
    statement_cancel: Option<StatementCancelHandle>,
    blob_fetch: rsfbclient_core::BlobFetchMode,
}

impl<C: FirebirdClient> Connection<C> {
    /// Open the client connection.
    pub fn open(
        mut cli: C,
        conf: &ConnectionConfiguration<C::AttachmentConfig>,
    ) -> Result<Connection<C>, FbError> {
        if conf.exact_zoned_times {
            cli.set_exact_zoned_times()?;
        }
        if conf.exact_zoned_timestamps {
            cli.set_exact_zoned_timestamps()?;
        }
        let handle =
            cli.attach_database(&conf.attachment_conf, conf.dialect, conf.no_db_triggers)?;
        let stmt_cache = StmtCache::new(conf.stmt_cache_size);

        Ok(Connection {
            handle,
            dialect: conf.dialect,
            stmt_cache,
            parameter_adapter: None,
            last_prepare_time: None,
            def_tr: None,
            paged_statements: Vec::new(),
            in_transaction: false,
            cleanup_started: false,
            cli,
            def_confs_tr: conf.transaction_conf,
            statement_cancel: None,
            blob_fetch: rsfbclient_core::BlobFetchMode::Eager,
        })
    }

    /// Create the database and start the client connection.
    pub fn create_database(
        mut cli: C,
        conf: &ConnectionConfiguration<C::AttachmentConfig>,
        page_size: Option<u32>,
    ) -> Result<Connection<C>, FbError> {
        if conf.exact_zoned_times {
            cli.set_exact_zoned_times()?;
        }
        if conf.exact_zoned_timestamps {
            cli.set_exact_zoned_timestamps()?;
        }
        let handle = cli.create_database(&conf.attachment_conf, page_size, conf.dialect)?;
        let stmt_cache = StmtCache::new(conf.stmt_cache_size);

        Ok(Connection {
            handle,
            dialect: conf.dialect,
            stmt_cache,
            parameter_adapter: None,
            last_prepare_time: None,
            def_tr: None,
            paged_statements: Vec::new(),
            in_transaction: false,
            cleanup_started: false,
            cli,
            def_confs_tr: conf.transaction_conf,
            statement_cancel: None,
            blob_fetch: rsfbclient_core::BlobFetchMode::Eager,
        })
    }

    /// Request an attachment counter without starting or changing a transaction.
    pub fn probe_attachment(&mut self) -> Result<(), FbError> {
        self.cli.database_info(
            &mut self.handle,
            &[rsfbclient_core::ibase::db_info_types_isc_info_reads as u8],
            &mut [0; 32],
        )
    }

    /// Read the engine's database GUID and file ID without querying SQL tables.
    /// Returns an error when an older server does not expose both identifiers.
    pub fn database_identity(&mut self) -> Result<rsfbclient_core::DatabaseIdentity, FbError> {
        let mut buffer = [0; 512];
        self.cli.database_info(
            &mut self.handle,
            &rsfbclient_core::DATABASE_IDENTITY_ITEMS,
            &mut buffer,
        )?;
        rsfbclient_core::parse_database_identity(&buffer)
    }

    /// List limbo transaction IDs that are visible to this attachment.
    /// A truncated or incomplete server response is reported as an error.
    pub fn limbo_ids(&mut self) -> Result<Vec<u64>, FbError> {
        let mut buffer = vec![0; i16::MAX as usize];
        self.cli.database_info(
            &mut self.handle,
            &rsfbclient_core::LIMBO_TRANSACTION_ITEM,
            &mut buffer,
        )?;
        rsfbclient_core::parse_limbo_ids(&buffer)
    }

    /// The database information a health check reads (page size, ODS, the
    /// transaction counters, sweep interval, forced writes, buffers, I/O
    /// counters, limbo ids, attachments' users), in one request
    /// (`isc_database_info` / `op_info_database`). Items the server does not
    /// know stay `None`; [`DbInfo::raw`](rsfbclient_core::dbinfo::DbInfo::raw)
    /// keeps the reply as it came. No transaction is started or changed.
    pub fn database_info(&mut self) -> Result<rsfbclient_core::dbinfo::DbInfo, FbError> {
        let mut buffer = vec![0; i16::MAX as usize];
        self.cli.database_info(
            &mut self.handle,
            &rsfbclient_core::dbinfo::health_items(),
            &mut buffer,
        )?;
        Ok(rsfbclient_core::dbinfo::DbInfo::parse(&buffer))
    }

    /// Read database health information with an explicit counter scope
    /// (`fb_info_counts_scope_att` or `fb_info_counts_scope_db`, Firebird 6+).
    ///
    /// Fails with a clear error if the server does not confirm the requested
    /// scope (for example, Firebird versions prior to 6.0).
    pub fn database_info_with_scope(
        &mut self,
        scope: rsfbclient_core::dbinfo::DbInfoCounterScope,
    ) -> Result<rsfbclient_core::dbinfo::DbInfo, FbError> {
        let mut buffer = vec![0; i16::MAX as usize];
        self.cli.database_info(
            &mut self.handle,
            &rsfbclient_core::dbinfo::health_items_with_scope(scope),
            &mut buffer,
        )?;
        let info = rsfbclient_core::dbinfo::DbInfo::parse(&buffer);
        if info.counter_scope != Some(scope) {
            return Err("Database info counter scopes require Firebird 6 or later".into());
        }
        Ok(info)
    }

    /// Drop the current database
    pub fn drop_database(mut self) -> Result<(), FbError> {
        if let Some(cancel) = self.statement_cancel.take() {
            cancel.revoke();
        }
        self.cli.drop_database(&mut self.handle)?;
        // Dropping the database also closes its statement handles.
        self.paged_statements.clear();

        Ok(())
    }

    /// Close the current connection.
    pub fn close(mut self) -> Result<(), FbError> {
        self.cleanup_and_detach()
    }

    // Cleans up statement cache and releases the database handle
    fn cleanup_and_detach(&mut self) -> Result<(), FbError> {
        // Explicit close reports the detach result. Drop still releases the
        // client and its transport without a second protocol cleanup.
        if mem::replace(&mut self.cleanup_started, true) {
            return Ok(());
        }
        if let Some(cancel) = self.statement_cancel.take() {
            cancel.revoke();
        }
        StmtCache::close_all(self);
        self.close_paged_statements();

        // Drop the default transaction
        if let Some(mut tr) = self.def_tr.take() {
            tr.rollback(self).ok();
        }

        self.cli.detach_database(&mut self.handle)?;

        Ok(())
    }

    /// Run a closure with a transaction, if the closure returns an error
    /// and the default transaction is not active, the transaction will rollback, else it will be committed
    pub fn with_transaction<T, F>(&mut self, closure: F) -> Result<T, FbError>
    where
        F: FnOnce(&mut Transaction<C>) -> Result<T, FbError>,
    {
        self.run_with_transaction(self.def_confs_tr, closure)
    }

    /// Run a closure with a transaction, if the closure returns an error
    /// and the default transaction is not active, the transaction will rollback, else it will be committed.
    /// An active explicit transaction must already have the requested configuration.
    pub fn with_transaction_config<T, F>(
        &mut self,
        confs: TransactionConfiguration,
        closure: F,
    ) -> Result<T, FbError>
    where
        F: FnOnce(&mut Transaction<C>) -> Result<T, FbError>,
    {
        self.check_transaction_configuration(confs)?;
        self.run_with_transaction(confs, closure)
    }

    fn run_with_transaction<T, F>(
        &mut self,
        confs: TransactionConfiguration,
        closure: F,
    ) -> Result<T, FbError>
    where
        F: FnOnce(&mut Transaction<C>) -> Result<T, FbError>,
    {
        let in_transaction = self.in_transaction;

        let mut tr = if let Some(tr) = self.def_tr.take() {
            tr.into_transaction(self)
        } else {
            Transaction::new(self, confs)?
        };

        let res = closure(&mut tr);

        if !in_transaction {
            return match res {
                Ok(value) => {
                    tr.commit()?;
                    Ok(value)
                }
                Err(error) => {
                    tr.rollback()?;
                    Err(error)
                }
            };
        }

        let tr = TransactionData::from_transaction(tr);

        if let Some(mut tr) = self.def_tr.replace(tr) {
            // Should never happen, but just to be sure
            tr.rollback(self).ok();
        }

        res
    }

    /// Run a closure with the default transaction, no rollback or commit will be automatically performed
    /// after the closure returns. The next call to this function will use the same transaction
    /// if it was not closed with `commit_retaining` or `rollback_retaining`
    fn use_transaction<T, F>(
        &mut self,
        confs: TransactionConfiguration,
        closure: F,
    ) -> Result<T, FbError>
    where
        F: FnOnce(&mut Transaction<C>) -> Result<T, FbError>,
    {
        let mut tr = if let Some(tr) = self.def_tr.take() {
            tr.into_transaction(self)
        } else {
            Transaction::new(self, confs)?
        };

        let res = closure(&mut tr);

        let tr = TransactionData::from_transaction(tr);

        if let Some(mut tr) = self.def_tr.replace(tr) {
            // Should never happen, but just to be sure
            tr.rollback(self).ok();
        }

        res
    }

    /// Choose how newly executed statements read BLOB values. Deferred mode
    /// requires an explicit transaction and ends on non-retaining commit or rollback.
    /// Returns the previous mode.
    pub fn set_blob_fetch_mode(
        &mut self,
        mode: rsfbclient_core::BlobFetchMode,
    ) -> Result<rsfbclient_core::BlobFetchMode, FbError> {
        let Some(ops) = self.cli.blob_ops() else {
            return match mode {
                rsfbclient_core::BlobFetchMode::Eager => Ok(self.blob_fetch),
                rsfbclient_core::BlobFetchMode::Deferred => {
                    Err("This client does not support deferred BLOBs".into())
                }
            };
        };
        if mode == rsfbclient_core::BlobFetchMode::Deferred {
            let transaction = self
                .def_tr
                .as_mut()
                .filter(|_| self.in_transaction)
                .ok_or("Deferred BLOB values require an explicit transaction")?;
            transaction.has_deferred_blobs = true;
        }
        ops.set_fetch_mode(mode);
        Ok(mem::replace(&mut self.blob_fetch, mode))
    }

    /// Prepare a statement without executing it and return its server classification.
    pub fn prepare_statement_type(
        &mut self,
        sql: &str,
    ) -> Result<rsfbclient_core::StmtType, FbError> {
        self.with_transaction(|tr| Ok(tr.prepare(sql, false)?.statement_type()))
    }

    /// Prepare and describe a statement without opening a cursor.
    ///
    /// Set `named_params` to parse named parameters as in [`Transaction::prepare`].
    pub fn describe_statement(
        &mut self,
        sql: &str,
        named_params: bool,
    ) -> Result<rsfbclient_core::StatementDescription, FbError> {
        self.with_transaction(|tr| tr.prepare(sql, named_params)?.describe())
    }

    /// Prepare a statement and read the access plan the server chose for it,
    /// without executing it. See [`rsfbclient_core::StmtPlan`].
    ///
    /// Set `named_params` to parse named parameters as in [`Transaction::prepare`].
    pub fn statement_plan(
        &mut self,
        sql: &str,
        named_params: bool,
    ) -> Result<rsfbclient_core::StmtPlan, FbError> {
        self.with_transaction(|tr| tr.prepare(sql, named_params)?.plan())
    }

    /// Release cached prepared statements while retaining the attachment and
    /// transaction. Future executions reuse the configured cache capacity.
    /// Explicitly prepared statements and paused cursors are unaffected.
    pub fn clear_statement_cache(&mut self) -> Result<(), FbError> {
        StmtCache::clear(self)
    }

    /// Bound every socket read and write of this connection by `timeout`
    /// (`None`: no limit, the default). A read or write that runs out fails
    /// with an I/O error and leaves the connection unusable, so this is meant
    /// for probing whether an idle server is still there. Returns `false`
    /// when the client cannot do it (native connections: fbclient owns the
    /// socket; see [`SimpleConnection::with_transport_timeout`](crate::SimpleConnection::with_transport_timeout)
    /// for those).
    pub fn set_io_timeout(
        &mut self,
        timeout: Option<std::time::Duration>,
    ) -> Result<bool, FbError> {
        self.cli.set_io_timeout(timeout)
    }

    /// Configure an optional input adapter for subsequent executions, including
    /// cached statements. Passing None restores the original SQL on next use.
    pub fn set_parameter_adapter(&mut self, adapter: Option<&'static dyn crate::ParameterAdapter>) {
        self.parameter_adapter = adapter;
    }

    /// Enable or disable measurement of statement preparation on this connection.
    ///
    /// Timing is disabled by default. It excludes binding, execution and fetch.
    pub fn set_prepare_timing_enabled(&mut self, enabled: bool) {
        self.last_prepare_time = enabled.then_some(std::time::Duration::ZERO);
    }

    /// Duration of the most recent preparation attempt, including server errors.
    ///
    /// Cached statements report zero. Returns zero while timing is disabled or
    /// until a statement is prepared. Operations that do not prepare or look
    /// up a statement leave this value unchanged.
    pub fn last_prepare_duration(&self) -> std::time::Duration {
        self.last_prepare_time.unwrap_or_default()
    }

    /// Begins a new transaction, and instructs all the `query` and `execute` methods
    /// performed in the [`Connection`] type to not automatically commit and rollback
    /// until [`commit`][`Connection::commit`] or [`rollback`][`Connection::rollback`] are called
    pub fn begin_transaction(&mut self) -> Result<(), FbError> {
        let configuration = self
            .def_tr
            .as_ref()
            .map_or(self.def_confs_tr, |transaction| transaction.configuration);
        self.begin_transaction_config(configuration)
    }

    /// Begins a new transaction with a new transaction configuration, and instructs
    /// all the `query` and `execute` methods performed in the [`Connection`] type to
    /// not automatically commit and rollback until [`commit`][`Connection::commit`]
    /// or [`rollback`][`Connection::rollback`] are called
    pub fn begin_transaction_config(
        &mut self,
        custom_confs: TransactionConfiguration,
    ) -> Result<(), FbError> {
        self.check_transaction_configuration(custom_confs)?;
        self.use_transaction(custom_confs, |_| Ok(()))?;

        self.in_transaction = true;

        Ok(())
    }

    /// Start an explicit transaction that reserves the named table for protected
    /// write. Supply the catalog name, preserving its case and omitting SQL quotes.
    /// Commit or roll back any active explicit transaction before calling this.
    pub fn begin_transaction_reserving(
        &mut self,
        configuration: TransactionConfiguration,
        table: &str,
    ) -> Result<(), FbError> {
        self.begin_transaction_reserving_in_schema(configuration, None, table)
    }

    /// Start an explicit transaction that reserves a table for protected write,
    /// optionally qualified with a Firebird 6+ schema (`isc_tpb_lock_table_schema`).
    /// Supply catalog names, preserving their case and omitting SQL quotes.
    /// Commit or roll back any active explicit transaction before calling this.
    pub fn begin_transaction_reserving_in_schema(
        &mut self,
        configuration: TransactionConfiguration,
        schema: Option<&str>,
        table: &str,
    ) -> Result<(), FbError> {
        if self.in_transaction {
            return Err(
                "Commit or roll back the active transaction before reserving a table".into(),
            );
        }
        self.rollback()?;
        self.def_tr = Some(TransactionData::new_reserving(
            self,
            configuration,
            schema,
            Some(table),
        )?);
        self.in_transaction = true;
        Ok(())
    }

    fn check_transaction_configuration(
        &mut self,
        requested: TransactionConfiguration,
    ) -> Result<(), FbError> {
        if self
            .def_tr
            .as_ref()
            .is_some_and(|tr| tr.configuration != requested)
        {
            if self.in_transaction {
                return Err("Cannot change an active transaction's configuration. Commit or roll it back first.".into());
            }
            self.rollback_transaction()?;
        }
        Ok(())
    }

    /// Commit and release the default transaction.
    pub fn commit(&mut self) -> Result<(), FbError> {
        if self.blob_fetch != rsfbclient_core::BlobFetchMode::Eager {
            self.set_blob_fetch_mode(rsfbclient_core::BlobFetchMode::Eager)?;
        }
        let in_transaction = self.in_transaction;
        self.in_transaction = false;
        self.close_paged_statements();

        if in_transaction {
            let result = self.complete_default_transaction(TransactionData::commit);
            self.in_transaction = result.is_err();
            result
        } else if let Some(transaction) = self.def_tr.take() {
            transaction.into_transaction(self).commit()
        } else {
            Ok(())
        }
    }

    /// Roll back and release the default transaction.
    pub fn rollback(&mut self) -> Result<(), FbError> {
        if self.blob_fetch != rsfbclient_core::BlobFetchMode::Eager {
            self.set_blob_fetch_mode(rsfbclient_core::BlobFetchMode::Eager)?;
        }
        let in_transaction = self.in_transaction;
        self.in_transaction = false;
        self.close_paged_statements();

        if in_transaction {
            let result = self.complete_default_transaction(TransactionData::rollback);
            self.in_transaction = result.is_err();
            result
        } else if let Some(transaction) = self.def_tr.take() {
            transaction.into_transaction(self).rollback()
        } else {
            Ok(())
        }
    }

    /// Commit and release the default transaction, if one exists.
    pub fn commit_transaction(&mut self) -> Result<(), FbError> {
        self.commit()
    }

    /// Roll back and release the default transaction, if one exists.
    pub fn rollback_transaction(&mut self) -> Result<(), FbError> {
        self.rollback()
    }

    /// Commit pending changes and keep the active transaction and its settings.
    /// If there is no active default transaction, this is a no-op.
    pub fn commit_retaining(&mut self) -> Result<(), FbError> {
        self.retain_default_transaction(TransactionData::commit_retaining)
    }

    /// Roll back pending changes and keep the active transaction and its settings.
    /// If there is no active default transaction, this is a no-op.
    pub fn rollback_retaining(&mut self) -> Result<(), FbError> {
        self.retain_default_transaction(TransactionData::rollback_retaining)
    }

    fn complete_default_transaction(
        &mut self,
        operation: impl FnOnce(&mut TransactionData<C>, &mut Self) -> Result<(), FbError>,
    ) -> Result<(), FbError> {
        if let Some(mut transaction) = self.def_tr.take() {
            if let Err(error) = operation(&mut transaction, self) {
                self.def_tr = Some(transaction);
                return Err(error);
            }
        }
        Ok(())
    }

    fn retain_default_transaction(
        &mut self,
        operation: impl FnOnce(&mut TransactionData<C>, &mut Self) -> Result<(), FbError>,
    ) -> Result<(), FbError> {
        if let Some(mut transaction) = self.def_tr.take() {
            // A paused cursor can contain locators prefetched before retaining
            // the transaction. Retire it before the locator scope changes.
            if transaction.has_deferred_blobs {
                self.close_blob_pages();
                transaction.has_deferred_blobs =
                    self.blob_fetch == rsfbclient_core::BlobFetchMode::Deferred;
            }
            let result = operation(&mut transaction, self);
            self.def_tr = Some(transaction);
            result
        } else {
            Ok(())
        }
    }
}

impl<C: FirebirdClient> Connection<C>
where
    C: FirebirdClientDbEvents,
{
    /// Wait for an event to be posted on database
    pub fn wait_for_event(&mut self, name: String) -> Result<(), FbError> {
        self.cli.wait_for_event(&mut self.handle, name)?;

        Ok(())
    }
}

impl<C: FirebirdClient> Drop for Connection<C> {
    fn drop(&mut self) {
        // Ignore the possible error value
        let _ = self.cleanup_and_detach();
    }
}

/// Variant of the `StatementIter` borrows `Connection` and uses the statement cache
pub struct StmtIter<'a, R, C: FirebirdClient> {
    /// Statement cache data. Wrapped in option to allow taking the value to send back to the cache
    stmt_cache_data: Option<StmtCacheData<StatementData<C>>>,

    conn: &'a mut Connection<C>,

    _marker: marker::PhantomData<R>,
}

impl<R, C> Drop for StmtIter<'_, R, C>
where
    C: FirebirdClient,
{
    fn drop(&mut self) {
        let mut stmt_cache_data = self.stmt_cache_data.take().unwrap();

        if stmt_cache_data.stmt.close_cursor(self.conn).is_ok() {
            // Only cache statements whose cursor was closed successfully.
            StmtCache::insert_and_close(self.conn, stmt_cache_data).ok();
        } else {
            // A statement with an uncertain cursor state must not be reused.
            stmt_cache_data.stmt.close(self.conn).ok();
        }

        if !self.conn.in_transaction {
            // Commit the transaction
            self.conn.commit().ok();
        }
    }
}

impl<R, C> Iterator for StmtIter<'_, R, C>
where
    R: FromRow,
    C: FirebirdClient,
{
    type Item = Result<R, FbError>;

    fn next(&mut self) -> Option<Self::Item> {
        let stmt_cache_data = self.stmt_cache_data.as_mut().unwrap();

        self.conn
            .use_transaction(self.conn.def_confs_tr, move |tr| {
                Ok(stmt_cache_data
                    .stmt
                    .fetch(tr.conn, &mut tr.data)
                    .and_then(|row| row.map(FromRow::try_from).transpose())
                    .transpose())
            })
            .unwrap_or_default()
    }
}

impl<C> Queryable for Connection<C>
where
    C: FirebirdClient,
{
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

impl<C: FirebirdClient> Connection<C> {
    /// Open a query iterator and optionally return its prepared output aliases.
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
        self.open_query(sql, params, columns, None)
    }

    /// Like [`Queryable::query_iter`], and also return the access plan of the
    /// statement that runs. The plan is read from the prepared (or cached)
    /// statement just before its cursor opens: one info round trip, no second
    /// prepare. A failure to read the plan does not fail the query.
    pub fn query_iter_with_plan<'a, P, R>(
        &'a mut self,
        sql: &str,
        params: P,
    ) -> Result<crate::query::RowsWithPlan<'a, R>, FbError>
    where
        P: IntoParams,
        R: FromRow + 'static,
    {
        let mut plan = None;
        let iter = self.open_query(sql, params, None, Some(&mut plan))?;
        Ok((iter, plan.unwrap_or_else(plan_not_read)))
    }

    /// Like [`Queryable::query`], and also return the access plan of the
    /// statement that ran. See [`Connection::query_iter_with_plan`].
    pub fn query_with_plan<P, R>(
        &mut self,
        sql: &str,
        params: P,
    ) -> Result<(Vec<R>, PlanRead), FbError>
    where
        P: IntoParams,
        R: FromRow + 'static,
    {
        let (iter, plan) = self.query_iter_with_plan(sql, params)?;
        let rows = iter.collect::<Result<Vec<R>, FbError>>()?;
        Ok((rows, plan))
    }

    /// Like [`Execute::execute`], and also return the access plan of the
    /// statement that ran, read just before it executed.
    pub fn execute_with_plan<P>(
        &mut self,
        sql: &str,
        params: P,
    ) -> Result<(usize, PlanRead), FbError>
    where
        P: IntoParams,
    {
        let mut plan = None;
        let affected = self.execute_statement(sql, params, Some(&mut plan))?;
        Ok((affected, plan.unwrap_or_else(plan_not_read)))
    }

    fn open_query<'a, P, R>(
        &'a mut self,
        sql: &str,
        params: P,
        columns: Option<&mut Vec<String>>,
        plan: Option<&mut Option<PlanRead>>,
    ) -> Result<Box<dyn Iterator<Item = Result<R, FbError>> + 'a>, FbError>
    where
        P: IntoParams,
        R: FromRow + 'static,
    {
        let in_transaction = self.in_transaction;
        let stmt_cache_data = match self.use_transaction(self.def_confs_tr, |tr| {
            let params = params.to_params();

            // Get a statement from the cache
            let mut stmt_cache_data = StmtCache::get_or_prepare(tr, sql, params.named())?;

            if let Some(plan) = plan {
                *plan = Some(stmt_cache_data.stmt.plan(tr.conn));
            }

            match stmt_cache_data.stmt.query(tr.conn, &mut tr.data, params) {
                Ok(_) => {
                    if let Some(columns) = columns {
                        *columns = tr
                            .conn
                            .cli
                            .output_column_names(&stmt_cache_data.stmt.handle);
                    }
                    Ok(stmt_cache_data)
                }
                Err(e) => {
                    // A statement that failed to open its cursor must not be reused.
                    stmt_cache_data.stmt.close(tr.conn).ok();

                    Err(e)
                }
            }
        }) {
            Ok(stmt_cache_data) => stmt_cache_data,
            Err(error) => {
                if !in_transaction {
                    self.rollback().ok();
                }
                return Err(error);
            }
        };

        let iter = StmtIter {
            stmt_cache_data: Some(stmt_cache_data),
            conn: self,
            _marker: Default::default(),
        };

        Ok(Box::new(iter))
    }
}

impl<C> Execute for Connection<C>
where
    C: FirebirdClient,
{
    fn execute<P>(&mut self, sql: &str, params: P) -> Result<usize, FbError>
    where
        P: IntoParams,
    {
        self.execute_statement(sql, params, None)
    }

    fn execute_returnable<P, R>(&mut self, sql: &str, params: P) -> Result<R, FbError>
    where
        P: IntoParams,
        R: FromRow + 'static,
    {
        let params = params.to_params();

        self.with_transaction(|tr| {
            // Get a statement from the cache
            let mut stmt_cache_data = StmtCache::get_or_prepare(tr, sql, params.named())?;

            // Do not return now in case of error, because we need to return the statement to the cache
            let res = stmt_cache_data.stmt.execute2(tr.conn, &mut tr.data, params);

            match res {
                Ok(row) => {
                    StmtCache::insert_and_close(tr.conn, stmt_cache_data)?;
                    FromRow::try_from(row)
                }
                Err(error) => {
                    stmt_cache_data.stmt.close(tr.conn).ok();
                    Err(error)
                }
            }
        })
    }
}

impl<C: FirebirdClient> Connection<C> {
    fn execute_statement<P>(
        &mut self,
        sql: &str,
        params: P,
        plan: Option<&mut Option<PlanRead>>,
    ) -> Result<usize, FbError>
    where
        P: IntoParams,
    {
        let params = params.to_params();

        self.with_transaction(|tr| {
            // Get a statement from the cache
            let mut stmt_cache_data = StmtCache::get_or_prepare(tr, sql, params.named())?;

            if let Some(plan) = plan {
                *plan = Some(stmt_cache_data.stmt.plan(tr.conn));
            }

            // Do not return now in case of error, because we need to return the statement to the cache
            let res = stmt_cache_data.stmt.execute(tr.conn, &mut tr.data, params);

            match res {
                Ok(value) => {
                    StmtCache::insert_and_close(tr.conn, stmt_cache_data)?;
                    Ok(value)
                }
                Err(error) => {
                    stmt_cache_data.stmt.close(tr.conn).ok();
                    Err(error)
                }
            }
        })
    }
}

/// Zero-copy row streaming, pure-rust backend only.
#[cfg(feature = "pure_rust")]
impl Connection<rsfbclient_rust::RustFbClient> {
    /// Runs `sql` and hands each row to `visit` with no per-row allocation: the
    /// row is decoded straight into a reusable `Vec<RawValue>`, where text
    /// borrows the connection read buffer instead of being copied into a
    /// `String`. Runs in the default transaction.
    ///
    /// The statement must have no blob columns (a blob needs its own round-trips,
    /// which this path does not do); use [`Self::query_iter`] for those.
    pub fn stream_raw<F>(&mut self, sql: &str, mut visit: F) -> Result<(), FbError>
    where
        F: FnMut(&[rsfbclient_rust::RawValue]) -> Result<(), FbError>,
    {
        use crate::statement::StatementData;

        self.with_transaction(|tr| {
            let mut stmt = StatementData::prepare(tr.conn, &mut tr.data, sql, false)?;

            let result = (|| {
                // Execute opens the select cursor; the rows are pulled by stream_raw.
                stmt.query(tr.conn, &mut tr.data, ())?;
                tr.conn.cli.stream_raw(&mut stmt.handle, &mut visit)
            })();

            stmt.close(tr.conn).ok();

            result
        })
    }
}

#[cfg(test)]
mk_tests_default! {
    use crate::*;

    #[test]
    fn remote_connection() -> Result<(), FbError> {
        let conn = cbuilder().connect()?;

        conn.close().expect("error closing the connection");

        Ok(())
    }

    #[test]
    fn query_iter() -> Result<(), FbError> {
        let mut conn = cbuilder().connect()?;

        let mut rows = 0;

        for row in conn
            .query_iter("SELECT -3 FROM RDB$DATABASE WHERE 1 = ?", (1,))?
        {
            let (v,): (i32,) = row?;

            assert_eq!(v, -3);

            rows += 1;
        }

        assert_eq!(rows, 1);

        Ok(())
    }
}
