//!
//! Rust Firebird Client
//!
//! Preparation and execution of statements
//!

use crate::{
    transaction::{Transaction, TransactionData},
    Connection,
};
use rsfbclient_core::{
    BatchCompletionState, BatchOptions, Column, CursorScroll, FbError, FirebirdClient, FreeStmtOp,
    FromRow, IntoParams, NamedParams, StmtType,
};

use rsfbclient_core::{ParameterDesc, SqlType};

/// Application policy for binding values that need a different input message,
/// such as oversized text. Called after named parameters have been resolved.
/// No adapter is installed by default.
pub trait ParameterAdapter: Sync {
    /// Skip descriptor lookup for ordinary values.
    fn needs_adaptation(&self, params: &[SqlType]) -> bool;

    /// Adjust the positional values and optionally return replacement SQL.
    /// Keep the statement kind, parameter order and result shape unchanged.
    /// Use placeholders for all data. The encoder uses the attachment charset.
    /// An error stops the operation before execution. Writes are never retried.
    fn adapt(
        &self,
        sql: &str,
        inputs: &[ParameterDesc],
        params: &mut [SqlType],
        encode: &dyn Fn(&str) -> Result<Vec<u8>, FbError>,
    ) -> Result<Option<String>, FbError>;
}

pub struct Statement<'c, 't, C: FirebirdClient> {
    pub(crate) data: StatementData<C>,
    pub(crate) tr: &'t mut Transaction<'c, C>,
}

impl<'c, 't, C> Statement<'c, 't, C>
where
    C: FirebirdClient,
{
    /// Prepare the statement that will be executed
    pub fn prepare(
        tr: &'t mut Transaction<'c, C>,
        sql: &str,
        named_params: bool,
    ) -> Result<Self, FbError> {
        let data = StatementData::prepare(tr.conn, &mut tr.data, sql, named_params)?;

        Ok(Statement { data, tr })
    }

    /// The server's classification of this prepared statement.
    pub fn statement_type(&self) -> StmtType {
        self.data.stmt_type
    }

    /// The access plan the server chose for this statement, without
    /// executing it: the legacy `PLAN` line and, on Firebird 3+, the
    /// explained tree. One info round trip.
    pub fn plan(&mut self) -> Result<rsfbclient_core::StmtPlan, FbError> {
        self.tr.conn.cli.statement_plan(&mut self.data.handle)
    }

    /// Read input and output metadata without executing this statement.
    pub fn describe(&mut self) -> Result<rsfbclient_core::StatementDescription, FbError> {
        let (parameters, columns) = self
            .tr
            .conn
            .cli
            .statement_descriptors(&mut self.data.handle)?;
        Ok(rsfbclient_core::StatementDescription {
            statement_type: self.data.stmt_type,
            parameters,
            columns,
        })
    }

    /// Configure a per-statement execution timeout (`p_sqldata_timeout`,
    /// Firebird 4+ / wire protocol 16+).
    ///
    /// Pass `None` to clear the per-statement override so the session default
    /// applies. Currently supported on the `pure_rust` backend; returns a clear
    /// error on older servers or on the native `isc_*` backend.
    pub fn set_timeout(&mut self, timeout: Option<std::time::Duration>) -> Result<(), FbError> {
        let timeout_ms = match timeout {
            None => 0,
            Some(duration) => {
                let millis = duration.as_millis();
                if millis == 0 {
                    return Err("Statement timeout must be at least 1 millisecond".into());
                }
                u32::try_from(millis)
                    .map_err(|_| "Statement timeout exceeds the u32 millisecond wire limit")?
            }
        };
        self.tr
            .conn
            .cli
            .set_statement_timeout(&mut self.data.handle, timeout_ms)?;
        self.data.timeout_ms = timeout_ms;
        Ok(())
    }

    /// Execute the current statement, returning a
    /// count of affected rows upon success
    ///
    /// Use `()` for no parameters or a tuple of parameters
    pub fn execute<T>(&mut self, params: T) -> Result<usize, FbError>
    where
        T: IntoParams,
    {
        self.data.execute(self.tr.conn, &mut self.tr.data, params)
    }

    /// Execute the current DML statement against multiple parameter rows in a
    /// Firebird 4+ batch (`op_batch_create` / `op_batch_msg` / `op_batch_exec`,
    /// wire protocol 17+).
    ///
    /// Currently supported on the `pure_rust` backend; returns a clear error on
    /// older servers or on the legacy `isc_*` native backend.
    pub fn execute_batch<I, T>(
        &mut self,
        rows: I,
        options: BatchOptions,
    ) -> Result<BatchCompletionState, FbError>
    where
        I: IntoIterator<Item = T>,
        T: IntoParams,
    {
        self.data
            .execute_batch(self.tr.conn, &mut self.tr.data, rows, options)
    }

    /// Execute the current statement
    /// and returns the lines founds
    ///
    /// Use `()` for no parameters or a tuple of parameters
    pub fn query<'s, R, P>(&'s mut self, params: P) -> Result<StatementFetch<'c, 's, R, C>, FbError>
    where
        R: FromRow,
        P: IntoParams,
    {
        self.data.query(self.tr.conn, &mut self.tr.data, params)?;

        Ok(StatementFetch {
            stmt: &mut self.data,
            tr: self.tr,
            _marker: Default::default(),
        })
    }

    /// Execute the current statement and open a Firebird 5+ scrollable cursor
    /// (`CURSOR_TYPE_SCROLLABLE` / `op_fetch_scroll`, wire protocol 18+).
    ///
    /// Currently supported on the `pure_rust` backend; returns a clear error on
    /// older servers or on the legacy `isc_*` native backend.
    pub fn query_scrollable<'s, R, P>(
        &'s mut self,
        params: P,
    ) -> Result<ScrollableCursor<'c, 's, R, C>, FbError>
    where
        R: FromRow,
        P: IntoParams,
    {
        self.data
            .query_scrollable(self.tr.conn, &mut self.tr.data, params)?;

        Ok(ScrollableCursor {
            stmt: &mut self.data,
            tr: self.tr,
            _marker: Default::default(),
        })
    }
}

impl<C> Drop for Statement<'_, '_, C>
where
    C: FirebirdClient,
{
    fn drop(&mut self) {
        self.data.close(self.tr.conn).ok();
    }
}
/// Cursor to fetch the results of a statement
pub struct StatementFetch<'c, 's, R, C: FirebirdClient> {
    pub(crate) stmt: &'s mut StatementData<C>,
    /// Transaction needs to be alive for the fetch to work
    pub(crate) tr: &'s mut Transaction<'c, C>,
    /// Type to convert the rows
    _marker: std::marker::PhantomData<R>,
}

impl<'c, 's, R, C> StatementFetch<'c, 's, R, C>
where
    R: FromRow,
    C: FirebirdClient,
{
    /// Fetch for the next row
    pub fn fetch(&mut self) -> Result<Option<R>, FbError> {
        self.stmt
            .fetch(self.tr.conn, &mut self.tr.data)
            .and_then(|row| row.map(FromRow::try_from).transpose())
    }
}

impl<T, C> Iterator for StatementFetch<'_, '_, T, C>
where
    T: FromRow,
    C: FirebirdClient,
{
    type Item = Result<T, FbError>;

    fn next(&mut self) -> Option<Self::Item> {
        self.fetch().transpose()
    }
}

impl<R, C> Drop for StatementFetch<'_, '_, R, C>
where
    C: FirebirdClient,
{
    fn drop(&mut self) {
        self.stmt.close_cursor(self.tr.conn).ok();
    }
}

/// Owned scrollable cursor for navigating a Firebird 5+ result set
/// (`op_fetch_scroll`, wire protocol 18+). Closes the server cursor on drop.
pub struct ScrollableCursor<'c, 's, R, C: FirebirdClient> {
    pub(crate) stmt: &'s mut StatementData<C>,
    pub(crate) tr: &'s mut Transaction<'c, C>,
    _marker: std::marker::PhantomData<R>,
}

impl<'c, 's, R, C> ScrollableCursor<'c, 's, R, C>
where
    R: FromRow,
    C: FirebirdClient,
{
    /// Move the cursor according to `scroll` and fetch that row, or `None` at BOF/EOF.
    pub fn fetch(&mut self, scroll: CursorScroll) -> Result<Option<R>, FbError> {
        self.stmt
            .fetch_scroll(self.tr.conn, &mut self.tr.data, scroll)
            .and_then(|row| row.map(FromRow::try_from).transpose())
    }

    pub fn fetch_next(&mut self) -> Result<Option<R>, FbError> {
        self.fetch(CursorScroll::Next)
    }

    pub fn fetch_prior(&mut self) -> Result<Option<R>, FbError> {
        self.fetch(CursorScroll::Prior)
    }

    pub fn fetch_first(&mut self) -> Result<Option<R>, FbError> {
        self.fetch(CursorScroll::First)
    }

    pub fn fetch_last(&mut self) -> Result<Option<R>, FbError> {
        self.fetch(CursorScroll::Last)
    }

    pub fn fetch_absolute(&mut self, position: i32) -> Result<Option<R>, FbError> {
        self.fetch(CursorScroll::Absolute(position))
    }

    pub fn fetch_relative(&mut self, offset: i32) -> Result<Option<R>, FbError> {
        self.fetch(CursorScroll::Relative(offset))
    }
}

impl<R, C> Drop for ScrollableCursor<'_, '_, R, C>
where
    C: FirebirdClient,
{
    fn drop(&mut self) {
        self.stmt.close_cursor(self.tr.conn).ok();
    }
}

/// Low level statement handler.
///
/// Needs to be closed calling `close` before dropping.
pub struct StatementData<C: FirebirdClient> {
    pub(crate) handle: C::StmtHandle,
    pub(crate) stmt_type: StmtType,
    named_params: NamedParams,
    original_inputs: Option<Vec<ParameterDesc>>,
    adapted_sql: Option<String>,
    timeout_ms: u32,
}

impl<C: FirebirdClient> StatementData<C>
where
    C::StmtHandle: Send,
{
    /// Prepare the statement that will be executed
    pub fn prepare(
        conn: &mut Connection<C>,
        tr: &mut TransactionData<C>,
        raw_sql: &str,
        named_params: bool,
    ) -> Result<Self, FbError> {
        let named_params = if named_params {
            NamedParams::parse(raw_sql)?
        } else {
            NamedParams::empty(raw_sql)
        };
        let sql = &named_params.sql;

        let start = conn.last_prepare_time.map(|_| std::time::Instant::now());
        let prepared =
            conn.cli
                .prepare_statement(&mut conn.handle, &mut tr.handle, conn.dialect, sql);
        if let Some(start) = start {
            conn.last_prepare_time = Some(start.elapsed());
        }
        let (stmt_type, handle) = prepared?;

        Ok(Self {
            stmt_type,
            handle,
            named_params,
            original_inputs: None,
            adapted_sql: None,
            timeout_ms: 0,
        })
    }

    fn bind(
        &mut self,
        conn: &mut Connection<C>,
        tr: &mut TransactionData<C>,
        params: impl IntoParams,
    ) -> Result<Vec<SqlType>, FbError> {
        let mut values = self.named_params.convert(params)?;
        let sql = &self.named_params.sql;
        let replacement = if let Some(adapter) = conn
            .parameter_adapter
            .filter(|a| a.needs_adaptation(&values))
        {
            // Always use the original descriptors, even on a cache hit after
            // an execution that changed the input types.
            if self.original_inputs.is_none() {
                let (inputs, _) = conn.cli.statement_descriptors(&mut self.handle)?;
                self.original_inputs = Some(inputs);
            }
            adapter.adapt(
                sql,
                self.original_inputs.as_deref().unwrap(),
                &mut values,
                &|text| conn.cli.encode_text(text),
            )?
        } else {
            None
        };
        if self.adapted_sql != replacement {
            let start = conn.last_prepare_time.map(|_| std::time::Instant::now());
            let prepared = conn.cli.prepare_statement(
                &mut conn.handle,
                &mut tr.handle,
                conn.dialect,
                replacement.as_deref().unwrap_or(sql),
            );
            if let (Some(time), Some(start)) = (&mut conn.last_prepare_time, start) {
                *time += start.elapsed();
            }
            let (kind, mut next) = prepared?;
            if kind != self.stmt_type {
                conn.cli.free_statement(&mut next, FreeStmtOp::Drop).ok();
                return Err("Parameter adaptation changed the statement type".into());
            }
            if self.timeout_ms > 0 {
                if let Err(err) = conn.cli.set_statement_timeout(&mut next, self.timeout_ms) {
                    conn.cli.free_statement(&mut next, FreeStmtOp::Drop).ok();
                    return Err(err);
                }
            }
            if let Err(error) = conn.cli.free_statement(&mut self.handle, FreeStmtOp::Drop) {
                conn.cli.free_statement(&mut next, FreeStmtOp::Drop).ok();
                return Err(error);
            }
            self.handle = next;
            self.adapted_sql = replacement;
        }
        Ok(values)
    }

    /// Execute the current statement without returnig any row
    ///
    /// Use `()` for no parameters or a tuple of parameters
    pub fn execute<T>(
        &mut self,
        conn: &mut Connection<C>,
        tr: &mut TransactionData<C>,
        params: T,
    ) -> Result<usize, FbError>
    where
        T: IntoParams,
    {
        let params = self.bind(conn, tr, params)?;
        let rows_count =
            conn.cli
                .execute(&mut conn.handle, &mut tr.handle, &mut self.handle, params)?;

        if self.stmt_type == StmtType::Select {
            // Close the cursor, as it will not be used
            self.close_cursor(conn)?;
        }

        Ok(rows_count)
    }

    /// Execute the current statement with input and returns a single row
    ///
    /// Use `()` for no parameters or a tuple of parameters
    pub fn execute2<T>(
        &mut self,
        conn: &mut Connection<C>,
        tr: &mut TransactionData<C>,
        params: T,
    ) -> Result<Vec<Column>, FbError>
    where
        T: IntoParams,
    {
        let params = self.bind(conn, tr, params)?;
        let mut columns =
            conn.cli
                .execute2(&mut conn.handle, &mut tr.handle, &mut self.handle, params)?;
        bind_blob_scopes(&mut columns, tr.blob_scope);
        Ok(columns)
    }

    /// Open the current statement's result cursor.
    ///
    /// Use `()` for no parameters or a tuple of parameters
    pub fn query<'s, T>(
        &'s mut self,
        conn: &'s mut Connection<C>,
        tr: &mut TransactionData<C>,
        params: T,
    ) -> Result<(), FbError>
    where
        T: IntoParams,
    {
        let params = self.bind(conn, tr, params)?;
        conn.cli
            .execute_cursor(&mut conn.handle, &mut tr.handle, &mut self.handle, params)
    }

    /// Execute the current statement opening a scrollable cursor (protocol 18+).
    pub fn query_scrollable<'s, T>(
        &'s mut self,
        conn: &'s mut Connection<C>,
        tr: &mut TransactionData<C>,
        params: T,
    ) -> Result<(), FbError>
    where
        T: IntoParams,
    {
        let params = self.bind(conn, tr, params)?;
        conn.cli.execute_scrollable_cursor(
            &mut conn.handle,
            &mut tr.handle,
            &mut self.handle,
            params,
        )
    }

    /// Execute the prepared statement against multiple parameter rows in a
    /// Firebird 4+ batch (protocol 17+).
    pub fn execute_batch<I, T>(
        &mut self,
        conn: &mut Connection<C>,
        tr: &mut TransactionData<C>,
        rows: I,
        options: BatchOptions,
    ) -> Result<BatchCompletionState, FbError>
    where
        I: IntoIterator<Item = T>,
        T: IntoParams,
    {
        let converted = rows
            .into_iter()
            .map(|row| self.named_params.convert(row))
            .collect::<Result<Vec<_>, _>>()?;
        conn.cli.execute_batch(
            &mut conn.handle,
            &mut tr.handle,
            &mut self.handle,
            converted,
            options,
        )
    }

    /// Fetch for the next row, needs to be called after `query`
    pub fn fetch(
        &mut self,
        conn: &mut Connection<C>,
        tr: &mut TransactionData<C>,
    ) -> Result<Option<Vec<Column>>, FbError> {
        let mut row = conn
            .cli
            .fetch(&mut conn.handle, &mut tr.handle, &mut self.handle)?;
        if let Some(columns) = &mut row {
            bind_blob_scopes(columns, tr.blob_scope);
        }
        Ok(row)
    }

    /// Fetch a scrolled row after `query_scrollable` (protocol 18+).
    pub fn fetch_scroll(
        &mut self,
        conn: &mut Connection<C>,
        tr: &mut TransactionData<C>,
        scroll: CursorScroll,
    ) -> Result<Option<Vec<Column>>, FbError> {
        let mut row =
            conn.cli
                .fetch_scroll(&mut conn.handle, &mut tr.handle, &mut self.handle, scroll)?;
        if let Some(columns) = &mut row {
            bind_blob_scopes(columns, tr.blob_scope);
        }
        Ok(row)
    }

    /// Closes the statement cursor, if it was open
    pub fn close_cursor(&mut self, conn: &mut Connection<C>) -> Result<(), FbError> {
        conn.cli.free_statement(&mut self.handle, FreeStmtOp::Close)
    }

    /// The access plan the server chose for this statement.
    pub fn plan(&mut self, conn: &mut Connection<C>) -> crate::PlanRead {
        conn.cli.statement_plan(&mut self.handle)
    }

    /// Closes the statement
    pub fn close(&mut self, conn: &mut Connection<C>) -> Result<(), FbError> {
        conn.cli.free_statement(&mut self.handle, FreeStmtOp::Drop)
    }
}

fn bind_blob_scopes(columns: &mut [Column], scope: rsfbclient_core::BlobScope) {
    for column in columns {
        if let rsfbclient_core::SqlType::BlobRef(blob) = &mut column.value {
            *blob = blob.in_scope(scope);
        }
    }
}

#[cfg(test)]
/// Counter to allow the tests to be run in parallel without interfering in each other
static TABLE_COUNTER: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

#[cfg(test)]
mk_tests_default! {
    use crate::{prelude::*, Connection, Row};
    use rsfbclient_core::FirebirdClient;

    #[test]
    fn new_api_select() {
        let (mut conn, table) = setup();

        let vals = vec![
            (Some(2), "coffee".to_string()),
            (Some(3), "milk".to_string()),
            (None, "fail coffee".to_string()),
        ];

        conn.with_transaction(|tr| {
            for val in &vals {
                tr.execute(&format!("insert into {} (id, name) values (?, ?)", table), val.clone())
                    .expect("Error on insert");
            }

            Ok(())
        })
        .expect("Error commiting the transaction");

        let rows = conn
            .query(&format!("select id, name from {}", table), ())
            .expect("Error executing query");

        // Asserts that all values are equal
        assert_eq!(vals, rows);
    }

    #[test]
    fn old_api_select() {
        let (mut conn, table) = setup();

        let vals = vec![
            (Some(2), "coffee".to_string()),
            (Some(3), "milk".to_string()),
            (None, "fail coffee".to_string()),
        ];

        conn.with_transaction(|tr| {
            let mut stmt = tr
                .prepare(&format!("insert into {} (id, name) values (?, ?)", table), false)
                .expect("Error preparing the insert statement");

            for val in &vals {
                stmt.execute(val.clone()).expect("Error on insert");
            }

            Ok(())
        })
        .expect("Error commiting the transaction");

        conn.with_transaction(|tr| {
            let mut stmt = tr
                .prepare(&format!("select id, name from {}", table), false)
                .expect("Error on prepare the select");

            let rows: Vec<(Option<i32>, String)> = stmt
                .query(())
                .expect("Error on query")
                .collect::<Result<_, _>>()
                .expect("Error on fetch");

            // Asserts that all values are equal
            assert_eq!(vals, rows);

            let mut rows = stmt.query(()).expect("Error on query");

            let row1: Row = rows
                .fetch()
                .expect("Error on fetch the next row")
                .expect("No more rows");

            assert_eq!(
                2,
                row1.get::<i32>(0)
                    .expect("Error on get the first column value")
            );
            assert_eq!(
                "coffee".to_string(),
                row1.get::<String>(1)
                    .expect("Error on get the second column value")
            );

            let row = rows
                .fetch()
                .expect("Error on fetch the next row")
                .expect("No more rows");

            assert_eq!(
                3,
                row.get::<i32>(0)
                    .expect("Error on get the first column value")
            );
            assert_eq!(
                "milk".to_string(),
                row.get::<String>(1)
                    .expect("Error on get the second column value")
            );

            let row = rows
                .fetch()
                .expect("Error on fetch the next row")
                .expect("No more rows");

            assert!(
                row.get::<i32>(0).is_err(),
                "The 3° row have a null value, then should return an error"
            ); // null value
            assert!(
                row.get::<Option<i32>>(0)
                    .expect("Error on get the first column value")
                    .is_none(),
                "The 3° row have a null value, then should return a None"
            ); // null value
            assert_eq!(
                "fail coffee".to_string(),
                row.get::<String>(1)
                    .expect("Error on get the second column value")
            );

            let row = rows.fetch().expect("Error on fetch the next row");

            assert!(
                row.is_none(),
                "The 4° row dont exists, then should return a None"
            ); // null value

            Ok(())
        })
        .expect("Error commiting the transaction");

        conn.close().expect("error on close the connection");
    }

    #[test]
    fn prepared_insert() {
        let (mut conn, table) = setup();

        let vals = vec![(Some(9), "apple"), (Some(12), "jack"), (None, "coffee")];

        conn.with_transaction(|tr| {
            for val in vals.into_iter() {
                tr.execute(&format!("insert into {} (id, name) values (?, ?)", table), val)
                    .expect("Error on insert");
            }

            Ok(())
        })
        .expect("Error in the transaction");

        conn.close().expect("error on close the connection");
    }

    // #[test]
    // fn immediate_insert() {
    //     let (mut conn, table) = setup();

    //     conn.with_transaction(|tr| {
    //         tr.execute_immediate(&format!("insert into {} (id, name) values (?, ?)", (1, "apple", table)))
    //             .expect("Error on 1° insert");

    //         tr.execute_immediate(&format!("insert into {} (id, name) values (?, ?)", (2, "coffe", table)))
    //             .expect("Error on 2° insert");

    //         Ok(())
    //     })
    //     .expect("Error in the transaction");

    //     conn.close().expect("error on close the connection");
    // }

    fn setup() -> (Connection<impl FirebirdClient>, String) {
        let mut conn = cbuilder().connect()
            .expect("Error on connect in the test database");

        let table_num = super::TABLE_COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let table = format!("product{}", table_num);

        conn.with_transaction(|tr| {
            tr.execute_immediate(&format!("DROP TABLE {}", table)).ok();

            tr.execute_immediate(&format!("CREATE TABLE {} (id int, name varchar(60), quantity int)", table))
                .expect("Error on create the table product");

            Ok(())
        })
        .expect("Error in the transaction");

        (conn, table)
    }
}
