//! Store-level tests for campaigns: lifecycle transitions, idempotency, cursor CAS races,
//! aggregated `campaign_counts`, `open_messages.done` takeover, lost-answer retries, completion
//! detection, and mid-campaign user erasure.

use std::sync::Arc;

use sqlx::Row;

use super::{TestDatabase, number};
use crate::{
    campaigns::{CampaignSchedule, Part, parts_of},
    config::App,
    message::{Content, InCampaign, Message, Options, Positions, Recipient},
    model::{
        AppName, CampaignId, CampaignStatus, Lane, MessageId, ProviderKind, Status, Urgency, now,
    },
    reason::Reason,
    store::{
        Audience, AudienceKey, CampaignChange, Cancelled, CreatedCampaign, FeedBatch, FeedOutcome,
        FeedPart, IdempotencyKey, NewCampaign, NewWait, PageOf, PartState, Partial, Registration,
        Results,
    },
    story::Story,
    testing::{APP, apns, ended, fcm},
};

fn new_campaign(id: CampaignId, parts: Vec<Part>) -> NewCampaign {
    NewCampaign {
        id,
        app: APP.into(),
        name: Some("spring-sale".into()),
        audience: Audience::Everyone,
        content: Content {
            title: Some("Sale".into()),
            text: Some("50% off".into()),
            ..Content::default()
        },
        category: Some("marketing".into()),
        urgency: Urgency::Normal,
        options: None,
        replace_id: None,
        speed: None,
        lifetime: 3_600_000,
        parts,
    }
}

fn reg(user: &str, device: &str, provider: ProviderKind, token: &str) -> Registration {
    let (platform, address) = match provider {
        ProviderKind::Apns => (crate::model::Platform::Ios, apns(token)),
        _ => (crate::model::Platform::Android, fcm(token)),
    };
    Registration {
        app: APP.into(),
        user: user.into(),
        device: device.into(),
        platform,
        address,
        language: None,
        time_zone: None,
        app_version: None,
        version_number: None,
        attributes: None,
        encryption: None,
        replaces: None,
        confirm_hash: None,
    }
}

fn campaign_batch_message(
    campaign_id: CampaignId,
    part: u16,
    batch: u32,
    recipients: Vec<Recipient>,
) -> Arc<Message> {
    let at = now();
    Arc::new(Message {
        id: MessageId::new(),
        app: APP.into(),
        lane: Lane::Campaign,
        urgency: Urgency::Normal,
        category: None,
        replace_id: None,
        expires_at: at + 3_600_000,
        recipients,
        content: Content {
            title: Some("Sale".into()),
            ..Content::default()
        },
        is_partial: false,
        story: Story::default(),
        traceparent: None,
        campaign: Some(InCampaign {
            id: campaign_id,
            part,
            batch,
        }),
        options: Some(Box::new(Options {
            part: Some(part),
            batch: Some(batch),
            ..Options::default()
        })),
        done: Positions::default(),
    })
}

/// Their types, in the order in which receivers get them. Checks that their times have the same order.
async fn event_types(database: &TestDatabase) -> Vec<String> {
    let mut conn = database.connect().await;
    let rows = sqlx::query("SELECT body FROM event_batches ORDER BY id")
        .fetch_all(&mut conn)
        .await
        .unwrap();
    let mut types = Vec::new();
    let mut times = Vec::<jiff::Timestamp>::new();
    for row in rows {
        let body: String = row.get(0);
        let value: serde_json::Value = serde_json::from_str(&body).unwrap();
        for event in value["data"]["events"].as_array().unwrap() {
            types.push(event["type"].as_str().unwrap().to_owned());
            times.push(event["timestamp"].as_str().unwrap().parse().unwrap());
        }
    }
    assert!(times.is_sorted(), "{types:?}: {times:?}");
    types
}

#[tokio::test]
async fn create_pause_resume_cancel_and_idempotency() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let app_name: AppName = APP.into();
    let app_cfg = App::for_tests(APP);
    let at = now();

    let id = CampaignId::new();
    let parts = parts_of(
        &CampaignSchedule {
            send_at: None,
            send_at_local: None,
        },
        &app_cfg,
        at,
    );
    let key = IdempotencyKey::new(&app_name, "cmp-1", "/campaigns", b"body-a");
    assert_eq!(
        store
            .create_campaign(new_campaign(id, parts.clone()), Some(key), at)
            .await
            .unwrap(),
        CreatedCampaign::Stored
    );
    // Same key & body -> Repeated with the original ID.
    assert_eq!(
        store
            .create_campaign(
                new_campaign(CampaignId::new(), parts.clone()),
                Some(key),
                at
            )
            .await
            .unwrap(),
        CreatedCampaign::Repeated(id)
    );
    // Same key & different body -> Conflict.
    let conflict_key = IdempotencyKey::new(&app_name, "cmp-1", "/campaigns", b"body-b");
    assert_eq!(
        store
            .create_campaign(
                new_campaign(CampaignId::new(), parts),
                Some(conflict_key),
                at
            )
            .await
            .unwrap(),
        CreatedCampaign::Conflict
    );

    let record = store.campaign(&app_name, id).await.unwrap().unwrap();
    assert_eq!(record.status, CampaignStatus::Running);
    assert_eq!(record.started_at, Some(at));
    assert!(record.has_content);
    assert_eq!(record.parts.len(), 3);

    // Pause transitions to Paused and pauses all active parts.
    let CampaignChange::Changed(paused) = store.pause_campaign(&app_name, id).await.unwrap() else {
        panic!("expected paused");
    };
    assert_eq!(paused.status, CampaignStatus::Paused);
    assert!(
        paused.parts.iter().all(
            |p| p.state == PartState::Paused && p.reason == Some(Reason::CampaignPaused.into())
        )
    );

    // Resume transitions back to Running and clears part reasons.
    let CampaignChange::Changed(resumed) = store.resume_campaign(&app_name, id).await.unwrap()
    else {
        panic!("expected resumed");
    };
    assert_eq!(resumed.status, CampaignStatus::Running);
    assert!(
        resumed
            .parts
            .iter()
            .all(|p| p.state == PartState::Active && p.reason.is_none())
    );

    // Insert an unleased open batch for this campaign and verify direct message cancel ignores it,
    // while `cancel_campaign` cancels it and records `campaign_cancelled`.
    let batch_msg = campaign_batch_message(
        id,
        0,
        0,
        vec![
            Recipient {
                user: "ann".into(),
                device: Some("d1".into()),
            },
            Recipient {
                user: "bob".into(),
                device: Some("d1".into()),
            },
        ],
    );
    let batch_id = batch_msg.id;
    let feed = FeedPart {
        campaign_id: id,
        app: app_name.clone(),
        name: Some("spring-sale".into()),
        campaign_status: CampaignStatus::Running,
        part: 0,
        old_cursor: None,
        new_cursor: None,
        next_due: at,
        part_reason: None,
        scanned: 2,
        devices: 2,
        batches: vec![FeedBatch {
            message: batch_msg,
            waits_reason: Some(Reason::ServerBusy),
        }],
        node: store.lease().node(),
    };
    assert_eq!(
        store.feed_part(feed).await.unwrap(),
        FeedOutcome::Fed { part_done: true }
    );
    assert_eq!(
        store.cancel(&app_name, batch_id).await.unwrap(),
        Cancelled::NotFound
    );

    let CampaignChange::Changed(cancelled) = store.cancel_campaign(&app_name, id).await.unwrap()
    else {
        panic!("expected cancelled");
    };
    assert_eq!(cancelled.status, CampaignStatus::Cancelled);
    assert!(!cancelled.has_content);
    assert_eq!(cancelled.counts.stopped, 2);
    assert_eq!(
        cancelled.reasons.get(Reason::CampaignCancelled.code()),
        Some(&2)
    );
    // Subsequent pause/resume/cancel returns AlreadyFinished.
    assert_eq!(
        store.pause_campaign(&app_name, id).await.unwrap(),
        CampaignChange::AlreadyFinished(CampaignStatus::Cancelled)
    );
    assert_eq!(
        store.cancel_campaign(&app_name, id).await.unwrap(),
        CampaignChange::AlreadyFinished(CampaignStatus::Cancelled)
    );

    let events = event_types(&database).await;
    assert_eq!(
        events,
        [
            "campaign.started",
            "campaign.paused",
            "campaign.resumed",
            "campaign.cancelled",
        ]
    );
}

#[tokio::test]
async fn a_pause_before_the_start_does_not_start_a_campaign() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let app: AppName = APP.into();
    let at = now();
    let id = CampaignId::new();
    let part = Part {
        number: 0,
        provider: ProviderKind::Apns,
        zones: None,
        starts_at: at + 3_600_000,
        due_at: at + 3_600_000,
    };
    let campaign = new_campaign(id, vec![part]);
    store.create_campaign(campaign, None, at).await.unwrap();
    store.pause_campaign(&app, id).await.unwrap();
    let CampaignChange::Changed(resumed) = store.resume_campaign(&app, id).await.unwrap() else {
        panic!("it has not ended");
    };
    assert_eq!(resumed.status, CampaignStatus::Scheduled);
    assert_eq!(resumed.started_at, None);
    assert_eq!(resumed.parts[0].starts_at, at + 3_600_000);
    assert_eq!(resumed.parts[0].reason, Some(Reason::Scheduled.into()));
    let before = ["campaign.paused", "campaign.resumed"];
    assert_eq!(event_types(&database).await, before);

    // Its first page starts it.
    let page = FeedPart {
        campaign_id: id,
        app: app.clone(),
        name: None,
        campaign_status: CampaignStatus::Scheduled,
        part: 0,
        old_cursor: None,
        new_cursor: Some(AudienceKey {
            user: "ann".into(),
            device: "phone".into(),
        }),
        next_due: at,
        part_reason: None,
        scanned: 1,
        devices: 1,
        batches: Vec::new(),
        node: store.lease().node(),
    };
    store.feed_part(page).await.unwrap();
    let started = store.campaign(&app, id).await.unwrap().unwrap();
    assert_eq!(started.status, CampaignStatus::Running);
    let after = ["campaign.paused", "campaign.resumed", "campaign.started"];
    assert_eq!(event_types(&database).await, after);
}

#[tokio::test]
async fn feed_part_cas_prevents_duplicate_pages_across_nodes() {
    let database = TestDatabase::new();
    let node1 = database.open().await;
    let node2 = database.open().await;
    let app_name: AppName = APP.into();
    let at = now();
    let id = CampaignId::new();
    // Create a Scheduled campaign (starts_at slightly in the future) to test Scheduled -> Running.
    let part = Part {
        number: 0,
        provider: ProviderKind::Apns,
        zones: None,
        starts_at: at + 50,
        due_at: at + 50,
    };
    assert_eq!(
        node1
            .create_campaign(new_campaign(id, vec![part]), None, at)
            .await
            .unwrap(),
        CreatedCampaign::Stored
    );
    assert_eq!(
        node1.campaign(&app_name, id).await.unwrap().unwrap().status,
        CampaignStatus::Scheduled
    );

    let make_feed = |node| FeedPart {
        campaign_id: id,
        app: app_name.clone(),
        name: Some("spring-sale".into()),
        campaign_status: CampaignStatus::Scheduled,
        part: 0,
        old_cursor: None,
        new_cursor: Some(AudienceKey {
            user: "u01".into(),
            device: "d1".into(),
        }),
        next_due: at + 100,
        part_reason: None,
        scanned: 1,
        devices: 1,
        batches: vec![FeedBatch {
            message: campaign_batch_message(
                id,
                0,
                0,
                vec![Recipient {
                    user: "u01".into(),
                    device: Some("d1".into()),
                }],
            ),
            waits_reason: None,
        }],
        node,
    };

    let first = node1
        .feed_part(make_feed(node1.lease().node()))
        .await
        .unwrap();
    let second = node2
        .feed_part(make_feed(node2.lease().node()))
        .await
        .unwrap();
    assert_eq!(first, FeedOutcome::Fed { part_done: false });
    assert_eq!(second, FeedOutcome::LostRace);

    let record = node1.campaign(&app_name, id).await.unwrap().unwrap();
    assert_eq!(record.status, CampaignStatus::Running);
    assert!(record.started_at.is_some());
    assert_eq!(record.parts[0].batches, 1);
    assert_eq!(event_types(&database).await, ["campaign.started"]);
}

#[tokio::test]
async fn campaign_record_writes_counts_and_done_without_deliveries_or_messages() {
    let database = TestDatabase::new();
    let node1 = database.open().await;
    let node2 = database.open().await;
    let app_name: AppName = APP.into();
    let at = now();
    let id = CampaignId::new();
    let part = Part {
        number: 0,
        provider: ProviderKind::Apns,
        zones: None,
        starts_at: at,
        due_at: at,
    };
    node1
        .create_campaign(new_campaign(id, vec![part]), None, at)
        .await
        .unwrap();

    let recipients: Vec<Recipient> = (0..4)
        .map(|i| Recipient {
            user: format!("u{i}").into(),
            device: Some("phone".into()),
        })
        .collect();
    let batch = campaign_batch_message(id, 0, 0, recipients);
    node1
        .feed_part(FeedPart {
            campaign_id: id,
            app: app_name.clone(),
            name: Some("spring-sale".into()),
            campaign_status: CampaignStatus::Running,
            part: 0,
            old_cursor: None,
            new_cursor: None,
            next_due: at,
            part_reason: None,
            scanned: 4,
            devices: 4,
            batches: vec![FeedBatch {
                message: Arc::clone(&batch),
                waits_reason: None,
            }],
            node: node1.lease().node(),
        })
        .await
        .unwrap();

    // Record partial results for positions 0 (accepted) and 1 (failed), plus a wait for pos 2.
    // Also simulate a lost commit answer to verify zero double-counting on retry!
    node1.lose_answer();
    let results = Results {
        partial: vec![Partial {
            message: Arc::clone(&batch),
            deliveries: vec![
                ended("u0", "phone", Status::Accepted, None),
                ended("u1", "phone", Status::Failed, Some(Reason::DeviceGone)),
            ],
            were_waiting: false,
            gives_up_lease: false,
        }],
        waits: vec![NewWait {
            message: Arc::clone(&batch),
            user: "u2".into(),
            device: "phone".into(),
            provider: Some(ProviderKind::Apns),
            due_at: at,
            reason: Reason::ProviderUnavailable,
            tries: 1,
            story: Story::default(),
            was_waiting: false,
        }],
        ..Results::default()
    };
    assert!(node1.record_now(results).await.unwrap().lost.is_empty());

    // Zero rows in `deliveries` and `messages`.
    let mut conn = database.connect().await;
    assert_eq!(
        number(&mut conn, "SELECT count(*) FROM deliveries").await,
        0
    );
    assert_eq!(number(&mut conn, "SELECT count(*) FROM messages").await, 0);

    // Release batch on node1 (crash/restart takeover) and claim on node2.
    node1
        .release_now(
            crate::store::Held {
                messages: vec![batch.id],
                waits: vec![],
            },
            Reason::NodeStopped,
        )
        .await
        .unwrap();
    let taken = node2.take_messages_now(Lane::Campaign, 10).await.unwrap();
    assert_eq!(taken.len(), 1);
    let taken = Arc::new(taken.into_iter().next().unwrap());
    assert_eq!(taken.campaign.map(|c| c.id), Some(id));
    assert!(taken.done.contains(0));
    assert!(taken.done.contains(1));
    assert!(taken.done.contains(2));
    assert!(!taken.done.contains(3));

    // Finish position 3 on node2.
    let finish_pos3 = Results {
        partial: vec![Partial {
            message: Arc::clone(&taken),
            deliveries: vec![ended("u3", "phone", Status::Accepted, None)],
            were_waiting: false,
            gives_up_lease: true,
        }],
        ..Results::default()
    };
    node2.record_now(finish_pos3).await.unwrap();
    // Waiting row for pos 2 still keeps batch and campaign alive.
    assert_eq!(
        node2.campaign(&app_name, id).await.unwrap().unwrap().status,
        CampaignStatus::Running
    );

    // Take and finish the waiting row for pos 2.
    let waits = node2.take_waiting_now(Lane::Campaign, 10).await.unwrap();
    assert_eq!(waits.len(), 1);
    let wait = waits.into_iter().next().unwrap();
    assert_eq!(wait.message.campaign.map(|c| c.id), Some(id));
    let finish_wait = Results {
        partial: vec![Partial {
            message: wait.message,
            deliveries: vec![ended("u2", "phone", Status::Accepted, None)],
            were_waiting: true,
            gives_up_lease: false,
        }],
        ..Results::default()
    };
    node2.record_now(finish_wait).await.unwrap();

    // Batch is deleted, campaign is Finished, content is cleared, counts match 4 total, 0 deliveries.
    assert_eq!(
        number(&mut conn, "SELECT count(*) FROM open_messages").await,
        0
    );
    assert_eq!(
        number(&mut conn, "SELECT count(*) FROM deliveries").await,
        0
    );
    assert_eq!(number(&mut conn, "SELECT count(*) FROM messages").await, 0);
    let record = node2.campaign(&app_name, id).await.unwrap().unwrap();
    assert_eq!(record.status, CampaignStatus::Finished);
    assert!(!record.has_content);
    assert!(record.finished_at.is_some());
    assert_eq!(record.counts.accepted, 3);
    assert_eq!(record.counts.failed, 1);
    assert_eq!(record.counts.stopped, 0);
    assert_eq!(record.reasons.get(Reason::DeviceGone.code()), Some(&1));
    assert_eq!(
        event_types(&database).await,
        ["campaign.started", "campaign.finished"]
    );
}

#[tokio::test]
async fn erasure_in_campaign_batch_preserves_indices_and_counts_unsent_only() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let app_name: AppName = APP.into();
    let at = now();
    let id = CampaignId::new();

    store
        .register(vec![
            reg("ann", "d1", ProviderKind::Apns, "t1"),
            reg("ann", "d2", ProviderKind::Apns, "t2"),
            reg("bob", "d1", ProviderKind::Apns, "t3"),
            reg("cat", "d1", ProviderKind::Apns, "t4"),
        ])
        .await
        .unwrap();

    let page = store
        .page(
            &PageOf {
                app: &app_name,
                audience: &Audience::Everyone,
                provider: Some(ProviderKind::Apns),
                zones: None,
            },
            None,
        )
        .await
        .unwrap();
    assert_eq!(page.recipients.len(), 4);

    let part = Part {
        number: 0,
        provider: ProviderKind::Apns,
        zones: None,
        starts_at: at,
        due_at: at,
    };
    store
        .create_campaign(new_campaign(id, vec![part]), None, at)
        .await
        .unwrap();

    let batch = campaign_batch_message(id, 0, 0, page.recipients);
    store
        .feed_part(FeedPart {
            campaign_id: id,
            app: app_name.clone(),
            name: Some("spring-sale".into()),
            campaign_status: CampaignStatus::Running,
            part: 0,
            old_cursor: None,
            new_cursor: None,
            next_due: at,
            part_reason: None,
            scanned: 4,
            devices: 4,
            batches: vec![FeedBatch {
                message: Arc::clone(&batch),
                waits_reason: None,
            }],
            node: store.lease().node(),
        })
        .await
        .unwrap();

    // Mark pos 0 (ann/d1) as accepted, and pos 2 (bob/d1) as waiting. Leave pos 1 (ann/d2) and
    // pos 3 (cat/d1) unsent, then release the batch so erasure can rewrite it.
    store
        .record_now(Results {
            partial: vec![Partial {
                message: Arc::clone(&batch),
                deliveries: vec![ended("ann", "d1", Status::Accepted, None)],
                were_waiting: false,
                gives_up_lease: false,
            }],
            waits: vec![NewWait {
                message: Arc::clone(&batch),
                user: "bob".into(),
                device: "d1".into(),
                provider: Some(ProviderKind::Apns),
                due_at: at + 60_000,
                reason: Reason::ProviderUnavailable,
                tries: 1,
                story: Story::default(),
                was_waiting: false,
            }],
            ..Results::default()
        })
        .await
        .unwrap();
    store
        .release_now(
            crate::store::Held {
                messages: vec![batch.id],
                waits: vec![],
            },
            Reason::ServerRestarted,
        )
        .await
        .unwrap();

    // Erase ann and bob, then run the erasure chore to completion.
    store.erase(&app_name, "ann").await.unwrap();
    store.erase(&app_name, "bob").await.unwrap();
    let guard = store
        .take_chore(crate::store::Chore::Erase)
        .await
        .unwrap()
        .unwrap();
    let mut pass = store.begin_erasures(&guard).await.unwrap();
    while let Some(current) = pass {
        let step = store.erase_step(current).await.unwrap();
        pass = step.next;
    }

    // Verify slots 0, 1, 2 were replaced with ["",""] while slot 3 (cat/d1) kept its index!
    let taken = store.take_messages_now(Lane::Campaign, 10).await.unwrap();
    assert_eq!(taken.len(), 1);
    let taken = Arc::new(taken.into_iter().next().unwrap());
    assert_eq!(taken.recipients.len(), 4);
    for idx in [0, 1, 2] {
        assert_eq!(&*taken.recipients[idx].user, "");
        assert_eq!(taken.recipients[idx].device.as_deref(), Some(""));
        assert!(taken.done.contains(idx as u16));
    }
    assert_eq!(&*taken.recipients[3].user, "cat");
    assert!(!taken.done.contains(3));

    // Counts: ann/d1 = 1 accepted; ann/d2 (unsent) + bob/d1 (waiting) = 2 user_erased.
    let record = store.campaign(&app_name, id).await.unwrap().unwrap();
    assert_eq!(record.counts.accepted, 1);
    assert_eq!(record.counts.stopped, 2);
    assert_eq!(record.reasons.get(Reason::UserErased.code()), Some(&2));

    // Finish slot 3 -> batch closes and campaign finishes with 2 accepted + 2 user_erased = 4!
    store
        .record_now(Results {
            partial: vec![Partial {
                message: taken,
                deliveries: vec![ended("cat", "d1", Status::Accepted, None)],
                were_waiting: false,
                gives_up_lease: true,
            }],
            ..Results::default()
        })
        .await
        .unwrap();
    let final_record = store.campaign(&app_name, id).await.unwrap().unwrap();
    assert_eq!(final_record.status, CampaignStatus::Finished);
    assert_eq!(final_record.counts.accepted, 2);
    assert_eq!(final_record.counts.stopped, 2);
}
