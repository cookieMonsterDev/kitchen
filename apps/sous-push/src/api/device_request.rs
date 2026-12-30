//! The body that registers a device, and its checks.

use std::{borrow::Cow, collections::BTreeMap, sync::Arc};

use jiff::tz::TimeZone;
use serde::{Deserialize, Serialize};
use serde_json::value::{RawValue, to_raw_value};

use super::{
    error::ApiError,
    message_request::MAX_ID_BYTES,
    request::{Entries, ReadBody, Text, check_name, check_text},
};
use crate::{
    config::{App, Feature, WebPushConfig},
    crypto::{encryption::is_point, jwt::EcKey},
    message::{Address, Environment, FcmId, Keys, WebPushEncoding, decode_key},
    model::Platform,
    store::Registration,
    transport::{AddressPolicy, BadEndpoint},
};

/// Room for all attributes with characters of four bytes, and for the longest address.
pub const MAX_BODY_BYTES: usize = 128 * 1024;

/// FCM names no limit. Its tokens have less than 300 bytes now.
pub const MAX_TOKEN_BYTES: usize = 4096;
const MAX_LANGUAGE_BYTES: usize = 35;
const MAX_TIME_ZONE_BYTES: usize = 64;
const MAX_VERSION_BYTES: usize = 64;
const MAX_ATTRIBUTES: usize = 50;
const MAX_ATTRIBUTE_NAME_CHARS: usize = 64;
const MAX_ATTRIBUTE_CHARS: usize = 256;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeviceRequest<'a> {
    #[serde(borrow)]
    platform: Text<'a>,
    address: AddressEntry<'a>,
    language: Option<Text<'a>>,
    time_zone: Option<Text<'a>>,
    app_version: Option<Text<'a>>,
    attributes: Option<Attributes<'a>>,
    encryption: Option<WebPushKeys<'a>>,
    replaces: Option<Text<'a>>,
}

/// It has one of them.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AddressEntry<'a> {
    #[serde(borrow)]
    apns: Option<ApnsEntry<'a>>,
    fcm: Option<FcmEntry<'a>>,
    web_push: Option<WebPushEntry<'a>>,
    hms: Option<TokenEntry<'a>>,
    harmonyos: Option<TokenEntry<'a>>,
    ubuntu_touch: Option<TokenEntry<'a>>,
    wns: Option<WnsEntry<'a>>,
    socket: Option<SocketEntry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TokenEntry<'a> {
    #[serde(borrow)]
    token: Text<'a>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WnsEntry<'a> {
    #[serde(borrow)]
    channel: Text<'a>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SocketEntry {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ApnsEntry<'a> {
    #[serde(borrow)]
    token: Text<'a>,
    /// Without a default, because a token for the wrong one fails only when something is sent.
    environment: Environment,
}

/// It has one of them.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FcmEntry<'a> {
    #[serde(borrow)]
    token: Option<Text<'a>>,
    fid: Option<Text<'a>>,
}

/// What `PushSubscription.toJSON()` gives in a browser.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WebPushEntry<'a> {
    #[serde(borrow)]
    endpoint: Text<'a>,
    #[serde(rename = "expirationTime")]
    _expiration_time: Option<serde::de::IgnoredAny>,
    keys: WebPushKeys<'a>,
    /// The `applicationServerKey` of the subscription, which `toJSON()` leaves out.
    vapid_key: Option<Text<'a>>,
    /// `aes128gcm` (default) or `aesgcm` (KaiOS 2.5).
    encoding: Option<WebPushEncoding>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WebPushKeys<'a> {
    #[serde(borrow)]
    p256dh: Text<'a>,
    auth: Text<'a>,
}

pub type Attributes<'a> = Entries<'a, Attribute<'a>, MAX_ATTRIBUTES>;

#[derive(Deserialize, Serialize)]
#[serde(untagged, expecting = "invalid, expected text, a number or a boolean")]
pub enum Attribute<'a> {
    Boolean(bool),
    Number(serde_json::Number),
    #[serde(borrow)]
    Text(Cow<'a, str>),
}

/// What a registration and a row of an import both tell about a device, next to its address.
pub struct Facts<'a> {
    pub language: Option<Text<'a>>,
    pub time_zone: Option<Text<'a>>,
    pub app_version: Option<Text<'a>>,
    pub attributes: Option<Attributes<'a>>,
}

impl Facts<'_> {
    /// The registration of a device with these facts.
    pub fn check(
        self,
        app: &App,
        user: Box<str>,
        device: Box<str>,
        platform: Platform,
        address: Address,
    ) -> Result<Registration, ApiError> {
        check_name("the ID of the user", &user, MAX_ID_BYTES)?;
        check_name("the ID of the device", &device, MAX_ID_BYTES)?;
        let app_version = self.app_version.as_deref();
        if let Some(version) = app_version {
            check_name("app_version", version, MAX_VERSION_BYTES)?;
        }
        Ok(Registration {
            app: app.name.clone(),
            user,
            device,
            platform,
            address,
            language: self.language.as_deref().map(check_language).transpose()?,
            time_zone: self.time_zone.as_deref().map(check_time_zone).transpose()?,
            version_number: app_version.and_then(version_number),
            app_version: app_version.map(Into::into),
            attributes: self.attributes.map(check_attributes).transpose()?.flatten(),
            encryption: None,
            replaces: None,
        })
    }
}

/// Reads the registration of a device with this ID.
pub fn read_registration(
    body: &ReadBody,
    app: &App,
    addresses: &AddressPolicy,
    user: Box<str>,
    device: Box<str>,
) -> Result<Registration, ApiError> {
    let request: DeviceRequest = body.parse()?;
    let platform = check_platform(&request.platform)?;
    let address = check_address(request.address, platform, app, addresses)?;
    let facts = Facts {
        language: request.language,
        time_zone: request.time_zone,
        app_version: request.app_version,
        attributes: request.attributes,
    };
    Ok(Registration {
        encryption: request
            .encryption
            .map(|keys| check_encryption_keys(keys, app))
            .transpose()?,
        replaces: request
            .replaces
            .as_deref()
            .map(check_replaced)
            .transpose()?,
        ..facts.check(app, user, device, platform, address)?
    })
}

pub fn check_platform(platform: &str) -> Result<Platform, ApiError> {
    platform.parse().map_err(|_| {
        ApiError::must_be_one_of("platform", Platform::ALL.iter().map(|known| known.name()))
    })
}

fn check_encryption_keys(keys: WebPushKeys<'_>, app: &App) -> Result<Box<Keys>, ApiError> {
    if !app.is_on(Feature::Encryption) {
        return Err(ApiError::feature_off(
            "encryption",
            &app.name,
            Feature::Encryption.setting(),
        ));
    }
    let p256dh = decode_key(Some(&keys.p256dh))
        .filter(is_point)
        .ok_or_else(|| ApiError::invalid_request("encryption.p256dh must be a P-256 public key"))?;
    let auth = decode_key(Some(&keys.auth)).ok_or_else(|| {
        ApiError::invalid_request("encryption.auth must be 16 bytes in base64url")
    })?;
    Ok(Box::new(Keys { p256dh, auth }))
}

fn check_address(
    address: AddressEntry<'_>,
    platform: Platform,
    app: &App,
    policy: &AddressPolicy,
) -> Result<Address, ApiError> {
    let require = |feature: &str, setting: &str, is_on: bool| {
        is_on
            .then_some(())
            .ok_or_else(|| ApiError::feature_off(feature, &app.name, setting))
    };
    let count = usize::from(address.apns.is_some())
        + usize::from(address.fcm.is_some())
        + usize::from(address.web_push.is_some())
        + usize::from(address.hms.is_some())
        + usize::from(address.harmonyos.is_some())
        + usize::from(address.ubuntu_touch.is_some())
        + usize::from(address.wns.is_some())
        + usize::from(address.socket.is_some());
    if count != 1 {
        return Err(ApiError::invalid_request(
            "address must have exactly one of `apns`, `fcm`, `web_push`, `hms`, `harmonyos`, \
             `ubuntu_touch`, `wns` and `socket`",
        ));
    }
    if let Some(apns) = address.apns {
        require("apns", "apns", app.apns.is_some())?;
        if !matches!(platform, Platform::Ios | Platform::Macos) {
            let message = "an address of `apns` needs the platform `ios` or `macos`";
            return Err(ApiError::invalid_request(message));
        }
        let token = apns_token(&apns.token).ok_or_else(|| {
            ApiError::invalid_request("address.apns.token must be hexadecimal digits")
        })?;
        return Ok(Address::Apns {
            token,
            environment: apns.environment,
        });
    }
    if let Some(fcm) = address.fcm {
        require("fcm", "fcm", app.fcm.is_some())?;
        let (id, kind, field) = match (fcm.token, fcm.fid) {
            (Some(token), None) => (token, FcmId::Token, "address.fcm.token"),
            (None, Some(fid)) => (fid, FcmId::Fid, "address.fcm.fid"),
            _ => {
                let message = "address.fcm must have either `token` or `fid`";
                return Err(ApiError::invalid_request(message));
            }
        };
        check_name(field, &id, MAX_TOKEN_BYTES)?;
        return Ok(Address::Fcm {
            id: id.into(),
            kind,
        });
    }
    if let Some(web_push) = address.web_push {
        require("web_push", "web_push", app.web_push.is_some())?;
        if platform == Platform::Kaios {
            require("kaios", Feature::Kaios.setting(), app.is_on(Feature::Kaios))?;
        }
        if web_push.encoding == Some(WebPushEncoding::Aesgcm) {
            require("kaios", Feature::Kaios.setting(), app.is_on(Feature::Kaios))?;
        }
        if matches!(platform, Platform::Android | Platform::Linux) {
            require(
                "unified_push",
                Feature::UnifiedPush.setting(),
                app.is_on(Feature::UnifiedPush),
            )?;
        }
        let config = app.web_push.as_ref().expect("it is on");
        return check_web_push(web_push, config, policy);
    }
    if let Some(hms) = address.hms {
        require("hms", Feature::Hms.setting(), app.is_on(Feature::Hms))?;
        check_name("address.hms.token", &hms.token, MAX_TOKEN_BYTES)?;
        return Ok(Address::Hms {
            token: hms.token.into(),
        });
    }
    if let Some(harmonyos) = address.harmonyos {
        require(
            "harmonyos",
            Feature::Harmonyos.setting(),
            app.is_on(Feature::Harmonyos),
        )?;
        check_name("address.harmonyos.token", &harmonyos.token, MAX_TOKEN_BYTES)?;
        return Ok(Address::Harmonyos {
            token: harmonyos.token.into(),
        });
    }
    if let Some(ut) = address.ubuntu_touch {
        require(
            "ubuntu_touch",
            Feature::UbuntuTouch.setting(),
            app.is_on(Feature::UbuntuTouch),
        )?;
        check_name("address.ubuntu_touch.token", &ut.token, MAX_TOKEN_BYTES)?;
        return Ok(Address::UbuntuTouch {
            token: ut.token.into(),
        });
    }
    if let Some(wns) = address.wns {
        require("wns", Feature::Wns.setting(), app.is_on(Feature::Wns))?;
        let origin = check_wns_channel(&wns.channel, policy)?;
        return Ok(Address::Wns {
            channel: wns.channel.into(),
            origin,
        });
    }
    require(
        "direct",
        Feature::Direct.setting(),
        app.is_on(Feature::Direct),
    )?;
    Ok(Address::Socket)
}

fn check_wns_channel(
    channel: &str,
    policy: &AddressPolicy,
) -> Result<crate::message::Origin, ApiError> {
    let origin = policy.check_url(channel).map_err(|problem| {
        ApiError::invalid_request(match problem {
            BadEndpoint::Private => {
                "address.wns.channel is in a private network that is not allowed"
            }
            BadEndpoint::Malformed => {
                "address.wns.channel must be a complete URL with https on *.notify.windows.com"
            }
        })
    })?;
    let host = origin.0.trim_start_matches("https://");
    let is_wns_host = host == "notify.windows.com" || host.ends_with(".notify.windows.com");
    if !is_wns_host {
        return Err(ApiError::invalid_request(
            "address.wns.channel host must be notify.windows.com or a subdomain of it",
        ));
    }
    Ok(origin)
}

fn check_web_push(
    subscription: WebPushEntry<'_>,
    config: &WebPushConfig,
    policy: &AddressPolicy,
) -> Result<Address, ApiError> {
    let origin = policy
        .check_url(&subscription.endpoint)
        .map_err(|problem| {
            ApiError::invalid_request(match problem {
                BadEndpoint::Private => {
                    "address.web_push.endpoint is in a private network that is not allowed"
                }
                BadEndpoint::Malformed => {
                    "address.web_push.endpoint must be a complete URL with https, without a user \
                     and a fragment, and of at most 1000 bytes"
                }
            })
        })?;
    let p256dh = decode_key(Some(&subscription.keys.p256dh))
        .filter(is_point)
        .ok_or_else(|| {
            ApiError::invalid_request("address.web_push.keys.p256dh must be the key of a browser")
        })?;
    let auth = decode_key(Some(&subscription.keys.auth)).ok_or_else(|| {
        ApiError::invalid_request("address.web_push.keys.auth must be 16 bytes in base64url")
    })?;
    let vapid_key = check_vapid_key(subscription.vapid_key.as_deref(), &config.keys)
        .map_err(ApiError::invalid_request)?;
    Ok(Address::WebPush {
        endpoint: subscription.endpoint.into(),
        origin,
        p256dh,
        auth,
        vapid_key: vapid_key.into(),
        encoding: subscription.encoding.unwrap_or_default(),
    })
}

/// An app with one key need not name it. With several, only the site knows which one it used.
fn check_vapid_key(named: Option<&str>, keys: &[Arc<EcKey>]) -> Result<[u8; 65], &'static str> {
    let mut keys = keys.iter().map(|key| key.public_key());
    match (named, keys.len()) {
        (Some(_), _) => {
            let named = decode_key(named);
            keys.find(|key| Some(*key) == named).ok_or(
                "address.web_push.vapid_key must be the public key of one of the keys of this app",
            )
        }
        (None, 1) => Ok(keys.next().expect("there is one")),
        (None, _) => Err(
            "address.web_push.vapid_key must be the `applicationServerKey` that the site \
             subscribed with, because this app has several keys",
        ),
    }
}

/// Lower case, so that a token is the same however an app writes it. Apple allows any length.
fn apns_token(text: &str) -> Option<Box<str>> {
    let is_token = !text.is_empty()
        && text.len() <= MAX_TOKEN_BYTES
        && text.len().is_multiple_of(2)
        && text.bytes().all(|digit| digit.is_ascii_hexdigit());
    is_token.then(|| text.to_ascii_lowercase().into())
}

/// The provider of the old address is not known here.
fn check_replaced(token: &str) -> Result<Box<str>, ApiError> {
    check_name("replaces", token, MAX_TOKEN_BYTES)?;
    Ok(apns_token(token).unwrap_or_else(|| token.into()))
}

/// Checks the form of a tag such as `de-CH` or `zh-Hant-TW`. There is no list of all languages here.
fn check_language(tag: &str) -> Result<Box<str>, ApiError> {
    let mut parts = tag.split('-');
    let language = parts.next().unwrap_or_default();
    let is_tag = tag.len() <= MAX_LANGUAGE_BYTES
        && (2..=3).contains(&language.len())
        && language.bytes().all(|byte| byte.is_ascii_alphabetic())
        && parts.all(|part| {
            (1..=8).contains(&part.len()) && part.bytes().all(|byte| byte.is_ascii_alphanumeric())
        });
    is_tag
        .then(|| tag.into())
        .ok_or_else(|| ApiError::invalid_request("language must be a language tag such as `de-CH`"))
}

/// Returns the name as the database of time zones writes it.
fn check_time_zone(name: &str) -> Result<Box<str>, ApiError> {
    let zone = (name.len() <= MAX_TIME_ZONE_BYTES)
        .then(|| TimeZone::get(name).ok())
        .flatten()
        .filter(|zone| !zone.is_unknown());
    zone.as_ref()
        .and_then(TimeZone::iana_name)
        .map(Into::into)
        .ok_or_else(|| {
            let message = "time_zone must be the name of a time zone such as `Europe/Zurich`";
            ApiError::invalid_request(message)
        })
}

/// The first three numbers of a version, such as `3.2.1`, as one number that sorts like them. `None`
/// for a version that does not begin with a number.
fn version_number(version: &str) -> Option<i64> {
    const PART_BITS: u32 = 21;
    const MAX_PART: i64 = (1 << PART_BITS) - 1;
    let mut parts = [0; 3];
    let mut rest = version;
    for (index, part) in parts.iter_mut().enumerate() {
        let end = rest.find(|digit: char| !digit.is_ascii_digit());
        let (digits, after) = rest.split_at(end.unwrap_or(rest.len()));
        if digits.is_empty() {
            if index == 0 {
                return None;
            }
            break;
        }
        // More digits than an integer has are a large number too.
        *part = digits.parse().unwrap_or(MAX_PART).min(MAX_PART);
        let Some(next) = after.strip_prefix('.') else {
            break;
        };
        rest = next;
    }
    let [major, minor, patch] = parts;
    Some((major << (2 * PART_BITS)) | (minor << PART_BITS) | patch)
}

/// Sorted by name, so that the same attributes are the same text.
fn check_attributes(
    Entries(attributes): Entries<'_, Attribute<'_>, MAX_ATTRIBUTES>,
) -> Result<Option<Box<RawValue>>, ApiError> {
    if attributes.len() > MAX_ATTRIBUTES {
        let message = format!("a device can have at most {MAX_ATTRIBUTES} attributes");
        return Err(ApiError::invalid_request(message));
    }
    let count = attributes.len();
    let mut sorted = BTreeMap::new();
    for (name, value) in &attributes {
        check_text("attributes", name)?;
        if !(1..=MAX_ATTRIBUTE_NAME_CHARS).contains(&name.chars().count()) {
            let message = format!(
                "the name of an attribute must have 1 to {MAX_ATTRIBUTE_NAME_CHARS} characters"
            );
            return Err(ApiError::invalid_request(message));
        }
        if let Attribute::Text(text) = value {
            check_text("attributes", text)?;
            if text.chars().count() > MAX_ATTRIBUTE_CHARS {
                let message =
                    format!("an attribute can have at most {MAX_ATTRIBUTE_CHARS} characters");
                return Err(ApiError::invalid_request(message));
            }
        }
        sorted.insert(&**name, value);
    }
    if sorted.len() < count {
        return Err(ApiError::invalid_request("attributes has a name twice"));
    }
    let json = to_raw_value(&sorted).expect("attributes serialize to JSON");
    Ok((count > 0).then_some(json))
}

#[cfg(test)]
mod tests {
    use base64::{Engine, prelude::BASE64_URL_SAFE_NO_PAD};
    use serde_json::{Value, json};

    use super::*;
    use crate::testing::{APP, WEB_PUSH_KEYS, fcm, web_push};

    /// A valid request with these other fields.
    fn request(fields: Value) -> Value {
        let mut request = json!({
            "platform": "android",
            "address": { "fcm": { "token": "abc" } },
        });
        for (name, value) in fields.as_object().unwrap() {
            request[name] = value.clone();
        }
        request
    }

    fn read_for(app: &App, fields: Value) -> Result<Registration, ApiError> {
        let body = ReadBody::for_tests(request(fields).to_string());
        let addresses = AddressPolicy::default();
        read_registration(&body, app, &addresses, "ann".into(), "phone".into())
    }

    /// The registration of a device with these fields.
    fn read(fields: Value) -> Registration {
        read_for(&App::for_tests(APP), fields).unwrap()
    }

    fn refuse(app: &App, fields: Value) -> ApiError {
        read_for(app, fields).unwrap_err()
    }

    fn browser(endpoint: &str, (p256dh, auth): (&str, &str)) -> Value {
        let keys = json!({ "p256dh": p256dh, "auth": auth });
        let subscription = json!({ "endpoint": endpoint, "expirationTime": null, "keys": keys });
        json!({ "platform": "web", "address": { "web_push": subscription } })
    }

    #[test]
    fn reads_all_facts() {
        let registration = read(json!({
            "platform": "ios",
            "address": { "apns": { "token": "80D3AF", "environment": "sandbox" } },
            "language": "de-CH",
            "time_zone": "europe/zurich",
            "app_version": "3.2.1",
            "attributes": { "plan": "pro", "beta": true, "age": 7 },
            "replaces": "ABCD",
        }));
        assert_eq!(registration.app, "shop".into());
        assert_eq!(
            (&*registration.user, &*registration.device),
            ("ann", "phone")
        );
        assert_eq!(registration.platform, Platform::Ios);
        let address = Address::Apns {
            token: "80d3af".into(),
            environment: Environment::Sandbox,
        };
        assert_eq!(registration.address, address);
        assert_eq!(registration.language.as_deref(), Some("de-CH"));
        assert_eq!(registration.time_zone.as_deref(), Some("Europe/Zurich"));
        assert_eq!(registration.app_version.as_deref(), Some("3.2.1"));
        assert_eq!(registration.version_number, version_number("3.2.1"));
        let attributes = registration.attributes.unwrap();
        assert_eq!(attributes.get(), r#"{"age":7,"beta":true,"plan":"pro"}"#);
        assert_eq!(registration.replaces.as_deref(), Some("abcd"));
    }

    #[test]
    fn only_a_platform_and_an_address_are_needed() {
        let registration = read(json!({ "attributes": {}, "language": null }));
        assert_eq!(registration.address, fcm("abc"));
        assert!(registration.attributes.is_none() && registration.language.is_none());
        assert!(registration.app_version.is_none() && registration.version_number.is_none());

        let installation = json!({ "address": { "fcm": { "fid": "xyz" } } });
        let expected = Address::Fcm {
            id: "xyz".into(),
            kind: FcmId::Fid,
        };
        assert_eq!(read(installation).address, expected);
        // Firebase also sends to phones of Apple.
        let registration = read(json!({ "platform": "ios" }));
        assert_eq!(registration.address, fcm("abc"));
    }

    #[test]
    fn names_the_field_that_is_wrong() {
        let apns = |token: &str| json!({ "token": token, "environment": "production" });
        let ios = |token| json!({ "platform": "ios", "address": { "apns": apns(token) } });
        let long = |length| "x".repeat(length);
        let many: serde_json::Map<_, _> = (0..51)
            .map(|number| (number.to_string(), json!(number)))
            .collect();
        let app = App::for_tests(APP);
        for (fields, expected) in [
            (
                json!({ "platform": "symbian" }),
                "platform must be one of `ios`, `macos`",
            ),
            (json!({ "address": {} }), "address must have exactly one of"),
            (
                json!({ "address": { "apns": apns("ab"), "fcm": { "token": "a" } } }),
                "address must have exactly",
            ),
            (
                json!({ "address": { "apns": apns("ab") } }),
                "an address of `apns` needs",
            ),
            (ios(""), "address.apns.token must be"),
            (ios("abc"), "address.apns.token must be"),
            (ios("xy"), "address.apns.token must be"),
            (ios(&"ab".repeat(2049)), "address.apns.token must be"),
            (
                json!({ "address": { "apns": { "token": "ab" } } }),
                "line 1 column ",
            ),
            (
                json!({ "address": { "fcm": {} } }),
                "address.fcm must have either",
            ),
            (
                json!({ "address": { "fcm": { "token": "a", "fid": "b" } } }),
                "address.fcm must have either",
            ),
            (
                json!({ "address": { "fcm": { "token": "" } } }),
                "address.fcm.token must",
            ),
            (
                json!({ "address": { "fcm": { "token": "a\0" } } }),
                "address.fcm.token must",
            ),
            (
                json!({ "address": { "fcm": { "fid": long(4097) } } }),
                "address.fcm.fid must",
            ),
            (json!({ "language": "german" }), "language must be"),
            (json!({ "language": "de_CH" }), "language must be"),
            (json!({ "language": "de-" }), "language must be"),
            (json!({ "language": "de\0" }), "language must be"),
            (
                json!({ "time_zone": "Europe/Atlantis" }),
                "time_zone must be",
            ),
            (json!({ "time_zone": "Etc/Unknown" }), "time_zone must be"),
            (
                json!({ "time_zone": "../../etc/passwd" }),
                "time_zone must be",
            ),
            (json!({ "time_zone": "\0" }), "time_zone must be"),
            (json!({ "app_version": "" }), "app_version must have"),
            (json!({ "app_version": long(65) }), "app_version must have"),
            (json!({ "app_version": "1\0" }), "app_version must not"),
            (json!({ "replaces": "" }), "replaces must have"),
            (json!({ "replaces": "\0" }), "replaces must not"),
            (
                json!({ "attributes": many }),
                "a device can have at most 50",
            ),
            (
                json!({ "attributes": { "": 1 } }),
                "the name of an attribute",
            ),
            (
                json!({ "attributes": { long(65): 1 } }),
                "the name of an attribute",
            ),
            (json!({ "attributes": { "a\0": 1 } }), "attributes must not"),
            (
                json!({ "attributes": { "a": "\0" } }),
                "attributes must not",
            ),
            (
                json!({ "attributes": { "a": long(257) } }),
                "an attribute can have",
            ),
            (json!({ "attributes": { "a": null } }), "line 1 column "),
            (json!({ "attributes": { "a": ["b"] } }), "line 1 column "),
            (json!({ "badge": 1 }), "line 1 column "),
        ] {
            let error = refuse(&app, fields);
            assert_eq!(error.code(), "invalid_request", "{expected}");
            assert!(error.message().starts_with(expected), "{error:?}");
        }
    }

    #[test]
    fn counts_the_characters_of_attributes() {
        let attributes = json!({ "ü".repeat(64): "ü".repeat(256) });
        read(json!({ "attributes": attributes }));
    }

    #[test]
    fn an_error_quotes_no_address() {
        let app = App::for_tests(APP);
        let secret = "hunter2";
        for fields in [
            json!({ "address": secret }),
            json!({ "address": { secret: secret } }),
            json!({ "address": { "fcm": secret } }),
            json!({ "address": { "fcm": { "token": [secret] } } }),
            json!({ "platform": "ios",
                "address": { "apns": { "token": secret, "environment": "sandbox" } } }),
            json!({ "platform": "ios",
                "address": { "apns": { "token": "ab", "environment": secret } } }),
            json!({ "attributes": { "plan": [secret] } }),
            json!({ "attributes": { secret: null } }),
            json!({ "platform": secret }),
        ] {
            let error = refuse(&app, fields);
            assert!(!error.message().contains(secret), "{error:?}");
        }
    }

    #[test]
    fn an_app_takes_addresses_only_of_its_providers() {
        let app = App::bare("bare");
        for (provider, fields) in [
            ("fcm", json!({})),
            (
                "apns",
                json!({
                    "platform": "ios",
                    "address": { "apns": { "token": "ab", "environment": "production" } },
                }),
            ),
            ("web_push", browser("https://push.example/a", WEB_PUSH_KEYS)),
        ] {
            let error = refuse(&app, fields);
            assert_eq!((error.status(), error.code()), (409, "feature_off"));
            let setting = format!("set `apps.bare.{provider}`");
            assert!(error.message().ends_with(&setting), "{error:?}");
        }
    }

    #[test]
    fn reads_the_subscription_of_a_browser() {
        let endpoint = "https://push.example/hunter2";
        let registration = read(browser(endpoint, WEB_PUSH_KEYS));
        assert_eq!(registration.address, web_push(endpoint));

        let (p256dh, auth) = WEB_PUSH_KEYS;
        let no_point = "B".repeat(87);
        let app = App::for_tests(APP);
        for (endpoint, keys, expected) in [
            (
                "http://push.example/hunter2",
                (p256dh, auth),
                "endpoint must be",
            ),
            (
                "https://10.0.0.1/hunter2",
                (p256dh, auth),
                "endpoint is in a private",
            ),
            (endpoint, (&*no_point, auth), "keys.p256dh must be"),
            (endpoint, (auth, auth), "keys.p256dh must be"),
            (endpoint, (p256dh, "hunter2"), "keys.auth must be"),
        ] {
            let error = refuse(&app, browser(endpoint, keys));
            assert_eq!(error.code(), "invalid_request");
            let message = error.message().strip_prefix("address.web_push.").unwrap();
            assert!(message.starts_with(expected), "{message}");
            assert!(!message.contains("hunter2") && !message.contains("10.0"));
        }
    }

    #[test]
    fn a_browser_names_its_key_when_the_app_has_several() {
        let text = |key: &EcKey| BASE64_URL_SAFE_NO_PAD.encode(key.public_key());
        let [first, second, other] = [(); 3].map(|()| Arc::new(EcKey::generate()));
        let one = [Arc::clone(&first)];
        let two = [Arc::clone(&first), Arc::clone(&second)];
        assert_eq!(check_vapid_key(None, &one), Ok(first.public_key()));
        for (keys, key) in [(&one[..], &first), (&two, &first), (&two, &second)] {
            assert_eq!(
                check_vapid_key(Some(&text(key)), keys),
                Ok(key.public_key())
            );
            assert_eq!(
                check_vapid_key(Some(&format!("{}=", text(key))), keys),
                Ok(key.public_key())
            );
        }
        let problem = check_vapid_key(None, &two).unwrap_err();
        assert!(problem.contains("several keys"), "{problem}");
        for wrong in [&*text(&other), "hunter2", ""] {
            let problem = check_vapid_key(Some(wrong), &two).unwrap_err();
            assert!(problem.contains("one of the keys"), "{problem}");
        }
    }

    #[test]
    fn a_version_sorts_by_its_numbers() {
        let versions = ["0", "1.9", "1.10", "1.10.1-beta", "2.0.0", "2.0.7.9", "10"];
        let numbers = versions.map(|version| version_number(version).unwrap());
        assert!(numbers.is_sorted_by(|one, next| one < next), "{numbers:?}");
        assert_eq!(version_number("3"), version_number("3.0.0"));
        assert_eq!(version_number("3."), version_number("3"));
        let largest = version_number("99999999999999999999.9999999.9999999");
        assert_eq!(largest, Some(i64::MAX));
        for text in ["v3", "", ".1", "beta"] {
            assert_eq!(version_number(text), None);
        }
    }
}
