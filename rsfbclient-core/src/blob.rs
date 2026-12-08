//! BLOB locators retain their type and require the owning live transaction.
/// Whether a new statement materializes BLOB values or returns locators.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BlobFetchMode {
    #[default]
    Eager,
    Deferred,
}

/// A BLOB identifier associated with the transaction that fetched it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BlobReference {
    id: u64,
    subtype: i16,
    charset: u16,
    scope: u64,
}

impl BlobReference {
    #[doc(hidden)]
    pub fn new(id: u64, subtype: i16, charset: u16) -> Self {
        Self {
            id,
            subtype,
            charset,
            scope: 0,
        }
    }

    /// Bind a fetched locator to the transaction that owns the row.
    #[doc(hidden)]
    pub fn in_scope(mut self, scope: BlobScope) -> Self {
        self.scope = scope.0;
        self
    }

    pub fn belongs_to(self, scope: BlobScope) -> bool {
        self.scope != 0 && self.scope == scope.0
    }

    /// The raw Firebird BLOB identifier.
    pub fn id(self) -> u64 {
        self.id
    }

    /// Firebird subtype of the selected BLOB.
    pub fn subtype(self) -> i16 {
        self.subtype
    }

    /// Character set of the selected BLOB. The server may convert the value
    /// to the attachment character set before sending its locator.
    pub fn charset(self) -> u16 {
        self.charset
    }

    pub fn is_text(self) -> bool {
        self.subtype == 1 && self.charset != 1
    }
}

/// Process-local identity independent of recyclable Firebird transaction handles.
#[derive(Clone, Copy, Debug)]
pub struct BlobScope(u64);

impl Default for BlobScope {
    fn default() -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

/// Options for streaming a BLOB to a writer.
#[derive(Clone, Copy, Debug, Default)]
pub struct BlobReadOptions {
    /// Transcode a text BLOB through Firebird into UTF8. Raw copies leave this false.
    pub text_utf8: bool,
    /// A bounded preview; None streams to the writer until EOF.
    pub max_bytes: Option<usize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlobReadSummary {
    pub bytes: u64,
    /// False means the requested preview ended before the BLOB's EOF.
    pub complete: bool,
}

impl BlobReadOptions {
    /// Build an explicit text filter, leaving raw exports unconverted.
    pub fn parameter_buffer(self, blob: BlobReference) -> Result<Vec<u8>, crate::FbError> {
        use crate::ibase::*;
        if !self.text_utf8 {
            // An omitted BPB lets an external open default to the attachment's
            // charset. Explicit binary output preserves the locator's bytes.
            return Ok(vec![
                isc_bpb_version1 as u8,
                isc_bpb_target_type as u8,
                2,
                0,
                0,
            ]);
        }
        if !blob.is_text() {
            return Err("This BLOB is binary; request its raw bytes".into());
        }
        let mut bpb = vec![isc_bpb_version1 as u8];
        for (tag, value) in [
            (isc_bpb_source_type, 1u16),
            (isc_bpb_target_type, 1),
            (isc_bpb_source_interp, blob.charset),
            (isc_bpb_target_interp, 4),
        ] {
            bpb.extend([tag as u8, 2]);
            bpb.extend(value.to_le_bytes());
        }
        Ok(bpb)
    }
}

/// Backend operations used to fetch BLOB locators and read their contents.
/// Clients that only materialize BLOBs can omit this capability.
pub trait FirebirdClientBlobOps<D, T> {
    fn set_fetch_mode(&mut self, mode: BlobFetchMode);
    fn stream(
        &mut self,
        database: &mut D,
        transaction: &mut T,
        locator: BlobReference,
        options: BlobReadOptions,
        writer: &mut dyn std::io::Write,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Result<BlobReadSummary, crate::FbError>;
}
