//! Firebird attachment information returned outside a SQL transaction.

use crate::{ibase, FbError};

const DATABASE_GUID: u8 = 144;
const DATABASE_FILE_ID: u8 = 145;

pub const DATABASE_IDENTITY_ITEMS: [u8; 2] = [DATABASE_GUID, DATABASE_FILE_ID];
pub const LIMBO_TRANSACTION_ITEM: [u8; 1] = [ibase::db_info_types_isc_info_limbo as u8];

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct DatabaseIdentity {
    pub guid: String,
    pub file_id: String,
}

pub fn parse_database_identity(mut response: &[u8]) -> Result<DatabaseIdentity, FbError> {
    const MALFORMED: &str = "Firebird returned incomplete database identity information";
    let mut guid = None;
    let mut file_id = None;
    loop {
        let (&tag, rest) = response.split_first().ok_or(MALFORMED)?;
        let destination = match u32::from(tag) {
            ibase::isc_info_end => {
                return Ok(DatabaseIdentity {
                    guid: guid.ok_or(MALFORMED)?,
                    file_id: file_id.ok_or(MALFORMED)?,
                });
            }
            ibase::isc_info_error => {
                return Err("Firebird refused the database identity request".into())
            }
            ibase::isc_info_truncated => return Err(MALFORMED.into()),
            _ => match tag {
                DATABASE_GUID if guid.is_none() => &mut guid,
                DATABASE_FILE_ID if file_id.is_none() => &mut file_id,
                _ => return Err(MALFORMED.into()),
            },
        };
        let (&[low, high], contents) = rest.split_first_chunk::<2>().ok_or(MALFORMED)?;
        let length = usize::from(u16::from_le_bytes([low, high]));
        let value = std::str::from_utf8(contents.get(..length).ok_or(MALFORMED)?)
            .map_err(|_| MALFORMED)?
            .trim();
        if value.is_empty() || value.contains('\0') {
            return Err(MALFORMED.into());
        }
        *destination = Some(value.to_owned());
        response = &contents[length..];
    }
}

pub fn parse_limbo_ids(mut response: &[u8]) -> Result<Vec<u64>, FbError> {
    const MALFORMED: &str = "Firebird returned invalid limbo transaction information";
    let mut ids = Vec::new();
    loop {
        let (&tag, rest) = response.split_first().ok_or(MALFORMED)?;
        match u32::from(tag) {
            ibase::isc_info_end => return Ok(ids),
            ibase::isc_info_error => {
                return Err("Firebird refused the limbo information request".into())
            }
            ibase::isc_info_truncated => {
                return Err(
                    "The limbo transaction list exceeds the database information buffer".into(),
                );
            }
            ibase::db_info_types_isc_info_limbo => {}
            _ => return Err(MALFORMED.into()),
        }
        let (&[low, high], contents) = rest.split_first_chunk::<2>().ok_or(MALFORMED)?;
        let length = usize::from(u16::from_le_bytes([low, high]));
        let mut number = [0; 8];
        if !(1..=number.len()).contains(&length) {
            return Err(MALFORMED.into());
        }
        let (bytes, rest) = contents.split_at_checked(length).ok_or(MALFORMED)?;
        number[..length].copy_from_slice(bytes);
        let id = u64::from_le_bytes(number);
        if id == 0 {
            return Err(MALFORMED.into());
        }
        ids.push(id);
        response = rest;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_parser_requires_both_values_and_a_complete_response() {
        let complete = [144, 1, 0, b'G', 145, 2, 0, b'I', b'D', 1, 0];
        assert_eq!(
            parse_database_identity(&complete).unwrap(),
            DatabaseIdentity {
                guid: "G".into(),
                file_id: "ID".into(),
            }
        );
        assert!(parse_database_identity(&complete[..9]).is_err());
        assert!(parse_database_identity(&[144, 1, 0, b'G', 1]).is_err());
        assert!(parse_database_identity(&[144, 1, 0, b'G', 144, 1, 0, b'G', 1]).is_err());
        assert!(parse_database_identity(&[2, 1]).is_err());
        assert!(parse_database_identity(&[3, 0, 0, 1]).is_err());
    }

    #[test]
    fn limbo_parser_requires_an_end_marker_and_keeps_wide_ids() {
        let complete = [16, 4, 0, 8, 0, 0, 0, 16, 8, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1];
        assert_eq!(parse_limbo_ids(&complete).unwrap(), [8, 4_294_967_297]);
        assert!(parse_limbo_ids(&complete[..18]).is_err());
        assert!(parse_limbo_ids(&[16, 4, 0, 8, 0, 0, 0, 2]).is_err());
        assert!(parse_limbo_ids(&[16, 0, 0, 1]).is_err());
        assert!(parse_limbo_ids(&[1]).unwrap().is_empty());
    }
}
