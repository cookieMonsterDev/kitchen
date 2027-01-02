//! End-to-end campaign engine tests over a real `Store` (SQLite or PostgreSQL) with in-memory
//! simulated providers (`Network` + `FakeProvider`):
//! - Multi-node campaign with mid-campaign node death (zero drops, bounded repeats from open
//!   batches only, counts sum to audience, zero `deliveries`/`messages` rows).
//! - Down/throttled provider pauses ONLY its own part while other providers finish.
//! - Urgent and direct messages pass a running campaign without delay.
//! - Rate limiting (`speed`), pause/resume, cancel, and mid-campaign user erasure.

use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
    time::{Duration, Instant},
};

use sqlx::{AssertSqlSafe, Executor, Row};
use tokio::{
    sync::Notify,
    task::JoinHandle,
    time::{sleep, timeout},
};

use super::network::Network;
use crate::{
    campaigns::{CampaignSchedule, Part, feeder::Feeder, parts_of},
    config::{App, Apps, Config},
    dispatch::{Dispatcher, Parts},
    message::Content,
    model::{AppName, CampaignId, CampaignStatus, ProviderKind, Urgency, now},
    outage::OutageLog,
    providers::{Provider, Providers, testing::FakeProvider},
    rules::Rules,
    shutdown::Shutdown,
    store::{
        Audience, CampaignChange, CampaignRecord, Chore, CreatedCampaign, NewCampaign, NewMessage,
        Page, PartState, Store, testing::TestDatabase,
    },
    telemetry::Metrics,
    testing::{APP, message, urgent_message, user},
    webhooks::{EventBuilder, EventReceiver, handoff},
};

/// Large enough to span multiple 5,000-row audience pages and 1,000-recipient campaign batches
/// while staying fast in debug builds.
const MULTI_NODE_RECIPIENTS: u32 = 20_000;

struct CampaignNode {
    store: Store,
    dispatcher: Arc<Dispatcher<Store>>,
    shutdown: Shutdown,
    dispatch_task: JoinHandle<()>,
    feeder_task: JoinHandle<()>,
    _events: EventReceiver,
}

impl CampaignNode {
    async fn start(database: &TestDatabase, network: &Network, apps: Apps) -> Self {
        let store = database.open().await;
        let providers: Vec<Arc<dyn Provider>> = vec![
            Arc::new(FakeProvider::new(APP, ProviderKind::Apns)),
            Arc::new(FakeProvider::new(APP, ProviderKind::Fcm)),
        ];
        let providers = Arc::new(Providers::fake(APP, providers));
        let config = Config::for_tests("/unused".as_ref());
        let events = EventBuilder::new(&config.apps, &config.webhooks);
        let (event_sender, event_receiver) = handoff();
        let outages = Arc::new(OutageLog::new("the database"));
        let dispatcher = Dispatcher::new(Parts {
            records: store.clone(),
            providers,
            rules: Arc::new(Rules::default()),
            connect: network.connect(),
            events,
            event_sender,
            chores: Arc::new(Notify::new()),
            metrics: Metrics::default(),
            database_outages: Arc::clone(&outages),
        });
        let feeder = Feeder::new(
            store.clone(),
            Arc::clone(&dispatcher),
            apps,
            dispatcher.campaigns_notify(),
            outages,
        );
        let shutdown = Shutdown::default();
        let dispatch_task = tokio::spawn({
            let (d, s) = (Arc::clone(&dispatcher), shutdown.clone());
            async move { d.run(s).await }
        });
        let feeder_task = tokio::spawn({
            let s = shutdown.clone();
            async move { feeder.run(s).await }
        });
        Self {
            store,
            dispatcher,
            shutdown,
            dispatch_task,
            feeder_task,
            _events: event_receiver,
        }
    }

    async fn stop(self) {
        self.shutdown.stop.cancel();
        let _ = self.feeder_task.await;
        let _ = self.dispatch_task.await;
        let _ = self.store.leave().await;
        self.store.close().await;
    }

    /// Abruptly kills the node without releasing its leases (simulates SIGKILL / power loss).
    fn crash(self) -> i64 {
        let id = self.store.lease().node();
        self.feeder_task.abort();
        self.dispatch_task.abort();
        id
    }
}

fn test_apps() -> Apps {
    let mut app = App::for_tests(APP);
    // Keep only APNs and FCM (the two FakeProviders wired in CampaignNode).
    app.web_push = None;
    BTreeMap::from([(AppName::from(APP), Arc::new(app))])
}

/// Bulk-inserts `count` devices for `provider` (1 = APNs, 2 = FCM) with address `prefix` + index.
async fn bulk_insert_devices(
    database: &TestDatabase,
    provider: ProviderKind,
    prefix: &str,
    count: u32,
    hash_offset: u32,
) {
    let (platform, provider_num, details) = match provider {
        ProviderKind::Apns => (1, 1, r#"{"environment":"production"}"#),
        ProviderKind::Fcm => (3, 2, r#"{"kind":"token"}"#),
        other => panic!("unsupported test provider {other:?}"),
    };
    let is_pg = std::env::var("TEST_DATABASE_URL").is_ok();
    let sql = if is_pg {
        format!(
            "WITH n(i) AS (SELECT generate_series(1, {count})) \
             INSERT INTO devices (app, user_id, device_id, platform, provider, address, \
             address_hash, details, created_at, registered_at, changed_at) \
             SELECT '{APP}', '{prefix}-u' || lpad(i::text, 6, '0'), 'phone', {platform}, \
             {provider_num}, '{prefix}-tok-' || i, \
             decode(lpad(to_hex(i + {hash_offset}), 32, '0'), 'hex'), \
             '{details}'::jsonb, 1, 1, 1 FROM n"
        )
    } else {
        format!(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {count}) \
             INSERT INTO devices (app, user_id, device_id, platform, provider, address, \
             address_hash, details, created_at, registered_at, changed_at) \
             SELECT '{APP}', printf('{prefix}-u%06d', i), 'phone', {platform}, \
             {provider_num}, '{prefix}-tok-' || i, \
             unhex(printf('%032x', i + {hash_offset})), \
             '{details}', 1, 1, 1 FROM n"
        )
    };
    let mut conn = database.connect().await;
    conn.execute(AssertSqlSafe(sql)).await.unwrap();
}

fn build_campaign(
    id: CampaignId,
    apps: &Apps,
    speed: Option<u32>,
    providers: Option<&[ProviderKind]>,
) -> NewCampaign {
    let at = now();
    let parts = match providers {
        Some(list) => list
            .iter()
            .enumerate()
            .map(|(i, &provider)| Part {
                number: i as u16,
                provider,
                zones: None,
                starts_at: at,
                due_at: at,
            })
            .collect(),
        None => parts_of(
            &CampaignSchedule {
                send_at: None,
                send_at_local: None,
            },
            &apps[APP],
            at,
        ),
    };
    NewCampaign {
        id,
        app: APP.into(),
        name: Some("test-campaign".into()),
        audience: Audience::Everyone,
        content: Content {
            title: Some("Campaign".into()),
            text: Some("Hello everyone".into()),
            ..Content::default()
        },
        category: None,
        urgency: Urgency::Normal,
        options: None,
        replace_id: None,
        speed,
        lifetime: 3_600_000,
        parts,
    }
}

async fn wait_campaign(
    store: &Store,
    id: CampaignId,
    limit: Duration,
    mut pred: impl FnMut(&CampaignRecord) -> bool,
) -> CampaignRecord {
    let app = AppName::from(APP);
    timeout(limit, async {
        loop {
            if let Some(record) = store.campaign(&app, id).await.unwrap()
                && pred(&record)
            {
                return record;
            }
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("timed out waiting for campaign condition")
}

#[tokio::test]
async fn two_node_campaign_with_node_crash_delivers_all_without_drops() {
    let database = TestDatabase::new();
    let apps = test_apps();
    let network = Network::new(500, Duration::ZERO);

    let node1 = CampaignNode::start(&database, &network, apps.clone()).await;
    let node2 = CampaignNode::start(&database, &network, apps.clone()).await;

    bulk_insert_devices(
        &database,
        ProviderKind::Apns,
        "apns",
        MULTI_NODE_RECIPIENTS,
        0,
    )
    .await;

    let id = CampaignId::new();
    let campaign = build_campaign(id, &apps, None, Some(&[ProviderKind::Apns]));
    assert_eq!(
        node1
            .store
            .create_campaign(campaign, None, now())
            .await
            .unwrap(),
        CreatedCampaign::Stored
    );
    node1.dispatcher.wake_campaigns();
    node2.dispatcher.wake_campaigns();

    // Wait until some deliveries are sent, then abruptly crash node 1 mid-campaign.
    timeout(Duration::from_secs(15), async {
        while network.requests().len() < 1_000 {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("campaign started sending");

    let crashed_id = node1.crash();
    // Expire crashed node's lease so node 2 can immediately take over its open batches.
    let mut conn = database.connect().await;
    sqlx::query("UPDATE nodes SET lease_until = 1 WHERE id = $1")
        .bind(crashed_id)
        .execute(&mut conn)
        .await
        .unwrap();
    let _ = node2.store.take_over().await.unwrap();
    node2.dispatcher.wake();
    node2.dispatcher.wake_campaigns();

    let finished = wait_campaign(&node2.store, id, Duration::from_secs(30), |record| {
        record.status == CampaignStatus::Finished
    })
    .await;

    assert!(!finished.has_content, "content must be cleared on finish");
    assert_eq!(
        finished.counts.accepted + finished.counts.failed + finished.counts.stopped,
        u64::from(MULTI_NODE_RECIPIENTS),
        "counts must sum to audience: {:?}",
        finished.counts
    );

    // Every single device must have received at least one push (zero drops!).
    let mut seen: HashMap<String, usize> = HashMap::with_capacity(MULTI_NODE_RECIPIENTS as usize);
    for req in network.requests() {
        *seen.entry(req.address).or_default() += 1;
    }
    assert_eq!(
        seen.len(),
        MULTI_NODE_RECIPIENTS as usize,
        "every recipient must be reached without drops"
    );
    // Repeats are bounded to at most the batches that were open on node 1 at crash time.
    let repeats: usize = seen.values().map(|&count| count.saturating_sub(1)).sum();
    assert!(
        repeats <= 5_000,
        "unexpectedly many repeats after crash: {repeats}"
    );

    // Zero rows in `deliveries` and `messages`.
    let deliveries: i64 = sqlx::query("SELECT count(*) FROM deliveries")
        .fetch_one(&mut conn)
        .await
        .unwrap()
        .get(0);
    let messages: i64 = sqlx::query("SELECT count(*) FROM messages")
        .fetch_one(&mut conn)
        .await
        .unwrap()
        .get(0);
    assert_eq!(deliveries, 0);
    assert_eq!(messages, 0);

    node2.stop().await;
}

#[tokio::test]
async fn down_provider_stops_only_its_own_part_while_other_providers_finish() {
    let database = TestDatabase::new();
    let apps = test_apps();
    let network = Network::new(200, Duration::ZERO);
    // Close APNs completely before starting the campaign.
    network.close(ProviderKind::Apns);

    let node = CampaignNode::start(&database, &network, apps.clone()).await;
    bulk_insert_devices(&database, ProviderKind::Apns, "apns", 1_500, 0).await;
    bulk_insert_devices(&database, ProviderKind::Fcm, "fcm", 1_500, 100_000).await;

    let id = CampaignId::new();
    let campaign = build_campaign(
        id,
        &apps,
        Some(600_000),
        Some(&[ProviderKind::Apns, ProviderKind::Fcm]),
    );
    node.store
        .create_campaign(campaign, None, now())
        .await
        .unwrap();
    node.dispatcher.wake_campaigns();

    // FCM part MUST finish completely even while APNs is completely down!
    let partial = wait_campaign(&node.store, id, Duration::from_secs(15), |record| {
        let fcm_done = record
            .parts
            .iter()
            .any(|p| p.provider == ProviderKind::Fcm && p.state == PartState::Done);
        fcm_done && record.counts.accepted >= 1_500
    })
    .await;
    assert_eq!(partial.status, CampaignStatus::Running);
    let fcm_part = partial
        .parts
        .iter()
        .find(|p| p.provider == ProviderKind::Fcm)
        .unwrap();
    assert_eq!(fcm_part.state, PartState::Done);

    // Reopen APNs -> APNs part drains and the whole campaign finishes with 3,000 accepted.
    network.open(ProviderKind::Apns);
    node.dispatcher.wake();
    node.dispatcher.wake_campaigns();

    let finished = wait_campaign(&node.store, id, Duration::from_secs(20), |record| {
        record.status == CampaignStatus::Finished
    })
    .await;
    assert_eq!(finished.counts.accepted, 3_000);
    assert_eq!(finished.counts.failed, 0);

    node.stop().await;
}

/// A part can be held up for longer than its messages are worth sending.
#[tokio::test]
async fn a_batch_after_the_lifetime_expires() {
    let database = TestDatabase::new();
    let apps = test_apps();
    let network = Network::new(200, Duration::ZERO);
    let node = CampaignNode::start(&database, &network, apps.clone()).await;
    bulk_insert_devices(&database, ProviderKind::Apns, "apns", 10, 0).await;
    let providers = Some(&[ProviderKind::Apns][..]);
    let late = |lifetime| {
        let mut campaign = build_campaign(CampaignId::new(), &apps, None, providers);
        campaign.lifetime = lifetime;
        campaign.parts[0].starts_at -= 120_000;
        campaign
    };
    for (campaign, accepted) in [(late(60_000), 0), (late(3_600_000), 10), (late(0), 10)] {
        let (id, lifetime) = (campaign.id, campaign.lifetime);
        let created = node.store.create_campaign(campaign, None, now());
        created.await.unwrap();
        node.dispatcher.wake_campaigns();
        let ended = wait_campaign(&node.store, id, Duration::from_secs(15), |record| {
            record.status == CampaignStatus::Finished
        })
        .await;
        assert_eq!(ended.counts.accepted, accepted, "{lifetime} ms");
    }
    node.stop().await;
}

#[tokio::test]
async fn urgent_and_direct_messages_pass_running_campaign_without_delay() {
    let database = TestDatabase::new();
    let apps = test_apps();
    // Constrained concurrency & 20 ms latency so the 3,000-device campaign takes several seconds.
    let network = Network::new(40, Duration::from_millis(20));

    let node = CampaignNode::start(&database, &network, apps.clone()).await;
    bulk_insert_devices(&database, ProviderKind::Apns, "apns", 3_000, 0).await;

    let id = CampaignId::new();
    let campaign = build_campaign(id, &apps, None, Some(&[ProviderKind::Apns]));
    node.store
        .create_campaign(campaign, None, now())
        .await
        .unwrap();
    node.dispatcher.wake_campaigns();

    // Wait until the campaign is actively in flight on lane 2.
    timeout(Duration::from_secs(10), async {
        while network.requests().len() < 100 {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("campaign in flight");

    // Submit an urgent message and a direct message to the first campaign user.
    let target_user = "apns-u000001";
    let urgent_msg = urgent_message([user(target_user)]);
    let urgent_id = urgent_msg.id;
    let direct_msg = Arc::new(message([user(target_user)]));
    let direct_id = direct_msg.id;

    let submitted = Instant::now();
    for msg in [Arc::clone(&urgent_msg), Arc::clone(&direct_msg)] {
        let lane = msg.lane;
        let node_id = node.store.lease().node();
        let res = node
            .dispatcher
            .reserve(node_id, &AppName::from(APP), lane, 1, msg.memory())
            .expect("urgent/direct intake room stays available during campaign");
        node.store
            .accept_now(
                vec![NewMessage {
                    message: Arc::clone(&msg),
                    waits_for: None,
                }],
                None,
            )
            .await
            .unwrap();
        node.dispatcher.send(vec![msg], res);
    }

    // Both urgent and direct messages must finish promptly while the campaign is still running.
    let app = AppName::from(APP);
    let page = Page {
        limit: 1,
        after: None,
    };
    timeout(Duration::from_secs(2), async {
        loop {
            let u = node
                .store
                .message(&app, urgent_id, page.clone())
                .await
                .unwrap()
                .unwrap();
            let d = node
                .store
                .message(&app, direct_id, page.clone())
                .await
                .unwrap()
                .unwrap();
            if u.summary.finished_at.is_some() && d.summary.finished_at.is_some() {
                break;
            }
            sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("urgent and direct messages must pass a running campaign without delay");

    let elapsed = submitted.elapsed();
    assert!(
        elapsed < Duration::from_secs(2),
        "direct/urgent took too long: {elapsed:?}"
    );
    let during = node.store.campaign(&app, id).await.unwrap().unwrap();
    assert_eq!(
        during.status,
        CampaignStatus::Running,
        "direct/urgent finished before the campaign"
    );

    node.stop().await;
}

#[tokio::test]
async fn campaign_speed_pause_resume_cancel_and_erasure() {
    let database = TestDatabase::new();
    let apps = test_apps();
    let app = AppName::from(APP);
    let network = Network::new(500, Duration::ZERO);

    let node = CampaignNode::start(&database, &network, apps.clone()).await;
    // 6,000 devices = 2 pages (5,000 + 1,000).
    bulk_insert_devices(&database, ProviderKind::Apns, "apns", 6_000, 0).await;

    // 1. Speed test: 600,000 devices/min = 10,000/s -> 5,000 devices in page 1 delays page 2 by 500 ms.
    let speed_id = CampaignId::new();
    let started = Instant::now();
    let speed_campaign =
        build_campaign(speed_id, &apps, Some(600_000), Some(&[ProviderKind::Apns]));
    node.store
        .create_campaign(speed_campaign, None, now())
        .await
        .unwrap();
    node.dispatcher.wake_campaigns();

    let finished = wait_campaign(&node.store, speed_id, Duration::from_secs(15), |record| {
        record.status == CampaignStatus::Finished
    })
    .await;
    let elapsed = started.elapsed();
    assert_eq!(finished.counts.accepted, 6_000);
    assert!(
        elapsed >= Duration::from_millis(450),
        "speed limit should delay page 2 by ~500 ms, elapsed={elapsed:?}"
    );

    // 2. Pause, mid-campaign erasure, and resume test.
    let pause_id = CampaignId::new();
    let pause_campaign = build_campaign(pause_id, &apps, Some(60_000), Some(&[ProviderKind::Apns]));
    node.store
        .create_campaign(pause_campaign, None, now())
        .await
        .unwrap();
    // Pause immediately before the feeder advances past page 1.
    let CampaignChange::Changed(paused) = node.store.pause_campaign(&app, pause_id).await.unwrap()
    else {
        panic!("expected paused");
    };
    assert_eq!(paused.status, CampaignStatus::Paused);

    // Erase one user while paused and run the erasure chore.
    node.store.erase(&app, "apns-u000001").await.unwrap();
    let guard = node.store.take_chore(Chore::Erase).await.unwrap().unwrap();
    let mut pass = node.store.begin_erasures(&guard).await.unwrap();
    while let Some(current) = pass {
        let step = node.store.erase_step(current).await.unwrap();
        pass = step.next;
    }

    // The second page would come 5 s after the first, so there is time to cancel between them.
    let CampaignChange::Changed(resumed) =
        node.store.resume_campaign(&app, pause_id).await.unwrap()
    else {
        panic!("expected resumed");
    };
    assert_eq!(resumed.status, CampaignStatus::Running);
    node.dispatcher.wake_campaigns();

    // Wait until page 1 (5,000 devices) is fed, then cancel before page 2!
    let fed = wait_campaign(&node.store, pause_id, Duration::from_secs(10), |record| {
        record.counts.devices >= 5_000
    })
    .await;
    assert_eq!(fed.status, CampaignStatus::Running);

    let CampaignChange::Changed(cancelled) =
        node.store.cancel_campaign(&app, pause_id).await.unwrap()
    else {
        panic!("expected cancelled");
    };
    assert_eq!(cancelled.status, CampaignStatus::Cancelled);
    assert!(!cancelled.has_content);
    assert!(cancelled.parts.iter().all(|p| p.state == PartState::Done));

    node.stop().await;
}
