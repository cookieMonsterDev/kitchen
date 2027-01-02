//! Optional per-app features and their configuration tables.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::{self, Debug, Formatter},
    num::NonZeroU32,
    ops::RangeInclusive,
    sync::Arc,
    time::Duration,
};

use aws_lc_rs::hmac;
use jiff::civil::Time;
use kitchen_config::Secret;
use kitchen_webhooks::SigningKeys;
use serde::Deserialize;

use super::{apps::client_origin, keys, tables::is_name};

/// Maximum number of frequency limits per app.
const MAX_LIMITS: usize = 20;

/// Optional features that are off by default for every app.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Feature {
    Templates,
    QuietHours,
    Limits,
    Grouping,
    LiveActivities,
    OnlyWhenNeeded,
    ClearEverywhere,
    Fallback,
    Tracking,
    Encryption,
    UnifiedPush,
    Kaios,
    Direct,
    Hms,
    Harmonyos,
    UbuntuTouch,
    Wns,
}

impl Feature {
    pub const ALL: &[Self] = &[
        Self::Templates,
        Self::QuietHours,
        Self::Limits,
        Self::Grouping,
        Self::LiveActivities,
        Self::OnlyWhenNeeded,
        Self::ClearEverywhere,
        Self::Fallback,
        Self::Tracking,
        Self::Encryption,
        Self::UnifiedPush,
        Self::Kaios,
        Self::Direct,
        Self::Hms,
        Self::Harmonyos,
        Self::UbuntuTouch,
        Self::Wns,
    ];

    /// The TOML table name under `[<app>.<setting>]` that turns this feature on.
    pub const fn setting(self) -> &'static str {
        match self {
            Self::Templates => "templates",
            Self::QuietHours => "quiet_hours",
            Self::Limits => "limits",
            Self::Grouping => "grouping",
            Self::LiveActivities => "live_activities",
            Self::OnlyWhenNeeded => "only_when_needed",
            Self::ClearEverywhere => "clear_everywhere",
            Self::Fallback => "fallback",
            Self::Tracking => "tracking",
            Self::Encryption => "encryption",
            Self::UnifiedPush => "unified_push",
            Self::Kaios => "kaios",
            Self::Direct => "direct",
            Self::Hms => "hms",
            Self::Harmonyos => "harmonyos",
            Self::UbuntuTouch => "ubuntu_touch",
            Self::Wns => "wns",
        }
    }
}

/// One category declared under `[<app>.categories.<name>]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CategoryConfig {
    pub name: Option<Box<str>>,
    /// Required categories cannot be turned off by users or postponed by quiet hours.
    pub is_required: bool,
    /// Whether users receive this category before setting a preference.
    pub default_on: bool,
}

/// `[<app>.campaigns]`
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CampaignsConfig {
    /// Default devices a minute for each provider. `None` uses the provider default (200,000 for
    /// FCM, unlimited for others).
    pub speed: Option<NonZeroU32>,
}

/// `[<app>.templates]`
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TemplatesConfig {
    pub fallback_language: Box<str>,
}

/// `[<app>.quiet_hours]`
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuietHoursConfig {
    pub from: Time,
    pub to: Time,
    pub then: QuietAction,
    /// `None` means all categories except required ones.
    pub categories: Option<BTreeSet<Box<str>>>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum QuietAction {
    #[default]
    Postpone,
    Drop,
}

/// `[[<app>.limits]]`
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LimitConfig {
    pub name: Box<str>,
    /// `None` counts across all categories.
    pub category: Option<Box<str>>,
    pub messages: NonZeroU32,
    pub per: LimitPeriod,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LimitPeriod {
    Hour,
    Day,
    Week,
}

/// `[<app>.grouping]`
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GroupingConfig {
    pub window: Duration,
    pub text: BTreeMap<Box<str>, Box<str>>,
}

/// `[<app>.live_activities]`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LiveActivitiesConfig {}

/// `[<app>.only_when_needed]`
#[derive(Clone)]
pub struct OnlyWhenNeededConfig {
    pub wait: Duration,
    pub online_for: Duration,
    pub realtime_secrets: Option<SigningKeys>,
}

impl Debug for OnlyWhenNeededConfig {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OnlyWhenNeededConfig")
            .field("wait", &self.wait)
            .field("online_for", &self.online_for)
            .field(
                "realtime_secrets",
                &self.realtime_secrets.as_ref().map(|_| "(hidden)"),
            )
            .finish()
    }
}

/// `[<app>.clear_everywhere]`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ClearEverywhereConfig {
    pub silent_updates: bool,
}

/// `[<app>.fallback]`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FallbackConfig {}

/// `[<app>.tracking]`
#[derive(Clone)]
pub struct TrackingConfig {
    pub hmac_key: Arc<hmac::Key>,
}

impl TrackingConfig {
    pub fn new(bytes: &[u8]) -> Self {
        Self {
            hmac_key: Arc::new(hmac::Key::new(hmac::HMAC_SHA256, bytes)),
        }
    }
}

impl Debug for TrackingConfig {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str("TrackingConfig(hidden)")
    }
}

/// `[<app>.encryption]`
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EncryptionConfig {
    pub neutral_text: BTreeMap<Box<str>, Box<str>>,
    pub required: bool,
}

/// `[<app>.unified_push]`
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UnifiedPushConfig {
    pub confirm: bool,
    pub known_servers: BTreeSet<Box<str>>,
}

/// `[<app>.kaios]`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KaiosConfig {}

/// `[<app>.direct]`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DirectConfig {
    pub ping: Duration,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CategoryEntry {
    name: Option<String>,
    #[serde(default)]
    required: bool,
    default: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CampaignsEntry {
    speed: Option<NonZeroU32>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TemplatesEntry {
    fallback_language: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct QuietHoursEntry {
    from: String,
    to: String,
    then: Option<String>,
    categories: Option<Vec<String>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct LimitEntry {
    name: String,
    category: Option<String>,
    messages: NonZeroU32,
    per: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct GroupingEntry {
    window: u32,
    text: BTreeMap<String, String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct LiveActivitiesEntry {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct OnlyWhenNeededEntry {
    wait: Option<u32>,
    online_for: Option<u32>,
    realtime_secrets: Option<Secret>,
    realtime_secrets_file: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ClearEverywhereEntry {
    #[serde(default)]
    silent_updates: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct FallbackEntry {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TrackingEntry {
    key: Option<Secret>,
    key_file: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct EncryptionEntry {
    neutral_text: BTreeMap<String, String>,
    #[serde(default)]
    required: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct UnifiedPushEntry {
    #[serde(default)]
    confirm: bool,
    #[serde(default)]
    known_servers: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct KaiosEntry {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DirectEntry {
    ping: Option<u32>,
}

pub(super) fn categories(
    entries: BTreeMap<String, CategoryEntry>,
) -> Result<BTreeMap<Box<str>, CategoryConfig>, String> {
    let mut resolved = BTreeMap::new();
    for (key, entry) in entries {
        if !is_name(&key, "_") {
            return Err(
                "categories must have names of 1 to 32 characters from a-z, 0-9, - and _"
                    .to_owned(),
            );
        }
        if entry
            .name
            .as_deref()
            .is_some_and(|name| name.trim().is_empty())
        {
            return Err("categories has a category whose name is empty".to_owned());
        }
        let default_on = match entry.default.as_deref() {
            None | Some("on") => true,
            Some("off") => false,
            Some(_) => {
                return Err(format!("categories.{key}.default must be `on` or `off`"));
            }
        };
        if entry.required && !default_on {
            return Err(format!(
                "categories.{key} cannot be both required and default = \"off\""
            ));
        }
        resolved.insert(
            key.into(),
            CategoryConfig {
                name: entry.name.map(Into::into),
                is_required: entry.required,
                default_on,
            },
        );
    }
    Ok(resolved)
}

pub(super) fn campaigns(entry: CampaignsEntry) -> Result<CampaignsConfig, String> {
    Ok(CampaignsConfig { speed: entry.speed })
}

pub(super) fn templates(entry: TemplatesEntry) -> Result<TemplatesConfig, String> {
    if !is_language_tag(&entry.fallback_language) {
        return Err("fallback_language must be a language tag such as `en` or `de-CH`".to_owned());
    }
    Ok(TemplatesConfig {
        fallback_language: entry.fallback_language.into(),
    })
}

pub(super) fn quiet_hours(
    entry: QuietHoursEntry,
    known_categories: &BTreeMap<Box<str>, CategoryConfig>,
) -> Result<QuietHoursConfig, String> {
    let from = parse_clock("from", &entry.from)?;
    let to = parse_clock("to", &entry.to)?;
    if from == to {
        return Err("from and to must be different times of day".to_owned());
    }
    let then = match entry.then.as_deref() {
        None | Some("postpone") => QuietAction::Postpone,
        Some("drop") => QuietAction::Drop,
        Some(_) => return Err("then must be `postpone` or `drop`".to_owned()),
    };
    let categories = entry
        .categories
        .map(|list| {
            if list.is_empty() {
                return Err("categories must not be empty when set".to_owned());
            }
            let mut set = BTreeSet::new();
            for category in list {
                if !is_name(&category, "_") {
                    return Err(
                        "categories must have names of 1 to 32 characters from a-z, 0-9, - and _"
                            .to_owned(),
                    );
                }
                if !known_categories.is_empty() && !known_categories.contains_key(category.as_str())
                {
                    return Err(
                        "categories names a category that is not in `categories`".to_owned()
                    );
                }
                set.insert(category.into());
            }
            Ok(set)
        })
        .transpose()?;
    Ok(QuietHoursConfig {
        from,
        to,
        then,
        categories,
    })
}

pub(super) fn limits(
    entries: Vec<LimitEntry>,
    known_categories: &BTreeMap<Box<str>, CategoryConfig>,
) -> Result<Vec<LimitConfig>, String> {
    if entries.len() > MAX_LIMITS {
        return Err(format!("limits can have at most {MAX_LIMITS} entries"));
    }
    let mut names = BTreeSet::new();
    let mut resolved = Vec::with_capacity(entries.len());
    for (index, entry) in entries.into_iter().enumerate() {
        let pos = index + 1;
        if !is_name(&entry.name, "_") {
            return Err(format!(
                "limits at position {pos}: name must have 1 to 32 characters from a-z, 0-9, - and _"
            ));
        }
        if !names.insert(entry.name.clone()) {
            return Err(format!("limits at position {pos}: duplicate limit name"));
        }
        if let Some(category) = &entry.category {
            if !is_name(category, "_") {
                return Err(format!(
                    "limits at position {pos}: category must have 1 to 32 characters from a-z, 0-9, - and _"
                ));
            }
            if !known_categories.is_empty() && !known_categories.contains_key(category.as_str()) {
                return Err(format!(
                    "limits at position {pos}: category is not in `categories`"
                ));
            }
        }
        let per = match entry.per.as_str() {
            "hour" => LimitPeriod::Hour,
            "day" => LimitPeriod::Day,
            "week" => LimitPeriod::Week,
            _ => {
                return Err(format!(
                    "limits at position {pos}: per must be `hour`, `day` or `week`"
                ));
            }
        };
        resolved.push(LimitConfig {
            name: entry.name.into(),
            category: entry.category.map(Into::into),
            messages: entry.messages,
            per,
        });
    }
    Ok(resolved)
}

pub(super) fn grouping(
    entry: GroupingEntry,
    fallback_language: Option<&str>,
) -> Result<GroupingConfig, String> {
    let window = check_seconds("window", entry.window, 5..=3600)?;
    let text = localized_texts("text", entry.text, fallback_language)?;
    Ok(GroupingConfig { window, text })
}

pub(super) fn live_activities(_: LiveActivitiesEntry) -> Result<LiveActivitiesConfig, String> {
    Ok(LiveActivitiesConfig {})
}

pub(super) fn only_when_needed(entry: OnlyWhenNeededEntry) -> Result<OnlyWhenNeededConfig, String> {
    let wait = check_seconds("wait", entry.wait.unwrap_or(10), 1..=300)?;
    let online_for = check_seconds("online_for", entry.online_for.unwrap_or(120), 1..=86_400)?;
    let realtime_secrets = keys::read(
        "realtime_secrets",
        entry.realtime_secrets,
        entry.realtime_secrets_file.as_deref(),
    )?
    .map(|secret| {
        SigningKeys::parse(secret.expose()).ok_or_else(|| {
            "realtime_secrets must be whsec_ followed by 24 to 64 bytes in base64, several with \
             spaces between them"
                .to_owned()
        })
    })
    .transpose()?;
    Ok(OnlyWhenNeededConfig {
        wait,
        online_for,
        realtime_secrets,
    })
}

pub(super) fn clear_everywhere(
    entry: ClearEverywhereEntry,
) -> Result<ClearEverywhereConfig, String> {
    Ok(ClearEverywhereConfig {
        silent_updates: entry.silent_updates,
    })
}

pub(super) fn fallback(_: FallbackEntry, has_webhook: bool) -> Result<FallbackConfig, String> {
    if !has_webhook {
        return Err("requires `webhook` to be set on the app".to_owned());
    }
    Ok(FallbackConfig {})
}

pub(super) fn tracking(entry: TrackingEntry) -> Result<TrackingConfig, String> {
    let secret = keys::required("key", entry.key, entry.key_file.as_deref())?;
    let bytes = secret.expose().as_bytes();
    if bytes.len() < 32 {
        return Err("key must have at least 32 bytes".to_owned());
    }
    Ok(TrackingConfig::new(bytes))
}

pub(super) fn encryption(
    entry: EncryptionEntry,
    fallback_language: Option<&str>,
) -> Result<EncryptionConfig, String> {
    let neutral_text = localized_texts("neutral_text", entry.neutral_text, fallback_language)?;
    Ok(EncryptionConfig {
        neutral_text,
        required: entry.required,
    })
}

pub(super) fn unified_push(
    entry: UnifiedPushEntry,
    has_web_push: bool,
) -> Result<UnifiedPushConfig, String> {
    if !has_web_push {
        return Err("requires `web_push` to be configured on the app".to_owned());
    }
    let mut known_servers = BTreeSet::new();
    for (index, server) in entry.known_servers.into_iter().enumerate() {
        let origin = client_origin(&server)
            .filter(|origin| origin.starts_with("https://"))
            .ok_or_else(|| {
                format!(
                    "known_servers at position {} must be an https origin such as \
                     https://push.example.org, without a path or *",
                    index + 1
                )
            })?;
        known_servers.insert(origin);
    }
    Ok(UnifiedPushConfig {
        confirm: entry.confirm,
        known_servers,
    })
}

pub(super) fn kaios(_: KaiosEntry, has_web_push: bool) -> Result<KaiosConfig, String> {
    if !has_web_push {
        return Err("requires `web_push` to be configured on the app".to_owned());
    }
    Ok(KaiosConfig {})
}

pub(super) fn direct(entry: DirectEntry) -> Result<DirectConfig, String> {
    let ping = check_seconds("ping", entry.ping.unwrap_or(60), 10..=300)?;
    Ok(DirectConfig { ping })
}

fn check_seconds(
    field: &str,
    value: u32,
    allowed: RangeInclusive<u32>,
) -> Result<Duration, String> {
    if !allowed.contains(&value) {
        return Err(format!(
            "{field} must be from {} to {} seconds",
            allowed.start(),
            allowed.end()
        ));
    }
    Ok(Duration::from_secs(value.into()))
}

fn parse_clock(field: &str, text: &str) -> Result<Time, String> {
    let invalid = || format!("{field} must be a time of day in HH:MM, such as `22:00`");
    let (hour, minute) = text.split_once(':').ok_or_else(invalid)?;
    if hour.len() != 2 || minute.len() != 2 {
        return Err(invalid());
    }
    let hour: i8 = hour.parse().map_err(|_| invalid())?;
    let minute: i8 = minute.parse().map_err(|_| invalid())?;
    Time::new(hour, minute, 0, 0).map_err(|_| invalid())
}

fn localized_texts(
    field: &str,
    entries: BTreeMap<String, String>,
    fallback_language: Option<&str>,
) -> Result<BTreeMap<Box<str>, Box<str>>, String> {
    if entries.is_empty() {
        return Err(format!("{field} must have at least one language"));
    }
    let mut texts = BTreeMap::new();
    for (language, text) in entries {
        if !is_language_tag(&language) {
            return Err(format!(
                "{field} has a key that is not a language tag such as `en` or `de-CH`"
            ));
        }
        if text.trim().is_empty() || text.contains('\0') {
            return Err(format!(
                "{field}.{language} must be non-empty text without U+0000"
            ));
        }
        texts.insert(language.into(), text.into());
    }
    if let Some(fallback) = fallback_language
        && !texts.contains_key(fallback)
    {
        return Err(format!(
            "{field} must include the fallback language `{fallback}`"
        ));
    }
    Ok(texts)
}

pub(super) fn is_language_tag(tag: &str) -> bool {
    let mut parts = tag.split('-');
    let language = parts.next().unwrap_or_default();
    tag.len() <= 35
        && (2..=3).contains(&language.len())
        && language.bytes().all(|byte| byte.is_ascii_alphabetic())
        && parts.all(|part| {
            (1..=8).contains(&part.len()) && part.bytes().all(|byte| byte.is_ascii_alphanumeric())
        })
}
