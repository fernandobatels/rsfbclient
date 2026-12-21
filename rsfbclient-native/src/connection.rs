//! `FirebirdConnection` implementation for the native fbclient

use crate::{
    column::ColumnBuffer,
    ibase::{self, IBase},
    params::Params,
    status::Status,
    xsqlda::XSqlDa,
};
use byteorder::{LittleEndian, ReadBytesExt, WriteBytesExt};
use rsfbclient_core::*;
use std::ffi::CString;
use std::os::raw::c_char;
use std::{convert::TryFrom, io::Cursor, ptr, str};

/// Legacy DSQL uses a 16-bit length; zero selects a NUL-terminated string.
/// Keep explicit lengths for ordinary SQL and never truncate a larger source.
struct SqlInput<'a> {
    bytes: std::borrow::Cow<'a, [u8]>,
    length: u16,
}
impl<'a> SqlInput<'a> {
    fn new(bytes: std::borrow::Cow<'a, [u8]>) -> Result<Self, FbError> {
        if bytes.is_empty() {
            return Ok(Self {
                bytes: std::borrow::Cow::Owned(vec![0]),
                length: 0,
            });
        }
        if let Ok(length) = u16::try_from(bytes.len()) {
            return Ok(Self { bytes, length });
        }
        if bytes.contains(&0) {
            return Err("SQL larger than 65535 encoded bytes cannot contain an embedded NUL; use a parameter for that value".into());
        }
        let mut terminated = bytes.into_owned();
        terminated.push(0);
        Ok(Self {
            bytes: std::borrow::Cow::Owned(terminated),
            length: 0,
        })
    }
}

#[cfg(test)]
mod sql_input_tests {
    use super::*;
    #[test]
    fn short_and_boundary_sources_keep_explicit_lengths() {
        for n in [1, 65534, 65535] {
            let bytes = vec![b' '; n];
            let input = SqlInput::new(std::borrow::Cow::Borrowed(&bytes)).unwrap();
            assert_eq!(input.length as usize, n);
            assert_eq!(input.bytes.len(), n);
        }
    }
    #[test]
    fn long_sources_use_complete_terminated_buffers() {
        for n in [65536, 72031, 200000] {
            let bytes = vec![b' '; n];
            let input = SqlInput::new(bytes.clone().into()).unwrap();
            assert_eq!(input.length, 0);
            assert_eq!(&input.bytes[..n], &bytes);
            assert_eq!(input.bytes[n], 0);
        }
    }
    #[test]
    fn long_embedded_nul_is_refused_without_sending_a_prefix() {
        let mut bytes = vec![b' '; 72000];
        bytes[69000] = 0;
        assert!(SqlInput::new(bytes.into()).is_err());
    }
    #[test]
    fn empty_source_has_a_terminated_buffer() {
        let input = SqlInput::new(Vec::new().into()).unwrap();
        assert_eq!(input.length, 0);
        assert_eq!(input.bytes.as_ref(), &[0]);
    }
    #[test]
    fn short_embedded_nul_keeps_the_explicit_count() {
        let input = SqlInput::new(vec![39, 0, 39].into()).unwrap();
        assert_eq!(input.length, 3);
    }
}

type NativeDbHandle = ibase::isc_db_handle;
type NativeTrHandle = ibase::isc_tr_handle;
type NativeStmtHandle = ibase::isc_stmt_handle;

/// Client that wraps the native fbclient library
pub struct NativeFbClient<T: LinkageMarker> {
    pub(crate) ibase: T::L,
    local_engine_only: bool,
    pub(crate) status: Status,
    charset: Charset,
    exact_zoned_times: bool,
    exact_zoned_timestamps: bool,
    pub(crate) text_rows: bool,
    blob_fetch: rsfbclient_core::BlobFetchMode,
    wire_crypt: Option<WireCrypt>,
    #[cfg(feature = "dynamic_loading")]
    tcp_transport: Option<std::sync::Arc<crate::tcp_transport::Transport>>,
}

impl<T: LinkageMarker> NativeFbClient<T> {
    /// Restrict hostless attachments to the local Firebird engine. Requires
    /// a Firebird 3+ client and the matching local engine provider.
    pub fn local_engine_only(&mut self) {
        self.local_engine_only = true;
    }

    /// Request a server-side counter without starting or touching a transaction.
    pub fn probe_attachment(&mut self, handle: &mut NativeDbHandle) -> Result<(), FbError> {
        self.database_info(
            handle,
            &[ibase::db_info_types_isc_info_reads as u8],
            &mut [0; 32],
        )
    }
}

#[cfg(any(feature = "linking", feature = "dynamic_loading"))]
fn cancel_attachment(
    library: &impl IBase,
    cancel: ibase::CancelOperation,
    mut handle: NativeDbHandle,
    kind: u16,
) -> Result<(), FbError> {
    let mut status = Status::default();
    // Firebird's cancellation API is asynchronous. It receives a copy of the
    // attachment handle and its own status vector.
    if unsafe { cancel(status.as_mut_ptr(), &mut handle, kind) } != 0 {
        return Err(status.as_error(library));
    }
    Ok(())
}

#[cfg(feature = "linking")]
impl NativeFbClient<DynLink> {
    /// # Safety
    /// The callback must only be used while the supplied attachment is alive.
    pub unsafe fn attachment_cancel(
        &self,
        handle: NativeDbHandle,
        kind: u16,
    ) -> Result<Box<dyn Fn() -> Result<(), FbError> + Send>, FbError> {
        Ok(Box::new(move || {
            cancel_attachment(
                &ibase::IBaseLinking,
                ibase::linked_cancel_operation(),
                handle,
                kind,
            )
        }))
    }
}

#[cfg(feature = "dynamic_loading")]
impl NativeFbClient<DynLoad> {
    /// Route this one remote attachment through a private local TCP endpoint so
    /// abort can wake fbclient's reader without closing the descriptor it polls.
    pub fn interruptible_tcp_port(&mut self, host: &str, port: u16) -> Result<u16, FbError> {
        let transport = std::sync::Arc::new(crate::tcp_transport::Transport::open(host, port)?);
        let local_port = transport.port();
        self.tcp_transport = Some(transport);
        Ok(local_port)
    }

    /// Return a callback that shuts down the optional private relay independently
    /// of the state of the Firebird attachment handle.
    pub fn relay_shutdown(&self) -> Option<Box<dyn FnOnce() -> Result<(), FbError> + Send>> {
        let transport = self.tcp_transport.as_ref()?.clone();
        Some(Box::new(move || {
            transport.shutdown().map_err(FbError::from)
        }))
    }

    /// # Safety
    /// The callback must only be used while the supplied attachment is alive.
    pub unsafe fn attachment_cancel(
        &self,
        handle: NativeDbHandle,
        kind: u16,
    ) -> Result<Box<dyn Fn() -> Result<(), FbError> + Send>, FbError> {
        if let Some(transport) = self
            .tcp_transport
            .as_ref()
            .filter(|_| kind == ibase::fb_cancel_abort as u16)
        {
            let transport = transport.clone();
            return Ok(Box::new(move || {
                transport.shutdown().map_err(FbError::from)
            }));
        }
        let library = self.ibase.clone();
        let cancel = library
            .cancel_operation()
            .map_err(|error| error.to_string())?;
        Ok(Box::new(move || {
            cancel_attachment(&library, cancel, handle, kind)
        }))
    }
}

/// Per-attachment wire encryption policy for the native Firebird client.
/// Leaving this unset preserves the fbclient configuration file's policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WireCrypt {
    Disabled,
    Enabled,
    Required,
    /// Firebird 6+ directional wire encryption (`WireCrypt = Asymmetric`).
    Asymmetric,
}

impl WireCrypt {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Disabled => "Disabled",
            Self::Enabled => "Enabled",
            Self::Required => "Required",
            Self::Asymmetric => "Asymmetric",
        }
    }
}

/// The remote part of native client configuration
#[derive(Clone, Default)]
pub struct RemoteConfig {
    pub host: String,
    pub port: u16,
    pub pass: String,
}

/// Data associated with a prepared statement
pub struct StmtHandleData {
    /// Statement handle
    handle: NativeStmtHandle,
    /// Output xsqlda
    xsqlda: XSqlDa,
    /// Buffers for the output xsqlda
    col_buffers: Vec<ColumnBuffer>,
    blob_fetch: rsfbclient_core::BlobFetchMode,
}

///The common part of native client configuration (for both embedded/remote)
#[derive(Clone, Default)]
pub struct NativeFbAttachmentConfig {
    pub db_name: String,
    pub user: String,
    pub role_name: Option<String>,
    pub search_path: Option<String>,
    pub remote: Option<RemoteConfig>,
}

/// A marker trait which can be used to
/// obtain the associated client instance
pub trait LinkageMarker: Send + Sync {
    type L: IBase + Send;
}

/// Configuration details for dynamic linking
#[derive(Clone)]
pub struct DynLink(pub Charset);

#[cfg(feature = "linking")]
impl LinkageMarker for DynLink {
    type L = ibase::IBaseLinking;
}

#[cfg(feature = "linking")]
impl DynLink {
    pub fn to_client(&self) -> NativeFbClient<DynLink> {
        let result: NativeFbClient<DynLink> = NativeFbClient {
            ibase: ibase::IBaseLinking,
            local_engine_only: false,
            status: Default::default(),
            charset: self.0.clone(),
            exact_zoned_times: false,
            exact_zoned_timestamps: false,
            text_rows: false,
            blob_fetch: rsfbclient_core::BlobFetchMode::Eager,
            wire_crypt: None,
            #[cfg(feature = "dynamic_loading")]
            tcp_transport: None,
        };
        result
    }
}

/// Configuration details for dynamic loading
#[derive(Clone)]
pub struct DynLoad {
    pub charset: Charset,
    pub lib_path: String,
}

#[cfg(feature = "dynamic_loading")]
impl LinkageMarker for DynLoad {
    type L = ibase::IBaseDynLoading;
}

#[cfg(feature = "dynamic_loading")]
impl DynLoad {
    pub fn try_to_client(&self) -> Result<NativeFbClient<Self>, FbError> {
        let load_result = ibase::IBaseDynLoading::with_client(self.lib_path.as_ref())
            .map_err(|e| FbError::from(e.to_string()))?;

        let result: NativeFbClient<DynLoad> = NativeFbClient {
            ibase: load_result,
            local_engine_only: false,
            status: Default::default(),
            charset: self.charset.clone(),
            exact_zoned_times: false,
            exact_zoned_timestamps: false,
            text_rows: false,
            blob_fetch: rsfbclient_core::BlobFetchMode::Eager,
            wire_crypt: None,
            #[cfg(feature = "dynamic_loading")]
            tcp_transport: None,
        };

        Ok(result)
    }
}

impl<T: LinkageMarker> NativeFbClient<T> {
    /// Override fbclient wire encryption for subsequent attachments made by this client.
    /// No server or process-wide configuration is modified.
    pub fn wire_crypt(&mut self, mode: WireCrypt) -> &mut Self {
        self.wire_crypt = Some(mode);
        self
    }

    fn drop_statement_after_prepare_error(
        &mut self,
        handle: &mut NativeStmtHandle,
        error: FbError,
    ) -> FbError {
        unsafe {
            self.ibase.isc_dsql_free_statement()(
                &mut self.status[0],
                handle,
                FreeStmtOp::Drop as u16,
            );
        }

        error
    }
}

impl<T: LinkageMarker> FirebirdClientDbOps for NativeFbClient<T> {
    type DbHandle = NativeDbHandle;
    type AttachmentConfig = NativeFbAttachmentConfig;

    fn attach_database(
        &mut self,
        config: &Self::AttachmentConfig,
        dialect: Dialect,
        no_db_triggers: bool,
    ) -> Result<NativeDbHandle, FbError> {
        let (mut dpb, conn_string) = self.build_dpb(config, dialect)?;
        let mut handle = 0;

        if no_db_triggers {
            dpb.extend(&[ibase::isc_dpb_no_db_triggers as u8, 1 as u8]);
            dpb.extend(&[1 as u8]);
        }

        unsafe {
            if self.ibase.isc_attach_database()(
                &mut self.status[0],
                conn_string.len() as i16,
                conn_string.as_ptr() as *const _,
                &mut handle,
                dpb.len() as i16,
                dpb.as_ptr() as *const _,
            ) != 0
            {
                return Err(self.status.as_error(&self.ibase));
            }
        }

        // Assert that the handle is valid
        debug_assert_ne!(handle, 0);

        Ok(handle)
    }

    fn detach_database(&mut self, db_handle: &mut NativeDbHandle) -> Result<(), FbError> {
        unsafe {
            // Close the connection, if the handle is valid
            if *db_handle != 0
                && self.ibase.isc_detach_database()(&mut self.status[0], db_handle) != 0
            {
                return Err(self.status.as_error(&self.ibase));
            }
        }
        Ok(())
    }

    fn database_info(
        &mut self,
        handle: &mut NativeDbHandle,
        items: &[u8],
        buffer: &mut [u8],
    ) -> Result<(), FbError> {
        let items_len = i16::try_from(items.len()).map_err(|_| "Too many database info items")?;
        let buffer_len =
            i16::try_from(buffer.len()).map_err(|_| "Database info buffer is too large")?;
        let result = unsafe {
            self.ibase.isc_database_info()(
                self.status.as_mut_ptr(),
                handle,
                items_len,
                items.as_ptr().cast(),
                buffer_len,
                buffer.as_mut_ptr().cast(),
            )
        };
        if result != 0 {
            return Err(self.status.as_error(&self.ibase));
        }
        Ok(())
    }

    fn drop_database(&mut self, db_handle: &mut NativeDbHandle) -> Result<(), FbError> {
        unsafe {
            if self.ibase.isc_drop_database()(&mut self.status[0], db_handle) != 0 {
                return Err(self.status.as_error(&self.ibase));
            }
        }
        Ok(())
    }

    fn create_database(
        &mut self,
        config: &Self::AttachmentConfig,
        page_size: Option<u32>,
        dialect: Dialect,
    ) -> Result<NativeDbHandle, FbError> {
        let (mut dpb, conn_string) = self.build_dpb(config, dialect)?;
        let mut handle = 0;

        if let Some(ps) = page_size {
            dpb.extend(&[ibase::isc_dpb_page_size as u8, 4]);
            dpb.write_u32::<LittleEndian>(ps)?;
        }

        unsafe {
            if self.ibase.isc_create_database()(
                &mut self.status[0],
                conn_string.len() as i16,
                conn_string.as_ptr() as *const _,
                &mut handle,
                dpb.len() as i16,
                dpb.as_ptr() as *const _,
                0,
            ) != 0
            {
                return Err(self.status.as_error(&self.ibase));
            }
        }

        // Assert that the handle is valid
        debug_assert_ne!(handle, 0);

        Ok(handle)
    }
}

impl<T: LinkageMarker> rsfbclient_core::FirebirdClientBlobOps<NativeDbHandle, NativeTrHandle>
    for NativeFbClient<T>
{
    fn set_fetch_mode(&mut self, mode: rsfbclient_core::BlobFetchMode) {
        self.blob_fetch = mode;
    }

    fn stream(
        &mut self,
        db: &mut NativeDbHandle,
        tr: &mut NativeTrHandle,
        blob: rsfbclient_core::BlobReference,
        options: rsfbclient_core::BlobReadOptions,
        writer: &mut dyn std::io::Write,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Result<rsfbclient_core::BlobReadSummary, FbError> {
        crate::column::stream_blob(db, tr, &self.ibase, blob, options, writer, cancelled)
    }
}

impl<T: LinkageMarker> FirebirdClientSqlOps for NativeFbClient<T> {
    type DbHandle = NativeDbHandle;
    type TrHandle = NativeTrHandle;
    type StmtHandle = StmtHandleData;

    fn blob_ops(
        &mut self,
    ) -> Option<&mut dyn rsfbclient_core::FirebirdClientBlobOps<Self::DbHandle, Self::TrHandle>>
    {
        Some(self)
    }

    fn read_array(
        &mut self,
        db: &mut Self::DbHandle,
        tr: &mut Self::TrHandle,
        id: ArrayId,
        slice: &rsfbclient_core::ArraySlice,
    ) -> Result<Vec<u8>, FbError> {
        let mut quad = ibase::GDS_QUAD_t {
            gds_quad_high: id.high,
            gds_quad_low: id.low,
        };
        let mut values = vec![0; slice.byte_len() as usize];
        let mut bytes_read = 0;
        unsafe {
            if self.ibase.isc_get_slice()(
                &mut self.status[0],
                db,
                tr,
                &mut quad,
                slice.sdl().len() as i16,
                slice.sdl().as_ptr().cast(),
                0,
                std::ptr::null(),
                slice.byte_len(),
                values.as_mut_ptr().cast(),
                &mut bytes_read,
            ) != 0
            {
                return Err(self.status.as_error(&self.ibase));
            }
        }
        if !(0..=slice.byte_len()).contains(&bytes_read)
            || bytes_read as usize % slice.stride() != 0
        {
            return Err("Invalid Firebird typed ARRAY slice length".into());
        }
        slice.validate(&values)?;
        Ok(values)
    }

    fn put_array(
        &mut self,
        db: &mut Self::DbHandle,
        tr: &mut Self::TrHandle,
        temporary: ArrayId,
        slice: &rsfbclient_core::ArraySlice,
        values: &[u8],
    ) -> Result<ArrayId, FbError> {
        slice.validate(values)?;
        let mut quad = ibase::GDS_QUAD_t {
            gds_quad_high: temporary.high,
            gds_quad_low: temporary.low,
        };
        unsafe {
            if self.ibase.isc_put_slice()(
                &mut self.status[0],
                db,
                tr,
                &mut quad,
                slice.sdl().len() as i16,
                slice.sdl().as_ptr().cast(),
                0,
                std::ptr::null(),
                slice.byte_len(),
                values.as_ptr().cast(),
            ) != 0
            {
                return Err(self.status.as_error(&self.ibase));
            }
        }
        Ok(ArrayId {
            high: quad.gds_quad_high,
            low: quad.gds_quad_low,
        })
    }

    fn read_integer_array(
        &mut self,
        db: &mut Self::DbHandle,
        tr: &mut Self::TrHandle,
        id: ArrayId,
        slice: &IntegerArraySlice,
    ) -> Result<Vec<i32>, FbError> {
        let mut quad = ibase::GDS_QUAD_t {
            gds_quad_high: id.high,
            gds_quad_low: id.low,
        };
        let mut values = vec![0i32; slice.count()];
        let mut bytes_read = 0;
        unsafe {
            if self.ibase.isc_get_slice()(
                &mut self.status[0],
                db,
                tr,
                &mut quad,
                slice.sdl().len() as i16,
                slice.sdl().as_ptr().cast(),
                0,
                std::ptr::null(),
                slice.byte_len(),
                values.as_mut_ptr().cast(),
                &mut bytes_read,
            ) != 0
            {
                return Err(self.status.as_error(&self.ibase));
            }
        }
        // Firebird only counts stored INTEGER elements. The untouched
        // remainder of the initialized buffer represents the logical zeros.
        if !(0..=slice.byte_len()).contains(&bytes_read)
            || bytes_read % size_of::<i32>() as i32 != 0
        {
            return Err("Invalid Firebird INTEGER array slice length".into());
        }
        Ok(values)
    }

    fn put_integer_array(
        &mut self,
        db: &mut Self::DbHandle,
        tr: &mut Self::TrHandle,
        temporary: ArrayId,
        slice: &IntegerArraySlice,
        values: &[i32],
    ) -> Result<ArrayId, FbError> {
        if values.len() != slice.count() {
            return Err("The INTEGER array element count does not match its bounds".into());
        }
        let mut quad = ibase::GDS_QUAD_t {
            gds_quad_high: temporary.high,
            gds_quad_low: temporary.low,
        };
        unsafe {
            if self.ibase.isc_put_slice()(
                &mut self.status[0],
                db,
                tr,
                &mut quad,
                slice.sdl().len() as i16,
                slice.sdl().as_ptr().cast(),
                0,
                std::ptr::null(),
                slice.byte_len(),
                values.as_ptr().cast(),
            ) != 0
            {
                return Err(self.status.as_error(&self.ibase));
            }
        }
        Ok(ArrayId {
            high: quad.gds_quad_high,
            low: quad.gds_quad_low,
        })
    }

    fn begin_transaction(
        &mut self,
        db_handle: &mut Self::DbHandle,
        confs: TransactionConfiguration,
    ) -> Result<Self::TrHandle, FbError> {
        self.begin_transaction_with_buffer(db_handle, &confs.parameter_buffer())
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
        let schema = schema.map(|s| self.charset.encode(s)).transpose()?;
        let table = self.charset.encode(table)?;
        self.begin_transaction_with_buffer(
            db_handle,
            &confs.parameter_buffer_reserving_in_schema(schema.as_deref(), &table)?,
        )
    }

    fn transaction_operation(
        &mut self,
        tr_handle: &mut Self::TrHandle,
        op: TrOp,
    ) -> Result<(), FbError> {
        let handle = tr_handle;
        unsafe {
            if match op {
                TrOp::Commit => self.ibase.isc_commit_transaction()(&mut self.status[0], handle),
                TrOp::CommitRetaining => {
                    self.ibase.isc_commit_retaining()(&mut self.status[0], handle)
                }
                TrOp::Rollback => {
                    self.ibase.isc_rollback_transaction()(&mut self.status[0], handle)
                }
                TrOp::RollbackRetaining => {
                    self.ibase.isc_rollback_retaining()(&mut self.status[0], handle)
                }
            } != 0
            {
                return Err(self.status.as_error(&self.ibase));
            }
        }
        Ok(())
    }

    fn exec_immediate(
        &mut self,
        db_handle: &mut Self::DbHandle,
        tr_handle: &mut Self::TrHandle,
        dialect: Dialect,
        sql: &str,
    ) -> Result<(), FbError> {
        let sql = SqlInput::new(self.charset.encode(sql)?)?;

        unsafe {
            if self.ibase.isc_dsql_execute_immediate()(
                &mut self.status[0],
                db_handle,
                tr_handle,
                sql.length,
                sql.bytes.as_ptr() as *const _,
                dialect as u16,
                ptr::null(),
            ) != 0
            {
                return Err(self.status.as_error(&self.ibase));
            }
        }
        Ok(())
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
        let sql = SqlInput::new(self.charset.encode(sql)?)?;

        let mut handle = 0;

        let mut xsqlda = XSqlDa::new(1);

        let mut stmt_type = 0;

        unsafe {
            if self.ibase.isc_dsql_allocate_statement()(&mut self.status[0], db_handle, &mut handle)
                != 0
            {
                return Err(self.status.as_error(&self.ibase));
            }

            if self.ibase.isc_dsql_prepare()(
                &mut self.status[0],
                tr_handle,
                &mut handle,
                sql.length,
                sql.bytes.as_ptr() as *const _,
                dialect as u16,
                &mut *xsqlda,
            ) != 0
            {
                let error = self.status.as_error(&self.ibase);
                return Err(self.drop_statement_after_prepare_error(&mut handle, error));
            }

            let row_count = xsqlda.sqld;

            if row_count > xsqlda.sqln {
                // Need more XSQLVARs
                xsqlda = XSqlDa::new(row_count);

                if self.ibase.isc_dsql_describe()(&mut self.status[0], &mut handle, 1, &mut *xsqlda)
                    != 0
                {
                    let error = self.status.as_error(&self.ibase);
                    return Err(self.drop_statement_after_prepare_error(&mut handle, error));
                }
            }

            // Get the statement type
            let info_req = [ibase::isc_info_sql_stmt_type as std::os::raw::c_char];
            let mut info_buf = [0; 10];

            if self.ibase.isc_dsql_sql_info()(
                &mut self.status[0],
                &mut handle,
                info_req.len() as i16,
                &info_req[0],
                info_buf.len() as i16,
                &mut info_buf[0],
            ) != 0
            {
                let error = self.status.as_error(&self.ibase);
                return Err(self.drop_statement_after_prepare_error(&mut handle, error));
            }

            for &v in &info_buf[3..] {
                // Search for the data
                if v != 0 {
                    stmt_type = v;
                    break;
                }
            }
        }

        let stmt_type = StmtType::try_from(stmt_type as u8).map_err(|_| {
            let error = FbError::from(format!("Invalid statement type: {}", stmt_type));
            self.drop_statement_after_prepare_error(&mut handle, error)
        })?;

        let needs_full_names = (0..xsqlda.sqld).any(|col| {
            let var = xsqlda.get_xsqlvar_mut(col as usize).unwrap();
            usize::min(var.aliasname_length as usize, var.aliasname.len()) >= 31
        });
        let needs_origins = (0..xsqlda.sqld).any(|col| {
            let var = xsqlda.get_xsqlvar_mut(col as usize).unwrap();
            u32::from((var.sqltype & !1) as u16) == ibase::SQL_ARRAY
        });
        let mut names = if needs_full_names || needs_origins {
            self.full_column_names(&mut handle, xsqlda.sqld as usize, needs_origins)
                .map_err(|error| self.drop_statement_after_prepare_error(&mut handle, error))?
        } else {
            Vec::new()
        };

        // Create the column buffers and set the xsqlda conercions
        let col_buffers = (0..xsqlda.sqld)
            .map(|col| {
                let xcol = xsqlda
                    .get_xsqlvar_mut(col as usize)
                    .ok_or_else(|| FbError::from("Error getting the xsqlvar"))?;

                let names = names
                    .get_mut(col as usize)
                    .map(std::mem::take)
                    .unwrap_or_default();
                let is_array = u32::from((xcol.sqltype & !1) as u16) == ibase::SQL_ARRAY;
                let mut buffer = if self.text_rows {
                    ColumnBuffer::from_xsqlvar_text(xcol, names.alias, &self.charset)?
                } else {
                    ColumnBuffer::from_xsqlvar_with_options(
                        xcol,
                        names.alias,
                        &self.charset,
                        self.exact_zoned_times,
                        self.exact_zoned_timestamps,
                    )?
                };
                if is_array {
                    buffer.set_array_origin(ArrayOrigin::from_qualified_names(
                        names.relation_schema,
                        names.relation.unwrap_or_default(),
                        names.field.unwrap_or_default(),
                    ));
                }
                Ok(buffer)
            })
            .collect::<Result<_, _>>()
            .map_err(|error| self.drop_statement_after_prepare_error(&mut handle, error))?;

        Ok((
            stmt_type,
            StmtHandleData {
                handle,
                xsqlda,
                col_buffers,
                blob_fetch: rsfbclient_core::BlobFetchMode::Eager,
            },
        ))
    }

    fn output_column_names(&self, stmt_handle: &Self::StmtHandle) -> Vec<String> {
        stmt_handle
            .col_buffers
            .iter()
            .map(|column| column.column_name().to_owned())
            .collect()
    }

    fn has_blob_output(&self, stmt: &Self::StmtHandle) -> bool {
        stmt.col_buffers.iter().any(|column| column.is_blob())
    }

    fn encode_text(&self, value: &str) -> Result<Vec<u8>, FbError> {
        self.charset.encode(value).map(|v| v.into_owned())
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
        let charset = self.charset.clone();
        rsfbclient_core::read_statement_descriptors(&charset, |request| {
            let mut buffer = vec![0u8; 16_384];
            if unsafe {
                self.ibase.isc_dsql_sql_info()(
                    &mut self.status[0],
                    &mut statement.handle,
                    request.len() as i16,
                    request.as_ptr().cast(),
                    buffer.len() as i16,
                    buffer.as_mut_ptr().cast(),
                )
            } != 0
            {
                return Err(self.status.as_error(&self.ibase));
            }
            Ok(buffer)
        })
    }

    fn statement_plan(
        &mut self,
        statement: &mut Self::StmtHandle,
    ) -> Result<rsfbclient_core::StmtPlan, FbError> {
        let charset = self.charset.clone();
        rsfbclient_core::read_statement_plan(&charset, |request| {
            // The buffer length is a `short`: a long explained plan fills it,
            // the server marks the answer truncated and each item is asked
            // again on its own.
            let mut buffer = vec![0u8; i16::MAX as usize];
            if unsafe {
                self.ibase.isc_dsql_sql_info()(
                    &mut self.status[0],
                    &mut statement.handle,
                    request.len() as i16,
                    request.as_ptr().cast(),
                    buffer.len() as i16,
                    buffer.as_mut_ptr().cast(),
                )
            } != 0
            {
                return Err(self.status.as_error(&self.ibase));
            }
            Ok(buffer)
        })
    }

    fn free_statement(
        &mut self,
        stmt_handle: &mut Self::StmtHandle,
        op: FreeStmtOp,
    ) -> Result<(), FbError> {
        unsafe {
            if self.ibase.isc_dsql_free_statement()(
                &mut self.status[0],
                &mut stmt_handle.handle,
                op as u16,
            ) != 0
            {
                return Err(self.status.as_error(&self.ibase));
            }
        }

        Ok(())
    }

    fn execute_cursor(
        &mut self,
        db_handle: &mut Self::DbHandle,
        tr_handle: &mut Self::TrHandle,
        stmt_handle: &mut Self::StmtHandle,
        params: Vec<SqlType>,
    ) -> Result<(), FbError> {
        stmt_handle.blob_fetch = self.blob_fetch;
        let params = Params::new(
            db_handle,
            tr_handle,
            &self.ibase,
            &mut self.status,
            &mut stmt_handle.handle,
            params,
            &self.charset,
        )?;

        unsafe {
            if self.ibase.isc_dsql_execute()(
                &mut self.status[0],
                tr_handle,
                &mut stmt_handle.handle,
                1,
                if let Some(xsqlda) = &params.xsqlda {
                    &**xsqlda
                } else {
                    ptr::null()
                },
            ) != 0
            {
                return Err(self.status.as_error(&self.ibase));
            }
        }

        // Just to make sure the params are not dropped too soon
        drop(params);

        Ok(())
    }

    fn execute(
        &mut self,
        db_handle: &mut Self::DbHandle,
        tr_handle: &mut Self::TrHandle,
        stmt_handle: &mut Self::StmtHandle,
        params: Vec<SqlType>,
    ) -> Result<usize, FbError> {
        self.execute_cursor(db_handle, tr_handle, stmt_handle, params)?;

        // Get the affected rows count
        let info_req = [ibase::isc_info_sql_records as std::os::raw::c_char];
        let mut info_buf = [0u8; 64];

        unsafe {
            if self.ibase.isc_dsql_sql_info()(
                &mut self.status[0],
                &mut stmt_handle.handle,
                info_req.len() as i16,
                &info_req[0],
                info_buf.len() as i16,
                info_buf.as_mut_ptr() as _,
            ) != 0
            {
                return Err(self.status.as_error(&self.ibase));
            }
        }

        let mut affected = 0;

        let mut data = Cursor::new(info_buf);

        if data.read_u8()? == ibase::isc_info_sql_records as u8 {
            let _info_buf_size = data.read_u16::<LittleEndian>()?;

            loop {
                match data.read_u8()? as u32 {
                    ibase::isc_info_req_select_count => {
                        // Not interested in the selected count
                        let len = data.read_u16::<LittleEndian>()? as usize;
                        let _selected = data.read_uint::<LittleEndian>(len)?;
                    }

                    ibase::isc_info_req_insert_count
                    | ibase::isc_info_req_update_count
                    | ibase::isc_info_req_delete_count => {
                        let len = data.read_u16::<LittleEndian>()? as usize;

                        affected += data.read_uint::<LittleEndian>(len)? as usize;
                    }

                    ibase::isc_info_end => {
                        break;
                    }

                    _ => return Err(FbError::from("Invalid affected rows response")),
                }
            }
        }

        Ok(affected as usize)
    }

    fn fetch(
        &mut self,
        db_handle: &mut Self::DbHandle,
        tr_handle: &mut Self::TrHandle,
        stmt_handle: &mut Self::StmtHandle,
    ) -> Result<Option<Vec<Column>>, FbError> {
        unsafe {
            let fetch_status = self.ibase.isc_dsql_fetch()(
                &mut self.status[0],
                &mut stmt_handle.handle,
                1,
                &*stmt_handle.xsqlda,
            );

            // 100 indicates that no more rows: http://docwiki.embarcadero.com/InterBase/2020/en/Isc_dsql_fetch()
            if fetch_status == 100 {
                return Ok(None);
            }

            if fetch_status != 0 {
                return Err(self.status.as_error(&self.ibase));
            };
        }

        let cols = stmt_handle
            .col_buffers
            .iter()
            .map(|cb| {
                cb.to_column(
                    db_handle,
                    tr_handle,
                    &self.ibase,
                    &self.charset,
                    stmt_handle.blob_fetch,
                )
            })
            .collect::<Result<_, _>>()?;

        Ok(Some(cols))
    }

    fn execute2(
        &mut self,
        db_handle: &mut Self::DbHandle,
        tr_handle: &mut Self::TrHandle,
        stmt_handle: &mut Self::StmtHandle,
        params: Vec<SqlType>,
    ) -> Result<Vec<Column>, FbError> {
        stmt_handle.blob_fetch = self.blob_fetch;
        let params = Params::new(
            db_handle,
            tr_handle,
            &self.ibase,
            &mut self.status,
            &mut stmt_handle.handle,
            params,
            &self.charset,
        )?;

        unsafe {
            if self.ibase.isc_dsql_execute2()(
                &mut self.status[0],
                tr_handle,
                &mut stmt_handle.handle,
                1,
                if let Some(xsqlda) = &params.xsqlda {
                    &**xsqlda
                } else {
                    ptr::null()
                },
                &*stmt_handle.xsqlda,
            ) != 0
            {
                return Err(self.status.as_error(&self.ibase));
            }
        }

        // Just to make sure the params are not dropped too soon
        drop(params);

        let rcol = stmt_handle
            .col_buffers
            .iter()
            .map(|cb| {
                cb.to_column(
                    db_handle,
                    tr_handle,
                    &self.ibase,
                    &self.charset,
                    stmt_handle.blob_fetch,
                )
            })
            .collect::<Result<_, _>>()?;

        Ok(rcol)
    }
}

impl<T: LinkageMarker> FirebirdClientDbEvents for NativeFbClient<T> {
    fn wait_for_event(
        &mut self,
        db_handle: &mut Self::DbHandle,
        name: String,
    ) -> Result<(), FbError> {
        let mut event_buffer = ptr::null_mut();
        let mut result_buffer = ptr::null_mut();

        let name = CString::new(name.clone()).unwrap();
        let len = unsafe {
            self.ibase.isc_event_block()(
                &mut event_buffer,
                &mut result_buffer,
                1,
                name.as_ptr() as *mut c_char,
            )
        };
        debug_assert!(!event_buffer.is_null() && !result_buffer.is_null());

        // Preparing the event_buffer. Yes, I need call the isc_wait_for_event
        // before call isc_wait_for_event.
        //
        // PHP example: https://github.com/FirebirdSQL/php-firebird/blob/b6c288326678f7b8613f5a7d0648ad010c67674c/ibase_events.c#L126
        {
            unsafe {
                if self.ibase.isc_wait_for_event()(
                    &mut self.status[0],
                    db_handle,
                    len as i16,
                    event_buffer,
                    result_buffer,
                ) != 0
                {
                    self.ibase.isc_free()(event_buffer);
                    self.ibase.isc_free()(result_buffer);

                    return Err(self.status.as_error(&self.ibase));
                }
            }

            unsafe {
                self.ibase.isc_event_counts()(
                    &mut self.status[0],
                    len as i16,
                    event_buffer,
                    result_buffer,
                );
            }
        }

        unsafe {
            if self.ibase.isc_wait_for_event()(
                &mut self.status[0],
                db_handle,
                len as i16,
                event_buffer,
                result_buffer,
            ) != 0
            {
                self.ibase.isc_free()(event_buffer);
                self.ibase.isc_free()(result_buffer);

                return Err(self.status.as_error(&self.ibase));
            }

            self.ibase.isc_free()(event_buffer);
            self.ibase.isc_free()(result_buffer);
        }

        Ok(())
    }
}

impl<T: LinkageMarker> NativeFbClient<T> {
    fn full_column_names(
        &mut self,
        handle: &mut NativeStmtHandle,
        count: usize,
        origins: bool,
    ) -> Result<Vec<crate::column::ColumnNames>, FbError> {
        let mut names: Vec<_> = (0..count)
            .map(|_| crate::column::ColumnNames::default())
            .collect();
        while let Some(start) = names.iter().position(|name| !name.complete(origins)) {
            let first = ((start + 1) as u16).to_le_bytes();
            let mut request = vec![
                ibase::isc_info_sql_sqlda_start as c_char,
                2,
                first[0] as c_char,
                first[1] as c_char,
                ibase::isc_info_sql_select as c_char,
                ibase::isc_info_sql_describe_vars as c_char,
                ibase::isc_info_sql_sqlda_seq as c_char,
                ibase::isc_info_sql_alias as c_char,
            ];
            if origins {
                request.extend([
                    ibase::isc_info_sql_relation as c_char,
                    ibase::isc_info_sql_relation_schema as c_char,
                    ibase::isc_info_sql_field as c_char,
                ]);
            }
            request.push(ibase::isc_info_sql_describe_end as c_char);
            let mut buffer = vec![0u8; 16_384];
            if unsafe {
                self.ibase.isc_dsql_sql_info()(
                    &mut self.status[0],
                    handle,
                    request.len() as i16,
                    request.as_ptr(),
                    buffer.len() as i16,
                    buffer.as_mut_ptr() as *mut c_char,
                )
            } != 0
            {
                return Err(self.status.as_error(&self.ibase));
            }
            let truncated = crate::column::parse_column_names(&buffer, &mut names, &self.charset)?;
            match names.iter().position(|name| !name.complete(origins)) {
                None => break,
                Some(next) if truncated && next > start => {}
                _ => return Err(
                    "Incomplete native column-name metadata; no progress while reading full names"
                        .into(),
                ),
            }
        }
        Ok(names)
    }
    /// Build the dpb and the connection string
    ///
    /// Used by attach database operations
    fn build_dpb(
        &mut self,
        config: &NativeFbAttachmentConfig,
        dialect: Dialect,
    ) -> Result<(Vec<u8>, String), FbError> {
        let user = &config.user;
        let mut password = None;
        let db_name = &config.db_name;

        let conn_string = match &config.remote {
            None => db_name.clone(),
            Some(remote_conf) => {
                password = Some(remote_conf.pass.as_str());
                format!(
                    "{}/{}:{}",
                    remote_conf.host.as_str(),
                    remote_conf.port,
                    db_name.as_str()
                )
            }
        };

        let dpb = {
            let mut dpb: Vec<u8> = Vec::with_capacity(64);

            dpb.extend(&[ibase::isc_dpb_version1 as u8]);

            // Rust connection strings are UTF-8, independently of the SQL charset.
            dpb.extend(&[ibase::isc_dpb_utf8_filename as u8, 0]);

            dpb.extend(&[ibase::isc_dpb_user_name as u8, user.len() as u8]);
            dpb.extend(user.bytes());

            if let Some(pass_str) = password {
                dpb.extend(&[ibase::isc_dpb_password as u8, pass_str.len() as u8]);
                dpb.extend(pass_str.bytes());
            };

            let setting = if self.local_engine_only && config.remote.is_none() {
                Some("Providers = Engine13, Engine12".to_owned())
            } else {
                self.wire_crypt
                    .map(|mode| format!("WireCrypt = {}", mode.as_str()))
            };
            if let Some(setting) = setting {
                dpb.extend_from_slice(&[ibase::isc_dpb_config as u8, setting.len() as u8]);
                dpb.extend_from_slice(setting.as_bytes());
            }

            let charset = self.charset.on_firebird.bytes();

            dpb.extend(&[ibase::isc_dpb_lc_ctype as u8, charset.len() as u8]);
            dpb.extend(charset);

            if let Some(role) = &config.role_name {
                dpb.extend(&[ibase::isc_dpb_sql_role_name as u8, role.len() as u8]);
                dpb.extend(role.bytes());
            }

            if let Some(search_path) = &config.search_path {
                append_dpb_search_path(&mut dpb, search_path)?;
            }

            dpb.extend(&[ibase::isc_dpb_sql_dialect as u8, 1 as u8]);
            dpb.extend(&[dialect as u8]);

            dpb
        };

        Ok((dpb, conn_string))
    }
}

fn append_dpb_search_path(dpb: &mut Vec<u8>, search_path: &str) -> Result<(), FbError> {
    let len = u8::try_from(search_path.len())
        .map_err(|_| "Search path exceeds 255 bytes in native DPB v1")?;
    dpb.extend_from_slice(&[ibase::isc_dpb_search_path as u8, len]);
    dpb.extend_from_slice(search_path.as_bytes());
    Ok(())
}

#[cfg(test)]
mod dpb_tests {
    use super::*;

    #[test]
    fn encodes_search_path_and_rejects_oversized_values() {
        let mut dpb = Vec::new();
        append_dpb_search_path(&mut dpb, "APP, PUBLIC").unwrap();
        let mut expected = vec![ibase::isc_dpb_search_path as u8, 11];
        expected.extend_from_slice(b"APP, PUBLIC");
        assert_eq!(dpb, expected);

        let too_long = "A".repeat(256);
        assert!(append_dpb_search_path(&mut Vec::new(), &too_long).is_err());
    }
}

#[repr(C)]
pub(crate) struct IscTeb {
    pub db_handle: *mut ibase::isc_db_handle,
    pub tpb_len: i32,
    pub tpb_ptr: *const u8,
}

impl<T: LinkageMarker> NativeFbClient<T> {
    fn begin_transaction_with_buffer(
        &mut self,
        db_handle: &mut NativeDbHandle,
        tpb: &[u8],
    ) -> Result<NativeTrHandle, FbError> {
        let mut handle = 0;

        unsafe {
            if self.ibase.isc_start_multiple()(
                &mut self.status[0],
                &mut handle,
                1,
                &mut IscTeb {
                    db_handle,
                    tpb_len: tpb.len() as i32,
                    tpb_ptr: tpb.as_ptr(),
                } as *mut _ as _,
            ) != 0
            {
                return Err(self.status.as_error(&self.ibase));
            }
        }

        // Assert that the handle is valid
        debug_assert_ne!(handle, 0);

        Ok(handle)
    }
}

impl StmtHandleData {
    pub(crate) fn has_output(&self) -> bool {
        self.xsqlda.sqld > 0
    }
}
