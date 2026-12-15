//! Streaming a deferred BLOB through its owning transaction.

use super::Connection;
use crate::transaction::TransactionData;
use crate::{BlobReadOptions, BlobReadSummary, BlobReference, FbError, Transaction};
use rsfbclient_core::{FirebirdClient, FirebirdClientDbOps};
use std::io::Write;

/// A deferred BLOB borrowed from the transaction that fetched its locator.
///
/// Obtain it from a connection, transaction or query cursor. Each call to
/// [`stream_to`](Self::stream_to) reads from the beginning. Dropping this
/// value releases the borrow, so the caller can fetch another row or commit.
///
/// ```no_run
/// # use rsfbclient::{BlobFetchMode, BlobReadOptions, BlobReference, FbError, Queryable, SimpleConnection};
/// # fn example(conn: &mut SimpleConnection, output: &mut impl std::io::Write) -> Result<(), FbError> {
/// conn.begin_transaction()?;
/// conn.set_blob_fetch_mode(BlobFetchMode::Deferred)?;
/// let (locator,): (BlobReference,) = conn.query_first("select contents from files where id = 1", ())?.unwrap();
/// let mut blob = conn.blob(locator)?;
/// blob.stream_to(BlobReadOptions::default(), output, &mut || false)?;
/// drop(blob);
/// conn.commit()
/// # }
/// ```
pub struct Blob<'a> {
    stream: Box<Stream<'a>>,
}

type Stream<'a> = dyn FnMut(
        BlobReadOptions,
        &mut dyn Write,
        &mut dyn FnMut() -> bool,
    ) -> Result<BlobReadSummary, FbError>
    + 'a;

impl<'a> Blob<'a> {
    fn bind<C: FirebirdClient>(
        client: &'a mut C,
        database: &'a mut <C as FirebirdClientDbOps>::DbHandle,
        transaction: &'a mut TransactionData<C>,
        locator: BlobReference,
    ) -> Result<Self, FbError> {
        if !locator.belongs_to(transaction.blob_scope) {
            return Err("The BLOB locator does not belong to this transaction".into());
        }
        let ops = client
            .blob_ops()
            .ok_or("This client does not support deferred BLOBs")?;
        Ok(Self {
            stream: Box::new(move |options, writer, cancelled| {
                ops.stream(
                    database,
                    &mut transaction.handle,
                    locator,
                    options,
                    writer,
                    cancelled,
                )
            }),
        })
    }

    /// Copy the BLOB to a writer in bounded chunks. A preview or cancellation
    /// releases the server-side handle just like a complete read.
    pub fn stream_to(
        &mut self,
        options: BlobReadOptions,
        writer: &mut dyn Write,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Result<BlobReadSummary, FbError> {
        (self.stream)(options, writer, cancelled)
    }
}

impl<C: FirebirdClient> Connection<C> {
    /// Borrow a deferred BLOB from the explicitly active default transaction.
    pub fn blob(&mut self, locator: BlobReference) -> Result<Blob<'_>, FbError> {
        let transaction = self
            .def_tr
            .as_mut()
            .filter(|_| self.in_transaction)
            .ok_or("Reading a deferred BLOB requires its active transaction")?;
        Blob::bind(&mut self.cli, &mut self.handle, transaction, locator)
    }
}

impl<C: FirebirdClient> Transaction<'_, C> {
    /// Borrow a deferred BLOB from this transaction.
    pub fn blob(&mut self, locator: BlobReference) -> Result<Blob<'_>, FbError> {
        Blob::bind(
            &mut self.conn.cli,
            &mut self.conn.handle,
            &mut self.data,
            locator,
        )
    }
}
