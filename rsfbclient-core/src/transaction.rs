//! Firebird transaction types
//!
//! More info about transactions in firebird:
//! <https://firebirdsql.org/file/documentation/html/en/refdocs/fblangref30/firebird-30-language-reference.html#fblangref30-transacs>

use crate::*;

/// Transaction isolation level
#[derive(Debug, Eq, PartialEq, Copy, Clone)]
pub enum TrIsolationLevel {
    /// Transactions can't see alterations commited after they started
    Concurrency,
    /// Table locking
    Consistency,
    /// Transactions can see alterations commited after they started
    ReadCommited(TrRecordVersion),
}

impl Default for TrIsolationLevel {
    fn default() -> Self {
        Self::ReadCommited(TrRecordVersion::default())
    }
}

impl From<TrIsolationLevel> for u8 {
    fn from(tp: TrIsolationLevel) -> Self {
        match tp {
            TrIsolationLevel::Concurrency => ibase::isc_tpb_concurrency as u8,
            TrIsolationLevel::Consistency => ibase::isc_tpb_consistency as u8,
            TrIsolationLevel::ReadCommited(_) => ibase::isc_tpb_read_committed as u8,
        }
    }
}

#[derive(Debug, Eq, PartialEq, Copy, Clone)]
/// Commit / Rollback operations
pub enum TrOp {
    Commit,
    CommitRetaining,
    Rollback,
    RollbackRetaining,
}

/// Lock resolution modes
#[derive(Debug, Eq, PartialEq, Copy, Clone)]
pub enum TrLockResolution {
    /// In the NO WAIT mode, a transaction will immediately throw a database exception if a conflict occurs
    NoWait,
    /// In the WAIT model, transaction will wait till the other transaction has finished.
    ///
    /// If a TIMEOUT is specified for the WAIT transaction, waiting will continue only for the number of seconds specified
    Wait(Option<u32>),
}

impl Default for TrLockResolution {
    fn default() -> Self {
        Self::Wait(None)
    }
}

impl From<TrLockResolution> for u8 {
    fn from(tp: TrLockResolution) -> Self {
        match tp {
            TrLockResolution::NoWait => ibase::isc_tpb_nowait as u8,
            TrLockResolution::Wait(_) => ibase::isc_tpb_wait as u8,
        }
    }
}

/// Data access mode
#[repr(u8)]
#[derive(Debug, Eq, PartialEq, Copy, Clone)]
pub enum TrDataAccessMode {
    /// Operations in the context of this transaction can be both read operations and data update operations
    ReadWrite = ibase::isc_tpb_write as u8,
    /// Only SELECT operations can be executed in the context of this transaction
    ReadOnly = ibase::isc_tpb_read as u8,
}

impl Default for TrDataAccessMode {
    fn default() -> Self {
        Self::ReadWrite
    }
}

/// Record version isolation
#[repr(u8)]
#[derive(Debug, Eq, PartialEq, Copy, Clone)]
pub enum TrRecordVersion {
    /// Is a kind of two-phase locking mechanism: it will make the transaction unable to write to any row that has an update pending from another transaction
    RecordVersion = ibase::isc_tpb_rec_version as u8,
    /// The transaction reads the latest committed version of the row, regardless of other pending versions of the row.
    NoRecordVersion = ibase::isc_tpb_no_rec_version as u8,
}

impl Default for TrRecordVersion {
    fn default() -> Self {
        Self::NoRecordVersion
    }
}

/// Parameters of a new transaction
#[derive(Debug, Eq, PartialEq, Copy, Clone)]
pub struct TransactionConfiguration {
    pub data_access: TrDataAccessMode,
    pub isolation: TrIsolationLevel,
    pub lock_resolution: TrLockResolution,
}

impl TransactionConfiguration {
    /// Encode the transaction options as a Firebird transaction parameter buffer.
    pub fn parameter_buffer(self) -> Vec<u8> {
        let mut buffer = vec![
            ibase::isc_tpb_version3 as u8,
            self.isolation.into(),
            self.data_access as u8,
            self.lock_resolution.into(),
        ];
        if let TrLockResolution::Wait(Some(time)) = self.lock_resolution {
            buffer.extend([ibase::isc_tpb_lock_timeout as u8, 4]);
            buffer.extend(time.to_le_bytes());
        }
        if let TrIsolationLevel::ReadCommited(record_version) = self.isolation {
            buffer.push(record_version as u8);
        }
        buffer
    }

    /// Encode the transaction options, reserving one table for protected write.
    /// Supply a catalog identifier in the attachment character set, without quotes.
    pub fn parameter_buffer_reserving(self, table: &[u8]) -> Result<Vec<u8>, FbError> {
        self.parameter_buffer_reserving_in_schema(None, table)
    }

    /// Encode the transaction options, reserving one table for protected write
    /// and optionally qualifying it with a Firebird 6+ schema
    /// (`isc_tpb_lock_table_schema`).
    /// Supply catalog identifiers in the attachment character set, without quotes.
    pub fn parameter_buffer_reserving_in_schema(
        self,
        schema: Option<&[u8]>,
        table: &[u8],
    ) -> Result<Vec<u8>, FbError> {
        let length = u8::try_from(table.len())
            .map_err(|_| "Reserved table name exceeds the Firebird identifier length")?;
        if length == 0 || table.contains(&0) {
            return Err("Reserved table name is empty or contains a NUL byte".into());
        }
        let mut buffer = self.parameter_buffer();
        buffer.extend([ibase::isc_tpb_lock_write as u8, length]);
        buffer.extend_from_slice(table);
        if let Some(schema) = schema {
            let schema_len = u8::try_from(schema.len())
                .map_err(|_| "Reserved schema name exceeds the Firebird identifier length")?;
            if schema_len == 0 || schema.contains(&0) {
                return Err("Reserved schema name is empty or contains a NUL byte".into());
            }
            buffer.extend([ibase::isc_tpb_lock_table_schema as u8, schema_len]);
            buffer.extend_from_slice(schema);
        }
        buffer.push(ibase::isc_tpb_protected as u8);
        Ok(buffer)
    }
}

impl Default for TransactionConfiguration {
    fn default() -> Self {
        Self {
            data_access: TrDataAccessMode::default(),
            isolation: TrIsolationLevel::default(),
            lock_resolution: TrLockResolution::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserving_tpb_places_lock_table_schema_between_table_and_mode() {
        let conf = TransactionConfiguration::default();
        let base = conf.parameter_buffer();
        let tpb = conf
            .parameter_buffer_reserving_in_schema(Some(b"APP"), b"ORDERS")
            .unwrap();

        let mut expected = base;
        expected.extend([ibase::isc_tpb_lock_write as u8, 6]);
        expected.extend_from_slice(b"ORDERS");
        expected.extend([ibase::isc_tpb_lock_table_schema as u8, 3]);
        expected.extend_from_slice(b"APP");
        expected.push(ibase::isc_tpb_protected as u8);
        assert_eq!(tpb, expected);

        assert!(conf
            .parameter_buffer_reserving_in_schema(Some(b""), b"ORDERS")
            .is_err());
        assert!(conf
            .parameter_buffer_reserving_in_schema(Some(b"A\0B"), b"ORDERS")
            .is_err());
    }
}
