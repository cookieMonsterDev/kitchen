use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;

/// The SHA-256 of the secret of a key of the server API.
pub type SecretHash = [u8; 32];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApiKeyEntry {
    secret_sha256: String,
}

pub fn resolve(entries: BTreeMap<String, ApiKeyEntry>) -> Result<BTreeSet<SecretHash>, String> {
    let mut hashes = BTreeSet::new();
    for (id, entry) in entries {
        let mut hash = SecretHash::default();
        hex::decode_to_slice(&entry.secret_sha256, &mut hash).map_err(|_| {
            format!("key {id}: secret_sha256 must be the 64 hexadecimal digits of a SHA-256")
        })?;
        if !hashes.insert(hash) {
            return Err(format!("key {id}: another key has the same secret"));
        }
    }
    Ok(hashes)
}
