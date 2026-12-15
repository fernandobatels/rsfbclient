use super::*;

pub(super) fn stream(
    conn: &mut FirebirdWireConnection,
    tr: &mut TrHandle,
    blob: BlobReference,
    options: BlobReadOptions,
    writer: &mut dyn std::io::Write,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<BlobReadSummary, FbError> {
    if cancelled() {
        return Err("BLOB read cancelled".into());
    }
    let bpb = options.parameter_buffer(blob)?;
    let handle = conn.open_blob_with_bpb(tr, BlobId(blob.id()), &bpb)?;
    let result = (|| {
        let mut bytes = 0u64;
        let mut empty_chunks = 0;
        loop {
            if cancelled() {
                return Err("BLOB read cancelled".into());
            }
            let (data, end) = conn.get_segment(handle)?;
            if data.is_empty() && !end {
                empty_chunks += 1;
                if empty_chunks > 64 {
                    return Err("The server did not advance the BLOB stream".into());
                }
            } else {
                empty_chunks = 0;
            }
            let remaining = options
                .max_bytes
                .map(|limit| limit.saturating_sub(usize::try_from(bytes).unwrap_or(usize::MAX)));
            let count = remaining.map_or(data.len(), |n| n.min(data.len()));
            if count > 0 {
                writer.write_all(&data[..count])?;
            }
            bytes = bytes
                .checked_add(count as u64)
                .ok_or("BLOB byte counter overflow")?;
            if count < data.len() {
                return Ok(BlobReadSummary {
                    bytes,
                    complete: false,
                });
            }
            if end {
                return Ok(BlobReadSummary {
                    bytes,
                    complete: true,
                });
            }
        }
    })();
    let closed = conn.close_blob(handle);
    match result {
        Err(error) => Err(error),
        Ok(summary) => closed.map(|()| summary),
    }
}
