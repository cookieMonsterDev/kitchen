use std::{
    collections::{BTreeMap, BTreeSet},
    ops::RangeInclusive,
    sync::Arc,
    time::Duration,
};

use jiff::tz::TimeZone;
use kitchen_config::Secret;
use reqwest::Url;
use serde::Deserialize;

use super::{
    features::{
        self, CampaignsConfig, CampaignsEntry, CategoryConfig, CategoryEntry,
        ClearEverywhereConfig, ClearEverywhereEntry, DirectConfig, DirectEntry, EncryptionConfig,
        EncryptionEntry, FallbackConfig, FallbackEntry, Feature, GroupingConfig, GroupingEntry,
        KaiosConfig, KaiosEntry, LimitConfig, LimitEntry, LiveActivitiesConfig,
        LiveActivitiesEntry, OnlyWhenNeededConfig, OnlyWhenNeededEntry, QuietHoursConfig,
        QuietHoursEntry, TemplatesConfig, TemplatesEntry, TrackingConfig, TrackingEntry,
        UnifiedPushConfig, UnifiedPushEntry,
    },
    providers::{
        self, ApnsConfig, ApnsEntry, FcmConfig, FcmEntry, HarmonyosConfig, HarmonyosEntry,
        HmsConfig, HmsEntry, UbuntuTouchConfig, UbuntuTouchEntry, WebPushConfig, WebPushEntry,
        WnsConfig, WnsEntry,
    },
    tables::{Names, Table},
};
use crate::{
    crypto::jwt::VerifyingKey, message::MAX_LIFE, model::AppName, transport::AddressPolicy,
};

#[derive(Debug)]
pub struct App {
    pub name: AppName,
    /// For messages without `expires_in`.
    pub default_expiry: Duration,
    /// Default time zone for users without one; defaults to UTC.
    pub time_zone: TimeZone,
    /// The name of the webhook that gets its events. Without one, the app has no events.
    pub webhook: Option<Arc<str>>,
    /// What checks the tokens of apps. Without a key, `/v1/client` is off for the app.
    pub client_keys: Vec<VerifyingKey>,
    pub client_origins: BTreeSet<Box<str>>,
    /// When it is empty, messages can have any category.
    pub categories: BTreeMap<Box<str>, CategoryConfig>,
    pub campaigns: CampaignsConfig,
    pub apns: Option<ApnsConfig>,
    pub fcm: Option<FcmConfig>,
    pub web_push: Option<WebPushConfig>,
    pub hms: Option<HmsConfig>,
    pub harmonyos: Option<HarmonyosConfig>,
    pub ubuntu_touch: Option<UbuntuTouchConfig>,
    pub wns: Option<WnsConfig>,
    pub templates: Option<TemplatesConfig>,
    pub quiet_hours: Option<QuietHoursConfig>,
    pub limits: Vec<LimitConfig>,
    pub grouping: Option<GroupingConfig>,
    pub live_activities: Option<LiveActivitiesConfig>,
    pub only_when_needed: Option<OnlyWhenNeededConfig>,
    pub clear_everywhere: Option<ClearEverywhereConfig>,
    pub fallback: Option<FallbackConfig>,
    pub tracking: Option<TrackingConfig>,
    pub encryption: Option<EncryptionConfig>,
    pub unified_push: Option<UnifiedPushConfig>,
    pub kaios: Option<KaiosConfig>,
    pub direct: Option<DirectConfig>,
}

impl App {
    /// Whether an optional feature or optional provider is turned on for this app.
    pub fn is_on(&self, feature: Feature) -> bool {
        match feature {
            Feature::Templates => self.templates.is_some(),
            Feature::QuietHours => self.quiet_hours.is_some(),
            Feature::Limits => !self.limits.is_empty(),
            Feature::Grouping => self.grouping.is_some(),
            Feature::LiveActivities => self.live_activities.is_some(),
            Feature::OnlyWhenNeeded => self.only_when_needed.is_some(),
            Feature::ClearEverywhere => self.clear_everywhere.is_some(),
            Feature::Fallback => self.fallback.is_some(),
            Feature::Tracking => self.tracking.is_some(),
            Feature::Encryption => self.encryption.is_some(),
            Feature::UnifiedPush => self.unified_push.is_some(),
            Feature::Kaios => self.kaios.is_some(),
            Feature::Direct => self.direct.is_some(),
            Feature::Hms => self.hms.is_some(),
            Feature::Harmonyos => self.harmonyos.is_some(),
            Feature::UbuntuTouch => self.ubuntu_touch.is_some(),
            Feature::Wns => self.wns.is_some(),
        }
    }
}

/// A table of `SOUS_PUSH_APPS`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppEntry {
    default_expiry: Option<u32>,
    time_zone: Option<String>,
    webhook: Option<String>,
    #[serde(default)]
    client_secrets: Vec<Secret>,
    #[serde(default)]
    client_public_keys: Vec<String>,
    #[serde(default)]
    client_origins: Vec<String>,
    #[serde(default)]
    categories: BTreeMap<String, CategoryEntry>,
    campaigns: Option<CampaignsEntry>,
    apns: Option<ApnsEntry>,
    fcm: Option<FcmEntry>,
    web_push: Option<WebPushEntry>,
    hms: Option<HmsEntry>,
    harmonyos: Option<HarmonyosEntry>,
    ubuntu_touch: Option<UbuntuTouchEntry>,
    wns: Option<WnsEntry>,
    templates: Option<TemplatesEntry>,
    quiet_hours: Option<QuietHoursEntry>,
    #[serde(default)]
    limits: Vec<LimitEntry>,
    grouping: Option<GroupingEntry>,
    live_activities: Option<LiveActivitiesEntry>,
    only_when_needed: Option<OnlyWhenNeededEntry>,
    clear_everywhere: Option<ClearEverywhereEntry>,
    fallback: Option<FallbackEntry>,
    tracking: Option<TrackingEntry>,
    encryption: Option<EncryptionEntry>,
    unified_push: Option<UnifiedPushEntry>,
    kaios: Option<KaiosEntry>,
    direct: Option<DirectEntry>,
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
    let time_zone = table.check(match entry.time_zone.as_deref() {
        Some(name) => parse_time_zone(name),
        None => Ok(TimeZone::UTC),
    });
    let has_webhook = entry.webhook.is_some();
    let webhook = entry.webhook.map(|name| {
        let is_known = webhooks.check("webhook", &name);
        is_known.map(|()| name.into())
    });
    let webhook = table.check(webhook.transpose());
    let secrets = table.check(client_secrets(&entry.client_secrets));
    let public_keys = table.check(client_public_keys(&entry.client_public_keys));
    let client_origins = table.check(client_origins(&entry.client_origins));
    let categories = table.check(features::categories(entry.categories));
    let known_categories = categories.as_ref();
    let empty_categories = BTreeMap::new();
    let category_map = known_categories.unwrap_or(&empty_categories);

    let campaigns = table.check(section("campaigns", entry.campaigns, features::campaigns));
    let has_web_push = entry.web_push.is_some();
    let apns = table.check(section("apns", entry.apns, providers::apns));
    let fcm = table.check(section("fcm", entry.fcm, |entry| {
        providers::fcm(entry, addresses)
    }));
    let web_push = table.check(section("web_push", entry.web_push, providers::web_push));
    let hms = table.check(section("hms", entry.hms, |entry| {
        providers::hms(entry, addresses)
    }));
    let harmonyos = table.check(section("harmonyos", entry.harmonyos, providers::harmonyos));
    let ubuntu_touch = table.check(section(
        "ubuntu_touch",
        entry.ubuntu_touch,
        providers::ubuntu_touch,
    ));
    let wns = table.check(section("wns", entry.wns, |entry| {
        providers::wns(entry, addresses)
    }));

    let templates = table.check(section("templates", entry.templates, features::templates));
    let fallback_language = templates
        .as_ref()
        .and_then(|config| config.as_ref())
        .map(|config| config.fallback_language.as_ref());

    let quiet_hours = table.check(section("quiet_hours", entry.quiet_hours, |entry| {
        features::quiet_hours(entry, category_map)
    }));
    let limits = table.check(features::limits(entry.limits, category_map));
    let grouping = table.check(section("grouping", entry.grouping, |entry| {
        features::grouping(entry, fallback_language)
    }));
    let live_activities = table.check(section(
        "live_activities",
        entry.live_activities,
        features::live_activities,
    ));
    let only_when_needed = table.check(section(
        "only_when_needed",
        entry.only_when_needed,
        features::only_when_needed,
    ));
    let clear_everywhere = table.check(section(
        "clear_everywhere",
        entry.clear_everywhere,
        features::clear_everywhere,
    ));
    let fallback = table.check(section("fallback", entry.fallback, |entry| {
        features::fallback(entry, has_webhook)
    }));
    let tracking = table.check(section("tracking", entry.tracking, features::tracking));
    let encryption = table.check(section("encryption", entry.encryption, |entry| {
        features::encryption(entry, fallback_language)
    }));
    let unified_push = table.check(section("unified_push", entry.unified_push, |entry| {
        features::unified_push(entry, has_web_push)
    }));
    let kaios = table.check(section("kaios", entry.kaios, |entry| {
        features::kaios(entry, has_web_push)
    }));
    let direct = table.check(section("direct", entry.direct, features::direct));

    let mut client_keys = secrets?;
    client_keys.extend(public_keys?);
    Some(App {
        name: table.name.into(),
        default_expiry: default_expiry?,
        time_zone: time_zone?,
        webhook: webhook?,
        client_keys,
        client_origins: client_origins?,
        categories: categories?,
        campaigns: campaigns?.unwrap_or_default(),
        apns: apns?,
        fcm: fcm?,
        web_push: web_push?,
        hms: hms?,
        harmonyos: harmonyos?,
        ubuntu_touch: ubuntu_touch?,
        wns: wns?,
        templates: templates?,
        quiet_hours: quiet_hours?,
        limits: limits?,
        grouping: grouping?,
        live_activities: live_activities?,
        only_when_needed: only_when_needed?,
        clear_everywhere: clear_everywhere?,
        fallback: fallback?,
        tracking: tracking?,
        encryption: encryption?,
        unified_push: unified_push?,
        kaios: kaios?,
        direct: direct?,
    })
}

/// Reads a sub-table of an app when it is there. The error names it.
fn section<E, T>(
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

fn parse_time_zone(name: &str) -> Result<TimeZone, String> {
    TimeZone::get(name)
        .ok()
        .filter(|zone| !zone.is_unknown() && zone.iana_name().is_some())
        .ok_or_else(|| {
            "time_zone must be the name of a time zone such as `Europe/Berlin`".to_owned()
        })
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
pub(super) fn client_origin(text: &str) -> Option<Box<str>> {
    let url = Url::parse(text).ok().filter(has_only_an_origin)?;
    let host = url.host_str().filter(|host| !host.contains('*'))?;
    let port = url.port().map(|port| format!(":{port}"));
    let port = port.unwrap_or_default();
    Some(format!("{}://{host}{port}", url.scheme()).into())
}

pub(super) fn has_only_an_origin(url: &Url) -> bool {
    url.has_host()
        && matches!(url.path(), "" | "/")
        && url.query().is_none()
        && url.fragment().is_none()
        && url.username().is_empty()
        && url.password().is_none()
}
