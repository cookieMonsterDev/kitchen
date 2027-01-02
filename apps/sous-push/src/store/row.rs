//! Conversions between the types of the model and those that both databases have: text and 64-bit
//! integers. IDs come as hexadecimal text.

use std::{
    error::Error,
    panic::{AssertUnwindSafe, catch_unwind},
};

use serde::Deserialize;
use sqlx::{Row, any::AnyRow};
use tracing::error;

use crate::{model::MessageId, reason::StoredReason, story::Story};

/// The position of a column. Names would have to be compared for each value.
type Column = usize;

fn decode_error(column: Column, error: impl Into<Box<dyn Error + Send + Sync>>) -> sqlx::Error {
    sqlx::Error::ColumnDecode {
        index: column.to_string(),
        source: error.into(),
    }
}

/// Whether an error is about what a row has, or about its absence. All errors of this module are. Then the
/// database works, and the same call fails again. `sqlx` makes one of them for a text that is not UTF-8.
pub fn is_about_content(error: &sqlx::Error) -> bool {
    use sqlx::Error::{ColumnDecode, Decode, RowNotFound};
    matches!(error, RowNotFound | ColumnDecode { .. } | Decode(_))
}

/// Reads a row. A mistake that its content brings to light is an error like any other, so that it stops no
/// other row.
pub fn read<T>(read: impl FnOnce() -> sqlx::Result<T>) -> sqlx::Result<T> {
    let mistake = |_| Err(sqlx::Error::Decode("sous-push made a mistake".into()));
    catch_unwind(AssertUnwindSafe(read)).unwrap_or_else(mistake)
}

/// The text of the error could quote what a user or an app wrote.
fn json_error(column: Column, error: &serde_json::Error) -> sqlx::Error {
    let (kind, line, place) = (error.classify(), error.line(), error.column());
    decode_error(
        column,
        format!("{kind:?} error of JSON at line {line} column {place}"),
    )
}

/// For values within a text that the database built.
pub fn wrong<E: Error + Send + Sync + 'static>(column: Column) -> impl Fn(E) -> sqlx::Error {
    move |error| decode_error(column, error)
}

/// Fails when a statement worked on fewer rows than it should. The transaction is then undone.
pub fn expect(count: u64, expected: usize) -> sqlx::Result<()> {
    if count == expected as u64 {
        Ok(())
    } else {
        Err(sqlx::Error::RowNotFound)
    }
}

pub fn number<T>(row: &AnyRow, column: Column) -> sqlx::Result<T>
where
    T: TryFrom<i64, Error: Error + Send + Sync + 'static>,
{
    T::try_from(row.try_get(column)?).map_err(|error| decode_error(column, error))
}

pub fn optional_number<T>(row: &AnyRow, column: Column) -> sqlx::Result<Option<T>>
where
    T: TryFrom<i64, Error: Error + Send + Sync + 'static>,
{
    let value: Option<i64> = row.try_get(column)?;
    let value = value.map(T::try_from).transpose();
    value.map_err(|error| decode_error(column, error))
}

pub fn text(row: &AnyRow, column: Column) -> sqlx::Result<Box<str>> {
    row.try_get::<&str, _>(column).map(Box::from)
}

pub fn optional_text(row: &AnyRow, column: Column) -> sqlx::Result<Option<Box<str>>> {
    let text: Option<&str> = row.try_get(column)?;
    Ok(text.map(Box::from))
}

pub fn message_id(row: &AnyRow, column: Column) -> sqlx::Result<MessageId> {
    let digits = row.try_get(column)?;
    MessageId::from_hex(digits).map_err(|error| decode_error(column, error))
}

pub fn optional_message_id(row: &AnyRow, column: Column) -> sqlx::Result<Option<MessageId>> {
    let digits: Option<&str> = row.try_get(column)?;
    digits.map(|_| message_id(row, column)).transpose()
}

pub fn reason(row: &AnyRow, column: Column) -> sqlx::Result<Option<StoredReason>> {
    let code: Option<&str> = row.try_get(column)?;
    Ok(code.map(StoredReason::read))
}

/// The story of the message `id`, or of one of its deliveries. One that cannot be read is dropped, because
/// it only explains.
pub fn story(row: &AnyRow, column: Column, id: MessageId) -> Story {
    let story = row.try_get(column);
    let story =
        story.and_then(|story| Story::read(story).map_err(|error| json_error(column, &error)));
    story.unwrap_or_else(|error| {
        error!(message_id = %id, %error, "cannot read a story, so it is dropped");
        Story::default()
    })
}

pub fn json<'a, T: Deserialize<'a>>(row: &'a AnyRow, column: Column) -> sqlx::Result<T> {
    from_json(row.try_get(column)?, column)
}

/// Reads JSON that was within the value of this column.
pub fn from_json<'a, T: Deserialize<'a>>(json: &'a str, column: Column) -> sqlx::Result<T> {
    serde_json::from_str(json).map_err(|error| json_error(column, &error))
}

pub fn optional_json<'a, T: Deserialize<'a>>(
    row: &'a AnyRow,
    column: Column,
) -> sqlx::Result<Option<T>> {
    let json: Option<&str> = row.try_get(column)?;
    let value = json.map(serde_json::from_str).transpose();
    value.map_err(|error| json_error(column, &error))
}

/// PostgreSQL answers `NULL` instead of an empty list.
pub fn list<'a, T: Deserialize<'a>>(row: &'a AnyRow, column: Column) -> sqlx::Result<Vec<T>> {
    let json: Option<&str> = row.try_get(column)?;
    let list = json.map_or_else(|| Ok(Vec::new()), serde_json::from_str);
    list.map_err(|error| json_error(column, &error))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Otherwise, a take would fail each time, with all other rows.
    #[test]
    fn a_panic_about_a_row_is_an_error_of_its_content() {
        let result = read(|| -> sqlx::Result<()> { panic!("a mistake") });
        assert!(is_about_content(&result.unwrap_err()));
    }
}
