//! The signature of Azure Blob Storage: a service SAS, which allows operations on one blob,
//! or the list of a container.
//!
//! https://learn.microsoft.com/en-us/rest/api/storageservices/create-service-sas

use base64::{Engine, prelude::BASE64_STANDARD};
use jiff::Timestamp;

use crate::storage::{
    ResponseOverrides,
    signing::{encode, hmac_sha256},
};

/// The first version in which [`Permission::Create`] is enough to send a block. It also decides
/// how Azure answers, because the requests do not name a version of their own.
const VERSION: &str = "2026-04-06";

/// An operation is not signed, so each URL allows everything that its permission does.
#[derive(Clone, Copy)]
pub enum Permission {
    Read,
    /// Allows a new blob and its blocks, but no change to an existing one.
    Create,
    Write,
    Delete,
    /// The only one for a container instead of a blob.
    List,
}

pub struct Signer<'a> {
    pub account: &'a str,
    /// In base64.
    pub account_key: &'a str,
}

/// What a signature allows.
pub struct Grant<'a> {
    pub permission: Permission,
    /// The container and the name of the blob, with a `/` between them. Not encoded.
    /// Only the container for [`Permission::List`].
    pub blob: &'a str,
    /// Selects one version of the blob instead of the current one.
    pub version_id: Option<&'a str>,
    pub expires_at: Timestamp,
    /// Only [`Permission::Read`] has a use for them.
    pub overrides: ResponseOverrides<'a>,
}

impl Signer<'_> {
    /// Returns the query parameters that carry the signature.
    pub fn sign(&self, grant: &Grant<'_>) -> String {
        let expiry = grant.expires_at.strftime("%Y-%m-%dT%H:%M:%SZ");
        let expiry = expiry.to_string();
        let key = BASE64_STANDARD.decode(self.account_key);
        let key = key.expect("the configuration accepts only base64");
        let signature = hmac_sha256(&key, &self.string_to_sign(grant, &expiry));
        let ResponseOverrides {
            cache_control,
            content_disposition,
            content_type,
        } = grant.overrides;
        let overrides: String = [
            ("rscc", cache_control),
            ("rscd", content_disposition),
            ("rsct", content_type),
        ]
        .into_iter()
        .filter_map(|(name, value)| Some(format!("&{name}={}", encode(value?))))
        .collect();
        format!(
            "sv={VERSION}&se={}&sr={}&sp={}{overrides}&sig={}",
            encode(&expiry),
            grant.resource(),
            grant.permission.code(),
            encode(&BASE64_STANDARD.encode(signature)),
        )
    }

    fn string_to_sign(&self, grant: &Grant<'_>, expiry: &str) -> String {
        let fields: [&str; 16] = [
            grant.permission.code(),
            "", // Start.
            expiry,
            &format!("/blob/{}/{}", self.account, grant.blob),
            "", // Access policy.
            "", // IP addresses.
            "", // Protocol.
            VERSION,
            grant.resource(),
            grant.version_id.unwrap_or_default(),
            "", // Encryption scope.
            grant.overrides.cache_control.unwrap_or_default(),
            grant.overrides.content_disposition.unwrap_or_default(),
            "", // Content encoding.
            "", // Content language.
            grant.overrides.content_type.unwrap_or_default(),
        ];
        fields.join("\n")
    }
}

impl Grant<'_> {
    fn resource(&self) -> &'static str {
        match self.permission {
            Permission::List => "c",
            _ if self.version_id.is_some() => "bv",
            _ => "b",
        }
    }
}

impl Permission {
    fn code(self) -> &'static str {
        match self {
            Self::Read => "r",
            Self::Create => "c",
            Self::Write => "w",
            Self::Delete => "d",
            Self::List => "l",
        }
    }
}
