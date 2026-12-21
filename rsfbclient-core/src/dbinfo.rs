//! Database information (`isc_database_info` / `op_info_database`): the
//! header-page numbers a health check wants — page size, ODS, the four
//! transaction counters, sweep interval, forced writes — plus the live
//! counters (reads, writes, attachments, limbo transactions).
//!
//! The request is a list of item tags; the reply is a stream of
//! `tag, u16 LE length, value` items ending in `isc_info_end`. Integers are
//! little-endian and as wide as the length says (4 bytes, or 8 on 3.0+ when
//! a transaction id no longer fits in 32 bits), so every number is decoded
//! by length.

use crate::{ibase, FbTimestamp};

/// The database information item tags as bytes, named as in `ibase.h` (the
/// bindings carry them as `db_info_types_*`).
#[allow(non_upper_case_globals)]
mod item {
    use crate::ibase;
    pub const isc_info_active_tran_count: u8 =
        ibase::db_info_types_isc_info_active_tran_count as u8;
    pub const isc_info_allocation: u8 = ibase::db_info_types_isc_info_allocation as u8;
    pub const isc_info_attachment_id: u8 = ibase::db_info_types_isc_info_attachment_id as u8;
    pub const isc_info_creation_date: u8 = ibase::db_info_types_isc_info_creation_date as u8;
    pub const isc_info_db_read_only: u8 = ibase::db_info_types_isc_info_db_read_only as u8;
    pub const isc_info_db_size_in_pages: u8 = ibase::db_info_types_isc_info_db_size_in_pages as u8;
    pub const isc_info_db_sql_dialect: u8 = ibase::db_info_types_isc_info_db_sql_dialect as u8;
    pub const isc_info_fetches: u8 = ibase::db_info_types_isc_info_fetches as u8;
    pub const isc_info_firebird_version: u8 = ibase::db_info_types_isc_info_firebird_version as u8;
    pub const isc_info_forced_writes: u8 = ibase::db_info_types_isc_info_forced_writes as u8;
    pub const isc_info_limbo: u8 = ibase::db_info_types_isc_info_limbo as u8;
    pub const isc_info_marks: u8 = ibase::db_info_types_isc_info_marks as u8;
    pub const isc_info_next_transaction: u8 = ibase::db_info_types_isc_info_next_transaction as u8;
    pub const isc_info_no_reserve: u8 = ibase::db_info_types_isc_info_no_reserve as u8;
    pub const isc_info_num_buffers: u8 = ibase::db_info_types_isc_info_num_buffers as u8;
    pub const isc_info_ods_minor_version: u8 =
        ibase::db_info_types_isc_info_ods_minor_version as u8;
    pub const isc_info_ods_version: u8 = ibase::db_info_types_isc_info_ods_version as u8;
    pub const isc_info_oldest_active: u8 = ibase::db_info_types_isc_info_oldest_active as u8;
    pub const isc_info_oldest_snapshot: u8 = ibase::db_info_types_isc_info_oldest_snapshot as u8;
    pub const isc_info_oldest_transaction: u8 =
        ibase::db_info_types_isc_info_oldest_transaction as u8;
    pub const isc_info_page_size: u8 = ibase::db_info_types_isc_info_page_size as u8;
    pub const isc_info_reads: u8 = ibase::db_info_types_isc_info_reads as u8;
    pub const isc_info_set_page_buffers: u8 = ibase::db_info_types_isc_info_set_page_buffers as u8;
    pub const isc_info_sweep_interval: u8 = ibase::db_info_types_isc_info_sweep_interval as u8;
    pub const isc_info_user_names: u8 = ibase::db_info_types_isc_info_user_names as u8;
    pub const isc_info_writes: u8 = ibase::db_info_types_isc_info_writes as u8;
    pub const fb_info_counts_scope_att: u8 = ibase::db_info_types_fb_info_counts_scope_att as u8;
    pub const fb_info_counts_scope_db: u8 = ibase::db_info_types_fb_info_counts_scope_db as u8;
}

/// Scope for `isc_database_info` page/record/memory counters (Firebird 6+).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DbInfoCounterScope {
    /// Counters for the current attachment (`fb_info_counts_scope_att`).
    Attachment,
    /// Counters aggregated across the entire database (`fb_info_counts_scope_db`).
    Database,
}

/// One raw item of a database information reply.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DbInfoItem {
    pub tag: u8,
    pub data: Vec<u8>,
}

/// Split a reply into its items. Stops at `isc_info_end`, `isc_info_truncated`
/// or the first byte that cannot be read.
pub fn parse_db_info(buffer: &[u8]) -> Vec<DbInfoItem> {
    split_reply(buffer).0
}

/// The items of a reply and the length of the reply they came from: up to
/// and including the end marker, or up to the first byte that cannot be read.
fn split_reply(buffer: &[u8]) -> (Vec<DbInfoItem>, usize) {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < buffer.len() {
        let tag = buffer[i];
        if tag as u32 == ibase::isc_info_end || tag as u32 == ibase::isc_info_truncated {
            return (out, i + 1);
        }
        // Firebird 6 echoes counter-scope switchers as bare 1-byte markers without a length prefix.
        if tag == item::fb_info_counts_scope_att || tag == item::fb_info_counts_scope_db {
            out.push(DbInfoItem {
                tag,
                data: Vec::new(),
            });
            i += 1;
            continue;
        }
        let Some(len) = buffer
            .get(i + 1..i + 3)
            .map(|s| u16::from_le_bytes([s[0], s[1]]) as usize)
        else {
            break;
        };
        let end = i + 3 + len;
        if end > buffer.len() {
            break;
        }
        out.push(DbInfoItem {
            tag,
            data: buffer[i + 3..end].to_vec(),
        });
        i = end;
    }
    (out, i)
}

/// A little-endian integer of 1, 2, 4 or 8 bytes (`isc_portable_integer`).
pub fn int_of(data: &[u8]) -> i64 {
    match data.len() {
        0 => 0,
        1 => data[0] as i8 as i64,
        2 => i16::from_le_bytes([data[0], data[1]]) as i64,
        4 => i32::from_le_bytes([data[0], data[1], data[2], data[3]]) as i64,
        8 => {
            let mut a = [0u8; 8];
            a.copy_from_slice(data);
            i64::from_le_bytes(a)
        }
        n => {
            // An odd width: take what fits, little-endian.
            let mut a = [0u8; 8];
            a[..n.min(8)].copy_from_slice(&data[..n.min(8)]);
            i64::from_le_bytes(a)
        }
    }
}

/// The items [`DbInfo::parse`] understands, in one request. Every one of
/// them exists on Firebird 2.5; a server that does not know an item answers
/// it with `isc_info_error`, which the parser skips.
pub fn health_items() -> Vec<u8> {
    vec![
        item::isc_info_page_size,
        item::isc_info_ods_version,
        item::isc_info_ods_minor_version,
        item::isc_info_oldest_transaction,
        item::isc_info_oldest_active,
        item::isc_info_oldest_snapshot,
        item::isc_info_next_transaction,
        item::isc_info_active_tran_count,
        item::isc_info_sweep_interval,
        item::isc_info_forced_writes,
        item::isc_info_no_reserve,
        item::isc_info_db_read_only,
        item::isc_info_db_sql_dialect,
        item::isc_info_set_page_buffers,
        item::isc_info_num_buffers,
        item::isc_info_allocation,
        item::isc_info_db_size_in_pages,
        item::isc_info_attachment_id,
        item::isc_info_creation_date,
        item::isc_info_reads,
        item::isc_info_writes,
        item::isc_info_fetches,
        item::isc_info_marks,
        item::isc_info_limbo,
        item::isc_info_user_names,
        item::isc_info_firebird_version,
        ibase::isc_info_end as u8,
    ]
}

/// Like [`health_items`], but inserts a Firebird 6+ counter-scope switcher
/// (`fb_info_counts_scope_att` or `fb_info_counts_scope_db`) before the
/// `reads`/`writes`/`fetches`/`marks` items.
pub fn health_items_with_scope(scope: DbInfoCounterScope) -> Vec<u8> {
    let scope_tag = match scope {
        DbInfoCounterScope::Attachment => item::fb_info_counts_scope_att,
        DbInfoCounterScope::Database => item::fb_info_counts_scope_db,
    };
    vec![
        item::isc_info_page_size,
        item::isc_info_ods_version,
        item::isc_info_ods_minor_version,
        item::isc_info_oldest_transaction,
        item::isc_info_oldest_active,
        item::isc_info_oldest_snapshot,
        item::isc_info_next_transaction,
        item::isc_info_active_tran_count,
        item::isc_info_sweep_interval,
        item::isc_info_forced_writes,
        item::isc_info_no_reserve,
        item::isc_info_db_read_only,
        item::isc_info_db_sql_dialect,
        item::isc_info_set_page_buffers,
        item::isc_info_num_buffers,
        item::isc_info_allocation,
        item::isc_info_db_size_in_pages,
        item::isc_info_attachment_id,
        item::isc_info_creation_date,
        scope_tag,
        item::isc_info_reads,
        item::isc_info_writes,
        item::isc_info_fetches,
        item::isc_info_marks,
        item::isc_info_limbo,
        item::isc_info_user_names,
        item::isc_info_firebird_version,
        ibase::isc_info_end as u8,
    ]
}

/// The answer to [`health_items`], decoded. Every field is `None` when the
/// server did not answer that item; [`DbInfo::raw`] keeps the reply as it
/// came, for the items this struct does not decode.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DbInfo {
    pub page_size: Option<u32>,
    pub ods_major: Option<u32>,
    pub ods_minor: Option<u32>,
    pub oldest_transaction: Option<i64>,
    pub oldest_active: Option<i64>,
    pub oldest_snapshot: Option<i64>,
    pub next_transaction: Option<i64>,
    pub active_transactions: Option<i64>,
    pub sweep_interval: Option<u32>,
    pub forced_writes: Option<bool>,
    /// `true` when pages are filled completely (`gfix -use full`).
    pub no_reserve: Option<bool>,
    pub read_only: Option<bool>,
    pub sql_dialect: Option<u32>,
    /// The header's page-buffer count (0 = server default).
    pub page_buffers: Option<u32>,
    /// Cache pages actually in use by this engine.
    pub buffers_in_use: Option<u32>,
    /// Highest allocated page number.
    pub allocation: Option<i64>,
    pub size_in_pages: Option<i64>,
    pub attachment_id: Option<i64>,
    pub creation_date: Option<FbTimestamp>,
    /// Counter scope confirmed by the server (Firebird 6+ only).
    pub counter_scope: Option<DbInfoCounterScope>,
    pub reads: Option<i64>,
    pub writes: Option<i64>,
    pub fetches: Option<i64>,
    pub marks: Option<i64>,
    /// Ids of the transactions in limbo.
    pub limbo: Vec<i64>,
    /// One entry per attachment (the names the engine lets this user see).
    pub user_names: Vec<String>,
    /// Version lines (`Firebird/Linux/AMD/Intel/x64 (access method), version
    /// "LI-V5.0.1.1469 Firebird 5.0"`).
    pub versions: Vec<String>,
    /// The server's reply, up to and including its end marker: the
    /// `tag, u16 LE length, value` stream the fields above were decoded from.
    /// [`parse_db_info`] splits it into items.
    pub raw: Vec<u8>,
}

impl DbInfo {
    /// Decode a reply to [`health_items`].
    pub fn parse(buffer: &[u8]) -> DbInfo {
        let (items, len) = split_reply(buffer);
        let mut info = DbInfo {
            raw: buffer[..len].to_vec(),
            ..DbInfo::default()
        };
        for it in items {
            let d = &it.data;
            match it.tag {
                item::isc_info_page_size => info.page_size = Some(int_of(d) as u32),
                item::isc_info_ods_version => info.ods_major = Some(int_of(d) as u32),
                item::isc_info_ods_minor_version => info.ods_minor = Some(int_of(d) as u32),
                item::isc_info_oldest_transaction => info.oldest_transaction = Some(int_of(d)),
                item::isc_info_oldest_active => info.oldest_active = Some(int_of(d)),
                item::isc_info_oldest_snapshot => info.oldest_snapshot = Some(int_of(d)),
                item::isc_info_next_transaction => info.next_transaction = Some(int_of(d)),
                item::isc_info_active_tran_count => info.active_transactions = Some(int_of(d)),
                item::isc_info_sweep_interval => info.sweep_interval = Some(int_of(d) as u32),
                item::isc_info_forced_writes => info.forced_writes = Some(int_of(d) != 0),
                item::isc_info_no_reserve => info.no_reserve = Some(int_of(d) != 0),
                item::isc_info_db_read_only => info.read_only = Some(int_of(d) != 0),
                item::isc_info_db_sql_dialect => info.sql_dialect = Some(int_of(d) as u32),
                item::isc_info_set_page_buffers => info.page_buffers = Some(int_of(d) as u32),
                item::isc_info_num_buffers => info.buffers_in_use = Some(int_of(d) as u32),
                item::isc_info_allocation => info.allocation = Some(int_of(d)),
                item::isc_info_db_size_in_pages => info.size_in_pages = Some(int_of(d)),
                item::isc_info_attachment_id => info.attachment_id = Some(int_of(d)),
                item::fb_info_counts_scope_att => {
                    info.counter_scope = Some(DbInfoCounterScope::Attachment)
                }
                item::fb_info_counts_scope_db => {
                    info.counter_scope = Some(DbInfoCounterScope::Database)
                }
                item::isc_info_reads => info.reads = Some(int_of(d)),
                item::isc_info_writes => info.writes = Some(int_of(d)),
                item::isc_info_fetches => info.fetches = Some(int_of(d)),
                item::isc_info_marks => info.marks = Some(int_of(d)),
                item::isc_info_limbo => info.limbo.push(int_of(d)),
                item::isc_info_creation_date => {
                    if d.len() >= 8 {
                        let date = i32::from_le_bytes([d[0], d[1], d[2], d[3]]);
                        let time = u32::from_le_bytes([d[4], d[5], d[6], d[7]]);
                        info.creation_date = Some(FbTimestamp::new(date, time));
                    }
                }
                item::isc_info_user_names => {
                    // The payload is one name: a one-byte length, then the bytes.
                    if let Some(&n) = d.first() {
                        let end = (1 + n as usize).min(d.len());
                        info.user_names
                            .push(String::from_utf8_lossy(&d[1..end]).trim_end().to_string());
                    }
                }
                item::isc_info_firebird_version => {
                    // A count byte, then `len, bytes` per line.
                    let mut i = 1usize;
                    let count = d.first().copied().unwrap_or(0) as usize;
                    for _ in 0..count {
                        let Some(&len) = d.get(i) else { break };
                        let end = (i + 1 + len as usize).min(d.len());
                        info.versions
                            .push(String::from_utf8_lossy(&d[i + 1..end]).to_string());
                        i = end;
                    }
                }
                _ => {}
            }
        }
        info
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(tag: u8, data: &[u8]) -> Vec<u8> {
        let mut v = vec![tag];
        v.extend_from_slice(&(data.len() as u16).to_le_bytes());
        v.extend_from_slice(data);
        v
    }

    #[test]
    fn integers_decode_by_width() {
        assert_eq!(int_of(&[1]), 1);
        assert_eq!(int_of(&[0xff]), -1);
        assert_eq!(int_of(&[0x00, 0x20, 0, 0]), 8192);
        assert_eq!(int_of(&[0, 0, 0, 0, 1, 0, 0, 0]), 1 << 32);
        assert_eq!(int_of(&[]), 0);
    }

    #[test]
    fn health_reply_parses_mixed_widths_and_lists() {
        let mut b = Vec::new();
        b.extend(item(item::isc_info_page_size, &8192u32.to_le_bytes()));
        b.extend(item(item::isc_info_ods_version, &13u32.to_le_bytes()));
        b.extend(item(item::isc_info_ods_minor_version, &1u32.to_le_bytes()));
        b.extend(item(
            item::isc_info_oldest_transaction,
            &100u32.to_le_bytes(),
        ));
        b.extend(item(item::isc_info_oldest_active, &150u32.to_le_bytes()));
        b.extend(item(item::isc_info_oldest_snapshot, &150u32.to_le_bytes()));
        // 3.0+: an id beyond i32 arrives as 8 bytes.
        b.extend(item(
            item::isc_info_next_transaction,
            &5_000_000_000u64.to_le_bytes(),
        ));
        b.extend(item(item::isc_info_sweep_interval, &20000u32.to_le_bytes()));
        b.extend(item(item::isc_info_forced_writes, &[1]));
        b.extend(item(item::isc_info_no_reserve, &[0]));
        b.extend(item(item::isc_info_db_read_only, &[0]));
        b.extend(item(item::isc_info_limbo, &77u32.to_le_bytes()));
        b.extend(item(item::isc_info_limbo, &78u32.to_le_bytes()));
        b.extend(item(item::isc_info_user_names, b"\x06SYSDBA"));
        b.extend(item(item::isc_info_user_names, b"\x04JOHN"));
        // An item the server did not know.
        b.extend(item(ibase::isc_info_error as u8, &[0, 0, 0, 0]));
        b.extend(item(item::isc_info_firebird_version, b"\x01\x05LI-V5"));
        // 2026-10-27 = MJD 61340 since 1858-11-17; 09:01:33.0000 in 1/10000 s.
        let mut cd = 61340i32.to_le_bytes().to_vec();
        cd.extend_from_slice(&((9 * 3600 + 60 + 33) as u32 * 10000).to_le_bytes());
        b.extend(item(item::isc_info_creation_date, &cd));
        b.push(ibase::isc_info_end as u8);

        let info = DbInfo::parse(&b);
        assert_eq!(info.page_size, Some(8192));
        assert_eq!((info.ods_major, info.ods_minor), (Some(13), Some(1)));
        assert_eq!(info.oldest_transaction, Some(100));
        assert_eq!(info.next_transaction, Some(5_000_000_000));
        assert_eq!(info.sweep_interval, Some(20000));
        assert_eq!(info.forced_writes, Some(true));
        assert_eq!(info.no_reserve, Some(false));
        assert_eq!(info.read_only, Some(false));
        assert_eq!(info.limbo, vec![77, 78]);
        assert_eq!(info.user_names, vec!["SYSDBA", "JOHN"]);
        assert_eq!(info.versions, vec!["LI-V5"]);
        let cd = info.creation_date.expect("creation date");
        assert_eq!(cd.to_string(), "2026-10-27 09:01:33");
        assert_eq!(info.reads, None, "unasked items stay None");
        // The raw reply is kept whole, the unknown item included.
        assert_eq!(info.raw, b);
        assert!(parse_db_info(&info.raw)
            .iter()
            .any(|it| it.tag == ibase::isc_info_error as u8));
    }

    #[test]
    fn raw_stops_at_the_end_marker() {
        let mut b = item(item::isc_info_page_size, &4096u32.to_le_bytes());
        b.push(ibase::isc_info_end as u8);
        let reply = b.len();
        // The rest of the server's buffer is padding.
        b.extend_from_slice(&[0; 32]);
        assert_eq!(DbInfo::parse(&b).raw.len(), reply);
    }

    #[test]
    fn truncated_and_short_replies_keep_what_is_whole() {
        let mut b = item(item::isc_info_page_size, &4096u32.to_le_bytes());
        b.push(ibase::isc_info_truncated as u8);
        b.extend(item(item::isc_info_sweep_interval, &1u32.to_le_bytes()));
        let info = DbInfo::parse(&b);
        assert_eq!(info.page_size, Some(4096));
        assert_eq!(info.sweep_interval, None);
        assert_eq!(
            info.raw.len(),
            8,
            "the raw reply ends at the truncation marker"
        );
        // A length that overruns the buffer ends the parse without a panic.
        assert_eq!(parse_db_info(&[14, 9, 0, 1, 2]), vec![]);
    }

    #[test]
    fn health_items_end_with_the_end_marker() {
        let items = health_items();
        assert_eq!(*items.last().unwrap(), ibase::isc_info_end as u8);
        assert!(items.contains(&item::isc_info_next_transaction));
    }

    #[test]
    fn counter_scope_markers_parse_without_length_prefix() {
        let req = health_items_with_scope(DbInfoCounterScope::Database);
        let scope_pos = req
            .iter()
            .position(|&b| b == item::fb_info_counts_scope_db)
            .expect("database scope tag");
        let reads_pos = req
            .iter()
            .position(|&b| b == item::isc_info_reads)
            .expect("reads tag");
        assert!(scope_pos < reads_pos);
        assert_eq!(*req.last().unwrap(), ibase::isc_info_end as u8);

        // Firebird 6 echoes fb_info_counts_scope_db as a single byte (no u16 length).
        let mut b = Vec::new();
        b.extend(item(item::isc_info_page_size, &8192u32.to_le_bytes()));
        b.push(item::fb_info_counts_scope_db);
        b.extend(item(item::isc_info_reads, &42u32.to_le_bytes()));
        b.extend(item(item::isc_info_fetches, &99u32.to_le_bytes()));
        b.push(ibase::isc_info_end as u8);

        let info = DbInfo::parse(&b);
        assert_eq!(info.page_size, Some(8192));
        assert_eq!(info.counter_scope, Some(DbInfoCounterScope::Database));
        assert_eq!(info.reads, Some(42));
        assert_eq!(info.fetches, Some(99));

        // Pre-Firebird 6 returns isc_info_error for the unknown scope tag.
        let mut legacy = Vec::new();
        legacy.extend(item(
            ibase::isc_info_error as u8,
            &[item::fb_info_counts_scope_db, 1, 0, 0, 0],
        ));
        legacy.extend(item(item::isc_info_reads, &7u32.to_le_bytes()));
        legacy.push(ibase::isc_info_end as u8);

        let info = DbInfo::parse(&legacy);
        assert_eq!(info.counter_scope, None);
        assert_eq!(info.reads, Some(7));
    }
}
