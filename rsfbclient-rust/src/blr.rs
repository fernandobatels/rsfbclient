use crate::{client::FirebirdWireConnection, consts};
use bytes::{BufMut, Bytes, BytesMut};
use rsfbclient_core::{charset::OCTETS_CHARSET_ID, FbError, SqlType};

/// Maximum parameter data length
pub const MAX_DATA_LENGTH: usize = 32767;

#[derive(Debug)]
/// Data for the parameters to send in the wire
pub struct ParamsBlr {
    /// Definitions of the data types
    pub(crate) blr: Bytes,
    /// Actual values of the data
    pub(crate) values: Bytes,
}

/// Convert the parameters to a blr (binary representation)
pub fn params_to_blr(
    conn: &mut FirebirdWireConnection,
    tr_handle: &mut crate::TrHandle,
    params: &[SqlType],
) -> Result<ParamsBlr, FbError> {
    let mut blr = BytesMut::with_capacity(256);
    let mut values = BytesMut::with_capacity(256);

    blr.put_slice(&[
        consts::blr::VERSION5,
        consts::blr::BEGIN,
        consts::blr::MESSAGE,
        0, // Message index
    ]);
    // Message length, * 2 as there is 1 msg for the param type and another for the nullind
    blr.put_u16_le(params.len() as u16 * 2);

    if conn.version >= consts::ProtocolVersion::V13 {
        // Insert a null indicator bitmap
        null_bitmap(&mut values, params);
    }

    // Handle blob creation and blr conversion
    let mut handle_blob = |conn: &mut FirebirdWireConnection,
                           blr: &mut BytesMut,
                           values: &mut BytesMut,
                           data: &[u8],
                           text: bool| {
        let (blob_handle, id) = conn.create_blob(tr_handle)?;

        conn.put_segments(blob_handle, data)?;

        conn.close_blob(blob_handle)?;

        if text {
            blr.put_u8(consts::blr::BLOB2);
            blr.put_u16_le(1); // Text subtype.
            blr.put_u16_le(4); // UTF8.
        } else {
            blr.put_u8(consts::blr::QUAD);
            blr.put_u8(0); // Binary subtype.
        }

        values.put_u64(id.0);

        Ok::<_, FbError>(())
    };

    for p in params {
        match p {
            SqlType::BlobRef(_) => return Err("Cannot bind a deferred BLOB locator".into()),
            SqlType::Array(id) => {
                blr.put_slice(&[consts::blr::QUAD, 0]);
                values.put_u64(id.as_u64());
            }
            SqlType::Text(s) => {
                if s.len() > MAX_DATA_LENGTH {
                    handle_blob(conn, &mut blr, &mut values, s.as_bytes(), true)?;
                } else {
                    let bytes = conn.charset.encode(s)?;
                    blr.put_u8(consts::blr::TEXT);
                    blr.put_u16_le(bytes.len() as u16);

                    values.put_slice(&bytes);
                    if bytes.len() % 4 != 0 {
                        // 4 byte align
                        values.put_slice(&[0; 4][..4 - (bytes.len() as usize % 4)])
                    }
                }
            }

            SqlType::TextBlob(s) => {
                handle_blob(conn, &mut blr, &mut values, s.as_bytes(), true)?;
            }

            SqlType::Binary(data) => handle_blob(conn, &mut blr, &mut values, data, false)?,

            SqlType::Octets(data) => {
                if data.len() > MAX_DATA_LENGTH {
                    return Err("OCTETS parameter exceeds 32767 bytes".into());
                }
                blr.put_u8(consts::blr::TEXT2);
                blr.put_u16_le(OCTETS_CHARSET_ID);
                blr.put_u16_le(data.len() as u16);
                values.put_slice(data);
                if data.len() % 4 != 0 {
                    values.put_slice(&[0; 4][..4 - data.len() % 4]);
                }
            }

            SqlType::Integer(i) => {
                blr.put_slice(&[
                    consts::blr::INT64,
                    0, // Scale
                ]);

                values.put_i64(*i);
            }

            SqlType::Int128(i) => {
                blr.put_slice(&[
                    consts::blr::INT128,
                    0, // Scale
                ]);

                values.put_i64((i >> 64) as i64);
                values.put_u64(*i as u64);
            }

            SqlType::Decimal(value) => {
                let scale = value.scale() as u8;
                if let Some(coefficient) = value.as_i64_coefficient() {
                    blr.put_slice(&[consts::blr::INT64, scale]);
                    values.put_i64(coefficient);
                } else {
                    blr.put_slice(&[consts::blr::INT128, scale]);
                    values.put_i128(value.coefficient());
                }
            }

            SqlType::Floating(f) => {
                blr.put_u8(consts::blr::DOUBLE);

                values.put_f64(*f);
            }

            SqlType::Timestamp(dt) => {
                blr.put_u8(consts::blr::TIMESTAMP);

                values.put_i32(dt.date);
                values.put_u32(dt.time);
            }

            SqlType::ZonedTime(ts) => {
                blr.put_u8(consts::blr::TIME_TZ);
                values.put_u32(ts.utc_time);
                values.put_i32(i32::from(ts.zone_id as i16));
            }
            SqlType::ZonedTimestamp(ts) => {
                blr.put_u8(consts::blr::TIMESTAMP_TZ);
                values.put_i32(ts.utc_date);
                values.put_u32(ts.utc_time);
                values.put_i32(i32::from(ts.zone_id as i16));
            }
            SqlType::Boolean(b) => {
                blr.put_u8(consts::blr::BOOL);

                values.put_slice(if *b { &[1, 0, 0, 0] } else { &[0, 0, 0, 0] });
            }

            SqlType::Null => {
                // Represent as empty text
                blr.put_u8(consts::blr::TEXT);
                blr.put_u16_le(0);
            }
        }

        if conn.version < consts::ProtocolVersion::V13 {
            // Null indicator
            values.put_i32_le(if p.is_null() { -1 } else { 0 });
        }

        // Null indicator type
        blr.put_slice(&[consts::blr::SHORT, 0]);
    }

    blr.put_slice(&[consts::blr::END, consts::blr::EOC]);

    Ok(ParamsBlr {
        blr: blr.freeze(),
        values: values.freeze(),
    })
}

/// Create a null indicator bitmap and insert into the `values`
///
/// The bitmap is a list of bytes,
/// the first bit of the first byte will be 0 if the first value is not null
/// or 1 if it is, and so forth.
///
/// Needs to be aligned to 4 bytes, so processing in chunks of 32 parameters (4 bytes = 32 bits)
fn null_bitmap(values: &mut BytesMut, params: &[SqlType]) {
    for bitmap in params.chunks(32).map(|params| {
        params.iter().enumerate().fold(0, |bitmap, (i, p)| {
            if p.is_null() {
                bitmap | (1 << i)
            } else {
                bitmap
            }
        })
    }) {
        values.put_u32_le(bitmap);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BatchColKind {
    Null,
    Text(u16),
    Octets(u16),
    TextBlob,
    BinaryBlob,
    Array,
    Integer,
    Int128,
    Decimal(i8),
    Floating,
    Timestamp,
    ZonedTime,
    ZonedTimestamp,
    Boolean,
}

/// Build a single uniform input BLR and concatenated packed-XDR messages for
/// Protocol 17 `op_batch_create` + `op_batch_msg`.
pub fn batch_params_to_blr(
    conn: &mut FirebirdWireConnection,
    tr_handle: &mut crate::TrHandle,
    rows: &[Vec<SqlType>],
) -> Result<ParamsBlr, FbError> {
    if rows.is_empty() {
        return Ok(ParamsBlr {
            blr: Bytes::new(),
            values: Bytes::new(),
        });
    }
    let col_count = rows[0].len();
    for (idx, row) in rows.iter().enumerate() {
        if row.len() != col_count {
            return Err(format!(
                "Batch row {idx} has {} parameters, expected {col_count}",
                row.len()
            )
            .into());
        }
    }

    let mut kinds = vec![BatchColKind::Null; col_count];
    for (row_idx, row) in rows.iter().enumerate() {
        for (col_idx, val) in row.iter().enumerate() {
            let next = match val {
                SqlType::Null => continue,
                SqlType::BlobRef(_) => {
                    return Err("Cannot bind a deferred BLOB locator in a batch".into())
                }
                SqlType::Array(_) => BatchColKind::Array,
                SqlType::Text(s) => {
                    let encoded = conn.charset.encode(s)?;
                    if encoded.len() > MAX_DATA_LENGTH {
                        BatchColKind::TextBlob
                    } else {
                        BatchColKind::Text(encoded.len() as u16)
                    }
                }
                SqlType::TextBlob(_) => BatchColKind::TextBlob,
                SqlType::Binary(_) => BatchColKind::BinaryBlob,
                SqlType::Octets(data) => {
                    if data.len() > MAX_DATA_LENGTH {
                        return Err("OCTETS parameter exceeds 32767 bytes".into());
                    }
                    BatchColKind::Octets(data.len() as u16)
                }
                SqlType::Integer(_) => BatchColKind::Integer,
                SqlType::Int128(_) => BatchColKind::Int128,
                SqlType::Decimal(d) => BatchColKind::Decimal(d.scale()),
                SqlType::Floating(_) => BatchColKind::Floating,
                SqlType::Timestamp(_) => BatchColKind::Timestamp,
                SqlType::ZonedTime(_) => BatchColKind::ZonedTime,
                SqlType::ZonedTimestamp(_) => BatchColKind::ZonedTimestamp,
                SqlType::Boolean(_) => BatchColKind::Boolean,
            };
            kinds[col_idx] = match (kinds[col_idx], next) {
                (BatchColKind::Null, k) => k,
                (BatchColKind::Text(a), BatchColKind::Text(b)) => BatchColKind::Text(a.max(b)),
                (BatchColKind::Text(_), BatchColKind::TextBlob)
                | (BatchColKind::TextBlob, BatchColKind::Text(_)) => BatchColKind::TextBlob,
                (BatchColKind::Octets(a), BatchColKind::Octets(b)) => {
                    BatchColKind::Octets(a.max(b))
                }
                (a, b) if a == b => a,
                (a, b) => {
                    return Err(format!(
                        "Batch row {row_idx} column {col_idx} has incompatible type {b:?} (expected {a:?})"
                    )
                    .into());
                }
            };
        }
    }

    let mut blr = BytesMut::with_capacity(16 + col_count * 8);
    blr.put_slice(&[
        consts::blr::VERSION5,
        consts::blr::BEGIN,
        consts::blr::MESSAGE,
        0,
    ]);
    blr.put_u16_le(col_count as u16 * 2);
    for &kind in &kinds {
        match kind {
            BatchColKind::Null => {
                blr.put_u8(consts::blr::TEXT);
                blr.put_u16_le(0);
            }
            BatchColKind::Text(max_len) => {
                blr.put_u8(consts::blr::VARYING);
                blr.put_u16_le(max_len.max(1));
            }
            BatchColKind::Octets(max_len) => {
                blr.put_u8(consts::blr::VARYING2);
                blr.put_u16_le(OCTETS_CHARSET_ID);
                blr.put_u16_le(max_len.max(1));
            }
            BatchColKind::TextBlob => {
                blr.put_u8(consts::blr::BLOB2);
                blr.put_u16_le(1);
                blr.put_u16_le(4);
            }
            BatchColKind::BinaryBlob | BatchColKind::Array => {
                blr.put_slice(&[consts::blr::QUAD, 0]);
            }
            BatchColKind::Integer => blr.put_slice(&[consts::blr::INT64, 0]),
            BatchColKind::Int128 => blr.put_slice(&[consts::blr::INT128, 0]),
            BatchColKind::Decimal(scale) => blr.put_slice(&[consts::blr::INT128, scale as u8]),
            BatchColKind::Floating => blr.put_u8(consts::blr::DOUBLE),
            BatchColKind::Timestamp => blr.put_u8(consts::blr::TIMESTAMP),
            BatchColKind::ZonedTime => blr.put_u8(consts::blr::TIME_TZ),
            BatchColKind::ZonedTimestamp => blr.put_u8(consts::blr::TIMESTAMP_TZ),
            BatchColKind::Boolean => blr.put_u8(consts::blr::BOOL),
        }
        blr.put_slice(&[consts::blr::SHORT, 0]);
    }
    blr.put_slice(&[consts::blr::END, consts::blr::EOC]);

    let mut values = BytesMut::with_capacity(rows.len() * (4 + col_count * 8));
    for row in rows {
        null_bitmap(&mut values, row);
        for (val, &kind) in row.iter().zip(&kinds) {
            if val.is_null() {
                continue;
            }
            match (val, kind) {
                (SqlType::Text(s), BatchColKind::Text(_)) => {
                    let bytes = conn.charset.encode(s)?;
                    put_xdr_bytes(&mut values, &bytes);
                }
                (SqlType::Text(s) | SqlType::TextBlob(s), BatchColKind::TextBlob) => {
                    let (blob_handle, id) = conn.create_blob(tr_handle)?;
                    conn.put_segments(blob_handle, s.as_bytes())?;
                    conn.close_blob(blob_handle)?;
                    values.put_u64(id.0);
                }
                (SqlType::Binary(data), BatchColKind::BinaryBlob) => {
                    let (blob_handle, id) = conn.create_blob(tr_handle)?;
                    conn.put_segments(blob_handle, data)?;
                    conn.close_blob(blob_handle)?;
                    values.put_u64(id.0);
                }
                (SqlType::Octets(data), BatchColKind::Octets(_)) => {
                    put_xdr_bytes(&mut values, data);
                }
                (SqlType::Array(id), BatchColKind::Array) => values.put_u64(id.as_u64()),
                (SqlType::Integer(i), BatchColKind::Integer) => values.put_i64(*i),
                (SqlType::Int128(i), BatchColKind::Int128) => {
                    values.put_i64((i >> 64) as i64);
                    values.put_u64(*i as u64);
                }
                (SqlType::Decimal(d), BatchColKind::Decimal(_)) => {
                    values.put_i128(d.coefficient());
                }
                (SqlType::Floating(f), BatchColKind::Floating) => values.put_f64(*f),
                (SqlType::Timestamp(dt), BatchColKind::Timestamp) => {
                    values.put_i32(dt.date);
                    values.put_u32(dt.time);
                }
                (SqlType::ZonedTime(ts), BatchColKind::ZonedTime) => {
                    values.put_u32(ts.utc_time);
                    values.put_i32(i32::from(ts.zone_id as i16));
                }
                (SqlType::ZonedTimestamp(ts), BatchColKind::ZonedTimestamp) => {
                    values.put_i32(ts.utc_date);
                    values.put_u32(ts.utc_time);
                    values.put_i32(i32::from(ts.zone_id as i16));
                }
                (SqlType::Boolean(b), BatchColKind::Boolean) => {
                    values.put_slice(if *b { &[1, 0, 0, 0] } else { &[0, 0, 0, 0] });
                }
                _ => return Err("Internal batch BLR type mismatch".into()),
            }
        }
    }

    Ok(ParamsBlr {
        blr: blr.freeze(),
        values: values.freeze(),
    })
}

fn put_xdr_bytes(dst: &mut BytesMut, bytes: &[u8]) {
    dst.put_u32(bytes.len() as u32);
    dst.put_slice(bytes);
    let pad = (4 - (bytes.len() % 4)) % 4;
    if pad > 0 {
        dst.put_slice(&[0u8; 4][..pad]);
    }
}

#[cfg(test)]
mod batch_blr_tests {
    use super::*;
    use crate::consts::ProtocolVersion;
    use std::net::{TcpListener, TcpStream};

    #[test]
    fn builds_uniform_blr_and_packed_messages_for_mixed_lengths_and_nulls() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let socket = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let mut conn = FirebirdWireConnection::test_over_socket(socket, ProtocolVersion::V17);
        let mut tr = crate::TrHandle(1);

        let rows = vec![
            vec![SqlType::Integer(1), SqlType::Text("hi".into())],
            vec![SqlType::Null, SqlType::Text("hello".into())],
        ];
        let encoded = batch_params_to_blr(&mut conn, &mut tr, &rows).unwrap();
        // BLR: header(4) + count(2=4) + INT64(2) + SHORT(2) + VARYING(max=5)(3) + SHORT(2) + END/EOC(2)
        assert_eq!(encoded.blr[6], consts::blr::INT64);
        assert_eq!(encoded.blr[10], consts::blr::VARYING);
        assert_eq!(u16::from_le_bytes([encoded.blr[11], encoded.blr[12]]), 5);

        // Row 0: bitmap=0 (4) + 1i64 (8) + xdr("hi") (4+4=8) = 20 bytes
        // Row 1: bitmap=1 (4) + xdr("hello") (4+8=12) = 16 bytes
        assert_eq!(encoded.values.len(), 36);
        assert_eq!(&encoded.values[0..4], &0u32.to_le_bytes());
        assert_eq!(&encoded.values[4..12], &1i64.to_be_bytes());
        assert_eq!(&encoded.values[12..20], &[0, 0, 0, 2, b'h', b'i', 0, 0]);
        assert_eq!(&encoded.values[20..24], &1u32.to_le_bytes());
        assert_eq!(
            &encoded.values[24..36],
            &[0, 0, 0, 5, b'h', b'e', b'l', b'l', b'o', 0, 0, 0]
        );

        // Incompatible types across rows are rejected.
        let bad = vec![vec![SqlType::Integer(1)], vec![SqlType::Text("x".into())]];
        assert!(batch_params_to_blr(&mut conn, &mut tr, &bad).is_err());
    }
}
