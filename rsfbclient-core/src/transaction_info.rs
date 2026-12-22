//! Transaction numbers reported by Firebird for one active transaction.

use crate::{ibase, FbError};

/// Firebird's view of the current transaction and its transaction horizons.
///
/// These numbers belong to this transaction. They are not commit sequence
/// numbers, table versions or a replacement for transaction isolation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct TransactionInfo {
    /// The transaction ID (`isc_info_tra_id`).
    pub id: u64,
    /// Oldest interesting transaction (`isc_info_tra_oldest_interesting`).
    pub oldest_interesting: u64,
    /// Oldest snapshot (`isc_info_tra_oldest_snapshot`). Firebird 5 exposes
    /// the same underlying value as MON$TRANSACTIONS.MON$OLDEST_ACTIVE.
    pub oldest_snapshot: u64,
    /// Oldest active number reported by `isc_info_tra_oldest_active`.
    /// This can differ from `oldest_snapshot`, e.g. after retaining a transaction.
    pub oldest_active: u64,
}

#[doc(hidden)]
pub const ITEMS: [u8; 4] = [
    ibase::isc_info_tra_id as u8,
    ibase::isc_info_tra_oldest_interesting as u8,
    ibase::isc_info_tra_oldest_snapshot as u8,
    ibase::isc_info_tra_oldest_active as u8,
];

// A tag, a two-byte length and an up-to-eight-byte number per item, then the
// end marker. Leave space for the server's truncation/error markers as well.
#[doc(hidden)]
pub const BUFFER_LEN: usize = 64;

/// Decode the reply to this module's fixed request. Never use a missing
/// horizon as if it were a transaction number.
#[doc(hidden)]
pub fn decode(mut input: &[u8]) -> Result<TransactionInfo, FbError> {
    let mut values = [None; ITEMS.len()];
    while let Some((&tag, rest)) = input.split_first() {
        match u32::from(tag) {
            ibase::isc_info_end => {
                let [Some(id), Some(oldest_interesting), Some(oldest_snapshot), Some(oldest_active)] =
                    values
                else {
                    return Err("Incomplete transaction information".into());
                };
                return Ok(TransactionInfo {
                    id,
                    oldest_interesting,
                    oldest_snapshot,
                    oldest_active,
                });
            }
            ibase::isc_info_truncated => return Err("Truncated transaction information".into()),
            ibase::isc_info_error => {
                return Err("Firebird rejected a transaction information item".into())
            }
            _ => {}
        }
        let index = ITEMS
            .iter()
            .position(|&item| tag == item)
            .ok_or("Unexpected transaction information item")?;
        let [lo, hi, data @ ..] = rest else {
            return Err("Missing transaction information length".into());
        };
        let len = usize::from(u16::from_le_bytes([*lo, *hi]));
        let bytes = data
            .get(..len)
            .ok_or("Short transaction information item")?;
        if !matches!(len, 4 | 8) {
            return Err("Invalid transaction number length".into());
        }
        let mut word = [0; 8];
        word[..len].copy_from_slice(bytes);
        let number = u64::from_le_bytes(word);
        if values[index].replace(number).is_some() {
            return Err("Duplicate transaction information item".into());
        }
        input = &data[len..];
    }
    Err("Missing transaction information end marker".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reply() -> Vec<u8> {
        let mut data = Vec::new();
        for (i, &tag) in ITEMS.iter().enumerate().rev() {
            let width = if i % 2 == 0 { 8 } else { 4 };
            data.extend([tag, width, 0]);
            data.extend(&((1u64 << 35) + (1 << 31) + i as u64).to_le_bytes()[..width as usize]);
        }
        data.push(ibase::isc_info_end as u8);
        data
    }

    #[test]
    fn signed_boundaries_and_item_order() {
        let mut bytes = reply();
        bytes.extend([0; 16]);
        let info = decode(&bytes).unwrap();
        assert_eq!(info.id, (1 << 35) + (1 << 31));
        assert_eq!(info.oldest_interesting, (1 << 31) + 1);
        assert_eq!(info.oldest_snapshot, info.id + 2);
        assert_eq!(info.oldest_active, (1 << 31) + 3);
    }

    #[test]
    fn rejects_missing_duplicate_unsupported_and_short_replies() {
        let data = reply();
        for n in 0..data.len() {
            assert!(decode(&data[..n]).is_err());
        }
        for tag in [
            ibase::isc_info_error,
            ibase::isc_info_truncated,
            ibase::isc_info_end,
            254,
        ] {
            let mut malformed = data.clone();
            malformed[0] = tag as u8;
            assert!(decode(&malformed).is_err());
        }
        let mut duplicate = data.clone();
        duplicate[0] = ITEMS[0];
        assert!(decode(&duplicate).is_err());
        for len in [0, 1, 3, 9, 255] {
            let mut malformed = data.clone();
            malformed[1] = len;
            assert!(decode(&malformed).is_err());
        }
    }
}
