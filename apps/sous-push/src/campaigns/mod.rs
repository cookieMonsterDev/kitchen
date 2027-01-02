//! Campaign engine, local-time moments, progress and "why not".

pub mod feeder;
pub mod moments;
pub mod postponed;
pub mod progress;
pub mod view;
pub mod why;

use std::num::NonZeroU32;

use crate::{
    audience::Zones,
    config::App,
    message::{Content, InCampaign, Message, Options, Positions, Recipient},
    model::{AppName, Lane, MessageId, Millis, ProviderKind, ReplaceId, Urgency},
    story::Story,
};

/// Google asks to spread a 1 million device Firebase campaign over 5 minutes (200,000/min).
pub const DEFAULT_FCM_SPEED: u32 = 200_000;

/// Maximum recipients packed into one campaign batch (`open_messages` row), unless a single user
/// owns more devices than this (a user is never split across two batches).
pub const MAX_BATCH_RECIPIENTS: usize = 1_000;

/// Minimal campaign schedule input needed to compute campaign parts.
pub struct CampaignSchedule<'a> {
    pub send_at: Option<Millis>,
    pub send_at_local: Option<&'a str>,
}

/// What all batches of a campaign have in common. The feeder and the preview make their messages with
/// it, so the same rules get the same facts.
#[derive(Clone, Debug)]
pub struct BatchContent {
    pub app: AppName,
    pub content: Content,
    pub category: Option<Box<str>>,
    pub urgency: Urgency,
    pub replace_id: Option<ReplaceId>,
    /// From the start of a part.
    pub lifetime: Millis,
}

impl BatchContent {
    /// The batch `place` of a part that starts at `starts_at`.
    pub fn message(
        &self,
        id: MessageId,
        place: InCampaign,
        starts_at: Millis,
        recipients: Vec<Recipient>,
    ) -> Message {
        Message {
            id,
            app: self.app.clone(),
            lane: Lane::Campaign,
            urgency: self.urgency,
            category: self.category.clone(),
            replace_id: self.replace_id,
            expires_at: starts_at.saturating_add(self.lifetime),
            recipients,
            content: self.content.clone(),
            is_partial: false,
            story: Story::default(),
            traceparent: None,
            campaign: Some(place),
            options: Some(Box::new(Options {
                // The lifetime counts from the start of the part, and not from that of the batch.
                // Without one, each batch gets its one try whenever its turn comes.
                send_at: (self.lifetime > 0).then_some(starts_at),
                part: Some(place.part),
                batch: Some(place.batch),
                ..Options::default()
            })),
            done: Positions::default(),
        }
    }
}

/// One provider and local-time slice of a campaign (`campaign_parts` row).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Part {
    pub number: u16,
    pub provider: ProviderKind,
    pub zones: Option<Zones>,
    pub starts_at: Millis,
    pub due_at: Millis,
}

/// Effective devices-per-minute limit for one provider part of a campaign.
///
/// Precedence: explicit campaign `speed`, then app config `[<app>.campaigns].speed`, then
/// [`DEFAULT_FCM_SPEED`] for FCM, and unlimited (`None`) for all other providers.
pub fn effective_speed(
    campaign_speed: Option<u32>,
    app: Option<&App>,
    provider: ProviderKind,
) -> Option<u32> {
    campaign_speed
        .or_else(|| app.and_then(|app| app.campaigns.speed).map(NonZeroU32::get))
        .or_else(|| (provider == ProviderKind::Fcm).then_some(DEFAULT_FCM_SPEED))
}

/// Builds the parts of a campaign: one for each configured provider of `app` and each local-time
/// moment (or a single moment when `send_at_local` is not set).
pub fn parts_of(campaign: &CampaignSchedule<'_>, app: &App, now: Millis) -> Vec<Part> {
    let providers = configured_providers(app);
    let moments: Vec<(Millis, Option<Zones>)> = match campaign.send_at_local {
        Some(local) => moments::moments(local, &app.time_zone, now)
            .into_iter()
            .map(|(at, zones)| (at, Some(zones)))
            .collect(),
        None => vec![(campaign.send_at.unwrap_or(now), None)],
    };
    let mut parts = Vec::with_capacity(providers.len() * moments.len());
    let mut number: u16 = 0;
    for (starts_at, zones) in moments {
        for &provider in &providers {
            parts.push(Part {
                number,
                provider,
                zones: zones.clone(),
                starts_at,
                due_at: starts_at,
            });
            number = number.saturating_add(1);
        }
    }
    parts
}

/// Splits an ordered page of recipients into batches of at most `max_batch` entries, never
/// splitting a single user's devices across two batches.
pub fn split_batches(recipients: Vec<Recipient>, max_batch: usize) -> Vec<Vec<Recipient>> {
    if recipients.is_empty() {
        return Vec::new();
    }
    let limit = max_batch.max(1);
    let mut batches = Vec::new();
    let mut current = Vec::new();
    let mut iter = recipients.into_iter().peekable();
    while let Some(first) = iter.next() {
        let mut group = vec![first];
        while let Some(next) = iter.peek() {
            if next.user == group[0].user {
                group.push(iter.next().expect("peeked"));
            } else {
                break;
            }
        }
        if !current.is_empty() && current.len() + group.len() > limit {
            batches.push(std::mem::take(&mut current));
        }
        current.extend(group);
    }
    if !current.is_empty() {
        batches.push(current);
    }
    batches
}

/// Compresses a list of recipient positions into the stored `open_messages.done` format
/// (`"0-255,300,"`). Returns an empty string when `positions` is empty.
pub fn compact_positions(mut positions: Vec<u16>) -> String {
    if positions.is_empty() {
        return String::new();
    }
    positions.sort_unstable();
    positions.dedup();
    let mut ranges = Vec::new();
    let mut start = positions[0];
    let mut end = start;
    for &pos in &positions[1..] {
        if pos == end.saturating_add(1) {
            end = pos;
        } else {
            ranges.push(start..=end);
            start = pos;
            end = pos;
        }
    }
    ranges.push(start..=end);
    Positions(ranges).format()
}

fn configured_providers(app: &App) -> Vec<ProviderKind> {
    let mut providers = Vec::new();
    if app.apns.is_some() {
        providers.push(ProviderKind::Apns);
    }
    if app.fcm.is_some() {
        providers.push(ProviderKind::Fcm);
    }
    if app.web_push.is_some() {
        providers.push(ProviderKind::WebPush);
    }
    if app.hms.is_some() {
        providers.push(ProviderKind::Hms);
    }
    if app.harmonyos.is_some() {
        providers.push(ProviderKind::Harmonyos);
    }
    if app.ubuntu_touch.is_some() {
        providers.push(ProviderKind::UbuntuTouch);
    }
    if app.wns.is_some() {
        providers.push(ProviderKind::Wns);
    }
    if app.direct.is_some() {
        providers.push(ProviderKind::Socket);
    }
    providers
}

#[cfg(test)]
mod tests {
    use super::*;

    fn recipient(user: &str, device: &str) -> Recipient {
        Recipient {
            user: user.into(),
            device: Some(device.into()),
        }
    }

    #[test]
    fn effective_speed_applies_precedence_and_fcm_default() {
        let mut app = App::for_tests("shop");
        // No campaign override, no app override: FCM defaults to 200,000, others unlimited.
        assert_eq!(
            effective_speed(None, Some(&app), ProviderKind::Fcm),
            Some(DEFAULT_FCM_SPEED)
        );
        assert_eq!(effective_speed(None, Some(&app), ProviderKind::Apns), None);
        assert_eq!(
            effective_speed(None, Some(&app), ProviderKind::WebPush),
            None
        );

        // App config overrides default for every provider.
        app.campaigns.speed = NonZeroU32::new(50_000);
        assert_eq!(
            effective_speed(None, Some(&app), ProviderKind::Fcm),
            Some(50_000)
        );
        assert_eq!(
            effective_speed(None, Some(&app), ProviderKind::Apns),
            Some(50_000)
        );

        // Explicit campaign speed wins over app config and FCM default.
        assert_eq!(
            effective_speed(Some(600_000), Some(&app), ProviderKind::Fcm),
            Some(600_000)
        );
        assert_eq!(
            effective_speed(Some(10_000), Some(&app), ProviderKind::Apns),
            Some(10_000)
        );
    }

    #[test]
    fn split_batches_never_splits_a_user_across_batches() {
        // u1 has 2 devices, u2 has 3 devices, u3 has 2 devices; limit 4:
        // batch 1: u1 (2) — u2 (3) does not fit (2 + 3 > 4), so u2 starts batch 2.
        // batch 2: u2 (3) — u3 (2) does not fit (3 + 2 > 4), so u3 starts batch 3.
        let recipients = vec![
            recipient("u1", "d1"),
            recipient("u1", "d2"),
            recipient("u2", "d1"),
            recipient("u2", "d2"),
            recipient("u2", "d3"),
            recipient("u3", "d1"),
            recipient("u3", "d2"),
        ];
        let batches = split_batches(recipients, 4);
        assert_eq!(batches.len(), 3);
        assert_eq!(batches[0].len(), 2);
        assert_eq!(batches[1].len(), 3);
        assert_eq!(batches[2].len(), 2);
        assert!(batches[0].iter().all(|r| &*r.user == "u1"));
        assert!(batches[1].iter().all(|r| &*r.user == "u2"));
        assert!(batches[2].iter().all(|r| &*r.user == "u3"));

        // A single user with more devices than max_batch stays together in one batch.
        let huge_user: Vec<_> = (0..5)
            .map(|i| recipient("whale", &format!("d{i}")))
            .collect();
        let batches = split_batches(huge_user, 3);
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].len(), 5);
    }

    #[test]
    fn compact_positions_merges_adjacent_and_duplicate_indices() {
        assert_eq!(compact_positions(vec![]), "");
        assert_eq!(compact_positions(vec![7]), "7,");
        assert_eq!(
            compact_positions(vec![3, 1, 2, 0, 2, 5, 6, 9]),
            "0-3,5-6,9,"
        );
        let parsed = Positions::parse(Some("0-3,5-6,9,"));
        for pos in [0, 1, 2, 3, 5, 6, 9] {
            assert!(parsed.contains(pos));
        }
        for pos in [4, 7, 8, 10] {
            assert!(!parsed.contains(pos));
        }
    }

    #[test]
    fn parts_of_creates_one_part_per_configured_provider() {
        let app = App::for_tests("shop");
        let now = 1_798_538_400_000;
        let parts = parts_of(
            &CampaignSchedule {
                send_at: None,
                send_at_local: None,
            },
            &app,
            now,
        );
        // App::for_tests configures APNs, FCM and Web Push.
        assert_eq!(parts.len(), 3);
        assert_eq!(
            parts.iter().map(|p| p.provider).collect::<Vec<_>>(),
            [ProviderKind::Apns, ProviderKind::Fcm, ProviderKind::WebPush]
        );
        assert!(parts.iter().all(|p| p.starts_at == now && p.due_at == now));
    }
}
