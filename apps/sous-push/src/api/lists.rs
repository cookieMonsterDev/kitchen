//! The pages of lists: `limit`, `cursor` and `next_cursor`.

use std::{borrow::Cow, str::FromStr};

use base64::{Engine, prelude::BASE64_URL_SAFE_NO_PAD};
use serde::{Serialize, de::DeserializeOwned};

use super::error::ApiError;
use crate::store::Page;

pub const DEFAULT_LIMIT: u32 = 50;
pub const MAX_LIMIT: u32 = 100;

/// Reads the page that a query asks for. A cursor of another list is refused.
pub fn page<C: DeserializeOwned>(
    list: &'static str,
    limit: Option<&str>,
    cursor: Option<&str>,
) -> Result<Page<C>, ApiError> {
    let limit = limit.map_or(Ok(DEFAULT_LIMIT), str::parse).ok();
    let limit = limit.filter(|limit| (1..=MAX_LIMIT).contains(limit));
    let limit = limit
        .ok_or_else(|| ApiError::invalid_request(format!("limit must be from 1 to {MAX_LIMIT}")))?;
    let after = cursor.map(|cursor| read(list, cursor).ok_or_else(ApiError::invalid_cursor));
    Ok(Page {
        limit,
        after: after.transpose()?,
    })
}

fn read<C: DeserializeOwned>(list: &str, cursor: &str) -> Option<C> {
    let json = BASE64_URL_SAFE_NO_PAD.decode(cursor).ok()?;
    let (of, last): (Cow<str>, C) = serde_json::from_slice(&json).ok()?;
    (of == list).then_some(last)
}

/// The same for a list whose cursors are IDs.
pub fn page_after_id<I: FromStr>(
    list: &'static str,
    limit: Option<&str>,
    cursor: Option<&str>,
) -> Result<Page<I>, ApiError> {
    let Page { limit, after } = page::<String>(list, limit, cursor)?;
    let after = after.map(|id| id.parse().map_err(|_| ApiError::invalid_cursor()));
    Ok(Page {
        limit,
        after: after.transpose()?,
    })
}

/// The `next_cursor` of a page, after which the next one begins.
pub fn cursor<C: Serialize>(list: &'static str, last: &C) -> String {
    let json = serde_json::to_vec(&(list, last)).expect("a cursor has only text");
    BASE64_URL_SAFE_NO_PAD.encode(json)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        model::{EventBatchId, MessageId},
        store::DeliveryCursor,
    };

    #[test]
    fn a_cursor_belongs_to_its_list() {
        let last: DeliveryCursor = ("ann".into(), "".into());
        let text = cursor("deliveries", &last);
        let page = page::<DeliveryCursor>;
        let expected = Page {
            limit: DEFAULT_LIMIT,
            after: Some(last),
        };
        assert_eq!(page("deliveries", None, Some(&text)).unwrap(), expected);
        for (list, wrong) in [
            ("messages", &*text),
            ("deliveries", &text[1..]),
            ("deliveries", ""),
        ] {
            assert!(page(list, None, Some(wrong)).is_err(), "{wrong}");
        }
    }

    #[test]
    fn a_cursor_with_an_id_is_of_one_kind() {
        let id = MessageId::new();
        let text = cursor("messages", &id);
        let read = page_after_id("messages", Some("100"), Some(&text));
        assert_eq!(read.unwrap().after, Some(id));
        assert!(page_after_id::<EventBatchId>("messages", None, Some(&text)).is_err());
    }

    #[test]
    fn a_page_has_a_limit() {
        for wrong in ["0", "101", "many", ""] {
            assert!(page::<String>("messages", Some(wrong), None).is_err());
        }
    }
}
