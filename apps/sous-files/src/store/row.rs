//! Conversions from the column types to the types of the model that sqlx does not know.

use std::str::FromStr;

use jiff::Timestamp;
use sqlx::{Row, sqlite::SqliteRow};

type Column = &'static str;

fn decode_error(
    column: Column,
    error: impl Into<Box<dyn std::error::Error + Send + Sync>>,
) -> sqlx::Error {
    sqlx::Error::ColumnDecode {
        index: column.to_owned(),
        source: error.into(),
    }
}

pub fn decode<T: FromStr<Err = String>>(row: &SqliteRow, column: Column) -> sqlx::Result<T> {
    row.try_get::<&str, _>(column)?
        .parse()
        .map_err(|error: String| decode_error(column, error))
}

pub fn timestamp(row: &SqliteRow, column: Column) -> sqlx::Result<Timestamp> {
    Timestamp::from_millisecond(row.try_get(column)?).map_err(|error| decode_error(column, error))
}

pub fn optional_timestamp(row: &SqliteRow, column: Column) -> sqlx::Result<Option<Timestamp>> {
    row.try_get::<Option<i64>, _>(column)?
        .map(Timestamp::from_millisecond)
        .transpose()
        .map_err(|error| decode_error(column, error))
}
