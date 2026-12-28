//! What the lists of uploads, jobs and events share.

use base64::{Engine, prelude::BASE64_URL_SAFE_NO_PAD};
use uuid::Uuid;

use super::error::ApiError;
use crate::store::PageRequest;

const DEFAULT_LIMIT: u32 = 50;
const MAX_LIMIT: u32 = 100;

/// Checks the `limit` and the `cursor` of a request. `prefix` is that of the IDs in the list.
pub fn page_request(
    prefix: &str,
    limit: Option<u32>,
    cursor: Option<&str>,
) -> Result<PageRequest, ApiError> {
    let limit = limit.unwrap_or(DEFAULT_LIMIT);
    if !(1..=MAX_LIMIT).contains(&limit) {
        return Err(ApiError::invalid_request(format!(
            "limit must be from 1 to {MAX_LIMIT}"
        )));
    }
    let before = cursor
        .map(|cursor| id_of(prefix, cursor).ok_or_else(ApiError::invalid_cursor))
        .transpose()?;
    Ok(PageRequest { limit, before })
}

/// Clients get the ID encoded, so that none makes a cursor itself. The order of a list can then
/// change.
pub fn cursor(id: &str) -> String {
    BASE64_URL_SAFE_NO_PAD.encode(id)
}

fn id_of(prefix: &str, cursor: &str) -> Option<String> {
    let id = String::from_utf8(BASE64_URL_SAFE_NO_PAD.decode(cursor).ok()?).ok()?;
    let uuid = id.strip_prefix(prefix)?.strip_prefix('_')?;
    let is_id = Uuid::try_parse(uuid).is_ok_and(|parsed| parsed.simple().to_string() == uuid);
    is_id.then_some(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::new_id;

    #[test]
    fn reads_only_its_own_cursors() {
        let id = new_id("job");
        assert_eq!(id_of("job", &cursor(&id)), Some(id.clone()));
        for wrong in [
            String::new(),
            "?".to_owned(),
            id.clone(),
            cursor(&id)[1..].to_owned(),
            cursor(&new_id("upl")),
            cursor("job_"),
            cursor("job_1"),
            cursor(&id.to_uppercase().replace("JOB", "job")),
            cursor(&format!("{id}\0")),
            BASE64_URL_SAFE_NO_PAD.encode([0xff, 0xfe]),
        ] {
            assert_eq!(id_of("job", &wrong), None, "{wrong}");
        }
    }
}
