//!
//! Firebird Services API: server-side administration through the
//! `service_mgr` endpoint — the same channel the `gbak` and
//! `fbtracemgr` tools use.
//!
//! The Services API is separate from the SQL protocol: you attach to a
//! *service manager* rather than to a database, start an *action*
//! (backup, restore, ...) described by a service parameter block, and
//! then drain the action's output line by line with information
//! requests. Everything happens **on the server**: the database paths
//! and backup-file paths passed to [ServiceManager::backup] and
//! [ServiceManager::restore] are server paths, and the files they
//! produce are owned by the server process.
//!
//! Both clients can speak to the service manager: the native one
//! (`linking` or `dynamic_loading` features) through fbclient's
//! `isc_service_*` calls, and the pure Rust one (`pure_rust` feature)
//! through the `op_service_*` wire operations. The builder uses the native
//! client when it is compiled in, and the pure Rust one otherwise;
//! [ServiceManagerBuilder::pure_rust] chooses it explicitly.
//!
//! # Example
//!
//! ```rust,ignore
//! use rsfbclient::services::ServiceManager;
//!
//! let mut svc = ServiceManager::builder()
//!     .host("localhost")
//!     .user("SYSDBA")
//!     .pass("masterkey")
//!     .attach()?;
//!
//! println!("server version: {}", svc.server_version()?);
//!
//! // Verbose backup: gbak's log arrives through the closure, one
//! // line at a time, while the backup runs.
//! svc.backup_with_output(
//!     "/data/mydb.fdb",              // server path!
//!     "/data/mydb.fbk",              // server path!
//!     SvcBackupOptions::default(),
//!     |line| println!("gbak: {}", line),
//! )?;
//!
//! // Restore over an existing database.
//! let opts = SvcRestoreOptions {
//!     replace: true,
//!     ..SvcRestoreOptions::default()
//! };
//! svc.restore("/data/mydb.fbk", "/data/mydb-copy.fdb", opts)?;
//! ```

use rsfbclient_core::{ibase, services, FbError};

pub use rsfbclient_core::services::{
    LimboAction, LimboAdvice, LimboParticipant, LimboState, LimboTransaction, SvcAccessMode,
    SvcInfoItem, SvcLineReply, SvcNbakKeep, SvcNbakOptions, SvcProperties, SvcRepairOptions,
    SvcReplicaMode, SvcReserveSpace, SvcShutdownKind, SvcShutdownMode, SvcStatsOptions, SvcUser,
    SvcValidateOptions, SvcWriteMode,
};

/// What [`ServiceManager::server_info`] reports.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SvcServerInfo {
    /// `LI-V5.0.1.1469 Firebird 5.0`
    pub version: String,
    /// `Firebird/Linux/AMD/Intel/x64`
    pub implementation: Option<String>,
    /// `isc_info_svc_capabilities` bit mask (architecture hints).
    pub capabilities: Option<u32>,
    /// Firebird root directory (SYSDBA only).
    pub root_dir: Option<String>,
    /// Lock file directory (SYSDBA only).
    pub lock_dir: Option<String>,
    /// Message file directory (SYSDBA only).
    pub msg_dir: Option<String>,
    /// Security database path (SYSDBA only).
    pub security_db: Option<String>,
    /// Attachments the service process can see (SuperServer: all of them).
    pub attachments: Option<u32>,
    /// Databases attached in that process.
    pub databases: Option<Vec<String>>,
}

#[cfg(feature = "linking")]
use rsfbclient_native::DynLink;
#[cfg(feature = "dynamic_loading")]
use rsfbclient_native::DynLoad;
#[cfg(feature = "native_client")]
use rsfbclient_native::NativeServiceManager;
#[cfg(feature = "pure_rust")]
use rsfbclient_rust::RustServiceManager;

/// Options for [ServiceManager::backup] /
/// [ServiceManager::backup_with_output]. Default options match `gbak`.
#[derive(Clone, Default)]
pub struct SvcBackupOptions {
    /// Back up metadata only, no table data (`gbak -m`)
    pub metadata_only: bool,
    /// Ignore checksum errors while reading (`gbak -ig`)
    pub ignore_checksums: bool,
    /// Ignore in-limbo transactions (`gbak -l`)
    pub ignore_limbo: bool,
    /// Do not run garbage collection during the backup (`gbak -g`);
    /// commonly enabled for faster backups of busy databases
    pub no_garbage_collect: bool,
    /// Firebird regular expression selecting tables whose data is backed up.
    /// Requires Firebird 4 or later.
    pub include_data: Option<String>,
    /// Firebird regular expression excluding table data from the backup.
    pub skip_data: Option<String>,
    /// Firebird regular expression selecting schemas whose table data is backed up.
    /// Requires Firebird 6 or later.
    pub include_schema_data: Option<String>,
    /// Firebird regular expression excluding schemas' table data from the backup.
    /// Requires Firebird 6 or later.
    pub skip_schema_data: Option<String>,
    /// Number of workers to use. Requires Firebird 5 or later.
    pub parallel_workers: Option<u32>,
    /// Use fast-path backup (`isc_spb_bkp_fast_path`). Requires Firebird 6 or later.
    pub fast_path: bool,
}

/// Options for [ServiceManager::restore] /
/// [ServiceManager::restore_with_output].
#[derive(Clone, Default)]
pub struct SvcRestoreOptions {
    /// Replace the target database if it already exists (`gbak -rep`).
    /// When `false` (the default) the restore fails if the target
    /// exists — the safe behaviour, same as `gbak -c`.
    pub replace: bool,
    /// Page size of the restored database (`gbak -p`); `None` keeps
    /// the page size recorded in the backup
    pub page_size: Option<u32>,
    /// Firebird regular expression selecting tables whose data is restored.
    /// Requires Firebird 4 or later.
    pub include_data: Option<String>,
    /// Firebird regular expression excluding table data from the restore.
    pub skip_data: Option<String>,
    /// Firebird regular expression selecting schemas whose table data is restored.
    /// Requires Firebird 6 or later.
    pub include_schema_data: Option<String>,
    /// Firebird regular expression excluding schemas' table data from the restore.
    /// Requires Firebird 6 or later.
    pub skip_schema_data: Option<String>,
    /// Number of workers to use. Requires Firebird 5 or later.
    pub parallel_workers: Option<u32>,
    /// Restore every index inactive (`gbak -i`): a salvage restore whose
    /// unique or foreign keys would otherwise fail on damaged data.
    pub deactivate_indexes: bool,
    /// Do not recreate shadow files (`gbak -k`).
    pub no_shadow: bool,
    /// Commit after each table (`gbak -o`), so one table that cannot be
    /// restored does not lose the others.
    pub one_at_a_time: bool,
    /// Use fast-path restore (`isc_spb_res_fast_path`). Requires Firebird 6 or later.
    pub fast_path: bool,
    /// Server path to a tablespace mapping file (`gbak -ts_mapping`, Firebird 6+).
    pub tablespace_mapping_file: Option<String>,
    /// Explicit tablespace path mappings (`isc_spb_res_ts_path`, Firebird 6+).
    pub tablespace_paths: Vec<String>,
    /// Restore tablespaces to their original paths (`isc_spb_res_ts_org_paths`, Firebird 6+).
    pub tablespace_original_paths: bool,
}

/// Builder for a [ServiceManager] attachment.
///
/// Mirrors the connection builders in miniature: host/port/user/pass
/// plus the choice between the dynamically linked fbclient (the
/// default when the `linking` feature is on) and a dynamically loaded
/// one ([ServiceManagerBuilder::with_dyn_load]).
#[derive(Clone)]
pub struct ServiceManagerBuilder {
    host: String,
    port: u16,
    user: String,
    pass: String,
    lib_path: Option<String>,
    #[cfg(feature = "native_client")]
    wire_crypt: Option<rsfbclient_native::WireCrypt>,
    role: Option<String>,
    expected_db: Option<String>,
    pure_rust: bool,
}

impl Default for ServiceManagerBuilder {
    fn default() -> Self {
        Self {
            host: "localhost".to_string(),
            port: 3050,
            user: "SYSDBA".to_string(),
            pass: "masterkey".to_string(),
            lib_path: None,
            #[cfg(feature = "native_client")]
            wire_crypt: None,
            role: None,
            expected_db: None,
            pure_rust: false,
        }
    }
}

impl ServiceManagerBuilder {
    /// Hostname or IP of the server. Default: `localhost`
    pub fn host<S: Into<String>>(&mut self, host: S) -> &mut Self {
        self.host = host.into();
        self
    }

    /// TCP port of the server. Default: `3050`
    pub fn port(&mut self, port: u16) -> &mut Self {
        self.port = port;
        self
    }

    /// User name. Default: `SYSDBA`
    pub fn user<S: Into<String>>(&mut self, user: S) -> &mut Self {
        self.user = user.into();
        self
    }

    /// Password. Default: `masterkey`
    pub fn pass<S: Into<String>>(&mut self, pass: S) -> &mut Self {
        self.pass = pass.into();
        self
    }

    #[cfg(feature = "native_client")]
    /// Override wire encryption for this service attachment, preserving the
    /// native client configuration when no override is specified.
    pub fn wire_crypt(&mut self, mode: rsfbclient_native::WireCrypt) -> &mut Self {
        self.wire_crypt = Some(mode);
        self
    }

    /// SQL role used by service actions that operate on a database.
    /// Use Firebird utility role syntax (including quotes for case-sensitive names).
    /// This does not grant service-manager administration privileges.
    pub fn role<S: Into<String>>(&mut self, role: S) -> &mut Self {
        self.role = Some(role.into());
        self
    }

    /// The database the coming actions concern (`isc_spb_expected_db`), for
    /// servers whose security database is chosen per database
    /// (`SecurityDatabase` in databases.conf).
    pub fn expected_db<S: Into<String>>(&mut self, db: S) -> &mut Self {
        self.expected_db = Some(db.into());
        self
    }

    /// Use the pure Rust wire client (requires the `pure_rust` feature),
    /// even when a native client is compiled in.
    pub fn pure_rust(&mut self) -> &mut Self {
        self.pure_rust = true;
        self
    }

    /// Load the fbclient library from this path at runtime instead of
    /// using the dynamically linked one (requires the
    /// `dynamic_loading` feature).
    pub fn with_dyn_load<S: Into<String>>(&mut self, lib_path: S) -> &mut Self {
        self.lib_path = Some(lib_path.into());
        self
    }

    /// Attach to the server's service manager.
    pub fn attach(&self) -> Result<ServiceManager, FbError> {
        let extra = build_attach_extras(self.role.as_deref(), self.expected_db.as_deref())?;
        let native_wanted = self.lib_path.is_some() || cfg!(feature = "linking");
        if self.pure_rust || !native_wanted {
            #[cfg(feature = "pure_rust")]
            {
                let inner = RustServiceManager::attach(
                    &self.host, self.port, &self.user, &self.pass, &extra,
                )?;
                return Ok(ServiceManager {
                    inner: SvcContainer::PureRust(Box::new(inner)),
                });
            }
            #[cfg(not(feature = "pure_rust"))]
            if self.pure_rust {
                return Err(FbError::from(
                    "pure_rust() requires the 'pure_rust' feature",
                ));
            }
        }
        #[cfg(feature = "native_client")]
        {
            self.attach_native(&extra)
        }
        #[cfg(not(feature = "native_client"))]
        Err(FbError::from(
            "The Services API needs the 'linking', 'dynamic_loading' or 'pure_rust' feature",
        ))
    }

    #[cfg(feature = "native_client")]
    fn attach_native(&self, extra: &[u8]) -> Result<ServiceManager, FbError> {
        let mut spb = build_attach_spb(&self.user, &self.pass)?;
        spb.extend_from_slice(extra);
        if let Some(mode) = self.wire_crypt {
            let setting = format!("WireCrypt = {}", mode.as_str());
            spb.extend_from_slice(&[ibase::isc_spb_config as u8, setting.len() as u8]);
            spb.extend_from_slice(setting.as_bytes());
        }

        match &self.lib_path {
            None => {
                #[cfg(feature = "linking")]
                {
                    let inner = NativeServiceManager::<DynLink>::attach_dyn_link(
                        &self.host, self.port, &spb,
                    )?;
                    Ok(ServiceManager {
                        inner: SvcContainer::Linking(inner),
                    })
                }
                #[cfg(not(feature = "linking"))]
                Err(FbError::from(
                    "The 'linking' feature is disabled; use with_dyn_load() to load a client library by path",
                ))
            }
            Some(lib_path) => {
                #[cfg(feature = "dynamic_loading")]
                {
                    let inner = NativeServiceManager::<DynLoad>::attach_dyn_load(
                        lib_path, &self.host, self.port, &spb,
                    )?;
                    Ok(ServiceManager {
                        inner: SvcContainer::DynLoad(inner),
                    })
                }
                #[cfg(not(feature = "dynamic_loading"))]
                {
                    let _ = lib_path;
                    Err(FbError::from(
                        "with_dyn_load() requires the 'dynamic_loading' feature",
                    ))
                }
            }
        }
    }
}

enum SvcContainer {
    #[cfg(feature = "linking")]
    Linking(NativeServiceManager<DynLink>),
    #[cfg(feature = "dynamic_loading")]
    DynLoad(NativeServiceManager<DynLoad>),
    #[cfg(feature = "pure_rust")]
    PureRust(Box<RustServiceManager>),
}

/// An attachment to a Firebird server's service manager.
///
/// Obtained through [ServiceManager::builder]. Detaches on drop.
pub struct ServiceManager {
    inner: SvcContainer,
}

impl ServiceManager {
    /// Start building a service manager attachment.
    pub fn builder() -> ServiceManagerBuilder {
        ServiceManagerBuilder::default()
    }

    /// The server version string, e.g. `LI-V4.0.2.2816 Firebird 4.0`.
    pub fn server_version(&mut self) -> Result<String, FbError> {
        let receive = [ibase::isc_info_svc_server_version as u8];
        let mut buffer = [0u8; 1024];
        self.query(&[], &receive, &mut buffer)?;

        if buffer[0] != ibase::isc_info_svc_server_version as u8 {
            return Err(FbError::from("Unexpected service version reply"));
        }
        let len = u16::from_le_bytes([buffer[1], buffer[2]]) as usize;
        Ok(String::from_utf8_lossy(&buffer[3..3 + len]).to_string())
    }

    /// Run a `gbak`-style backup of `db_name` (a SERVER path) into
    /// `backup_file` (also a SERVER path), blocking until it finishes.
    ///
    /// The service's output is drained and discarded; use
    /// [ServiceManager::backup_with_output] to receive it.
    pub fn backup(
        &mut self,
        db_name: &str,
        backup_file: &str,
        options: SvcBackupOptions,
    ) -> Result<(), FbError> {
        self.backup_with_output(db_name, backup_file, options, |_| {})
    }

    /// Like [ServiceManager::backup], but streams the verbose `gbak`
    /// log through `on_line`, one line at a time, while the backup
    /// runs.
    pub fn backup_with_output<F: FnMut(&str)>(
        &mut self,
        db_name: &str,
        backup_file: &str,
        options: SvcBackupOptions,
        on_line: F,
    ) -> Result<(), FbError> {
        let req = backup_request(db_name, backup_file, &options)?;

        self.start(&req)?;
        self.drain_output(on_line)
    }

    /// Restore `backup_file` (a SERVER path) into `db_name` (also a
    /// SERVER path), blocking until it finishes.
    ///
    /// With the default options the restore fails if `db_name` already
    /// exists; set [SvcRestoreOptions::replace] to overwrite it.
    pub fn restore(
        &mut self,
        backup_file: &str,
        db_name: &str,
        options: SvcRestoreOptions,
    ) -> Result<(), FbError> {
        self.restore_with_output(backup_file, db_name, options, |_| {})
    }

    /// Like [ServiceManager::restore], but streams the verbose `gbak`
    /// log through `on_line`.
    pub fn restore_with_output<F: FnMut(&str)>(
        &mut self,
        backup_file: &str,
        db_name: &str,
        options: SvcRestoreOptions,
        on_line: F,
    ) -> Result<(), FbError> {
        let req = restore_request(backup_file, db_name, &options)?;

        self.start(&req)?;
        self.drain_output(on_line)
    }

    /// Detach from the service manager. Also called automatically on
    /// drop.
    pub fn detach(&mut self) -> Result<(), FbError> {
        match &mut self.inner {
            #[cfg(feature = "linking")]
            SvcContainer::Linking(s) => s.detach(),
            #[cfg(feature = "dynamic_loading")]
            SvcContainer::DynLoad(s) => s.detach(),
            #[cfg(feature = "pure_rust")]
            SvcContainer::PureRust(s) => s.detach(),
        }
    }

    /// Start a raw service action: `request` is the action byte followed by
    /// its arguments (`isc_service_start`'s request buffer). Read its output
    /// with [ServiceManager::query].
    pub fn start(&mut self, request: &[u8]) -> Result<(), FbError> {
        match &mut self.inner {
            #[cfg(feature = "linking")]
            SvcContainer::Linking(s) => s.start(request),
            #[cfg(feature = "dynamic_loading")]
            SvcContainer::DynLoad(s) => s.start(request),
            #[cfg(feature = "pure_rust")]
            SvcContainer::PureRust(s) => s.start(request),
        }
    }

    /// Raw service query (`isc_service_query`): the reply to the `receive`
    /// items is written into `buffer`.
    pub fn query(&mut self, send: &[u8], receive: &[u8], buffer: &mut [u8]) -> Result<(), FbError> {
        match &mut self.inner {
            #[cfg(feature = "linking")]
            SvcContainer::Linking(s) => s.query(send, receive, buffer),
            #[cfg(feature = "dynamic_loading")]
            SvcContainer::DynLoad(s) => s.query(send, receive, buffer),
            #[cfg(feature = "pure_rust")]
            SvcContainer::PureRust(s) => s.query(send, receive, buffer),
        }
    }

    /// Raw service query returning the reply bytes. The buffer offered is the
    /// largest the native API's 16-bit lengths allow.
    pub fn info(&mut self, send: &[u8], receive: &[u8]) -> Result<Vec<u8>, FbError> {
        let mut buffer = vec![0u8; 32000];
        self.query(send, receive, &mut buffer)?;
        Ok(buffer)
    }

    /// Ask for `receive` items and decode the reply.
    pub fn info_items(&mut self, receive: &[u8]) -> Result<Vec<SvcInfoItem>, FbError> {
        let raw = self.info(&[], receive)?;
        Ok(services::parse_svc_items(&raw))
    }

    fn info_text(&mut self, tag: u32) -> Result<Option<String>, FbError> {
        let items = self.info_items(&[tag as u8])?;
        Ok(items.into_iter().find_map(|item| match item {
            SvcInfoItem::Text { tag: t, text } if t == tag as u8 => Some(text),
            _ => None,
        }))
    }

    /// What the server says about itself. The SYSDBA-only items
    /// (directories, security database, attached databases) come back `None`
    /// for another user instead of failing the whole call.
    pub fn server_info(&mut self) -> Result<SvcServerInfo, FbError> {
        let version = self.server_version()?;
        let implementation = self.info_text(ibase::isc_info_svc_implementation)?;
        let capabilities = self
            .info_items(&[ibase::isc_info_svc_capabilities as u8])
            .ok()
            .and_then(|items| {
                items.into_iter().find_map(|item| match item {
                    SvcInfoItem::Number { value, .. } => Some(value),
                    _ => None,
                })
            });
        let root_dir = self.info_text(ibase::isc_info_svc_get_env).ok().flatten();
        let lock_dir = self
            .info_text(ibase::isc_info_svc_get_env_lock)
            .ok()
            .flatten();
        let msg_dir = self
            .info_text(ibase::isc_info_svc_get_env_msg)
            .ok()
            .flatten();
        let security_db = self
            .info_text(ibase::isc_info_svc_user_dbpath)
            .ok()
            .flatten();
        let (attachments, databases) = self
            .info_items(&[ibase::isc_info_svc_svr_db_info as u8])
            .ok()
            .and_then(|items| {
                items.into_iter().find_map(|item| match item {
                    SvcInfoItem::ServerDbInfo {
                        attachments, names, ..
                    } => Some((Some(attachments), Some(names))),
                    _ => None,
                })
            })
            .unwrap_or((None, None));
        Ok(SvcServerInfo {
            version,
            implementation,
            capabilities,
            root_dir,
            lock_dir,
            msg_dir,
            security_db,
            attachments,
            databases,
        })
    }

    /// Is the started action still running (`isc_info_svc_running`)?
    pub fn is_running(&mut self) -> Result<bool, FbError> {
        let items = self.info_items(&[ibase::isc_info_svc_running as u8])?;
        Ok(items
            .iter()
            .any(|item| matches!(item, SvcInfoItem::Number { value, .. } if *value != 0)))
    }

    /// One line of the running action's output. With a timeout the call
    /// returns [`SvcLineReply::Timeout`] after that many seconds of silence
    /// instead of blocking, which keeps a caller responsive on an action that
    /// prints nothing for a long time (sweep, validate, properties).
    pub fn next_line(&mut self, timeout_seconds: Option<u16>) -> Result<SvcLineReply, FbError> {
        let send = timeout_seconds
            .map(services::svc_timeout_send_items)
            .unwrap_or_default();
        let mut buffer = vec![0u8; 8192];
        self.query(&send, &[ibase::isc_info_svc_line as u8], &mut buffer)?;
        Ok(services::parse_svc_line_reply(&buffer))
    }

    /// Drain the running action's output as raw bytes
    /// (`isc_info_svc_to_eof`), chunk by chunk, until the server reports the
    /// end. For the server log and other output too long for lines.
    pub fn read_to_eof<F: FnMut(&[u8])>(&mut self, mut on_chunk: F) -> Result<(), FbError> {
        loop {
            let raw = self.info(&[], &[ibase::isc_info_svc_to_eof as u8])?;
            let chunk = services::parse_svc_to_eof(&raw);
            if !chunk.data.is_empty() {
                on_chunk(&chunk.data);
            }
            if !chunk.more {
                return Ok(());
            }
        }
    }

    /// `gfix -list`: the limbo transactions of `db_name` (a SERVER path or
    /// alias), with their participants and the engine's advice.
    pub fn limbo_list(&mut self, db_name: &str) -> Result<Vec<LimboTransaction>, FbError> {
        self.start(&services::limbo_list_request(db_name))?;
        let mut payload = Vec::new();
        // The list can be split across replies at any byte; an empty payload
        // says it is over.
        for _ in 0..1024 {
            let raw = self.info(&[], &[ibase::isc_info_svc_limbo_trans as u8])?;
            let mut got = false;
            for item in services::parse_svc_items(&raw) {
                if let SvcInfoItem::Bytes { tag, data } = item {
                    if tag == ibase::isc_info_svc_limbo_trans as u8 && !data.is_empty() {
                        payload.extend_from_slice(&data);
                        got = true;
                    }
                }
            }
            if !got {
                break;
            }
        }
        Ok(services::parse_limbo_list(&payload))
    }

    /// Poll `isc_info_svc_line` until the running action's output is
    /// exhausted — the same loop `gbak -se` runs. Each drained line is
    /// handed to `on_line`.
    fn drain_output<F: FnMut(&str)>(&mut self, mut on_line: F) -> Result<(), FbError> {
        let receive = [ibase::isc_info_svc_line as u8];
        loop {
            let mut buffer = [0u8; 4096];
            self.query(&[], &receive, &mut buffer)?;

            if buffer[0] != ibase::isc_info_svc_line as u8 {
                // isc_info_end or anything unexpected: the action is over
                return Ok(());
            }
            let len = u16::from_le_bytes([buffer[1], buffer[2]]) as usize;
            if len == 0 {
                // an empty line ends the stream
                return Ok(());
            }
            on_line(&String::from_utf8_lossy(&buffer[3..3 + len]));
        }
    }
}

/// Version-2 attach SPB: version tags + credentials, each argument a
/// tag byte, a ONE-byte length and the bytes.
#[cfg(feature = "native_client")]
fn build_attach_spb(user: &str, pass: &str) -> Result<Vec<u8>, FbError> {
    let mut spb = vec![
        ibase::isc_spb_version as u8,
        ibase::isc_spb_current_version as u8,
    ];
    spb.push(ibase::isc_spb_user_name as u8);
    spb.push(user.len() as u8);
    spb.extend_from_slice(user.as_bytes());
    spb.push(ibase::isc_spb_password as u8);
    spb.push(pass.len() as u8);
    spb.extend_from_slice(pass.as_bytes());
    Ok(spb)
}

/// Attach arguments other than the credentials, shared by both clients:
/// the utility role and the expected database, each a tag, a ONE-byte
/// length and the bytes. Unset or empty values add nothing.
fn build_attach_extras(role: Option<&str>, expected_db: Option<&str>) -> Result<Vec<u8>, FbError> {
    let mut spb = Vec::new();
    for (tag, value, what) in [
        (ibase::isc_spb_sql_role_name, role, "role name"),
        (ibase::isc_spb_expected_db, expected_db, "expected database"),
    ] {
        if let Some(value) = value.filter(|value| !value.is_empty()) {
            let length = u8::try_from(value.len()).map_err(|_| {
                FbError::from(format!("Services API {what} exceeds the attach SPB limit"))
            })?;
            spb.extend_from_slice(&[tag as u8, length]);
            spb.extend_from_slice(value.as_bytes());
        }
    }
    Ok(spb)
}

/// The start request of a verbose backup of `db_name` into `backup_file`
/// (both SERVER paths). [ServiceManager::backup_with_output] sends it and
/// drains the output; a caller that wants to poll the action itself (with
/// [ServiceManager::next_line] and a timeout, say) can [ServiceManager::start]
/// it instead.
pub fn backup_request(
    db_name: &str,
    backup_file: &str,
    options: &SvcBackupOptions,
) -> Result<Vec<u8>, FbError> {
    let mut flags = 0u32;
    if options.metadata_only {
        flags |= ibase::isc_spb_bkp_metadata_only;
    }
    if options.ignore_checksums {
        flags |= ibase::isc_spb_bkp_ignore_checksums;
    }
    if options.ignore_limbo {
        flags |= ibase::isc_spb_bkp_ignore_limbo;
    }
    if options.no_garbage_collect {
        flags |= ibase::isc_spb_bkp_no_garbage_collect;
    }
    if options.fast_path {
        flags |= ibase::isc_spb_bkp_fast_path;
    }

    let mut req = vec![ibase::isc_action_svc_backup as u8];
    push_string_arg(&mut req, ibase::isc_spb_dbname as u8, db_name)?;
    push_string_arg(&mut req, ibase::isc_spb_bkp_file as u8, backup_file)?;
    push_u32_arg(&mut req, ibase::isc_spb_options as u8, flags);
    push_data_options(
        &mut req,
        options.include_data.as_deref(),
        options.skip_data.as_deref(),
        options.include_schema_data.as_deref(),
        options.skip_schema_data.as_deref(),
        options.parallel_workers,
    )?;
    req.push(ibase::isc_spb_verbose as u8);
    Ok(req)
}

/// The start request of a verbose restore of `backup_file` into `db_name`
/// (both SERVER paths). See [backup_request].
pub fn restore_request(
    backup_file: &str,
    db_name: &str,
    options: &SvcRestoreOptions,
) -> Result<Vec<u8>, FbError> {
    let mut flags = if options.replace {
        ibase::isc_spb_res_replace
    } else {
        ibase::isc_spb_res_create
    };
    if options.deactivate_indexes {
        flags |= ibase::isc_spb_res_deactivate_idx;
    }
    if options.no_shadow {
        flags |= ibase::isc_spb_res_no_shadow;
    }
    if options.one_at_a_time {
        flags |= ibase::isc_spb_res_one_at_a_time;
    }
    if options.fast_path {
        flags |= ibase::isc_spb_res_fast_path;
    }
    if options.tablespace_original_paths {
        flags |= ibase::isc_spb_res_ts_org_paths;
    }

    let mut req = vec![ibase::isc_action_svc_restore as u8];
    push_string_arg(&mut req, ibase::isc_spb_bkp_file as u8, backup_file)?;
    push_string_arg(&mut req, ibase::isc_spb_dbname as u8, db_name)?;
    push_u32_arg(&mut req, ibase::isc_spb_options as u8, flags);
    if let Some(page_size) = options.page_size {
        push_u32_arg(&mut req, ibase::isc_spb_res_page_size as u8, page_size);
    }
    push_data_options(
        &mut req,
        options.include_data.as_deref(),
        options.skip_data.as_deref(),
        options.include_schema_data.as_deref(),
        options.skip_schema_data.as_deref(),
        options.parallel_workers,
    )?;
    if let Some(mapping) = options
        .tablespace_mapping_file
        .as_deref()
        .filter(|s| !s.is_empty())
    {
        push_string_arg(&mut req, ibase::isc_spb_res_ts_mapping_file as u8, mapping)?;
    }
    for ts_path in &options.tablespace_paths {
        if !ts_path.is_empty() {
            push_string_arg(&mut req, ibase::isc_spb_res_ts_path as u8, ts_path)?;
        }
    }
    req.push(ibase::isc_spb_verbose as u8);
    Ok(req)
}

/// Start-request string argument: tag, TWO-byte little-endian length,
/// bytes. (Attach and start blocks use different length encodings —
/// one of the classic Services API traps.)
fn push_string_arg(req: &mut Vec<u8>, tag: u8, value: &str) -> Result<(), FbError> {
    let length = u16::try_from(value.len())
        .map_err(|_| FbError::from("Services API string exceeds the start SPB limit"))?;
    if value.contains('\0') {
        return Err("Services API strings cannot contain NUL bytes".into());
    }
    req.push(tag);
    req.extend_from_slice(&length.to_le_bytes());
    req.extend_from_slice(value.as_bytes());
    Ok(())
}

/// Start-request numeric argument: tag + four-byte little-endian value.
fn push_u32_arg(req: &mut Vec<u8>, tag: u8, value: u32) {
    req.push(tag);
    req.extend_from_slice(&value.to_le_bytes());
}

/// Backup and restore share these data-filtering and worker tags.
fn push_data_options(
    req: &mut Vec<u8>,
    include_data: Option<&str>,
    skip_data: Option<&str>,
    include_schema_data: Option<&str>,
    skip_schema_data: Option<&str>,
    parallel_workers: Option<u32>,
) -> Result<(), FbError> {
    for (tag, pattern) in [
        (ibase::isc_spb_bkp_include_data, include_data),
        (ibase::isc_spb_bkp_skip_data, skip_data),
        (ibase::isc_spb_bkp_include_schema_data, include_schema_data),
        (ibase::isc_spb_bkp_skip_schema_data, skip_schema_data),
    ] {
        if let Some(pattern) = pattern.filter(|pattern| !pattern.is_empty()) {
            push_string_arg(req, tag as u8, pattern)?;
        }
    }
    if let Some(workers) = parallel_workers {
        if workers == 0 {
            return Err("The number of backup or restore workers must be positive".into());
        }
        push_u32_arg(req, ibase::isc_spb_bkp_parallel_workers as u8, workers);
    }
    Ok(())
}

#[cfg(test)]
mod attach_role_tests {
    use super::*;

    #[test]
    fn unset_and_empty_roles_add_nothing() {
        assert!(build_attach_extras(None, None).unwrap().is_empty());
        assert!(build_attach_extras(Some(""), Some("")).unwrap().is_empty());
    }

    #[test]
    fn role_uses_byte_length_and_preserves_utility_quoting() {
        let role = "\"Роль\"";
        let spb = build_attach_extras(Some(role), None).unwrap();
        assert_eq!(
            &spb[..2],
            &[ibase::isc_spb_sql_role_name as u8, role.len() as u8]
        );
        assert_eq!(&spb[2..], role.as_bytes());
        assert!(build_attach_extras(Some(&"r".repeat(255)), None).is_ok());
        assert!(build_attach_extras(Some(&"r".repeat(256)), None).is_err());
        // The limit is bytes, even if the role contains fewer than 256 chars.
        assert!(build_attach_extras(Some(&"Ж".repeat(128)), None).is_err());
    }

    #[test]
    fn expected_db_follows_the_role() {
        let spb = build_attach_extras(Some("R"), Some("/d/a.fdb")).unwrap();
        let mut expected = vec![ibase::isc_spb_sql_role_name as u8, 1, b'R'];
        expected.extend_from_slice(&[ibase::isc_spb_expected_db as u8, 8]);
        expected.extend_from_slice(b"/d/a.fdb");
        assert_eq!(spb, expected);
    }
}

#[cfg(test)]
mod restore_request_tests {
    use super::*;

    /// The `isc_spb_options` value of a restore request.
    fn options_of(req: &[u8]) -> u32 {
        // action, bkp_file (tag + u16 len + 8), dbname (tag + u16 len + 8)
        let at = 1 + 3 + 8 + 3 + 8;
        assert_eq!(req[at], ibase::isc_spb_options as u8);
        u32::from_le_bytes(req[at + 1..at + 5].try_into().unwrap())
    }

    #[test]
    fn default_restore_creates_and_keeps_indexes_active() {
        let req = restore_request("/d/a.fbk", "/d/b.fdb", &SvcRestoreOptions::default()).unwrap();
        assert_eq!(options_of(&req), ibase::isc_spb_res_create);
    }

    #[test]
    fn salvage_flags_are_combined_with_replace() {
        let options = SvcRestoreOptions {
            replace: true,
            deactivate_indexes: true,
            no_shadow: true,
            one_at_a_time: true,
            ..Default::default()
        };
        let req = restore_request("/d/a.fbk", "/d/b.fdb", &options).unwrap();
        assert_eq!(
            options_of(&req),
            ibase::isc_spb_res_replace
                | ibase::isc_spb_res_deactivate_idx
                | ibase::isc_spb_res_no_shadow
                | ibase::isc_spb_res_one_at_a_time
        );
    }

    #[test]
    fn fb6_schema_tablespace_and_fast_path_options_encode() {
        let bkp = backup_request(
            "/d/a.fdb",
            "/d/a.fbk",
            &SvcBackupOptions {
                include_schema_data: Some("APP".into()),
                skip_schema_data: Some("AUDIT".into()),
                fast_path: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(options_of(&bkp), ibase::isc_spb_bkp_fast_path);
        assert!(bkp.windows(6).any(|w| w
            == [
                ibase::isc_spb_bkp_include_schema_data as u8,
                3,
                0,
                b'A',
                b'P',
                b'P'
            ]));
        assert!(bkp.windows(8).any(|w| {
            w == [
                ibase::isc_spb_bkp_skip_schema_data as u8,
                5,
                0,
                b'A',
                b'U',
                b'D',
                b'I',
                b'T',
            ]
        }));

        let res = restore_request(
            "/d/a.fbk",
            "/d/b.fdb",
            &SvcRestoreOptions {
                include_schema_data: Some("APP".into()),
                fast_path: true,
                tablespace_mapping_file: Some("/d/ts.map".into()),
                tablespace_paths: vec!["TS1=/d/ts1.fdb".into()],
                tablespace_original_paths: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            options_of(&res),
            ibase::isc_spb_res_create
                | ibase::isc_spb_res_fast_path
                | ibase::isc_spb_res_ts_org_paths
        );
        let mut ts_map = vec![ibase::isc_spb_res_ts_mapping_file as u8, 9, 0];
        ts_map.extend_from_slice(b"/d/ts.map");
        assert!(res.windows(ts_map.len()).any(|w| w == ts_map));
        let mut ts_path = vec![ibase::isc_spb_res_ts_path as u8, 14, 0];
        ts_path.extend_from_slice(b"TS1=/d/ts1.fdb");
        assert!(res.windows(ts_path.len()).any(|w| w == ts_path));
    }
}
