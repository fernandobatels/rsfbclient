//!
//! Rust Firebird Client
//!
//! # How to use it
//!
//! ### 1. Start by choosing the lib variation you want
//! ```rust,ignore
//! // To use the offcial ('native') Firebird client .dll/.so/.dylib
//! // (needs to find dll at build time)
//! rsfbclient::builder_native().with_dyn_link()
//! // Or using dynamic loading
//! rsfbclient::builder_native().with_dyn_load("/my/firebird/here/lib/libfbclient.so")
//! // Or using the pure rust implementation
//! rsfbclient::builder_pure_rust()
//! ```
//!
//! ### 2. Set your connection params
//! ```rust,ignore
//! // For a remote server, using a dynamically linked native client
//! let mut conn = rsfbclient::builder_native()
//!     .with_dyn_link()
//!     .with_remote()
//!     .host("my.host.com.br")
//!     .db_name("awesome.fdb")
//!     .connect()?
//! // Or if you need a embedded/local only access
//! let mut conn = rsfbclient::builder_native()
//!     .with_dyn_link()
//!     .with_embedded()
//!     .db_name("/path/to/awesome.fdb")
//!     .connect()?
//! ```
//!
//! You also can choose a string connection configuration
//! ```rust,ignore
//! // Using the native Firebird client
//! rsfbclient::builder_native()
//!     .from_string("firebird://SYSDBA:masterkey@my.host.com.br:3050/awesome.fdb?charset=ascii")
//! // Or using the pure rust implementation
//! rsfbclient::builder_pure_rust()
//!     .from_string("firebird://SYSDBA:masterkey@my.host.com.br:3050/awesome.fdb?charset=ascii")
//! ```
//!
//! ### 3. Now you can use the lib
//! ```rust,ignore
//! let rows = conn.query_iter("select col_a, col_b, col_c from test", ())?;
//! ...
//! ```
//!
//! # Simple Connection/Transaction
//!
//! Sometimes you will need store the [Connection](./struct.Connection.html) and [Transaction](struct.Transaction.html) types into a struct field without care about Firebird Client variation. To do this, you can use the [SimpleConnection](struct.SimpleConnection.html) and [SimpleTransaction](struct.SimpleTransaction.html) types.
//!
//! To use, you only need use the [From](std::convert::From) trait, calling the `into()` method. Example:
//! ```rust,ignore
//! let mut conn: SimpleConnection = rsfbclient::builder_native()
//!     .with_dyn_link()
//!     .with_remote()
//!     .host("my.host.com.br")
//!     .db_name("awesome.fdb")
//!     .connect()?
//!     .into();
//! ```
//!
//! # Services API
//!
//! With the native client (`linking` or `dynamic_loading` features) or the
//! pure Rust one (`pure_rust`), the
//! [services](./services/index.html) module can attach to a server's *service
//! manager* — the administration channel that `gbak` and the other command-line
//! tools use — to query the server version and run backups and restores, with
//! the verbose `gbak` log streamed back line by line while the action runs:
//!
//! ```rust,ignore
//! use rsfbclient::services::{ServiceManager, SvcBackupOptions};
//!
//! let mut svc = ServiceManager::builder()
//!     .host("localhost")
//!     .user("SYSDBA")
//!     .pass("masterkey")
//!     .attach()?;
//! println!("{}", svc.server_version()?);
//! svc.backup_with_output("/data/db.fdb", "/data/db.fbk",
//!     SvcBackupOptions::default(), |line| println!("{}", line))?;
//! ```
//!
//! All paths given to service actions are **server** paths: the backup file is
//! written on the server, by the server. The pure-rust wire implementation does
//! not carry the service protocol, so this module needs one of the native
//! features.
//! # Transactions
//!
//! Every [Connection](./struct.Connection.html) starts a **default transaction** lazily for
//! `query`/`execute` calls, using the configuration given at connect time (the builder's
//! `transaction(...)`/`with_transaction(...)` options; the defaults are `ReadCommited` + record
//! version, `Wait` without timeout, read-write). Outside of an explicit `begin_transaction`, the
//! transaction is committed and released automatically after the statement completes. For a query
//! iterator, this happens when the iterator is dropped after its cursor has been closed.
//!
//! [Connection::commit](./struct.Connection.html#method.commit) and
//! [Connection::rollback](./struct.Connection.html#method.rollback) release the explicit default
//! transaction started by `begin_transaction`/`begin_transaction_config`.
//!
//! When you need a transaction with its own isolation level, lock policy or lifetime —
//! e.g. a SNAPSHOT reader beside a NO WAIT writer — create an explicit transaction object:
//! [Transaction](./struct.Transaction.html) for a typed connection, or
//! [SimpleTransaction](./struct.SimpleTransaction.html) for a
//! [SimpleConnection](./struct.SimpleConnection.html). Explicit objects take a
//! `TransactionConfiguration` and offer a real, consuming `commit()`/`rollback()` (plus
//! `_retaining` variants):
//! ```rust,ignore
//! let snapshot = TransactionConfiguration {
//!     isolation: TrIsolationLevel::Concurrency,
//!     lock_resolution: TrLockResolution::NoWait,
//!     ..TransactionConfiguration::default()
//! };
//! let mut tr = SimpleTransaction::new(&mut conn, snapshot)?;
//! tr.execute("update accounts set balance = balance + 1 where id = 1", ())?;
//! tr.commit()?; // consuming: this transaction really ends here
//! ```
//! See `examples/isolation_levels.rs` for the full demonstration (snapshot visibility and
//! NO WAIT update conflicts, live).
//!
//! # Data type mappings
//!
//! Column values arrive through [SqlType](./enum.SqlType.html), which is deliberately
//! coarse. The supported mappings:
//!
//! | Firebird type | Rust type |
//! |---|---|
//! | `SMALLINT`, `INTEGER`, `BIGINT` | `i64` (or any smaller integer type via `try_into`) |
//! | `INT128` (Firebird 4+) | `i128` |
//! | `FLOAT`, `DOUBLE PRECISION` | `f64` / `f32` |
//! | Scaled `NUMERIC` and `DECIMAL` | `FixedDecimal`, or an explicit conversion to `f64` / `f32` |
//! | `CHAR`, `VARCHAR` | `String` (decoded with the connection charset) |
//! | `BLOB SUB_TYPE TEXT` | `String` |
//! | `BLOB SUB_TYPE BINARY` | `Vec<u8>` |
//! | `DATE`, `TIME`, `TIMESTAMP` | `FbTimestamp`; `chrono::NaiveDate` / `NaiveTime` / `NaiveDateTime` (`chrono` feature); `jiff::civil::Date` / `Time` / `DateTime` (`jiff` feature) |
//! | `BOOLEAN` | `bool` (Firebird 3+) |
//! | any nullable column | `Option<T>` |
//!
//! The sharp edges:
//!
//! - For exact fixed-point reads and parameters, use [FixedDecimal](./struct.FixedDecimal.html).
//!   Converting to a binary floating-point type can round the value.
//! - **DECFLOAT and temporal values with time zones** are returned as Firebird-formatted
//!   strings. The column retains its original Firebird type. Blobs with a subtype greater
//!   than 1 remain unsupported. Plain `INT128` is preserved as `i128`.
//!
//! See `examples/type_mapping.rs` for all of the above, live.
//!
//! # Cargo features
//! All features can be used at the same time if needed.
//!
//! ### `linking`
//! Will use the dynamic library of the official `fbclient` at runtime and compiletime. Used in systems where there is already a firebird client installed and configured.
//! ### `dynamic_loading`
//! Can find the official `fbclient` native library by path at runtime, does not need the library at compiletime. Useful when you need to build in a system without a firebird client installed.
//! ### `pure_rust`
//! Uses a pure rust implementation of the firebird wire protocol, does not need the native library at all. Useful for cross-compilation and allow a single binary to be deployed without needing to install the firebird client.
//! ### `chrono` (default)
//! Read and bind `DATE`, `TIME` and `TIMESTAMP` values as `chrono::NaiveDate`, `NaiveTime` and `NaiveDateTime`.
//! ### `jiff`
//! Read and bind `DATE`, `TIME` and `TIMESTAMP` values as `jiff::civil::Date`, `Time` and `DateTime`.
//! Combine with `default-features = false` for a build without `chrono`.

#[cfg(test)]
#[macro_use]
pub(crate) mod tests;

pub mod prelude {
    pub use crate::query::{Execute, PlanRead, Queryable};
    pub use crate::transaction::{transaction_builder, TransactionConfigurationBuilder};
    pub use rsfbclient_core::{
        TrDataAccessMode, TrIsolationLevel, TrLockResolution, TrRecordVersion,
        TransactionConfiguration,
    };
    pub use rsfbclient_derive::IntoParams;
}

mod connection;
mod events;
mod query;
mod statement;
pub use statement::ParameterAdapter;
mod transaction;
mod utils;

#[cfg(any(feature = "native_client", feature = "pure_rust"))]
pub mod services;

pub use crate::{
    connection::{
        Connection, ConnectionConfiguration, FirebirdClientFactory, PagedQuery, PausedPagedQuery,
        SimpleConnection,
    },
    events::RemoteEventsManager,
    query::{Execute, PlanRead, Queryable, RowsWithPlan},
    statement::{ScrollableCursor, Statement},
    transaction::{SimpleTransaction, Transaction},
    utils::{EngineVersion, SystemInfos},
};
pub use rsfbclient_core::{
    BatchCompletionState, BatchError, BatchOptions, BatchRecordState, Column, ColumnDesc,
    ColumnToVal, CursorScroll, Dialect, ExternalPsqlContext, FbError, FbTimestamp, FromRow,
    IntoParam, IntoParams, ParameterDesc, ParamsType, Row, SqlDiagnostics, SqlType,
    StatementDescription, StmtPlan, StmtType, ZonedTime, ZonedTimestamp,
};

pub use rsfbclient_core::DatabaseIdentity;
#[doc(hidden)]
pub use rsfbclient_core::{charset, Charset, FixedDecimal};

/// Zero-copy row value for [`Connection::stream_raw`] (pure-rust backend only).
#[cfg(feature = "pure_rust")]
pub use rsfbclient_rust::{RawValue, RustFbClient};

//builders are behind feature gates inside this module
pub use crate::connection::builders;
pub use crate::connection::{Array, ArrayReadContext, Blob, QueryCursor};
pub use builders::*;
pub use rsfbclient_core::{BlobFetchMode, BlobReadOptions, BlobReadSummary, BlobReference};

/// Owned native transactions and cancellable events, including multi-database recovery.
#[cfg(any(feature = "linking", feature = "dynamic_loading"))]
pub use rsfbclient_native::managed;

pub use crate::connection::{AttachmentInterrupt, StatementCancelHandle};
