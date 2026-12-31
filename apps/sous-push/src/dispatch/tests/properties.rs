//! Rules that hold in every world. A failed test shows the seed of its world, and `SEED` repeats it.
//! `WORLDS` changes the number of worlds.

use std::{collections::BTreeMap, env, num::NonZeroU32};

use jiff::{civil::Time as CivilTime, tz::TimeZone};
use serde_json::Value;
use tokio::runtime::Builder;

use super::{
    records::{Tables, WaitingRow},
    *,
};
use crate::{
    config::{
        CategoryConfig, ClearEverywhereConfig, GroupingConfig, LimitConfig, LimitPeriod,
        OnlyWhenNeededConfig, QuietAction, QuietHoursConfig, TrackingConfig,
    },
    decision::{End, Verdict, is_registered},
    dispatch::{Assumption, Records, delivery::SILENT_DELAY},
    message::{Options, Recipient},
    model::{Millis, ReplaceId},
    rules::{AppRules, Rules},
    story::{Entry, Story},
};

const WORLDS: u64 = 500;

const USERS: usize = 30;

const MAX_LATENCY: Duration = Duration::from_millis(300);

const KINDS: [ProviderKind; 3] = [ProviderKind::Apns, ProviderKind::Fcm, ProviderKind::WebPush];

/// Runs a test in many worlds, each with its own clock.
fn in_random_worlds<F: Future<Output = ()>>(test: impl Fn() -> F) {
    let number = |name| -> Option<u64> { env::var(name).ok()?.parse().ok() };
    let seed = number("SEED");
    let worlds = seed.map_or_else(|| number("WORLDS").unwrap_or(WORLDS), |_| 1);
    for _ in 0..worlds {
        let seed = seed.unwrap_or_else(|| fastrand::u64(..));
        println!("SEED={seed}");
        fastrand::seed(seed);
        let mut runtime = Builder::new_current_thread();
        let runtime = runtime.enable_time().start_paused(true).build().unwrap();
        runtime.block_on(test());
    }
}

fn is_one_of(count: u32) -> bool {
    fastrand::u32(0..count) == 0
}

fn random_wait(limit: Duration) -> Duration {
    limit.mul_f64(fastrand::f64())
}

/// Up to three devices for each user. Some are removed, and some cannot be read.
fn random_devices() -> Vec<Device> {
    let mut devices = Vec::new();
    for user in 0..USERS {
        let count = if is_one_of(8) {
            0
        } else {
            fastrand::usize(1..4)
        };
        for number in 0..count {
            let address = format!("{user}-{number}");
            let address = match fastrand::choice(KINDS).unwrap() {
                ProviderKind::Apns => apns(&address),
                ProviderKind::Fcm => fcm(&address),
                ProviderKind::WebPush => {
                    let service = fastrand::u8(0..3);
                    web_push(&format!("https://push-{service}.example/{address}"))
                }
                _ => unreachable!("KINDS only lists APNs, FCM and Web Push"),
            };
            let mut device = device(&user.to_string(), &number.to_string(), address);
            if is_one_of(8) {
                device.address = None;
                device.removed = Some((0, Reason::Unregistered.into()));
            } else if is_one_of(16) {
                device = Device::unreadable(device.user, device.id);
            }
            devices.push(device);
        }
    }
    devices
}

fn random_message() -> Message {
    let mut users = Vec::from_iter(0..USERS + 2);
    fastrand::shuffle(&mut users);
    users.truncate(fastrand::usize(1..20));
    let has_devices = is_one_of(4);
    let recipients = users.into_iter().map(|user| Recipient {
        user: user.to_string().into(),
        device: has_devices.then(|| fastrand::u8(0..3).to_string().into()),
    });
    let mut message = if is_one_of(4) {
        Arc::into_inner(urgent_message(recipients)).unwrap()
    } else {
        message(recipients)
    };
    if is_one_of(20) {
        message.app = "other".into();
    }
    if is_one_of(4) {
        message.replace_id = Some(ReplaceId([fastrand::u8(0..3); 16]));
    }
    if is_one_of(10) {
        message.content.text = Some("a".repeat(5_000).into());
    }
    if is_one_of(4) {
        message.options = Some(Box::new(Options {
            only_when_needed: true,
            ..Options::default()
        }));
    }
    let lifetime = fastrand::choice([0, 3_000, 30_000, 600_000, 86_400_000]).unwrap();
    message.expires_at = message.id.created_at() + lifetime;
    message
}

fn random_reply() -> Reply {
    fastrand::choice([
        Reply::Status(400),
        Reply::Status(403),
        Reply::Status(410),
        Reply::Status(429),
        Reply::Status(503),
        Reply::RetryAfter(fastrand::u64(0..60)),
        Reply::NoAnswer,
    ])
    .unwrap()
}

fn random_rules() -> Rules {
    let mut app = AppRules::default();
    if is_one_of(3) {
        let zone =
            fastrand::choice(["UTC", "Europe/Berlin", "America/New_York", "Asia/Tokyo"]).unwrap();
        app.time_zone = TimeZone::get(zone).unwrap();
    }
    if is_one_of(3) {
        app.categories.insert(
            "orders".into(),
            CategoryConfig {
                name: Some("Orders".into()),
                is_required: is_one_of(2),
                default_on: true,
            },
        );
    }
    if is_one_of(4) {
        app.quiet_hours = Some(QuietHoursConfig {
            from: CivilTime::constant(22, 0, 0, 0),
            to: CivilTime::constant(7, 0, 0, 0),
            then: if is_one_of(2) {
                QuietAction::Postpone
            } else {
                QuietAction::Drop
            },
            categories: None,
        });
    }
    if is_one_of(4) {
        app.limits.push(LimitConfig {
            name: "hourly".into(),
            category: None,
            messages: NonZeroU32::new(5).unwrap(),
            per: LimitPeriod::Hour,
        });
    }
    if is_one_of(4) {
        app.grouping = Some(GroupingConfig {
            window: Duration::from_secs(30),
            text: BTreeMap::from([("en".into(), "{{ count }} updates".into())]),
        });
    }
    if is_one_of(4) {
        app.only_when_needed = Some(OnlyWhenNeededConfig {
            wait: Duration::from_secs(5),
            online_for: Duration::from_secs(60),
            realtime_secrets: None,
        });
    }
    if is_one_of(4) {
        app.clear_everywhere = Some(ClearEverywhereConfig {
            silent_updates: is_one_of(2),
        });
    }
    if is_one_of(4) {
        app.tracking = Some(TrackingConfig {
            key: Arc::from([0u8; 32]),
        });
    }
    Rules::default().with_app(APP, app)
}

fn random_setup() -> Setup {
    Setup {
        streams: fastrand::usize(1..100),
        latency: random_wait(MAX_LATENCY),
        limit: is_one_of(3).then(|| fastrand::u32(60..6_000)),
        has_push_services: !is_one_of(4),
        rules: random_rules(),
        ..Setup::default()
    }
}

/// Makes some providers slow, paused or both.
async fn make_trouble(world: &World) {
    if is_one_of(3) {
        // More than a push service can have.
        let crowd = 1_000..1_000 + fastrand::usize(1..200);
        world.register(crowd.clone().map(|user| {
            let endpoint = format!("https://push-0.example/{user}");
            device(&user.to_string(), "0", web_push(&endpoint))
        }));
        world.network.close(ProviderKind::WebPush);
        world.send([to_all(crowd)]);
    }
    for _ in 0..fastrand::u8(0..6) {
        let reply = (!is_one_of(3)).then(random_reply);
        world.network.always_reply(reply);
        if is_one_of(4) {
            world.network.close(fastrand::choice(KINDS).unwrap());
        }
        world.send((0..fastrand::u8(1..5)).map(|_| random_message()));
        sleep(random_wait(SECOND * 5)).await;
    }
}

/// Everything works again, and a node of a newer version can read all devices.
fn end_trouble(world: &World) {
    for ((user, id), device) in &mut world.records.tables().devices {
        if is_registered(device) && device.address.is_none() {
            device.address = Some(apns(&format!("readable-{user}-{id}")));
        }
    }
    world.network.always_reply(None);
    for kind in KINDS {
        world.network.open(kind);
    }
}

#[test]
fn a_preview_says_what_sending_does() {
    in_random_worlds(async || {
        let world = World::new(random_setup());
        world.register(random_devices());
        make_trouble(&world).await;
        // Nothing else happens in the millisecond of the preview.
        world.records.hold("next_due");
        world.network.always_reply(None);
        sleep(MAX_LATENCY * 2).await;

        let now = Time::now().millis;
        let message = now_accepted(random_message());
        let preview = world.dispatcher.preview(&message, usize::MAX).await;
        let preview = preview.unwrap();
        assert_eq!(Time::now().millis, now);
        // Nobody loads these yet, so no preview knows them. They can use up the limit of rate first.
        let is_late = |row: &WaitingRow| row.lease.is_none() && row.due_at <= now + SILENT_DELAY;
        let has_late = world.records.tables().waiting.values().any(is_late);
        let sent = world.send_accepted([message].into_iter());
        sleep(Duration::from_millis(1)).await;
        world.records.let_go("next_due");
        end_trouble(&world);
        world.finish().await;

        let requests = world.network.requests();
        // Its own devices can wait for each other.
        let is_small = preview.counts.send as usize <= world.setup.streams;
        let assumptions = &preview.assumptions;
        let is_uncertain = assumptions.contains(&Assumption::TargetStateOfThisNode);
        let mut expected_deliveries = 0_usize;
        for expected in &preview.devices {
            let user = &expected.user;
            let mut recipients = sent[0].recipients.iter();
            let asked = recipients.find(|recipient| recipient.user == *user);
            let device = expected.device.clone();
            let device = device.or_else(|| asked.unwrap().device.clone());
            // A whole-user wait (such as quiet hours) has `device == None` in the preview, and
            // fans out to every registered device of the user once it wakes up.
            if device.is_none()
                && let Verdict::Wait { until, reason } = expected.verdict
            {
                let tables = world.records.tables();
                let user_deliveries: Vec<_> = tables
                    .deliveries
                    .iter()
                    .filter(|((id, u, _), _)| *id == sent[0].id && u == user)
                    .map(|(_, ended)| ended.clone())
                    .collect();
                assert!(
                    !user_deliveries.is_empty(),
                    "whole-user wait produced deliveries"
                );
                expected_deliveries += user_deliveries.len();
                for ended in &user_deliveries {
                    let first = ended
                        .story
                        .entries()
                        .first()
                        .filter(|entry| entry.at == now && entry.step == Step::Waiting)
                        .expect("whole-user wait entry in story")
                        .clone();
                    assert_eq!(
                        first.with_answer(None),
                        Entry::waiting(now, reason, Some(until))
                    );
                }
                continue;
            }
            expected_deliveries += 1;
            let ended = world.ended(sent[0].id, user, &device.unwrap_or_default());
            let address = format!("{user}-{}", ended.device);
            let is_it = |request: &&network::Request| {
                request.message == sent[0].id
                    && request.address.rsplit('/').next() == Some(&address)
            };
            // Clocks and timers round, so a wait of just a second can have a reason.
            let sent_at = requests.iter().find(is_it).map(|request| request.at);
            let is_silent = sent_at.is_some_and(|at| at - now <= SILENT_DELAY + 2);
            // The outbox does not know the end of a wait.
            let first = ended.story.entries().first();
            let first = first.filter(|entry| entry.at == now && entry.step == Step::Waiting);
            let is_foreseeable =
                |entry: &&Entry| !has_late || entry.reason != Some(Reason::SpeedLimit.into());
            let has_waited = !is_silent && first.filter(is_foreseeable).is_some();
            let first = first.filter(|entry| entry.until.is_some());
            match expected.verdict {
                // Estimates: those in front can expire, and then it goes earlier.
                Verdict::Wait {
                    reason: Reason::SpeedLimit,
                    ..
                } => assert!(is_uncertain),
                Verdict::End {
                    end: End::Expired, ..
                } if is_uncertain => continue,
                Verdict::End { end, reason } => {
                    assert_eq!((ended.status, ended.reason), (end.into(), Some(reason)));
                    assert_eq!((ended.tries, ended.finished_at), (0, now));
                }
                // Nobody knows how long that takes.
                Verdict::Wait { reason, .. } if reason == Reason::StoredDataUnreadable => {
                    assert_eq!(waits(&ended).first(), Some(&reason));
                }
                Verdict::Wait { until, reason } => {
                    let expected = Entry::waiting(now, reason, Some(until));
                    let actual = first.expect("it waits").clone();
                    assert_eq!(actual.with_answer(None), expected);
                }
                Verdict::Send => {
                    assert_eq!(first, None);
                    assert!(!has_waited || is_uncertain || !is_small, "{ended:?}");
                }
            }
            for request in requests.iter().filter(is_it) {
                let payload = &preview.payloads[expected.payload.expect("it was sent")];
                let body: Value = serde_json::from_slice(&request.body).unwrap();
                assert_eq!(body, payload.body);
            }
        }
        let tables = world.records.tables();
        let ended = tables.deliveries.keys();
        let count = ended.filter(|(id, ..)| *id == sent[0].id).count();
        assert_eq!(count, expected_deliveries);
    });
}

/// Another node goes on, after this one stopped or was killed.
async fn restart(mut world: World) -> World {
    let (network, abort) = (world.network.clone(), world.shutdown.abort.clone());
    let deadline = tokio::spawn(async move {
        sleep(SECOND * 2).await;
        abort.cancel();
        network.abort();
    });
    world.stop().await;
    deadline.abort();
    let node = world.records.lease().node();
    world.records.free_rows_of(node);
    world.restarted()
}

/// Lets something fail for a while. Returns whether a provider can get a message more often than its
/// story says, because a result was lost.
async fn fail_somehow(world: &World) -> bool {
    match fastrand::u8(0..6) {
        0 => world
            .network
            .always_reply((!is_one_of(3)).then(random_reply)),
        1 => world.network.close(fastrand::choice(KINDS).unwrap()),
        2 => world.network.open(fastrand::choice(KINDS).unwrap()),
        3 => {
            let calls = [
                "load urgent",
                "load",
                "handled_before",
                "replace_older",
                "record",
                "remove_gone",
                "next_due",
                "take_messages",
                "take_waiting",
                "release",
            ];
            let call = fastrand::choice(calls).unwrap();
            let failure = if ["record", "release"].contains(&call) && is_one_of(2) {
                let is_stored = is_one_of(2);
                Failure::Unconfirmed { is_stored }
            } else {
                Failure::NotStored
            };
            world.records.fail(call, fastrand::usize(1..30), failure);
        }
        4 => {
            let address = format!("{}-0", fastrand::usize(0..USERS));
            let replies = (0..fastrand::u8(1..5)).map(|_| Reply::NotProcessed);
            world
                .network
                .reply(&address, replies.chain([random_reply()]));
        }
        _ => {
            let lease = world.records.lease();
            let node = lease.node();
            lease.lose();
            sleep(random_wait(SECOND * 5)).await;
            world.records.free_rows_of(node);
            return true;
        }
    }
    false
}

/// More than a second in which nothing says why a delivery is not sent.
fn silent_time(created_at: Millis, message: &Story, ended: &Ended) -> Option<(Millis, Millis)> {
    const LIMIT: Millis = 1_050;

    let end = ended.finished_at;
    let entries = message.entries().iter().chain(ended.story.entries());
    let mut entries: Vec<_> = entries.filter(|entry| entry.at <= end).collect();
    entries.sort_by_key(|entry| entry.at);
    let mut previous = created_at;
    let mut told = Vec::new();
    for (position, entry) in entries.iter().enumerate() {
        let next = entries.get(position + 1).map_or(end, |next| next.at);
        // They tell why nothing happened before.
        let is_loss = [Reason::NodeStopped, Reason::ServerRestarted]
            .into_iter()
            .any(|reason| entry.reason == Some(reason.into()));
        let from = if is_loss { previous } else { entry.at };
        told.push((from, entry.until.unwrap_or(next)));
        previous = entry.at;
    }
    if let Some(took) = ended.took {
        told.push((end - Millis::from(took), end));
    }
    told.push((end, end));
    told.sort_unstable();
    let mut known_until = created_at;
    for (from, until) in told {
        if from - known_until > LIMIT {
            return Some((known_until, from));
        }
        known_until = known_until.max(until);
    }
    None
}

pub fn check_stories(tables: &Tables) {
    for ((id, ..), ended) in &tables.deliveries {
        let is_accepted = ended.status == Status::Accepted;
        assert_eq!(ended.reason.is_none(), is_accepted, "{ended:?}");
        // It can be due already, but nobody wants it any more.
        if ended.status == Status::Replaced {
            continue;
        }
        let (_, story) = &tables.finished[id];
        let silent = silent_time(id.created_at(), story, ended);
        let created_at = id.created_at();
        assert_eq!(silent, None, "{created_at} {story:?} {ended:?}");
    }
}

/// A device shows what it gets last, so that has to be the newest message with a replace key. Urgent
/// messages overtake the others, and so does one whose connection broke.
fn check_order(world: &World, sent: &[Arc<Message>]) {
    let keys = sent.iter().map(|message| (message.id, message.replace_id));
    let keys = BTreeMap::from_iter(keys);
    let mut newest = BTreeMap::new();
    for request in world.network.requests() {
        let Some(key) = keys[&request.message] else {
            continue;
        };
        if world.network.is_repeat(&request) {
            continue;
        }
        let (id, address) = (request.message, request.address);
        let previous = newest.insert((key.0, request.lane as usize, address), id);
        assert!(previous <= Some(id), "{previous:?} {id}");
    }
}

#[test]
fn every_delay_and_every_stop_has_a_reason_and_nothing_is_lost() {
    in_random_worlds(async || {
        let mut world = World::new(random_setup());
        world.register(random_devices());
        let mut sent = Vec::new();
        let mut loses_results = false;
        for _ in 0..fastrand::u8(5..30) {
            if is_one_of(2) {
                sent.extend(world.send((0..fastrand::u8(1..5)).map(|_| random_message())));
            }
            if is_one_of(3) {
                loses_results |= fail_somehow(&world).await;
            }
            if is_one_of(20) {
                world = restart(world).await;
                loses_results = true;
            }
            sleep(random_wait(SECOND * 5)).await;
        }
        end_trouble(&world);
        world.finish().await;
        // The last results can be stored, while the answers of the database are still lost.
        world.records.stop_failing();
        sleep(SECOND * 5).await;
        let places = &world.dispatcher.hub.places;
        let intake = &world.dispatcher.intake.budget;
        assert_eq!((places.used().count, intake.used().count), (0, 0));

        // Two nodes can have messages with the same key at the same time.
        if !loses_results {
            check_order(&world, &sent);
        }
        let tables = world.records.tables();
        check_stories(&tables);
        for message in &sent {
            for recipient in &message.recipients {
                let name = (message.id, recipient.user.clone(), "".into());
                let mut of_user = tables.deliveries.range(name..);
                let first = of_user.next().map(|((id, user, _), _)| (*id, user));
                assert_eq!(first, Some((message.id, &recipient.user)));
            }
            let ended = tables.deliveries.iter();
            let ended = ended.filter(|((id, ..), _)| *id == message.id);
            let tries: u32 = ended.map(|(_, ended)| ended.tries).sum();
            let requests = world.network.count_sent(message.id) as u32;
            assert!(tries == requests || loses_results && tries < requests);
        }
    });
}
