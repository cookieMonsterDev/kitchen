//! Campaigns as the API shows them.

use std::collections::BTreeMap;

use jiff::Timestamp;
use serde::Serialize;

use crate::{
    model::{CampaignId, CampaignStatus, MessageId, Millis, ProviderKind, timestamp},
    reason::{Explanation, StoredReason},
    store::{CampaignCounts, CampaignPartRecord, CampaignRecord, PartState},
    story::EntryView,
};

/// `delivered` and `opened` are `null` because only reports of the apps tell them. 0 would be a guess.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct CampaignCountsView {
    scanned: u64,
    devices: u64,
    accepted: u64,
    failed: u64,
    stopped: u64,
    delivered: Option<u64>,
    opened: Option<u64>,
}

impl From<CampaignCounts> for CampaignCountsView {
    fn from(counts: CampaignCounts) -> Self {
        Self {
            scanned: counts.scanned,
            devices: counts.devices,
            accepted: counts.accepted,
            failed: counts.failed,
            stopped: counts.stopped,
            delivered: counts.delivered,
            opened: counts.opened,
        }
    }
}

/// One provider/moment part of a campaign.
#[derive(Debug, Serialize)]
pub struct CampaignPartView<'a> {
    pub provider: ProviderKind,
    pub starts_at: Timestamp,
    pub state: &'static str,
    pub reason: Option<Explanation<'a>>,
}

impl<'a> CampaignPartView<'a> {
    pub fn from_record(part: &'a CampaignPartRecord) -> Self {
        Self {
            provider: part.provider,
            starts_at: timestamp(part.starts_at),
            state: part_state_name(part.state),
            reason: part.reason.as_ref().map(StoredReason::explain),
        }
    }
}

/// Full campaign view returned by `GET /campaigns/{id}`, `GET /campaigns`, and
/// `POST /campaigns/{id}/{pause,resume,cancel}`.
#[derive(Debug, Serialize)]
pub struct CampaignView<'a> {
    pub id: CampaignId,
    pub name: Option<&'a str>,
    pub status: CampaignStatus,
    pub story: Vec<EntryView<'a>>,
    pub counts: CampaignCountsView,
    pub reasons: BTreeMap<&'a str, u64>,
    pub per_minute: u64,
    pub parts: Vec<CampaignPartView<'a>>,
    pub started_at: Option<Timestamp>,
    pub finished_at: Option<Timestamp>,
}

impl<'a> CampaignView<'a> {
    pub fn new(record: &'a CampaignRecord, now: Millis) -> Self {
        Self {
            id: record.id,
            name: record.name.as_deref(),
            status: record.status,
            story: record.story.of_message(MessageId(record.id.0)),
            counts: record.counts.into(),
            reasons: record
                .reasons
                .iter()
                .map(|(code, &count)| (&**code, count))
                .collect(),
            per_minute: per_minute(record.counts, record.started_at, record.finished_at, now),
            parts: record
                .parts
                .iter()
                .map(CampaignPartView::from_record)
                .collect(),
            started_at: record.started_at.map(timestamp),
            finished_at: record.finished_at.map(timestamp),
        }
    }
}

pub const fn part_state_name(state: PartState) -> &'static str {
    match state {
        PartState::Active => "active",
        PartState::Paused => "paused",
        PartState::Done => "done",
    }
}

/// Average processed deliveries per minute since `started_at`.
/// Returns `0` when the campaign has not started or has processed no deliveries yet.
pub fn per_minute(
    counts: CampaignCounts,
    started_at: Option<Millis>,
    finished_at: Option<Millis>,
    now: Millis,
) -> u64 {
    let Some(started_at) = started_at else {
        return 0;
    };
    let processed = counts
        .accepted
        .saturating_add(counts.failed)
        .saturating_add(counts.stopped);
    if processed == 0 {
        return 0;
    }
    let end = finished_at.unwrap_or(now);
    let elapsed_ms = end.saturating_sub(started_at).max(1_000) as u128;
    ((u128::from(processed) * 60_000) / elapsed_ms) as u64
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::{model::Urgency, reason::Reason, store::Audience, story::Story};

    #[test]
    fn calculates_per_minute_and_serializes_unknown_tracking_as_null() {
        let started = 1_798_538_400_000;
        let counts = CampaignCounts {
            scanned: 1_200,
            devices: 1_000,
            accepted: 950,
            failed: 30,
            stopped: 20,
            delivered: None,
            opened: None,
        };
        // 1,000 processed in 30 s = 2,000/min.
        assert_eq!(
            per_minute(counts, Some(started), None, started + 30_000),
            2_000
        );
        assert_eq!(per_minute(counts, None, None, started + 30_000), 0);
        assert_eq!(
            per_minute(
                CampaignCounts::default(),
                Some(started),
                None,
                started + 30_000
            ),
            0
        );

        let record = CampaignRecord {
            id: CampaignId::first_at(started),
            app: "shop".into(),
            name: Some("Launch".into()),
            audience: Audience::Everyone,
            has_content: true,
            category: Some("news".into()),
            urgency: Urgency::Normal,
            speed: Some(200_000),
            lifetime: 3_600_000,
            status: CampaignStatus::Running,
            started_at: Some(started),
            finished_at: None,
            story: Story::default(),
            parts: vec![CampaignPartRecord {
                number: 0,
                provider: ProviderKind::Apns,
                zones: None,
                starts_at: started,
                due_at: started,
                state: PartState::Active,
                reason: Some(Reason::CampaignSpeed.into()),
                cursor_user: None,
                cursor_device: None,
                batches: 1,
                scanned: 1_200,
                devices: 1_000,
            }],
            counts,
            reasons: BTreeMap::from([(Box::from("device_gone"), 30)]),
        };
        let view = json!(CampaignView::new(&record, started + 30_000));
        assert_eq!(view["name"], "Launch");
        assert_eq!(view["status"], "running");
        assert_eq!(view["counts"]["accepted"], 950);
        assert_eq!(view["counts"]["delivered"], Value::Null);
        assert_eq!(view["counts"]["opened"], Value::Null);
        assert_eq!(view["per_minute"], 2_000);
        assert_eq!(view["reasons"], json!({ "device_gone": 30 }));
        assert_eq!(view["parts"][0]["provider"], "apns");
        assert_eq!(view["parts"][0]["state"], "active");
        assert_eq!(view["parts"][0]["reason"]["code"], "campaign_speed");
    }
}
