//! Postponed campaign batches for users whose quiet hours end later (Phase 3D).
//!
//! Instead of inserting one `waiting` row per recipient when a campaign batch hits quiet hours,
//! recipients whose quiet hours end at the exact same millisecond are grouped into a single new
//! `open_messages` batch (`lane = 2`, `lease = NULL`, `due_at = until`) inside the same `record`
//! transaction that marks their positions as `done` in the original batch.

use std::{collections::BTreeMap, sync::Arc};

use crate::{
    message::{Message, Recipient},
    model::Millis,
    reason::Reason,
};

/// One delayed campaign batch row to insert into `open_messages` in the same `record` transaction
/// that marks the postponed recipients' positions as `done` in `source`.
#[derive(Clone)]
pub struct PostponedBatch {
    /// Original campaign batch message whose recipients are postponed.
    pub source: Arc<Message>,
    /// Exact millisecond when quiet hours end for this group of recipients.
    pub due_at: Millis,
    /// Why these recipients were postponed (e.g. `Reason::QuietHours`).
    pub reason: Reason,
    /// Postponed `["user", "device"]` pairs due at `due_at`.
    pub recipients: Vec<Recipient>,
}

/// Collects whole-user waits from one campaign batch, grouping them by exact `(until, reason)`.
#[derive(Default)]
pub struct Postponed {
    by_until: BTreeMap<(Millis, Reason), Vec<Recipient>>,
}

impl Postponed {
    pub fn add(&mut self, recipient: Recipient, until: Millis, reason: Reason) {
        self.by_until
            .entry((until, reason))
            .or_default()
            .push(recipient);
    }

    pub fn is_empty(&self) -> bool {
        self.by_until.is_empty()
    }

    /// Number of postponed recipients collected across all wake-up times.
    pub fn recipients(&self) -> usize {
        self.by_until.values().map(Vec::len).sum()
    }

    /// Converts the collected waits into one [`PostponedBatch`] per distinct `(until, reason)`.
    pub fn into_batches(self, source: &Arc<Message>) -> Vec<PostponedBatch> {
        self.by_until
            .into_iter()
            .map(|((due_at, reason), recipients)| PostponedBatch {
                source: Arc::clone(source),
                due_at,
                reason,
                recipients,
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        campaigns::{BatchContent, Part},
        message::{Content, InCampaign},
        model::{
            AppName, CampaignId, CampaignStatus, Lane, MessageId, ProviderKind, Status, Urgency,
            now,
        },
        store::{
            Audience, FeedBatch, FeedPart, NewCampaign, Partial, Results, testing::TestDatabase,
        },
        testing::{APP, ended, user_device},
    };

    #[test]
    fn groups_campaign_recipients_into_one_batch_per_distinct_wake_time() {
        let mut source = crate::testing::message([
            user_device("u1", "d1"),
            user_device("u2", "d1"),
            user_device("u3", "d1"),
            user_device("u4", "d1"),
            user_device("u5", "d1"),
            user_device("u6", "d1"),
            user_device("u7", "d1"),
            user_device("u8", "d1"),
        ]);
        source.lane = Lane::Campaign;
        source.campaign = Some(InCampaign {
            id: CampaignId::new(),
            part: 0,
            batch: 0,
        });
        let source = Arc::new(source);

        // 8 recipients across 6 distinct time-zone morning timestamps -> exactly 6 batches.
        let base = 1_798_538_400_000;
        let mut postponed = Postponed::default();
        for (index, hour_offset) in [0, 1, 2, 3, 4, 5, 1, 3].into_iter().enumerate() {
            let until = base + hour_offset * 3_600_000;
            postponed.add(source.recipients[index].clone(), until, Reason::QuietHours);
        }
        assert_eq!(postponed.recipients(), 8);
        let batches = postponed.into_batches(&source);
        assert_eq!(batches.len(), 6);
        assert_eq!(batches[0].recipients, [user_device("u1", "d1")]);
        assert_eq!(
            batches[1].recipients,
            [user_device("u2", "d1"), user_device("u7", "d1")]
        );
        assert_eq!(
            batches[3].recipients,
            [user_device("u4", "d1"), user_device("u8", "d1")]
        );
        assert!(batches.iter().all(|b| b.reason == Reason::QuietHours));
    }

    #[tokio::test]
    async fn postponed_batches_keep_campaign_running_and_support_erasure() {
        let database = TestDatabase::new();
        let store = database.open().await;
        let app = AppName::from(APP);
        let start = now();
        let campaign_id = CampaignId::new();

        // Create a campaign with one part that will finish feeding after 1 batch of 6 users.
        store
            .create_campaign(
                NewCampaign {
                    id: campaign_id,
                    app: app.clone(),
                    name: Some("night-sale".into()),
                    audience: Audience::Everyone,
                    content: Content {
                        title: Some("Sale".into()),
                        ..Content::default()
                    },
                    category: Some("news".into()),
                    urgency: Urgency::Normal,
                    options: None,
                    replace_id: None,
                    speed: None,
                    lifetime: 24 * 3_600_000,
                    parts: vec![Part {
                        number: 0,
                        provider: ProviderKind::Apns,
                        zones: None,
                        starts_at: start,
                        due_at: start,
                    }],
                },
                None,
                start,
            )
            .await
            .unwrap();

        let recipients: Vec<Recipient> = (0..6)
            .map(|i| user_device(&format!("u{i}"), "phone"))
            .collect();
        let batch_content = BatchContent {
            app: app.clone(),
            content: Content {
                title: Some("Sale".into()),
                ..Content::default()
            },
            category: Some("news".into()),
            urgency: Urgency::Normal,
            replace_id: None,
            lifetime: 24 * 3_600_000,
        };
        let original = Arc::new(batch_content.message(
            MessageId::new(),
            InCampaign {
                id: campaign_id,
                part: 0,
                batch: 0,
            },
            start,
            recipients.clone(),
        ));
        store
            .feed_part(FeedPart {
                campaign_id,
                app: app.clone(),
                name: Some("night-sale".into()),
                campaign_status: CampaignStatus::Scheduled,
                part: 0,
                old_cursor: None,
                new_cursor: None, // part is now Done
                next_due: start,
                part_reason: None,
                scanned: 6,
                devices: 6,
                batches: vec![FeedBatch {
                    message: Arc::clone(&original),
                    waits_reason: None,
                }],
                node: store.lease().node(),
            })
            .await
            .unwrap();

        // u0 sent immediately; u1..u5 postponed across 3 distinct wake-up times.
        // Put wake times in the past or near future so we can test erasure before taking them.
        let future = start + 3_600_000;
        let wake_now = start - 1_000;
        let mut postponed = Postponed::default();
        postponed.add(recipients[1].clone(), wake_now, Reason::QuietHours);
        postponed.add(recipients[2].clone(), wake_now, Reason::QuietHours);
        postponed.add(recipients[3].clone(), future, Reason::QuietHours);
        postponed.add(recipients[4].clone(), future, Reason::QuietHours);
        postponed.add(
            recipients[5].clone(),
            future + 3_600_000,
            Reason::QuietHours,
        );

        store
            .record_now(Results {
                partial: vec![Partial {
                    message: Arc::clone(&original),
                    deliveries: vec![ended("u0", "phone", Status::Accepted, None)],
                    were_waiting: false,
                    gives_up_lease: true,
                }],
                postponed: postponed.into_batches(&original),
                ..Results::default()
            })
            .await
            .unwrap();

        // Campaign must STILL be Running because 3 postponed batches remain open.
        let record = store.campaign(&app, campaign_id).await.unwrap().unwrap();
        assert_eq!(record.status, CampaignStatus::Running);
        assert_eq!(record.counts.accepted, 1);

        // Erase postponed user `u5` (the sole recipient in the third postponed batch) and `u3`.
        store.erase(&app, "u5").await.unwrap();
        store.erase(&app, "u3").await.unwrap();
        let guard = store
            .take_chore(crate::store::Chore::Erase)
            .await
            .unwrap()
            .expect("erase chore exists");
        let mut pass = store.begin_erasures(&guard).await.unwrap().unwrap();
        while let Some(next) = store.erase_step(pass).await.unwrap().next {
            pass = next;
        }

        // The two erased users are counted as `user_erased`; campaign is still Running for u1, u2, u4.
        let record = store.campaign(&app, campaign_id).await.unwrap().unwrap();
        assert_eq!(record.status, CampaignStatus::Running);
        assert_eq!(record.reasons.get("user_erased").copied(), Some(2));

        // Taking due campaign batches returns the `wake_now` batch (u1 and u2).
        let due = store.take_messages_now(Lane::Campaign, 10).await.unwrap();
        assert_eq!(due.len(), 1);
        assert_eq!(
            due[0].recipients,
            [recipients[1].clone(), recipients[2].clone()]
        );
        assert_eq!(due[0].campaign.map(|c| c.id), Some(campaign_id));
    }
}
