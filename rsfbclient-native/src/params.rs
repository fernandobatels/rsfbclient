use std::{mem, ptr};

use crate::{
    ibase::{self, IBase},
    status::Status,
    xsqlda::XSqlDa,
};
use rsfbclient_core::{Charset, FbError, SqlType, MAX_TEXT_LENGTH};

use ParamBufferData::*;

/// Stores the data needed to send the parameters
pub struct Params {
    /// Input xsqlda
    pub(crate) xsqlda: Option<XSqlDa>,

    /// Data used by the xsqlda above
    _buffers: Vec<ParamBuffer>,
}

impl Params {
    /// Validate and set the parameters of a statement
    pub(crate) fn new<T: IBase>(
        db_handle: &mut ibase::isc_db_handle,
        tr_handle: &mut ibase::isc_tr_handle,
        ibase: &T,
        status: &mut Status,
        stmt_handle: &mut ibase::isc_stmt_handle,
        infos: Vec<SqlType>,
        charset: &Charset,
    ) -> Result<Self, FbError> {
        let params = if !infos.is_empty() {
            let mut xsqlda = XSqlDa::new(infos.len() as i16);

            let ok = unsafe {
                ibase.isc_dsql_describe_bind()(&mut status[0], stmt_handle, 1, &mut *xsqlda)
            };
            if ok != 0 {
                return Err(status.as_error(ibase));
            }

            if xsqlda.sqld != xsqlda.sqln {
                return Err(format!(
                    "Wrong parameter count, you passed {}, but the sql contains needs {} params",
                    xsqlda.sqln, xsqlda.sqld
                )
                .into());
            }

            let mut buffers = vec![];

            for (col, info) in infos.into_iter().enumerate() {
                buffers.push(ParamBuffer::from_parameter(
                    info,
                    xsqlda
                        .get_xsqlvar_mut(col)
                        .ok_or_else(|| FbError::from("Error getting the xsqlvar"))?,
                    db_handle,
                    tr_handle,
                    ibase,
                    charset,
                )?);
            }

            Self {
                _buffers: buffers,
                xsqlda: Some(xsqlda),
            }
        } else {
            Self {
                _buffers: vec![],
                xsqlda: None,
            }
        };

        Ok(params)
    }

    // /// For use when there is no statement, cant verify the number of parameters ahead of time
    // pub fn new_immediate(infos: Vec<Param>) -> Self {
    //     if !infos.is_empty() {
    //         let mut xsqlda = XSqlDa::new(infos.len() as i16);

    //         xsqlda.sqld = xsqlda.sqln;

    //         let buffers = infos
    //             .into_iter()
    //             .enumerate()
    //             .map(|(col, info)| {
    //                 ParamBuffer::from_parameter(info, xsqlda.get_xsqlvar_mut(col).unwrap())
    //             })
    //             .collect();

    //         Self {
    //             _buffers: buffers,
    //             xsqlda: Some(xsqlda),
    //         }
    //     } else {
    //         Self {
    //             _buffers: vec![],
    //             xsqlda: None,
    //         }
    //     }
    // }
}

/// Data for the input XSQLVAR
pub struct ParamBuffer {
    /// Buffer for the parameter data
    _buffer: ParamBufferData,

    /// Null indicator
    _nullind: Box<i16>,
}

/// Data for the input XSQLVAR.
/// Holds the data in the format expected by the `fbclient`
enum ParamBufferData {
    Array(Box<ibase::GDS_QUAD_t>),
    Text(Box<[u8]>),

    Integer(Box<i64>),

    Int128(Box<i128>),

    Floating(Box<f64>),

    Timestamp(Box<ibase::ISC_TIMESTAMP>),
    ZonedTime(Box<rsfbclient_core::ZonedTime>),
    ZonedTimestamp(Box<rsfbclient_core::ZonedTimestamp>),

    Null,

    Binary(Box<[u8]>),

    /// Only works in fb >= 3.0
    Boolean(Box<i8>),
}

impl ParamBufferData {
    /// Get a pointer to the underlying data
    fn as_mut_ptr(&mut self) -> *mut ibase::ISC_SCHAR {
        match self {
            Array(id) => &**id as *const _ as _,
            Text(s) => s.as_ptr() as _,
            Integer(i) => &**i as *const _ as _,
            Int128(i) => i.as_mut() as *mut i128 as _,
            Floating(f) => &**f as *const _ as _,
            Timestamp(ts) => &**ts as *const _ as _,
            ZonedTime(ts) => &**ts as *const _ as _,
            ZonedTimestamp(ts) => &**ts as *const _ as _,
            Null => ptr::null_mut(),
            Binary(b) => b.as_ptr() as _,
            Boolean(b) => &**b as *const _ as _,
        }
    }
}

impl ParamBuffer {
    /// Allocate a buffer from a value to use in an input (parameter) XSQLVAR
    pub fn from_parameter<T: IBase>(
        info: SqlType,
        var: &mut ibase::XSQLVAR,
        db: &mut ibase::isc_db_handle,
        tr: &mut ibase::isc_tr_handle,
        ibase: &T,
        charset: &Charset,
    ) -> Result<Self, FbError> {
        let mut null = 0;

        let (sqltype, sqlsubtype) = info.sql_type_and_subtype();
        var.sqltype = sqltype as i16;
        var.sqlsubtype = sqlsubtype as i16;
        var.sqlscale = 0;

        let (size, mut buffer) = match info {
            SqlType::Array(id) => (
                8,
                Array(Box::new(ibase::GDS_QUAD_t {
                    gds_quad_high: id.high,
                    gds_quad_low: id.low,
                })),
            ),
            SqlType::Text(s) => {
                let bytes = if s.len() > MAX_TEXT_LENGTH {
                    // Match sql_type_and_subtype's decision before encoding.
                    // A text BLOB's sqlscale is its source character set.
                    var.sqlscale = 4; // UTF8
                    binary_to_blob(s.as_bytes(), db, tr, ibase)?
                } else {
                    charset.encode(s)?.into_owned()
                };

                (bytes.len(), Text(bytes.into_boxed_slice()))
            }

            SqlType::Octets(bytes) => {
                if bytes.len() > MAX_TEXT_LENGTH {
                    return Err("OCTETS parameter exceeds 32767 bytes".into());
                }
                (bytes.len(), Text(bytes.into_boxed_slice()))
            }

            SqlType::BlobRef(_) => return Err("Cannot bind a deferred BLOB locator".into()),
            SqlType::TextBlob(s) => {
                var.sqlscale = 4; // UTF8.
                let bytes = binary_to_blob(s.as_bytes(), db, tr, ibase)?;
                (bytes.len(), Text(bytes.into_boxed_slice()))
            }

            SqlType::Integer(i) => (mem::size_of_val(&i), Integer(Box::new(i))),

            SqlType::Int128(i) => (mem::size_of_val(&i), Int128(Box::new(i))),

            SqlType::Floating(f) => (mem::size_of_val(&f), Floating(Box::new(f))),

            SqlType::Decimal(value) => {
                var.sqlscale = i16::from(value.scale());
                if let Some(coefficient) = value.as_i64_coefficient() {
                    (mem::size_of::<i64>(), Integer(Box::new(coefficient)))
                } else {
                    (
                        mem::size_of::<i128>(),
                        Int128(Box::new(value.coefficient())),
                    )
                }
            }

            SqlType::Timestamp(dt) => {
                let ts = rsfbclient_core::date_time::encode_timestamp(dt);

                (mem::size_of_val(&ts), Timestamp(Box::new(ts)))
            }

            SqlType::ZonedTime(ts) => (mem::size_of_val(&ts), ZonedTime(Box::new(ts))),
            SqlType::ZonedTimestamp(ts) => (mem::size_of_val(&ts), ZonedTimestamp(Box::new(ts))),
            SqlType::Null => {
                null = -1;
                (0, Null)
            }

            SqlType::Binary(bin) => {
                let bytes = binary_to_blob(&bin, db, tr, ibase)?;
                (bytes.len(), Binary(bytes.into_boxed_slice()))
            }

            SqlType::Boolean(bo) => (mem::size_of::<i8>(), Boolean(Box::new(bo as i8))),
        };

        let mut nullind = Box::new(null);
        var.sqlind = &mut *nullind;

        var.sqldata = buffer.as_mut_ptr();
        var.sqllen = size as i16;

        Ok(ParamBuffer {
            _buffer: buffer,
            _nullind: nullind,
        })
    }
}

// Convert the binary vec to a blob
fn binary_to_blob<T: IBase>(
    bytes: &[u8],
    db_handle: &mut ibase::isc_db_handle,
    tr_handle: &mut ibase::isc_tr_handle,
    ibase: &T,
) -> Result<Vec<u8>, FbError> {
    let mut status = Status::default();
    let mut handle = 0;

    let mut blob_id = ibase::GDS_QUAD_t {
        gds_quad_high: 0,
        gds_quad_low: 0,
    };

    unsafe {
        if ibase.isc_create_blob()(
            &mut status[0],
            db_handle,
            tr_handle,
            &mut handle,
            &mut blob_id,
        ) != 0
        {
            return Err(status.as_error(ibase));
        }
    }

    // Assert that the handle is valid
    debug_assert_ne!(handle, 0);

    // Max segment size: 65535
    for b in bytes.chunks(65535) {
        unsafe {
            if ibase.isc_put_segment()(
                &mut status[0],
                &mut handle,
                b.len() as u16,
                b.as_ptr() as *mut std::os::raw::c_char,
            ) != 0
            {
                return Err(status.as_error(ibase));
            }
        }
    }

    unsafe {
        if ibase.isc_close_blob()(&mut status[0], &mut handle) != 0 {
            return Err(status.as_error(ibase));
        }
    }

    Ok([
        blob_id.gds_quad_high.to_ne_bytes(),
        blob_id.gds_quad_low.to_ne_bytes(),
    ]
    .concat())
}
