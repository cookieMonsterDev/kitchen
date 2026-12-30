use std::{collections::BTreeSet, num::NonZeroU32, str::FromStr, sync::Arc};

use kitchen_config::{SecretHash, parse_hash};
use serde::Deserialize;

use super::tables::{Names, Table};
use crate::model::{AppName, Unknown};

#[derive(Clone, Debug)]
pub struct ApiKey {
    /// The name of the key.
    pub id: Arc<str>,
    pub secret_sha256: SecretHash,
    pub apps: BTreeSet<AppName>,
    pub permissions: BTreeSet<Permission>,
    /// `None` is no limit, as for the next two. Each node counts for itself.
    pub requests_per_second: Option<NonZeroU32>,
    pub recipients_per_second: Option<NonZeroU32>,
    pub messages_per_user_per_minute: Option<NonZeroU32>,
}

macro_rules! permissions {
    ($($permission:ident $name:literal,)*) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
        pub enum Permission { $($permission,)* }

        impl Permission {
            pub const ALL: &[Self] = &[$(Self::$permission,)*];

            pub const fn name(self) -> &'static str {
                match self { $(Self::$permission => $name,)* }
            }
        }

        impl FromStr for Permission {
            type Err = Unknown;

            fn from_str(name: &str) -> Result<Self, Unknown> {
                match name { $($name => Ok(Self::$permission),)* _ => Err(Unknown("permission")) }
            }
        }
    };
}

permissions! {
    MessagesSend "messages:send",
    MessagesRead "messages:read",
    UsersRead "users:read",
    UsersWrite "users:write",
    UsersErase "users:erase",
    CampaignsWrite "campaigns:write",
    CampaignsRead "campaigns:read",
    ContentWrite "content:write",
    ContentRead "content:read",
    EventsRead "events:read",
    EventsWrite "events:write",
    ProvidersRead "providers:read",
}

/// A table of `SOUS_PUSH_API_KEYS`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApiKeyEntry {
    secret_sha256: String,
    apps: BTreeSet<String>,
    permissions: BTreeSet<String>,
    requests_per_second: Option<NonZeroU32>,
    recipients_per_second: Option<NonZeroU32>,
    messages_per_user_per_minute: Option<NonZeroU32>,
}

/// `used` has the hashes of the keys before this one.
pub fn resolve(
    table: &mut Table<'_>,
    entry: ApiKeyEntry,
    apps: &Names,
    used: &mut BTreeSet<SecretHash>,
) -> Option<ApiKey> {
    let hash = parse_hash("secret_sha256", &entry.secret_sha256).and_then(|hash| {
        let is_new = used.insert(hash);
        is_new
            .then_some(hash)
            .ok_or_else(|| "secret_sha256 is that of another key. Each needs its own".to_owned())
    });
    let hash = table.check(hash);
    let apps = table.check(allowed_apps(&entry.apps, apps));
    let permissions = table.check(permissions(&entry.permissions));
    Some(ApiKey {
        id: table.name.into(),
        secret_sha256: hash?,
        apps: apps?,
        permissions: permissions?,
        requests_per_second: entry.requests_per_second,
        recipients_per_second: entry.recipients_per_second,
        messages_per_user_per_minute: entry.messages_per_user_per_minute,
    })
}

fn allowed_apps(names: &BTreeSet<String>, apps: &Names) -> Result<BTreeSet<AppName>, String> {
    if names.is_empty() {
        return Err("apps must list at least one app".to_owned());
    }
    let names = names.iter();
    names
        .map(|name| apps.check("apps", name).map(|()| name.as_str().into()))
        .collect()
}

fn permissions(names: &BTreeSet<String>) -> Result<BTreeSet<Permission>, String> {
    let permissions = names.iter().map(|name| name.parse());
    let permissions: Result<BTreeSet<_>, _> = permissions.collect();
    let permissions = permissions.unwrap_or_default();
    if permissions.is_empty() {
        let known: Vec<_> = Permission::ALL.iter().map(|known| known.name()).collect();
        return Err(format!(
            "permissions must list some of {}",
            known.join(", ")
        ));
    }
    Ok(permissions)
}
