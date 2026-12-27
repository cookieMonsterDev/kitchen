//! The second version of `ListObjects`, which Google supports too.

use std::collections::BTreeMap;

use reqwest::{Method, RequestBuilder};

use super::{
    super::{
        element,
        listing::{Listing, unescape},
        signing::encode_path,
    },
    S3,
};

impl S3<'_> {
    pub fn list_request(&self, prefix: &str, page: Option<&str>, limit: usize) -> RequestBuilder {
        let limit = limit.to_string();
        let mut query = vec![("list-type", "2"), ("max-keys", &limit), ("prefix", prefix)];
        query.extend(page.map(|token| ("continuation-token", token)));
        let bucket = encode_path(&format!("/{}", self.config.name));
        self.signed_request(Method::GET, &bucket, &query, &BTreeMap::new())
    }
}

/// Returns `None` when this is no list, or does not say whether more keys follow.
pub fn listed_keys(list: &str) -> Option<Listing> {
    if !list.contains("</ListBucketResult>") {
        return None;
    }
    let next = match element(list, "IsTruncated")? {
        "false" => None,
        "true" => Some(unescape(element(list, "NextContinuationToken")?)?),
        _ => return None,
    };
    let files = list.split("<Contents>").skip(1);
    let keys = files.map(|file| unescape(element(file, "Key")?));
    Some(Listing {
        keys: keys.collect::<Option<_>>()?,
        next,
    })
}
