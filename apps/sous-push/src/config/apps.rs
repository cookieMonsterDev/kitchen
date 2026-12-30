use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroU32,
    ops::RangeInclusive,
    sync::Arc,
    time::Duration,
};

use kitchen_config::Secret;
use reqwest::Url;
use serde::Deserialize;

use super::{
    keys,
    network::read_url,
    tables::{Names, Table, is_name},
};
use crate::{
    crypto::jwt::{EcKey, RsaKey, VerifyingKey},
    message::{Environment, MAX_LIFE, Origin},
    model::AppName,
    transport::AddressPolicy,
};

pub const APNS_URL: &str = "https://api.push.apple.com";
pub const APNS_SANDBOX_URL: &str = "https://api.sandbox.push.apple.com";
pub const FCM_URL: &str = "https://fcm.googleapis.com";
pub const GOOGLE_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";

/// The API does not check the size of small messages, and this always fits next to them.
const MAX_DEFAULT_LINK_BYTES: usize = 1000;

const DEFAULT_APNS_CONNECTIONS: NonZeroU32 = NonZeroU32::new(8).unwrap();
const DEFAULT_FCM_CONNECTIONS: NonZeroU32 = NonZeroU32::new(16).unwrap();

/// What Google allows a project by default.
const DEFAULT_FCM_MESSAGES_PER_MINUTE: NonZeroU32 = NonZeroU32::new(600_000).unwrap();

#[derive(Debug)]
pub struct App {
    pub name: AppName,
    /// For messages without `expires_in`.
    pub default_expiry: Duration,
    /// The name of the webhook that gets its events. Without one, the app has no events.
    pub webhook: Option<Arc<str>>,
    /// What checks the tokens of apps. Without a key, `/v1/client` is off for the app.
    pub client_keys: Vec<VerifyingKey>,
    pub client_origins: BTreeSet<Box<str>>,
    /// When it is empty, messages can have any category.
    pub categories: BTreeSet<Box<str>>,
    pub apns: Option<ApnsConfig>,
    pub fcm: Option<FcmConfig>,
    pub web_push: Option<WebPushConfig>,
}

#[derive(Clone, Debug)]
pub struct ApnsConfig {
    pub team_id: Box<str>,
    /// The bundle ID.
    pub topic: Box<str>,
    /// That of the app for macOS, which can be the same.
    pub macos_topic: Box<str>,
    pub key: ApnsKey,
    /// Set when the sandbox has a key of its own.
    pub sandbox_key: Option<ApnsKey>,
    /// The wait after 500 and 503.
    pub retry_after: Duration,
    pub max_connections: NonZeroU32,
    pub url: Url,
    pub sandbox_url: Url,
}

impl ApnsConfig {
    pub fn key_for(&self, environment: Environment) -> &ApnsKey {
        match (environment, &self.sandbox_key) {
            (Environment::Sandbox, Some(key)) => key,
            _ => &self.key,
        }
    }
}

#[derive(Clone, Debug)]
pub struct ApnsKey {
    pub id: Box<str>,
    pub key: Arc<EcKey>,
}

#[derive(Clone, Debug)]
pub struct FcmConfig {
    pub project_id: Box<str>,
    pub client_email: Box<str>,
    pub key_id: Option<Box<str>>,
    pub key: Arc<RsaKey>,
    /// The quota of the project.
    pub messages_per_minute: NonZeroU32,
    pub max_connections: NonZeroU32,
    pub url: Url,
    pub token_url: Url,
}

#[derive(Clone, Debug)]
pub struct WebPushConfig {
    /// `mailto:` or `https:`, for the operators of push services.
    pub subject: Box<str>,
    /// Several while they change. Each device keeps the one that its browser subscribed with.
    pub keys: Vec<Arc<EcKey>>,
    /// Opened by a click on a message without a link.
    pub default_link: Option<Box<str>>,
}

/// A table of `SOUS_PUSH_APPS`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppEntry {
    default_expiry: Option<u32>,
    webhook: Option<String>,
    #[serde(default)]
    client_secrets: Vec<Secret>,
    #[serde(default)]
    client_public_keys: Vec<String>,
    #[serde(default)]
    client_origins: Vec<String>,
    #[serde(default)]
    categories: BTreeMap<String, CategoryEntry>,
    apns: Option<ApnsEntry>,
    fcm: Option<FcmEntry>,
    web_push: Option<WebPushEntry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CategoryEntry {
    name: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ApnsEntry {
    team_id: String,
    topic: String,
    macos_topic: Option<String>,
    key_id: String,
    key: Option<Secret>,
    key_file: Option<String>,
    sandbox_key_id: Option<String>,
    sandbox_key: Option<Secret>,
    sandbox_key_file: Option<String>,
    retry_after: Option<u32>,
    max_connections: Option<NonZeroU32>,
    url: Option<String>,
    sandbox_url: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FcmEntry {
    service_account: Option<Secret>,
    service_account_file: Option<String>,
    messages_per_minute: Option<NonZeroU32>,
    max_connections: Option<NonZeroU32>,
    url: Option<String>,
    token_url: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WebPushEntry {
    subject: String,
    private_key: Option<Secret>,
    private_key_file: Option<String>,
    #[serde(default)]
    keys: Vec<VapidKeyEntry>,
    default_link: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct VapidKeyEntry {
    private_key: Option<Secret>,
    private_key_file: Option<String>,
}

/// The parts that are used of the file that Google calls a service account key.
#[derive(Deserialize)]
struct ServiceAccount {
    project_id: String,
    client_email: String,
    private_key: Secret,
    private_key_id: Option<String>,
}

pub fn resolve(
    table: &mut Table<'_>,
    entry: AppEntry,
    webhooks: &Names,
    addresses: &AddressPolicy,
) -> Option<App> {
    let default_expiry = table.check(seconds(
        "default_expiry",
        entry.default_expiry.unwrap_or(24 * 60 * 60),
        0..=MAX_LIFE.as_secs(),
    ));
    let webhook = entry.webhook.map(|name| {
        let is_known = webhooks.check("webhook", &name);
        is_known.map(|()| name.into())
    });
    let webhook = table.check(webhook.transpose());
    let secrets = table.check(client_secrets(&entry.client_secrets));
    let public_keys = table.check(client_public_keys(&entry.client_public_keys));
    let client_origins = table.check(client_origins(&entry.client_origins));
    let categories = table.check(categories(entry.categories));
    let apns = table.check(provider("apns", entry.apns, apns));
    let fcm = table.check(provider("fcm", entry.fcm, |entry| fcm(entry, addresses)));
    let web_push = table.check(provider("web_push", entry.web_push, web_push));

    let mut client_keys = secrets?;
    client_keys.extend(public_keys?);
    Some(App {
        name: table.name.into(),
        default_expiry: default_expiry?,
        webhook: webhook?,
        client_keys,
        client_origins: client_origins?,
        categories: categories?,
        apns: apns?,
        fcm: fcm?,
        web_push: web_push?,
    })
}

/// Reads the table of a provider when it is there. The error names it.
fn provider<E, T>(
    name: &str,
    entry: Option<E>,
    read: impl FnOnce(E) -> Result<T, String>,
) -> Result<Option<T>, String> {
    let value = entry.map(read).transpose();
    value.map_err(|problem| format!("{name}.{problem}"))
}

/// Reads the values of a list. The error names the position of the wrong one, counted from 1.
fn each<E, T, C: FromIterator<T>>(
    field: &str,
    entries: impl IntoIterator<Item = E>,
    read: impl Fn(E) -> Result<T, String>,
) -> Result<C, String> {
    let entries = entries.into_iter().zip(1..);
    entries
        .map(|(entry, position)| {
            read(entry).map_err(|problem| format!("{field} at position {position} {problem}"))
        })
        .collect()
}

fn seconds(field: &str, value: u32, allowed: RangeInclusive<u64>) -> Result<Duration, String> {
    let value = value.into();
    if !allowed.contains(&value) {
        let (min, max) = allowed.into_inner();
        return Err(format!("{field} must be from {min} to {max} seconds"));
    }
    Ok(Duration::from_secs(value))
}

fn client_secrets(secrets: &[Secret]) -> Result<Vec<VerifyingKey>, String> {
    each("client_secrets", secrets, |secret| {
        let key = VerifyingKey::from_secret(secret.expose());
        key.ok_or_else(|| "must have at least 32 bytes".to_owned())
    })
}

fn client_public_keys(keys: &[String]) -> Result<Vec<VerifyingKey>, String> {
    each("client_public_keys", keys, |pem| {
        let key = VerifyingKey::from_pem(pem);
        key.map_err(|_| "must be a P-256 key in PEM, with the line BEGIN PUBLIC KEY".to_owned())
    })
}

fn client_origins(origins: &[String]) -> Result<BTreeSet<Box<str>>, String> {
    each("client_origins", origins, |text| {
        client_origin(text).ok_or_else(|| {
            "must be an origin such as https://shop.example, without a path or *".to_owned()
        })
    })
}

/// The origin as browsers send it. An app in a web view can have one with a scheme of its own, such as
/// `capacitor://localhost`.
fn client_origin(text: &str) -> Option<Box<str>> {
    let url = Url::parse(text).ok().filter(has_only_an_origin)?;
    let host = url.host_str().filter(|host| !host.contains('*'))?;
    let port = url.port().map(|port| format!(":{port}"));
    let port = port.unwrap_or_default();
    Some(format!("{}://{host}{port}", url.scheme()).into())
}

fn has_only_an_origin(url: &Url) -> bool {
    url.has_host()
        && matches!(url.path(), "" | "/")
        && url.query().is_none()
        && url.fragment().is_none()
        && url.username().is_empty()
        && url.password().is_none()
}

fn categories(entries: BTreeMap<String, CategoryEntry>) -> Result<BTreeSet<Box<str>>, String> {
    if !entries.keys().all(|name| is_name(name, "_")) {
        return Err(
            "categories must have names of 1 to 32 characters from a-z, 0-9, - and _".to_owned(),
        );
    }
    let mut names = entries.values().filter_map(|entry| entry.name.as_deref());
    if names.any(|name| name.trim().is_empty()) {
        return Err("categories has a category whose name is empty".to_owned());
    }
    Ok(entries.into_keys().map(Into::into).collect())
}

fn apns(entry: ApnsEntry) -> Result<ApnsConfig, String> {
    let topic = bundle_id("topic", &entry.topic)?;
    let macos_topic = match &entry.macos_topic {
        Some(macos_topic) => bundle_id("macos_topic", macos_topic)?,
        None => topic.clone(),
    };
    let key = keys::required("key", entry.key, entry.key_file.as_deref())?;
    let sandbox_key = keys::read(
        "sandbox_key",
        entry.sandbox_key,
        entry.sandbox_key_file.as_deref(),
    )?;
    let sandbox_key = match (&entry.sandbox_key_id, sandbox_key) {
        (Some(id), Some(key)) => Some(apns_key("sandbox_key", id, &key)?),
        (None, None) => None,
        _ => {
            return Err(
                "sandbox_key_id must be set together with sandbox_key or sandbox_key_file".into(),
            );
        }
    };
    Ok(ApnsConfig {
        team_id: apple_id("team_id", &entry.team_id)?,
        topic,
        macos_topic,
        key: apns_key("key", &entry.key_id, &key)?,
        sandbox_key,
        retry_after: seconds(
            "retry_after",
            entry.retry_after.unwrap_or(15 * 60),
            10..=3600,
        )?,
        max_connections: entry.max_connections.unwrap_or(DEFAULT_APNS_CONNECTIONS),
        url: provider_url("url", entry.url.as_deref().unwrap_or(APNS_URL))?,
        sandbox_url: provider_url(
            "sandbox_url",
            entry.sandbox_url.as_deref().unwrap_or(APNS_SANDBOX_URL),
        )?,
    })
}

fn apns_key(field: &str, id: &str, key: &Secret) -> Result<ApnsKey, String> {
    let id = apple_id(&format!("{field}_id"), id)?;
    let key = EcKey::from_pem(key.expose())
        .map_err(|_| format!("{field} must be the whole text of the .p8 file from Apple"))?;
    Ok(ApnsKey {
        id,
        key: Arc::new(key),
    })
}

fn apple_id(field: &str, text: &str) -> Result<Box<str>, String> {
    let is_allowed = |byte: u8| byte.is_ascii_uppercase() || byte.is_ascii_digit();
    let is_id = text.len() == 10 && text.bytes().all(is_allowed);
    is_id.then(|| text.into()).ok_or_else(|| {
        format!("{field} must be the 10 letters and digits that the Apple developer account shows")
    })
}

fn bundle_id(field: &str, text: &str) -> Result<Box<str>, String> {
    let is_allowed = |byte: u8| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.');
    let is_id = !text.is_empty() && text.bytes().all(is_allowed);
    is_id
        .then(|| text.into())
        .ok_or_else(|| format!("{field} must be a bundle ID such as com.example.shop"))
}

/// The host of a provider. Connections to them always have TLS.
fn provider_url(field: &str, text: &str) -> Result<Url, String> {
    let url = Url::parse(text).ok().filter(has_only_an_origin);
    url.filter(|_| Origin::of(text).is_some_and(|origin| origin.authority().is_some()))
        .ok_or_else(|| format!("{field} must be a URL such as https://host:port, without a path"))
}

fn fcm(entry: FcmEntry, addresses: &AddressPolicy) -> Result<FcmConfig, String> {
    let account = keys::required(
        "service_account",
        entry.service_account,
        entry.service_account_file.as_deref(),
    )?;
    let account: ServiceAccount = serde_json::from_str(account.expose())
        .ok()
        .filter(|account: &ServiceAccount| is_project_id(&account.project_id))
        .ok_or(
            "service_account must be the JSON of a service account key, which the Firebase console \
             creates under Project settings, Service accounts",
        )?;
    let key = RsaKey::from_pem(account.private_key.expose()).map_err(
        |_| "service_account has a private_key that is not an RSA key. Create a new one",
    )?;
    Ok(FcmConfig {
        project_id: account.project_id.into(),
        client_email: account.client_email.into(),
        key_id: account.private_key_id.map(Into::into),
        key: Arc::new(key),
        messages_per_minute: entry
            .messages_per_minute
            .unwrap_or(DEFAULT_FCM_MESSAGES_PER_MINUTE),
        max_connections: entry.max_connections.unwrap_or(DEFAULT_FCM_CONNECTIONS),
        url: provider_url("url", entry.url.as_deref().unwrap_or(FCM_URL))?,
        token_url: read_url(
            "token_url",
            entry.token_url.as_deref().unwrap_or(GOOGLE_TOKEN_URL),
            addresses,
        )?,
    })
}

/// It becomes a part of a path. Old projects have the domain of an organization in it, such as
/// `shop.example:push`.
fn is_project_id(text: &str) -> bool {
    let is_allowed = |byte: u8| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b':');
    !text.is_empty() && text.bytes().all(is_allowed)
}

fn web_push(entry: WebPushEntry) -> Result<WebPushConfig, String> {
    if !is_contact(&entry.subject) {
        return Err("subject must be mailto:name@host or a URL with https".to_owned());
    }
    let has_one = entry.private_key.is_some() || entry.private_key_file.is_some();
    if has_one && !entry.keys.is_empty() {
        return Err("private_key cannot be used together with keys. Add it to them".to_owned());
    }
    let keys: Vec<_> = if entry.keys.is_empty() {
        vec![vapid_key(entry.private_key, entry.private_key_file)?]
    } else {
        each("keys", entry.keys, |key| {
            vapid_key(key.private_key, key.private_key_file)
        })?
    };
    let public_keys: BTreeSet<_> = keys.iter().map(|key| key.public_key()).collect();
    if public_keys.len() < keys.len() {
        return Err("keys has the same key twice".to_owned());
    }
    if let Some(link) = &entry.default_link {
        if !Url::parse(link).is_ok_and(|url| matches!(url.scheme(), "http" | "https")) {
            return Err("default_link must be a URL such as https://shop.example".to_owned());
        }
        if link.len() > MAX_DEFAULT_LINK_BYTES {
            let limit = MAX_DEFAULT_LINK_BYTES;
            return Err(format!("default_link must have at most {limit} bytes"));
        }
    }
    Ok(WebPushConfig {
        subject: entry.subject.into(),
        keys,
        default_link: entry.default_link.map(Into::into),
    })
}

/// Whether Apple and Mozilla accept this as the subject of a token.
fn is_contact(subject: &str) -> bool {
    if subject.contains(|character: char| character.is_whitespace() || "<>".contains(character)) {
        return false;
    }
    match subject.strip_prefix("mailto:") {
        Some(address) => address
            .split_once('@')
            .is_some_and(|(name, host)| !name.is_empty() && !host.is_empty()),
        None => Url::parse(subject).is_ok_and(|url| url.scheme() == "https"),
    }
}

fn vapid_key(key: Option<Secret>, file: Option<String>) -> Result<Arc<EcKey>, String> {
    let secret = keys::required("private_key", key, file.as_deref())?;
    let text = secret.expose();
    let key = if text.contains("-----BEGIN ") {
        EcKey::from_pem(text)
    } else {
        EcKey::from_base64url(text)
    };
    key.map(Arc::new).map_err(|_| {
        "private_key must be a P-256 key, as 32 bytes in base64url or in PEM".to_owned()
    })
}
