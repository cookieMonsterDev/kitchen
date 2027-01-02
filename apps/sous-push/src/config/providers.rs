//! Provider credential tables under `SOUS_PUSH_APPS`.

use std::{
    collections::BTreeSet,
    fmt::{self, Debug, Formatter},
    num::NonZeroU32,
    ops::RangeInclusive,
    sync::Arc,
    time::Duration,
};

use aws_lc_rs::hmac;
use base64::{Engine, prelude::BASE64_STANDARD};
use kitchen_config::Secret;
use reqwest::Url;
use serde::Deserialize;

use super::{apps::has_only_an_origin, keys, network::read_url};
use crate::{
    crypto::jwt::{EcKey, RsaKey},
    message::{Environment, Origin},
    transport::AddressPolicy,
};

pub const APNS_URL: &str = "https://api.push.apple.com";
pub const APNS_SANDBOX_URL: &str = "https://api.sandbox.push.apple.com";
pub const APNS_CHANNELS_URL: &str = "https://api-manage-broadcast.push.apple.com:2196";
pub const APNS_SANDBOX_CHANNELS_URL: &str =
    "https://api-manage-broadcast.sandbox.push.apple.com:2195";
pub const FCM_URL: &str = "https://fcm.googleapis.com";
pub const GOOGLE_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
pub const HMS_URL: &str = "https://push-api.cloud.huawei.com";
pub const HMS_TOKEN_URL: &str = "https://oauth-login.cloud.huawei.com/oauth2/v3/token";
pub const HARMONYOS_URL: &str = "https://push-api.cloud.huawei.com";
pub const UBUNTU_TOUCH_URL: &str = "https://push.ubports.com";
pub const WNS_TOKEN_BASE_URL: &str = "https://login.microsoftonline.com";

/// The API does not check the size of small messages, and this always fits next to them.
const MAX_DEFAULT_LINK_BYTES: usize = 1000;

const DEFAULT_APNS_CONNECTIONS: NonZeroU32 = NonZeroU32::new(8).unwrap();
const DEFAULT_FCM_CONNECTIONS: NonZeroU32 = NonZeroU32::new(16).unwrap();
const DEFAULT_HMS_CONNECTIONS: NonZeroU32 = NonZeroU32::new(8).unwrap();
const DEFAULT_HARMONYOS_CONNECTIONS: NonZeroU32 = NonZeroU32::new(8).unwrap();
const DEFAULT_UBUNTU_TOUCH_CONNECTIONS: NonZeroU32 = NonZeroU32::new(4).unwrap();
const DEFAULT_WNS_CONNECTIONS: NonZeroU32 = NonZeroU32::new(8).unwrap();

/// What Google allows a project by default.
const DEFAULT_FCM_MESSAGES_PER_MINUTE: NonZeroU32 = NonZeroU32::new(600_000).unwrap();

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
    pub channels_url: Url,
    pub sandbox_channels_url: Url,
}

impl ApnsConfig {
    pub fn key_for(&self, environment: Environment) -> &ApnsKey {
        match (environment, &self.sandbox_key) {
            (Environment::Sandbox, Some(key)) => key,
            _ => &self.key,
        }
    }

    pub fn channels_url_for(&self, environment: Environment) -> &Url {
        match environment {
            Environment::Production => &self.channels_url,
            Environment::Sandbox => &self.sandbox_channels_url,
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

#[derive(Clone, Debug)]
pub struct HmsConfig {
    pub client_id: Box<str>,
    pub client_secret: Secret,
    pub max_connections: NonZeroU32,
    pub url: Url,
    pub token_url: Url,
}

#[derive(Clone, Debug)]
pub struct HarmonyosConfig {
    pub project_id: Box<str>,
    pub key_id: Box<str>,
    pub sub_account: Box<str>,
    pub key: Arc<RsaKey>,
    pub client_id: Option<Box<str>>,
    pub category: Box<str>,
    pub receipts: Option<HarmonyosReceipts>,
    pub max_connections: NonZeroU32,
    pub url: Url,
}

#[derive(Clone)]
pub struct HarmonyosReceipts {
    pub user: Box<str>,
    pub raw_key: Arc<hmac::Key>,
    pub decoded_key: Option<Arc<hmac::Key>>,
}

impl HarmonyosReceipts {
    pub fn new(user: Box<str>, key: &Secret) -> Self {
        let key_text = key.expose();
        let raw_key = Arc::new(hmac::Key::new(hmac::HMAC_SHA256, key_text.as_bytes()));
        let decoded_key = BASE64_STANDARD
            .decode(key_text)
            .ok()
            .filter(|decoded| !decoded.is_empty())
            .map(|decoded| Arc::new(hmac::Key::new(hmac::HMAC_SHA256, &decoded)));
        Self {
            user,
            raw_key,
            decoded_key,
        }
    }
}

impl Debug for HarmonyosReceipts {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("HarmonyosReceipts")
            .field("user", &self.user)
            .field("key", &"(hidden)")
            .finish()
    }
}

#[derive(Clone, Debug)]
pub struct UbuntuTouchConfig {
    pub app_id: Box<str>,
    pub clear_pending: bool,
    pub max_connections: NonZeroU32,
    pub url: Url,
}

#[derive(Clone, Debug)]
pub struct WnsConfig {
    pub tenant_id: Box<str>,
    pub client_id: Box<str>,
    pub client_secret: Secret,
    pub max_connections: NonZeroU32,
    pub url: Option<Url>,
    pub token_url: Url,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ApnsEntry {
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
    channels_url: Option<String>,
    sandbox_channels_url: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct FcmEntry {
    service_account: Option<Secret>,
    service_account_file: Option<String>,
    messages_per_minute: Option<NonZeroU32>,
    max_connections: Option<NonZeroU32>,
    url: Option<String>,
    token_url: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct WebPushEntry {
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct HmsEntry {
    client_id: String,
    client_secret: Option<Secret>,
    client_secret_file: Option<String>,
    max_connections: Option<NonZeroU32>,
    url: Option<String>,
    token_url: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct HarmonyosEntry {
    service_account: Option<Secret>,
    service_account_file: Option<String>,
    client_id: Option<String>,
    receipts: Option<HarmonyosReceiptsEntry>,
    category: Option<String>,
    max_connections: Option<NonZeroU32>,
    url: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HarmonyosReceiptsEntry {
    user: String,
    key: Option<Secret>,
    key_file: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct UbuntuTouchEntry {
    app_id: String,
    #[serde(default)]
    clear_pending: bool,
    max_connections: Option<NonZeroU32>,
    url: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct WnsEntry {
    tenant_id: String,
    client_id: String,
    client_secret: Option<Secret>,
    client_secret_file: Option<String>,
    max_connections: Option<NonZeroU32>,
    url: Option<String>,
    token_url: Option<String>,
}

/// The parts that are used of the file that Google calls a service account key.
#[derive(Deserialize)]
struct GoogleServiceAccount {
    project_id: String,
    client_email: String,
    private_key: Secret,
    private_key_id: Option<String>,
}

/// The parts that are used of a Huawei HarmonyOS service account key JSON.
#[derive(Deserialize)]
struct HarmonyosServiceAccount {
    project_id: String,
    key_id: String,
    private_key: Secret,
    sub_account: String,
}

pub(super) fn apns(entry: ApnsEntry) -> Result<ApnsConfig, String> {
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
        channels_url: provider_url(
            "channels_url",
            entry.channels_url.as_deref().unwrap_or(APNS_CHANNELS_URL),
        )?,
        sandbox_channels_url: provider_url(
            "sandbox_channels_url",
            entry
                .sandbox_channels_url
                .as_deref()
                .unwrap_or(APNS_SANDBOX_CHANNELS_URL),
        )?,
    })
}

pub(super) fn fcm(entry: FcmEntry, addresses: &AddressPolicy) -> Result<FcmConfig, String> {
    let account = keys::required(
        "service_account",
        entry.service_account,
        entry.service_account_file.as_deref(),
    )?;
    let account: GoogleServiceAccount = serde_json::from_str(account.expose())
        .ok()
        .filter(|account: &GoogleServiceAccount| is_project_id(&account.project_id))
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

pub(super) fn web_push(entry: WebPushEntry) -> Result<WebPushConfig, String> {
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
        entry
            .keys
            .into_iter()
            .enumerate()
            .map(|(index, key)| {
                vapid_key(key.private_key, key.private_key_file)
                    .map_err(|problem| format!("keys at position {} {problem}", index + 1))
            })
            .collect::<Result<_, _>>()?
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

pub(super) fn hms(entry: HmsEntry, addresses: &AddressPolicy) -> Result<HmsConfig, String> {
    if !is_path_id(&entry.client_id) {
        return Err("client_id must be non-empty ASCII letters, digits, - or _".to_owned());
    }
    let client_secret = keys::required(
        "client_secret",
        entry.client_secret,
        entry.client_secret_file.as_deref(),
    )?;
    Ok(HmsConfig {
        client_id: entry.client_id.into(),
        client_secret,
        max_connections: entry.max_connections.unwrap_or(DEFAULT_HMS_CONNECTIONS),
        url: provider_url("url", entry.url.as_deref().unwrap_or(HMS_URL))?,
        token_url: read_url(
            "token_url",
            entry.token_url.as_deref().unwrap_or(HMS_TOKEN_URL),
            addresses,
        )?,
    })
}

pub(super) fn harmonyos(entry: HarmonyosEntry) -> Result<HarmonyosConfig, String> {
    let account = keys::required(
        "service_account",
        entry.service_account,
        entry.service_account_file.as_deref(),
    )?;
    let account: HarmonyosServiceAccount = serde_json::from_str(account.expose())
        .ok()
        .filter(|account: &HarmonyosServiceAccount| {
            is_project_id(&account.project_id)
                && !account.key_id.is_empty()
                && !account.sub_account.is_empty()
        })
        .ok_or(
            "service_account must be the JSON of a HarmonyOS service account key with project_id, \
             key_id, private_key and sub_account",
        )?;
    let key = RsaKey::from_pem(account.private_key.expose())
        .map_err(|_| "service_account has a private_key that is not an RSA key")?;
    if let Some(client_id) = &entry.client_id
        && !is_path_id(client_id)
    {
        return Err("client_id must be non-empty ASCII letters, digits, - or _".to_owned());
    }
    let receipts = entry
        .receipts
        .map(|receipts| {
            if receipts.user.trim().is_empty() {
                return Err("receipts.user must not be empty".to_owned());
            }
            let key = keys::required("receipts.key", receipts.key, receipts.key_file.as_deref())?;
            Ok(HarmonyosReceipts::new(receipts.user.into(), &key))
        })
        .transpose()?;
    let category = entry.category.unwrap_or_else(|| "MARKETING".to_owned());
    if category.trim().is_empty() {
        return Err("category must not be empty".to_owned());
    }
    Ok(HarmonyosConfig {
        project_id: account.project_id.into(),
        key_id: account.key_id.into(),
        sub_account: account.sub_account.into(),
        key: Arc::new(key),
        client_id: entry.client_id.map(Into::into),
        category: category.into(),
        receipts,
        max_connections: entry
            .max_connections
            .unwrap_or(DEFAULT_HARMONYOS_CONNECTIONS),
        url: provider_url("url", entry.url.as_deref().unwrap_or(HARMONYOS_URL))?,
    })
}

pub(super) fn ubuntu_touch(entry: UbuntuTouchEntry) -> Result<UbuntuTouchConfig, String> {
    if entry.app_id.trim().is_empty() || entry.app_id.contains('\0') {
        return Err("app_id must be a non-empty Ubuntu Touch application ID".to_owned());
    }
    Ok(UbuntuTouchConfig {
        app_id: entry.app_id.into(),
        clear_pending: entry.clear_pending,
        max_connections: entry
            .max_connections
            .unwrap_or(DEFAULT_UBUNTU_TOUCH_CONNECTIONS),
        url: provider_url("url", entry.url.as_deref().unwrap_or(UBUNTU_TOUCH_URL))?,
    })
}

pub(super) fn wns(entry: WnsEntry, addresses: &AddressPolicy) -> Result<WnsConfig, String> {
    if !is_path_id(&entry.tenant_id) {
        return Err("tenant_id must be non-empty ASCII letters, digits, - or _".to_owned());
    }
    if entry.client_id.trim().is_empty() || entry.client_id.contains('\0') {
        return Err("client_id must not be empty".to_owned());
    }
    let client_secret = keys::required(
        "client_secret",
        entry.client_secret,
        entry.client_secret_file.as_deref(),
    )?;
    let url = entry
        .url
        .as_deref()
        .map(|url| provider_url("url", url))
        .transpose()?;
    let default_token_url = format!("{WNS_TOKEN_BASE_URL}/{}/oauth2/v2.0/token", entry.tenant_id);
    let token_url = read_url(
        "token_url",
        entry.token_url.as_deref().unwrap_or(&default_token_url),
        addresses,
    )?;
    Ok(WnsConfig {
        tenant_id: entry.tenant_id.into(),
        client_id: entry.client_id.into(),
        client_secret,
        max_connections: entry.max_connections.unwrap_or(DEFAULT_WNS_CONNECTIONS),
        url,
        token_url,
    })
}

fn seconds(field: &str, value: u32, allowed: RangeInclusive<u64>) -> Result<Duration, String> {
    let value = value.into();
    if !allowed.contains(&value) {
        let (min, max) = allowed.into_inner();
        return Err(format!("{field} must be from {min} to {max} seconds"));
    }
    Ok(Duration::from_secs(value))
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

/// It becomes a part of a path. Old projects have the domain of an organization in it, such as
/// `shop.example:push`.
fn is_project_id(text: &str) -> bool {
    let is_allowed = |byte: u8| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b':');
    !text.is_empty() && !matches!(text, "." | "..") && text.bytes().all(is_allowed)
}

fn is_path_id(text: &str) -> bool {
    let is_allowed = |byte: u8| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.');
    !text.is_empty() && !matches!(text, "." | "..") && text.bytes().all(is_allowed)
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
