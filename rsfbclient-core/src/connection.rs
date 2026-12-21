//! Traits to abstract over firebird client implementations

use num_enum::TryFromPrimitive;
use std::str::FromStr;

use crate::*;

///A wrapper trait compatible with the niceties provided by the main rsfbclient crate
pub trait FirebirdClient
where
    Self: FirebirdClientDbOps,
    Self: FirebirdClientSqlOps<DbHandle = <Self as FirebirdClientDbOps>::DbHandle>,
{
}

impl<Hdl, A: FirebirdClientDbOps<DbHandle = Hdl> + FirebirdClientSqlOps<DbHandle = Hdl>>
    FirebirdClient for A
where
    Hdl: Send,
{
}

/// Responsible for database administration and attachment/detachment
pub trait FirebirdClientDbOps: Send {
    /// A database handle
    type DbHandle: Send;

    /// Configuration details for attaching to the database.
    /// A user of an implementation of this trait can configure attachment details
    /// (database name, user name, etcetera) and then pass this configuration to the implementation
    /// via this type when a new attachment is requested
    type AttachmentConfig: Send + Clone;

    /// Create a new attachment to a database with the provided configuration
    /// Returns a database handle on success
    fn attach_database(
        &mut self,
        config: &Self::AttachmentConfig,
        dialect: Dialect,
        no_db_triggers: bool,
    ) -> Result<Self::DbHandle, FbError>;

    /// Disconnect from the database
    fn detach_database(&mut self, db_handle: &mut Self::DbHandle) -> Result<(), FbError>;

    /// Read attachment information into a caller-provided Firebird info buffer.
    /// This request does not start a SQL transaction.
    fn database_info(
        &mut self,
        _handle: &mut Self::DbHandle,
        _items: &[u8],
        _buffer: &mut [u8],
    ) -> Result<(), FbError> {
        Err("This client does not expose attachment information".into())
    }

    /// Bound every socket read and write of the attachment by `timeout`
    /// (`None`: wait as long as it takes, the default). A read or write that
    /// runs out fails with an I/O error and leaves the attachment unusable: it
    /// is meant for asking whether an idle server is still there, and dropping
    /// the attachment if not. Returns `false` when the client cannot do it
    /// (the native client: fbclient owns its socket).
    fn set_io_timeout(&mut self, _timeout: Option<std::time::Duration>) -> Result<bool, FbError> {
        Ok(false)
    }

    /// Drop the database
    fn drop_database(&mut self, db_handle: &mut Self::DbHandle) -> Result<(), FbError>;

    /// Create the database and attach
    /// Returns a database handle on success
    fn create_database(
        &mut self,
        config: &Self::AttachmentConfig,
        page_size: Option<u32>,
        dialect: Dialect,
    ) -> Result<Self::DbHandle, FbError>;
}

///Responsible for actual transaction and statement execution
pub trait FirebirdClientSqlOps {
    /// A database handle
    type DbHandle: Send;
    /// A transaction handle
    type TrHandle: Send;
    /// A statement handle
    type StmtHandle: Send;

    /// Optional BLOB support for backends that can return deferred values.
    fn blob_ops(
        &mut self,
    ) -> Option<&mut dyn FirebirdClientBlobOps<Self::DbHandle, Self::TrHandle>> {
        None
    }

    /// Start a new transaction, with the specified transaction parameter buffer
    fn begin_transaction(
        &mut self,
        db_handle: &mut Self::DbHandle,
        confs: TransactionConfiguration,
    ) -> Result<Self::TrHandle, FbError>;

    /// Start a transaction reserving a table for protected write.
    fn begin_transaction_reserving(
        &mut self,
        _database: &mut Self::DbHandle,
        _configuration: TransactionConfiguration,
        _table: &str,
    ) -> Result<Self::TrHandle, FbError> {
        Err("This client does not support table reservation".into())
    }

    /// Start a transaction reserving a table for protected write, optionally
    /// qualified with a Firebird 6+ schema (`isc_tpb_lock_table_schema`).
    fn begin_transaction_reserving_in_schema(
        &mut self,
        database: &mut Self::DbHandle,
        configuration: TransactionConfiguration,
        schema: Option<&str>,
        table: &str,
    ) -> Result<Self::TrHandle, FbError> {
        if schema.is_some() {
            return Err("This client does not support schema-qualified table reservation".into());
        }
        self.begin_transaction_reserving(database, configuration, table)
    }

    /// Commit / Rollback a transaction
    fn transaction_operation(
        &mut self,
        tr_handle: &mut Self::TrHandle,
        op: TrOp,
    ) -> Result<(), FbError>;

    /// Execute a sql immediately, without returning rows
    fn exec_immediate(
        &mut self,
        db_handle: &mut Self::DbHandle,
        tr_handle: &mut Self::TrHandle,
        dialect: Dialect,
        sql: &str,
    ) -> Result<(), FbError>;

    /// Opt into returning Firebird zoned times as their exact UTC and zone fields.
    fn set_exact_zoned_times(&mut self) -> Result<(), FbError> {
        Err("This client does not support exact zoned times".into())
    }
    /// Opt into returning Firebird zoned timestamps as their exact UTC and zone fields.
    fn set_exact_zoned_timestamps(&mut self) -> Result<(), FbError> {
        Err("This client does not support exact zoned timestamps".into())
    }

    /// Allocate and prepare a statement
    /// Returns the statement type and handle
    fn prepare_statement(
        &mut self,
        db_handle: &mut Self::DbHandle,
        tr_handle: &mut Self::TrHandle,
        dialect: Dialect,
        sql: &str,
    ) -> Result<(StmtType, Self::StmtHandle), FbError>;

    /// Read the prepared statement's parameters and result columns.
    fn statement_descriptors(
        &mut self,
        _statement: &mut Self::StmtHandle,
    ) -> Result<(Vec<crate::ParameterDesc>, Vec<crate::ColumnDesc>), FbError> {
        Err("This client does not expose prepared statement metadata".into())
    }

    /// Set a per-statement execution timeout in milliseconds (`p_sqldata_timeout`,
    /// wire protocol 16 / Firebird 4+). Passing `0` clears the override so the
    /// session default applies.
    ///
    /// Supported on the `pure_rust` backend; the legacy `isc_*` native C API
    /// does not expose a per-statement timeout parameter.
    fn set_statement_timeout(
        &mut self,
        _statement: &mut Self::StmtHandle,
        _timeout_ms: u32,
    ) -> Result<(), FbError> {
        Err(
            "Per-statement execution timeouts require the pure_rust client with Firebird 4+ (protocol 16); use SET STATEMENT TIMEOUT SQL for session-level timeouts"
                .into(),
        )
    }

    /// The access plan the server chose for a prepared statement (see
    /// [`crate::StmtPlan`]): the legacy one-line `PLAN` and, on Firebird 3+,
    /// the explained tree. One info round trip; the statement is not executed.
    fn statement_plan(
        &mut self,
        _statement: &mut Self::StmtHandle,
    ) -> Result<crate::StmtPlan, FbError> {
        Err("This client does not expose access plans".into())
    }

    /// Closes or drops a statement
    fn free_statement(
        &mut self,
        stmt_handle: &mut Self::StmtHandle,
        op: FreeStmtOp,
    ) -> Result<(), FbError>;

    /// Output aliases available as soon as a statement has been prepared.
    fn output_column_names(&self, _statement: &Self::StmtHandle) -> Vec<String> {
        Vec::new()
    }

    /// Can rows from this statement contain BLOBs? Inspect local metadata only.
    /// A metadata round trip can consume a pending fetch error.
    fn has_blob_output(&self, _stmt: &Self::StmtHandle) -> bool {
        true
    }

    /// Encode identifiers in the attachment character set.
    fn encode_text(&self, value: &str) -> Result<Vec<u8>, FbError> {
        Ok(value.as_bytes().to_vec())
    }

    fn read_array(
        &mut self,
        _db: &mut Self::DbHandle,
        _tr: &mut Self::TrHandle,
        _id: crate::ArrayId,
        _slice: &crate::ArraySlice,
    ) -> Result<Vec<u8>, FbError> {
        Err("This client cannot read typed ARRAY slices".into())
    }

    fn put_array(
        &mut self,
        _db: &mut Self::DbHandle,
        _tr: &mut Self::TrHandle,
        _temporary: crate::ArrayId,
        _slice: &crate::ArraySlice,
        _values: &[u8],
    ) -> Result<crate::ArrayId, FbError> {
        Err("This client cannot write typed ARRAY slices".into())
    }

    fn read_integer_array(
        &mut self,
        _db: &mut Self::DbHandle,
        _tr: &mut Self::TrHandle,
        _id: crate::ArrayId,
        _slice: &crate::IntegerArraySlice,
    ) -> Result<Vec<i32>, FbError> {
        Err("This client cannot read INTEGER array slices".into())
    }

    /// Allocate a new array or write another slice of an unassigned temporary array.
    fn put_integer_array(
        &mut self,
        _db: &mut Self::DbHandle,
        _tr: &mut Self::TrHandle,
        _temporary: crate::ArrayId,
        _slice: &crate::IntegerArraySlice,
        _values: &[i32],
    ) -> Result<crate::ArrayId, FbError> {
        Err("This client cannot write INTEGER array slices".into())
    }

    /// Execute the prepared statement with parameters
    /// and returns the affected rows count
    fn execute(
        &mut self,
        db_handle: &mut Self::DbHandle,
        tr_handle: &mut Self::TrHandle,
        stmt_handle: &mut Self::StmtHandle,
        params: Vec<SqlType>,
    ) -> Result<usize, FbError>;

    /// Open a result cursor without requesting an unused affected-row count.
    /// Adapters can override this to avoid a metadata round trip. The default
    /// keeps existing client implementations compatible.
    fn execute_cursor(
        &mut self,
        db_handle: &mut Self::DbHandle,
        tr_handle: &mut Self::TrHandle,
        stmt_handle: &mut Self::StmtHandle,
        params: Vec<SqlType>,
    ) -> Result<(), FbError> {
        self.execute(db_handle, tr_handle, stmt_handle, params)
            .map(|_| ())
    }

    /// Open a scrollable result cursor (`CURSOR_TYPE_SCROLLABLE`, Firebird 5+ /
    /// wire protocol 18+).
    ///
    /// Supported on the `pure_rust` backend; returns a clear error on older
    /// protocols or on the legacy `isc_*` native backend.
    fn execute_scrollable_cursor(
        &mut self,
        _db_handle: &mut Self::DbHandle,
        _tr_handle: &mut Self::TrHandle,
        _stmt_handle: &mut Self::StmtHandle,
        _params: Vec<SqlType>,
    ) -> Result<(), FbError> {
        Err(
            "Scrollable cursors require the pure_rust client with Firebird 5+ (protocol 18 or later)"
                .into(),
        )
    }

    /// Fetch a row at a scrolled position from an open scrollable cursor
    /// (`op_fetch_scroll`, Firebird 5+ / wire protocol 18+).
    fn fetch_scroll(
        &mut self,
        _db_handle: &mut Self::DbHandle,
        _tr_handle: &mut Self::TrHandle,
        _stmt_handle: &mut Self::StmtHandle,
        _scroll: CursorScroll,
    ) -> Result<Option<Vec<Column>>, FbError> {
        Err(
            "Scrollable cursors require the pure_rust client with Firebird 5+ (protocol 18 or later)"
                .into(),
        )
    }

    /// Execute a prepared DML statement against multiple parameter rows in one
    /// Firebird 4+ batch (`op_batch_create` / `op_batch_msg` / `op_batch_exec`,
    /// wire protocol 17+).
    ///
    /// Supported on the `pure_rust` backend; returns a clear error on older
    /// protocols or on the legacy `isc_*` native backend.
    fn execute_batch(
        &mut self,
        _db_handle: &mut Self::DbHandle,
        _tr_handle: &mut Self::TrHandle,
        _stmt_handle: &mut Self::StmtHandle,
        _rows: Vec<Vec<SqlType>>,
        _options: crate::BatchOptions,
    ) -> Result<crate::BatchCompletionState, FbError> {
        Err(
            "Batch execution requires the pure_rust client with Firebird 4+ (protocol 17 or later)"
                .into(),
        )
    }

    /// Execute the prepared statement
    /// with input and output parameters.
    ///
    /// The output parameters will be returned
    /// as in the Result
    fn execute2(
        &mut self,
        db_handle: &mut Self::DbHandle,
        tr_handle: &mut Self::TrHandle,
        stmt_handle: &mut Self::StmtHandle,
        params: Vec<SqlType>,
    ) -> Result<Vec<Column>, FbError>;

    /// Fetch rows from the executed statement, coercing the types
    /// according to the provided blr
    fn fetch(
        &mut self,
        db_handle: &mut Self::DbHandle,
        tr_handle: &mut Self::TrHandle,
        stmt_handle: &mut Self::StmtHandle,
    ) -> Result<Option<Vec<Column>>, FbError>;
}

/// Firebird base event API
pub trait FirebirdClientDbEvents: FirebirdClientDbOps {
    /// Wait for an event to be posted on database
    fn wait_for_event(
        &mut self,
        db_handle: &mut Self::DbHandle,
        name: String,
    ) -> Result<(), FbError>;
}

#[derive(Debug, Eq, PartialEq, Copy, Clone, Default)]
#[repr(u8)]
/// Firebird sql dialect
pub enum Dialect {
    D1 = 1,
    D2 = 2,
    #[default]
    D3 = 3,
}

impl FromStr for Dialect {
    type Err = FbError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "1" => Ok(Dialect::D1),
            "2" => Ok(Dialect::D2),
            "3" => Ok(Dialect::D3),
            _ => Err(FbError::from(format!(
                "'{}' doesn't represent any dialect",
                s
            ))),
        }
    }
}

#[repr(u8)]
#[derive(Debug, Eq, PartialEq, Copy, Clone)]
/// Drop / Close statement
pub enum FreeStmtOp {
    Close = ibase::DSQL_close as u8,
    Drop = ibase::DSQL_drop as u8,
}

/// Cursor movement for Firebird 5+ scrollable cursors (`op_fetch_scroll`,
/// wire protocol 18+).
#[derive(Debug, Eq, PartialEq, Copy, Clone)]
pub enum CursorScroll {
    /// Move forward by one row (`fetch_next`).
    Next,
    /// Move backward by one row (`fetch_prior`).
    Prior,
    /// Move to the first row (`fetch_first`).
    First,
    /// Move to the last row (`fetch_last`).
    Last,
    /// Move to a 1-based absolute row position (`fetch_absolute`; negative
    /// counts backward from the end).
    Absolute(i32),
    /// Move by a signed offset relative to the current row (`fetch_relative`).
    Relative(i32),
}

#[repr(u8)]
#[derive(Debug, Eq, PartialEq, Copy, Clone, TryFromPrimitive)]
/// Statement type
pub enum StmtType {
    Select = 1,        // isc_info_sql_stmt_select
    Insert = 2,        // isc_info_sql_stmt_insert
    Update = 3,        // isc_info_sql_stmt_update
    Delete = 4,        // isc_info_sql_stmt_delete
    Ddl = 5,           // isc_info_sql_stmt_ddl
    GetSegment = 6,    // isc_info_sql_stmt_get_segment
    PutSegment = 7,    // isc_info_sql_stmt_put_segment
    ExecProcedure = 8, // isc_info_sql_stmt_exec_procedure
    StartTrans = 9,    // isc_info_sql_stmt_start_trans
    Commit = 10,       // isc_info_sql_stmt_commit
    Rollback = 11,     // isc_info_sql_stmt_rollback
    SelectForUpd = 12, // isc_info_sql_stmt_select_for_upd
    SetGenerator = 13, // isc_info_sql_stmt_set_generator
    Savepoint = 14,    // isc_info_sql_stmt_savepoint
}
