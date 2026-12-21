//! Structs and functions to parse and send data about the sql parameters and columns

#![allow(non_upper_case_globals)]

use crate::util::*;
use bytes::{BufMut, Bytes, BytesMut};
use rsfbclient_core::{charset::OCTETS_CHARSET_ID, ibase, Charset, FbError, StmtType};
use std::{convert::TryFrom, mem, sync::Arc};

use crate::consts;

/// Data to return about a statement
pub const XSQLDA_DESCRIBE_VARS: [u8; 18] = [
    ibase::isc_info_sql_stmt_type as u8, // Statement type: StmtType
    ibase::isc_info_sql_bind as u8,      // Select params
    ibase::isc_info_sql_describe_vars as u8, // Param count
    ibase::isc_info_sql_describe_end as u8, // End of param data
    ibase::isc_info_sql_select as u8,    // Select columns
    ibase::isc_info_sql_describe_vars as u8, // Column count
    ibase::isc_info_sql_sqlda_seq as u8, // Column index
    ibase::isc_info_sql_type as u8,      // Sql Type code
    ibase::isc_info_sql_sub_type as u8,  // Blob subtype
    ibase::isc_info_sql_scale as u8,     // Decimal / Numeric scale
    ibase::isc_info_sql_length as u8,    // Data length
    ibase::isc_info_sql_null_ind as u8,  // Null indicator (0 or -1)
    ibase::isc_info_sql_field as u8,     //
    ibase::isc_info_sql_relation as u8,  //
    ibase::isc_info_sql_relation_schema as u8, // Relation schema (Firebird 6+)
    ibase::isc_info_sql_owner as u8,     //
    ibase::isc_info_sql_alias as u8,     // Column alias
    ibase::isc_info_sql_describe_end as u8, // End of column data
];

#[derive(Debug, Default)]
/// Sql query column information
pub struct XSqlVar {
    /// Sql type code
    pub sqltype: i16,

    /// Column type before any requested server conversion.
    pub source_sqltype: Option<u32>,

    /// Scale: indicates that the real value is `data * 10.pow(scale)`
    pub scale: i16,

    /// Blob subtype code
    pub sqlsubtype: i16,

    /// Length of the column data
    pub data_length: i16,

    /// Null indicator
    pub null_ind: bool,

    pub field_name: String,

    pub relation_name: String,

    pub relation_schema: String,

    pub owner_name: String,

    /// Column alias. `Arc<str>` (built once here at describe) so cloning it into
    /// every row's `Column` during fetch is a refcount bump, not an allocation.
    pub alias_name: Arc<str>,
    pub array_origin: Option<Arc<rsfbclient_core::ArrayOrigin>>,
}

impl XSqlVar {
    /// Coerces the data types of this XSqlVar as necessary
    pub fn coerce(&mut self, exact_zoned_timestamps: bool) -> Result<(), FbError> {
        self.coerce_with_options(false, exact_zoned_timestamps)
    }

    pub(crate) fn coerce_with_options(
        &mut self,
        exact_zoned_times: bool,
        exact_zoned_timestamps: bool,
    ) -> Result<(), FbError> {
        // Remove nullable type indicator
        let sqltype = self.sqltype & (!1);
        self.source_sqltype = Some(sqltype as u32);
        if matches!(
            sqltype as u32,
            ibase::SQL_SHORT | ibase::SQL_LONG | ibase::SQL_INT64 | ibase::SQL_INT128
        ) {
            i8::try_from(self.scale).map_err(|_| {
                FbError::from("Invalid fixed-point scale in the statement descriptor")
            })?;
        }

        // var.null_ind = 1;

        match sqltype as u32 {
            ibase::SQL_ARRAY => {
                self.sqltype = ibase::SQL_ARRAY as i16 + 1;
                self.data_length = 8;
                self.array_origin = rsfbclient_core::ArrayOrigin::from_qualified_names(
                    (!self.relation_schema.is_empty()).then(|| self.relation_schema.clone()),
                    self.relation_name.clone(),
                    self.field_name.clone(),
                );
            }
            ibase::SQL_TEXT | ibase::SQL_VARYING => {
                self.sqltype = ibase::SQL_VARYING as i16 + 1;
            }

            ibase::SQL_TIME_TZ if exact_zoned_times => {
                self.sqltype = ibase::SQL_TIME_TZ_EX as i16 + 1;
                self.scale = 0;
                self.data_length = 8;
            }
            ibase::SQL_TIMESTAMP_TZ if exact_zoned_timestamps => {
                self.sqltype = ibase::SQL_TIMESTAMP_TZ_EX as i16 + 1;
                self.scale = 0;
                self.data_length = 12;
            }

            ibase::SQL_TIMESTAMP_TZ | ibase::SQL_TIME_TZ | ibase::SQL_DEC16 | ibase::SQL_DEC34 => {
                self.source_sqltype = Some(sqltype as u32);
                self.data_length = 128;
                self.scale = 0;
                self.sqlsubtype = 0;
                self.sqltype = ibase::SQL_VARYING as i16 + 1;
            }

            ibase::SQL_INT128 => {
                self.data_length = mem::size_of::<i128>() as i16;
                self.sqltype = ibase::SQL_INT128 as i16 + 1;
            }

            ibase::SQL_SHORT | ibase::SQL_LONG | ibase::SQL_INT64 => {
                self.data_length = mem::size_of::<i64>() as i16;
                self.sqltype = ibase::SQL_INT64 as i16 + 1;
            }

            ibase::SQL_FLOAT | ibase::SQL_DOUBLE => {
                self.data_length = mem::size_of::<i64>() as i16;

                self.sqltype = ibase::SQL_DOUBLE as i16 + 1;
            }

            ibase::SQL_TIMESTAMP | ibase::SQL_TYPE_DATE | ibase::SQL_TYPE_TIME => {
                self.data_length = mem::size_of::<ibase::ISC_TIMESTAMP>() as i16;

                self.sqltype = ibase::SQL_TIMESTAMP as i16 + 1;
            }

            ibase::SQL_BLOB if self.sqlsubtype <= 1 => {
                self.sqltype = ibase::SQL_BLOB as i16 + 1;
            }

            ibase::SQL_BOOLEAN => {
                self.sqltype = ibase::SQL_BOOLEAN as i16 + 1;
            }

            sqltype => {
                return Err(format!("Unsupported column type ({})", sqltype).into());
            }
        }

        Ok(())
    }
}

/// Convert the xsqlda to blr (binary representation)
pub fn xsqlda_to_blr(xsqlda: &[XSqlVar]) -> Result<Bytes, FbError> {
    let mut blr = BytesMut::with_capacity(256);
    blr.put_slice(&[
        consts::blr::VERSION5,
        consts::blr::BEGIN,
        consts::blr::MESSAGE,
        0, // Message index
    ]);
    // Message length, * 2 as there is 1 msg for the param type and another for the nullind
    blr.put_u16_le(xsqlda.len() as u16 * 2);

    for var in xsqlda {
        // Remove nullable type indicator
        let sqltype = var.sqltype as u32 & (!1);

        match sqltype as u32 {
            ibase::SQL_VARYING => {
                if var.sqlsubtype as u16 == OCTETS_CHARSET_ID {
                    blr.put_u8(consts::blr::VARYING2);
                    blr.put_u16_le(OCTETS_CHARSET_ID);
                } else {
                    blr.put_u8(consts::blr::VARYING);
                }
                blr.put_i16_le(var.data_length);
            }

            ibase::SQL_INT64 => blr.put_slice(&[consts::blr::INT64, var.scale as u8]),

            ibase::SQL_INT128 => blr.put_slice(&[consts::blr::INT128, var.scale as u8]),

            ibase::SQL_DOUBLE => blr.put_u8(consts::blr::DOUBLE),

            ibase::SQL_TIMESTAMP => blr.put_u8(consts::blr::TIMESTAMP),
            ibase::SQL_TIME_TZ_EX => blr.put_u8(consts::blr::TIME_TZ_EX),
            ibase::SQL_TIMESTAMP_TZ_EX => blr.put_u8(consts::blr::TIMESTAMP_TZ_EX),

            ibase::SQL_ARRAY => blr.put_slice(&[consts::blr::QUAD, 0]),
            ibase::SQL_BLOB => blr.put_slice(&[consts::blr::QUAD, var.sqlsubtype as u8]),

            ibase::SQL_BOOLEAN => blr.put_u8(consts::blr::BOOL),

            sqltype => {
                return Err(format!("Conversion from sql type {} not implemented", sqltype).into());
            }
        }
        // Nullind
        blr.put_slice(&[consts::blr::SHORT, 0]);
    }

    blr.put_slice(&[consts::blr::END, consts::blr::EOC]);

    Ok(blr.freeze())
}

/// Data returned for a prepare statement
pub struct PrepareInfo {
    pub stmt_type: StmtType,
    pub param_count: usize,
    pub truncated: bool,
}

/// Parses the data from the `PrepareStatement` response.
///
/// XSqlDa data format: u8 type + optional data preceded by a u16 length.
/// Returns the statement type, xsqlda and an indicator if the data was truncated (xsqlda not entirely filled)
pub fn parse_xsqlda(resp: &mut Bytes, xsqlda: &mut Vec<XSqlVar>) -> Result<PrepareInfo, FbError> {
    parse_xsqlda_with_charset(resp, xsqlda, &rsfbclient_core::charset::UTF_8)
}

pub fn parse_xsqlda_with_charset(
    resp: &mut Bytes,
    xsqlda: &mut Vec<XSqlVar>,
    charset: &Charset,
) -> Result<PrepareInfo, FbError> {
    // Asserts that the first 7 bytes are the statement type information
    if resp.remaining() < 7 || resp[..3] != [ibase::isc_info_sql_stmt_type as u8, 0x04, 0x00] {
        return err_invalid_xsqlda();
    }
    resp.advance(3)?;

    let stmt_type =
        StmtType::try_from(resp.get_u32_le()? as u8).map_err(|e| FbError::Other(e.to_string()))?;

    // Asserts that the next 8 bytes are the start of the parameters data
    if resp.remaining() < 8
        || resp[..2]
            != [
                ibase::isc_info_sql_bind as u8,          // Start of param data
                ibase::isc_info_sql_describe_vars as u8, // Param count
            ]
    {
        return err_invalid_xsqlda();
    }
    resp.advance(2)?;
    // Parameter count

    // Assume 0x04 0x00
    resp.advance(2)?;

    let param_count = resp.get_u32_le()? as usize;

    while resp.remaining() > 0 && resp[0] == ibase::isc_info_sql_describe_end as u8 {
        // Indicates the end of param data, skip it as it appears only once. has one for each param
        resp.advance(1)?;
    }

    // Asserts that the next 8 bytes are the start of the columns data
    if resp.remaining() < 8
        || resp[..2]
            != [
                ibase::isc_info_sql_select as u8,        // Start of column data
                ibase::isc_info_sql_describe_vars as u8, // Column count
            ]
    {
        return err_invalid_xsqlda();
    }
    resp.advance(2)?;
    // Column count

    // Assume 0x04 0x00
    resp.advance(2)?;

    let col_len = resp.get_u32_le()? as usize;
    if col_len > 1024 {
        // Absurd quantity of rows, so must be an error (or else could panic trying to allocate too much RAM)
        return err_invalid_xsqlda();
    }
    if xsqlda.is_empty() {
        xsqlda.reserve(col_len);
    }

    let truncated = parse_select_items_with_charset(resp, xsqlda, charset)?;

    Ok(PrepareInfo {
        stmt_type,
        param_count,
        truncated,
    })
}

/// Fill the xsqlda with data from the cursor, return `true` if the data was truncated (needs more data to fill the xsqlda)
pub fn parse_select_items(resp: &mut Bytes, xsqlda: &mut Vec<XSqlVar>) -> Result<bool, FbError> {
    parse_select_items_with_charset(resp, xsqlda, &rsfbclient_core::charset::UTF_8)
}

pub fn parse_select_items_with_charset(
    resp: &mut Bytes,
    xsqlda: &mut Vec<XSqlVar>,
    charset: &Charset,
) -> Result<bool, FbError> {
    if resp.remaining() == 0 {
        return Ok(false);
    }

    let mut col_index = 0;

    let truncated = loop {
        // Get item code
        match resp.get_u8()? as u32 {
            // Column index
            ibase::isc_info_sql_sqlda_seq => {
                // Assume 0x04 0x00
                resp.advance(2)?;

                let col = resp.get_u32_le()?;
                if col == 0 {
                    // Index received starts on 1
                    return err_invalid_xsqlda();
                }
                col_index = col as usize - 1;

                if col_index >= xsqlda.len() {
                    xsqlda.push(Default::default());
                    // Must be the same
                    #[cfg(not(feature = "fuzz_testing"))]
                    debug_assert_eq!(xsqlda.len() - 1, col_index);
                }
            }

            ibase::isc_info_sql_type => {
                // Assume 0x04 0x00
                resp.advance(2)?;

                if let Some(var) = xsqlda.get_mut(col_index) {
                    var.sqltype = resp.get_i32_le()? as i16;
                } else {
                    return err_invalid_xsqlda();
                }
            }

            ibase::isc_info_sql_sub_type => {
                // Assume 0x04 0x00
                resp.advance(2)?;

                if let Some(var) = xsqlda.get_mut(col_index) {
                    var.sqlsubtype = resp.get_i32_le()? as i16;
                } else {
                    return err_invalid_xsqlda();
                }
            }

            ibase::isc_info_sql_scale => {
                // Assume 0x04 0x00
                resp.advance(2)?;

                if let Some(var) = xsqlda.get_mut(col_index) {
                    var.scale = resp.get_i32_le()? as i16;
                } else {
                    return err_invalid_xsqlda();
                }
            }

            ibase::isc_info_sql_length => {
                // Assume 0x04 0x00
                resp.advance(2)?;

                if let Some(var) = xsqlda.get_mut(col_index) {
                    var.data_length = resp.get_i32_le()? as i16;
                } else {
                    return err_invalid_xsqlda();
                }
            }

            ibase::isc_info_sql_null_ind => {
                // Assume 0x04 0x00
                resp.advance(2)?;

                if let Some(var) = xsqlda.get_mut(col_index) {
                    var.null_ind = resp.get_i32_le()? != 0;
                } else {
                    return err_invalid_xsqlda();
                }
            }

            ibase::isc_info_sql_field => {
                let len = resp.get_u16_le()? as usize;

                let mut buff = vec![0; len];
                resp.copy_to_slice(&mut buff)?;

                if let Some(var) = xsqlda.get_mut(col_index) {
                    var.field_name = charset.decode(buff)?;
                } else {
                    return err_invalid_xsqlda();
                }
            }

            ibase::isc_info_sql_relation => {
                let len = resp.get_u16_le()? as usize;

                let mut buff = vec![0; len];
                resp.copy_to_slice(&mut buff)?;

                if let Some(var) = xsqlda.get_mut(col_index) {
                    var.relation_name = charset.decode(buff)?;
                } else {
                    return err_invalid_xsqlda();
                }
            }

            ibase::isc_info_sql_relation_schema => {
                let len = resp.get_u16_le()? as usize;

                let mut buff = vec![0; len];
                resp.copy_to_slice(&mut buff)?;

                if let Some(var) = xsqlda.get_mut(col_index) {
                    var.relation_schema = charset.decode(buff)?;
                } else {
                    return err_invalid_xsqlda();
                }
            }

            // Older servers return isc_info_error for unknown tags such as
            // isc_info_sql_relation_schema (Firebird 6+).
            ibase::isc_info_error => {
                let len = resp.get_u16_le()? as usize;
                resp.advance(len)?;
            }

            ibase::isc_info_sql_owner => {
                let len = resp.get_u16_le()? as usize;

                let mut buff = vec![0; len];
                resp.copy_to_slice(&mut buff)?;

                if let Some(var) = xsqlda.get_mut(col_index) {
                    var.owner_name = charset.decode(buff)?;
                } else {
                    return err_invalid_xsqlda();
                }
            }

            ibase::isc_info_sql_alias => {
                let len = resp.get_u16_le()? as usize;

                let mut buff = vec![0; len];
                resp.copy_to_slice(&mut buff)?;

                if let Some(var) = xsqlda.get_mut(col_index) {
                    var.alias_name = Arc::from(charset.decode(buff)?);
                } else {
                    return err_invalid_xsqlda();
                }
            }

            // End of this column data
            ibase::isc_info_sql_describe_end => {}

            // Data truncated
            ibase::isc_info_truncated => break true,

            // End of the data
            ibase::isc_info_end => break false,

            item => {
                return Err(FbError::Other(format!(
                    "Invalid item received in the xsqlda: {}",
                    item
                )));
            }
        }
    };

    Ok(truncated)
}

fn err_invalid_xsqlda<T>() -> Result<T, FbError> {
    Err(FbError::Other(
        "Invalid Xsqlda received from server".to_string(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_point_int128_keeps_its_signed_scale() {
        let mut var = XSqlVar {
            sqltype: ibase::SQL_INT128 as i16 + 1,
            scale: -4,
            sqlsubtype: 2,
            data_length: 16,
            ..Default::default()
        };

        var.coerce(false).unwrap();

        assert_eq!(var.sqltype, ibase::SQL_INT128 as i16 + 1);
        assert_eq!(var.scale, -4);
        assert_eq!(var.data_length, mem::size_of::<i128>() as i16);

        let blr = xsqlda_to_blr(&[var]).unwrap();
        assert_eq!(&blr[6..8], &[consts::blr::INT128, (-4i8) as u8]);
    }

    #[test]
    fn integer_int128_is_preserved() {
        let mut var = XSqlVar {
            sqltype: ibase::SQL_INT128 as i16 + 1,
            scale: 0,
            sqlsubtype: 0,
            data_length: 16,
            ..Default::default()
        };

        var.coerce(false).unwrap();

        assert_eq!(var.sqltype, ibase::SQL_INT128 as i16 + 1);
        assert_eq!(var.scale, 0);
        assert_eq!(var.data_length, mem::size_of::<i128>() as i16);

        let blr = xsqlda_to_blr(&[var]).unwrap();
        assert_eq!(&blr[6..8], &[consts::blr::INT128, 0]);
    }
}

#[cfg(test)]
mod metadata_charset_tests {
    use super::*;
    #[test]
    fn wire_metadata_uses_the_attachment_charset_for_all_identifiers() {
        let mut response = vec![9, 4, 0, 1, 0, 0, 0];
        for tag in [16, 17, 18, 19] {
            response.extend([tag, 2, 0, 0xc6, 0xc6]);
        }
        response.extend([8, 1]);
        let mut columns = Vec::new();
        assert!(!parse_select_items_with_charset(
            &mut Bytes::from(response.clone()),
            &mut columns,
            &rsfbclient_core::charset::WIN_1251
        )
        .unwrap());
        let column = &columns[0];
        assert_eq!(column.field_name, "ЖЖ");
        assert_eq!(column.relation_name, "ЖЖ");
        assert_eq!(column.owner_name, "ЖЖ");
        assert_eq!(&*column.alias_name, "ЖЖ");
        assert!(parse_select_items(&mut Bytes::from(response), &mut Vec::new()).is_err());
    }

    #[test]
    fn wire_metadata_parses_relation_schema_and_ignores_info_error() {
        let mut fb6 = vec![9, 4, 0, 1, 0, 0, 0];
        fb6.extend([ibase::isc_info_sql_relation as u8, 2, 0, b'T', b'1']);
        fb6.extend([
            ibase::isc_info_sql_relation_schema as u8,
            3,
            0,
            b'A',
            b'P',
            b'P',
        ]);
        fb6.extend([ibase::isc_info_sql_field as u8, 3, 0, b'A', b'R', b'R']);
        fb6.extend([8, 1]);
        let mut columns = Vec::new();
        assert!(!parse_select_items_with_charset(
            &mut Bytes::from(fb6),
            &mut columns,
            &rsfbclient_core::charset::UTF_8
        )
        .unwrap());
        assert_eq!(columns[0].relation_schema, "APP");
        columns[0].sqltype = ibase::SQL_ARRAY as i16 + 1;
        columns[0].coerce(false).unwrap();
        let origin = columns[0].array_origin.as_ref().unwrap();
        assert_eq!(origin.schema.as_deref(), Some("APP"));
        assert_eq!(origin.relation, "T1");
        assert_eq!(origin.field, "ARR");

        let mut fb5 = vec![9, 4, 0, 1, 0, 0, 0];
        fb5.extend([ibase::isc_info_sql_relation as u8, 2, 0, b'T', b'1']);
        fb5.extend([
            ibase::isc_info_error as u8,
            5,
            0,
            ibase::isc_info_sql_relation_schema as u8,
            1,
            0,
            0,
            0,
        ]);
        fb5.extend([8, 1]);
        let mut columns = Vec::new();
        assert!(!parse_select_items_with_charset(
            &mut Bytes::from(fb5),
            &mut columns,
            &rsfbclient_core::charset::UTF_8
        )
        .unwrap());
        assert_eq!(columns[0].relation_schema, "");
    }
}
