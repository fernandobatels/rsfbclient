//! `FirebirdConnection` implementation for the pure rust firebird client

use bytes::{BufMut, Bytes, BytesMut};
use std::{
    collections::VecDeque,
    env,
    io::{Read, Write},
    net::{SocketAddr, TcpStream, ToSocketAddrs},
    sync::{Arc, Mutex},
    time::Duration,
};

use crate::{
    arc4::*,
    blr,
    chacha::ChaCha,
    consts::{AuthPluginType, ProtocolVersion, WireOp, CURSOR_TYPE_SCROLLABLE},
    events::*,
    raw::RawValue,
    srp::*,
    util::*,
    wire::*,
    xsqlda::{
        parse_xsqlda_with_charset, xsqlda_to_blr, PrepareInfo, XSqlVar, XSQLDA_DESCRIBE_VARS,
    },
};
use rsfbclient_core::*;

#[path = "array_wire.rs"]
mod array_wire;
#[path = "blob_wire.rs"]
mod blob_wire;

type RustDbHandle = DbHandle;
type RustTrHandle = TrHandle;
type RustStmtHandle = StmtHandle;

/// How many rows to request per op_fetch (round-trip). Configurable via
/// FB_FETCH_BATCH; defaults to 200. The crate originally used 1 (one row per round-trip).
///
/// The server may end a batch earlier than requested (it stops after
/// MAX_PACKETS_PER_BATCH = 16 of its send buffers once at least 10 rows went
/// out), so a bigger value is a ceiling, not a promise — and the whole batch is
/// buffered in memory before rows are handed out.
fn fetch_batch_size() -> u32 {
    env::var("FB_FETCH_BATCH")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|&n| n > 0)
        .unwrap_or(200)
}

/// Highest wire protocol version offered to the server (10..=20), defaults to
/// 20. `FB_MAX_PROTOCOL=13` is the escape hatch back to the pre-fork
/// negotiation (Firebird 3+ then stays at protocol 13: no inline blobs, but
/// also none of the version-gated execute or prepare fields).
fn max_protocol() -> u16 {
    env::var("FB_MAX_PROTOCOL")
        .ok()
        .and_then(|v| v.parse::<u16>().ok())
        .map(|n| n.clamp(10, 20))
        .unwrap_or(20)
}

/// Largest blob (data + 2-byte segment framing) the server may inline with a
/// row at protocol 19+. Defaults to the protocol maximum, 65535 — the same
/// default as fbclient's `MaxInlineBlobSize`. `FB_INLINE_BLOB_SIZE=0`
/// disables inlining; the pipelined open/get_segment/close path then handles
/// every blob.
fn inline_blob_size() -> u32 {
    env::var("FB_INLINE_BLOB_SIZE")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .map(|n| n.min(BLOB_SEGMENT_BUFFER))
        .unwrap_or(BLOB_SEGMENT_BUFFER)
}

/// Blobs opened per pipelined round in `resolve_blobs`. Each open blob holds
/// a server-side segment buffer of up to `BLOB_SEGMENT_BUFFER` bytes, so this
/// bounds server memory to ~2 MiB per connection while still amortising one
/// round trip over 32 blobs.
const BLOB_OPEN_WINDOW: usize = 32;

/// Max `op_get_segment` requests in flight in one round of `resolve_blobs`
/// (~2 MiB of responses). Same depth as fast-firebird's segment pipeline.
const BLOB_SEGMENT_WINDOW: usize = 32;

/// Size of the scratch buffer for a single socket read. Batch fetch pulls many
/// rows per op_fetch, so a bigger read cuts read syscalls and, more importantly,
/// keeps rows from being split mid-response and re-parsed on the
/// incomplete-response retry path of `read_with` (wasted CPU that scales with
/// the column count).
const READ_BUFFER_LEN: usize = 64 * 1024;

/// Result of parsing ONE op_fetch_response. `T` is the decoded row: statements
/// with blob columns use `Vec<ParsedColumn>`, since fetching a blob costs extra
/// round-trips that must not be interleaved with the responses of the running
/// batch (see `fetch_batch`); blob-free statements decode straight into
/// `Vec<Column>`.
enum FetchOne<T> {
    /// A row (status=0, messages=1).
    Row(T),
    /// End of THIS batch (status=0, messages=0): the server ended the op_fetch
    /// without exhausting the cursor. Re-issuing op_fetch fetches the rest.
    BatchEnd,
    /// End of cursor (status=100). Nothing more to read.
    End,
    /// A fully consumed SQL error, after any completed rows.
    Error(FbError),
    /// A row that was read in full, but a text column of it could not be
    /// decoded in the connection charset. The rest of the batch is still on
    /// the wire and must be drained before the error is reported.
    DecodeError(FbError),
}

/// What one op_fetch_response is, decided from its framing alone (op code,
/// status and message count) before any column is decoded.
enum Framed {
    /// A row is present; `resp` is left at the start of the response body.
    Row,
    /// End of this batch: the response was consumed, no row.
    BatchEnd,
    /// End of cursor: the response was consumed, nothing more to read.
    End,
    /// A fully consumed SQL error, after any completed rows.
    Error(FbError),
}

/// Firebird client implemented in pure rust
pub struct RustFbClient {
    exact_zoned_times: bool,
    exact_zoned_timestamps: bool,
    conn: Option<FirebirdWireConnection>,
    charset: Charset,
    blob_fetch: BlobFetchMode,
}

/// Required configuration for an attachment with the pure rust client
#[derive(Default, Clone)]
pub struct RustFbClientAttachmentConfig {
    pub host: String,
    pub port: u16,
    pub db_name: String,
    pub user: String,
    pub pass: String,
    pub role_name: Option<String>,
    pub search_path: Option<String>,
}

/// A Connection to a firebird server
pub struct FirebirdWireConnection {
    /// Connection socket
    socket: FbStream,

    /// Wire protocol version
    pub(crate) version: ProtocolVersion,

    /// Scratch buffer for a single socket read
    buff: Box<[u8]>,

    /// Bytes received from the socket but not consumed yet.
    ///
    /// The wire protocol is a byte stream with no packet framing, so one read()
    /// can return half a response or several responses at once. Whatever is left
    /// over after parsing has to survive until the next read — dropping it (as
    /// the old per-call buffer did) desynchronises the stream and every later
    /// operation reads garbage as its op code.
    pending: Bytes,

    /// Lazy responses to read
    lazy_count: u32,

    /// Max blob size the server may inline with rows (protocol 19+), as sent
    /// in every op_execute. 0 when the protocol or the user turned it off.
    inline_blob_size: u32,

    pub(crate) charset: Charset,

    /// AuthPlugin data for use on attach when WireCrypt = Disabled
    pub(crate) auth_plugin: Option<AuthPlugin>,
    /// Key for the srp auth
    pub(crate) srp_key: [u8; 32],

    /// Auxiliary connection the server pushes the event notifications on.
    /// Opened on the first wait, and reused afterwards: firebird keeps a single
    /// auxiliary port per attachment
    event_channel: Option<EventChannel>,

    /// Id to use for the next event registration
    next_event_id: u32,
}

/// Data to keep track about a prepared statement
pub struct StmtHandleData {
    /// Statement handle
    handle: RustStmtHandle,
    /// Output xsqlda
    xsqlda: Vec<XSqlVar>,
    /// Blr representation of the above
    blr: Bytes,
    /// Number of parameters
    param_count: usize,
    /// Rows already fetched in a batch but not yet delivered (batch fetch).
    prefetched: VecDeque<Vec<Column>>,
    /// Cursor exhausted on the server (do not request more batches).
    cursor_eof: bool,
    fetch_error: Option<FbError>,
    /// Any output column is a blob. Blobs need a deferred round-trip to fetch, so
    /// they go through the two-phase `ParsedColumn` path. When false (the common
    /// case) fetch decodes rows straight into `Vec<Column>`, skipping the second
    /// buffer and the per-column move loop.
    has_blob: bool,
    blob_fetch: BlobFetchMode,
    /// Per-statement execution timeout in milliseconds (protocol 16+, 0 = session default).
    timeout_ms: u32,
}

impl RustFbClient {
    ///Construct a new instance of the pure rust client
    pub fn new(charset: Charset) -> Self {
        Self {
            exact_zoned_times: false,
            exact_zoned_timestamps: false,
            conn: None,
            charset,
            blob_fetch: BlobFetchMode::Eager,
        }
    }
    /// Bound every read and write on the attachment's socket. See
    /// [`FirebirdClientDbOps::set_io_timeout`].
    fn bound_io(&self, timeout: Option<Duration>) -> Result<bool, FbError> {
        let Some(connection) = self.conn.as_ref() else {
            return Ok(false);
        };
        connection.socket.set_io_timeout(timeout)?;
        Ok(true)
    }

    /// Clone the transport handle for shutting down a disposable connection.
    pub fn clone_socket(&self) -> Result<TcpStream, FbError> {
        let connection = self.conn.as_ref().ok_or("Firebird is not attached")?;
        Ok(match &connection.socket {
            FbStream::Plain(socket, _) => socket.try_clone()?,
            FbStream::Encrypted(socket) => socket.clone_socket()?,
        })
    }

    pub fn probe_attachment(&mut self, handle: &mut RustDbHandle) -> Result<(), FbError> {
        self.database_info(
            handle,
            &[ibase::db_info_types_isc_info_reads as u8],
            &mut [0; 32],
        )
    }

    /// Send Firebird's asynchronous cancellation packet without closing the attachment.
    pub fn statement_interrupt(
        &self,
    ) -> Result<Box<dyn Fn() -> Result<(), FbError> + Send>, FbError> {
        let connection = self.conn.as_ref().ok_or("Firebird is not attached")?;
        if matches!(
            connection.version,
            ProtocolVersion::V10 | ProtocolVersion::V11
        ) {
            return Err(
                "The Firebird wire protocol does not support statement cancellation".into(),
            );
        }
        let mut packet = [0; 8];
        packet[..4].copy_from_slice(&(WireOp::Cancel as u32).to_be_bytes());
        packet[4..].copy_from_slice(&ibase::fb_cancel_raise.to_be_bytes());
        Ok(match &connection.socket {
            FbStream::Plain(socket, gate) => {
                let socket = socket.try_clone()?;
                let gate = gate.clone();
                Box::new(move || {
                    let _guard = gate.lock().map_err(|_| "Wire writer lock is unavailable")?;
                    (&socket).write_all(&packet)?;
                    Ok(())
                })
            }
            FbStream::Encrypted(socket) => {
                let send = socket.cancellation_sender(packet)?;
                Box::new(move || Ok(send()?))
            }
        })
    }
}

impl FirebirdClientDbOps for RustFbClient {
    type DbHandle = RustDbHandle;
    type AttachmentConfig = RustFbClientAttachmentConfig;

    fn set_io_timeout(&mut self, timeout: Option<Duration>) -> Result<bool, FbError> {
        self.bound_io(timeout)
    }

    fn attach_database(
        &mut self,
        config: &Self::AttachmentConfig,
        dialect: Dialect,
        no_db_triggers: bool,
    ) -> Result<RustDbHandle, FbError> {
        let host = config.host.as_str();
        let port = config.port;
        let db_name = config.db_name.as_str();
        let user = config.user.as_str();
        let pass = config.pass.as_str();
        let role = config.role_name.as_deref();
        let search_path = config.search_path.as_deref();

        // Take the existing connection, or connects
        let mut conn = match self.conn.take() {
            Some(conn) => conn,
            None => FirebirdWireConnection::connect(
                host,
                port,
                db_name,
                user,
                pass,
                self.charset.clone(),
            )?,
        };

        let attach_result = conn.attach_database_with_search_path(
            db_name,
            user,
            pass,
            role,
            search_path,
            dialect,
            no_db_triggers,
        );

        // Put the connection back
        self.conn.replace(conn);

        attach_result
    }

    fn detach_database(&mut self, db_handle: &mut RustDbHandle) -> Result<(), FbError> {
        self.conn
            .as_mut()
            .map(|conn| conn.detach_database(db_handle))
            .unwrap_or_else(err_client_not_connected)
    }

    fn database_info(
        &mut self,
        handle: &mut RustDbHandle,
        items: &[u8],
        buffer: &mut [u8],
    ) -> Result<(), FbError> {
        let connection = self.conn.as_mut().ok_or("Firebird is not attached")?;
        let buffer_len = u32::from(
            u16::try_from(buffer.len()).map_err(|_| "Database info buffer is too large")?,
        );
        let request = info_request(WireOp::InfoDatabase, handle.0, items, buffer_len);
        connection.socket.write_all(&request)?;
        connection.socket.flush()?;
        let data = connection.read_response()?.data;
        let destination = buffer
            .get_mut(..data.len())
            .ok_or("Firebird returned too much database information")?;
        destination.copy_from_slice(&data);
        buffer[data.len()..].fill(0);
        Ok(())
    }

    fn drop_database(&mut self, db_handle: &mut RustDbHandle) -> Result<(), FbError> {
        self.conn
            .as_mut()
            .map(|conn| conn.drop_database(db_handle))
            .unwrap_or_else(err_client_not_connected)
    }

    fn create_database(
        &mut self,
        config: &Self::AttachmentConfig,
        page_size: Option<u32>,
        dialect: Dialect,
    ) -> Result<RustDbHandle, FbError> {
        let host = config.host.as_str();
        let port = config.port;
        let db_name = config.db_name.as_str();
        let user = config.user.as_str();
        let pass = config.pass.as_str();
        let role = config.role_name.as_deref();
        let search_path = config.search_path.as_deref();

        // Take the existing connection, or connects
        let mut conn = match self.conn.take() {
            Some(conn) => conn,
            None => FirebirdWireConnection::connect(
                host,
                port,
                db_name,
                user,
                pass,
                self.charset.clone(),
            )?,
        };

        let attach_result = conn.create_database_with_search_path(
            db_name,
            user,
            pass,
            page_size,
            role,
            search_path,
            dialect,
        );

        // Put the connection back
        self.conn.replace(conn);

        attach_result
    }
}

impl rsfbclient_core::FirebirdClientBlobOps<RustDbHandle, RustTrHandle> for RustFbClient {
    fn set_fetch_mode(&mut self, mode: BlobFetchMode) {
        self.blob_fetch = mode;
    }

    fn stream(
        &mut self,
        _db: &mut RustDbHandle,
        tr: &mut RustTrHandle,
        blob: BlobReference,
        options: BlobReadOptions,
        writer: &mut dyn std::io::Write,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Result<BlobReadSummary, FbError> {
        let conn = self.conn.as_mut().ok_or("Firebird is not attached")?;
        blob_wire::stream(conn, tr, blob, options, writer, cancelled)
    }
}

impl FirebirdClientSqlOps for RustFbClient {
    type DbHandle = RustDbHandle;
    type TrHandle = RustTrHandle;
    type StmtHandle = StmtHandleData;

    fn blob_ops(
        &mut self,
    ) -> Option<&mut dyn rsfbclient_core::FirebirdClientBlobOps<Self::DbHandle, Self::TrHandle>>
    {
        Some(self)
    }

    fn read_array(
        &mut self,
        _db: &mut Self::DbHandle,
        tr: &mut Self::TrHandle,
        id: ArrayId,
        slice: &ArraySlice,
    ) -> Result<Vec<u8>, FbError> {
        let conn = self.conn.as_mut().ok_or("Client is not connected")?;
        let packet = array_wire::request(WireOp::GetSlice, tr.0, id, slice, &[])?;
        conn.socket.write_all(&packet)?;
        conn.socket.flush()?;
        let result = read_with(
            &mut conn.socket,
            &mut conn.buff,
            &mut conn.pending,
            &mut conn.lazy_count,
            |resp, lazy| array_wire::response(resp, lazy, slice),
        );
        if matches!(&result, Err(FbError::Io(error)) if error.kind() == std::io::ErrorKind::InvalidData)
        {
            self.conn = None;
        }
        result
    }

    fn put_array(
        &mut self,
        _db: &mut Self::DbHandle,
        tr: &mut Self::TrHandle,
        temporary: ArrayId,
        slice: &ArraySlice,
        values: &[u8],
    ) -> Result<ArrayId, FbError> {
        slice.validate(values)?;
        let packet = array_wire::request(WireOp::PutSlice, tr.0, temporary, slice, values)?;
        let conn = self.conn.as_mut().ok_or("Client is not connected")?;
        conn.socket.write_all(&packet)?;
        conn.socket.flush()?;
        conn.read_response()
            .map(|response| ArrayId::from_u64(response.object_id))
    }

    fn read_integer_array(
        &mut self,
        _db: &mut Self::DbHandle,
        tr: &mut Self::TrHandle,
        id: ArrayId,
        slice: &IntegerArraySlice,
    ) -> Result<Vec<i32>, FbError> {
        let conn = self
            .conn
            .as_mut()
            .ok_or_else(|| FbError::from("Client is not connected"))?;
        let packet = integer_slice_request(WireOp::GetSlice, tr.0, id, slice, &[]);
        conn.socket.write_all(&packet)?;
        conn.socket.flush()?;
        let result = read_with(
            &mut conn.socket,
            &mut conn.buff,
            &mut conn.pending,
            &mut conn.lazy_count,
            |resp, lazy| parse_integer_slice_response(resp, lazy, slice),
        );
        if matches!(&result, Err(FbError::Io(error)) if error.kind() == std::io::ErrorKind::InvalidData)
        {
            // An invalid payload has no safe frame boundary for subsequent commands.
            self.conn = None;
        }
        result
    }

    fn put_integer_array(
        &mut self,
        _db: &mut Self::DbHandle,
        tr: &mut Self::TrHandle,
        temporary: ArrayId,
        slice: &IntegerArraySlice,
        values: &[i32],
    ) -> Result<ArrayId, FbError> {
        if values.len() != slice.count() {
            return Err("The INTEGER array element count does not match its bounds".into());
        }
        let conn = self
            .conn
            .as_mut()
            .ok_or_else(|| FbError::from("Client is not connected"))?;
        let packet = integer_slice_request(WireOp::PutSlice, tr.0, temporary, slice, values);
        conn.socket.write_all(&packet)?;
        conn.socket.flush()?;
        conn.read_response()
            .map(|response| ArrayId::from_u64(response.object_id))
    }

    fn begin_transaction(
        &mut self,
        db_handle: &mut Self::DbHandle,
        confs: TransactionConfiguration,
    ) -> Result<Self::TrHandle, FbError> {
        self.conn
            .as_mut()
            .map(|conn| conn.begin_transaction(db_handle, confs))
            .unwrap_or_else(err_client_not_connected)
    }

    fn begin_transaction_reserving(
        &mut self,
        db_handle: &mut Self::DbHandle,
        confs: TransactionConfiguration,
        table: &str,
    ) -> Result<Self::TrHandle, FbError> {
        self.begin_transaction_reserving_in_schema(db_handle, confs, None, table)
    }

    fn begin_transaction_reserving_in_schema(
        &mut self,
        db_handle: &mut Self::DbHandle,
        confs: TransactionConfiguration,
        schema: Option<&str>,
        table: &str,
    ) -> Result<Self::TrHandle, FbError> {
        let conn = self.conn.as_mut().ok_or("Firebird is not attached")?;
        let schema = schema.map(|s| conn.charset.encode(s)).transpose()?;
        let table = conn.charset.encode(table)?;
        conn.begin_transaction_with_buffer(
            db_handle,
            &confs.parameter_buffer_reserving_in_schema(schema.as_deref(), &table)?,
        )
    }

    fn transaction_operation(
        &mut self,
        tr_handle: &mut Self::TrHandle,
        op: TrOp,
    ) -> Result<(), FbError> {
        self.conn
            .as_mut()
            .map(|conn| conn.transaction_operation(tr_handle, op))
            .unwrap_or_else(err_client_not_connected)
    }

    fn exec_immediate(
        &mut self,
        _db_handle: &mut Self::DbHandle,
        tr_handle: &mut Self::TrHandle,
        dialect: Dialect,
        sql: &str,
    ) -> Result<(), FbError> {
        self.conn
            .as_mut()
            .map(|conn| conn.exec_immediate(tr_handle, dialect, sql))
            .unwrap_or_else(err_client_not_connected)
    }

    fn set_exact_zoned_times(&mut self) -> Result<(), FbError> {
        self.exact_zoned_times = true;
        Ok(())
    }
    fn set_exact_zoned_timestamps(&mut self) -> Result<(), FbError> {
        self.exact_zoned_timestamps = true;
        Ok(())
    }

    fn prepare_statement(
        &mut self,
        db_handle: &mut Self::DbHandle,
        tr_handle: &mut Self::TrHandle,
        dialect: Dialect,
        sql: &str,
    ) -> Result<(StmtType, Self::StmtHandle), FbError> {
        self.conn
            .as_mut()
            .map(|conn| {
                conn.prepare_statement_with_options(
                    db_handle,
                    tr_handle,
                    dialect,
                    sql,
                    self.exact_zoned_times,
                    self.exact_zoned_timestamps,
                )
            })
            .unwrap_or_else(err_client_not_connected)
    }

    fn output_column_names(&self, stmt_handle: &Self::StmtHandle) -> Vec<String> {
        stmt_handle
            .xsqlda
            .iter()
            .map(|column| column.alias_name.to_string())
            .collect()
    }

    fn has_blob_output(&self, stmt: &Self::StmtHandle) -> bool {
        stmt.xsqlda.iter().any(|column| {
            column
                .source_sqltype
                .is_none_or(|ty| ty & !1 == ibase::SQL_BLOB)
        })
    }

    fn encode_text(&self, value: &str) -> Result<Vec<u8>, FbError> {
        self.conn
            .as_ref()
            .ok_or_else(|| FbError::from("Client not connected"))?
            .charset
            .encode(value)
            .map(|v| v.into_owned())
    }

    fn statement_descriptors(
        &mut self,
        statement: &mut Self::StmtHandle,
    ) -> Result<
        (
            Vec<rsfbclient_core::ParameterDesc>,
            Vec<rsfbclient_core::ColumnDesc>,
        ),
        FbError,
    > {
        let conn = self
            .conn
            .as_mut()
            .ok_or_else(|| FbError::from("Client is not connected"))?;
        let charset = conn.charset.clone();
        rsfbclient_core::read_statement_descriptors(&charset, |request| {
            conn.socket
                .write_all(&info_sql(statement.handle.0, request))?;
            conn.socket.flush()?;
            Ok(conn.read_response()?.data.to_vec())
        })
    }

    fn set_statement_timeout(
        &mut self,
        statement: &mut Self::StmtHandle,
        timeout_ms: u32,
    ) -> Result<(), FbError> {
        let conn = self
            .conn
            .as_mut()
            .ok_or_else(|| FbError::from("Client is not connected"))?;
        conn.set_statement_timeout(statement, timeout_ms)
    }

    fn statement_plan(
        &mut self,
        statement: &mut Self::StmtHandle,
    ) -> Result<rsfbclient_core::StmtPlan, FbError> {
        let conn = self
            .conn
            .as_mut()
            .ok_or_else(|| FbError::from("Client is not connected"))?;
        let charset = conn.charset.clone();
        rsfbclient_core::read_statement_plan(&charset, |request| {
            conn.socket
                .write_all(&info_sql(statement.handle.0, request))?;
            conn.socket.flush()?;
            Ok(conn.read_response()?.data.to_vec())
        })
    }

    fn free_statement(
        &mut self,
        stmt_handle: &mut Self::StmtHandle,
        op: FreeStmtOp,
    ) -> Result<(), FbError> {
        self.conn
            .as_mut()
            .map(|conn| conn.free_statement(stmt_handle, op))
            .unwrap_or_else(err_client_not_connected)
    }

    fn execute(
        &mut self,
        _db_handle: &mut Self::DbHandle,
        tr_handle: &mut Self::TrHandle,
        stmt_handle: &mut Self::StmtHandle,
        params: Vec<SqlType>,
    ) -> Result<usize, FbError> {
        stmt_handle.blob_fetch = self.blob_fetch;
        self.conn
            .as_mut()
            .map(|conn| conn.execute(tr_handle, stmt_handle, &params))
            .unwrap_or_else(err_client_not_connected)
    }

    fn execute_cursor(
        &mut self,
        _db_handle: &mut Self::DbHandle,
        tr_handle: &mut Self::TrHandle,
        stmt_handle: &mut Self::StmtHandle,
        params: Vec<SqlType>,
    ) -> Result<(), FbError> {
        stmt_handle.blob_fetch = self.blob_fetch;
        self.conn
            .as_mut()
            .map(|conn| conn.execute_cursor(tr_handle, stmt_handle, &params))
            .unwrap_or_else(err_client_not_connected)
    }

    fn execute_scrollable_cursor(
        &mut self,
        _db_handle: &mut Self::DbHandle,
        tr_handle: &mut Self::TrHandle,
        stmt_handle: &mut Self::StmtHandle,
        params: Vec<SqlType>,
    ) -> Result<(), FbError> {
        stmt_handle.blob_fetch = self.blob_fetch;
        self.conn
            .as_mut()
            .map(|conn| conn.execute_scrollable_cursor(tr_handle, stmt_handle, &params))
            .unwrap_or_else(err_client_not_connected)
    }

    fn fetch_scroll(
        &mut self,
        _db_handle: &mut Self::DbHandle,
        tr_handle: &mut Self::TrHandle,
        stmt_handle: &mut Self::StmtHandle,
        scroll: CursorScroll,
    ) -> Result<Option<Vec<Column>>, FbError> {
        self.conn
            .as_mut()
            .map(|conn| conn.fetch_scroll(tr_handle, stmt_handle, scroll))
            .unwrap_or_else(err_client_not_connected)
    }

    fn execute_batch(
        &mut self,
        _db_handle: &mut Self::DbHandle,
        tr_handle: &mut Self::TrHandle,
        stmt_handle: &mut Self::StmtHandle,
        rows: Vec<Vec<SqlType>>,
        options: BatchOptions,
    ) -> Result<BatchCompletionState, FbError> {
        self.conn
            .as_mut()
            .map(|conn| conn.execute_batch(tr_handle, stmt_handle, &rows, options))
            .unwrap_or_else(err_client_not_connected)
    }

    fn execute2(
        &mut self,
        _db_handle: &mut Self::DbHandle,
        tr_handle: &mut Self::TrHandle,
        stmt_handle: &mut Self::StmtHandle,
        params: Vec<SqlType>,
    ) -> Result<Vec<Column>, FbError> {
        stmt_handle.blob_fetch = self.blob_fetch;
        self.conn
            .as_mut()
            .map(|conn| conn.execute2(tr_handle, stmt_handle, &params))
            .unwrap_or_else(err_client_not_connected)
    }

    fn fetch(
        &mut self,
        _db_handle: &mut Self::DbHandle,
        tr_handle: &mut Self::TrHandle,
        stmt_handle: &mut Self::StmtHandle,
    ) -> Result<Option<Vec<Column>>, FbError> {
        self.conn
            .as_mut()
            .map(|conn| conn.fetch(tr_handle, stmt_handle))
            .unwrap_or_else(err_client_not_connected)
    }
}

impl FirebirdClientDbEvents for RustFbClient {
    fn wait_for_event(
        &mut self,
        db_handle: &mut Self::DbHandle,
        name: String,
    ) -> Result<(), FbError> {
        self.conn
            .as_mut()
            .map(|conn| conn.wait_for_event(db_handle, &name))
            .unwrap_or_else(err_client_not_connected)
    }
}

fn err_client_not_connected<T>() -> Result<T, FbError> {
    Err("Client not connected to the server, call `attach_database` to connect".into())
}

impl StmtHandleData {
    /// Whether any output column is a blob. Raw streaming
    /// ([`RustFbClient::stream_raw`]) requires this to be false.
    pub fn has_blob(&self) -> bool {
        self.has_blob
    }
}

impl RustFbClient {
    /// Streaming fetch with no per-row allocation: each row is decoded straight
    /// into a reusable `Vec<RawValue>` (text borrows the read buffer, so there is
    /// no `Vec<Column>` and no `String` per row) and handed to `visit`. The
    /// statement must be blob-free (see [`StmtHandleData::has_blob`]).
    pub fn stream_raw<V>(
        &mut self,
        stmt_handle: &mut StmtHandleData,
        visit: V,
    ) -> Result<(), FbError>
    where
        V: FnMut(&[RawValue]) -> Result<(), FbError>,
    {
        self.conn
            .as_mut()
            .map(|conn| conn.stream_raw(stmt_handle, visit))
            .unwrap_or_else(err_client_not_connected)
    }
}

impl FirebirdWireConnection {
    /// Start a connection to the firebird server, for a database attach
    pub fn connect(
        host: &str,
        port: u16,
        db_name: &str,
        user: &str,
        pass: &str,
        charset: Charset,
    ) -> Result<Self, FbError> {
        Self::connect_for(host, port, WireOp::Attach, db_name, user, pass, charset)
    }

    /// Start a connection to the firebird server for `operation` (`op_attach`
    /// on a database, `op_service_attach` on the service manager), running
    /// the protocol negotiation and the authentication handshake. The attach
    /// itself is sent by the caller.
    pub(crate) fn connect_for(
        host: &str,
        port: u16,
        operation: WireOp,
        db_name: &str,
        user: &str,
        pass: &str,
        charset: Charset,
    ) -> Result<Self, FbError> {
        let socket = connect_tcp(host, port)?;
        // The wire protocol is request/response with small writes, so Nagle has
        // nothing to coalesce and every statement waits out a delayed ACK
        // (~40ms). Measured against Firebird 2.5: SELECT 1 FROM RDB$DATABASE
        // 44ms -> 0.2ms, a 1000-row select 107ms -> 5.7ms.
        let _ = socket.set_nodelay(true);

        // normalize user
        let user = &normalize_user(user);

        // System username
        let username =
            env::var("USER").unwrap_or_else(|_| env::var("USERNAME").unwrap_or_default());
        let hostname = socket
            .local_addr()
            .map(|addr| addr.to_string())
            .unwrap_or_default();

        let mut socket = FbStream::plain(socket);

        // Random key for the srp
        let srp_key: [u8; 32] = rand::random();

        let req = connect(
            operation,
            db_name,
            user,
            &username,
            &hostname,
            &srp_key,
            max_protocol(),
        );
        socket.write_all(&req)?;
        socket.flush()?;

        let mut buff = vec![0; READ_BUFFER_LEN].into_boxed_slice();
        let mut pending = Bytes::new();

        let ConnectionResponse {
            version,
            mut auth_plugin,
            continue_auth,
        } = read_with(&mut socket, &mut buff, &mut pending, &mut 0, |resp, _| {
            parse_accept(resp)
        })?;

        // Whether the password was verified during this handshake, so the
        // attach must not carry it again.
        let mut verified = continue_auth;

        if let Some(auth_plugin) = &mut auth_plugin {
            // Every pass after the first follows an op_cont_auth we sent: the
            // server's answer to it arrived as `auth_plugin`.
            let mut round = 0;
            loop {
                round += 1;
                match auth_plugin.kind {
                    AuthPluginType::Legacy => {
                        // Asked on op_cond_accept, or mid-exchange after an SRP
                        // round: answer with op_cont_auth now. On op_accept_data
                        // (WireCrypt = Disabled) the hash goes in the attach DPB
                        // instead — Firebird 5 rejects an extra round there.
                        if continue_auth || round > 1 {
                            socket.write_all(&cont_auth(
                                legacy_auth_data(pass).as_bytes(),
                                AuthPluginType::Legacy,
                                AuthPluginType::plugin_list(),
                                &[],
                            ))?;
                            socket.flush()?;

                            // op_response: a login error comes back as Err.
                            // No session key exists, so no wire encryption
                            // follows; a server with WireCrypt = Required
                            // refuses this login.
                            read_response(&mut socket, &mut buff, &mut pending, &mut 0)?;
                            verified = true;
                        }
                        break;
                    }
                    plugin @ AuthPluginType::Srp => {
                        let srp = SrpClient::<sha1::Sha1>::new(&srp_key, &SRP_GROUP);

                        if let Some(data) = auth_plugin.data.clone() {
                            if continue_auth {
                                // Continue autentication if needed
                                socket = srp_auth(
                                    socket,
                                    &mut buff,
                                    &mut pending,
                                    srp,
                                    plugin,
                                    user,
                                    pass,
                                    &data,
                                )?;
                            }

                            // Authentication Ok
                            break;
                        } else {
                            // Server requested a different authentication method than the client specified
                            // in the initial connection

                            socket.write_all(&cont_auth(
                                hex::encode(srp.get_a_pub()).as_bytes(),
                                plugin,
                                AuthPluginType::plugin_list(),
                                &[],
                            ))?;
                            socket.flush()?;

                            *auth_plugin = read_with(
                                &mut socket,
                                &mut buff,
                                &mut pending,
                                &mut 0,
                                |resp, _| parse_cont_auth(resp),
                            )?;
                        }
                    }
                    plugin @ AuthPluginType::Srp256 => {
                        let srp = SrpClient::<sha2::Sha256>::new(&srp_key, &SRP_GROUP);

                        if let Some(data) = auth_plugin.data.clone() {
                            if continue_auth {
                                // Continue autentication if needed
                                socket = srp_auth(
                                    socket,
                                    &mut buff,
                                    &mut pending,
                                    srp,
                                    plugin,
                                    user,
                                    pass,
                                    &data,
                                )?;
                            }

                            // Authentication Ok
                            break;
                        } else {
                            // Server requested a different authentication method than the client specified
                            // in the initial connection

                            socket.write_all(&cont_auth(
                                hex::encode(srp.get_a_pub()).as_bytes(),
                                plugin,
                                AuthPluginType::plugin_list(),
                                &[],
                            ))?;
                            socket.flush()?;

                            *auth_plugin = read_with(
                                &mut socket,
                                &mut buff,
                                &mut pending,
                                &mut 0,
                                |resp, _| parse_cont_auth(resp),
                            )?;
                        }
                    }
                }
            }
        }

        // Inline blobs exist from protocol 19 on; an older server would reject
        // the extra op_execute field, so the size is only announced there.
        let inline_blob_size = if version >= ProtocolVersion::V19 {
            inline_blob_size()
        } else {
            0
        };

        Ok(Self {
            socket,
            version,
            buff,
            pending,
            lazy_count: 0,
            inline_blob_size,
            charset,
            auth_plugin: if verified {
                // Already authenticated
                None
            } else {
                // Needs to authenticate in attach
                auth_plugin
            },
            srp_key,
            event_channel: None,
            next_event_id: 1,
        })
    }

    /// Attach to the service manager of the connected server. The connection
    /// must have been opened with [`Self::connect_for`] and
    /// `WireOp::ServiceAttach`. `extra_spb` holds further encoded attach
    /// arguments (role, expected database).
    pub(crate) fn service_attach(
        &mut self,
        user: &str,
        pass: &str,
        extra_spb: &[u8],
    ) -> Result<SvcHandle, FbError> {
        self.socket.write_all(&service_attach(
            user,
            pass,
            self.version,
            self.auth_plugin.as_ref(),
            &self.srp_key,
            extra_spb,
        )?)?;
        self.socket.flush()?;

        let resp = self.read_response()?;

        Ok(SvcHandle(resp.handle))
    }

    /// Detach from the service manager
    pub(crate) fn service_detach(&mut self, svc_handle: SvcHandle) -> Result<(), FbError> {
        self.socket.write_all(&service_detach(svc_handle.0))?;
        self.socket.flush()?;

        self.read_response()?;

        Ok(())
    }

    /// Start a service action. Returns as soon as the server accepted it: the
    /// action then runs on the server and its output is read with
    /// [`Self::service_query`].
    pub(crate) fn service_start(
        &mut self,
        svc_handle: SvcHandle,
        request: &[u8],
    ) -> Result<(), FbError> {
        self.socket
            .write_all(&service_start(svc_handle.0, request))?;
        self.socket.flush()?;

        self.read_response()?;

        Ok(())
    }

    /// Query the service manager: the server answers the `receive_items` into
    /// a buffer of at most `buffer_length` bytes, returned as is. For
    /// `isc_info_svc_line` this blocks until the running action has a line to
    /// give, or has finished.
    pub(crate) fn service_query(
        &mut self,
        svc_handle: SvcHandle,
        send_items: &[u8],
        receive_items: &[u8],
        buffer_length: u32,
    ) -> Result<Bytes, FbError> {
        self.socket.write_all(&service_info(
            svc_handle.0,
            send_items,
            receive_items,
            buffer_length,
        ))?;
        self.socket.flush()?;

        let resp = self.read_response()?;

        Ok(resp.data)
    }

    /// A connection over an already-open plaintext socket, skipping the
    /// handshake: for loopback tests against a scripted fake server.
    #[cfg(test)]
    pub(crate) fn test_over_socket(socket: TcpStream, version: ProtocolVersion) -> Self {
        Self {
            socket: FbStream::plain(socket),
            version,
            buff: vec![0; READ_BUFFER_LEN].into_boxed_slice(),
            pending: Bytes::new(),
            lazy_count: 0,
            inline_blob_size: 0,
            charset: rsfbclient_core::charset::UTF_8,
            auth_plugin: None,
            srp_key: [0; 32],
            event_channel: None,
            next_event_id: 1,
        }
    }

    /// Create the database and attach, returning a database handle
    pub fn create_database(
        &mut self,
        db_name: &str,
        user: &str,
        pass: &str,
        page_size: Option<u32>,
        role_name: Option<&str>,
        dialect: Dialect,
    ) -> Result<DbHandle, FbError> {
        self.create_database_with_search_path(
            db_name, user, pass, page_size, role_name, None, dialect,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn create_database_with_search_path(
        &mut self,
        db_name: &str,
        user: &str,
        pass: &str,
        page_size: Option<u32>,
        role_name: Option<&str>,
        search_path: Option<&str>,
        dialect: Dialect,
    ) -> Result<DbHandle, FbError> {
        self.socket.write_all(&create_with_search_path(
            db_name,
            user,
            pass,
            self.version,
            self.charset.clone(),
            page_size,
            role_name,
            search_path,
            dialect,
            self.auth_plugin.as_ref(),
            &self.srp_key,
        )?)?;
        self.socket.flush()?;

        let resp = self.read_response()?;

        Ok(DbHandle(resp.handle))
    }

    /// Connect to a database, returning a database handle
    pub fn attach_database(
        &mut self,
        db_name: &str,
        user: &str,
        pass: &str,
        role_name: Option<&str>,
        dialect: Dialect,
        no_db_triggers: bool,
    ) -> Result<DbHandle, FbError> {
        self.attach_database_with_search_path(
            db_name,
            user,
            pass,
            role_name,
            None,
            dialect,
            no_db_triggers,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn attach_database_with_search_path(
        &mut self,
        db_name: &str,
        user: &str,
        pass: &str,
        role_name: Option<&str>,
        search_path: Option<&str>,
        dialect: Dialect,
        no_db_triggers: bool,
    ) -> Result<DbHandle, FbError> {
        self.socket.write_all(&attach_with_search_path(
            db_name,
            user,
            pass,
            self.version,
            self.charset.clone(),
            role_name,
            search_path,
            dialect,
            no_db_triggers,
            self.auth_plugin.as_ref(),
            &self.srp_key,
        )?)?;
        self.socket.flush()?;

        let resp = self.read_response()?;

        Ok(DbHandle(resp.handle))
    }

    /// Disconnect from the database
    pub fn detach_database(&mut self, db_handle: &mut DbHandle) -> Result<(), FbError> {
        // The server drops the auxiliary port along with the attachment
        self.close_event_channel();

        self.socket.write_all(&detach(db_handle.0))?;
        self.socket.flush()?;

        self.read_response()?;

        Ok(())
    }

    /// Drop the database
    pub fn drop_database(&mut self, db_handle: &mut DbHandle) -> Result<(), FbError> {
        // The server drops the auxiliary port along with the attachment
        self.close_event_channel();

        self.socket.write_all(&drop_database(db_handle.0))?;
        self.socket.flush()?;

        self.read_response()?;

        Ok(())
    }

    /// Wait until `name` is posted on the database.
    ///
    /// Blocks the connection: the notification arrives on the auxiliary
    /// channel, but registering the interest and acknowledging it both happen
    /// on this connection.
    pub fn wait_for_event(&mut self, db_handle: &mut DbHandle, name: &str) -> Result<(), FbError> {
        let name = normalize_event_name(name)?;

        self.open_event_channel(db_handle)?;

        // Firebird considers an interest satisfied as soon as the counter it
        // holds for the event has reached the counter of the registration, so
        // registering with a counter of zero always fires straight away. That
        // first notification carries the current counter and is a
        // synchronization, not an event. The native client has to do the very
        // same thing, hence its two `isc_wait_for_event` calls.
        let event_id = self.new_event_id();
        let counters = self.que_events(db_handle, name, 0, event_id)?;
        let posted = event_count(&counters, name)?;

        // Now that the current counter is known, register again: this time the
        // server only answers once the event is really posted
        let event_id = self.new_event_id();
        self.que_events(db_handle, name, posted, event_id)?;

        Ok(())
    }

    /// Allocate the id of a new event registration.
    ///
    /// Every registration gets its own id, so the notification of a previous
    /// one can never be taken for the one being waited on. Zero is skipped:
    /// firebird uses it to mark a registration as already handled.
    fn new_event_id(&mut self) -> u32 {
        let event_id = self.next_event_id;

        self.next_event_id = self.next_event_id.wrapping_add(1).max(1);

        event_id
    }

    /// Register an interest in `name` and block until the server notifies it.
    ///
    /// Returns the occurrence counters of the notification.
    fn que_events(
        &mut self,
        db_handle: &mut DbHandle,
        name: &str,
        count: u32,
        event_id: u32,
    ) -> Result<Vec<(String, u32)>, FbError> {
        // Encoded with the charset of the connection, like every other string
        // this connection sends
        let epb = event_block(&self.charset, [(name, count)])?;

        self.socket
            .write_all(&que_events(db_handle.0, &epb, event_id))?;
        self.socket.flush()?;

        // The registration is acknowledged here, the notification itself comes
        // later on the auxiliary channel
        self.read_response()?;

        let channel = match self.event_channel.as_mut() {
            Some(channel) => channel,
            None => return Err(FbError::from("The event channel was closed")),
        };

        match channel.recv_event(event_id) {
            Ok(counters) => Ok(counters),

            Err(err) => {
                // The notification will never arrive, so release the
                // registration the server is still holding. Best effort: the
                // whole connection may be gone.
                self.event_channel = None;
                self.cancel_events(db_handle, event_id).ok();

                Err(err)
            }
        }
    }

    /// Cancel a pending event registration
    fn cancel_events(&mut self, db_handle: &mut DbHandle, event_id: u32) -> Result<(), FbError> {
        self.socket
            .write_all(&cancel_events(db_handle.0, event_id))?;
        self.socket.flush()?;

        self.read_response()?;

        Ok(())
    }

    /// Open the auxiliary connection the event notifications are pushed on, if
    /// it is not already open for this database handle
    fn open_event_channel(&mut self, db_handle: &mut DbHandle) -> Result<(), FbError> {
        if matches!(&self.event_channel, Some(channel) if channel.db_handle() == db_handle.0) {
            return Ok(());
        }
        self.event_channel = None;

        self.socket.write_all(&connect_request(db_handle.0))?;
        self.socket.flush()?;

        let resp = self.read_response()?;
        let port = parse_aux_port(&resp.data)?;

        // The server is listening by the time it answered, so connect now: it
        // gives up on the auxiliary port after `ConnectionTimeout` seconds
        let peer = self.socket.peer_addr()?;
        self.event_channel = Some(EventChannel::open(
            db_handle.0,
            self.charset.clone(),
            peer,
            port,
        )?);

        Ok(())
    }

    /// Close the auxiliary event connection, if any
    fn close_event_channel(&mut self) {
        self.event_channel = None;
    }

    /// Start a new transaction, with the specified transaction parameter buffer
    pub fn begin_transaction(
        &mut self,
        db_handle: &mut DbHandle,
        confs: TransactionConfiguration,
    ) -> Result<TrHandle, FbError> {
        self.begin_transaction_with_buffer(db_handle, &confs.parameter_buffer())
    }

    fn begin_transaction_with_buffer(
        &mut self,
        db_handle: &mut DbHandle,
        tpb: &[u8],
    ) -> Result<TrHandle, FbError> {
        self.socket.write_all(&transaction(db_handle.0, tpb))?;
        self.socket.flush()?;

        let resp = self.read_response()?;

        Ok(TrHandle(resp.handle))
    }

    /// Commit / Rollback a transaction
    pub fn transaction_operation(
        &mut self,
        tr_handle: &mut TrHandle,
        op: TrOp,
    ) -> Result<(), FbError> {
        self.socket
            .write_all(&transaction_operation(tr_handle.0, op))?;
        self.socket.flush()?;

        self.read_response()?;

        Ok(())
    }

    /// Execute a sql immediately, without returning rows
    pub fn exec_immediate(
        &mut self,
        tr_handle: &mut TrHandle,
        dialect: Dialect,
        sql: &str,
    ) -> Result<(), FbError> {
        self.socket.write_all(&exec_immediate(
            tr_handle.0,
            dialect as u32,
            sql,
            &self.charset,
            self.version,
        )?)?;
        self.socket.flush()?;

        self.read_response()?;

        Ok(())
    }

    /// Alloc and prepare a statement
    ///
    /// Returns the statement type, handle and xsqlda describing the columns
    pub fn prepare_statement(
        &mut self,
        db_handle: &mut DbHandle,
        tr_handle: &mut TrHandle,
        dialect: Dialect,
        sql: &str,
    ) -> Result<(StmtType, StmtHandleData), FbError> {
        self.prepare_statement_with_options(db_handle, tr_handle, dialect, sql, false, false)
    }

    fn prepare_statement_with_options(
        &mut self,
        db_handle: &mut DbHandle,
        tr_handle: &mut TrHandle,
        dialect: Dialect,
        sql: &str,
        exact_zoned_times: bool,
        exact_zoned_timestamps: bool,
    ) -> Result<(StmtType, StmtHandleData), FbError> {
        // Alloc statement
        self.socket.write_all(&allocate_statement(db_handle.0))?;
        // Prepare statement
        self.socket.write_all(&prepare_statement(
            tr_handle.0,
            u32::MAX,
            dialect as u32,
            sql,
            &self.charset,
            self.version,
        )?)?;
        self.socket.flush()?;

        // Both responses (alloc + prepare) come back in one go. The prepare one
        // carries the xsqlda and is easily larger than a single read for a wide
        // table, so it has to be read until it is complete.
        let (stmt_handle, mut prepare_data) = read_with(
            &mut self.socket,
            &mut self.buff,
            &mut self.pending,
            &mut self.lazy_count,
            |resp, lazy_count| {
                // Alloc resp
                let op_code = skip_lazy_responses(resp, lazy_count)?;
                if op_code != WireOp::Response as u32 {
                    return err_conn_rejected(op_code);
                }
                let stmt_handle = StmtHandle(parse_response(resp)?.handle);

                // Prepare resp
                let op_code = next_op_code(resp)?;
                if op_code != WireOp::Response as u32 {
                    return err_conn_rejected(op_code);
                }

                Ok((stmt_handle, parse_response(resp)?.data))
            },
        )?;

        // Parsed outside the retry above: `data` is length-delimited inside the
        // response, so it is complete by construction here, and parse_xsqlda
        // appends to `xsqlda` — retrying it would duplicate columns.
        let mut xsqlda = Vec::new();

        let PrepareInfo {
            stmt_type,
            mut param_count,
            mut truncated,
        } = parse_xsqlda_with_charset(&mut prepare_data, &mut xsqlda, &self.charset)?;

        while truncated {
            // Get more info on the types
            let next_index = (xsqlda.len() as u16).to_le_bytes();

            self.socket.write_all(&info_sql(
                stmt_handle.0,
                &[
                    &[
                        ibase::isc_info_sql_sqlda_start as u8, // Describe a xsqlda
                        2,
                        next_index[0], // Index, first byte
                        next_index[1], // Index, second byte
                    ],
                    &XSQLDA_DESCRIBE_VARS[..], // Data to be returned
                ]
                .concat(),
            ))?;
            self.socket.flush()?;

            let mut data = self.read_response()?.data;

            let parse_resp = parse_xsqlda_with_charset(&mut data, &mut xsqlda, &self.charset)?;
            truncated = parse_resp.truncated;
            param_count = parse_resp.param_count;
        }

        // Coerce the output columns and transform to blr
        for var in xsqlda.iter_mut() {
            var.coerce_with_options(exact_zoned_times, exact_zoned_timestamps)?;
        }
        let blr = xsqlda_to_blr(&xsqlda)?;
        let has_blob = xsqlda
            .iter()
            .any(|var| var.sqltype as u32 & !1 == ibase::SQL_BLOB);

        Ok((
            stmt_type,
            StmtHandleData {
                handle: stmt_handle,
                xsqlda,
                blr,
                param_count,
                prefetched: VecDeque::new(),
                cursor_eof: false,
                fetch_error: None,
                has_blob,
                blob_fetch: BlobFetchMode::Eager,
                timeout_ms: 0,
            },
        ))
    }

    /// Configure a per-statement execution timeout in milliseconds (`p_sqldata_timeout`).
    /// Requires wire protocol 16+ (Firebird 4+); passing `0` clears the override.
    pub fn set_statement_timeout(
        &mut self,
        stmt_handle: &mut StmtHandleData,
        timeout_ms: u32,
    ) -> Result<(), FbError> {
        if timeout_ms > 0 && self.version < ProtocolVersion::V16 {
            return Err(
                "Per-statement execution timeouts require Firebird 4+ (protocol 16 or later)"
                    .into(),
            );
        }
        stmt_handle.timeout_ms = timeout_ms;
        Ok(())
    }

    /// Closes or drops a statement
    pub fn free_statement(
        &mut self,
        stmt_handle: &mut StmtHandleData,
        op: FreeStmtOp,
    ) -> Result<(), FbError> {
        stmt_handle.prefetched.clear();
        stmt_handle.fetch_error = None;
        stmt_handle.cursor_eof = false;
        self.socket
            .write_all(&free_statement(stmt_handle.handle.0, op))?;
        // Obs.: Lazy response

        self.lazy_count += 1;

        Ok(())
    }

    /// Execute the prepared statement with parameters
    pub fn execute_cursor(
        &mut self,
        tr_handle: &mut TrHandle,
        stmt_handle: &mut StmtHandleData,
        params: &[SqlType],
    ) -> Result<(), FbError> {
        self.execute_cursor_with_flags(tr_handle, stmt_handle, params, 0)
    }

    /// Execute the prepared statement with `CURSOR_TYPE_SCROLLABLE` (protocol 18+).
    pub fn execute_scrollable_cursor(
        &mut self,
        tr_handle: &mut TrHandle,
        stmt_handle: &mut StmtHandleData,
        params: &[SqlType],
    ) -> Result<(), FbError> {
        if self.version < ProtocolVersion::V18 {
            return Err("Scrollable cursors require Firebird 5+ (protocol 18 or later)".into());
        }
        self.execute_cursor_with_flags(tr_handle, stmt_handle, params, CURSOR_TYPE_SCROLLABLE)
    }

    fn execute_cursor_with_flags(
        &mut self,
        tr_handle: &mut TrHandle,
        stmt_handle: &mut StmtHandleData,
        params: &[SqlType],
        cursor_flags: u32,
    ) -> Result<(), FbError> {
        if params.len() != stmt_handle.param_count {
            return Err(format!(
                "Tried to execute a statement that has {} parameters while providing {}",
                stmt_handle.param_count,
                params.len()
            )
            .into());
        }

        // Reopen the cursor: drop prefetched rows and the batch-fetch EOF flag
        // from the previous execution. Without this, re-executing the same
        // statement would inherit cursor_eof=true and fetch nothing.
        stmt_handle.prefetched.clear();
        stmt_handle.fetch_error = None;
        stmt_handle.cursor_eof = false;

        // Execute
        let params = blr::params_to_blr(self, tr_handle, params)?;

        self.socket.write_all(&execute_with_options(
            tr_handle.0,
            stmt_handle.handle.0,
            &params.blr,
            &params.values,
            self.version,
            stmt_handle.timeout_ms,
            cursor_flags,
            match stmt_handle.blob_fetch {
                BlobFetchMode::Eager => self.inline_blob_size,
                BlobFetchMode::Deferred => 0,
            },
        ))?;
        self.socket.flush()?;

        self.read_response()?;

        Ok(())
    }

    /// Execute a prepared DML statement against multiple parameter rows using
    /// Firebird 4+ batch operations (`op_batch_create` / `op_batch_msg` /
    /// `op_batch_exec` / `op_batch_rls`, wire protocol 17+).
    pub fn execute_batch(
        &mut self,
        tr_handle: &mut TrHandle,
        stmt_handle: &mut StmtHandleData,
        rows: &[Vec<SqlType>],
        options: BatchOptions,
    ) -> Result<BatchCompletionState, FbError> {
        if self.version < ProtocolVersion::V17 {
            return Err("Batch execution requires Firebird 4+ (protocol 17 or later)".into());
        }
        if rows.is_empty() {
            return Ok(BatchCompletionState::default());
        }
        for (idx, row) in rows.iter().enumerate() {
            if row.len() != stmt_handle.param_count {
                return Err(format!(
                    "Batch row {idx} has {} parameters while the statement expects {}",
                    row.len(),
                    stmt_handle.param_count
                )
                .into());
            }
        }

        let encoded = blr::batch_params_to_blr(self, tr_handle, rows)?;
        let pb = options.parameter_buffer();

        // Create batch (lazy) and sync to verify it opened before streaming messages.
        self.socket
            .write_all(&batch_create(stmt_handle.handle.0, &encoded.blr, 0, &pb))?;
        self.lazy_count += 1;
        self.socket.write_all(&batch_sync())?;
        self.socket.flush()?;
        self.read_response()?;

        // Send messages (lazy) and execute in one round-trip.
        let exec_result = (|| -> Result<BatchCompletionState, FbError> {
            self.socket.write_all(&batch_msg(
                stmt_handle.handle.0,
                rows.len() as u32,
                &encoded.values,
            ))?;
            self.lazy_count += 1;
            self.socket
                .write_all(&batch_exec(stmt_handle.handle.0, tr_handle.0))?;
            self.socket.flush()?;

            read_with(
                &mut self.socket,
                &mut self.buff,
                &mut self.pending,
                &mut self.lazy_count,
                |resp, lazy_count| {
                    let op_code = skip_lazy_responses(resp, lazy_count)?;
                    if op_code == WireOp::BatchCs as u32 {
                        parse_batch_cs(resp)
                    } else if op_code == WireOp::Response as u32 {
                        parse_response(resp)?;
                        Err("Unexpected op_response after op_batch_exec".into())
                    } else {
                        err_conn_rejected(op_code)
                    }
                },
            )
        })();

        // Always release the server-side batch handle (lazy response).
        let rls_result = self
            .socket
            .write_all(&batch_rls(stmt_handle.handle.0))
            .and_then(|()| self.socket.flush());
        if rls_result.is_ok() {
            self.lazy_count += 1;
        }

        match (exec_result, rls_result) {
            (Ok(cs), Ok(())) => Ok(cs),
            (Err(err), _) => Err(err),
            (Ok(_), Err(io_err)) => Err(io_err.into()),
        }
    }

    /// Execute and request the affected-row count for non-cursor callers.
    pub fn execute(
        &mut self,
        tr_handle: &mut TrHandle,
        stmt_handle: &mut StmtHandleData,
        params: &[SqlType],
    ) -> Result<usize, FbError> {
        self.execute_cursor(tr_handle, stmt_handle, params)?;

        // Get affected rows
        self.socket.write_all(&info_sql(
            stmt_handle.handle.0,
            &[ibase::isc_info_sql_records as u8], // Request affected rows,
        ))?;
        self.socket.flush()?;

        let mut data = self.read_response()?.data;

        parse_info_sql_affected_rows(&mut data)
    }

    /// Execute the prepared statement with parameters, returning data
    pub fn execute2(
        &mut self,
        tr_handle: &mut TrHandle,
        stmt_handle: &mut StmtHandleData,
        params: &[SqlType],
    ) -> Result<Vec<Column>, FbError> {
        if params.len() != stmt_handle.param_count {
            return Err(format!(
                "Tried to execute a statement that has {} parameters while providing {}",
                stmt_handle.param_count,
                params.len()
            )
            .into());
        }

        // Reopen the cursor (same reason as execute): reset the batch-fetch
        // state from the previous execution.
        stmt_handle.prefetched.clear();
        stmt_handle.fetch_error = None;
        stmt_handle.cursor_eof = false;

        let params = blr::params_to_blr(self, tr_handle, params)?;

        self.socket.write_all(&execute2_with_options(
            tr_handle.0,
            stmt_handle.handle.0,
            &params.blr,
            &params.values,
            &stmt_handle.blr,
            self.version,
            stmt_handle.timeout_ms,
            0,
            match stmt_handle.blob_fetch {
                BlobFetchMode::Eager => self.inline_blob_size,
                BlobFetchMode::Deferred => 0,
            },
        ))?;
        self.socket.flush()?;

        let version = self.version;
        let charset = self.charset.clone();
        let xsqlda = &stmt_handle.xsqlda;

        let parsed_cols = read_with(
            &mut self.socket,
            &mut self.buff,
            &mut self.pending,
            &mut self.lazy_count,
            |resp, lazy_count| parse_execute2_response(resp, lazy_count, xsqlda, version, &charset),
        )?;

        // Only now, with the response above fully consumed, is it safe to run the
        // extra round-trips a blob column needs: issuing them earlier would read
        // the blob replies from behind the still-unparsed bytes of this response.
        let mut rows = self.resolve_blobs(tr_handle, vec![parsed_cols], stmt_handle.blob_fetch)?;

        Ok(rows.pop().unwrap_or_default())
    }

    /// Fetch ONE row. Served from a buffer filled in batches: when the buffer
    /// empties, a single op_fetch requests `FB_FETCH_BATCH` rows in one
    /// round-trip (it used to be one row per round-trip). Streaming is
    /// preserved — rows come out one at a time, memory bounded to one batch.
    pub fn fetch(
        &mut self,
        tr_handle: &mut TrHandle,
        stmt_handle: &mut StmtHandleData,
    ) -> Result<Option<Vec<Column>>, FbError> {
        let count = fetch_batch_size();
        let mut empty_batches = 0u32;
        loop {
            if let Some(row) = stmt_handle.prefetched.pop_front() {
                return Ok(Some(row));
            }
            if let Some(error) = stmt_handle.fetch_error.take() {
                return Err(error);
            }
            if stmt_handle.cursor_eof {
                return Ok(None);
            }
            self.fetch_batch(tr_handle, stmt_handle, count)?;
            empty_batches += 1;
            if empty_batches > 1000 {
                return Err("fetch: too many empty batches without end of cursor".into());
            }
        }
    }

    /// Requests `count` rows in one op_fetch and reads every op_fetch_response
    /// that arrives, filling `stmt_handle.prefetched`.
    /// Fetch a single row at a scrolled position from an open scrollable cursor
    /// (`op_fetch_scroll`, protocol 18+).
    pub fn fetch_scroll(
        &mut self,
        tr_handle: &mut TrHandle,
        stmt_handle: &mut StmtHandleData,
        scroll: CursorScroll,
    ) -> Result<Option<Vec<Column>>, FbError> {
        if self.version < ProtocolVersion::V18 {
            return Err("Scrollable cursors require Firebird 5+ (protocol 18 or later)".into());
        }
        stmt_handle.prefetched.clear();
        stmt_handle.fetch_error = None;
        stmt_handle.cursor_eof = false;

        self.socket.write_all(&fetch_scroll(
            stmt_handle.handle.0,
            &stmt_handle.blr,
            scroll,
        ))?;
        self.socket.flush()?;

        if stmt_handle.has_blob {
            self.read_batch_deferring_blobs(tr_handle, stmt_handle, 1)?;
        } else {
            self.read_batch_columns(stmt_handle, 1)?;
        }

        // Reaching BOF/EOF on a scrollable cursor does not permanently close it:
        // a later scroll (e.g. First / Last / Prior) can reposition into the result set.
        stmt_handle.cursor_eof = false;

        if let Some(row) = stmt_handle.prefetched.pop_front() {
            Ok(Some(row))
        } else if let Some(err) = stmt_handle.fetch_error.take() {
            Err(err)
        } else {
            Ok(None)
        }
    }

    fn fetch_batch(
        &mut self,
        tr_handle: &mut TrHandle,
        stmt_handle: &mut StmtHandleData,
        count: u32,
    ) -> Result<(), FbError> {
        self.socket
            .write_all(&fetch(stmt_handle.handle.0, &stmt_handle.blr, count))?;
        self.socket.flush()?;

        if stmt_handle.has_blob {
            self.read_batch_deferring_blobs(tr_handle, stmt_handle, count)
        } else {
            self.read_batch_columns(stmt_handle, count)
        }
    }

    /// Reads a batch of a blob-free statement, decoding each row straight into
    /// `Vec<Column>`: no `ParsedColumn` buffer, no per-column move loop and no
    /// per-row charset clone (`into_column` is not used, so the charset is only
    /// borrowed).
    fn read_batch_columns(
        &mut self,
        stmt_handle: &mut StmtHandleData,
        count: u32,
    ) -> Result<(), FbError> {
        let version = self.version;
        let charset = self.charset.clone();
        let xsqlda = &stmt_handle.xsqlda;

        let mut rows = Vec::new();
        let mut cursor_eof = false;
        let mut fetch_error = None;
        let mut decode_error: Option<FbError> = None;
        let mut got = 0u32;

        loop {
            let one = read_with(
                &mut self.socket,
                &mut self.buff,
                &mut self.pending,
                &mut self.lazy_count,
                |resp, lazy_count| {
                    parse_one_fetch_response_columns(resp, lazy_count, xsqlda, version, &charset)
                },
            )?;

            match one {
                FetchOne::Row(cols) => {
                    if decode_error.is_none() {
                        rows.push(cols);
                    }
                    got += 1;
                    // Same as in `read_batch_deferring_blobs`: the terminating
                    // op_fetch_response has to be consumed, so don't stop on
                    // got >= count.
                    if got > count {
                        return Err("server sent more rows than requested in op_fetch".into());
                    }
                }
                FetchOne::BatchEnd => break,
                FetchOne::Error(error) => {
                    fetch_error = Some(error);
                    cursor_eof = true;
                    break;
                }
                // Keep reading: the rest of the batch is still on the wire.
                // Rows after the bad one are dropped, as after a server error.
                FetchOne::DecodeError(error) => {
                    decode_error.get_or_insert(error);
                    got += 1;
                }
                FetchOne::End => {
                    cursor_eof = true;
                    break;
                }
            }
        }

        // A decode error ends the cursor: the statement is closed as usual and
        // the connection stays usable.
        if decode_error.is_some() {
            fetch_error = decode_error;
            cursor_eof = true;
        }
        stmt_handle.cursor_eof = cursor_eof;
        stmt_handle.fetch_error = fetch_error;
        stmt_handle.prefetched.extend(rows);

        Ok(())
    }

    /// Reads a batch of a statement with blob columns: the rows are parsed first
    /// and the blobs resolved afterwards, once the batch is fully consumed.
    fn read_batch_deferring_blobs(
        &mut self,
        tr_handle: &mut TrHandle,
        stmt_handle: &mut StmtHandleData,
        count: u32,
    ) -> Result<(), FbError> {
        let version = self.version;
        let charset = self.charset.clone();
        let xsqlda = &stmt_handle.xsqlda;

        // Read the whole batch before touching any blob. Resolving a blob costs
        // its own round-trips, and starting one while later rows of this batch
        // are still unparsed would make the blob replies queue up behind them.
        let mut rows: Vec<Vec<ParsedColumn>> = Vec::new();
        let mut cursor_eof = false;
        let mut fetch_error = None;
        let mut decode_error: Option<FbError> = None;
        let mut got = 0u32;

        loop {
            let one = read_with(
                &mut self.socket,
                &mut self.buff,
                &mut self.pending,
                &mut self.lazy_count,
                |resp, lazy_count| {
                    parse_one_fetch_response(resp, lazy_count, xsqlda, version, &charset)
                },
            )?;

            match one {
                FetchOne::Row(cols) => {
                    if decode_error.is_none() {
                        rows.push(cols);
                    }
                    got += 1;
                    // Do NOT stop on got>=count: after the rows, the server always
                    // sends a terminating op_fetch_response (messages=0 = end of
                    // this batch, or status=100 = end of cursor). Let BatchEnd/End
                    // end the loop, so the terminator is consumed. Guard against a
                    // server sending more rows than requested (should not happen).
                    if got > count {
                        return Err("server sent more rows than requested in op_fetch".into());
                    }
                }
                // Server ended this op_fetch without exhausting the cursor.
                // Deliver what arrived; the next fetch() re-issues op_fetch.
                FetchOne::BatchEnd => break,
                FetchOne::Error(error) => {
                    fetch_error = Some(error);
                    cursor_eof = true;
                    break;
                }
                // Keep reading: the rest of the batch is still on the wire.
                // Rows after the bad one are dropped, as after a server error.
                FetchOne::DecodeError(error) => {
                    decode_error.get_or_insert(error);
                    got += 1;
                }
                FetchOne::End => {
                    cursor_eof = true;
                    break;
                }
            }
        }

        // A decode error ends the cursor: the statement is closed as usual and
        // the connection stays usable.
        if decode_error.is_some() {
            fetch_error = decode_error;
            cursor_eof = true;
        }
        stmt_handle.cursor_eof = cursor_eof;
        stmt_handle.fetch_error = fetch_error;

        // All blobs of the batch in a few pipelined round trips, instead of
        // open + get_segment… + close per blob.
        stmt_handle.prefetched.extend(self.resolve_blobs(
            tr_handle,
            rows,
            stmt_handle.blob_fetch,
        )?);

        Ok(())
    }

    /// Completes the blob columns of a batch of parsed rows.
    ///
    /// Serially a blob costs open + N×get_segment + close, each a round trip —
    /// on a remote link that dominated everything else (a metadata scan of a
    /// few thousand objects took minutes). Here the blobs of the whole batch
    /// are driven through a pipeline, `BLOB_OPEN_WINDOW` at a time:
    ///
    /// 1. every `op_open_blob` of the window goes out in one write, then the
    ///    responses are read back in order (1 round trip for 32 blobs);
    /// 2. one `op_get_segment` per open blob, again one write, responses in
    ///    order; blobs that did not reach EOF get a growing share of
    ///    `BLOB_SEGMENT_WINDOW` requests in the next round (1 round trip per
    ///    round, however many blobs it covers). Requests past EOF are safe:
    ///    the server answers them with a clean, empty EOF response;
    /// 3. `op_close_blob` is written for each handle but its response is left
    ///    pending (`lazy_count`): the server replies at once and
    ///    `skip_lazy_responses` consumes it ahead of the next real response,
    ///    so closes ride for free.
    ///
    /// Responses arrive strictly in request order, so a plain FIFO over the
    /// pipelined requests keeps the stream in sync. On a server error every
    /// outstanding response is still read, so the connection stays usable.
    fn resolve_blobs(
        &mut self,
        tr_handle: &mut TrHandle,
        rows: Vec<Vec<ParsedColumn>>,
        mode: BlobFetchMode,
    ) -> Result<Vec<Vec<Column>>, FbError> {
        /// A blob cell waiting for its data
        struct Pending {
            row: usize,
            col: usize,
            binary: bool,
            id: BlobId,
        }

        let mut pending: Vec<Pending> = Vec::new();
        let mut out: Vec<Vec<Column>> = Vec::with_capacity(rows.len());

        for (row, parsed) in rows.into_iter().enumerate() {
            let mut cols = Vec::with_capacity(parsed.len());
            for (col, pc) in parsed.into_iter().enumerate() {
                match pc {
                    ParsedColumn::Complete(c) => cols.push(c),
                    ParsedColumn::Blob {
                        binary,
                        subtype,
                        charset,
                        id,
                        col_name,
                    } => {
                        if mode == BlobFetchMode::Deferred {
                            cols.push(Column::with_scale(
                                col_name,
                                ibase::SQL_BLOB,
                                charset as i16,
                                SqlType::BlobRef(BlobReference::new(id.0, subtype, charset)),
                            ));
                            continue;
                        }
                        pending.push(Pending {
                            row,
                            col,
                            binary,
                            id,
                        });
                        // Placeholder, filled below.
                        cols.push(Column::new(col_name, ibase::SQL_BLOB, SqlType::Null));
                    }
                }
            }
            out.push(cols);
        }

        for window in pending.chunks(BLOB_OPEN_WINDOW) {
            // 1. Open every blob of the window in one round trip.
            let mut req = BytesMut::with_capacity(16 * window.len());
            for p in window {
                req.put(open_blob(tr_handle.0, p.id.0));
            }
            self.socket.write_all(&req)?;
            self.socket.flush()?;

            let mut first_err: Option<FbError> = None;
            let mut handles: Vec<Option<BlobHandle>> = Vec::with_capacity(window.len());
            for _ in window {
                match self.read_response() {
                    Ok(resp) => handles.push(Some(BlobHandle(resp.handle))),
                    Err(e) => {
                        handles.push(None);
                        first_err.get_or_insert(e);
                    }
                }
            }

            // 2. Segment rounds until every open blob reached EOF.
            let mut data: Vec<Vec<u8>> = vec![Vec::new(); window.len()];
            let mut eof: Vec<bool> = handles.iter().map(|h| h.is_none()).collect();
            // Requests per blob in the next round: 1 for an unknown blob,
            // doubled (up to the window) each time a blob consumes its whole
            // share without hitting EOF — big blobs stream many segments per
            // round trip, small blobs cost no over-reads.
            let mut share: Vec<usize> = vec![1; window.len()];

            loop {
                let mut plan: Vec<usize> = Vec::new(); // blob index per request, in order
                let mut budget = BLOB_SEGMENT_WINDOW;
                for (i, &done) in eof.iter().enumerate() {
                    if done || budget == 0 {
                        continue;
                    }
                    let n = share[i].min(budget);
                    plan.extend(std::iter::repeat(i).take(n));
                    budget -= n;
                }
                if plan.is_empty() {
                    break;
                }

                let mut req = BytesMut::with_capacity(16 * plan.len());
                for &i in &plan {
                    let handle = handles[i].expect("planned segment for an unopened blob");
                    req.put(get_segment(handle.0, BLOB_SEGMENT_BUFFER));
                }
                self.socket.write_all(&req)?;
                self.socket.flush()?;

                let mut got: Vec<usize> = vec![0; window.len()];
                for &i in &plan {
                    match self.read_response() {
                        Ok(resp) => {
                            if eof[i] {
                                // Over-read past EOF: clean empty response, nothing to keep.
                                continue;
                            }
                            // handle == 2 (isc_segstr_eof): no more data after this.
                            let end = resp.handle == 2;
                            match unframe_segments(resp.data) {
                                Ok(segment) => data[i].extend_from_slice(&segment),
                                Err(e) => {
                                    eof[i] = true;
                                    first_err.get_or_insert(e);
                                    continue;
                                }
                            }
                            if end {
                                eof[i] = true;
                            } else {
                                got[i] += 1;
                            }
                        }
                        Err(e) => {
                            eof[i] = true;
                            first_err.get_or_insert(e);
                        }
                    }
                }

                for i in 0..window.len() {
                    if !eof[i] && got[i] >= share[i] {
                        share[i] = (share[i] * 2).min(BLOB_SEGMENT_WINDOW);
                    }
                }
            }

            // 3. Close the handles; the responses are consumed lazily.
            for handle in handles.iter().flatten() {
                self.close_blob_lazy(*handle)?;
            }

            if let Some(e) = first_err {
                return Err(e);
            }

            for (k, p) in window.iter().enumerate() {
                let bytes = std::mem::take(&mut data[k]);
                out[p.row][p.col].value = if p.binary {
                    SqlType::Binary(bytes)
                } else {
                    SqlType::Text(self.charset.decode(bytes)?)
                };
            }
        }

        Ok(out)
    }

    /// Streaming fetch that decodes each row straight into a reusable
    /// `Vec<RawValue>` (text borrows the read buffer; no `Vec<Column>`, no
    /// per-text `String`) and hands it to `visit`. Requires a blob-free statement
    /// and a cursor with no rows buffered by [`Self::fetch`].
    pub fn stream_raw<V>(
        &mut self,
        stmt_handle: &mut StmtHandleData,
        mut visit: V,
    ) -> Result<(), FbError>
    where
        V: FnMut(&[RawValue]) -> Result<(), FbError>,
    {
        if stmt_handle
            .xsqlda
            .iter()
            .any(|column| (column.sqltype as u32 & !1) == ibase::SQL_ARRAY)
        {
            return Err("Raw streaming does not support ARRAY columns".into());
        }

        if stmt_handle.has_blob {
            return Err("stream_raw requires a statement with no blob columns".into());
        }
        if !stmt_handle.prefetched.is_empty() {
            return Err("stream_raw cannot resume a cursor with rows buffered by fetch".into());
        }

        if let Some(error) = stmt_handle.fetch_error.take() {
            return Err(error);
        }

        let count = fetch_batch_size();
        let mut row = Vec::new();
        let mut empty_batches = 0u32;

        while !stmt_handle.cursor_eof {
            let delivered = self.fetch_batch_raw(stmt_handle, count, &mut row, &mut visit)?;

            // Same safety net as `fetch`: a well-behaved server never sends empty
            // batches without exhausting the cursor.
            if delivered == 0 {
                empty_batches += 1;
                if empty_batches > 1000 {
                    return Err("stream_raw: too many empty batches without end of cursor".into());
                }
            } else {
                empty_batches = 0;
            }
        }

        Ok(())
    }

    /// One op_fetch of up to `count` rows, decoded into `row` and delivered to
    /// `visit` as they are parsed. Returns how many rows were delivered.
    fn fetch_batch_raw<V>(
        &mut self,
        stmt_handle: &mut StmtHandleData,
        count: u32,
        row: &mut Vec<RawValue>,
        visit: &mut V,
    ) -> Result<u32, FbError>
    where
        V: FnMut(&[RawValue]) -> Result<(), FbError>,
    {
        self.socket
            .write_all(&fetch(stmt_handle.handle.0, &stmt_handle.blr, count))?;
        self.socket.flush()?;

        let version = self.version;
        let xsqlda = &stmt_handle.xsqlda;
        let mut cursor_eof = false;
        let mut got = 0u32;

        loop {
            let framed = read_with(
                &mut self.socket,
                &mut self.buff,
                &mut self.pending,
                &mut self.lazy_count,
                |resp, lazy_count| {
                    parse_one_fetch_response_raw(resp, lazy_count, xsqlda, version, row)
                },
            )?;

            match framed {
                // `row` borrows the read buffer, so it has to be consumed before
                // the next response is read.
                Framed::Row => {
                    visit(row)?;
                    got += 1;
                    if got > count {
                        return Err("server sent more rows than requested in op_fetch".into());
                    }
                }
                Framed::Error(error) => {
                    stmt_handle.cursor_eof = true;
                    return Err(error);
                }
                Framed::BatchEnd => break,
                Framed::End => {
                    cursor_eof = true;
                    break;
                }
            }
        }

        stmt_handle.cursor_eof = cursor_eof;

        Ok(got)
    }

    /// Create a new blob, returning the blob handle and id
    pub fn create_blob(
        &mut self,
        tr_handle: &mut TrHandle,
    ) -> Result<(BlobHandle, BlobId), FbError> {
        self.socket.write_all(&create_blob(tr_handle.0))?;
        self.socket.flush()?;

        let resp = self.read_response()?;

        Ok((BlobHandle(resp.handle), BlobId(resp.object_id)))
    }

    /// Put blob segments
    pub fn put_segments(&mut self, blob_handle: BlobHandle, data: &[u8]) -> Result<(), FbError> {
        for segment in data.chunks(crate::blr::MAX_DATA_LENGTH) {
            self.socket
                .write_all(&put_segment(blob_handle.0, segment))?;
            self.socket.flush()?;

            self.read_response()?;
        }

        Ok(())
    }

    /// Open a blob, returning the blob handle.
    ///
    /// Single-blob reference path; batches go through `resolve_blobs`.
    #[allow(dead_code)]
    pub fn open_blob(
        &mut self,
        tr_handle: &mut TrHandle,
        blob_id: BlobId,
    ) -> Result<BlobHandle, FbError> {
        self.socket.write_all(&open_blob(tr_handle.0, blob_id.0))?;
        self.socket.flush()?;

        let resp = self.read_response()?;

        Ok(BlobHandle(resp.handle))
    }

    fn open_blob_with_bpb(
        &mut self,
        tr: &mut TrHandle,
        id: BlobId,
        bpb: &[u8],
    ) -> Result<BlobHandle, FbError> {
        self.socket
            .write_all(&open_blob_with_bpb(tr.0, id.0, bpb))?;
        self.socket.flush()?;
        Ok(BlobHandle(self.read_response()?.handle))
    }

    /// Get a blob segment, returns the bytes and true if there is more data.
    /// Requests the protocol-maximum 64 KiB per round trip.
    ///
    /// Single-blob reference path; batches go through `resolve_blobs`.
    #[allow(dead_code)]
    pub fn get_segment(&mut self, blob_handle: BlobHandle) -> Result<(Bytes, bool), FbError> {
        self.socket
            .write_all(&get_segment(blob_handle.0, BLOB_SEGMENT_BUFFER))?;
        self.socket.flush()?;

        let resp = self.read_response()?;
        let blob_data = unframe_segments(resp.data)?;

        Ok((blob_data, resp.handle == 2))
    }

    /// Closes a blob handle
    pub fn close_blob(&mut self, blob_handle: BlobHandle) -> Result<(), FbError> {
        self.socket.write_all(&close_blob(blob_handle.0))?;
        self.socket.flush()?;

        self.read_response()?;

        Ok(())
    }

    /// Closes a blob handle without waiting for the answer. The server sends
    /// the op_response for a close immediately (`end_blob` never defers it),
    /// so it is consumed as a lazy response ahead of the next read — same
    /// mechanism as `free_statement`.
    fn close_blob_lazy(&mut self, blob_handle: BlobHandle) -> Result<(), FbError> {
        self.socket.write_all(&close_blob(blob_handle.0))?;
        self.lazy_count += 1;

        Ok(())
    }

    /// Read a server response
    fn read_response(&mut self) -> Result<Response, FbError> {
        read_response(
            &mut self.socket,
            &mut self.buff,
            &mut self.pending,
            &mut self.lazy_count,
        )
    }
}

/// Reads from `socket` until `parse` succeeds against the accumulated bytes,
/// then keeps the unconsumed tail in `pending` for the next call.
///
/// This is the only correct way to read a Firebird response: the protocol has no
/// packet framing, so a response is complete exactly when it parses. A single
/// read() may return a partial response — the parse then underflows and we read
/// more instead of handing a truncated buffer to the caller — or several
/// responses at once, in which case the surplus stays in `pending` rather than
/// being dropped and leaving the stream misaligned.
///
/// `parse` may consume from `lazy_count`; a failed attempt is rolled back so the
/// retry starts from the same state.
fn read_with<T>(
    socket: &mut impl Read,
    buff: &mut [u8],
    pending: &mut Bytes,
    lazy_count: &mut u32,
    mut parse: impl FnMut(&mut Bytes, &mut u32) -> Result<T, FbError>,
) -> Result<T, FbError> {
    loop {
        // O(1): Bytes shares the underlying allocation
        let mut view = pending.clone();
        let saved_lazy = *lazy_count;

        match parse(&mut view, lazy_count) {
            Ok(parsed) => {
                // Commit: `view` is what the parse did not consume.
                *pending = view;
                return Ok(parsed);
            }

            Err(e) if is_incomplete(&e) => {
                // Undo the partial consumption and wait for the rest.
                *lazy_count = saved_lazy;

                let len = socket.read(buff)?;
                if len == 0 {
                    return Err("Connection closed by the server".into());
                }

                let mut next = BytesMut::with_capacity(pending.len() + len);
                next.put_slice(pending);
                next.put_slice(&buff[..len]);
                *pending = next.freeze();
            }

            // A server-reported error is a fully parsed response, so commit it:
            // leaving its bytes in `pending` would make the next operation parse
            // them again.
            Err(e) => {
                *pending = view;
                return Err(e);
            }
        }
    }
}

fn integer_slice_request(
    operation: WireOp,
    transaction: u32,
    id: ArrayId,
    slice: &IntegerArraySlice,
    values: &[i32],
) -> BytesMut {
    let mut packet = BytesMut::new();
    packet.put_u32(operation as u32);
    packet.put_u32(transaction);
    packet.put_u64(id.as_u64());
    packet.put_i32(slice.byte_len());
    packet.put_wire_bytes(slice.sdl());
    packet.put_u32(0); // No SDL parameters; bounds are encoded in the SDL.
    packet.put_u32((values.len() * size_of::<i32>()) as u32);
    for &value in values {
        packet.put_i32(value);
    }
    packet
}

fn parse_integer_slice_response(
    resp: &mut Bytes,
    lazy: &mut u32,
    slice: &IntegerArraySlice,
) -> Result<Vec<i32>, FbError> {
    let operation = skip_lazy_responses(resp, lazy)?;
    if operation == WireOp::Response as u32 {
        parse_response(resp)?;
        return Err("Firebird returned no INTEGER array slice".into());
    }
    if operation != WireOp::Slice as u32 {
        return err_conn_rejected(operation);
    }
    let reported = resp.get_i32()?;
    let encoded = resp.get_i32()?;
    if reported != encoded
        || !(0..=slice.byte_len()).contains(&encoded)
        || encoded % size_of::<i32>() as i32 != 0
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "Invalid Firebird INTEGER array slice length",
        )
        .into());
    }
    if resp.len() < encoded as usize {
        return err_invalid_response();
    }
    // The server sends only the stored prefix of a sparse slice. Firebird
    // scalar subscripts return zero for the remaining INTEGER elements.
    let count = encoded as usize / size_of::<i32>();
    let mut values = vec![0; slice.count()];
    for value in &mut values[..count] {
        *value = resp.get_i32()?;
    }
    Ok(values)
}

fn parse_execute2_response(
    resp: &mut Bytes,
    lazy_count: &mut u32,
    xsqlda: &[XSqlVar],
    version: ProtocolVersion,
    charset: &Charset,
) -> Result<Vec<ParsedColumn>, FbError> {
    // Collected per attempt: read_with retries from the start on incomplete data.
    let mut inline = Vec::new();
    let op_code = skip_lazy_responses(resp, lazy_count)?;
    let op_code = read_inline_blobs(resp, op_code, &mut inline)?;
    if op_code == WireOp::Response as u32 {
        parse_response(resp)?;
    }
    if op_code != WireOp::SqlResponse as u32 {
        return err_conn_rejected(op_code);
    }
    // op_execute2 sends zero output messages on failure (and for a void
    // procedure). Its following op_response owns the actual SQL status.
    let mut header = resp.clone();
    let (parsed_cols, decode_error) = if header.get_u32()? == 0 {
        *resp = header;
        (Vec::new(), None)
    } else {
        parse_sql_response_checked(resp, xsqlda, version, charset, &inline)?
    };
    // SQL output is followed by a complete op_response, including its opcode.
    let final_op = next_op_code(resp)?;
    if final_op != WireOp::Response as u32 {
        return err_conn_rejected(final_op);
    }
    parse_response(resp)?;
    // Reported only now, with the op_response consumed and the wire in sync.
    if let Some(error) = decode_error {
        return Err(error);
    }
    Ok(parsed_cols)
}

/// Reads the next op code, skipping `op_dummy` keepalives.
fn next_op_code(resp: &mut Bytes) -> Result<u32, FbError> {
    loop {
        let op_code = resp.get_u32()?;

        if op_code != WireOp::Dummy as u32 {
            return Ok(op_code);
        }
    }
}

/// Consumes the `op_inline_blob` packets (protocol 19+) the server sends ahead
/// of a row, collecting them into `inline`, and returns the op code of the
/// packet that follows them. `op_code` is the code already read; it is handed
/// back untouched when it is not an inline blob.
fn read_inline_blobs(
    resp: &mut Bytes,
    mut op_code: u32,
    inline: &mut Vec<InlineBlob>,
) -> Result<u32, FbError> {
    while op_code == WireOp::InlineBlob as u32 {
        // `None`: the server's buffer does not match its info, so the blob is
        // read through open/get_segment instead (FirebirdSQL/firebird#9234).
        inline.extend(parse_inline_blob(resp)?);
        op_code = next_op_code(resp)?;
    }

    Ok(op_code)
}

/// Consumes the lazy responses pending before the response we actually want.
fn skip_lazy_responses(resp: &mut Bytes, lazy_count: &mut u32) -> Result<u32, FbError> {
    let mut op_code = next_op_code(resp)?;

    while *lazy_count > 0 {
        if op_code != WireOp::Response as u32 {
            return err_conn_rejected(op_code);
        }
        *lazy_count -= 1;
        parse_response(resp)?;

        op_code = next_op_code(resp)?;
    }

    Ok(op_code)
}

/// Parses ONE op_fetch_response. Blob columns are returned unresolved — see
/// `fetch_batch`.
fn parse_one_fetch_response(
    resp: &mut Bytes,
    lazy_count: &mut u32,
    xsqlda: &[XSqlVar],
    version: ProtocolVersion,
    charset: &Charset,
) -> Result<FetchOne<Vec<ParsedColumn>>, FbError> {
    // Blobs the server inlined ahead of this row (protocol 19+). Fresh per
    // attempt: `read_with` re-runs the parse from the start of the buffer
    // when the response turns out incomplete.
    let mut inline = Vec::new();

    match frame_fetch_response(resp, lazy_count, &mut inline)? {
        Framed::End => return Ok(FetchOne::End),
        Framed::Error(error) => return Ok(FetchOne::Error(error)),
        Framed::BatchEnd => return Ok(FetchOne::BatchEnd),
        Framed::Row => {}
    }

    // Delegate to the crate parser (re-reads status+messages+data).
    match parse_fetch_response_checked(resp, xsqlda, version, charset, &inline)? {
        Some((_, Some(error))) => Ok(FetchOne::DecodeError(error)),
        Some((parsed, None)) => Ok(FetchOne::Row(parsed)),
        None => Ok(FetchOne::End),
    }
}

/// Same as [`parse_one_fetch_response`], for a statement with no blob columns:
/// the row is decoded straight into `Vec<Column>`.
fn parse_one_fetch_response_columns(
    resp: &mut Bytes,
    lazy_count: &mut u32,
    xsqlda: &[XSqlVar],
    version: ProtocolVersion,
    charset: &Charset,
) -> Result<FetchOne<Vec<Column>>, FbError> {
    // Blob-free statement: the server never inlines anything for it.
    match frame_fetch_response(resp, lazy_count, &mut Vec::new())? {
        Framed::End => return Ok(FetchOne::End),
        Framed::Error(error) => return Ok(FetchOne::Error(error)),
        Framed::BatchEnd => return Ok(FetchOne::BatchEnd),
        Framed::Row => {}
    }

    match parse_fetch_response_columns_checked(resp, xsqlda, version, charset)? {
        Some((_, Some(error))) => Ok(FetchOne::DecodeError(error)),
        Some((cols, None)) => Ok(FetchOne::Row(cols)),
        None => Ok(FetchOne::End),
    }
}

/// Same as [`parse_one_fetch_response`], decoding the row into `out` as
/// [`RawValue`] instead of building a `Vec<Column>`.
fn parse_one_fetch_response_raw(
    resp: &mut Bytes,
    lazy_count: &mut u32,
    xsqlda: &[XSqlVar],
    version: ProtocolVersion,
    out: &mut Vec<RawValue>,
) -> Result<Framed, FbError> {
    // Blob-free statement: the server never inlines anything for it.
    match frame_fetch_response(resp, lazy_count, &mut Vec::new())? {
        Framed::End => Ok(Framed::End),
        Framed::Error(error) => Ok(Framed::Error(error)),
        Framed::BatchEnd => Ok(Framed::BatchEnd),
        Framed::Row => {
            if parse_fetch_response_raw(resp, xsqlda, version, out)? {
                Ok(Framed::Row)
            } else {
                Ok(Framed::End)
            }
        }
    }
}

/// Frames ONE op_fetch_response: consumes the response when it carries no row,
/// and leaves `resp` at the start of the body when it does, so the caller can
/// decode the row the way it needs.
fn frame_fetch_response(
    resp: &mut Bytes,
    lazy_count: &mut u32,
    inline: &mut Vec<InlineBlob>,
) -> Result<Framed, FbError> {
    let op_code = skip_lazy_responses(resp, lazy_count)?;
    let op_code = read_inline_blobs(resp, op_code, inline)?;

    if op_code == WireOp::Response as u32 {
        // Error reported by the server
        if let Err(error) = parse_response(resp) {
            return match error {
                error @ FbError::Sql { .. } => Ok(Framed::Error(error)),
                error => Err(error),
            };
        }
    }

    if op_code != WireOp::FetchResponse as u32 {
        return Err(format!("unexpected op_code in fetch (op {})", op_code).into());
    }

    // Body: [status: u32][messages: u32][null_map][columns...]. Peek both
    // without consuming, to tell end-of-cursor (status=100), end-of-batch
    // (messages=0) and a row (messages=1) apart before delegating.
    if resp.remaining() < 8 {
        return err_invalid_response();
    }
    let (status, messages) = {
        let mut peek = resp.clone();
        (peek.get_u32()?, peek.get_u32()?)
    };

    if status == 100 {
        // End of cursor. Consume status AND messages: the server always sends
        // both, but parse_fetch_response stops after the status, which used to
        // leave four bytes in the stream for the next operation to read as its
        // op code (op 0 -> "Connection rejected with code 0").
        resp.advance(8)?;
        return Ok(Framed::End);
    }

    if messages == 0 {
        // End of this batch with no row.
        resp.advance(8)?;
        return Ok(Framed::BatchEnd);
    }

    Ok(Framed::Row)
}

/// Read a server response
fn read_response(
    socket: &mut impl Read,
    buff: &mut [u8],
    pending: &mut Bytes,
    lazy_count: &mut u32,
) -> Result<Response, FbError> {
    read_with(socket, buff, pending, lazy_count, |resp, lazy_count| {
        let op_code = skip_lazy_responses(resp, lazy_count)?;

        if op_code != WireOp::Response as u32 {
            return err_conn_rejected(op_code);
        }

        parse_response(resp)
    })
}

pub(crate) fn srp_verifier<D>(
    srp: SrpClient<D>,
    user: &str,
    pass: &str,
    data: &SrpAuthData,
) -> Result<SrpClientVerifier<D>, FbError>
where
    D: digest::Digest,
{
    // Generate a private key with the salt received from the server
    let private_key = srp_private_key::<sha1::Sha1>(user.as_bytes(), pass.as_bytes(), &data.salt);

    // Generate a verified with the private key above and the server public key received
    let verifier = srp
        .process_reply(user.as_bytes(), &data.salt, &private_key, &data.pub_key)
        .map_err(|e| FbError::from(format!("Srp error: {}", e)))?;

    // Generate a proof to send to the server so it can verify the password
    Ok(verifier)
}

/// Performs the srp authentication with the server, returning the encrypted stream
fn srp_auth<D>(
    mut socket: FbStream,
    buff: &mut [u8],
    pending: &mut Bytes,
    srp: SrpClient<D>,
    plugin: AuthPluginType,
    user: &str,
    pass: &str,
    data: &SrpAuthData,
) -> Result<FbStream, FbError>
where
    D: digest::Digest,
{
    let verifier = srp_verifier(srp, user, pass, data)?;

    // Generate a proof to send to the server so it can verify the password
    let proof = hex::encode(verifier.get_proof());

    // Send proof data
    socket.write_all(&cont_auth(
        proof.as_bytes(),
        plugin,
        AuthPluginType::plugin_list(),
        &[],
    ))?;
    socket.flush()?;

    let resp = read_response(&mut socket, buff, pending, &mut 0)?;

    // Enable wire encryption, with the strongest plugin the server offers
    let (plugin, read_cipher, write_cipher) = choose_wire_cipher(&resp.data, &verifier.get_key())?;
    socket.write_all(&crypt(plugin, "Symmetric"))?;
    socket.flush()?;

    socket = FbStream::Encrypted(CryptStream::new_directional(
        match socket {
            FbStream::Plain(s, _) => s,
            _ => unreachable!("Stream was already encrypted!"),
        },
        read_cipher,
        write_cipher,
        buff.len(),
    ));

    read_response(&mut socket, buff, pending, &mut 0)?;

    Ok(socket)
}

/// Derive directional keys for Firebird 6 asymmetric wire encryption
/// (`InternalCryptKey::makeAsymmetric(false)` in `src/remote/remote.cpp`):
/// returns `(decrypt_key, encrypt_key)` = `(SHA256("ClientDirection" || key),
/// SHA256("ServerDirection" || key))`.
fn asymmetric_client_keys(session_key: &[u8]) -> ([u8; 32], [u8; 32]) {
    use sha2::{Digest, Sha256};

    let derive = |salt: &[u8]| -> [u8; 32] {
        let mut hasher = Sha256::new();
        hasher.update(salt);
        hasher.update(session_key);
        hasher.finalize().into()
    };

    (derive(b"ClientDirection"), derive(b"ServerDirection"))
}

/// Picks the wire crypt plugin from the server's answer to `op_cont_auth`,
/// returning `(plugin_name, read_cipher, write_cipher)`.
///
/// `keys` is a list of `[tag: u8][len: u8][value]` items: tag 1 lists the
/// plugins the server accepts (space separated), tag 3 carries
/// plugin-specific data as `name\0data` (the IV of the ChaCha plugins), and
/// tag 4 (`TAG_ASYMMETRIC`, Firebird 6+) signals directional keys.
/// The order follows fbclient's default `WireCryptPlugin`: ChaCha64, ChaCha,
/// Arc4. An older server that sends no list is answered with Arc4, as before.
fn choose_wire_cipher(
    keys: &[u8],
    session_key: &[u8],
) -> Result<(&'static str, WireCipher, WireCipher), FbError> {
    let mut known: Option<Vec<&[u8]>> = None;
    let mut specific: Vec<(&[u8], &[u8])> = Vec::new();
    let mut asymmetric = false;

    let mut rest = keys;
    while rest.len() >= 2 {
        let (tag, len) = (rest[0], rest[1] as usize);
        if rest.len() < 2 + len {
            break;
        }
        let value = &rest[2..2 + len];
        rest = &rest[2 + len..];
        match tag {
            1 => known = Some(value.split(|&b| b == b' ').collect()),
            3 => {
                if let Some(nul) = value.iter().position(|&b| b == 0) {
                    specific.push((&value[..nul], &value[nul + 1..]));
                }
            }
            4 => asymmetric = true,
            _ => {}
        }
    }

    let offered = |name: &str| match &known {
        Some(list) => list.iter().any(|p| *p == name.as_bytes()),
        None => name == "Arc4",
    };
    let iv = |name: &str| {
        specific
            .iter()
            .find(|(n, _)| *n == name.as_bytes())
            .map(|(_, data)| *data)
    };

    let asymm_keys = asymmetric.then(|| asymmetric_client_keys(session_key));
    let (read_key, write_key): (&[u8], &[u8]) = match &asymm_keys {
        Some((read_k, write_k)) => (read_k.as_slice(), write_k.as_slice()),
        None => (session_key, session_key),
    };

    for (name, iv_len) in [("ChaCha64", 8), ("ChaCha", 16), ("ChaCha", 12)] {
        if offered(name) {
            if let Some(iv) = iv(name).filter(|iv| iv.len() >= iv_len) {
                let read_cipher = ChaCha::for_session(read_key, &iv[..iv_len])?;
                let write_cipher = ChaCha::for_session(write_key, &iv[..iv_len])?;
                return Ok((
                    name,
                    WireCipher::ChaCha(read_cipher),
                    WireCipher::ChaCha(write_cipher),
                ));
            }
        }
    }
    if offered("Arc4") {
        return Ok((
            "Arc4",
            WireCipher::Arc4(Arc4::new(read_key)),
            WireCipher::Arc4(Arc4::new(write_key)),
        ));
    }

    Err(format!(
        "No supported wire crypt plugin offered by the server ({})",
        known
            .map(|l| l
                .iter()
                .map(|p| String::from_utf8_lossy(p).into_owned())
                .collect::<Vec<_>>()
                .join(", "))
            .unwrap_or_default()
    )
    .into())
}

#[test]
fn test_choose_wire_cipher() {
    let item = |tag: u8, value: &[u8]| {
        let mut v = vec![tag, value.len() as u8];
        v.extend_from_slice(value);
        v
    };
    let key = b"session key";

    // Firebird 4+ default: ChaCha64 wins, with its 8-byte IV
    let mut keys = item(0, b"Symmetric");
    keys.extend(item(1, b"ChaCha64 ChaCha Arc4"));
    keys.extend(item(3, b"ChaCha64\0\x01\x02\x03\x04\x05\x06\x07\x08"));
    keys.extend(item(3, b"ChaCha\0abcdefghijkl"));
    assert_eq!(choose_wire_cipher(&keys, key).unwrap().0, "ChaCha64");

    // Only ChaCha with a 12-byte IV
    let mut keys = item(1, b"ChaCha");
    keys.extend(item(3, b"ChaCha\0abcdefghijkl"));
    assert_eq!(choose_wire_cipher(&keys, key).unwrap().0, "ChaCha");

    // The 16-byte form appends a big-endian block counter to the nonce.
    // Starting at block one must give the second block of the same stream.
    let mut keys = item(1, b"ChaCha Arc4");
    keys.extend(item(3, b"ChaCha\0abcdefghijkl\x00\x00\x00\x01"));
    let (_, WireCipher::ChaCha(mut cipher), _) = choose_wire_cipher(&keys, key).unwrap() else {
        panic!("expected ChaCha");
    };
    let mut actual = [0; 64];
    cipher.process(&[0; 64], &mut actual);
    let mut expected = [0; 128];
    ChaCha::for_session(key, b"abcdefghijkl")
        .unwrap()
        .process(&[0; 128], &mut expected);
    assert_eq!(actual, expected[64..]);

    // ChaCha listed without its IV falls back to Arc4
    let keys = item(1, b"ChaCha Arc4");
    assert_eq!(choose_wire_cipher(&keys, key).unwrap().0, "Arc4");

    // Firebird 3: no list at all
    assert_eq!(choose_wire_cipher(&[], key).unwrap().0, "Arc4");

    // Nothing we can speak
    assert!(choose_wire_cipher(&item(1, b"Custom"), key).is_err());

    // Firebird 6 TAG_ASYMMETRIC (tag 4): read uses SHA256("ClientDirection" || key),
    // write uses SHA256("ServerDirection" || key), producing distinct streams.
    let iv = b"\x01\x02\x03\x04\x05\x06\x07\x08";
    let mut asymm = item(0, b"Symmetric");
    asymm.extend(item(1, b"ChaCha64 Arc4"));
    asymm.extend(item(4, &1u32.to_le_bytes()));
    let mut iv_data = b"ChaCha64\0".to_vec();
    iv_data.extend_from_slice(iv);
    asymm.extend(item(3, &iv_data));

    let (plugin, WireCipher::ChaCha(mut read_c), WireCipher::ChaCha(mut write_c)) =
        choose_wire_cipher(&asymm, key).unwrap()
    else {
        panic!("expected ChaCha64");
    };
    assert_eq!(plugin, "ChaCha64");

    let (expected_read_key, expected_write_key) = asymmetric_client_keys(key);
    assert_ne!(expected_read_key, expected_write_key);

    let mut read_out = [0u8; 32];
    let mut write_out = [0u8; 32];
    read_c.process(&[0; 32], &mut read_out);
    write_c.process(&[0; 32], &mut write_out);
    assert_ne!(read_out, write_out);

    // Server encrypts with ClientDirection (client reads) and decrypts with ServerDirection (client writes).
    let mut server_encrypt = ChaCha::for_session(&expected_read_key, iv).unwrap();
    let mut server_decrypt = ChaCha::for_session(&expected_write_key, iv).unwrap();
    let mut from_server = [0u8; 32];
    let mut to_server = [0u8; 32];
    server_encrypt.process(&[0; 32], &mut from_server);
    server_decrypt.process(&[0; 32], &mut to_server);
    assert_eq!(read_out, from_server);
    assert_eq!(write_out, to_server);
}

/// Normalizes the username to uppercase, unless it is encased by `"`
fn normalize_user(user: &str) -> String {
    if user.starts_with("\"") && user.ends_with("\"") {
        user.trim_matches('"').to_string()
    } else {
        user.to_uppercase()
    }
}

#[test]
fn test_normalize_user() {
    assert_eq!(normalize_user("Testuser"), "TESTUSER");
    assert_eq!(normalize_user("testuser"), "TESTUSER");
    assert_eq!(normalize_user("\"Testuser\""), "Testuser");
}

#[derive(Debug, Clone, Copy)]
/// A database handle
pub struct DbHandle(u32);

#[derive(Debug, Clone, Copy)]
/// A transaction handle
pub struct TrHandle(pub(crate) u32);

#[derive(Debug, Clone, Copy)]
/// A service manager attachment handle
pub struct SvcHandle(u32);

#[derive(Debug, Clone, Copy, Eq, PartialEq, Hash)]
/// A statement handle
pub struct StmtHandle(u32);

#[derive(Debug, Clone, Copy)]
/// A blob handle
pub struct BlobHandle(u32);

#[derive(Debug, Clone, Copy)]
/// A blob Identificator
pub struct BlobId(pub(crate) u64);

/// Firebird tcp stream, may be encrypted
enum FbStream {
    /// Plaintext stream
    Plain(TcpStream, Arc<Mutex<()>>),

    /// Encrypted stream (Arc4 or ChaCha)
    Encrypted(CryptStream<TcpStream>),
}

impl FbStream {
    fn plain(socket: TcpStream) -> Self {
        Self::Plain(socket, Arc::new(Mutex::new(())))
    }

    fn set_io_timeout(&self, timeout: Option<Duration>) -> std::io::Result<()> {
        // On Windows a timeout set on a duplicate handle may not bound
        // a blocking read on the original. Configure the stream doing I/O.
        let socket = match self {
            Self::Plain(socket, _) => socket,
            Self::Encrypted(stream) => stream.socket(),
        };
        socket.set_read_timeout(timeout)?;
        socket.set_write_timeout(timeout)
    }

    /// Address of the server this stream is connected to
    fn peer_addr(&self) -> std::io::Result<SocketAddr> {
        match self {
            FbStream::Plain(s, _) => s.peer_addr(),
            FbStream::Encrypted(s) => s.peer_addr(),
        }
    }
}

/// How long opening the socket may take before the server counts as
/// unreachable. The system's own limit is a minute or more.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// Open the socket to `host:port`, trying each address it resolves to, each
/// bounded by [`CONNECT_TIMEOUT`], with keep-alive tuned (see [`keep_alive`]).
fn connect_tcp(host: &str, port: u16) -> Result<TcpStream, FbError> {
    let mut last = None;
    for addr in (host, port).to_socket_addrs()? {
        match TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) {
            Ok(socket) => {
                keep_alive(&socket);
                return Ok(socket);
            }
            Err(e) => last = Some(e),
        }
    }
    Err(last
        .unwrap_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("{host} resolves to no address"),
            )
        })
        .into())
}

/// Probe an idle connection after 30 s, every 10 s, three times: a server
/// that vanished without closing the socket (a dropped VPN, an expired NAT
/// entry, a host that went to sleep) is noticed within about a minute while
/// waiting on a long query, instead of after the system's two hours. A live
/// server answers the probes from its TCP stack, so a long query is not cut.
/// Best effort, like Firebird's own `setKeepAlive`.
fn keep_alive(socket: &TcpStream) {
    let ka = socket2::TcpKeepalive::new()
        .with_time(Duration::from_secs(30))
        .with_interval(Duration::from_secs(10));
    #[cfg(not(any(target_os = "openbsd", target_os = "redox", target_os = "solaris")))]
    let ka = ka.with_retries(3);
    let _ = socket2::SockRef::from(socket).set_tcp_keepalive(&ka);
}

impl Read for FbStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            FbStream::Plain(s, _) => s.read(buf),
            FbStream::Encrypted(s) => s.read(buf),
        }
    }
}

impl Write for FbStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            FbStream::Plain(s, _) => s.write(buf),
            FbStream::Encrypted(s) => s.write(buf),
        }
    }

    fn write_all(&mut self, buf: &[u8]) -> std::io::Result<()> {
        match self {
            FbStream::Plain(socket, gate) => {
                let _guard = gate
                    .lock()
                    .map_err(|_| std::io::Error::other("Wire writer lock is unavailable"))?;
                socket.write_all(buf)
            }
            FbStream::Encrypted(socket) => socket.write_all(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            FbStream::Plain(s, _) => s.flush(),
            FbStream::Encrypted(s) => s.flush(),
        }
    }
}

#[cfg(test)]
mod read_tests {
    use super::*;
    use rsfbclient_core::charset::UTF_8;

    /// A `Read` that hands out at most `chunk` bytes at a time — what a response
    /// split across TCP segments looks like to the client.
    struct Chunked {
        data: Vec<u8>,
        pos: usize,
        chunk: usize,
    }

    impl Read for Chunked {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = self.chunk.min(buf.len()).min(self.data.len() - self.pos);
            buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }
    }

    /// One op_response: handle, object_id, empty data, empty status vector.
    fn op_response(handle: u32) -> Vec<u8> {
        let mut b = BytesMut::new();
        b.put_u32(WireOp::Response as u32);
        b.put_u32(handle);
        b.put_u64(0); // object_id
        b.put_wire_bytes(&[]); // data
        b.put_u32(ibase::isc_arg_end); // status vector
        b.to_vec()
    }

    fn read_one(data: Vec<u8>, chunk: usize) -> (Result<Response, FbError>, Bytes) {
        let mut socket = Chunked {
            data,
            pos: 0,
            chunk,
        };
        let mut buff = vec![0u8; 2048];
        let mut pending = Bytes::new();

        let resp = read_response(&mut socket, &mut buff, &mut pending, &mut 0);
        (resp, pending)
    }

    #[test]
    fn execute2_zero_output_consumes_server_error_and_preserves_next_packet() {
        check_zero_output_response(true);
    }

    #[test]
    fn execute2_zero_output_success_preserves_next_packet() {
        check_zero_output_response(false);
    }

    fn check_zero_output_response(failed: bool) {
        let mut packet = BytesMut::new();
        packet.put_u32(WireOp::SqlResponse as u32);
        packet.put_u32(0);
        let mut response = op_response(0);
        if failed {
            response.truncate(response.len() - 4);
            let mut status = BytesMut::new();
            status.put_u32(ibase::isc_arg_gds);
            status.put_u32(335544321);
            status.put_u32(ibase::isc_arg_sql_state);
            status.put_wire_bytes(b"22012");
            status.put_u32(ibase::isc_arg_end);
            response.extend_from_slice(&status);
        }
        packet.extend_from_slice(&response);
        packet.extend_from_slice(&op_response(123));
        let packet = packet.to_vec();
        for chunk in [1, 2, 3, 7, packet.len()] {
            let mut socket = Chunked {
                data: packet.clone(),
                pos: 0,
                chunk,
            };
            let mut buffer = [0u8; 2048];
            let mut pending = Bytes::new();
            let mut lazy = 0;
            let result = read_with(
                &mut socket,
                &mut buffer,
                &mut pending,
                &mut lazy,
                |bytes, lazy| {
                    parse_execute2_response(bytes, lazy, &[], ProtocolVersion::V13, &UTF_8)
                },
            );
            if failed {
                let error = match result {
                    Err(ref error) => error.to_string(),
                    Ok(_) => panic!("Expected native SQL error"),
                };
                assert!(
                    matches!(&result, Err(FbError::Sql { .. })),
                    "chunk {chunk}: {error}"
                );
            } else {
                assert!(result
                    .unwrap_or_else(|error| panic!("chunk {chunk}: {error}"))
                    .is_empty());
            }
            let next = read_response(&mut socket, &mut buffer, &mut pending, &mut lazy).unwrap();
            assert_eq!(next.handle, 123, "chunk {chunk}");
            assert!(pending.is_empty());
        }
    }

    #[test]
    fn execute2_consumes_its_final_response_and_preserves_the_next_packet() {
        let columns = [XSqlVar {
            sqltype: ibase::SQL_INT64 as i16,

            data_length: 8,
            alias_name: "V".into(),
            ..Default::default()
        }];
        let mut packet = BytesMut::new();
        packet.put_u32(WireOp::SqlResponse as u32);
        packet.put_u32(1);
        packet.put_u32(0);
        packet.put_i64(21);
        packet.extend_from_slice(&op_response(0));
        packet.extend_from_slice(&op_response(123));
        let packet = packet.to_vec();
        for chunk in [1, 3, 7, packet.len()] {
            let mut socket = Chunked {
                data: packet.clone(),
                pos: 0,
                chunk,
            };
            let mut buffer = [0u8; 2048];
            let mut pending = Bytes::new();
            let mut lazy = 0;
            let parsed = read_with(
                &mut socket,
                &mut buffer,
                &mut pending,
                &mut lazy,
                |bytes, lazy| {
                    parse_execute2_response(bytes, lazy, &columns, ProtocolVersion::V13, &UTF_8)
                },
            )
            .unwrap();
            assert!(
                matches!(&parsed[0],ParsedColumn::Complete(column) if matches!(&column.value,SqlType::Integer(21)))
            );
            let response = read_response(&mut socket, &mut buffer, &mut pending, &mut lazy)
                .unwrap_or_else(|error| panic!("chunk {chunk}: {error}"));
            assert_eq!(response.handle, 123);
            assert!(pending.is_empty());
        }
    }
    #[test]
    fn execute2_preserves_protocol19_inline_blobs_across_fragmented_reads() {
        let columns = [XSqlVar {
            sqltype: ibase::SQL_BLOB as i16,
            sqlsubtype: 1,
            alias_name: "B".into(),
            ..Default::default()
        }];
        let mut packet = BytesMut::new();
        packet.put_u32(WireOp::InlineBlob as u32);
        packet.put_u32(1);
        packet.put_u64(42);
        packet.put_wire_bytes(&[]);
        packet.put_wire_bytes(b"\x04\0memo");
        packet.put_u32(WireOp::SqlResponse as u32);
        packet.put_u32(1);
        packet.put_u32(0);
        packet.put_u64(42);
        packet.extend_from_slice(&op_response(0));
        packet.extend_from_slice(&op_response(123));
        let packet = packet.to_vec();
        for chunk in [1, 3, 7, packet.len()] {
            let mut socket = Chunked {
                data: packet.clone(),
                pos: 0,
                chunk,
            };
            let mut buffer = [0u8; 2048];
            let mut pending = Bytes::new();
            let mut lazy = 0;
            let parsed = read_with(
                &mut socket,
                &mut buffer,
                &mut pending,
                &mut lazy,
                |bytes, lazy| {
                    parse_execute2_response(bytes, lazy, &columns, ProtocolVersion::V19, &UTF_8)
                },
            )
            .unwrap();
            assert!(matches!(&parsed[0], ParsedColumn::Complete(column)
                if matches!(&column.value, SqlType::Text(value) if value == "memo")));
            assert_eq!(
                read_response(&mut socket, &mut buffer, &mut pending, &mut lazy)
                    .unwrap()
                    .handle,
                123
            );
            assert!(pending.is_empty());
        }
    }

    #[test]
    fn execute2_rejects_an_unexpected_final_packet() {
        let columns = [XSqlVar {
            sqltype: ibase::SQL_INT64 as i16,

            data_length: 8,
            alias_name: "V".into(),
            ..Default::default()
        }];
        let mut packet = BytesMut::new();
        packet.put_u32(WireOp::SqlResponse as u32);
        packet.put_u32(1);
        packet.put_u32(0);
        packet.put_i64(21);
        let mut wrong = op_response(0);
        wrong[..4].copy_from_slice(&(WireOp::FetchResponse as u32).to_be_bytes());
        packet.extend_from_slice(&wrong);
        assert!(parse_execute2_response(
            &mut packet.freeze(),
            &mut 0,
            &columns,
            ProtocolVersion::V13,
            &UTF_8
        )
        .is_err());
    }

    /// A response delivered one byte at a time must be reassembled, not
    /// truncated. This is the bug behind "Invalid Xsqlda received from server"
    /// and "Invalid server response, missing bytes".
    #[test]
    fn reassembles_response_split_across_reads() {
        let packet = op_response(42);

        for chunk in [1, 2, 3, 5, 7, 11, packet.len() - 1] {
            let (resp, pending) = read_one(packet.clone(), chunk);
            let resp = resp.unwrap_or_else(|e| panic!("chunk {chunk}: {e}"));

            assert_eq!(resp.handle, 42, "chunk {chunk}");
            assert!(pending.is_empty(), "chunk {chunk}: {} left", pending.len());
        }
    }

    /// Two responses arriving in one read: the second must survive in `pending`.
    /// Dropping it is what desynchronised the stream and made the next operation
    /// read a random u32 as its op code ("Connection rejected with code ...").
    #[test]
    fn keeps_surplus_bytes_for_the_next_read() {
        let mut data = op_response(1);
        data.extend_from_slice(&op_response(2));
        let len = data.len();

        let mut socket = Chunked {
            data,
            pos: 0,
            chunk: len, // both responses in a single read
        };
        let mut buff = vec![0u8; 2048];
        let mut pending = Bytes::new();

        let first = read_response(&mut socket, &mut buff, &mut pending, &mut 0).unwrap();
        assert_eq!(first.handle, 1);
        assert!(!pending.is_empty(), "second response was dropped");

        // The second read must be served from `pending` without touching the
        // socket, which is now exhausted.
        let second = read_response(&mut socket, &mut buff, &mut pending, &mut 0).unwrap();
        assert_eq!(second.handle, 2);
        assert!(pending.is_empty());
    }

    /// End-of-cursor is `[status=100][count]`; consuming only the status left the
    /// count behind for the next operation to read as its op code.
    #[test]
    fn end_of_cursor_consumes_the_whole_response() {
        let mut b = BytesMut::new();
        b.put_u32(WireOp::FetchResponse as u32);
        b.put_u32(100); // status: end of cursor
        b.put_u32(0); // count — must be consumed too
        let mut resp = b.freeze();

        let one = parse_one_fetch_response(&mut resp, &mut 0, &[], ProtocolVersion::V13, &UTF_8)
            .unwrap_or_else(|e| panic!("{e}"));

        assert!(matches!(one, FetchOne::End));
        assert!(
            resp.is_empty(),
            "{} bytes left for the next operation to trip over",
            resp.len()
        );
    }
}

/// Tests of the batch/blob paths against a scripted, Firebird-shaped peer on a
/// loopback socket (no real server, no database). The peer reproduces what
/// server.cpp does for the ops involved: rows (and, at protocol 19, the
/// op_inline_blob packets ahead of them) in answer to op_fetch; open /
/// get_segment (segments framed `u16le len + bytes`, EOF reported through
/// handle 2 — also for requests past EOF) / close served strictly in request
/// order, each close answered at once. Pipelining falls out of that order.
#[cfg(test)]
mod pipeline_tests {
    use super::*;
    use rsfbclient_core::charset::UTF_8;
    use std::collections::HashMap;
    use std::io::BufReader;
    use std::net::{TcpListener, TcpStream};
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Debug)]
    enum Cell {
        Int(i64),
        Blob(Option<u64>),
    }

    /// One op_fetch answer: rows, then a terminator (0 = batch end, 100 = cursor end).
    struct Batch {
        rows: Vec<Vec<Cell>>,
        status: u32,
    }

    #[derive(Default, Debug)]
    struct Stats {
        fetches: usize,
        opens: usize,
        segments: usize,
        closes: usize,
        inlined: usize,
        commits: usize,
    }

    struct FakeServer {
        blobs: HashMap<u64, Vec<u8>>,
        batches: Vec<Batch>,
        /// Largest framed blob inlined ahead of a row (0 = never, protocol < 19).
        inline_size: usize,
        /// Inline blobs the way Firebird 5.0.4 inlines a transliterated text
        /// blob: the info carries the filter's estimate (4× the data) and the
        /// buffer, sized by it, holds the real segments followed by garbage
        /// (FirebirdSQL/firebird#9234).
        inline_overstate: bool,
        /// Longest segment the fake engine stores (forces multi-segment responses).
        seg_max: usize,
        stats: Arc<Mutex<Stats>>,
    }

    fn read_u32(r: &mut impl Read) -> u32 {
        let mut b = [0u8; 4];
        r.read_exact(&mut b).expect("peer closed");
        u32::from_be_bytes(b)
    }

    fn read_u64(r: &mut impl Read) -> u64 {
        let mut b = [0u8; 8];
        r.read_exact(&mut b).unwrap();
        u64::from_be_bytes(b)
    }

    fn read_cstring(r: &mut impl Read) -> Vec<u8> {
        let len = read_u32(r) as usize;
        let padded = (len + 3) & !3;
        let mut b = vec![0u8; padded];
        r.read_exact(&mut b).unwrap();
        b.truncate(len);
        b
    }

    fn op_response(handle: u32, data: &[u8]) -> Vec<u8> {
        let mut b = BytesMut::new();
        b.put_u32(WireOp::Response as u32);
        b.put_u32(handle);
        b.put_u64(0);
        b.put_wire_bytes(data);
        b.put_u32(ibase::isc_arg_end);
        b.to_vec()
    }

    fn op_error(gds_code: u32) -> Vec<u8> {
        let mut b = BytesMut::new();
        b.put_u32(WireOp::Response as u32);
        b.put_u32(0);
        b.put_u64(0);
        b.put_wire_bytes(&[]);
        b.put_u32(ibase::isc_arg_gds);
        b.put_u32(gds_code);
        b.put_u32(ibase::isc_arg_end);
        b.to_vec()
    }

    fn frame(segments: &[&[u8]]) -> Vec<u8> {
        let mut data = BytesMut::new();
        for seg in segments {
            data.put_u16_le(seg.len() as u16);
            data.put_slice(seg);
        }
        data.to_vec()
    }

    /// `isc_info_blob_*` clumplets as `rem_port::sendInlineBlob` sends them
    fn blob_info(total: usize, segments: usize, max_segment: usize) -> Vec<u8> {
        let mut b = Vec::new();
        for (tag, value) in [
            (ibase::isc_info_blob_num_segments, segments),
            (ibase::isc_info_blob_max_segment, max_segment),
            (ibase::isc_info_blob_total_length, total),
        ] {
            b.push(tag as u8);
            b.extend_from_slice(&4u16.to_le_bytes());
            b.extend_from_slice(&(value as u32).to_le_bytes());
        }
        b.extend_from_slice(&[ibase::isc_info_blob_type as u8, 1, 0, 0]);
        b.push(ibase::isc_info_end as u8);
        b
    }

    impl FakeServer {
        fn serve(mut self, stream: TcpStream) {
            let mut rd = BufReader::new(stream.try_clone().unwrap());
            let mut wr = stream;
            // blob handle -> (blob id, read position)
            let mut open: HashMap<u32, (u64, usize)> = HashMap::new();
            let mut next_handle = 100u32;
            let mut batches = self.batches.drain(..).collect::<Vec<_>>().into_iter();

            loop {
                let mut op = [0u8; 4];
                if rd.read_exact(&mut op).is_err() {
                    return; // client went away
                }
                let op = u32::from_be_bytes(op);

                if op == WireOp::Fetch as u32 {
                    let _stmt = read_u32(&mut rd);
                    let _blr = read_cstring(&mut rd);
                    let _msg = read_u32(&mut rd);
                    let _count = read_u32(&mut rd);
                    self.stats.lock().unwrap().fetches += 1;
                    let batch = batches.next().expect("more op_fetch than scripted batches");
                    let mut out = BytesMut::new();
                    for row in &batch.rows {
                        // Inline blobs ride ahead of the row that references them.
                        for cell in row {
                            if self.inline_size == 0 {
                                break;
                            }
                            if let Cell::Blob(Some(id)) = cell {
                                let Some(data) = self.blobs.get(id) else {
                                    continue;
                                };
                                let segments = data.chunks(self.seg_max.max(1)).count();
                                let mut total = data.len();
                                let mut max_segment = data.len().min(self.seg_max);
                                let mut framed = self.framed_whole(data);
                                if self.inline_overstate && total > 0 {
                                    total *= 4;
                                    max_segment *= 4;
                                    // What followed the real segment on the wire in
                                    // fernandobatels/rsfbclient#197
                                    let garbage = [0, 0, 0, 8, 5, 2, 4, 0, 0, 0, 0xff, 0x4c];
                                    while framed.len() < total + 2 * segments {
                                        framed.push(garbage[framed.len() % garbage.len()]);
                                    }
                                }
                                if framed.len() <= self.inline_size {
                                    out.put_u32(WireOp::InlineBlob as u32);
                                    out.put_u32(1); // transaction id
                                    out.put_u64(*id);
                                    out.put_wire_bytes(&blob_info(total, segments, max_segment));
                                    out.put_wire_bytes(&framed);
                                    self.stats.lock().unwrap().inlined += 1;
                                }
                            }
                        }
                        out.put_u32(WireOp::FetchResponse as u32);
                        out.put_u32(0); // status
                        out.put_u32(1); // messages
                        let mut bitmap = vec![0u8; ((row.len() + 7) / 8 + 3) & !3];
                        for (i, cell) in row.iter().enumerate() {
                            if matches!(cell, Cell::Blob(None)) {
                                bitmap[i / 8] |= 1 << (i % 8);
                            }
                        }
                        out.put_slice(&bitmap);
                        for cell in row {
                            match cell {
                                Cell::Int(v) => out.put_i64(*v),
                                Cell::Blob(Some(id)) => out.put_u64(*id),
                                Cell::Blob(None) => {}
                            }
                        }
                    }
                    out.put_u32(WireOp::FetchResponse as u32);
                    out.put_u32(batch.status);
                    out.put_u32(0);
                    wr.write_all(&out).unwrap();
                } else if op == WireOp::OpenBlob as u32 {
                    let _tr = read_u32(&mut rd);
                    let id = read_u64(&mut rd);
                    self.stats.lock().unwrap().opens += 1;
                    if self.blobs.contains_key(&id) {
                        let h = next_handle;
                        next_handle += 1;
                        open.insert(h, (id, 0));
                        wr.write_all(&op_response(h, &[])).unwrap();
                    } else {
                        wr.write_all(&op_error(335544329)).unwrap(); // invalid BLOB ID
                    }
                } else if op == WireOp::GetSegment as u32 {
                    let h = read_u32(&mut rd);
                    let mut buffer_length = read_u32(&mut rd) as usize;
                    let _seg = read_cstring(&mut rd);
                    self.stats.lock().unwrap().segments += 1;
                    let (id, pos) = open.get_mut(&h).expect("get_segment on unknown handle");
                    let data = &self.blobs[id];
                    // rem_port::get_segment: pack segments while the buffer has room;
                    // a getSegment that finds no data sets state 2 (EOF).
                    let mut out = Vec::new();
                    let mut state = 0u32;
                    while buffer_length > 2 {
                        buffer_length -= 2;
                        if *pos >= data.len() {
                            state = 2;
                            break;
                        }
                        let take = (data.len() - *pos).min(self.seg_max).min(buffer_length);
                        out.extend_from_slice(&(take as u16).to_le_bytes());
                        out.extend_from_slice(&data[*pos..*pos + take]);
                        *pos += take;
                        buffer_length -= take;
                    }
                    wr.write_all(&op_response(state, &out)).unwrap();
                } else if op == WireOp::CloseBlob as u32 {
                    let h = read_u32(&mut rd);
                    assert!(
                        open.remove(&h).is_some(),
                        "close of unknown blob handle {h}"
                    );
                    self.stats.lock().unwrap().closes += 1;
                    wr.write_all(&op_response(0, &[])).unwrap(); // end_blob: never deferred
                } else if op == WireOp::Commit as u32 {
                    let _tr = read_u32(&mut rd);
                    self.stats.lock().unwrap().commits += 1;
                    assert!(open.is_empty(), "commit with blobs still open: {open:?}");
                    wr.write_all(&op_response(0, &[])).unwrap();
                } else {
                    panic!("fake server: unexpected op {op}");
                }
            }
        }

        fn framed_whole(&self, data: &[u8]) -> Vec<u8> {
            let segs: Vec<&[u8]> = data.chunks(self.seg_max.max(1)).collect();
            frame(&segs)
        }
    }

    /// Connects a client to `server` running on its own thread.
    fn connect_to(server: FakeServer, version: ProtocolVersion) -> FirebirdWireConnection {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            server.serve(stream);
        });
        let socket = TcpStream::connect(addr).unwrap();
        socket.set_nodelay(true).unwrap();

        FirebirdWireConnection {
            socket: FbStream::plain(socket),
            version,
            buff: vec![0; READ_BUFFER_LEN].into_boxed_slice(),
            pending: Bytes::new(),
            lazy_count: 0,
            inline_blob_size: if version >= ProtocolVersion::V19 {
                65535
            } else {
                0
            },
            charset: UTF_8,
            auth_plugin: None,
            srp_key: [0; 32],
            event_channel: None,
            next_event_id: 1,
        }
    }

    fn stmt(cols: &[(&str, i16)]) -> StmtHandleData {
        let xsqlda: Vec<XSqlVar> = cols
            .iter()
            .map(|(name, subtype)| XSqlVar {
                sqltype: if *subtype < 0 {
                    ibase::SQL_INT64 as i16 + 1
                } else {
                    ibase::SQL_BLOB as i16 + 1
                },
                sqlsubtype: (*subtype).max(0),
                alias_name: (*name).into(),
                ..Default::default()
            })
            .collect();
        StmtHandleData {
            handle: StmtHandle(7),
            xsqlda,
            blr: Bytes::new(),
            param_count: 0,
            prefetched: VecDeque::new(),
            fetch_error: None,
            cursor_eof: false,
            has_blob: true,
            blob_fetch: BlobFetchMode::Eager,
            timeout_ms: 0,
        }
    }

    fn text(c: &Column) -> &str {
        match &c.value {
            SqlType::Text(t) => t,
            other => panic!("{}: expected text, got {other:?}", c.name),
        }
    }

    fn binary(c: &Column) -> &[u8] {
        match &c.value {
            SqlType::Binary(b) => b,
            other => panic!("{}: expected binary, got {other:?}", c.name),
        }
    }

    fn fetch_all(conn: &mut FirebirdWireConnection, st: &mut StmtHandleData) -> Vec<Vec<Column>> {
        let mut tr = TrHandle(1);
        let mut rows = Vec::new();
        while let Some(row) = conn.fetch(&mut tr, st).unwrap() {
            rows.push(row);
        }
        rows
    }

    fn big(n: usize, seed: u8) -> Vec<u8> {
        (0..n)
            .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
            .collect()
    }

    /// `n` bytes of ASCII (valid in any charset) for text blobs.
    fn big_text(n: usize) -> Vec<u8> {
        (0..n).map(|i| b'a' + (i % 26) as u8).collect()
    }

    /// Text, binary, NULL, empty, multi-segment, exactly-one-buffer and
    /// several-round-trip blobs across two batches, with the same blob id
    /// used twice. Then a commit, which only succeeds if every lazily-closed
    /// handle's response was consumed in order.
    #[test]
    fn batch_blobs_resolve_through_the_pipeline_and_leave_the_stream_in_sync() {
        let stats = Arc::new(Mutex::new(Stats::default()));
        let mut blobs = HashMap::new();
        blobs.insert(1, "procedure source — ação".as_bytes().to_vec());
        blobs.insert(2, big(200_000, 3)); // several 64 KiB rounds, share ramps 1→2→4
        blobs.insert(3, big_text(65533)); // fills one buffer exactly: EOF only on the next request
        blobs.insert(4, Vec::new()); // empty blob: EOF with no data
        blobs.insert(5, big(70_000, 9)); // one byte more than a buffer
        let server = FakeServer {
            blobs,
            batches: vec![
                Batch {
                    rows: vec![
                        vec![Cell::Blob(Some(1)), Cell::Int(10), Cell::Blob(Some(2))],
                        vec![Cell::Blob(None), Cell::Int(20), Cell::Blob(Some(4))],
                        vec![Cell::Blob(Some(3)), Cell::Int(30), Cell::Blob(Some(5))],
                    ],
                    status: 0, // more batches follow
                },
                Batch {
                    rows: vec![vec![Cell::Blob(Some(1)), Cell::Int(40), Cell::Blob(None)]],
                    status: 100,
                },
            ],
            inline_size: 0,
            inline_overstate: false,
            seg_max: 30_000,
            stats: stats.clone(),
        };
        let mut conn = connect_to(server, ProtocolVersion::V13);
        let mut st = stmt(&[("SRC", 1), ("N", -1), ("BIN", 0)]);

        let rows = fetch_all(&mut conn, &mut st);
        assert_eq!(rows.len(), 4);

        assert_eq!(text(&rows[0][0]), "procedure source — ação");
        assert!(matches!(rows[0][1].value, SqlType::Integer(10)));
        assert_eq!(binary(&rows[0][2]), &big(200_000, 3)[..]);

        assert!(rows[1][0].value.is_null());
        assert_eq!(rows[1][0].raw_type, ibase::SQL_BLOB);
        assert_eq!(binary(&rows[1][2]), &[] as &[u8]);

        assert_eq!(text(&rows[2][0]).len(), 65533);
        assert_eq!(text(&rows[2][0]).as_bytes(), &big_text(65533)[..]);
        assert_eq!(binary(&rows[2][2]), &big(70_000, 9)[..]);

        assert_eq!(text(&rows[3][0]), "procedure source — ação");
        assert!(rows[3][2].value.is_null());

        // The pending lazy close responses are skipped ahead of the commit's.
        conn.transaction_operation(&mut TrHandle(1), TrOp::Commit)
            .unwrap();

        let s = stats.lock().unwrap();
        assert_eq!(s.fetches, 2);
        assert_eq!(s.opens, 6, "one open per non-NULL blob cell");
        assert_eq!(s.closes, 6, "every handle closed");
        assert_eq!(s.commits, 1);
        // 200 000 B → 4 data responses (64 KiB each) + over-reads from the ramp;
        // 65 533 B → 1 data + 1 EOF; 70 000 → 2; empty → 1; text → 1 (×2).
        assert!(s.segments >= 6 + 4, "{s:?}");
        assert!(s.segments <= 24, "runaway over-reading: {s:?}");
    }

    /// Protocol 19: blobs the server inlines cost no open/get_segment/close at
    /// all; those over the announced size go through the pipeline.
    #[test]
    fn inlined_blobs_skip_the_blob_round_trips() {
        let stats = Arc::new(Mutex::new(Stats::default()));
        let mut blobs = HashMap::new();
        blobs.insert(1, "memo".as_bytes().to_vec());
        blobs.insert(2, big(100_000, 1)); // over 65535 framed: not inlined
        blobs.insert(4, Vec::new());
        let server = FakeServer {
            blobs,
            batches: vec![Batch {
                rows: vec![
                    vec![Cell::Blob(Some(1)), Cell::Blob(Some(2))],
                    vec![Cell::Blob(Some(4)), Cell::Blob(None)],
                ],
                status: 100,
            }],
            inline_size: 65535,
            inline_overstate: false,
            seg_max: 65535,
            stats: stats.clone(),
        };
        let mut conn = connect_to(server, ProtocolVersion::V19);
        let mut st = stmt(&[("MEMO", 1), ("DOC", 0)]);

        let rows = fetch_all(&mut conn, &mut st);
        assert_eq!(rows.len(), 2);
        assert_eq!(text(&rows[0][0]), "memo");
        assert_eq!(binary(&rows[0][1]), &big(100_000, 1)[..]);
        assert_eq!(text(&rows[1][0]), "");
        assert!(rows[1][1].value.is_null());

        conn.transaction_operation(&mut TrHandle(1), TrOp::Commit)
            .unwrap();

        let s = stats.lock().unwrap();
        assert_eq!(s.inlined, 2, "memo and the empty blob were inlined");
        assert_eq!(
            s.opens, 1,
            "only the 100 KB blob went through open/get_segment/close"
        );
        assert_eq!(s.closes, 1);
    }

    /// Firebird 5.0.3 and 5.0.4 inline a transliterated text blob with the
    /// filter's length estimate: the buffer is bigger than the data and ends in
    /// garbage (FirebirdSQL/firebird#9234, fernandobatels/rsfbclient#197). Such
    /// a blob is not trusted: it goes through open/get_segment/close, which
    /// serves it whole, and the stream stays in sync for the commit.
    #[test]
    fn inconsistent_inline_blobs_fall_back_to_the_blob_round_trips() {
        let stats = Arc::new(Mutex::new(Stats::default()));
        let mut blobs = HashMap::new();
        blobs.insert(1, "ABCDEFGHIJ".as_bytes().to_vec());
        blobs.insert(2, big_text(1000));
        blobs.insert(4, Vec::new()); // empty: nothing to overstate, inlined as is
        let server = FakeServer {
            blobs,
            batches: vec![Batch {
                rows: vec![
                    vec![Cell::Blob(Some(1)), Cell::Blob(Some(2))],
                    vec![Cell::Blob(Some(4)), Cell::Blob(None)],
                ],
                status: 100,
            }],
            inline_size: 65535,
            inline_overstate: true,
            seg_max: 65535,
            stats: stats.clone(),
        };
        let mut conn = connect_to(server, ProtocolVersion::V19);
        let mut st = stmt(&[("MEMO", 1), ("DOC", 1)]);

        let rows = fetch_all(&mut conn, &mut st);
        assert_eq!(rows.len(), 2);
        assert_eq!(text(&rows[0][0]), "ABCDEFGHIJ");
        assert_eq!(text(&rows[0][1]).as_bytes(), &big_text(1000)[..]);
        assert_eq!(text(&rows[1][0]), "");
        assert!(rows[1][1].value.is_null());

        conn.transaction_operation(&mut TrHandle(1), TrOp::Commit)
            .unwrap();

        let s = stats.lock().unwrap();
        assert_eq!(s.inlined, 3, "the server inlined every non-NULL blob");
        assert_eq!(
            s.opens, 2,
            "the two overstated blobs went through open/get_segment/close"
        );
        assert_eq!(s.closes, 2);
    }

    /// A server error on one blob of the window (here an invalid id) fails the
    /// fetch, but every outstanding response is drained and the opened handles
    /// closed, so the connection keeps working.
    #[test]
    fn a_blob_error_is_reported_and_the_connection_stays_usable() {
        let stats = Arc::new(Mutex::new(Stats::default()));
        let mut blobs = HashMap::new();
        blobs.insert(1, "ok".as_bytes().to_vec());
        blobs.insert(3, big(70_000, 2));
        let server = FakeServer {
            blobs,
            batches: vec![
                Batch {
                    rows: vec![
                        vec![Cell::Blob(Some(1))],
                        vec![Cell::Blob(Some(99))], // unknown id → invalid BLOB ID on open
                        vec![Cell::Blob(Some(3))],
                    ],
                    status: 0,
                },
                Batch {
                    rows: vec![vec![Cell::Blob(Some(1))]],
                    status: 100,
                },
            ],
            inline_size: 0,
            inline_overstate: false,
            seg_max: 65535,
            stats: stats.clone(),
        };
        let mut conn = connect_to(server, ProtocolVersion::V13);
        let mut st = stmt(&[("SRC", 1)]);
        let mut tr = TrHandle(1);

        let err = conn.fetch(&mut tr, &mut st).unwrap_err().to_string();
        assert!(err.contains("invalid BLOB ID"), "{err}");

        // Next batch: served correctly, nothing left over from the failed one.
        let row = conn.fetch(&mut tr, &mut st).unwrap().expect("a row");
        assert_eq!(text(&row[0]), "ok");
        assert!(conn.fetch(&mut tr, &mut st).unwrap().is_none());
        conn.transaction_operation(&mut tr, TrOp::Commit).unwrap();

        let s = stats.lock().unwrap();
        assert_eq!(s.opens, 4);
        assert_eq!(
            s.closes, 3,
            "the two handles that did open, plus the second batch's"
        );
        assert_eq!(s.commits, 1);
    }
}

#[test]
#[ignore]
fn connection_test() {
    use rsfbclient_core::charset::UTF_8;

    let db_name = "test.fdb";
    let user = "SYSDBA";
    let pass = "masterkey";

    let mut conn =
        FirebirdWireConnection::connect("127.0.0.1", 3050, db_name, user, pass, UTF_8).unwrap();

    let mut db_handle = conn
        .attach_database(db_name, user, pass, None, Dialect::D3, false)
        .unwrap();

    let mut tr_handle = conn
        .begin_transaction(&mut db_handle, TransactionConfiguration::default())
        .unwrap();

    let (stmt_type, mut stmt_handle) = conn
        .prepare_statement(
            &mut db_handle,
            &mut tr_handle,
            Dialect::D3,
            "
            SELECT
                1, 'abcdefghij' as tst, rand(), CURRENT_DATE, CURRENT_TIME, CURRENT_TIMESTAMP, -1, -2, -3, -4, -5, 1, 2, 3, 4, 5, 0 as last
            FROM RDB$DATABASE where 1 = ?
            ",
            // "
            // SELECT cast(1 as bigint), cast('abcdefghij' as varchar(10)) as tst FROM RDB$DATABASE UNION ALL
            // SELECT cast(2 as bigint), cast('abcdefgh' as varchar(10)) as tst FROM RDB$DATABASE UNION ALL
            // SELECT cast(3 as bigint), cast('abcdef' as varchar(10)) as tst FROM RDB$DATABASE UNION ALL
            // SELECT cast(4 as bigint), cast(null as varchar(10)) as tst FROM RDB$DATABASE UNION ALL
            // SELECT cast(null as bigint), cast('abcd' as varchar(10)) as tst FROM RDB$DATABASE
            // ",
        )
        .unwrap();

    println!("Statement type: {:?}", stmt_type);

    let params = match rsfbclient_core::IntoParams::to_params((1,)) {
        rsfbclient_core::ParamsType::Positional(params) => params,
        _ => unreachable!(),
    };

    conn.execute(&mut tr_handle, &mut stmt_handle, &params)
        .unwrap();

    loop {
        let resp = conn.fetch(&mut tr_handle, &mut stmt_handle).unwrap();

        if resp.is_none() {
            break;
        }
        println!("Fetch Resp: {:#?}", resp);
    }

    std::thread::sleep(std::time::Duration::from_millis(100));
}

#[cfg(test)]
#[path = "fetch.rs"]
mod fetch;

#[cfg(test)]
mod cursor_execution_tests {
    use super::*;
    use rsfbclient_core::charset::UTF_8;
    use std::net::TcpListener;

    #[test]
    fn cursor_execute_consumes_its_status_without_requesting_record_counts() {
        for (version, buffer_size, fail) in [
            (ProtocolVersion::V13, 1, false),
            (ProtocolVersion::V13, 1, true),
            (ProtocolVersion::V19, 4096, false),
            (ProtocolVersion::V19, 4096, true),
        ] {
            let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let socket = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            socket
                .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            let (mut peer, _) = listener.accept().unwrap();
            peer.set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            let server = std::thread::spawn(move || {
                let mut header = [0u8; 16];
                peer.read_exact(&mut header).unwrap();
                assert_eq!(&header[..4], &(WireOp::Execute as u32).to_be_bytes());
                let blr_length = u32::from_be_bytes(header[12..16].try_into().unwrap()) as usize;
                let tail = if version >= ProtocolVersion::V19 {
                    12
                } else {
                    0
                };
                let mut rest = vec![0; (blr_length + 3) / 4 * 4 + 8 + tail];
                peer.read_exact(&mut rest).unwrap();
                let mut status = BytesMut::new();
                status.put_u32(WireOp::Response as u32);
                status.put_u32(0);
                status.put_u64(0);
                status.put_wire_bytes(&[]);
                if fail {
                    status.put_u32(ibase::isc_arg_gds);
                    status.put_u32(335544321); // arithmetic error
                }
                status.put_u32(ibase::isc_arg_end);
                peer.write_all(&status).unwrap();
                let mut next = [0u8; 12];
                peer.read_exact(&mut next).unwrap();
                assert_eq!(
                    &next[..4],
                    &(WireOp::FreeStatement as u32).to_be_bytes(),
                    "Opening a cursor must not send an intervening info_sql request"
                );
            });
            let mut conn = FirebirdWireConnection {
                socket: FbStream::plain(socket),
                version,
                buff: vec![0; buffer_size].into_boxed_slice(),
                pending: Bytes::new(),
                lazy_count: 0,
                inline_blob_size: 0,
                charset: UTF_8,
                auth_plugin: None,
                srp_key: [0; 32],
                event_channel: None,
                next_event_id: 1,
            };
            let mut stmt = StmtHandleData {
                handle: StmtHandle(23),
                xsqlda: vec![],
                blr: Bytes::new(),
                param_count: 0,
                prefetched: VecDeque::from([vec![]]),
                cursor_eof: true,
                fetch_error: Some("previous fetch failed".into()),
                has_blob: false,
                blob_fetch: BlobFetchMode::Eager,
                timeout_ms: 0,
            };
            let result = conn.execute_cursor(&mut TrHandle(7), &mut stmt, &[]);
            assert_eq!(result.is_err(), fail);
            if fail {
                assert!(result
                    .unwrap_err()
                    .to_string()
                    .contains("arithmetic exception"));
            }
            assert!(stmt.prefetched.is_empty());
            assert!(!stmt.cursor_eof);
            assert!(stmt.fetch_error.is_none());
            conn.free_statement(&mut stmt, FreeStmtOp::Close).unwrap();
            server.join().unwrap();
        }
    }

    #[test]
    fn statement_timeout_requires_protocol_16_and_sends_milliseconds() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut header = [0u8; 16];
            socket.read_exact(&mut header).unwrap();
            assert_eq!(&header[..4], &(WireOp::Execute as u32).to_be_bytes());
            let blr_length = u32::from_be_bytes(header[12..16].try_into().unwrap()) as usize;
            let mut body = vec![0u8; blr_length.div_ceil(4) * 4 + 8];
            socket.read_exact(&mut body).unwrap();
            let mut tail = [0u8; 12];
            socket.read_exact(&mut tail).unwrap();
            assert_eq!(&tail[0..4], &1_500u32.to_be_bytes());
            let mut status = BytesMut::new();
            status.put_u32(WireOp::Response as u32);
            status.put_u32(0);
            status.put_u64(0);
            status.put_wire_bytes(&[]);
            status.put_u32(ibase::isc_arg_end);
            socket.write_all(&status).unwrap();
        });

        let socket = TcpStream::connect(address).unwrap();
        let mut v13_conn = FirebirdWireConnection::test_over_socket(
            socket.try_clone().unwrap(),
            ProtocolVersion::V13,
        );
        let mut stmt = StmtHandleData {
            handle: StmtHandle(23),
            xsqlda: vec![],
            blr: Bytes::new(),
            param_count: 0,
            prefetched: VecDeque::new(),
            cursor_eof: false,
            fetch_error: None,
            has_blob: false,
            blob_fetch: BlobFetchMode::Eager,
            timeout_ms: 0,
        };
        assert!(v13_conn.set_statement_timeout(&mut stmt, 1_500).is_err());

        let mut v20_conn = FirebirdWireConnection::test_over_socket(socket, ProtocolVersion::V20);
        v20_conn.set_statement_timeout(&mut stmt, 1_500).unwrap();
        v20_conn
            .execute_cursor(&mut TrHandle(7), &mut stmt, &[])
            .unwrap();
        server.join().unwrap();
    }

    #[test]
    fn scrollable_cursor_requires_protocol_18_and_round_trips_fetch_scroll() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();

            // 1. Expect op_execute with CURSOR_TYPE_SCROLLABLE (= 1)
            let mut header = [0u8; 16];
            socket.read_exact(&mut header).unwrap();
            assert_eq!(&header[..4], &(WireOp::Execute as u32).to_be_bytes());
            let blr_length = u32::from_be_bytes(header[12..16].try_into().unwrap()) as usize;
            let mut body = vec![0u8; blr_length.div_ceil(4) * 4 + 8];
            socket.read_exact(&mut body).unwrap();
            let mut tail = [0u8; 12];
            socket.read_exact(&mut tail).unwrap();
            assert_eq!(&tail[4..8], &CURSOR_TYPE_SCROLLABLE.to_be_bytes());

            let mut ok = BytesMut::new();
            ok.put_u32(WireOp::Response as u32);
            ok.put_u32(0);
            ok.put_u64(0);
            ok.put_wire_bytes(&[]);
            ok.put_u32(ibase::isc_arg_end);
            socket.write_all(&ok).unwrap();

            // 2. Expect op_fetch_scroll(Last) -> return 1 row (42i64) + terminating count=0
            let mut scroll_hdr = [0u8; 28];
            socket.read_exact(&mut scroll_hdr).unwrap();
            assert_eq!(
                &scroll_hdr[..4],
                &(WireOp::FetchScroll as u32).to_be_bytes()
            );
            assert_eq!(&scroll_hdr[20..24], &3u32.to_be_bytes()); // fetch_last
            assert_eq!(&scroll_hdr[24..28], &0i32.to_be_bytes());

            let mut row_reply = BytesMut::new();
            row_reply.put_u32(WireOp::FetchResponse as u32);
            row_reply.put_u32(0); // status OK
            row_reply.put_u32(1); // 1 row
            row_reply.put_slice(&[0, 0, 0, 0]); // null bitmap (1 col, non-null)
            row_reply.put_i64(42);
            row_reply.put_u32(WireOp::FetchResponse as u32);
            row_reply.put_u32(0); // batch end
            row_reply.put_u32(0);
            socket.write_all(&row_reply).unwrap();

            // 3. Expect op_fetch_scroll(Relative(-2)) -> return status 100 (BOF/EOF)
            let mut scroll_hdr2 = [0u8; 28];
            socket.read_exact(&mut scroll_hdr2).unwrap();
            assert_eq!(&scroll_hdr2[20..24], &5u32.to_be_bytes()); // fetch_relative
            assert_eq!(&scroll_hdr2[24..28], &(-2i32).to_be_bytes());

            let mut eof_reply = BytesMut::new();
            eof_reply.put_u32(WireOp::FetchResponse as u32);
            eof_reply.put_u32(100); // BOF / EOF
            eof_reply.put_u32(0);
            socket.write_all(&eof_reply).unwrap();
        });

        let socket = TcpStream::connect(address).unwrap();
        let mut stmt = StmtHandleData {
            handle: StmtHandle(23),
            xsqlda: vec![XSqlVar {
                sqltype: ibase::SQL_INT64 as i16 + 1,
                data_length: 8,
                alias_name: "N".into(),
                ..Default::default()
            }],
            blr: Bytes::new(),
            param_count: 0,
            prefetched: VecDeque::new(),
            cursor_eof: false,
            fetch_error: None,
            has_blob: false,
            blob_fetch: BlobFetchMode::Eager,
            timeout_ms: 0,
        };

        let mut v16_conn = FirebirdWireConnection::test_over_socket(
            socket.try_clone().unwrap(),
            ProtocolVersion::V16,
        );
        assert!(v16_conn
            .execute_scrollable_cursor(&mut TrHandle(7), &mut stmt, &[])
            .is_err());
        assert!(v16_conn
            .fetch_scroll(&mut TrHandle(7), &mut stmt, CursorScroll::Last)
            .is_err());

        let mut v20_conn = FirebirdWireConnection::test_over_socket(socket, ProtocolVersion::V20);
        v20_conn
            .execute_scrollable_cursor(&mut TrHandle(7), &mut stmt, &[])
            .unwrap();
        let row = v20_conn
            .fetch_scroll(&mut TrHandle(7), &mut stmt, CursorScroll::Last)
            .unwrap()
            .expect("last row");
        assert!(matches!(row[0].value, SqlType::Integer(42)));
        let none = v20_conn
            .fetch_scroll(&mut TrHandle(7), &mut stmt, CursorScroll::Relative(-2))
            .unwrap();
        assert!(none.is_none());
        server.join().unwrap();
    }

    #[test]
    fn batch_execution_requires_protocol_17_and_completes_full_lifecycle() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();

            let mut ok = BytesMut::new();
            ok.put_u32(WireOp::Response as u32);
            ok.put_u32(0);
            ok.put_u64(0);
            ok.put_wire_bytes(&[]);
            ok.put_u32(ibase::isc_arg_end);

            // 1. Read op_batch_create
            let mut hdr = [0u8; 8];
            socket.read_exact(&mut hdr).unwrap();
            assert_eq!(&hdr[..4], &(WireOp::BatchCreate as u32).to_be_bytes());
            let mut len_buf = [0u8; 4];
            socket.read_exact(&mut len_buf).unwrap();
            let blr_len = u32::from_be_bytes(len_buf) as usize;
            let mut skip = vec![0u8; blr_len.div_ceil(4) * 4 + 4]; // blr + msglen
            socket.read_exact(&mut skip).unwrap();
            socket.read_exact(&mut len_buf).unwrap();
            let pb_len = u32::from_be_bytes(len_buf) as usize;
            let mut pb = vec![0u8; pb_len.div_ceil(4) * 4];
            socket.read_exact(&mut pb).unwrap();

            // 2. Read op_batch_sync -> answer lazy create ok + sync ok
            let mut sync_op = [0u8; 4];
            socket.read_exact(&mut sync_op).unwrap();
            assert_eq!(&sync_op, &(WireOp::BatchSync as u32).to_be_bytes());
            socket.write_all(&ok).unwrap();
            socket.write_all(&ok).unwrap();

            // 3. Read op_batch_msg (2 rows of 1 INT64 = 2 * (4 bitmap + 8 int64) = 24 bytes)
            let mut msg_hdr = [0u8; 12];
            socket.read_exact(&mut msg_hdr).unwrap();
            assert_eq!(&msg_hdr[..4], &(WireOp::BatchMsg as u32).to_be_bytes());
            assert_eq!(&msg_hdr[8..12], &2u32.to_be_bytes());
            let mut msg_data = [0u8; 24];
            socket.read_exact(&mut msg_data).unwrap();

            // 4. Read op_batch_exec -> answer lazy msg ok + op_batch_cs
            let mut exec_hdr = [0u8; 12];
            socket.read_exact(&mut exec_hdr).unwrap();
            assert_eq!(&exec_hdr[..4], &(WireOp::BatchExec as u32).to_be_bytes());
            socket.write_all(&ok).unwrap();

            let mut cs = BytesMut::new();
            cs.put_u32(WireOp::BatchCs as u32);
            cs.put_u32(23);
            cs.put_u32(2); // total_processed
            cs.put_u32(2); // updates
            cs.put_u32(0); // vectors
            cs.put_u32(0); // errors
            cs.put_i32(1);
            cs.put_i32(1);
            socket.write_all(&cs).unwrap();

            // 5. Expect op_batch_rls
            let mut rls = [0u8; 8];
            socket.read_exact(&mut rls).unwrap();
            assert_eq!(&rls[..4], &(WireOp::BatchRls as u32).to_be_bytes());
        });

        let socket = TcpStream::connect(address).unwrap();
        let mut stmt = StmtHandleData {
            handle: StmtHandle(23),
            xsqlda: vec![],
            blr: Bytes::new(),
            param_count: 1,
            prefetched: VecDeque::new(),
            cursor_eof: false,
            fetch_error: None,
            has_blob: false,
            blob_fetch: BlobFetchMode::Eager,
            timeout_ms: 0,
        };
        let rows = vec![vec![SqlType::Integer(10)], vec![SqlType::Integer(20)]];
        let opts = BatchOptions {
            record_counts: true,
            ..Default::default()
        };

        let mut v16_conn = FirebirdWireConnection::test_over_socket(
            socket.try_clone().unwrap(),
            ProtocolVersion::V16,
        );
        assert!(v16_conn
            .execute_batch(&mut TrHandle(7), &mut stmt, &rows, opts)
            .is_err());

        let mut v20_conn = FirebirdWireConnection::test_over_socket(socket, ProtocolVersion::V20);
        let cs = v20_conn
            .execute_batch(&mut TrHandle(7), &mut stmt, &rows, opts)
            .unwrap();
        assert_eq!(cs.total_processed, 2);
        assert_eq!(
            cs.states,
            vec![BatchRecordState::Updated(1), BatchRecordState::Updated(1)]
        );
        assert!(cs.errors.is_empty());
        server.join().unwrap();
    }
}

#[cfg(test)]
mod connect_tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn connect_tcp_enables_keep_alive() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let socket = connect_tcp(&addr.ip().to_string(), addr.port()).unwrap();
        assert!(socket2::SockRef::from(&socket).keepalive().unwrap());
    }

    #[test]
    fn a_bounded_read_on_a_silent_peer_fails_in_time() {
        check_read_timeout(FbStream::plain);
    }

    #[test]
    fn a_bounded_read_on_an_encrypted_stream_fails_in_time() {
        check_read_timeout(|socket| {
            FbStream::Encrypted(CryptStream::new(
                socket,
                WireCipher::Arc4(Arc4::new(b"key")),
                16,
            ))
        });
    }

    fn check_read_timeout(wrap: impl FnOnce(TcpStream) -> FbStream) {
        use std::{io::ErrorKind, sync::mpsc, thread};

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let socket = connect_tcp(&addr.ip().to_string(), addr.port()).unwrap();
        let (peer, _) = listener.accept().unwrap();
        let mut stream = wrap(socket);
        stream
            .set_io_timeout(Some(Duration::from_millis(100)))
            .unwrap();

        let (send, recv) = mpsc::channel();
        thread::scope(|scope| {
            scope.spawn(move || {
                let _ = send.send(stream.read(&mut [0]));
            });
            let result = recv.recv_timeout(Duration::from_secs(5));
            // Unblock the reader before joining it if the timeout regresses.
            drop(peer);
            let err = result
                .expect("read did not time out within 5s")
                .unwrap_err();
            assert!(
                matches!(err.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock),
                "{err}"
            );
        });
    }
}
