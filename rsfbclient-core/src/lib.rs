//! Types, traits and constants to abstract over the different
//! implementations of the firebird client

mod array;
mod blob;
pub mod charset;
mod connection;
mod database_info;
pub mod date_time;
pub mod dbinfo;
mod decimal;
pub(crate) mod error;
pub mod ibase;
mod params;
mod plan;
mod row;
pub mod services;
mod sql_params;
mod statement_info;
mod transaction;
#[doc(hidden)]
pub mod transaction_info;
pub use transaction_info::TransactionInfo;

pub use array::*;
pub use blob::*;
pub use charset::Charset;
pub use connection::*;
pub use database_info::*;
pub use error::{ExternalPsqlContext, FbError, SqlDiagnostics};
pub use params::*;
pub use plan::*;
pub use row::*;
pub use statement_info::*;
pub use transaction::*;

pub use date_time::{FbTimestamp, ZonedTime, ZonedTimestamp};
pub use decimal::FixedDecimal;

#[derive(Debug, Clone)]
/// Sql parameter / column data
pub enum SqlType {
    /// Identifier of an ARRAY in the transaction that returned or created it.
    Array(ArrayId),

    Text(String),

    /// Bind UTF-8 text as a text BLOB. Result columns still use [`Self::Text`].
    TextBlob(String),

    Integer(i64),

    /// Firebird 4+ `INT128` value.
    Int128(i128),

    Floating(f64),

    /// Fixed-point NUMERIC/DECIMAL without a floating-point conversion.
    Decimal(FixedDecimal),

    /// `DATE`, `TIME` and `TIMESTAMP` values, in Firebird's own encoding.
    ///
    /// Convert with the `chrono` (default) or `jiff` features, or through
    /// the [`FbTimestamp`] accessors.
    Timestamp(FbTimestamp),

    /// A lossless result for an opt-in zoned timestamp or a zoned bind parameter.
    ZonedTimestamp(ZonedTimestamp),
    /// A lossless TIME WITH TIME ZONE value.
    ZonedTime(ZonedTime),

    Binary(Vec<u8>),

    /// Deferred BLOB selected in an explicitly configured transaction.
    BlobRef(BlobReference),

    /// Bytes in a fixed or varying character string with charset OCTETS.
    /// This is distinct from a binary BLOB.
    Octets(Vec<u8>),

    /// Only works in fb >= 3.0
    Boolean(bool),

    Null,
}

impl SqlType {
    /// Returns `true` if the type is `NULL`
    pub fn is_null(&self) -> bool {
        matches!(self, Null)
    }
}
