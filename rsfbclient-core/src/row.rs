//! Sql column types and traits

use std::sync::Arc;

use crate::{
    error::{err_column_null, err_type_conv},
    FbError, FixedDecimal, SqlType,
};

pub use SqlType::*;

/// A database row
pub struct Row {
    pub cols: Vec<Column>,
}

impl Row {
    /// Get the column value by the index
    pub fn get<T>(&self, idx: usize) -> Result<T, FbError>
    where
        Column: ColumnToVal<T>,
    {
        if let Some(col) = self.cols.get(idx) {
            col.clone().to_val()
        } else {
            Err("This index doesn't exists".into())
        }
    }

    /// Get the values for all columns
    pub fn get_all<T>(self) -> Result<T, FbError>
    where
        T: FromRow,
    {
        <T as FromRow>::try_from(self.cols)
    }
}

#[derive(Debug, Clone)]
pub struct Column {
    pub value: SqlType,
    pub raw_type: u32,
    /// Original SQLDA scale, negative for fractional digits.
    pub raw_scale: i16,
    /// Column name/alias. `Arc<str>` so the driver can clone it into every row
    /// with just a refcount bump — the name is constant across a result set, and
    /// cloning a `String` per column per row was the dominant decode allocation.
    pub name: Arc<str>,
    /// Catalog origin of an ARRAY, when reported by the server.
    pub array_origin: Option<Arc<crate::ArrayOrigin>>,
}

impl Column {
    pub fn new(name: impl Into<Arc<str>>, raw_type: u32, value: SqlType) -> Self {
        Self::with_scale(name, raw_type, 0, value)
    }

    /// Construct a column with the server's original SQLDA scale.
    pub fn with_scale(
        name: impl Into<Arc<str>>,
        raw_type: u32,
        raw_scale: i16,
        value: SqlType,
    ) -> Self {
        Column {
            name: name.into(),
            raw_type,
            raw_scale,
            value,
            array_origin: None,
        }
    }
}

#[allow(clippy::wrong_self_convention)]
/// Define the conversion from the buffer to a value
pub trait ColumnToVal<T> {
    fn to_val(self) -> Result<T, FbError>
    where
        Self: std::marker::Sized;
}

impl ColumnToVal<String> for Column {
    fn to_val(self) -> Result<String, FbError> {
        match self.value {
            Text(t) | TextBlob(t) => Ok(t),

            Integer(i) => Ok(i.to_string()),

            Int128(i) => Ok(i.to_string()),

            Floating(f) => Ok(f.to_string()),

            Decimal(value) => Ok(value.to_string()),

            Timestamp(ts) => Ok(ts.to_string()),
            ZonedTime(_) => Err("Read this zoned time as ZonedTime".into()),
            ZonedTimestamp(_) => Err("Read this zoned timestamp as ZonedTimestamp".into()),

            Array(_) => Err("An ARRAY requires a slice read".into()),
            BlobRef(_) => Err("Read the deferred BLOB in its owning transaction".into()),

            Binary(_) => Err("This is a binary column. You cannot use string to access".into()),

            Boolean(bo) => Ok(bo.to_string()),

            Octets(_) => Err("Read OCTETS values as bytes".into()),

            Null => Err(err_column_null("String")),
        }
    }
}

impl ColumnToVal<crate::BlobReference> for Column {
    fn to_val(self) -> Result<crate::BlobReference, FbError> {
        match self.value {
            BlobRef(locator) => Ok(locator),
            Null => Err(err_column_null("BlobReference")),
            _ => Err("This column is not a deferred BLOB".into()),
        }
    }
}

impl ColumnToVal<crate::ArrayId> for Column {
    fn to_val(self) -> Result<crate::ArrayId, FbError> {
        match self.value {
            Array(id) => Ok(id),
            Null => Err(err_column_null("ArrayId")),
            _ => Err("This column is not an array".into()),
        }
    }
}

impl ColumnToVal<i128> for Column {
    fn to_val(self) -> Result<i128, FbError> {
        match self.value {
            Integer(i) => Ok(i128::from(i)),

            Int128(i) => Ok(i),

            Null => Err(err_column_null("i128")),

            col => err_type_conv(col, "i128"),
        }
    }
}

impl ColumnToVal<i64> for Column {
    fn to_val(self) -> Result<i64, FbError> {
        match self.value {
            Integer(i) => Ok(i),

            Null => Err(err_column_null("i64")),

            col => err_type_conv(col, "i64"),
        }
    }
}

impl ColumnToVal<i32> for Column {
    fn to_val(self) -> Result<i32, FbError> {
        ColumnToVal::<i64>::to_val(self).map(|i| i as i32)
    }
}

impl ColumnToVal<i16> for Column {
    fn to_val(self) -> Result<i16, FbError> {
        ColumnToVal::<i64>::to_val(self).map(|i| i as i16)
    }
}

impl ColumnToVal<crate::ZonedTime> for Column {
    fn to_val(self) -> Result<crate::ZonedTime, FbError> {
        match self.value {
            ZonedTime(time) => Ok(time),
            Null => Err(err_column_null("ZonedTime")),
            _ => Err("This column is not an exact zoned time".into()),
        }
    }
}
impl ColumnToVal<crate::ZonedTimestamp> for Column {
    fn to_val(self) -> Result<crate::ZonedTimestamp, FbError> {
        match self.value {
            ZonedTimestamp(timestamp) => Ok(timestamp),
            Null => Err(err_column_null("ZonedTimestamp")),
            _ => Err("This column is not an exact zoned timestamp".into()),
        }
    }
}

impl ColumnToVal<FixedDecimal> for Column {
    fn to_val(self) -> Result<FixedDecimal, FbError> {
        match self.value {
            Decimal(value) => Ok(value),
            Integer(value) => Ok(FixedDecimal::new(i128::from(value), 0)),
            Int128(value) => Ok(FixedDecimal::new(value, 0)),
            Null => Err(err_column_null("FixedDecimal")),
            col => err_type_conv(col, "FixedDecimal"),
        }
    }
}

impl ColumnToVal<f64> for Column {
    fn to_val(self) -> Result<f64, FbError> {
        match self.value {
            Floating(f) => Ok(f),
            Decimal(value) => value
                .to_string()
                .parse()
                .map_err(|error: std::num::ParseFloatError| error.to_string().into()),

            Null => Err(err_column_null("f64")),

            col => err_type_conv(col, "f64"),
        }
    }
}

impl ColumnToVal<f32> for Column {
    fn to_val(self) -> Result<f32, FbError> {
        ColumnToVal::<f64>::to_val(self).map(|i| i as f32)
    }
}

impl ColumnToVal<Vec<u8>> for Column {
    fn to_val(self) -> Result<Vec<u8>, FbError> {
        match self.value {
            Binary(b) | Octets(b) => Ok(b),

            Null => Err(err_column_null("Vec<u8>")),

            col => err_type_conv(col, "Vec<u8>"),
        }
    }
}

impl ColumnToVal<bool> for Column {
    fn to_val(self) -> Result<bool, FbError> {
        match self.value {
            Boolean(bo) => Ok(bo),

            Null => Err(err_column_null("bool")),

            col => err_type_conv(col, "bool"),
        }
    }
}

/// Implements for all nullable variants
impl<T> ColumnToVal<Option<T>> for Column
where
    Column: ColumnToVal<T>,
{
    fn to_val(self) -> Result<Option<T>, FbError> {
        if self.value.is_null() {
            return Ok(None);
        }

        Ok(Some(self.to_val()?))
    }
}

/// Implemented for types that represents a list of values of columns
pub trait FromRow {
    fn try_from(row: Vec<Column>) -> Result<Self, FbError>
    where
        Self: std::marker::Sized;
}

/// Allow use of a vector instead of tuples, for when the number of columns are unknow at compile time
/// or more columns are needed than what can be used with the tuples
impl FromRow for Row {
    fn try_from(row: Vec<Column>) -> Result<Self, FbError>
    where
        Self: Sized,
    {
        Ok(Row { cols: row })
    }
}

/// For no columns
impl FromRow for () {
    fn try_from(_row: Vec<Column>) -> Result<Self, FbError>
    where
        Self: Sized,
    {
        Ok(())
    }
}

/// Generates FromRow implementations for a tuple
macro_rules! impl_from_row {
    ($($t: ident),+) => {
        impl<'a, $($t),+> FromRow for ($($t,)+)
        where
            $( Column: ColumnToVal<$t>, )+
        {
            fn try_from(row: Vec<Column>) -> Result<Self, FbError> {
                let len = row.len();
                let mut iter = row.into_iter();

                Ok(( $(
                    ColumnToVal::<$t>::to_val(
                        iter
                            .next()
                            .ok_or_else(|| {
                                FbError::Other(
                                    format!("The sql returned less columns than the {} expected", len),
                                )
                            })?
                    )?,
                )+ ))
            }
        }
    };
}

/// Generates FromRow implementations for various tuples
macro_rules! impls_from_row {
    ($t: ident) => {
        impl_from_row!($t);
    };

    ($t: ident, $($ts: ident),+ ) => {
        impls_from_row!($($ts),+);

        impl_from_row!($t, $($ts),+);
    };
}

impls_from_row!(A, B, C, D, E, F, G, H, I, J, K, L, M, N, O, P, Q, R, S, T, U, V, W, X, Y, Z);
