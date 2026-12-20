//! Protocol 17 (Firebird 4+) batch execution options and completion state.

use crate::FbError;

/// `IBatch` parameter block version and tags (`IdlFbInterfaces.h`).
const BATCH_PB_VERSION1: u8 = 1;
const TAG_MULTIERROR: u8 = 1;
const TAG_RECORD_COUNTS: u8 = 2;
const TAG_BUFFER_BYTES_SIZE: u8 = 3;
const TAG_DETAILED_ERRORS: u8 = 5;

/// `IBatchCompletionState` sentinel states (`IdlFbInterfaces.h`).
pub const BATCH_EXECUTE_FAILED: i32 = -1;
pub const BATCH_SUCCESS_NO_INFO: i32 = -2;

/// Options for Firebird 4+ batch execution (`op_batch_create`, wire protocol 17+).
///
/// Defaults match Firebird's `IBatch` defaults: stop on first error, do not
/// request per-record update counts, and use server defaults for buffer size
/// and detailed error limit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BatchOptions {
    /// Continue executing subsequent records after a per-record error
    /// (`IBatch::TAG_MULTIERROR`).
    pub multi_error: bool,
    /// Return affected-row counts per record in [`BatchCompletionState::states`]
    /// (`IBatch::TAG_RECORD_COUNTS`).
    pub record_counts: bool,
    /// Optional server-side batch buffer size in bytes (`IBatch::TAG_BUFFER_BYTES_SIZE`).
    pub buffer_bytes_size: Option<u32>,
    /// Maximum number of per-record status vectors to retain (`IBatch::TAG_DETAILED_ERRORS`).
    pub detailed_errors: Option<u32>,
}

impl BatchOptions {
    /// Encode these options as a Firebird `IBatch` parameter block (`p_batch_pb`).
    pub fn parameter_buffer(&self) -> Vec<u8> {
        let mut pb = vec![BATCH_PB_VERSION1];
        if self.multi_error {
            pb.extend_from_slice(&[TAG_MULTIERROR, 1, 1]);
        }
        if self.record_counts {
            pb.extend_from_slice(&[TAG_RECORD_COUNTS, 1, 1]);
        }
        if let Some(size) = self.buffer_bytes_size {
            pb.extend_from_slice(&[TAG_BUFFER_BYTES_SIZE, 4]);
            pb.extend_from_slice(&size.to_le_bytes());
        }
        if let Some(limit) = self.detailed_errors {
            pb.extend_from_slice(&[TAG_DETAILED_ERRORS, 4]);
            pb.extend_from_slice(&limit.to_le_bytes());
        }
        pb
    }
}

/// Outcome of a single record in a Firebird batch (`IBatchCompletionState::getState`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BatchRecordState {
    /// Record succeeded and affected the given number of rows.
    Updated(i32),
    /// Record succeeded, without an affected-row count (`SUCCESS_NO_INFO`).
    SuccessNoInfo,
    /// Record failed (`EXECUTE_FAILED`).
    Failed,
}

impl BatchRecordState {
    pub fn from_raw(code: i32) -> Self {
        match code {
            BATCH_EXECUTE_FAILED => Self::Failed,
            BATCH_SUCCESS_NO_INFO => Self::SuccessNoInfo,
            n => Self::Updated(n),
        }
    }
}

/// Per-record error reported in `op_batch_cs`.
#[derive(Debug)]
pub struct BatchError {
    /// 0-based index of the failing record in the batch.
    pub position: u32,
    /// Decoded server error, or `None` when the server omitted the status vector
    /// because the `detailed_errors` limit was exceeded.
    pub error: Option<FbError>,
}

/// Completion summary returned by `op_batch_exec` (`op_batch_cs`).
#[derive(Debug, Default)]
pub struct BatchCompletionState {
    /// Total number of records processed (`p_batch_reccount`).
    pub total_processed: u32,
    /// Per-record update states (populated when [`BatchOptions::record_counts`] is enabled).
    pub states: Vec<BatchRecordState>,
    /// Failing record indices and their decoded errors (when available).
    pub errors: Vec<BatchError>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batch_options_parameter_buffer_layout() {
        assert_eq!(BatchOptions::default().parameter_buffer(), vec![1]);

        let pb = BatchOptions {
            multi_error: true,
            record_counts: true,
            buffer_bytes_size: Some(65_536),
            detailed_errors: Some(32),
        }
        .parameter_buffer();

        let mut expected = vec![1, 1, 1, 1, 2, 1, 1, 3, 4];
        expected.extend_from_slice(&65_536u32.to_le_bytes());
        expected.extend_from_slice(&[5, 4]);
        expected.extend_from_slice(&32u32.to_le_bytes());
        assert_eq!(pb, expected);
    }

    #[test]
    fn batch_record_state_decodes_sentinels() {
        assert_eq!(BatchRecordState::from_raw(-1), BatchRecordState::Failed);
        assert_eq!(
            BatchRecordState::from_raw(-2),
            BatchRecordState::SuccessNoInfo
        );
        assert_eq!(BatchRecordState::from_raw(3), BatchRecordState::Updated(3));
    }
}
