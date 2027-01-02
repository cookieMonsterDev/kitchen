//! Optional per-user delivery rules (S2, Phases 2C, 3D, 3E, 4B).
//!
//! `Rules` is built once from the configuration. On the sending path, `needs` decides which extra
//! tables (if any) a chunk of recipients must read, and `facts` builds [`UserFacts`] for
//! [`crate::decision::decide_user`].

pub mod grouping;
pub mod limits;
pub mod local_time;
pub mod needed;
pub mod preferences;
pub mod quiet_hours;

use std::{
    collections::{BTreeMap, HashMap},
    sync::LazyLock,
};

use jiff::tz::TimeZone;

use crate::{
    clears,
    config::{
        App, Apps, CategoryConfig, ClearEverywhereConfig, EncryptionConfig, FallbackConfig,
        GroupingConfig, LimitConfig, LiveActivitiesConfig, OnlyWhenNeededConfig, QuietHoursConfig,
        TemplatesConfig, TrackingConfig, UnifiedPushConfig,
    },
    decision::{UserFacts, is_registered},
    message::{Device, Message},
    model::{AppName, Millis, Urgency},
    store::{Counter, UserRow},
};

/// Extra reads that a message or chunk of messages needs on the sending path.
/// All false for a plain message with no optional features enabled.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Needs {
    pub zone_and_language: bool,
    pub users: bool,
    pub counters: bool,
    pub activities: bool,
}

impl Needs {
    pub fn merge(&mut self, other: Self) {
        self.zone_and_language |= other.zone_and_language;
        self.users |= other.users;
        self.counters |= other.counters;
        self.activities |= other.activities;
    }

    pub fn any(self) -> bool {
        self.zone_and_language || self.users || self.counters || self.activities
    }
}

/// Counter values loaded for a single user during dispatch or preview.
pub type UserCounters = HashMap<Box<str>, Counter>;

/// Per-app rule configuration extracted once at startup.
#[derive(Clone, Debug)]
pub struct AppRules {
    pub time_zone: TimeZone,
    pub categories: BTreeMap<Box<str>, CategoryConfig>,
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
}

impl Default for AppRules {
    fn default() -> Self {
        Self {
            time_zone: TimeZone::UTC,
            categories: BTreeMap::new(),
            templates: None,
            quiet_hours: None,
            limits: Vec::new(),
            grouping: None,
            live_activities: None,
            only_when_needed: None,
            clear_everywhere: None,
            fallback: None,
            tracking: None,
            encryption: None,
            unified_push: None,
        }
    }
}

impl AppRules {
    pub fn from_app(app: &App) -> Self {
        Self {
            time_zone: app.time_zone.clone(),
            categories: app.categories.clone(),
            templates: app.templates.clone(),
            quiet_hours: app.quiet_hours.clone(),
            limits: app.limits.clone(),
            grouping: app.grouping.clone(),
            live_activities: app.live_activities,
            only_when_needed: app.only_when_needed.clone(),
            clear_everywhere: app.clear_everywhere,
            fallback: app.fallback,
            tracking: app.tracking.clone(),
            encryption: app.encryption.clone(),
            unified_push: app.unified_push.clone(),
        }
    }

    /// Which extra database reads this message requires.
    pub fn needs(&self, message: &Message) -> Needs {
        if message.is_confirmation() {
            return Needs::default();
        }
        let options = message.options.as_deref();
        let extras = message.content.extras.as_deref();
        let category = message.category.as_deref();
        let is_free = message.urgency == Urgency::Urgent || message.content.is_silent();

        let has_local_time = options.is_some_and(|options| options.send_at_local.is_some());
        let has_group =
            self.grouping.is_some() && options.is_some_and(|options| options.group.is_some());
        let has_needed = self.only_when_needed.is_some()
            && options.is_some_and(|options| options.only_when_needed);
        let has_translations = extras.is_some_and(|extras| !extras.translations.is_empty());
        let has_activity = self.live_activities.is_some()
            && extras.is_some_and(|extras| extras.activity.is_some());

        let quiet_applies = !is_free
            && self.quiet_hours.as_ref().is_some_and(|quiet| {
                let is_required = category
                    .and_then(|name| self.categories.get(name))
                    .is_some_and(|config| config.is_required);
                !is_required
                    && quiet.from != quiet.to
                    && quiet
                        .categories
                        .as_ref()
                        .is_none_or(|listed| category.is_some_and(|name| listed.contains(name)))
            });

        let category_can_be_off = category.is_some_and(|name| {
            self.categories
                .get(name)
                .map_or(self.categories.is_empty(), |config| !config.is_required)
        });

        let limit_applies = limits::matching_limits(message, &self.limits)
            .next()
            .is_some();

        Needs {
            zone_and_language: has_local_time
                || quiet_applies
                || has_translations
                || has_group
                || self.encryption.is_some(),
            users: self.clear_everywhere.is_some() || has_needed || category_can_be_off,
            counters: has_group || limit_applies,
            activities: has_activity,
        }
    }

    /// Evaluates per-user rules into [`UserFacts`] for [`crate::decision::decide_user`].
    #[allow(clippy::too_many_arguments)]
    pub fn facts<'a>(
        &self,
        message: &Message,
        devices: &'a [Device],
        asked_device: Option<&'a str>,
        row: Option<&UserRow>,
        counters: &UserCounters,
        passed_user_rules: bool,
        was_grouping_wait: bool,
        now: Millis,
    ) -> UserFacts<'a> {
        if message.is_confirmation() {
            return UserFacts::plain(devices, asked_device);
        }
        if passed_user_rules {
            return UserFacts {
                passed_user_rules: true,
                is_read: self.is_read(message, devices, asked_device, row),
                ..UserFacts::plain(devices, asked_device)
            };
        }
        let zone = self.zone_of(message, devices, asked_device);
        UserFacts {
            is_read: self.is_read(message, devices, asked_device, row),
            devices,
            asked_device,
            passed_user_rules: false,
            local_due_at: local_time::due_at(message, &zone, now),
            category_off: preferences::is_off(message, &self.categories, row),
            needed: needed::state(message, self.only_when_needed.as_ref(), row, &zone, now),
            quiet_hours: quiet_hours::until(
                message,
                self.quiet_hours.as_ref(),
                &self.categories,
                &zone,
                now,
            ),
            group_until: grouping::ask(
                message,
                self.grouping.as_ref(),
                counters,
                was_grouping_wait,
                now,
            ),
            limit_reached: limits::ask(message, &self.limits, counters, now),
        }
    }

    fn zone_of(
        &self,
        message: &Message,
        devices: &[Device],
        asked_device: Option<&str>,
    ) -> TimeZone {
        if message.campaign.is_some()
            && let Some(device_id) = asked_device
            && let Some(device) = devices.iter().find(|device| &*device.id == device_id)
        {
            device_zone(device, &self.time_zone)
        } else {
            user_zone(devices, &self.time_zone)
        }
    }

    /// Whether the user has read this message since it was due. When it has a replace key and is newer
    /// than what the user read, it is news.
    fn is_read(
        &self,
        message: &Message,
        devices: &[Device],
        asked_device: Option<&str>,
        row: Option<&UserRow>,
    ) -> bool {
        let row = row.filter(|_| self.clear_everywhere.is_some());
        let read_at = row.and_then(|row| clears::read_at(&row.clears, message));
        read_at.is_some_and(|read_at| {
            let zone = self.zone_of(message, devices, asked_device);
            let due_at = local_time::scheduled_for(message, &zone);
            read_at >= due_at.unwrap_or_else(|| message.id.created_at())
        })
    }
}

/// All apps' rules, built once from [`Apps`].
#[derive(Clone, Debug, Default)]
pub struct Rules {
    apps: HashMap<AppName, AppRules>,
}

static DEFAULT_APP_RULES: LazyLock<AppRules> = LazyLock::new(AppRules::default);

impl Rules {
    pub fn new(apps: &Apps) -> Self {
        let apps = apps
            .iter()
            .map(|(name, app)| (name.clone(), AppRules::from_app(app)))
            .collect();
        Self { apps }
    }

    /// Inserts or replaces rules for one app (used by tests).
    #[cfg(test)]
    pub fn with_app(mut self, app: impl Into<AppName>, rules: AppRules) -> Self {
        self.apps.insert(app.into(), rules);
        self
    }

    pub fn of(&self, app: &AppName) -> &AppRules {
        self.apps.get(app).unwrap_or(&DEFAULT_APP_RULES)
    }

    pub fn needs(&self, message: &Message) -> Needs {
        self.of(&message.app).needs(message)
    }
}

/// The time zone of a user: that of the registered device that registered last, then the app's
/// default `time_zone`, then UTC.
pub fn user_zone(devices: &[Device], app_zone: &TimeZone) -> TimeZone {
    devices
        .iter()
        .filter(|device| is_registered(device))
        .filter_map(|device| {
            let name = device.time_zone.as_deref()?;
            let zone = TimeZone::get(name).ok().filter(|zone| !zone.is_unknown())?;
            Some((device.registered_at, zone))
        })
        .max_by_key(|(registered_at, _)| *registered_at)
        .map_or_else(|| app_zone.clone(), |(_, zone)| zone)
}

/// The time zone of a single device (used in campaigns), falling back to `app_zone`.
pub fn device_zone(device: &Device, app_zone: &TimeZone) -> TimeZone {
    device
        .time_zone
        .as_deref()
        .and_then(|name| TimeZone::get(name).ok())
        .filter(|zone| !zone.is_unknown())
        .unwrap_or_else(|| app_zone.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        message::Options,
        model::{MessageId, ReplaceId},
        testing::{apns, device, message, user},
    };

    #[test]
    fn plain_message_needs_nothing() {
        let rules = Rules::default();
        let message = message([user("ann")]);
        assert_eq!(rules.needs(&message), Needs::default());
        assert!(!rules.needs(&message).any());
    }

    #[test]
    fn user_zone_picks_latest_registered_device_then_app_then_utc() {
        let berlin = TimeZone::get("Europe/Berlin").unwrap();
        let mut older = device("ann", "d1", apns("1"));
        older.time_zone = Some("America/New_York".into());
        older.registered_at = 100;

        let mut newer = device("ann", "d2", apns("2"));
        newer.time_zone = Some("Asia/Tokyo".into());
        newer.registered_at = 200;

        let mut removed = device("ann", "d3", apns("3"));
        removed.time_zone = Some("Australia/Sydney".into());
        removed.registered_at = 300;
        removed.removed = Some((301, crate::reason::Reason::Unregistered.into()));

        assert_eq!(
            user_zone(&[older, newer, removed], &berlin).iana_name(),
            Some("Asia/Tokyo")
        );
        assert_eq!(user_zone(&[], &berlin).iana_name(), Some("Europe/Berlin"));
        assert_eq!(user_zone(&[], &TimeZone::UTC), TimeZone::UTC);
    }

    #[test]
    fn needs_reflects_message_options_and_app_features() {
        let app_rules = AppRules {
            clear_everywhere: Some(ClearEverywhereConfig {
                silent_updates: false,
            }),
            ..AppRules::default()
        };
        let mut msg = message([user("ann")]);
        msg.options = Some(Box::new(Options {
            send_at_local: Some("2027-01-05T09:00".into()),
            ..Options::default()
        }));
        let needs = app_rules.needs(&msg);
        assert!(needs.zone_and_language);
        assert!(needs.users);
        assert!(!needs.counters);
        assert!(!needs.activities);
    }

    #[test]
    fn a_message_is_read_unless_it_is_newer_than_what_the_user_read() {
        const NOW: Millis = 1_798_538_400_000;
        let mut rules = AppRules {
            clear_everywhere: Some(ClearEverywhereConfig {
                silent_updates: false,
            }),
            ..AppRules::default()
        };
        let key = ReplaceId::of(&"shop".into(), "order-1");
        let mut sent = Message {
            id: MessageId::first_at(NOW),
            replace_id: Some(key),
            ..message([user("ann")])
        };
        let mut row = UserRow {
            app: "shop".into(),
            user: "ann".into(),
            preferences: BTreeMap::new(),
            online: None,
            status_at: None,
            online_until: None,
            clears: vec![(key, NOW - 1)],
        };
        let phones = [device("ann", "phone", apns("1"))];
        let is_read = |rules: &AppRules, message: &Message, row: &UserRow| {
            let counters = UserCounters::new();
            // Also when only one device is left that waited for its provider.
            let [first, later] = [false, true].map(|passed| {
                let row = Some(row);
                let facts = rules.facts(message, &phones, None, row, &counters, passed, false, NOW);
                facts.is_read
            });
            assert_eq!(first, later);
            first
        };
        assert!(!is_read(&rules, &sent, &row));
        row.clears[0].1 = NOW;
        assert!(is_read(&rules, &sent, &row));
        // It is news from the time for which it was planned.
        sent.options = Some(Box::new(Options {
            send_at: Some(NOW + 1),
            ..Options::default()
        }));
        assert!(!is_read(&rules, &sent, &row));
        sent.options = None;
        sent.replace_id = None;
        assert!(!is_read(&rules, &sent, &row));
        row.clears[0].0 = sent.id.into();
        assert!(is_read(&rules, &sent, &row));
        rules.clear_everywhere = None;
        assert!(!is_read(&rules, &sent, &row));
    }

    #[test]
    fn preferences_needs_users_only_for_toggleable_categories() {
        let app_rules = AppRules {
            categories: BTreeMap::from([
                (
                    "news".into(),
                    CategoryConfig {
                        name: Some("News".into()),
                        is_required: false,
                        default_on: true,
                    },
                ),
                (
                    "security".into(),
                    CategoryConfig {
                        name: Some("Security".into()),
                        is_required: true,
                        default_on: true,
                    },
                ),
            ]),
            ..AppRules::default()
        };

        // Plain message (no category) must NOT query `users`.
        let plain = message([user("ann")]);
        assert!(!app_rules.needs(&plain).users);

        // Required category must NOT query `users`.
        let mut required = message([user("ann")]);
        required.category = Some("security".into());
        assert!(!app_rules.needs(&required).users);

        // Toggleable category sets `needs.users = true`.
        let mut toggleable = message([user("ann")]);
        toggleable.category = Some("news".into());
        assert!(app_rules.needs(&toggleable).users);
    }
}
