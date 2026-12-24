//! Conversions between the types of the model and those that both databases have: text and 64-bit
//! integers.

use std::{error::Error, str::FromStr};

use jiff::Timestamp;
use serde::{Serialize, de::DeserializeOwned};
use sqlx::{Row, any::AnyRow};

type Column = &'static str;

fn decode_error(column: Column, error: impl Into<Box<dyn Error + Send + Sync>>) -> sqlx::Error {
    sqlx::Error::ColumnDecode {
        index: column.to_owned(),
        source: error.into(),
    }
}

pub fn decode<T: FromStr<Err = String>>(row: &AnyRow, column: Column) -> sqlx::Result<T> {
    row.try_get::<&str, _>(column)?
        .parse()
        .map_err(|error: String| decode_error(column, error))
}

pub fn number<T>(row: &AnyRow, column: Column) -> sqlx::Result<T>
where
    T: TryFrom<i64, Error: Error + Send + Sync + 'static>,
{
    T::try_from(row.try_get(column)?).map_err(|error| decode_error(column, error))
}

pub fn timestamp(row: &AnyRow, column: Column) -> sqlx::Result<Timestamp> {
    Timestamp::from_millisecond(row.try_get(column)?).map_err(|error| decode_error(column, error))
}

pub fn optional_timestamp(row: &AnyRow, column: Column) -> sqlx::Result<Option<Timestamp>> {
    row.try_get::<Option<i64>, _>(column)?
        .map(Timestamp::from_millisecond)
        .transpose()
        .map_err(|error| decode_error(column, error))
}

pub fn json<T: DeserializeOwned>(row: &AnyRow, column: Column) -> sqlx::Result<T> {
    serde_json::from_str(row.try_get(column)?).map_err(|error| decode_error(column, error))
}

pub fn optional_json<T: DeserializeOwned>(row: &AnyRow, column: Column) -> sqlx::Result<Option<T>> {
    row.try_get::<Option<&str>, _>(column)?
        .map(serde_json::from_str)
        .transpose()
        .map_err(|error| decode_error(column, error))
}

pub fn to_json(value: &impl Serialize) -> String {
    serde_json::to_string(value).expect("records serialize to JSON")
}
