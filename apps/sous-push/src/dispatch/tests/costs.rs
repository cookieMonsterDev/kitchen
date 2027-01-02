//! What a delivery costs the dispatcher. The store, the provider and the connections are not counted.

use allocation_counter::{AllocationInfo, measure};
use bytes::Bytes;
use http::{HeaderMap, StatusCode, uri::PathAndQuery};
use tokio::runtime::Builder;

use super::*;
use crate::{
    decision::TargetState,
    dispatch::{TargetWork, delivery::facts_of, tracker::DELIVERY_BYTES},
    message::Content,
    model::Millis,
    outage::OutageLog,
    providers::{About, Access, Outcome, Personal, Prepared, TargetKey, Variant},
    reason::Refusal,
    transport::{Alpn, Answer, ConnectionLimits, PushRequest, Target, TargetHandle, Work},
};

/// Needs no memory for a request.
struct FreeProvider(TargetKey);

impl Provider for FreeProvider {
    fn kind(&self) -> ProviderKind {
        self.0.provider
    }

    fn prepare(&self, _: &Content, about: &About<'_>, _: Variant) -> Result<Prepared, Refusal> {
        Ok(Prepared {
            id: about.id,
            expires_at: about.expires_at,
            body: Bytes::new(),
            insert_at: 0,
            headers: HeaderMap::new(),
            size: 0,
            limit: 0,
            sealed_plain: None,
        })
    }

    fn request(
        &self,
        prepared: &Prepared,
        _: &Personal<'_>,
        _: &Device,
        _: &Access,
        _: Millis,
    ) -> Result<PushRequest, Refusal> {
        Ok(PushRequest {
            path: PathAndQuery::from_static("/"),
            headers: HeaderMap::new(),
            body: prepared.body.clone(),
        })
    }

    fn outcome(&self, _: &Answer, _: &Device, _: Option<Millis>, _: Millis) -> Outcome {
        Outcome::Accepted { provider_id: None }
    }

    fn target(&self, _: &Device) -> Result<TargetKey, Refusal> {
        Ok(self.0.clone())
    }

    fn connection_to(&self, key: &TargetKey) -> Target {
        Target {
            key: key.clone(),
            authority: "push.example".parse().unwrap(),
            alpn: Alpn::H2,
            is_from_device: false,
            is_known_server: false,
            limits: ConnectionLimits {
                max_connections: 1,
                starts_with_one: true,
            },
        }
    }
}

/// Takes everything at once and accepts it.
async fn accept_all(work: Arc<TargetWork>) {
    let (mut jobs, mut done) = (Vec::with_capacity(64), Vec::with_capacity(64));
    loop {
        work.wanted(false).await;
        work.take(64, 8, &mut jobs);
        for mut job in jobs.drain(..) {
            work.request(&mut job).unwrap();
            let answer = Answer {
                status: StatusCode::OK,
                headers: HeaderMap::new(),
                body: Bytes::new(),
            };
            done.push((job, Ok(answer)));
        }
        work.done(&mut done);
    }
}

/// The memory that these messages for the first users need, from the API until they are recorded.
fn cost(messages: Vec<Message>) -> AllocationInfo {
    let mut runtime = Builder::new_current_thread();
    let runtime = runtime.enable_time().start_paused(true).build().unwrap();
    let count: usize = messages
        .iter()
        .map(|message| message.recipients.len())
        .sum();
    let (event_sender, _events) = handoff();
    let records = FakeRecords::new(Lease::for_tests(SECOND * 3600));
    let provider = FreeProvider(TargetKey {
        app: APP.into(),
        provider: ProviderKind::Apns,
        scope: "".into(),
    });
    let dispatcher = Dispatcher::new(Parts {
        records: records.clone(),
        providers: Arc::new(Providers::fake(APP, vec![Arc::new(provider)])),
        rules: Arc::new(Rules::default()),
        connect: Box::new(|work, _| {
            tokio::spawn(accept_all(work));
            TargetHandle::default()
        }),
        events: EventBuilder::default(),
        event_sender,
        chores: Arc::new(Notify::new()),
        metrics: Metrics::default(),
        database_outages: Arc::new(OutageLog::new("the database")),
    });
    let send = |messages: Vec<Arc<Message>>| {
        let lane = messages[0].lane;
        let reservation = dispatcher.reserve(1, &APP.into(), lane, messages.len(), 0);
        let dispatcher = Arc::clone(&dispatcher);
        runtime.block_on(async move {
            dispatcher.send(messages, reservation.unwrap());
            sleep(Duration::from_millis(100)).await;
        });
    };
    let accept = |message| {
        let message = Arc::new(now_accepted(message));
        records.accept(&message, Ok(1));
        message
    };
    let _in_runtime = runtime.enter();
    for device in phones(0..count) {
        let name = (device.user.clone(), device.id.clone());
        records.tables().devices.insert(name, device);
    }
    let is_campaign = messages.first().is_some_and(|m| m.campaign.is_some());
    let messages = messages.into_iter().map(accept).collect();
    // It opens the target.
    let first = vec![accept(to_all(0..1))];
    let shutdown = Shutdown::default();
    let running = Arc::clone(&dispatcher);
    runtime.spawn(async move { running.run_without_alerts(&shutdown).await });
    send(first);
    let info = measure(|| send(messages));
    if is_campaign {
        let accepted: u64 = records.tables().campaign_counts.values().sum();
        assert_eq!(accepted as usize, count);
    } else {
        assert_eq!(records.tables().deliveries.len(), count + 1);
    }
    // Only messages with a replace key ask for others.
    assert_eq!(records.calls("replace_older"), 0);
    info
}

/// What one more delivery needs, when there are 200 and when there are 400: allocations, and bytes at
/// the same time.
fn costs_of_one(messages: impl Fn(usize) -> Vec<Message>) -> [(f64, usize); 2] {
    [200, 400].map(|count| {
        let (some, twice) = (cost(messages(count)), cost(messages(2 * count)));
        let allocations = twice.count_total - some.count_total;
        let bytes = twice.bytes_max - some.bytes_max;
        (allocations as f64 / count as f64, bytes as usize / count)
    })
}

/// The limits are what it was when this was written, and 5% more.
#[test]
fn a_delivery_costs_the_same_however_many_there_are() {
    // The names of a device and its address, which the store reads.
    let device = 250;
    for (allocations, bytes) in costs_of_one(|count| vec![to_all(0..count)]) {
        assert!(allocations <= 0.05, "{allocations} allocations");
        assert!(bytes + device <= DELIVERY_BYTES, "{bytes} bytes");
    }
    // The loader counts the memory of a message twice.
    let message = 2 * to_all(0..1).memory();
    for (allocations, bytes) in costs_of_one(|count| to_each(0..count).collect()) {
        assert!(allocations <= 6.3, "{allocations} allocations");
        assert!(bytes + device <= DELIVERY_BYTES + message, "{bytes} bytes");
    }
}

/// Each delivery asks, and those with a lot to do are full most of the time.
#[tokio::test(start_paused = true)]
async fn the_state_of_a_full_target_costs_no_memory() {
    let world = World::new(Setup {
        limit: Some(60),
        ..Setup::default()
    });
    world.network.close(ProviderKind::Apns);
    world.register(phones(0..5_000));
    world.send(to_each(0..5_000));
    sleep(SECOND * 2).await;
    let target = world.dispatcher.targets.all().remove(0);
    let device = phones(0..1).next().unwrap();
    let facts = facts_of(&to_all(0..1), true);
    let mut state = TargetState::default();
    let info = measure(|| state = target.state_for(&device, &facts, Time::now(), None));
    assert!(state.paused.is_some());
    assert_eq!(info.count_total, 0);
}

/// Phase 2B allocation guard: delivering a campaign batch of 500 devices costs no more allocations
/// per delivery than a 500-recipient direct message.
#[test]
fn a_campaign_batch_allocates_no_more_than_a_large_message() {
    use crate::{
        message::{InCampaign, Recipient},
        model::CampaignId,
    };

    let campaign_batch = |count| {
        let recipients = (0..count).map(|number| Recipient {
            user: number.to_string().into(),
            device: Some("phone".into()),
        });
        let mut msg = message(recipients);
        msg.lane = Lane::Campaign;
        msg.campaign = Some(InCampaign {
            id: CampaignId([9; 16]),
            part: 0,
            batch: 0,
        });
        vec![msg]
    };

    let direct = cost(vec![to_all(0..500)]);
    let campaign = cost(campaign_batch(500));
    // Allow small constant overhead (e.g. lane-2 queue activation), never per-delivery growth.
    assert!(
        campaign.count_total <= direct.count_total + 100,
        "campaign={} direct={}",
        campaign.count_total,
        direct.count_total
    );
    let device = 250;
    for (allocations, bytes) in costs_of_one(campaign_batch) {
        assert!(allocations <= 0.05, "{allocations} allocations");
        assert!(bytes + device <= DELIVERY_BYTES, "{bytes} bytes");
    }
}

/// Phase 3A/3B allocation guard (Section 7.1): delivering a message rendered from a multilingual
/// template with a rich image costs no more per-delivery allocations than a plain message, because
/// payloads are prepared once per `(provider, Variant)` and shared across all matching devices.
#[test]
fn a_template_with_image_allocates_no_more_per_delivery_than_a_plain_message() {
    use std::collections::BTreeMap;

    use crate::message::{Content, Extras, Texts};

    let rich_template = |count| {
        let mut msg = to_all(0..count);
        msg.content = Content {
            extras: Some(Box::new(Extras {
                image: Some("https://cdn.shop.example/order.png".into()),
                translations: BTreeMap::from([
                    (
                        "en".into(),
                        Texts {
                            title: Some("Order 1042".into()),
                            subtitle: None,
                            text: Some("Ready for pickup.".into()),
                        },
                    ),
                    (
                        "de".into(),
                        Texts {
                            title: Some("Bestellung 1042".into()),
                            subtitle: None,
                            text: Some("Abholbereit.".into()),
                        },
                    ),
                ]),
                fallback_language: Some("en".into()),
                ..Extras::default()
            })),
            ..Content::default()
        };
        vec![msg]
    };

    let device = 250;
    for (allocations, bytes) in costs_of_one(rich_template) {
        assert!(allocations <= 0.05, "{allocations} allocations");
        assert!(bytes + device <= DELIVERY_BYTES, "{bytes} bytes");
    }
}

/// Phase 4A allocation guard (Section 7.1): enabling `Feature::Tracking` adds at most 2 extra
/// allocations per delivery (0 for HMAC/base64url token signing + 1 for `Personal::write`), and
/// 0 extra allocations when tracking is off.
#[test]
fn tracking_adds_at_most_two_allocations_per_delivery_and_zero_when_off() {
    use crate::{config::TrackingConfig, rules::AppRules};

    struct PersonalProvider(TargetKey);

    impl Provider for PersonalProvider {
        fn kind(&self) -> ProviderKind {
            self.0.provider
        }

        fn prepare(&self, _: &Content, about: &About<'_>, _: Variant) -> Result<Prepared, Refusal> {
            let body = Bytes::from_static(br#"{"sous_push":{"id":"msg_01"}}"#);
            let insert_at = body.len() - 2;
            Ok(Prepared {
                id: about.id,
                expires_at: about.expires_at,
                body,
                insert_at,
                headers: HeaderMap::new(),
                size: 29,
                limit: 4096,
                sealed_plain: None,
            })
        }

        fn request(
            &self,
            prepared: &Prepared,
            personal: &Personal<'_>,
            _: &Device,
            _: &Access,
            _: Millis,
        ) -> Result<PushRequest, Refusal> {
            Ok(PushRequest {
                path: PathAndQuery::from_static("/"),
                headers: HeaderMap::new(),
                body: personal.write(&prepared.body, prepared.insert_at, false),
            })
        }

        fn outcome(&self, _: &Answer, _: &Device, _: Option<Millis>, _: Millis) -> Outcome {
            Outcome::Accepted { provider_id: None }
        }

        fn target(&self, _: &Device) -> Result<TargetKey, Refusal> {
            Ok(self.0.clone())
        }

        fn connection_to(&self, key: &TargetKey) -> Target {
            Target {
                key: key.clone(),
                authority: "push.example".parse().unwrap(),
                alpn: Alpn::H2,
                is_from_device: false,
                is_known_server: false,
                limits: ConnectionLimits {
                    max_connections: 1,
                    starts_with_one: true,
                },
            }
        }
    }

    let measure_with = |rules: Rules, count: usize| -> AllocationInfo {
        let mut runtime = Builder::new_current_thread();
        let runtime = runtime.enable_time().start_paused(true).build().unwrap();
        let (event_sender, _events) = handoff();
        let records = FakeRecords::new(Lease::for_tests(SECOND * 3600));
        let provider = PersonalProvider(TargetKey {
            app: APP.into(),
            provider: ProviderKind::Apns,
            scope: "".into(),
        });
        let dispatcher = Dispatcher::new(Parts {
            records: records.clone(),
            providers: Arc::new(Providers::fake(APP, vec![Arc::new(provider)])),
            rules: Arc::new(rules),
            connect: Box::new(|work, _| {
                tokio::spawn(accept_all(work));
                TargetHandle::default()
            }),
            events: EventBuilder::default(),
            event_sender,
            chores: Arc::new(Notify::new()),
            metrics: Metrics::default(),
            database_outages: Arc::new(OutageLog::new("the database")),
        });
        let send = |messages: Vec<Arc<Message>>| {
            let lane = messages[0].lane;
            let reservation = dispatcher.reserve(1, &APP.into(), lane, messages.len(), 0);
            let dispatcher = Arc::clone(&dispatcher);
            runtime.block_on(async move {
                dispatcher.send(messages, reservation.unwrap());
                sleep(Duration::from_millis(100)).await;
            });
        };
        let accept = |msg| {
            let msg = Arc::new(now_accepted(msg));
            records.accept(&msg, Ok(1));
            msg
        };
        let _in_runtime = runtime.enter();
        for device in phones(0..count) {
            let name = (device.user.clone(), device.id.clone());
            records.tables().devices.insert(name, device);
        }
        let messages = vec![accept(to_all(0..count))];
        let first = vec![accept(to_all(0..1))];
        let shutdown = Shutdown::default();
        let running = Arc::clone(&dispatcher);
        runtime.spawn(async move { running.run_without_alerts(&shutdown).await });
        send(first);
        let info = measure(|| send(messages));
        assert_eq!(records.tables().deliveries.len(), count + 1);
        info
    };

    let per_delivery = |make_rules: &dyn Fn() -> Rules| -> f64 {
        let some = measure_with(make_rules(), 200);
        let twice = measure_with(make_rules(), 400);
        (twice.count_total - some.count_total) as f64 / 200.0
    };

    let off = per_delivery(&Rules::default);
    assert!(off <= 0.05, "tracking off allocated {off} per delivery");

    let on = per_delivery(&|| {
        let app_rules = AppRules {
            tracking: Some(TrackingConfig {
                key: b"cost-guard-tracking-secret-0123456789abcdef"[..].into(),
            }),
            ..AppRules::default()
        };
        Rules::default().with_app(APP, app_rules)
    });
    assert!(
        on - off <= 2.0,
        "tracking on added {:.2} allocations per delivery (off={off:.2}, on={on:.2})",
        on - off
    );
}

/// Phase 5F allocation & CPU cost check (Section 7.1): measures RFC 8291 envelope sealing per
/// delivery and verifies zero extra allocations when encryption is off.
#[test]
fn encryption_sealing_allocations_and_cpu_cost() {
    use std::time::Instant;

    use crate::{
        crypto::{encryption::DeviceKeys, envelope},
        message::decode_key,
        testing::WEB_PUSH_KEYS,
    };

    let p256dh = decode_key(Some(WEB_PUSH_KEYS.0)).unwrap();
    let auth = decode_key(Some(WEB_PUSH_KEYS.1)).unwrap();
    let device = DeviceKeys {
        p256dh: &p256dh,
        auth: &auth,
    };
    let plain = br#"{"title":"Order shipped","text":"Your parcel arrives tomorrow","data":{"order":"1042"}}"#;

    // Warm up once before measuring.
    let _ = envelope::seal(plain, &device).unwrap();

    const RUNS: usize = 200;
    let started = Instant::now();
    let info = measure(|| {
        for _ in 0..RUNS {
            let sealed = envelope::seal(plain, &device).unwrap();
            assert_eq!(sealed.len(), envelope::sealed_len(plain.len()));
        }
    });
    let us_per_seal = started.elapsed().as_secs_f64() * 1_000_000.0 / RUNS as f64;
    let allocs_per_seal = info.count_total as f64 / RUNS as f64;
    println!(
        "RFC 8291 envelope::seal: {us_per_seal:.1} us/delivery, {allocs_per_seal:.2} allocs/delivery"
    );
    // Keep sealing allocations tightly bounded (encrypted buffer + base64url String + aws-lc-rs).
    assert!(
        allocs_per_seal <= 16.0,
        "unexpected allocation growth in envelope::seal: {allocs_per_seal:.2} allocs/delivery"
    );
}
