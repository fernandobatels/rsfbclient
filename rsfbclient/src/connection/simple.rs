//!
//! A generic connection API. Intended to work with
//! multiple connection types/variations.
//!

use super::{paged::PageConnection, ArrayReadContext};
use crate::{
    Connection, Execute, FbError, FromRow, IntoParams, PagedQuery, PausedPagedQuery, Queryable,
};
use rsfbclient_core::{BlobFetchMode, BlobReference, StmtType, TransactionConfiguration};

#[cfg(feature = "linking")]
use rsfbclient_native::DynLink;
#[cfg(feature = "dynamic_loading")]
use rsfbclient_native::DynLoad;
#[cfg(any(feature = "linking", feature = "dynamic_loading"))]
use rsfbclient_native::NativeFbClient;
#[cfg(feature = "pure_rust")]
use rsfbclient_rust::RustFbClient;
use std::convert::{From, TryFrom};

/// A SELECT cursor with access to the transaction that owns its ARRAY values.
pub trait QueryCursor {
    fn fetch(&mut self) -> Result<Option<crate::Row>, FbError>;
    fn array_reader(&mut self) -> &mut dyn ArrayReadContext;
    /// Borrow a deferred BLOB from the transaction that owns these rows.
    fn blob(&mut self, _locator: BlobReference) -> Result<crate::Blob<'_>, FbError> {
        Err("This cursor does not support deferred BLOBs".into())
    }
}

impl<C: rsfbclient_core::FirebirdClient> QueryCursor
    for crate::statement::StatementFetch<'_, '_, crate::Row, C>
{
    fn fetch(&mut self) -> Result<Option<crate::Row>, FbError> {
        crate::statement::StatementFetch::fetch(self)
    }

    fn array_reader(&mut self) -> &mut dyn ArrayReadContext {
        self.tr
    }

    fn blob(&mut self, locator: BlobReference) -> Result<crate::Blob<'_>, FbError> {
        self.tr.blob(locator)
    }
}

fn with_query_cursor<C: rsfbclient_core::FirebirdClient, T>(
    connection: &mut Connection<C>,
    sql: &str,
    params: Vec<crate::SqlType>,
    describe: bool,
    consume: impl FnOnce(
        &[String],
        Vec<rsfbclient_core::ColumnDesc>,
        &mut dyn QueryCursor,
    ) -> Result<T, FbError>,
) -> Result<T, FbError> {
    connection.with_transaction(|transaction| {
        let mut statement = crate::Statement::prepare(transaction, sql, false)?;
        if !matches!(
            statement.data.stmt_type,
            StmtType::Select | StmtType::SelectForUpd
        ) {
            return Err("This method requires a SELECT statement".into());
        }
        let columns = statement
            .tr
            .conn
            .cli
            .output_column_names(&statement.data.handle);
        let descriptors = if describe {
            statement.describe()?.columns
        } else {
            Vec::new()
        };
        let mut rows = statement.query::<crate::Row, _>(params)?;
        consume(&columns, descriptors, &mut rows)
    })
}

/// A connection API without client types
pub struct SimpleConnection {
    pub(crate) inner: TypeConnectionContainer,
}

impl SimpleConnection {
    /// Enable deferred BLOBs for new statements in an explicit transaction.
    /// Returns the previous mode.
    pub fn set_blob_fetch_mode(&mut self, mode: BlobFetchMode) -> Result<BlobFetchMode, FbError> {
        match &mut self.inner {
            #[cfg(feature = "linking")]
            TypeConnectionContainer::NativeDynLink(c) => c.set_blob_fetch_mode(mode),
            #[cfg(feature = "dynamic_loading")]
            TypeConnectionContainer::NativeDynLoad(c) => c.set_blob_fetch_mode(mode),
            #[cfg(feature = "pure_rust")]
            TypeConnectionContainer::PureRust(c) => c.set_blob_fetch_mode(mode),
        }
    }

    /// Borrow the deferred BLOB identified by a locator from this transaction.
    pub fn blob(&mut self, locator: crate::BlobReference) -> Result<crate::Blob<'_>, FbError> {
        match &mut self.inner {
            #[cfg(feature = "linking")]
            TypeConnectionContainer::NativeDynLink(c) => c.blob(locator),
            #[cfg(feature = "dynamic_loading")]
            TypeConnectionContainer::NativeDynLoad(c) => c.blob(locator),
            #[cfg(feature = "pure_rust")]
            TypeConnectionContainer::PureRust(c) => c.blob(locator),
        }
    }

    /// Read prepared column names and stream rows from the same SELECT.
    pub fn with_query_cursor<T>(
        &mut self,
        sql: &str,
        consume: impl FnOnce(&[String], &mut dyn QueryCursor) -> Result<T, FbError>,
    ) -> Result<T, FbError> {
        self.with_query_cursor_params(sql, Vec::new(), consume)
    }

    pub fn with_query_cursor_params<T>(
        &mut self,
        sql: &str,
        params: Vec<crate::SqlType>,
        consume: impl FnOnce(&[String], &mut dyn QueryCursor) -> Result<T, FbError>,
    ) -> Result<T, FbError> {
        self.query_cursor_impl(sql, params, false, |names, _, cursor| {
            consume(names, cursor)
        })
    }

    /// Read output descriptors from the prepared SELECT before opening its cursor.
    pub fn with_described_query_cursor<T>(
        &mut self,
        sql: &str,
        params: Vec<crate::SqlType>,
        consume: impl FnOnce(
            &[String],
            Vec<rsfbclient_core::ColumnDesc>,
            &mut dyn QueryCursor,
        ) -> Result<T, FbError>,
    ) -> Result<T, FbError> {
        self.query_cursor_impl(sql, params, true, consume)
    }

    fn query_cursor_impl<T>(
        &mut self,
        sql: &str,
        params: Vec<crate::SqlType>,
        describe: bool,
        consume: impl FnOnce(
            &[String],
            Vec<rsfbclient_core::ColumnDesc>,
            &mut dyn QueryCursor,
        ) -> Result<T, FbError>,
    ) -> Result<T, FbError> {
        match &mut self.inner {
            #[cfg(feature = "linking")]
            TypeConnectionContainer::NativeDynLink(c) => {
                with_query_cursor(c, sql, params, describe, consume)
            }
            #[cfg(feature = "dynamic_loading")]
            TypeConnectionContainer::NativeDynLoad(c) => {
                with_query_cursor(c, sql, params, describe, consume)
            }
            #[cfg(feature = "pure_rust")]
            TypeConnectionContainer::PureRust(c) => {
                with_query_cursor(c, sql, params, describe, consume)
            }
        }
    }

    /// Borrow the underlying native dyn link connection without consuming it.
    /// Returns `None` for a different client implementation.
    #[cfg(feature = "linking")]
    #[allow(unreachable_patterns)]
    pub fn as_native_dyn_link(&self) -> Option<&Connection<NativeFbClient<DynLink>>> {
        match &self.inner {
            TypeConnectionContainer::NativeDynLink(connection) => Some(connection),
            _ => None,
        }
    }

    /// Borrow the underlying native dyn link connection without consuming it.
    /// Returns `None` for a different client implementation.
    #[cfg(feature = "linking")]
    #[allow(unreachable_patterns)]
    pub fn as_native_dyn_link_mut(&mut self) -> Option<&mut Connection<NativeFbClient<DynLink>>> {
        match &mut self.inner {
            TypeConnectionContainer::NativeDynLink(connection) => Some(connection),
            _ => None,
        }
    }

    /// Borrow the underlying native dyn load connection without consuming it.
    /// Returns `None` for a different client implementation.
    #[cfg(feature = "dynamic_loading")]
    #[allow(unreachable_patterns)]
    pub fn as_native_dyn_load(&self) -> Option<&Connection<NativeFbClient<DynLoad>>> {
        match &self.inner {
            TypeConnectionContainer::NativeDynLoad(connection) => Some(connection),
            _ => None,
        }
    }

    /// Borrow the underlying native dyn load connection without consuming it.
    /// Returns `None` for a different client implementation.
    #[cfg(feature = "dynamic_loading")]
    #[allow(unreachable_patterns)]
    pub fn as_native_dyn_load_mut(&mut self) -> Option<&mut Connection<NativeFbClient<DynLoad>>> {
        match &mut self.inner {
            TypeConnectionContainer::NativeDynLoad(connection) => Some(connection),
            _ => None,
        }
    }

    /// Borrow the underlying pure rust connection without consuming it.
    /// Returns `None` for a different client implementation.
    #[cfg(feature = "pure_rust")]
    #[allow(unreachable_patterns)]
    pub fn as_pure_rust(&self) -> Option<&Connection<RustFbClient>> {
        match &self.inner {
            TypeConnectionContainer::PureRust(connection) => Some(connection),
            _ => None,
        }
    }

    /// Borrow the underlying pure rust connection without consuming it.
    /// Returns `None` for a different client implementation.
    #[cfg(feature = "pure_rust")]
    #[allow(unreachable_patterns)]
    pub fn as_pure_rust_mut(&mut self) -> Option<&mut Connection<RustFbClient>> {
        match &mut self.inner {
            TypeConnectionContainer::PureRust(connection) => Some(connection),
            _ => None,
        }
    }
    /// Check an idle remote attachment without issuing SQL. On timeout the
    /// attachment is aborted because its unread response cannot be reused.
    /// Only call on TCP connections, with exclusive ownership for this call.
    pub fn probe_remote(&mut self, timeout: std::time::Duration) -> Result<(), FbError> {
        use std::sync::mpsc::{self, RecvTimeoutError};

        // The scope joins the watchdog before the connection can be dropped
        // or the caller can start a different operation on it.
        // An older native client may lack the asynchronous abort API.
        let Ok(interrupt) = (unsafe { self.disposable_interrupt() }) else {
            return Ok(());
        };
        std::thread::scope(|scope| {
            let (done, pending) = mpsc::channel::<()>();
            let watchdog = scope.spawn(move || {
                if pending.recv_timeout(timeout) == Err(RecvTimeoutError::Timeout) {
                    let _ = interrupt();
                    return true;
                }
                false
            });
            let result = match &mut self.inner {
                #[cfg(feature = "linking")]
                TypeConnectionContainer::NativeDynLink(connection) => {
                    connection.cli.probe_attachment(&mut connection.handle)
                }
                #[cfg(feature = "dynamic_loading")]
                TypeConnectionContainer::NativeDynLoad(connection) => {
                    connection.cli.probe_attachment(&mut connection.handle)
                }
                #[cfg(feature = "pure_rust")]
                TypeConnectionContainer::PureRust(connection) => {
                    connection.cli.probe_attachment(&mut connection.handle)
                }
            };
            drop(done);
            if watchdog
                .join()
                .map_err(|_| "Connection check watchdog failed")?
            {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "Firebird did not answer the connection check",
                )
                .into());
            }
            result
        })
    }
}

pub(crate) enum TypeConnectionContainer {
    #[cfg(feature = "linking")]
    NativeDynLink(Connection<NativeFbClient<DynLink>>),
    #[cfg(feature = "dynamic_loading")]
    NativeDynLoad(Connection<NativeFbClient<DynLoad>>),
    #[cfg(feature = "pure_rust")]
    PureRust(Connection<RustFbClient>),
}

#[cfg(feature = "linking")]
impl From<Connection<NativeFbClient<DynLink>>> for SimpleConnection {
    fn from(conn: Connection<NativeFbClient<DynLink>>) -> Self {
        let inner = TypeConnectionContainer::NativeDynLink(conn);
        SimpleConnection { inner }
    }
}

#[cfg(feature = "linking")]
impl TryFrom<SimpleConnection> for Connection<NativeFbClient<DynLink>> {
    type Error = FbError;

    fn try_from(conn: SimpleConnection) -> Result<Self, Self::Error> {
        #[allow(irrefutable_let_patterns)]
        if let TypeConnectionContainer::NativeDynLink(c) = conn.inner {
            Ok(c)
        } else {
            Err(FbError::from("This isn't a NativeDynLink connection"))
        }
    }
}

#[cfg(feature = "dynamic_loading")]
impl From<Connection<NativeFbClient<DynLoad>>> for SimpleConnection {
    fn from(conn: Connection<NativeFbClient<DynLoad>>) -> Self {
        let inner = TypeConnectionContainer::NativeDynLoad(conn);
        SimpleConnection { inner }
    }
}

#[cfg(feature = "dynamic_loading")]
impl TryFrom<SimpleConnection> for Connection<NativeFbClient<DynLoad>> {
    type Error = FbError;

    fn try_from(conn: SimpleConnection) -> Result<Self, Self::Error> {
        #[allow(irrefutable_let_patterns)]
        if let TypeConnectionContainer::NativeDynLoad(c) = conn.inner {
            Ok(c)
        } else {
            Err(FbError::from("This isn't a NativeDynLoad connection"))
        }
    }
}

#[cfg(feature = "pure_rust")]
impl From<Connection<RustFbClient>> for SimpleConnection {
    fn from(conn: Connection<RustFbClient>) -> Self {
        let inner = TypeConnectionContainer::PureRust(conn);
        SimpleConnection { inner }
    }
}

#[cfg(feature = "pure_rust")]
impl TryFrom<SimpleConnection> for Connection<RustFbClient> {
    type Error = FbError;

    fn try_from(conn: SimpleConnection) -> Result<Self, Self::Error> {
        #[allow(irrefutable_let_patterns)]
        if let TypeConnectionContainer::PureRust(c) = conn.inner {
            Ok(c)
        } else {
            Err(FbError::from("This isn't a PureRust connection"))
        }
    }
}

impl SimpleConnection {
    /// Drop the current database
    pub fn drop_database(self) -> Result<(), FbError> {
        match self.inner {
            #[cfg(feature = "linking")]
            TypeConnectionContainer::NativeDynLink(c) => c.drop_database(),
            #[cfg(feature = "dynamic_loading")]
            TypeConnectionContainer::NativeDynLoad(c) => c.drop_database(),
            #[cfg(feature = "pure_rust")]
            TypeConnectionContainer::PureRust(c) => c.drop_database(),
        }
    }

    /// Close the current connection.
    pub fn close(self) -> Result<(), FbError> {
        match self.inner {
            #[cfg(feature = "linking")]
            TypeConnectionContainer::NativeDynLink(c) => c.close(),
            #[cfg(feature = "dynamic_loading")]
            TypeConnectionContainer::NativeDynLoad(c) => c.close(),
            #[cfg(feature = "pure_rust")]
            TypeConnectionContainer::PureRust(c) => c.close(),
        }
    }

    /// Request an attachment counter without starting or changing a transaction.
    pub fn probe_attachment(&mut self) -> Result<(), FbError> {
        match &mut self.inner {
            #[cfg(feature = "linking")]
            TypeConnectionContainer::NativeDynLink(connection) => connection.probe_attachment(),
            #[cfg(feature = "dynamic_loading")]
            TypeConnectionContainer::NativeDynLoad(connection) => connection.probe_attachment(),
            #[cfg(feature = "pure_rust")]
            TypeConnectionContainer::PureRust(connection) => connection.probe_attachment(),
        }
    }

    /// Read the engine's database GUID and file ID without querying SQL tables.
    pub fn database_identity(&mut self) -> Result<rsfbclient_core::DatabaseIdentity, FbError> {
        match &mut self.inner {
            #[cfg(feature = "linking")]
            TypeConnectionContainer::NativeDynLink(connection) => connection.database_identity(),
            #[cfg(feature = "dynamic_loading")]
            TypeConnectionContainer::NativeDynLoad(connection) => connection.database_identity(),
            #[cfg(feature = "pure_rust")]
            TypeConnectionContainer::PureRust(connection) => connection.database_identity(),
        }
    }

    /// List limbo transaction IDs that are visible to this attachment.
    pub fn limbo_ids(&mut self) -> Result<Vec<u64>, FbError> {
        match &mut self.inner {
            #[cfg(feature = "linking")]
            TypeConnectionContainer::NativeDynLink(connection) => connection.limbo_ids(),
            #[cfg(feature = "dynamic_loading")]
            TypeConnectionContainer::NativeDynLoad(connection) => connection.limbo_ids(),
            #[cfg(feature = "pure_rust")]
            TypeConnectionContainer::PureRust(connection) => connection.limbo_ids(),
        }
    }

    /// Enable or disable measurement of statement preparation.
    pub fn set_prepare_timing_enabled(&mut self, enabled: bool) {
        match &mut self.inner {
            #[cfg(feature = "linking")]
            TypeConnectionContainer::NativeDynLink(c) => c.set_prepare_timing_enabled(enabled),
            #[cfg(feature = "dynamic_loading")]
            TypeConnectionContainer::NativeDynLoad(c) => c.set_prepare_timing_enabled(enabled),
            #[cfg(feature = "pure_rust")]
            TypeConnectionContainer::PureRust(c) => c.set_prepare_timing_enabled(enabled),
        }
    }

    /// The database information a health check reads. See [`Connection::database_info`](crate::Connection::database_info).
    pub fn database_info(&mut self) -> Result<rsfbclient_core::dbinfo::DbInfo, FbError> {
        match &mut self.inner {
            #[cfg(feature = "linking")]
            TypeConnectionContainer::NativeDynLink(connection) => connection.database_info(),
            #[cfg(feature = "dynamic_loading")]
            TypeConnectionContainer::NativeDynLoad(connection) => connection.database_info(),
            #[cfg(feature = "pure_rust")]
            TypeConnectionContainer::PureRust(connection) => connection.database_info(),
        }
    }

    /// Read database health information with an explicit Firebird 6+ counter scope.
    /// See [`Connection::database_info_with_scope`](crate::Connection::database_info_with_scope).
    pub fn database_info_with_scope(
        &mut self,
        scope: rsfbclient_core::dbinfo::DbInfoCounterScope,
    ) -> Result<rsfbclient_core::dbinfo::DbInfo, FbError> {
        match &mut self.inner {
            #[cfg(feature = "linking")]
            TypeConnectionContainer::NativeDynLink(connection) => {
                connection.database_info_with_scope(scope)
            }
            #[cfg(feature = "dynamic_loading")]
            TypeConnectionContainer::NativeDynLoad(connection) => {
                connection.database_info_with_scope(scope)
            }
            #[cfg(feature = "pure_rust")]
            TypeConnectionContainer::PureRust(connection) => {
                connection.database_info_with_scope(scope)
            }
        }
    }

    /// Most recent preparation duration. Cached statements and disabled timing report zero.
    pub fn last_prepare_duration(&self) -> std::time::Duration {
        match &self.inner {
            #[cfg(feature = "linking")]
            TypeConnectionContainer::NativeDynLink(c) => c.last_prepare_duration(),
            #[cfg(feature = "dynamic_loading")]
            TypeConnectionContainer::NativeDynLoad(c) => c.last_prepare_duration(),
            #[cfg(feature = "pure_rust")]
            TypeConnectionContainer::PureRust(c) => c.last_prepare_duration(),
        }
    }

    /// Release cached prepared statements without changing the transaction
    /// or configured cache capacity.
    pub fn clear_statement_cache(&mut self) -> Result<(), FbError> {
        match &mut self.inner {
            #[cfg(feature = "linking")]
            TypeConnectionContainer::NativeDynLink(c) => c.clear_statement_cache(),
            #[cfg(feature = "dynamic_loading")]
            TypeConnectionContainer::NativeDynLoad(c) => c.clear_statement_cache(),
            #[cfg(feature = "pure_rust")]
            TypeConnectionContainer::PureRust(c) => c.clear_statement_cache(),
        }
    }

    /// Bound every socket read and write of this connection. Returns `false`
    /// when the client cannot (native connections).
    /// See [`Connection::set_io_timeout`](crate::Connection::set_io_timeout).
    pub fn set_io_timeout(
        &mut self,
        timeout: Option<std::time::Duration>,
    ) -> Result<bool, FbError> {
        match &mut self.inner {
            #[cfg(feature = "linking")]
            TypeConnectionContainer::NativeDynLink(c) => c.set_io_timeout(timeout),
            #[cfg(feature = "dynamic_loading")]
            TypeConnectionContainer::NativeDynLoad(c) => c.set_io_timeout(timeout),
            #[cfg(feature = "pure_rust")]
            TypeConnectionContainer::PureRust(c) => c.set_io_timeout(timeout),
        }
    }

    /// Prepare a statement without executing it and return its server classification.
    pub fn prepare_statement_type(
        &mut self,
        sql: &str,
    ) -> Result<rsfbclient_core::StmtType, FbError> {
        match &mut self.inner {
            #[cfg(feature = "linking")]
            TypeConnectionContainer::NativeDynLink(c) => c.prepare_statement_type(sql),
            #[cfg(feature = "dynamic_loading")]
            TypeConnectionContainer::NativeDynLoad(c) => c.prepare_statement_type(sql),
            #[cfg(feature = "pure_rust")]
            TypeConnectionContainer::PureRust(c) => c.prepare_statement_type(sql),
        }
    }

    /// Prepare and describe a statement without opening a cursor.
    ///
    /// Set `named_params` to parse named parameters as in [`Transaction::prepare`](crate::Transaction::prepare).
    pub fn describe_statement(
        &mut self,
        sql: &str,
        named_params: bool,
    ) -> Result<rsfbclient_core::StatementDescription, FbError> {
        match &mut self.inner {
            #[cfg(feature = "linking")]
            TypeConnectionContainer::NativeDynLink(c) => c.describe_statement(sql, named_params),
            #[cfg(feature = "dynamic_loading")]
            TypeConnectionContainer::NativeDynLoad(c) => c.describe_statement(sql, named_params),
            #[cfg(feature = "pure_rust")]
            TypeConnectionContainer::PureRust(c) => c.describe_statement(sql, named_params),
        }
    }

    /// Prepare a statement and read its access plan without executing it.
    ///
    /// Set `named_params` to parse named parameters as in [`Transaction::prepare`](crate::Transaction::prepare).
    pub fn statement_plan(
        &mut self,
        sql: &str,
        named_params: bool,
    ) -> Result<rsfbclient_core::StmtPlan, FbError> {
        match &mut self.inner {
            #[cfg(feature = "linking")]
            TypeConnectionContainer::NativeDynLink(c) => c.statement_plan(sql, named_params),
            #[cfg(feature = "dynamic_loading")]
            TypeConnectionContainer::NativeDynLoad(c) => c.statement_plan(sql, named_params),
            #[cfg(feature = "pure_rust")]
            TypeConnectionContainer::PureRust(c) => c.statement_plan(sql, named_params),
        }
    }

    /// Begins a new transaction, and instructs all the `query` and `execute` methods
    /// performed in the [`SimpleConnection`] type to not automatically commit and rollback
    /// until [`commit`][`SimpleConnection::commit`] or [`rollback`][`SimpleConnection::rollback`] are called
    pub fn begin_transaction(&mut self) -> Result<(), FbError> {
        match &mut self.inner {
            #[cfg(feature = "linking")]
            TypeConnectionContainer::NativeDynLink(c) => c.begin_transaction(),
            #[cfg(feature = "dynamic_loading")]
            TypeConnectionContainer::NativeDynLoad(c) => c.begin_transaction(),
            #[cfg(feature = "pure_rust")]
            TypeConnectionContainer::PureRust(c) => c.begin_transaction(),
        }
    }

    /// Like [`Queryable::query_iter`](crate::Queryable::query_iter), and also
    /// return the access plan of the statement that runs, read just before its
    /// cursor opens. A failure to read the plan does not fail the query.
    pub fn query_iter_with_plan<'a, P, R>(
        &'a mut self,
        sql: &str,
        params: P,
    ) -> Result<crate::query::RowsWithPlan<'a, R>, FbError>
    where
        P: IntoParams,
        R: FromRow + 'static,
    {
        match &mut self.inner {
            #[cfg(feature = "linking")]
            TypeConnectionContainer::NativeDynLink(c) => c.query_iter_with_plan(sql, params),
            #[cfg(feature = "dynamic_loading")]
            TypeConnectionContainer::NativeDynLoad(c) => c.query_iter_with_plan(sql, params),
            #[cfg(feature = "pure_rust")]
            TypeConnectionContainer::PureRust(c) => c.query_iter_with_plan(sql, params),
        }
    }

    /// Like [`Queryable::query`](crate::Queryable::query), and also return the
    /// access plan of the statement that ran.
    pub fn query_with_plan<P, R>(
        &mut self,
        sql: &str,
        params: P,
    ) -> Result<(Vec<R>, crate::PlanRead), FbError>
    where
        P: IntoParams,
        R: FromRow + 'static,
    {
        match &mut self.inner {
            #[cfg(feature = "linking")]
            TypeConnectionContainer::NativeDynLink(c) => c.query_with_plan(sql, params),
            #[cfg(feature = "dynamic_loading")]
            TypeConnectionContainer::NativeDynLoad(c) => c.query_with_plan(sql, params),
            #[cfg(feature = "pure_rust")]
            TypeConnectionContainer::PureRust(c) => c.query_with_plan(sql, params),
        }
    }

    /// Like [`Execute::execute`](crate::Execute::execute), and also return the
    /// access plan of the statement that ran, read just before it executed.
    pub fn execute_with_plan<P>(
        &mut self,
        sql: &str,
        params: P,
    ) -> Result<(usize, crate::PlanRead), FbError>
    where
        P: IntoParams,
    {
        match &mut self.inner {
            #[cfg(feature = "linking")]
            TypeConnectionContainer::NativeDynLink(c) => c.execute_with_plan(sql, params),
            #[cfg(feature = "dynamic_loading")]
            TypeConnectionContainer::NativeDynLoad(c) => c.execute_with_plan(sql, params),
            #[cfg(feature = "pure_rust")]
            TypeConnectionContainer::PureRust(c) => c.execute_with_plan(sql, params),
        }
    }

    /// Begins a new transaction with a custom transaction configuration, and instructs
    /// all the `query` and `execute` methods performed in the [`SimpleConnection`] type
    /// to not automatically commit and rollback until [`commit`][`SimpleConnection::commit`]
    /// or [`rollback`][`SimpleConnection::rollback`] are called
    pub fn begin_transaction_config(
        &mut self,
        confs: TransactionConfiguration,
    ) -> Result<(), FbError> {
        match &mut self.inner {
            #[cfg(feature = "linking")]
            TypeConnectionContainer::NativeDynLink(c) => c.begin_transaction_config(confs),
            #[cfg(feature = "dynamic_loading")]
            TypeConnectionContainer::NativeDynLoad(c) => c.begin_transaction_config(confs),
            #[cfg(feature = "pure_rust")]
            TypeConnectionContainer::PureRust(c) => c.begin_transaction_config(confs),
        }
    }

    /// Start an explicit transaction with a protected-write table reservation.
    /// Supply the table's catalog name without SQL quotes.
    pub fn begin_transaction_reserving(
        &mut self,
        configuration: TransactionConfiguration,
        table: &str,
    ) -> Result<(), FbError> {
        self.begin_transaction_reserving_in_schema(configuration, None, table)
    }

    /// Start an explicit transaction with a protected-write table reservation,
    /// optionally qualified with a Firebird 6+ schema (`isc_tpb_lock_table_schema`).
    /// Supply catalog names without SQL quotes.
    pub fn begin_transaction_reserving_in_schema(
        &mut self,
        configuration: TransactionConfiguration,
        schema: Option<&str>,
        table: &str,
    ) -> Result<(), FbError> {
        match &mut self.inner {
            #[cfg(feature = "linking")]
            TypeConnectionContainer::NativeDynLink(c) => {
                c.begin_transaction_reserving_in_schema(configuration, schema, table)
            }
            #[cfg(feature = "dynamic_loading")]
            TypeConnectionContainer::NativeDynLoad(c) => {
                c.begin_transaction_reserving_in_schema(configuration, schema, table)
            }
            #[cfg(feature = "pure_rust")]
            TypeConnectionContainer::PureRust(c) => {
                c.begin_transaction_reserving_in_schema(configuration, schema, table)
            }
        }
    }

    /// Commit the default transaction
    pub fn commit(&mut self) -> Result<(), FbError> {
        match &mut self.inner {
            #[cfg(feature = "linking")]
            TypeConnectionContainer::NativeDynLink(c) => c.commit(),
            #[cfg(feature = "dynamic_loading")]
            TypeConnectionContainer::NativeDynLoad(c) => c.commit(),
            #[cfg(feature = "pure_rust")]
            TypeConnectionContainer::PureRust(c) => c.commit(),
        }
    }

    /// Rollback the default transaction
    pub fn rollback(&mut self) -> Result<(), FbError> {
        match &mut self.inner {
            #[cfg(feature = "linking")]
            TypeConnectionContainer::NativeDynLink(c) => c.rollback(),
            #[cfg(feature = "dynamic_loading")]
            TypeConnectionContainer::NativeDynLoad(c) => c.rollback(),
            #[cfg(feature = "pure_rust")]
            TypeConnectionContainer::PureRust(c) => c.rollback(),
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
    pub fn commit_retaining(&mut self) -> Result<(), FbError> {
        match &mut self.inner {
            #[cfg(feature = "linking")]
            TypeConnectionContainer::NativeDynLink(c) => c.commit_retaining(),
            #[cfg(feature = "dynamic_loading")]
            TypeConnectionContainer::NativeDynLoad(c) => c.commit_retaining(),
            #[cfg(feature = "pure_rust")]
            TypeConnectionContainer::PureRust(c) => c.commit_retaining(),
        }
    }

    /// Roll back pending changes and keep the active transaction and its settings.
    pub fn rollback_retaining(&mut self) -> Result<(), FbError> {
        match &mut self.inner {
            #[cfg(feature = "linking")]
            TypeConnectionContainer::NativeDynLink(c) => c.rollback_retaining(),
            #[cfg(feature = "dynamic_loading")]
            TypeConnectionContainer::NativeDynLoad(c) => c.rollback_retaining(),
            #[cfg(feature = "pure_rust")]
            TypeConnectionContainer::PureRust(c) => c.rollback_retaining(),
        }
    }

    /// Wait for an event to be posted on database
    pub fn wait_for_event(&mut self, name: String) -> Result<(), FbError> {
        match &mut self.inner {
            #[cfg(feature = "linking")]
            TypeConnectionContainer::NativeDynLink(c) => c.wait_for_event(name),
            #[cfg(feature = "dynamic_loading")]
            TypeConnectionContainer::NativeDynLoad(c) => c.wait_for_event(name),
            #[cfg(feature = "pure_rust")]
            TypeConnectionContainer::PureRust(c) => c.wait_for_event(name),
        }
    }
}

impl Execute for SimpleConnection {
    fn execute<P>(&mut self, sql: &str, params: P) -> Result<usize, FbError>
    where
        P: IntoParams,
    {
        match &mut self.inner {
            #[cfg(feature = "linking")]
            TypeConnectionContainer::NativeDynLink(c) => c.execute(sql, params),
            #[cfg(feature = "dynamic_loading")]
            TypeConnectionContainer::NativeDynLoad(c) => c.execute(sql, params),
            #[cfg(feature = "pure_rust")]
            TypeConnectionContainer::PureRust(c) => c.execute(sql, params),
        }
    }

    fn execute_returnable<P, R>(&mut self, sql: &str, params: P) -> Result<R, FbError>
    where
        P: IntoParams,
        R: FromRow + 'static,
    {
        match &mut self.inner {
            #[cfg(feature = "linking")]
            TypeConnectionContainer::NativeDynLink(c) => c.execute_returnable(sql, params),
            #[cfg(feature = "dynamic_loading")]
            TypeConnectionContainer::NativeDynLoad(c) => c.execute_returnable(sql, params),
            #[cfg(feature = "pure_rust")]
            TypeConnectionContainer::PureRust(c) => c.execute_returnable(sql, params),
        }
    }
}

impl Queryable for SimpleConnection {
    fn query_iter<'a, P, R>(
        &'a mut self,
        sql: &str,
        params: P,
    ) -> Result<Box<dyn Iterator<Item = Result<R, FbError>> + 'a>, FbError>
    where
        P: IntoParams,
        R: FromRow + 'static,
    {
        match &mut self.inner {
            #[cfg(feature = "linking")]
            TypeConnectionContainer::NativeDynLink(c) => c.query_iter(sql, params),
            #[cfg(feature = "dynamic_loading")]
            TypeConnectionContainer::NativeDynLoad(c) => c.query_iter(sql, params),
            #[cfg(feature = "pure_rust")]
            TypeConnectionContainer::PureRust(c) => c.query_iter(sql, params),
        }
    }
}

#[cfg(test)]
mk_tests_default! {
    use crate::*;

    #[test]
    fn into() -> Result<(), FbError> {
        let conn: SimpleConnection = cbuilder()
            .connect()?
            .into();

        conn.close()?;

        Ok(())
    }

    #[test]
    fn execute() -> Result<(), FbError> {
        let mut conn: SimpleConnection = cbuilder()
            .connect()?
            .into();

        conn.execute("DROP TABLE SIMPLE_CONN_EXEC_TEST", ()).ok();
        conn.execute("CREATE TABLE SIMPLE_CONN_EXEC_TEST (id int)", ())?;

        let returning: (i32,) = conn.execute_returnable("insert into SIMPLE_CONN_EXEC_TEST (id) values (10) returning id", ())?;
        assert_eq!((10,), returning);

        Ok(())
    }

    #[test]
    fn query() -> Result<(), FbError> {
        let mut conn: SimpleConnection = cbuilder()
            .connect()?
            .into();

        let (a,): (i32,) = conn.query_first(
                "select cast(100 as int) from rdb$database",
                (),
            )?.unwrap();
        assert_eq!(100, a);

        Ok(())
    }
}

impl SimpleConnection {
    /// Read prepared aliases and stream a query, including empty results.
    pub fn query_iter_with_columns<'a, P, R>(
        &'a mut self,
        sql: &str,
        params: P,
        columns: &mut Vec<String>,
    ) -> Result<Box<dyn Iterator<Item = Result<R, FbError>> + 'a>, FbError>
    where
        P: IntoParams,
        R: FromRow + 'static,
    {
        match &mut self.inner {
            #[cfg(feature = "linking")]
            TypeConnectionContainer::NativeDynLink(c) => {
                c.query_iter_with_columns(sql, params, Some(columns))
            }
            #[cfg(feature = "dynamic_loading")]
            TypeConnectionContainer::NativeDynLoad(c) => {
                c.query_iter_with_columns(sql, params, Some(columns))
            }
            #[cfg(feature = "pure_rust")]
            TypeConnectionContainer::PureRust(c) => {
                c.query_iter_with_columns(sql, params, Some(columns))
            }
        }
    }

    /// Open a SELECT cursor in the explicitly active default transaction.
    pub fn query_paged(
        &mut self,
        sql: &str,
        params: Vec<crate::SqlType>,
    ) -> Result<PagedQuery<'_>, FbError> {
        let state = self.start_page(sql, params, None)?;
        Ok(self.resume_paged_query(state))
    }

    /// Read output metadata before execution. Querying the statement again
    /// after a partial fetch can consume a pending server error.
    pub fn query_paged_described(
        &mut self,
        sql: &str,
        params: Vec<crate::SqlType>,
    ) -> Result<(PagedQuery<'_>, Vec<rsfbclient_core::ColumnDesc>), FbError> {
        let mut columns = Vec::new();
        let state = self.start_page(sql, params, Some(&mut columns))?;
        Ok((self.resume_paged_query(state), columns))
    }

    /// Resume a cursor paused on this connection.
    ///
    /// Fetching a cursor from a different connection or an ended transaction
    /// reports that the cursor is closed.
    pub fn resume_paged_query(&mut self, cursor: PausedPagedQuery) -> PagedQuery<'_> {
        PagedQuery::new(self, cursor)
    }
}

impl PageConnection for SimpleConnection {
    fn start_page(
        &mut self,
        sql: &str,
        params: Vec<crate::SqlType>,
        descriptions: Option<&mut Vec<rsfbclient_core::ColumnDesc>>,
    ) -> Result<PausedPagedQuery, FbError> {
        match &mut self.inner {
            #[cfg(feature = "linking")]
            TypeConnectionContainer::NativeDynLink(c) => c.start_page(sql, params, descriptions),
            #[cfg(feature = "dynamic_loading")]
            TypeConnectionContainer::NativeDynLoad(c) => c.start_page(sql, params, descriptions),
            #[cfg(feature = "pure_rust")]
            TypeConnectionContainer::PureRust(c) => c.start_page(sql, params, descriptions),
        }
    }

    fn fetch_page(
        &mut self,
        cursor: &mut PausedPagedQuery,
        limit: usize,
    ) -> Result<(Vec<crate::Row>, bool), FbError> {
        match &mut self.inner {
            #[cfg(feature = "linking")]
            TypeConnectionContainer::NativeDynLink(c) => c.fetch_page(cursor, limit),
            #[cfg(feature = "dynamic_loading")]
            TypeConnectionContainer::NativeDynLoad(c) => c.fetch_page(cursor, limit),
            #[cfg(feature = "pure_rust")]
            TypeConnectionContainer::PureRust(c) => c.fetch_page(cursor, limit),
        }
    }

    fn check_page(&mut self, cursor: &mut PausedPagedQuery) -> Result<(), FbError> {
        match &mut self.inner {
            #[cfg(feature = "linking")]
            TypeConnectionContainer::NativeDynLink(c) => c.check_page(cursor),
            #[cfg(feature = "dynamic_loading")]
            TypeConnectionContainer::NativeDynLoad(c) => c.check_page(cursor),
            #[cfg(feature = "pure_rust")]
            TypeConnectionContainer::PureRust(c) => c.check_page(cursor),
        }
    }

    fn close_page(&mut self, cursor: &mut PausedPagedQuery) -> Result<(), FbError> {
        match &mut self.inner {
            #[cfg(feature = "linking")]
            TypeConnectionContainer::NativeDynLink(c) => c.close_page(cursor),
            #[cfg(feature = "dynamic_loading")]
            TypeConnectionContainer::NativeDynLoad(c) => c.close_page(cursor),
            #[cfg(feature = "pure_rust")]
            TypeConnectionContainer::PureRust(c) => c.close_page(cursor),
        }
    }
}
