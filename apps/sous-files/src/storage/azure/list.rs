//! The list of the blobs of a container.

use jiff::Timestamp;
use percent_encoding::percent_decode_str;
use reqwest::RequestBuilder;

use super::{
    super::{
        REQUEST_LIFETIME, ResponseOverrides, element,
        listing::{Listing, unescape},
    },
    Azure, Grant, Permission,
};

impl Azure<'_> {
    pub fn list_request(&self, prefix: &str, page: Option<&str>, limit: usize) -> RequestBuilder {
        let grant = Grant {
            permission: Permission::List,
            blob: &self.config.name,
            version_id: None,
            expires_at: Timestamp::now() + REQUEST_LIFETIME,
            overrides: ResponseOverrides::default(),
        };
        let limit = limit.to_string();
        let mut query = vec![
            ("restype", "container"),
            ("comp", "list"),
            ("prefix", prefix),
            ("maxresults", &limit),
        ];
        query.extend(page.map(|marker| ("marker", marker)));
        self.http
            .get(self.sign(&self.config.endpoint, &grant).url(&query))
    }
}

/// Returns `None` when this is no list, or does not say whether more blobs follow.
pub fn listed_blobs(list: &str) -> Option<Listing> {
    if !list.contains("</EnumerationResults>") {
        return None;
    }
    let next = match element(list, "NextMarker") {
        Some(marker) => Some(unescape(marker)?).filter(|marker| !marker.is_empty()),
        None if list.contains("<NextMarker/>") || list.contains("<NextMarker />") => None,
        None => return None,
    };
    let blobs = list.split("<Blob>").skip(1);
    Some(Listing {
        keys: blobs.map(name).collect::<Option<_>>()?,
        next,
    })
}

/// A name with a character that XML cannot express is percent-encoded, and marked as such.
fn name(blob: &str) -> Option<String> {
    let Some((_, rest)) = blob.split_once("<Name Encoded=\"true\">") else {
        return unescape(element(blob, "Name")?);
    };
    let (encoded, _) = rest.split_once("</Name>")?;
    let name = percent_decode_str(encoded).decode_utf8().ok()?;
    Some(name.into_owned())
}
