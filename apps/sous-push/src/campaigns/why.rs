//! Why a user got nothing from a campaign.
//!
//! A campaign keeps counts and no row for each device. So the cursors of its parts tell whether it came
//! to the user, and the rules run again with the facts of now. Their answer counts only when no fact
//! changed after the start. Otherwise the answer is that it is not known.

use std::sync::Arc;

use serde::Serialize;

use super::{BatchContent, view::CampaignCountsView};
use crate::{
    audience::{Filter, FilterDevice},
    decision::{TargetState, Verdict},
    dispatch::Look,
    message::{InCampaign, Recipient},
    model::{CampaignId, CampaignStatus, MessageId, Millis, ProviderKind, Status},
    providers::Provider,
    reason::{Certainty, Explanation, Reason, StoredReason},
    rules::{AppRules, UserCounters},
    store::{Audience, CampaignPartRecord, CampaignWhyRecord, PartState, UserRow, WhyDevice},
};

/// Answer of `GET /campaigns/{id}/users/{user}`.
#[derive(Debug, Serialize)]
pub struct CampaignWhyView<'a> {
    campaign: CampaignId,
    user: &'a str,
    certainty: Certainty,
    /// `None` when it is not known, or when the campaign sent nothing to the user.
    status: Option<Status>,
    reason: Option<Explanation<'static>>,
    counts: Option<CampaignCountsView>,
    devices: Vec<DeviceView<'a>>,
}

#[derive(Debug, Serialize)]
struct DeviceView<'a> {
    device: &'a str,
    provider: ProviderKind,
    certainty: Certainty,
    status: Option<Status>,
    reason: Option<Explanation<'static>>,
}

impl<'a> CampaignWhyView<'a> {
    /// For a campaign from a time whose records were deleted.
    pub fn records_deleted(campaign: CampaignId, user: &'a str) -> Self {
        Self {
            campaign,
            user,
            certainty: Certainty::Unknown,
            status: None,
            reason: Some(Reason::RecordsDeleted.explain()),
            counts: None,
            devices: Vec::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Answer {
    certainty: Certainty,
    status: Option<Status>,
    reason: Option<Reason>,
}

const fn recorded(reason: Reason) -> Answer {
    Answer {
        certainty: Certainty::Recorded,
        status: None,
        reason: Some(reason),
    }
}

const fn derived(reason: Reason) -> Answer {
    Answer {
        certainty: Certainty::Derived,
        ..recorded(reason)
    }
}

const fn unknown(reason: Reason) -> Answer {
    Answer {
        certainty: Certainty::Unknown,
        ..recorded(reason)
    }
}

/// What a part has done about a device.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Reach {
    NotYet,
    /// The campaign was cancelled before.
    Never,
    Passed,
}

/// The facts of now about a user and a campaign.
pub struct CampaignWhy<'a> {
    pub record: &'a CampaignWhyRecord,
    pub user: &'a str,
    pub user_row: Option<&'a UserRow>,
    pub rules: &'a AppRules,
    /// Those of the app.
    pub providers: &'a [Arc<dyn Provider>],
}

impl<'a> CampaignWhy<'a> {
    pub fn explain(&self) -> CampaignWhyView<'a> {
        let devices = &self.record.devices;
        let answers: Vec<_> = devices
            .iter()
            .map(|device| self.of_device(device))
            .collect();
        let answer = self.of_user(&answers);
        let devices = devices.iter().zip(answers);
        CampaignWhyView {
            campaign: self.record.campaign.id,
            user: self.user,
            certainty: answer.certainty,
            status: answer.status,
            reason: answer.reason.map(Reason::explain),
            counts: Some(self.record.campaign.counts.into()),
            devices: devices
                .map(|(device, answer)| DeviceView {
                    device: &device.device.id,
                    provider: device.provider,
                    certainty: answer.certainty,
                    status: answer.status,
                    reason: answer.reason.map(Reason::explain),
                })
                .collect(),
        }
    }

    /// The answer about the device that tells most about the user.
    fn of_user(&self, answers: &[Answer]) -> Answer {
        let is_removed = |answer: &Answer| answer.reason == Some(Reason::DeviceRemoved);
        if !answers.is_empty() && answers.iter().all(is_removed) {
            return derived(Reason::AllDevicesRemoved);
        }
        let place = |answer: &&Answer| match (answer.status, answer.reason) {
            (Some(Status::Accepted), _) => 0,
            (_, Some(Reason::NotReachedYet)) => 1,
            (_, Some(Reason::NotRecorded)) => 2,
            (_, Some(Reason::ChangedSince)) => 3,
            (_, Some(Reason::CampaignCancelled)) => 4,
            (Some(_), _) => 5,
            (None, _) => 6,
        };
        if let Some(answer) = answers.iter().min_by_key(place) {
            return *answer;
        }
        let parts = self.record.campaign.parts.iter();
        let reaches: Vec<_> = parts.map(|part| self.reach(part, "")).collect();
        if reaches.contains(&Reach::NotYet) {
            return recorded(Reason::NotReachedYet);
        }
        if reaches.contains(&Reach::Never) {
            return recorded(Reason::CampaignCancelled);
        }
        // Old devices and those of an erased user leave no trace, so there may have been one.
        unknown(Reason::NoDevice)
    }

    fn of_device(&self, device: &WhyDevice) -> Answer {
        let campaign = &self.record.campaign;
        let parts = &campaign.parts;
        let Some(begin) = parts.iter().map(|part| part.starts_at).min() else {
            return derived(Reason::ProviderNotConfigured);
        };
        let removed_at = device.device.removed.as_ref().map(|(at, _)| *at);
        // Then it can have been in another part when that was sent.
        let has_changed = device.changed_at > begin && device.changed_at > device.created_at;
        let cursor = self.cursor_device(device);
        let part = parts.iter().find(|part| is_of(part, device));
        let has_passed = |part: &CampaignPartRecord| self.reach(part, cursor) == Reach::Passed;
        let Some(part) = part else {
            return match removed_at {
                _ if has_changed => unknown(Reason::ChangedSince),
                Some(at) if at > begin => unknown(Reason::ChangedSince),
                Some(_) => derived(Reason::DeviceRemoved),
                None => derived(Reason::ProviderNotConfigured),
            };
        };
        match self.reach(part, cursor) {
            _ if has_changed && parts.iter().any(has_passed) => {
                return unknown(Reason::ChangedSince);
            }
            Reach::NotYet if removed_at.is_some() => return derived(Reason::DeviceRemoved),
            Reach::NotYet => return recorded(Reason::NotReachedYet),
            Reach::Never => return recorded(Reason::CampaignCancelled),
            Reach::Passed => {}
        }
        let ended_at = match &part.reason {
            Some(StoredReason::Known(Reason::CampaignCancelled)) => campaign.finished_at,
            _ if part.state == PartState::Done => Some(part.due_at),
            _ => None,
        };
        if ended_at.is_some_and(|ended_at| device.created_at > ended_at) {
            return derived(Reason::RegisteredLater);
        }
        if device.created_at > part.starts_at {
            return unknown(Reason::ChangedSince);
        }
        match removed_at {
            Some(at) if at > part.starts_at => return unknown(Reason::ChangedSince),
            Some(_) => return derived(Reason::DeviceRemoved),
            None => {}
        }
        if let Err(answer) = self.check_audience(part, device, ended_at) {
            return answer;
        }
        self.ask_rules(part, device)
    }

    /// Fails with the answer when the device was not in the audience, or when that is not known.
    fn check_audience(
        &self,
        part: &CampaignPartRecord,
        device: &WhyDevice,
        ended_at: Option<Millis>,
    ) -> Result<(), Answer> {
        match &self.record.campaign.audience {
            Audience::Everyone => Ok(()),
            Audience::Topic(_) => {
                let subscriptions = self.record.subscriptions.iter();
                let mut of_it = subscriptions
                    .filter(|record| {
                        let device = Some(&*device.device.id);
                        record.device.is_none() || record.device.as_deref() == device
                    })
                    .peekable();
                if of_it.peek().is_none() {
                    // The end of a subscription leaves no trace.
                    return Err(unknown(Reason::NotRecorded));
                }
                if of_it.all(|record| record.created_at > part.starts_at) {
                    return Err(unknown(Reason::ChangedSince));
                }
                Ok(())
            }
            Audience::Filter(filter) => {
                let is_registered_since = device.device.registered_at > part.starts_at;
                if is_registered_since && filter.uses_activity() {
                    return Err(unknown(Reason::ChangedSince));
                }
                // The time of the last registration matters, so the end can differ from the start.
                let was_in = matches(filter, device, part.starts_at);
                let is_in = ended_at.map_or(was_in, |at| matches(filter, device, at));
                match (was_in, is_in) {
                    (true, true) => Ok(()),
                    (false, false) => Err(derived(Reason::NotInAudience)),
                    _ => Err(unknown(Reason::NotRecorded)),
                }
            }
        }
    }

    /// Asks the rules of sending, at the time when the part started.
    fn ask_rules(&self, part: &CampaignPartRecord, device: &WhyDevice) -> Answer {
        let campaign = &self.record.campaign;
        let at = part.starts_at;
        let preference = campaign.category.as_ref().and_then(|category| {
            let (_, changed_at) = self.user_row?.preferences.get(category)?;
            Some(*changed_at)
        });
        if preference.is_some_and(|changed_at| changed_at > at) {
            return unknown(Reason::ChangedSince);
        }
        let mut providers = self.providers.iter();
        if !providers.any(|provider| provider.kind() == device.provider) {
            // It had credentials when the campaign began.
            return unknown(Reason::NotRecorded);
        }
        let batch = BatchContent {
            app: campaign.app.clone(),
            content: self.record.content.clone().unwrap_or_default(),
            category: campaign.category.clone(),
            urgency: campaign.urgency,
            replace_id: None,
            lifetime: campaign.lifetime,
        };
        let place = InCampaign {
            id: campaign.id,
            part: part.number,
            batch: 0,
        };
        let recipient = Recipient {
            user: self.user.into(),
            device: Some(device.device.id.clone()),
        };
        let message = batch.message(MessageId::first_at(at), place, at, Vec::new());
        let mut decided = Vec::new();
        Look::new(&message, Some(self.providers), self.rules, false).decide(
            &recipient,
            &mut vec![device.device.clone()],
            self.user_row,
            &UserCounters::new(),
            &[],
            at,
            |_, _, _| TargetState::default(),
            &mut decided,
        );
        match decided.first().map(|decided| decided.verdict) {
            Some(Verdict::End { end, reason }) => Answer {
                certainty: Certainty::Derived,
                status: Some(end.into()),
                reason: Some(reason),
            },
            // Limits count what the user got at that time.
            Some(Verdict::Send)
                if self.all_were_accepted() && !self.rules.needs(&message).counters =>
            {
                Answer {
                    certainty: Certainty::Derived,
                    status: Some(Status::Accepted),
                    reason: None,
                }
            }
            _ => unknown(Reason::NotRecorded),
        }
    }

    fn all_were_accepted(&self) -> bool {
        let campaign = &self.record.campaign;
        let counts = campaign.counts;
        campaign.status == CampaignStatus::Finished
            && counts.failed + counts.stopped == 0
            && counts.accepted >= counts.devices
    }

    /// The place of a device in the order of the audience. That of a topic is by subscriptions, and the
    /// one of a whole user has no device.
    fn cursor_device<'b>(&self, device: &'b WhyDevice) -> &'b str {
        let subscriptions = &self.record.subscriptions;
        if subscriptions.iter().any(|record| record.device.is_none()) {
            return "";
        }
        &device.device.id
    }

    fn reach(&self, part: &CampaignPartRecord, device: &str) -> Reach {
        let cursor = part
            .cursor_user
            .as_deref()
            .zip(part.cursor_device.as_deref());
        if cursor.is_some_and(|cursor| (self.user, device) <= cursor) {
            return Reach::Passed;
        }
        match (part.state, &part.reason) {
            (PartState::Done, Some(StoredReason::Known(Reason::CampaignCancelled))) => Reach::Never,
            (PartState::Done, _) => Reach::Passed,
            (PartState::Active | PartState::Paused, _) => Reach::NotYet,
        }
    }
}

fn is_of(part: &CampaignPartRecord, device: &WhyDevice) -> bool {
    let zone = device.device.time_zone.as_deref();
    let zones = part.zones.as_ref();
    part.provider == device.provider && zones.is_none_or(|zones| zones.matches(zone))
}

fn matches(filter: &Filter, device: &WhyDevice, at: Millis) -> bool {
    let facts = FilterDevice {
        platform: device.device.platform,
        language: device.device.language.as_deref(),
        app_version: device.app_version.as_deref(),
        version_number: device.version_number,
        registered_at: device.device.registered_at,
        attributes: device.attributes.as_ref(),
    };
    filter.matches(&facts, at)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use serde_json::{Value, json};

    use super::*;
    use crate::{
        audience::Zones,
        message::Content,
        model::Urgency,
        providers::{Providers, testing::FakeProvider},
        store::{CampaignCounts, CampaignRecord, SubscriptionRecord},
        story::Story,
        testing::{APP, apns, device, fcm},
    };

    const START: Millis = 1_798_538_400_000;
    const END: Millis = START + 5_000;

    /// A finished campaign to everyone, whose 10 devices all got it, and `ann` with one of them.
    fn record() -> CampaignWhyRecord {
        CampaignWhyRecord {
            campaign: CampaignRecord {
                id: CampaignId::first_at(START),
                app: APP.into(),
                name: None,
                audience: Audience::Everyone,
                has_content: false,
                category: Some("news".into()),
                urgency: Urgency::Normal,
                speed: None,
                lifetime: 3_600_000,
                status: CampaignStatus::Finished,
                started_at: Some(START),
                finished_at: Some(END + 1_000),
                story: Story::default(),
                parts: vec![part()],
                counts: CampaignCounts {
                    scanned: 10,
                    devices: 10,
                    accepted: 10,
                    ..CampaignCounts::default()
                },
                reasons: BTreeMap::new(),
            },
            content: None,
            devices: vec![phone()],
            subscriptions: Vec::new(),
        }
    }

    /// One that has passed its whole audience.
    fn part() -> CampaignPartRecord {
        CampaignPartRecord {
            number: 0,
            provider: ProviderKind::Apns,
            zones: None,
            starts_at: START,
            due_at: END,
            state: PartState::Done,
            reason: None,
            cursor_user: None,
            cursor_device: None,
            batches: 1,
            scanned: 10,
            devices: 10,
        }
    }

    /// One that has come to this user.
    fn part_at(user: &str) -> CampaignPartRecord {
        CampaignPartRecord {
            state: PartState::Active,
            cursor_user: Some(user.into()),
            cursor_device: Some("phone".into()),
            ..part()
        }
    }

    fn phone() -> WhyDevice {
        phone_since(START - 60_000)
    }

    fn phone_since(created_at: Millis) -> WhyDevice {
        let mut device = device("ann", "phone", apns("aa11"));
        device.registered_at = created_at;
        WhyDevice {
            device,
            provider: ProviderKind::Apns,
            app_version: None,
            version_number: None,
            attributes: None,
            created_at,
            changed_at: created_at,
        }
    }

    fn removed_at(at: Millis) -> WhyDevice {
        let mut phone = phone();
        phone.device.address = None;
        phone.device.removed = Some((at, Reason::DeviceGone.into()));
        phone
    }

    fn subscribed(device: Option<&str>, created_at: Millis) -> SubscriptionRecord {
        SubscriptionRecord {
            topic: "sale".into(),
            device: device.map(Into::into),
            created_at,
        }
    }

    fn filter(filter: Value) -> Audience {
        Audience::Filter(Box::new(Filter::parse(&filter).unwrap()))
    }

    fn explain_with(
        record: &CampaignWhyRecord,
        rules: &AppRules,
        user_row: Option<&UserRow>,
    ) -> Value {
        let fake: Arc<dyn Provider> = Arc::new(FakeProvider::new(APP, ProviderKind::Apns));
        let providers = Providers::fake(APP, vec![fake]);
        let why = CampaignWhy {
            record,
            user: "ann",
            user_row,
            rules,
            providers: providers.enabled(&APP.into()),
        };
        json!(why.explain())
    }

    /// `[certainty, status, code]`
    fn short(answer: &Value) -> Value {
        json!([
            answer["certainty"],
            answer["status"],
            answer["reason"]["code"]
        ])
    }

    fn answer(record: &CampaignWhyRecord) -> Value {
        short(&explain_with(record, &AppRules::default(), None))
    }

    #[test]
    fn a_user_whom_the_campaign_did_not_reach_is_recorded() {
        let mut record = record();
        record.campaign.status = CampaignStatus::Running;
        let not_yet = json!(["recorded", null, "not_reached_yet"]);
        record.campaign.parts = vec![part_at("aaa")];
        assert_eq!(answer(&record), not_yet);
        // Nobody knows whether the device is in the audience when its turn comes.
        record.campaign.audience = filter(json!({ "platform": ["android"] }));
        assert_eq!(answer(&record), not_yet);
        record.devices.clear();
        assert_eq!(answer(&record), not_yet);

        let mut record = self::record();
        record.campaign.status = CampaignStatus::Cancelled;
        record.campaign.parts = vec![CampaignPartRecord {
            state: PartState::Done,
            reason: Some(Reason::CampaignCancelled.into()),
            ..part_at("aaa")
        }];
        let cancelled = json!(["recorded", null, "campaign_cancelled"]);
        assert_eq!(answer(&record), cancelled);
        record.devices.clear();
        assert_eq!(answer(&record), cancelled);
    }

    /// A part that ended before the request to cancel the campaign has passed all users.
    #[test]
    fn a_later_cancel_changes_nothing_for_a_part_that_was_done() {
        let mut record = record();
        record.campaign.status = CampaignStatus::Cancelled;
        assert_eq!(answer(&record), json!(["unknown", null, "not_recorded"]));
    }

    #[test]
    fn facts_from_before_the_start_give_an_answer() {
        let mut record = record();
        assert_eq!(answer(&record), json!(["derived", "accepted", null]));
        record.campaign.counts.failed = 1;
        assert_eq!(answer(&record), json!(["unknown", null, "not_recorded"]));

        record.devices = vec![phone_since(END + 1)];
        let later = json!(["derived", null, "registered_later"]);
        assert_eq!(answer(&record), later);
        record.devices = vec![removed_at(START - 1)];
        let removed = json!(["derived", null, "all_devices_removed"]);
        assert_eq!(answer(&record), removed);

        record.devices = vec![phone()];
        record.campaign.audience = filter(json!({ "platform": ["android"] }));
        let not_in_audience = json!(["derived", null, "not_in_audience"]);
        assert_eq!(answer(&record), not_in_audience);

        record.campaign.audience = Audience::Everyone;
        record.devices[0].provider = ProviderKind::Fcm;
        record.devices[0].device.address = Some(fcm("f1"));
        let not_configured = json!(["derived", null, "provider_not_configured"]);
        assert_eq!(answer(&record), not_configured);
    }

    #[test]
    fn a_change_after_the_start_makes_the_answer_unknown() {
        let changed = json!(["unknown", null, "changed_since"]);
        let mut record = record();
        for phone in [
            phone_since(START + 1),
            removed_at(START + 1),
            WhyDevice {
                changed_at: START + 1,
                ..phone()
            },
        ] {
            record.devices = vec![phone];
            assert_eq!(answer(&record), changed);
        }
    }

    /// The device was in Tokyo when its part was sent, and is in Berlin now, where it is still early.
    #[test]
    fn a_device_that_moved_between_parts_may_have_the_message_already() {
        let part_of = |zone: &str, part| CampaignPartRecord {
            zones: Some(Zones {
                names: vec![Some(zone.into())],
            }),
            ..part
        };
        let berlin = CampaignPartRecord {
            starts_at: START + 28_800_000,
            state: PartState::Active,
            ..part()
        };
        let mut record = record();
        record.campaign.status = CampaignStatus::Running;
        record.campaign.parts = vec![
            part_of("Asia/Tokyo", part()),
            part_of("Europe/Berlin", berlin),
        ];
        record.devices[0].device.time_zone = Some("Europe/Berlin".into());
        let not_yet = json!(["recorded", null, "not_reached_yet"]);
        assert_eq!(answer(&record), not_yet);
        record.devices[0].changed_at = START + 1;
        assert_eq!(answer(&record), json!(["unknown", null, "changed_since"]));
    }

    #[test]
    fn a_topic_tells_only_who_is_subscribed_now() {
        let mut record = record();
        record.campaign.audience = Audience::Topic("sale".into());
        // Perhaps the user was subscribed at that time.
        assert_eq!(answer(&record), json!(["unknown", null, "not_recorded"]));
        record.subscriptions = vec![subscribed(Some("tablet"), START - 1)];
        assert_eq!(answer(&record), json!(["unknown", null, "not_recorded"]));
        record.subscriptions = vec![subscribed(None, START + 1)];
        assert_eq!(answer(&record), json!(["unknown", null, "changed_since"]));
        record
            .subscriptions
            .push(subscribed(Some("phone"), START - 1));
        assert_eq!(answer(&record), json!(["derived", "accepted", null]));
    }

    #[test]
    fn a_filter_by_activity_depends_on_the_time() {
        let day = 86_400_000;
        let mut record = record();
        record.campaign.audience = filter(json!({ "inactive_for_days": 7 }));
        record.devices[0].device.registered_at = START - 6 * day;
        let not_in_audience = json!(["derived", null, "not_in_audience"]);
        assert_eq!(answer(&record), not_in_audience);
        // The time came while the campaign ran.
        record.devices[0].device.registered_at = START - 7 * day + 1_000;
        assert_eq!(answer(&record), json!(["unknown", null, "not_recorded"]));
        // The app was opened since, and nothing tells when it was before.
        record.devices[0].device.registered_at = START + 1;
        assert_eq!(answer(&record), json!(["unknown", null, "changed_since"]));
    }

    #[test]
    fn a_user_without_devices_is_not_known() {
        let mut record = record();
        record.devices.clear();
        assert_eq!(answer(&record), json!(["unknown", null, "no_device"]));
    }

    #[test]
    fn a_preference_from_after_the_start_does_not_count() {
        let row = UserRow {
            app: APP.into(),
            user: "ann".into(),
            preferences: BTreeMap::from([("news".into(), (false, START + 1))]),
            online: None,
            status_at: None,
            online_until: None,
            clears: Vec::new(),
        };
        let answer = explain_with(&record(), &AppRules::default(), Some(&row));
        assert_eq!(short(&answer), json!(["unknown", null, "changed_since"]));
    }

    #[test]
    fn the_device_that_tells_most_answers_for_the_user() {
        let mut record = record();
        let tablet = WhyDevice {
            changed_at: START + 1,
            ..phone()
        };
        record.devices.push(tablet);
        let answer = explain_with(&record, &AppRules::default(), None);
        assert_eq!(short(&answer), json!(["derived", "accepted", null]));
        let devices = answer["devices"].as_array().unwrap();
        let expected = json!(["unknown", null, "changed_since"]);
        assert_eq!(short(&devices[1]), expected);
        assert_eq!(answer["counts"]["accepted"], 10);
        assert_eq!(answer["counts"]["delivered"], Value::Null);
    }

    #[test]
    fn content_only_matters_while_it_is_there() {
        let mut record = record();
        record.campaign.status = CampaignStatus::Running;
        record.content = Some(Content {
            title: Some("Sale".into()),
            ..Content::default()
        });
        assert_eq!(answer(&record), json!(["unknown", null, "not_recorded"]));
    }
}
