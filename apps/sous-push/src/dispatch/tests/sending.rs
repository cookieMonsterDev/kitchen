use std::sync::atomic::Ordering::Relaxed;

use kitchen_telemetry::testing::{Collector, Logs};
use tokio::join;

use super::*;
use crate::{
    config::Config,
    decision::Verdict,
    message::Content,
    model::{Millis, ReplaceId},
    providers::{AccessState, TargetKey},
    telemetry::Telemetry,
    testing::{ended, silent_message},
    transport::{SendError, Work},
};

#[tokio::test(start_paused = true)]
async fn sends_a_message_to_every_device() {
    let world = World::new(Setup::default());
    world.register([
        device("ann", "phone", apns("a1")),
        device("ann", "tablet", apns("a2")),
        device("ben", "phone", fcm("b1")),
        device("eve", "phone", apns("e1")),
    ]);
    let sent = world.send([message([user("ann"), user("ben")])]);
    world.finish().await;
    let mut requests = world.network.requests();
    requests.sort_by(|one, other| one.address.cmp(&other.address));
    let addresses: Vec<_> = requests.iter().map(|request| &*request.address).collect();
    assert_eq!(addresses, ["a1", "a2", "b1"]);
    // Prepared once for devices of the same kind.
    assert_eq!(requests[0].body.as_ptr(), requests[1].body.as_ptr());
    let ended = world.ended(sent[0].id, "ann", "tablet");
    assert_eq!((ended.status, ended.reason), (Status::Accepted, None));
    assert_eq!((ended.tries, ended.took), (1, Some(50)));
    assert!(ended.story.is_empty());
    let finished_at = world.records.tables().finished[&sent[0].id].0;
    assert_eq!(finished_at, ended.finished_at);
    for (call, count) in [("load", 1), ("record", 1), ("handled_before", 0)] {
        assert_eq!(world.records.calls(call), count, "{call}");
    }
}

#[tokio::test]
async fn a_turn_of_the_loader_is_a_span() {
    let collector = Collector::start().await;
    let telemetry = Telemetry::exported_to(&collector);
    let mut world = World::new(Setup {
        metrics: telemetry.metrics(),
        ..Setup::default()
    });
    world.register(phones(0..40));
    world.send(to_each(0..40));
    world.finish().await;
    world.stop().await;
    telemetry.shutdown().await;
    assert_eq!(collector.spans()["load"].len(), 1, "none for a message");
}

#[tokio::test(start_paused = true)]
async fn many_messages_need_as_many_statements_as_one() {
    let world = World::new(Setup {
        streams: 1000,
        ..Setup::default()
    });
    world.register(phones(0..499));
    world.send(to_each(0..499));
    world.finish().await;
    assert_eq!(count_by_end(&world), all_accepted(499));
    for call in ["load", "record"] {
        assert_eq!(world.records.calls(call), 1, "{call}");
    }
}

/// Urgent messages wait for the transaction before theirs, so the store takes no large one.
#[tokio::test(start_paused = true)]
async fn results_of_many_unfinished_messages_are_stored_in_parts() {
    let world = World::new(Setup {
        streams: 4_000,
        ..Setup::default()
    });
    world.network.close(ProviderKind::Fcm);
    world.register(phones(0..3_000));
    let tablet = |number: usize| {
        let name = number.to_string();
        device(&name, "tablet", fcm(&name))
    };
    world.register((0..3_000).map(tablet));
    world.send((0..10).map(|number| to_all(number * 300..(number + 1) * 300)));
    sleep(SECOND * 3).await;
    world.check();
    assert_eq!(count_by_end(&world), all_accepted(3_000));
}

#[tokio::test(start_paused = true)]
async fn tells_why_a_user_or_a_device_gets_nothing() {
    let world = World::new(Setup::default());
    let removed = |user, id| Device {
        address: None,
        removed: Some((0, Reason::Unregistered.into())),
        ..device(user, id, apns("x"))
    };
    world.register([
        removed("ann", "old"),
        removed("ben", "old"),
        device("ben", "phone", apns("b1")),
        device("eve", "browser", web_push("https://push.example/e1")),
    ]);
    let users = ["ann", "ben", "eve", "zoe"].map(user);
    let sent = world.send([
        message(users),
        message([user_device("ben", "old"), user_device("ben", "none")]),
        Message {
            app: "other".into(),
            ..message([user("ben")])
        },
    ]);
    world.finish().await;
    for (message, user, device, reason) in [
        (0, "ann", "", Reason::AllDevicesRemoved),
        (0, "eve", "browser", Reason::ProviderNotConfigured),
        (0, "zoe", "", Reason::NoDevice),
        (1, "ben", "old", Reason::DeviceRemoved),
        (1, "ben", "none", Reason::NoDevice),
        (2, "ben", "", Reason::AppNotConfigured),
    ] {
        let ended = world.ended(sent[message].id, user, device);
        assert_eq!((ended.status, ended.reason), (Status::Failed, Some(reason)));
        assert_eq!((ended.tries, ended.took), (0, None));
    }
    assert_eq!(world.network.addresses(), ["b1"]);
    assert_eq!(world.records.tables().deliveries.len(), 7);
}

#[tokio::test(start_paused = true)]
async fn an_urgent_message_goes_before_all_that_wait() {
    let world = World::new(Setup {
        streams: 4,
        ..Setup::default()
    });
    world.register(phones(0..501));
    world.send(to_each(0..500));
    sleep(SECOND).await;
    assert!(world.network.requests().len() < 200);
    let sent = world.send([urgent("500")]);
    sleep(Duration::from_millis(100)).await;
    assert_eq!(
        world.ended(sent[0].id, "500", "phone").status,
        Status::Accepted
    );
    let requests = world.network.requests();
    let mut urgent = requests
        .iter()
        .filter(|request| request.lane == Lane::Urgent);
    // The connection keeps a request free for it.
    assert!(urgent.next().unwrap().at - sent[0].id.created_at() <= 10);
    world.finish().await;
}

#[tokio::test(start_paused = true)]
async fn an_urgent_message_does_not_wait_for_other_reads() {
    let world = World::new(Setup::default());
    world.register(phones(0..2));
    world.records.hold("load");
    world.send(to_each(0..1));
    let sent = world.send([urgent("1")]);
    sleep(Duration::from_millis(100)).await;
    assert_eq!(
        world.ended(sent[0].id, "1", "phone").status,
        Status::Accepted
    );
    sleep(SECOND * 3).await;
    world.records.let_go("load");
    world.finish().await;
    let late = world
        .records
        .tables()
        .deliveries
        .values()
        .map(waits)
        .collect::<Vec<_>>();
    assert!(late.contains(&vec![Reason::ServerBusy]), "{late:?}");
}

#[tokio::test(start_paused = true)]
async fn messages_without_room_in_memory_wait_in_the_table() {
    let world = World::new(Setup {
        streams: 1000,
        ..Setup::default()
    });
    world.register(phones(0..10));
    world.records.hold("load");
    let mut reservations = Vec::new();
    while let Ok(reservation) = world.reserve(Lane::Direct, 1000) {
        reservations.push(reservation);
    }
    let sent = world.send(to_each(0..10));
    sleep(SECOND * 5).await;
    assert_eq!(world.records.calls("take_messages"), 0);
    drop(reservations);
    world.records.let_go("load");
    world.finish().await;
    assert_eq!(world.network.requests().len(), 10);
    let tables = world.records.tables();
    let (_, story) = &tables.finished[&sent[0].id];
    let reason = story.entries()[0].reason.clone();
    assert_eq!(reason, Some(Reason::ServerBusy.into()));
}

/// How many it takes at once depends on the size of those before, and those that wait are small.
#[tokio::test(start_paused = true)]
async fn large_messages_from_the_table_do_not_take_more_memory_than_there_is() {
    let world = World::new(Setup::default());
    world.register(phones(0..1));
    world.network.reply("0", [Reply::Status(503)]);
    world.send(to_each(0..1));
    sleep(SECOND * 9).await;
    assert_eq!(world.records.tables().waiting.len(), 1);
    world.records.hold("load");
    let accept_large = |count: usize| {
        for _ in 0..count {
            let content = Content {
                text: Some("x".repeat(256 * 1024).into()),
                ..Content::default()
            };
            let message = message([user("0")]);
            let message = Arc::new(now_accepted(Message { content, ..message }));
            world.records.accept(&message, Err(Reason::ServerBusy));
        }
        world.dispatcher.wake();
    };
    accept_large(1);
    sleep(SECOND * 5).await;
    assert_eq!(world.records.calls("take_waiting"), 1);
    accept_large(150);
    sleep(SECOND * 5).await;
    let used = world.dispatcher.intake.budget.used().bytes >> 20;
    assert!((15..=20).contains(&used), "{used} MiB");
}

#[tokio::test(start_paused = true)]
async fn a_limit_of_rate_is_kept_and_explained() {
    let world = World::new(Setup {
        limit: Some(600),
        ..Setup::default()
    });
    world.register(phones(0..101));
    world.send(to_each(0..100));
    sleep(SECOND * 2).await;
    let sent = world.send([urgent("100")]);
    sleep(SECOND).await;
    assert_eq!(
        world.ended(sent[0].id, "100", "phone").status,
        Status::Accepted
    );
    world.finish().await;
    let requests = world.network.requests();
    let first = requests[0].at;
    for second in 1..10 {
        let before = |request: &&network::Request| request.at < first + second * 1000;
        let count = requests.iter().filter(before).count() as i64;
        assert!(count <= second * 10 + 11, "{count} in {second} seconds");
    }
    let tables = world.records.tables();
    let mut late = tables
        .deliveries
        .values()
        .filter(|ended| !ended.story.is_empty());
    assert!(late.clone().count() > 70);
    assert!(late.all(|ended| waits(ended) == [Reason::SpeedLimit]));
}

/// How often each reason is in the stories of the deliveries.
fn count_waits(world: &World) -> BTreeMap<Vec<Reason>, usize> {
    let mut counts = BTreeMap::new();
    for ended in world.records.tables().deliveries.values() {
        *counts.entry(waits(ended)).or_default() += 1;
    }
    counts
}

/// The target has all that it can have, so most messages wait to be loaded.
#[tokio::test(start_paused = true)]
async fn messages_that_a_target_holds_back_have_its_reason() {
    for (limit, streams, reason) in [
        (Some(300_000), 2_000, Reason::SpeedLimit),
        (None, 120, Reason::ProviderBusy),
    ] {
        let world = World::new(Setup {
            limit,
            streams,
            latency: Duration::from_millis(20),
            ..Setup::default()
        });
        world.register(phones(0..18_000));
        world.send(to_each(0..18_000));
        world.finish().await;
        let counts = count_waits(&world);
        let allowed = [vec![], vec![reason]];
        assert!(
            counts.keys().all(|waits| allowed.contains(waits)),
            "{counts:?}"
        );
        assert!(counts[&vec![reason]] > 5_000, "{counts:?}");
    }
}

/// They come faster than they can go out, so there is no room in memory for the last ones.
#[tokio::test(start_paused = true)]
async fn messages_that_wait_in_the_table_for_a_target_have_its_reason() {
    for (limit, streams, reason) in [
        (Some(300_000), 2_000, Reason::SpeedLimit),
        (None, 120, Reason::ProviderBusy),
    ] {
        let world = World::new(Setup {
            limit,
            streams,
            latency: Duration::from_millis(20),
            ..Setup::default()
        });
        world.register(phones(0..22_000));
        let others = world.reserve(Lane::Direct, 12_000);
        for first in (0..22_000).step_by(60) {
            // While the devices are read, the target gets less than it can have.
            world.records.hold("load");
            sleep(Duration::from_millis(2)).await;
            world.records.let_go("load");
            world.send(to_each(first..first + 60));
            sleep(Duration::from_millis(1)).await;
        }
        drop(others);
        world.finish().await;
        let tables = world.records.tables();
        let stories = tables.finished.values().map(|(_, story)| story.entries());
        let waited: Vec<_> = stories.filter_map(|entries| entries.first()).collect();
        assert!(waited.len() > 2_000, "{}", waited.len());
        for entry in waited {
            assert_eq!(entry.reason, Some(reason.into()));
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_provider_that_does_not_answer_holds_back_only_its_own_messages() {
    let world = World::new(Setup {
        streams: 10,
        ..Setup::default()
    });
    world.register(phones(0..12_000));
    world.register([device("ann", "phone", fcm("a"))]);
    world.send(to_each(0..10));
    sleep(Duration::from_millis(10)).await;
    world.network.close(ProviderKind::Apns);
    for first in (0..12_000).step_by(1000) {
        let users = (first..first + 1000).map(|number| user(&number.to_string()));
        world.send([message(users)]);
    }
    sleep(SECOND * 3).await;
    let sent = world.send([message([user("ann")])]);
    sleep(SECOND).await;
    assert_eq!(
        world.ended(sent[0].id, "ann", "phone").status,
        Status::Accepted
    );
    let used = world.dispatcher.hub.places.used().count;
    assert!(used < 5_000, "{used} in memory");
    {
        let tables = world.records.tables();
        assert_eq!(tables.waiting.len() + used, 12_010);
        let mut reasons = tables.waiting.values().map(|row| row.reason);
        assert!(reasons.all(|reason| reason == Reason::ProviderBusy));
    }

    world.network.open(ProviderKind::Apns);
    world.finish().await;
    let tables = world.records.tables();
    for ended in tables.deliveries.values() {
        assert_eq!(ended.status, Status::Accepted);
        assert!(ended.tries == 1);
    }
    assert_eq!(tables.deliveries.len(), 12_011);
}

/// Most fit into memory. The others must not wait as long as they would if it stayed that slow.
#[tokio::test(start_paused = true)]
async fn no_message_waits_for_long_after_a_slow_start_of_its_provider() {
    let world = World::new(Setup {
        streams: 10,
        latency: Duration::from_millis(500),
        ..Setup::default()
    });
    world.register(phones(0..5_000));
    let start = Instant::now();
    world.send(to_each(0..5_000));
    sleep(SECOND).await;
    world.network.set_latency(Duration::from_millis(20));
    world.finish().await;
    assert_eq!(count_by_end(&world), all_accepted(5_000));
    assert!(start.elapsed() < SECOND * 20, "{:?}", start.elapsed());
}

/// The first answers tell nothing about how long the limit needs for the others.
#[tokio::test(start_paused = true)]
async fn messages_wait_only_for_the_limit_after_a_slow_start_of_their_provider() {
    let world = World::new(Setup {
        streams: 10,
        latency: Duration::from_millis(500),
        limit: Some(6_000),
        ..Setup::default()
    });
    world.register(phones(0..3_000));
    let start = Instant::now();
    world.send(to_each(0..500));
    sleep(Duration::from_millis(1_100)).await;
    world.send(to_each(500..3_000));
    world.network.set_latency(Duration::from_millis(20));
    world.finish().await;
    assert_eq!(count_by_end(&world), all_accepted(3_000));
    // The limit needs 33 seconds.
    assert!(start.elapsed() < SECOND * 40, "{:?}", start.elapsed());
    let tables = world.records.tables();
    let waits = tables.deliveries.values().map(|ended| waits(ended).len());
    assert_eq!(waits.max(), Some(1));
}

/// Its messages in the table know nothing of that, so they come back after a minute at the latest.
#[tokio::test(start_paused = true)]
async fn no_message_waits_for_long_after_a_slow_provider_recovers() {
    let world = World::new(Setup {
        latency: SECOND,
        streams: 10,
        ..Setup::default()
    });
    world.register(phones(0..8_000));
    world.send(to_each(0..8_000));
    sleep(SECOND * 310).await;
    world.network.set_latency(Duration::from_millis(5));
    let start = Instant::now();
    world.finish().await;
    assert_eq!(count_by_end(&world), all_accepted(8_000));
    assert!(start.elapsed() < SECOND * 70, "{:?}", start.elapsed());
}

/// Nobody can be faster than the limit, so it costs less when they wait for as long as it needs.
#[tokio::test(start_paused = true)]
async fn messages_wait_longer_for_a_limit_than_for_a_slow_provider() {
    for (limit, latency, reason, longest) in [
        (Some(600), 50, Reason::SpeedLimit, 300),
        (None, 10_000, Reason::ProviderBusy, 60),
    ] {
        let world = World::new(Setup {
            limit,
            latency: Duration::from_millis(latency),
            ..Setup::default()
        });
        world.register(phones(0..8_000));
        world.send(to_each(0..8_000));
        sleep(SECOND * 30).await;
        let now = Time::now().millis;
        let tables = world.records.tables();
        let rows = tables.waiting.values();
        assert!(rows.clone().count() > 2_000);
        assert!(rows.clone().all(|row| row.reason == reason));
        let last = rows.map(|row| row.due_at - now).max().unwrap();
        let expected = (longest - 35) * 1000..=longest * 1000;
        assert!(expected.contains(&last), "{last} ms for {reason:?}");
    }
}

/// Nobody knows that yet when the messages come, so at first they wait for the limit.
#[tokio::test(start_paused = true)]
async fn messages_for_a_provider_that_is_slower_than_its_limit_wait_for_the_provider() {
    let world = World::new(Setup {
        limit: Some(6_000),
        latency: SECOND * 10,
        ..Setup::default()
    });
    world.register(phones(0..3_000));
    world.send(to_each(0..3_000));
    sleep(SECOND * 60).await;
    let now = Time::now().millis;
    let tables = world.records.tables();
    // This node has the others in memory again.
    let rows = tables.waiting.values().filter(|row| row.lease.is_none());
    assert!(rows.clone().count() > 1_000);
    for row in rows {
        assert_eq!(row.reason, Reason::ProviderBusy);
        assert!(row.due_at - now <= 60_000, "{} ms", row.due_at - now);
    }
}

#[tokio::test(start_paused = true)]
async fn an_outage_costs_few_requests_and_is_told_for_each_message() {
    let world = World::new(Setup::default());
    world.register(phones(0..2_000));
    world.network.always_reply(Some(Reply::Status(503)));
    world.send(to_each(0..2_000));
    sleep(SECOND * 60 * 10).await;
    let requests = world.network.requests().len();
    assert!(requests < 400, "{requests} requests");
    world.network.always_reply(None);
    world.finish().await;
    assert_eq!(count_by_end(&world), all_accepted(2_000));
    let tables = world.records.tables();
    for ended in tables.deliveries.values() {
        let reasons = waits(ended);
        assert!(
            reasons.contains(&Reason::ProviderUnavailable),
            "{reasons:?}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_message_wakes_only_a_connection_with_room_for_it() {
    let world = World::new(Setup::default());
    world.register(phones(0..3));
    world.send(to_each(0..1));
    world.finish().await;
    world.network.close(ProviderKind::Apns);
    let target = world.dispatcher.targets.all().remove(0);
    let wait_for = async |only_urgent| {
        let wanted = timeout(SECOND, target.wanted(only_urgent));
        wanted.await.is_ok()
    };
    let wait_for_both = || async { join!(wait_for(false), wait_for(true)) };

    assert_eq!(wait_for_both().await, (false, false));
    let send = async |message| {
        sleep(Duration::from_millis(10)).await;
        world.send([message]);
    };
    let direct = message([user("1")]);
    assert_eq!(
        join!(wait_for_both(), send(direct)).0,
        (true, false),
        "the free requests are only for urgent ones"
    );
    assert_eq!(join!(wait_for_both(), send(urgent("2"))).0, (true, true));
    world.network.open(ProviderKind::Apns);
    world.finish().await;
}

#[tokio::test(start_paused = true)]
async fn refused_credentials_hold_back_everything_for_the_target() {
    let world = World::new(Setup {
        streams: 4,
        ..Setup::default()
    });
    world.register(phones(0..50));
    world.network.always_reply(Some(Reply::Status(403)));
    world.send(to_each(0..50));
    sleep(SECOND * 40).await;
    assert!(world.network.requests().len() <= 4);
    let report = &world.dispatcher.targets(&APP.into())[0];
    let (_, reason) = report.paused.unwrap();
    assert_eq!(reason, Reason::CredentialsRefused);
    assert_eq!(report.queued, 0);
    {
        let tables = world.records.tables();
        assert_eq!(tables.waiting.len(), 50);
        let mut rows = tables.waiting.values();
        assert!(rows.all(|row| row.reason == Reason::CredentialsRefused));
    }
    world.network.always_reply(None);
    world.finish().await;
    assert_eq!(count_by_end(&world), all_accepted(50));
}

#[tokio::test(start_paused = true)]
async fn a_message_that_cannot_wait_for_its_provider_fails_at_once() {
    let world = World::new(Setup::default());
    world.register(phones(0..2));
    world.network.reply("0", [Reply::Status(503)]);
    let short = message([user("0")]);
    let sent = world.send([Message {
        expires_at: short.id.created_at() + 8_000,
        ..short
    }]);
    sleep(SECOND).await;
    let ended = world.ended(sent[0].id, "0", "phone");
    let end = (ended.status, ended.reason);
    assert_eq!(end, (Status::Failed, Some(Reason::ProviderUnavailable)));
    assert_eq!((ended.tries, ended.took), (1, Some(50)));
    let answer = ended.story.entries().last().unwrap().answer.clone();
    assert_eq!(answer.as_deref(), Some("status 503"));
}

#[tokio::test(start_paused = true)]
async fn a_request_without_an_answer_is_repeated_after_a_while() {
    let world = World::new(Setup::default());
    world.register(phones(0..1));
    world
        .network
        .reply("0", [Reply::NoAnswer, Reply::Status(503)]);
    let sent = world.send(to_each(0..1));
    world.finish().await;
    let ended = world.ended(sent[0].id, "0", "phone");
    assert_eq!((ended.status, ended.tries), (Status::Accepted, 3));
    assert_eq!(
        steps(&ended),
        [
            (Step::Sent, None),
            (Step::Waiting, Some(Reason::NoAnswer)),
            (Step::Retried, None),
            (Step::Waiting, Some(Reason::ProviderUnavailable)),
        ]
    );
    let requests = world.network.requests();
    let gaps = [
        requests[1].at - requests[0].at,
        requests[2].at - requests[1].at,
    ];
    assert!((10_000..13_200).contains(&gaps[0]), "{gaps:?}");
    assert!((20_000..25_200).contains(&gaps[1]), "{gaps:?}");
}

#[tokio::test(start_paused = true)]
async fn a_request_that_nobody_saw_goes_out_again_at_once() {
    let world = World::new(Setup::default());
    world.register(phones(0..2));
    world.network.reply("0", [Reply::NotProcessed; 3]);
    world.network.reply("1", [Reply::NotProcessed; 5]);
    let sent = world.send(to_each(0..2));
    sleep(SECOND).await;
    let ended = world.ended(sent[0].id, "0", "phone");
    assert_eq!((ended.status, ended.tries), (Status::Accepted, 1));
    assert_eq!(waits(&ended), [Reason::ConnectionClosed; 3]);
    world.finish().await;
    let ended = world.ended(sent[1].id, "1", "phone");
    assert_eq!((ended.status, ended.tries), (Status::Accepted, 1));
    let reasons = waits(&ended);
    assert_eq!(reasons[..3], [Reason::ConnectionClosed; 3]);
    assert_eq!(reasons[3], Reason::ProviderUnavailable);
}

/// The connection closes long after the requests went out.
#[tokio::test(start_paused = true)]
async fn the_wait_for_a_connection_that_closes_has_its_reason() {
    let world = World::new(Setup {
        latency: SECOND * 5,
        ..Setup::default()
    });
    world.register(phones(0..2));
    world.network.reply("0", [Reply::NotProcessed; 2]);
    world.network.reply("1", [Reply::NotProcessed; 5]);
    let sent = world.send(to_each(0..2));
    world.finish().await;
    for (message, user, returns) in [(&sent[0], "0", 2), (&sent[1], "1", 5)] {
        let ended = world.ended(message.id, user, "phone");
        assert_eq!(ended.tries, 1);
        let entries = ended.story.entries().iter();
        let closed = entries.filter(|it| it.reason == Some(Reason::ConnectionClosed.into()));
        let waited = closed.map(|entry| (entry.at - message.id.created_at()) / 1000);
        let expected = (0..returns).map(|number| number * 5);
        assert!(waited.take(3).eq(expected.take(3)), "{ended:?}");
        assert_eq!(ended.took, Some(5_000));
    }
    properties::check_stories(&world.records.tables());
}

#[tokio::test(start_paused = true)]
async fn a_gone_address_takes_the_device_away_or_is_replaced() {
    let world = World::new(Setup::default());
    world.register(phones(0..4));
    for address in ["0", "1", "2"] {
        world.network.reply(address, [Reply::Status(410)]);
    }
    let sent = world.send([message(["0", "1", "2", "3"].map(user))]);
    sleep(Duration::from_millis(20)).await;
    // While the requests are on their way.
    let later = Time::now().millis + 1;
    let name = ("1".into(), "phone".into());
    world.records.tables().registered.insert(name, later);
    world.register([device("2", "phone", fcm("new"))]);
    world.finish().await;
    let end = |user| {
        let ended = world.ended(sent[0].id, user, "phone");
        (ended.status, ended.reason, ended.tries)
    };
    assert_eq!(end("0"), (Status::Failed, Some(Reason::DeviceGone), 1));
    let again = Some(Reason::DeviceRegisteredAgain);
    assert_eq!(end("1"), (Status::Failed, again, 1));
    assert_eq!(end("2"), (Status::Accepted, None, 2));
    assert_eq!(end("3"), (Status::Accepted, None, 1));
    assert!(world.network.addresses().contains(&"new".into()));
    let moved = world.ended(sent[0].id, "2", "phone");
    assert_eq!(moved.provider, Some(ProviderKind::Fcm));
    assert_eq!(waits(&moved), [Reason::DeviceRegisteredAgain]);
}

/// A newer version may have stored it, whose nodes can read it.
#[tokio::test(start_paused = true)]
async fn a_message_waits_for_a_device_that_cannot_be_read() {
    const REASON: Reason = Reason::StoredDataUnreadable;
    let world = World::new(Setup::default());
    let unreadable = |user: &str| Device::unreadable(user.into(), "watch".into());
    world.register(["never", "later", "both"].map(unreadable));
    world.register([device("both", "phone", apns("phone"))]);
    world.register([device("moved", "watch", apns("old"))]);
    world.network.reply("old", [Reply::Status(410)]);
    let to_all = message(["never", "later", "both", "moved"].map(user));
    let lifetime = 10 * 60_000;
    let sent = world.send([Message {
        expires_at: to_all.id.created_at() + lifetime,
        ..to_all
    }]);
    let preview = world.dispatcher.preview(&sent[0], 10).await.unwrap();
    assert_eq!((preview.counts.send, preview.counts.wait), (2, 3));
    assert_eq!(preview.counts.reasons, [(REASON, 3)].into());
    // While its request is on its way.
    sleep(Duration::from_millis(20)).await;
    world.register([unreadable("moved")]);
    sleep(SECOND).await;
    let phone = world.ended(sent[0].id, "both", "phone");
    assert_eq!((phone.status, phone.reason), (Status::Accepted, None));

    sleep(SECOND * 150).await;
    world.register(["later", "moved"].map(|user| device(user, "watch", apns(user))));
    world.finish().await;
    let later = world.ended(sent[0].id, "later", "watch");
    assert_eq!((later.status, later.tries), (Status::Accepted, 1));
    assert_eq!(waits(&later), [REASON]);
    let moved = world.ended(sent[0].id, "moved", "watch");
    assert_eq!((moved.status, moved.tries), (Status::Accepted, 2));
    assert_eq!(waits(&moved), [Reason::DeviceRegisteredAgain, REASON]);
    for user in ["never", "both"] {
        let ended = world.ended(sent[0].id, user, "watch");
        assert_eq!((ended.status, ended.reason), (Status::Failed, Some(REASON)));
        assert_eq!(waits(&ended), [REASON]);
        let expired_in = sent[0].expires_at - ended.finished_at;
        assert!((0..=60_000).contains(&expired_in), "{expired_in}");
    }
    assert_eq!(world.records.tables().events, 0);
}

#[tokio::test(start_paused = true)]
async fn a_message_that_expires_while_it_waits_says_for_what() {
    let world = World::new(Setup {
        limit: Some(60),
        ..Setup::default()
    });
    world.register(phones(0..20));
    let messages = to_each(0..20).map(|message| Message {
        expires_at: message.id.created_at() + 6_000,
        ..message
    });
    world.send(messages);
    sleep(SECOND * 8).await;
    let tables = world.records.tables();
    assert_eq!(tables.deliveries.len(), 20);
    let expired = (Status::Expired, Some(Reason::Expired));
    let expired = tables
        .deliveries
        .iter()
        .filter(|(_, ended)| (ended.status, ended.reason) == expired);
    let expired: Vec<_> = expired.collect();
    assert!((13..=15).contains(&expired.len()), "{}", expired.len());
    for ((id, ..), ended) in expired {
        assert_eq!(waits(ended), [Reason::SpeedLimit]);
        assert_eq!((ended.tries, ended.took), (0, None));
        let after = ended.finished_at - id.created_at();
        assert!((6_000..7_100).contains(&after), "{after}");
    }
}

/// What waits only in memory has no reason that anybody can see, and cannot be cancelled or replaced.
#[tokio::test(start_paused = true)]
async fn a_low_limit_keeps_little_in_memory() {
    let messages: [fn(Range<usize>) -> Vec<Message>; 2] = [
        |users| to_each(users).collect(),
        |users| {
            users
                .step_by(1_000)
                .map(|first| to_all(first..first + 1_000))
                .collect()
        },
    ];
    for messages in messages {
        let world = World::new(Setup {
            limit: Some(600),
            ..Setup::default()
        });
        world.register(phones(0..3_000));
        let start = Instant::now();
        world.send(messages(0..3_000));
        for _ in 0..20 {
            sleep(SECOND).await;
            let tables = world.records.tables();
            let in_memory = 3_000 - tables.deliveries.len() - tables.waiting.len();
            assert!(in_memory <= 50, "{in_memory}");
            let mut reasons = tables.waiting.values().map(|row| row.reason);
            assert!(reasons.all(|reason| reason == Reason::SpeedLimit));
        }
        world.finish().await;
        assert_eq!(count_by_end(&world), all_accepted(3_000));
        // Nine in a second, because a tenth of the limit is for urgent messages.
        let took = start.elapsed().as_secs();
        assert!((330..345).contains(&took), "{took}");
        let tables = world.records.tables();
        let waits = tables.deliveries.values().map(|ended| waits(ended).len());
        assert!(waits.max().unwrap() <= 2);
    }
}

/// A connection finds out that they expired, between two looks at the outbox.
#[tokio::test(start_paused = true)]
async fn messages_that_expired_do_not_hold_back_others_of_the_app() {
    let world = World::new(Setup {
        limit: Some(60),
        ..Setup::default()
    });
    world.register(phones(0..5));
    world.register([device("eve", "phone", fcm("eve"))]);
    // The limit allows the next one after 1.1 seconds. The others fill the outbox, and expire before.
    world.send(to_each(0..1));
    sleep(SECOND / 2).await;
    world.send(to_each(1..5).map(|message| Message {
        expires_at: message.id.created_at() + 550,
        ..message
    }));
    sleep(Duration::from_millis(700)).await;
    let sent = world.send([message([user("eve")])]);
    let at = Time::now().millis;
    world.finish().await;
    let ended = world.ended(sent[0].id, "eve", "phone");
    assert_eq!(ended.finished_at - at, 50);
}

/// Its connection cannot take anything, so nobody else looks at those that wait for a moment.
#[tokio::test(start_paused = true)]
async fn a_message_expires_in_time_after_a_short_wait_for_its_provider() {
    let world = World::new(Setup::default());
    world.register(phones(0..2));
    world.send(to_each(0..1));
    world.finish().await;
    world.network.close(ProviderKind::Apns);
    let target = world.dispatcher.targets.all().remove(0);
    let retry_at = Instant::now() + SECOND;
    target.unreachable(SendError::Unreachable("refused"), retry_at);
    let short = message([user("1")]);
    let sent = world.send([Message {
        expires_at: short.id.created_at() + 5_000,
        ..short
    }]);
    sleep(SECOND * 10).await;
    let tables = world.records.tables();
    let name = (sent[0].id, "1".into(), "phone".into());
    let ended = tables.deliveries.get(&name).expect("it has expired");
    assert_eq!(ended.status, Status::Expired);
    let late = ended.finished_at - sent[0].expires_at;
    assert!((0..1_100).contains(&late), "{late}");
}

/// Two messages to one device around a short wait for its provider, in the order in which they go out.
/// The first one comes this long before the wait begins, or after that.
async fn order_around_a_short_wait(first_comes_before: bool, replace_id: Option<ReplaceId>) {
    let world = World::new(Setup::default());
    world.register(phones(0..2));
    world.send(to_each(1..2));
    world.finish().await;
    let with_key = || Message {
        replace_id,
        ..to_all(0..1)
    };
    let target = world.dispatcher.targets.all().remove(0);
    let begin_wait = || {
        let retry_at = Instant::now() + SECOND;
        target.unreachable(SendError::Unreachable("refused"), retry_at);
    };
    world.network.close(ProviderKind::Apns);
    if !first_comes_before {
        begin_wait();
    }
    let first = world.send([with_key()]);
    sleep(SECOND / 4).await;
    if first_comes_before {
        begin_wait();
    }
    sleep(SECOND / 4).await;
    let second = world.send([with_key()]);
    world.network.open(ProviderKind::Apns);
    world.finish().await;
    let requests = world.network.requests().into_iter().skip(1);
    let requests = Vec::from_iter(requests.map(|request| request.message));
    let both = [first[0].id, second[0].id];
    let is_replaced = replace_id.is_some() && requests == both[1..];
    let case = (first_comes_before, replace_id.is_some());
    assert!(requests == both || is_replaced, "{case:?} {requests:?}");
}

#[tokio::test(start_paused = true)]
async fn a_short_wait_does_not_turn_the_order_around() {
    for first_comes_before in [true, false] {
        for replace_id in [None, Some(ReplaceId([7; 16]))] {
            order_around_a_short_wait(first_comes_before, replace_id).await;
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_provider_that_asks_for_less_gets_nothing_for_a_while() {
    let world = World::new(Setup {
        streams: 10,
        ..Setup::default()
    });
    world.register(phones(0..100));
    world.network.reply("0", [Reply::Status(429)]);
    world.send(to_each(0..100));
    sleep(SECOND * 5).await;
    let sent = world.network.requests().len();
    assert!(sent <= 20, "{sent}");
    let rows: Vec<_> = {
        let tables = world.records.tables();
        tables.waiting.values().cloned().collect()
    };
    assert_eq!(rows.len(), 101 - sent);
    let is_right = |row: &records::WaitingRow| row.reason == Reason::ProviderThrottled;
    assert!(rows.iter().all(is_right));
    world.finish().await;
    assert_eq!(count_by_end(&world), all_accepted(100));
    // The first one after the pause goes alone.
    let requests = world.network.requests();
    let gap = requests[sent].at - requests[sent - 1].at;
    assert!((8_000..13_200).contains(&gap), "{gap}");
    assert!(requests[sent + 1].at - requests[sent].at >= 50);
}

#[tokio::test(start_paused = true)]
async fn a_provider_that_is_not_available_gets_nothing_until_it_asked_for() {
    let world = World::new(Setup::default());
    world.register(phones(0..2));
    world.network.reply("0", [Reply::RetryAfter(30)]);
    let sent = world.send(to_each(0..1));
    sleep(SECOND * 5).await;
    let later = world.send(to_each(1..2));
    world.finish().await;
    let requests = world.network.requests();
    let gap = requests[1].at - requests[0].at;
    assert!((30_000..38_000).contains(&gap), "{gap}");
    for (message, user) in [(&sent[0], "0"), (&later[0], "1")] {
        let ended = world.ended(message.id, user, "phone");
        assert_eq!(waits(&ended), [Reason::ProviderUnavailable]);
    }
}

/// A replace key changes nothing about that.
#[tokio::test(start_paused = true)]
async fn the_wait_for_a_limit_keeps_its_reason_when_the_provider_pauses() {
    for replace_id in [None, Some(ReplaceId([7; 16]))] {
        let world = World::new(Setup {
            limit: Some(600),
            ..Setup::default()
        });
        world.register(phones(0..60));
        let with_key = |message| Message {
            replace_id,
            ..message
        };
        let sent = world.send(to_each(0..60).map(with_key));
        sleep(Duration::from_millis(2_500)).await;
        world.network.always_reply(Some(Reply::RetryAfter(20)));
        sleep(SECOND).await;
        world.network.always_reply(None);
        let message = now_accepted(with_key(to_all(0..1)));
        let preview = world.dispatcher.preview(&message, 1).await.unwrap();
        let last = world.send_accepted([message].into_iter()).remove(0);
        world.finish().await;

        let waits_of = |number: usize| {
            let user = number.to_string();
            waits(&world.ended(sent[number].id, &user, "phone"))
        };
        // The first ten go out at once, and then nine in a second.
        let [limit, pause] = [Reason::SpeedLimit, Reason::ProviderUnavailable];
        assert_eq!(waits_of(0), []);
        assert_eq!(waits_of(25), [limit]);
        // In memory, and in the table until the target has room.
        assert_eq!(waits_of(35), [limit, pause]);
        assert_eq!(waits_of(41), [limit, pause]);
        let last = world.ended(last.id, "0", "phone");
        let entry = last.story.entries()[0].clone();
        let Verdict::Wait { until, reason } = preview.devices[0].verdict else {
            panic!("{preview:?}");
        };
        assert_eq!((entry.until, waits(&last)[0]), (Some(until), reason));
        assert_eq!(reason, pause);
    }
}

/// The provider answers a request from before with the time that it wants.
#[tokio::test(start_paused = true)]
async fn a_new_access_token_does_not_end_the_wait_that_a_provider_asked_for() {
    let world = World::new(Setup {
        latency: SECOND * 5,
        ..Setup::default()
    });
    world.register(phones(0..2));
    world.network.reply("0", [Reply::RetryAfter(60)]);
    world.send(to_each(0..1));
    sleep(SECOND).await;
    let access = world.dispatcher.hub.providers.access();
    let ready = access.watch(world.dispatcher.targets.all()[0].key());
    let ready = ready.borrow().clone();
    access.change(AccessState::Failed(Reason::ProviderUnreachable));
    sleep(SECOND * 9).await;
    let paused = || world.dispatcher.targets(&APP.into())[0].paused;
    let asked = paused().expect("the provider asked for it");
    assert_eq!(asked.1, Reason::ProviderUnavailable);
    access.change(ready.clone());
    sleep(SECOND * 2).await;
    assert_eq!(paused(), Some(asked));
    world.finish().await;

    // Without that, the messages go out as soon as there is one.
    access.change(AccessState::Failed(Reason::ProviderUnreachable));
    sleep(SECOND * 2).await;
    assert_eq!(paused().unwrap().1, Reason::ProviderUnreachable);
    access.change(ready);
    sleep(SECOND * 2).await;
    assert_eq!(paused(), None);
}

#[tokio::test(start_paused = true)]
async fn a_device_that_gets_too_much_waits_alone() {
    let world = World::new(Setup {
        has_push_services: true,
        ..Setup::default()
    });
    let browser = |user| {
        let endpoint = format!("https://push.example/{user}");
        device(user, "browser", web_push(&endpoint))
    };
    world.register(["ann", "ben"].map(browser));
    world
        .network
        .reply("push.example/ann", [Reply::Status(429)]);
    let first = world.send([message([user("ann")])]);
    sleep(SECOND).await;
    let second = world.send([message([user("ann"), user("ben")])]);
    sleep(SECOND).await;
    let ben = world.ended(second[0].id, "ben", "browser");
    assert_eq!(ben.status, Status::Accepted);
    world.finish().await;
    for (message, tries) in [(&first[0], 2), (&second[0], 1)] {
        let ann = world.ended(message.id, "ann", "browser");
        assert_eq!((ann.status, ann.tries), (Status::Accepted, tries));
        assert_eq!(waits(&ann), [Reason::ProviderThrottled]);
    }
}

#[tokio::test(start_paused = true)]
async fn a_push_service_that_nobody_knows_gets_little_memory() {
    let world = World::new(Setup {
        has_push_services: true,
        ..Setup::default()
    });
    world.network.close(ProviderKind::WebPush);
    let browsers = (0..1_000).map(|number| {
        let endpoint = format!("https://slow.example/{number}");
        device(&number.to_string(), "browser", web_push(&endpoint))
    });
    world.register(browsers);
    world.send([to_all(0..1_000)]);
    sleep(SECOND * 2).await;
    let used = world.dispatcher.hub.places.used().count;
    assert!(used <= 16, "{used}");
    world.network.open(ProviderKind::WebPush);
    world.finish().await;
    assert_eq!(count_by_end(&world), all_accepted(1_000));
}

#[tokio::test(start_paused = true)]
async fn devices_cannot_open_connections_to_any_number_of_push_services() {
    for (domain, most) in [("example", 192), ("push.services.mozilla.com", 64)] {
        let world = World::new(Setup {
            has_push_services: true,
            ..Setup::default()
        });
        let browsers = (0..300).map(|number| {
            let endpoint = format!("https://push-{number}.{domain}/x");
            device(&number.to_string(), "browser", web_push(&endpoint))
        });
        world.register(browsers);
        world.network.close(ProviderKind::WebPush);
        world.send([to_all(0..300)]);
        sleep(SECOND).await;
        assert_eq!(world.dispatcher.targets(&APP.into()).len(), most);
        world.network.open(ProviderKind::WebPush);
        world.finish().await;
        assert_eq!(count_by_end(&world), all_accepted(300));
        assert_eq!(world.dispatcher.targets(&APP.into()).len(), most);
        let tables = world.records.tables();
        let late = tables.deliveries.values().map(waits);
        let late: Vec<_> = late.filter(|waits| !waits.is_empty()).collect();
        assert_eq!(late.len(), 300 - most);
        let mut reasons = late.iter().flatten();
        assert!(reasons.all(|reason| *reason == Reason::ProviderBusy));
    }
}

#[tokio::test]
async fn the_metrics_count_the_seconds_of_the_configured_limit() {
    let collector = Collector::start().await;
    let telemetry = Telemetry::exported_to(&collector);
    tokio::time::pause();
    let world = World::new(Setup {
        limit: Some(600),
        metrics: telemetry.metrics(),
        ..Setup::default()
    });
    // As many as it has in memory at most.
    world.register(phones(0..40));
    // The first ten go out at once, and then nine in a second, so they need 3.3 seconds.
    world.send(to_each(0..40));
    world.finish().await;
    sleep(SECOND * 60).await;
    tokio::time::resume();
    telemetry.shutdown().await;
    let throttled = &collector.metrics()["sous_push.provider.throttled"].series;
    let expected = format!("app={APP} provider=apns reason=speed_limit 4");
    assert_eq!(Vec::from_iter(throttled), [&expected]);
}

/// The metric for a provider that cannot be reached for a minute, some seconds after that began. With
/// `has_message`, one comes shortly before the end, and no connection takes it.
async fn metric_of_a_pause(seconds: u32, has_message: bool) -> String {
    let collector = Collector::start().await;
    let telemetry = Telemetry::exported_to(&collector);
    tokio::time::pause();
    let world = World::new(Setup {
        metrics: telemetry.metrics(),
        ..Setup::default()
    });
    world.register(phones(0..1));
    world.send(to_each(0..1));
    world.finish().await;
    world.network.close(ProviderKind::Apns);
    let target = world.dispatcher.targets.all().remove(0);
    let retry_at = Instant::now() + SECOND * 60;
    target.unreachable(SendError::Unreachable("refused"), retry_at);
    sleep(SECOND * 59).await;
    if has_message {
        world.send(to_each(0..1));
    }
    sleep(SECOND * (seconds - 59)).await;
    tokio::time::resume();
    telemetry.shutdown().await;
    let paused = &collector.metrics()["sous_push.provider.paused"].series;
    Vec::from_iter(paused.iter().cloned()).join(", ")
}

#[tokio::test]
async fn a_pause_is_over_in_the_metrics_also_when_no_message_comes() {
    let series = "app=shop provider=apns reason=provider_unreachable";
    for (seconds, has_message, value) in [(59, false, 1), (62, false, 0), (62, true, 1)] {
        let metric = metric_of_a_pause(seconds, has_message).await;
        assert_eq!(
            metric,
            format!("{series} {value}"),
            "{seconds} {has_message}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_message_long_after_a_pause_is_no_failure_in_the_log() {
    let (logs, _guards) = Logs::collect();
    let world = World::new(Setup::default());
    world.register(phones(0..1));
    world.send(to_each(0..1));
    world.finish().await;
    let target = world.dispatcher.targets.all().remove(0);
    let retry_at = Instant::now() + SECOND * 60;
    target.unreachable(SendError::Unreachable("refused"), retry_at);
    sleep(SECOND * 600).await;
    world.send(to_each(0..1));
    world.finish().await;
    let lines = logs.lines();
    let outages = lines.iter().filter(|line| line.contains("outage"));
    assert_eq!(outages.count(), 1, "{lines:?}");
}

/// Nobody looks after a target that was closed to make room for another one.
#[tokio::test]
async fn the_metrics_forget_the_pause_of_a_push_service_that_was_closed() {
    let collector = Collector::start().await;
    let telemetry = Telemetry::exported_to(&collector);
    let world = World::stopped(Setup {
        metrics: telemetry.metrics(),
        ..Setup::default()
    });
    let provider: Arc<dyn Provider> = Arc::new(PushServices::new(""));
    let open = |number: usize| {
        let key = TargetKey {
            app: APP.into(),
            provider: ProviderKind::WebPush,
            scope: format!("https://push-{number}.example").into(),
        };
        let target = world.dispatcher.targets.open(&key, &provider);
        target.expect("there is room")
    };
    let target = open(0);
    let retry_at = Instant::now() + SECOND * 60;
    target.unreachable(SendError::Unreachable("refused"), retry_at);
    for number in 1..=192 {
        open(number);
    }
    assert!(world.dispatcher.targets.find(target.key()).is_none());
    telemetry.shutdown().await;
    let paused = &collector.metrics()["sous_push.provider.paused"].series;
    let expected = "app=shop provider=web_push reason=provider_unreachable 0";
    assert_eq!(*paused, [expected.to_owned()].into());
}

/// A connection found out that they expired, just before the target was closed.
#[tokio::test(start_paused = true)]
async fn a_closed_push_service_does_not_count_as_full() {
    let world = World::new(Setup {
        has_push_services: true,
        ..Setup::default()
    });
    world.network.close(ProviderKind::WebPush);
    let browser = |number: usize| {
        let endpoint = format!("https://slow.example/{number}");
        device(&number.to_string(), "browser", web_push(&endpoint))
    };
    world.register((0..64).map(browser));
    sleep(Duration::from_millis(500)).await;
    let short = to_all(0..64);
    world.send([Message {
        expires_at: short.id.created_at() + 5_000,
        ..short
    }]);
    let full = &world.dispatcher.hub.full;
    sleep(Duration::from_millis(4_990)).await;
    assert_eq!(full.load(Relaxed), 1);
    sleep(Duration::from_millis(20)).await;
    world.network.open(ProviderKind::WebPush);
    sleep(Duration::from_millis(10)).await;

    let provider: Arc<dyn Provider> = Arc::new(PushServices::new(""));
    let targets = &world.dispatcher.targets;
    let slow = targets.all().remove(0);
    for number in 0..192 {
        let key = TargetKey {
            scope: format!("https://push-{number}.example").into(),
            ..slow.key().clone()
        };
        targets.open(&key, &provider).expect("there is room");
    }
    assert!(targets.find(slow.key()).is_none());
    sleep(SECOND * 5).await;
    assert_eq!(count_by_end(&world).into_values().sum::<usize>(), 64);
    assert_eq!(full.load(Relaxed), 0);
}

#[tokio::test(start_paused = true)]
async fn a_newer_message_replaces_those_that_wait() {
    let world = World::new(Setup::default());
    world.register(phones(0..1));
    world.network.reply("0", [Reply::Status(503)]);
    let replacing = || Message {
        replace_id: Some(ReplaceId([7; 16])),
        ..message([user("0")])
    };
    let older = world.send([replacing()]);
    sleep(SECOND).await;
    let newer = world.send([replacing()]);
    world.finish().await;
    let end = |message: &Message| {
        let ended = world.ended(message.id, "0", "phone");
        (ended.status, ended.reason)
    };
    let replaced = (Status::Replaced, Some(Reason::ReplacedByNewer));
    assert_eq!(end(&older[0]), replaced);
    assert_eq!(end(&newer[0]), (Status::Accepted, None));
    assert_eq!(world.records.calls("replace_older"), 2);
}

/// Another node sent the newer ones. One of the messages finds that out only at its second try.
#[tokio::test(start_paused = true)]
async fn what_a_newer_message_replaces_is_not_sent() {
    let world = World::new(Setup::default());
    let devices = ["phone", "tablet"];
    world.register(devices.map(|id| device("ann", id, apns(id))));
    // The keys differ, because the newer one ends a delivery that waits.
    let with_key = |key, recipient| Message {
        replace_id: Some(ReplaceId([key; 16])),
        ..message([recipient])
    };
    let add_newer = |key: u8, device: &str| {
        let id = MessageId::first_at(Time::now().millis + 60_000).nth(key.into());
        let newer = ended("ann", device, Status::Accepted, None);
        let mut tables = world.records.tables();
        tables.replace_ids.insert(id, ReplaceId([key; 16]));
        let name = (id, "ann".into(), device.into());
        tables.deliveries.insert(name, newer);
    };
    world.network.reply("phone", [Reply::Status(503)]);
    let waited = world.send([with_key(1, user_device("ann", "phone"))]);
    let waited = &waited[0];
    sleep(SECOND).await;
    for (key, device) in [(1, "phone"), (2, "phone"), (3, "")] {
        add_newer(key, device);
    }
    let sent = world.send([2, 3].map(|key| with_key(key, user("ann"))));
    world.finish().await;

    let replaced = (Status::Replaced, Some(Reason::ReplacedByNewer));
    for (message, device, tries, end) in [
        (waited, "phone", 1, replaced),
        (&sent[0], "phone", 0, replaced),
        (&sent[0], "tablet", 1, (Status::Accepted, None)),
        (&sent[1], "phone", 0, replaced),
        (&sent[1], "tablet", 0, replaced),
    ] {
        let ended = world.ended(message.id, "ann", device);
        assert_eq!((ended.status, ended.reason), end, "{ended:?}");
        assert_eq!(ended.tries, tries);
    }
    assert_eq!(world.network.requests().len(), 2);
}

/// The tables know nothing about the newer ones here, because these have no result yet.
#[tokio::test(start_paused = true)]
async fn a_newer_message_on_its_way_replaces_the_others() {
    let world = World::new(Setup {
        streams: 1,
        latency: SECOND * 15,
        ..Setup::default()
    });
    let devices = ["phone", "tablet"];
    world.register(devices.map(|id| device("ann", id, apns(id))));
    world.register(phones(0..1));
    let with_key = |message| Message {
        replace_id: Some(ReplaceId([7; 16])),
        ..message
    };
    let statuses = |message: &Message| {
        let tables = world.records.tables();
        let ended = tables.deliveries.iter();
        let ended = ended.filter(|((id, ..), _)| *id == message.id);
        Vec::from_iter(ended.map(|((_, _, device), ended)| (device.to_string(), ended.status)))
    };
    let of = |device: &str, status| (device.to_owned(), status);

    // Those that a loader has at the same time.
    let [ann, phone] = [user("ann"), user_device("ann", "phone")];
    let sent = world.send([&ann, &phone, &phone].map(|to| with_key(message([to.clone()]))));
    world.finish().await;
    let ends = [
        of("phone", Status::Replaced),
        of("tablet", Status::Accepted),
    ];
    assert_eq!(statuses(&sent[0]), ends);
    assert_eq!(statuses(&sent[1]), [of("phone", Status::Replaced)]);
    assert_eq!(statuses(&sent[2]), [of("phone", Status::Accepted)]);

    // An older one that comes back after 10 seconds, when the only stream has the newer one.
    world.network.reply("phone", [Reply::Status(503)]);
    let older = world.send([with_key(message([phone.clone()]))]);
    sleep(SECOND).await;
    let newer = world.send([with_key(message([phone]))]);
    world.finish().await;
    assert_eq!(statuses(&older[0]), [of("phone", Status::Replaced)]);
    assert_eq!(statuses(&newer[0]), [of("phone", Status::Accepted)]);

    // An older one whose loader is busy, while an urgent one overtakes it.
    world.records.hold("load");
    world.send(to_each(0..1));
    sleep(SECOND).await;
    let older = world.send([with_key(message([ann]))]);
    let newer = world.send([with_key(urgent("ann"))]);
    sleep(SECOND).await;
    world.records.let_go("load");
    world.finish().await;
    let ends = |status| devices.map(|device| of(device, status));
    assert_eq!(statuses(&older[0]), ends(Status::Replaced));
    assert_eq!(statuses(&newer[0]), ends(Status::Accepted));
}

/// A newer message could go out meanwhile, and only the loader finds that out.
#[tokio::test(start_paused = true)]
async fn a_message_with_a_replace_key_never_waits_only_in_memory() {
    let world = World::new(Setup::default());
    world.register(phones(0..4));
    for address in ["0", "1"] {
        world.network.reply(address, [Reply::RetryAfter(1)]);
    }
    let mut sent = Vec::new();
    // The answers for the first two pause the provider, and the others come during the pause.
    for first in [0, 2] {
        let with_key = Message {
            replace_id: Some(ReplaceId([7; 16])),
            ..to_all(first..first + 1)
        };
        sent.extend(world.send([with_key, to_all(first + 1..first + 2)]));
        sleep(SECOND / 2).await;
    }
    let waiting = Vec::from_iter(world.records.tables().waiting.keys().map(|(id, ..)| *id));
    assert_eq!(waiting, [sent[0].id, sent[2].id]);
    world.finish().await;
    assert_eq!(count_by_end(&world), all_accepted(4));
}

#[tokio::test(start_paused = true)]
async fn a_long_wait_for_a_provider_is_one_event() {
    let config = Config::for_tests("/unused".as_ref());
    let world = World::new(Setup {
        events: EventBuilder::new(&config.apps, &config.webhooks),
        ..Setup::default()
    });
    world.register(phones(0..2));
    // Waits of 10 and 20 seconds, and for the first one also of 40 and 80 seconds.
    world.network.reply("0", [Reply::Status(503); 4]);
    world.network.reply("1", [Reply::Status(503); 2]);
    world.send(to_each(0..2));
    world.finish().await;
    assert_eq!(count_by_end(&world), all_accepted(2));
    assert_eq!(world.records.tables().events, 1);
}

#[tokio::test(start_paused = true)]
async fn a_user_with_more_devices_than_fit_into_memory_gets_them_all() {
    let world = World::new(Setup {
        streams: 1_000,
        ..Setup::default()
    });
    let phones = (0..9_000).map(|number| {
        let name = number.to_string();
        device("ann", &name, apns(&name))
    });
    world.register(phones.chain([device("ben", "phone", fcm("b"))]));
    world.send([message([user("ann")]), message([user("ben")])]);
    world.finish().await;
    assert_eq!(count_by_end(&world), all_accepted(9_001));
}

/// The devices of the recipients are in memory only while the loader decides about them. A place of
/// one that gets nothing has to be free for the next recipient.
#[tokio::test(start_paused = true)]
async fn devices_that_get_nothing_do_not_use_up_the_memory() {
    let removed = |user: usize, id: usize| Device {
        address: None,
        removed: Some((0, Reason::Unregistered.into())),
        ..device(&user.to_string(), &format!("old-{id}"), apns("x"))
    };
    let active =
        |user: usize, id: usize| device(&user.to_string(), &format!("new-{id}"), apns("x"));
    let expired = (Status::Expired, Some(Reason::Expired));
    let all_removed = (Status::Failed, Some(Reason::AllDevicesRemoved));
    // With as many devices as a user can have, 80 of them have more than fit into memory.
    for (count_removed, count_active, lifetime, end) in [
        (100, 0, 3_600_000, all_removed),
        (100, 1, 3_600_000, (Status::Accepted, None)),
        (0, 100, 1_000, expired),
    ] {
        let world = World::new(Setup::default());
        for user in 0..80 {
            world.register((0..count_removed).map(|id| removed(user, id)));
            world.register((0..count_active).map(|id| active(user, id)));
        }
        world.register([device("ann", "phone", apns("a"))]);
        world.records.hold("load");
        let to_users = to_all(0..80);
        world.send([Message {
            expires_at: to_users.id.created_at() + lifetime,
            ..to_users
        }]);
        sleep(SECOND * 2).await;
        world.records.let_go("load");
        sleep(SECOND * 30).await;
        let used = world.dispatcher.hub.places.used().count;
        let ends = count_by_end(&world);
        assert_eq!(ends, [(end, 80)].into(), "{used} places in use");
        let sent = world.send([message([user("ann")])]);
        sleep(SECOND).await;
        let ann = world.ended(sent[0].id, "ann", "phone");
        assert_eq!(ann.status, Status::Accepted);
        let used = world.dispatcher.hub.places.used().count;
        assert_eq!(used, 0);
    }
}

#[tokio::test(start_paused = true)]
async fn many_slow_push_services_leave_room_for_others() {
    let world = World::new(Setup {
        has_push_services: true,
        ..Setup::default()
    });
    world.network.close(ProviderKind::WebPush);
    let browsers = (0..20_000).map(|number| {
        let endpoint = format!("https://slow-{}.example/{number}", number % 200);
        device(&number.to_string(), "browser", web_push(&endpoint))
    });
    world.register(browsers.chain([device("ann", "phone", apns("a"))]));
    for first in (0..20_000).step_by(1_000) {
        world.send([to_all(first..first + 1_000)]);
    }
    sleep(SECOND * 2).await;
    let sent = world.send([message([user("ann")])]);
    sleep(Duration::from_millis(100)).await;
    let ann = world.ended(sent[0].id, "ann", "phone");
    assert_eq!(ann.status, Status::Accepted);
}

/// As many as can have connections, and each has all that it can have.
#[tokio::test(start_paused = true)]
async fn many_slow_push_services_do_not_fill_the_memory_together() {
    let world = World::new(Setup {
        has_push_services: true,
        ..Setup::default()
    });
    world.network.close(ProviderKind::WebPush);
    let browsers = (0..192 * 64).map(|number| {
        let endpoint = format!("https://slow-{}.example/{number}", number / 64);
        device(&number.to_string(), "browser", web_push(&endpoint))
    });
    world.register(browsers.chain([device("ann", "phone", apns("a"))]));
    world.send([to_all(0..192 * 64)]);
    sleep(SECOND).await;
    let sent = world.send([message([user("ann")])]);
    sleep(SECOND).await;
    let ann = world.ended(sent[0].id, "ann", "phone");
    assert_eq!(ann.status, Status::Accepted);
}

/// With the real clock, because only that works with several threads.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nothing_is_lost_when_threads_work_on_the_same_messages() {
    let world = World::new(Setup {
        latency: Duration::ZERO,
        ..Setup::default()
    });
    let devices = (0..30).map(|user| {
        let name = user.to_string();
        let address = if user % 2 == 0 {
            apns(&name)
        } else {
            fcm(&name)
        };
        device(&name, "phone", address)
    });
    world.register(devices);
    for _ in 0..1_000 {
        for address in ["0", "1", "2"] {
            world.network.reply(address, [Reply::Status(503)]);
        }
    }
    for address in ["3", "4"] {
        world.network.reply(address, [Reply::Status(410)]);
    }
    for _ in 0..50 {
        world.send((0..20).map(|_| to_all(0..30)));
    }
    let is_waiting = |open: &records::OpenMessage| open.lease.is_none() && open.due_at.is_none();
    let all_wait = async {
        while !world.records.tables().open.values().all(is_waiting) {
            sleep(Duration::from_millis(5)).await;
        }
    };
    timeout(SECOND * 9, all_wait).await.unwrap();
    let tables = world.records.tables();
    assert_eq!(tables.waiting.len(), 3_000);
    assert_eq!(tables.deliveries.len(), 27_000);
}

#[tokio::test(start_paused = true)]
async fn frequency_limits_batch_campaign_dedup_urgent_and_preview() {
    use crate::{
        config::{LimitConfig, LimitPeriod},
        message::InCampaign,
        model::{CampaignId, Urgency},
        rules::AppRules,
    };

    let mut app_rules = AppRules::default();
    app_rules.limits.push(LimitConfig {
        name: "hourly".into(),
        category: Some("news".into()),
        messages: NonZeroU32::new(3).unwrap(),
        per: LimitPeriod::Hour,
    });
    let world = World::new(Setup {
        rules: Rules::default().with_app(APP, app_rules),
        ..Setup::default()
    });
    world.register([
        device("ann", "phone", apns("a1")),
        device("bob", "d1", apns("b1")),
        device("bob", "d2", apns("b2")),
        device("bob", "d3", apns("b3")),
    ]);

    // 1. Preview never mutates counters.
    let mut news_ann = message([user("ann")]);
    news_ann.category = Some("news".into());
    for _ in 0..5 {
        let preview = world.dispatcher.preview(&news_ann, 10).await.unwrap();
        assert_eq!(preview.counts.send, 1);
    }
    assert!(world.records.tables().counters.is_empty());

    // 2. 1,000 messages for one user in one batch: first 3 accepted, 997 skipped as limit_reached.
    let batch: Vec<Message> = (0..1_000)
        .map(|_| {
            let mut m = message([user("ann")]);
            m.category = Some("news".into());
            m
        })
        .collect();
    let sent = world.send(batch);
    world.finish().await;
    let mut accepted = 0;
    let mut limited = 0;
    for msg in &sent {
        let ended = world.ended(msg.id, "ann", "phone");
        match (ended.status, ended.reason) {
            (Status::Accepted, None) => accepted += 1,
            (Status::Skipped, Some(Reason::LimitReached)) => limited += 1,
            other => panic!("unexpected outcome: {other:?}"),
        }
    }
    assert_eq!(accepted, 3);
    assert_eq!(limited, 997);

    // 3. Preview now predicts limit_reached without changing the counter.
    let preview = world.dispatcher.preview(&news_ann, 10).await.unwrap();
    assert_eq!(preview.counts.skip, 1);
    assert_eq!(preview.counts.reasons.get(&Reason::LimitReached), Some(&1));

    // 4. Urgent message bypasses limits completely.
    let mut urgent_news = message([user("ann")]);
    urgent_news.urgency = Urgency::Urgent;
    urgent_news.lane = Lane::Urgent;
    urgent_news.category = Some("news".into());
    let urgent_sent = world.send([urgent_news]);
    world.finish().await;
    assert_eq!(
        world.ended(urgent_sent[0].id, "ann", "phone").status,
        Status::Accepted
    );

    // 5. Campaign with 3 devices of 1 user (`bob`) counts ONCE for `bob`.
    let mut camp = message([
        user_device("bob", "d1"),
        user_device("bob", "d2"),
        user_device("bob", "d3"),
    ]);
    camp.lane = Lane::Campaign;
    camp.category = Some("news".into());
    camp.campaign = Some(InCampaign {
        id: CampaignId::new(),
        part: 0,
        batch: 0,
    });
    world.send([camp]);
    world.finish().await;
    let bob_count = world.records.tables().counters
        [&(APP.into(), Box::from("bob"), Box::from("limit:hourly"))]
        .count;
    assert_eq!(bob_count, 1);
}

#[tokio::test(start_paused = true)]
async fn grouping_combines_messages_replaces_earlier_waits_and_renders_multilingual_count() {
    use crate::{config::GroupingConfig, message::Options, model::ReplaceId, rules::AppRules};

    let app_rules = AppRules {
        grouping: Some(GroupingConfig {
            window: Duration::from_secs(30),
            text: BTreeMap::from([
                ("en".into(), "{{ count }} new messages".into()),
                ("de".into(), "{{ count }} neue Nachrichten".into()),
            ]),
        }),
        ..AppRules::default()
    };
    let world = World::new(Setup {
        rules: Rules::default().with_app(APP, app_rules),
        ..Setup::default()
    });
    let mut phone = device("ann", "phone", apns("a1"));
    phone.language = Some("de-CH".into());
    world.register([phone]);

    let make_grouped = |text: &str| {
        let mut msg = message([user("ann")]);
        msg.content.text = Some(text.into());
        msg.replace_id = Some(ReplaceId::of_group(&APP.into(), "chat-12"));
        msg.options = Some(Box::new(Options {
            group: Some("chat-12".into()),
            ..Options::default()
        }));
        msg
    };

    // First message sends immediately with original text (no `grouped` field).
    let m1 = world.send([make_grouped("First")]);
    sleep(SECOND).await;
    assert_eq!(
        world.ended(m1[0].id, "ann", "phone").status,
        Status::Accepted
    );
    let reqs = world.network.requests();
    assert_eq!(reqs.len(), 1);
    let first_body: serde_json::Value = serde_json::from_slice(&reqs[0].body).unwrap();
    assert!(first_body["grouped"].is_null());

    // Second message waits for the grouping window; preview agrees without mutating.
    let preview2 = world
        .dispatcher
        .preview(&make_grouped("Preview"), 10)
        .await
        .unwrap();
    assert_eq!(preview2.counts.wait, 1);
    assert_eq!(preview2.counts.reasons.get(&Reason::Grouping), Some(&1));

    let m2 = world.send([make_grouped("Second")]);
    sleep(SECOND * 5).await;
    assert!(!world.records.tables().waiting.is_empty());

    // Third message replaces m2 with `Reason::Combined` and waits until the end of the window.
    let m3 = world.send([make_grouped("Third")]);
    sleep(SECOND).await;
    let ended2 = world.ended(m2[0].id, "ann", "");
    assert_eq!(ended2.status, Status::Replaced);
    assert_eq!(ended2.reason, Some(Reason::Combined));

    // When the 30 s window ends, m3 sends with grouped = 3 and German language ("de").
    world.finish().await;
    assert_eq!(
        world.ended(m3[0].id, "ann", "phone").status,
        Status::Accepted
    );
    let reqs = world.network.requests();
    assert_eq!(reqs.len(), 2);
    let grouped_body: serde_json::Value = serde_json::from_slice(&reqs[1].body).unwrap();
    assert_eq!(grouped_body["grouped"], 3);
    assert_eq!(grouped_body["language"], "de");
}

#[tokio::test(start_paused = true)]
async fn only_when_needed_waits_and_skips_a_user_who_is_online_at_its_end() {
    use crate::{
        config::OnlyWhenNeededConfig, decision::Verdict, message::Options, rules::AppRules,
        store::UserRow,
    };

    let app_rules = AppRules {
        only_when_needed: Some(OnlyWhenNeededConfig {
            wait: SECOND * 10,
            online_for: SECOND * 120,
            realtime_secrets: None,
        }),
        ..AppRules::default()
    };
    let world = World::new(Setup {
        rules: Rules::default().with_app(APP, app_rules),
        ..Setup::default()
    });
    world.register([
        device("ann", "phone", apns("a1")),
        device("bob", "phone", apns("b1")),
        device("cat", "phone", apns("c1")),
    ]);
    let online = |user: &str, holds_until| {
        let row = UserRow {
            app: APP.into(),
            user: user.into(),
            preferences: BTreeMap::new(),
            online: Some(true),
            status_at: Some(0),
            online_until: Some(holds_until),
            clears: Vec::new(),
        };
        let name = (APP.into(), user.into());
        world.records.tables().users.insert(name, row);
    };
    let mut asked = message(["ann", "bob", "cat"].map(user));
    asked.options = Some(Box::new(Options {
        only_when_needed: true,
        ..Options::default()
    }));
    let now = Time::now().millis;
    // What was said about the last one is too old when the wait ends.
    online("cat", now + 5_000);

    let asked = now_accepted(asked);
    let preview = world.dispatcher.preview(&asked, 10).await.unwrap();
    let until = asked.id.created_at() + 10_000;
    for device in &preview.devices {
        let reason = Reason::WaitingForUser;
        assert_eq!(device.verdict, Verdict::Wait { until, reason });
    }
    let sent = world.send_accepted([asked].into_iter());
    sleep(SECOND * 5).await;
    assert!(world.network.requests().is_empty());
    assert_eq!(world.records.tables().waiting.len(), 3);
    // Comes while the message waits.
    online("ann", now + 60_000);
    let preview = world.dispatcher.preview(&sent[0], 10).await.unwrap();
    assert_eq!(preview.counts.wait, 3);

    world.finish().await;
    let ann = world.ended(sent[0].id, "ann", "");
    let end = (ann.status, ann.reason);
    assert_eq!(end, (Status::Skipped, Some(Reason::UserOnline)));
    assert!(ann.finished_at >= until);
    for user in ["bob", "cat"] {
        let ended = world.ended(sent[0].id, user, "phone");
        assert_eq!(ended.status, Status::Accepted);
    }
    assert_eq!(world.network.requests().len(), 2);
}

/// A world whose app clears notifications everywhere, and what `ann` has read.
fn clearing_world(clears: Vec<(ReplaceId, Millis)>) -> World {
    use crate::{config::ClearEverywhereConfig, rules::AppRules, store::UserRow};

    let app_rules = AppRules {
        clear_everywhere: Some(ClearEverywhereConfig {
            silent_updates: true,
        }),
        ..AppRules::default()
    };
    let world = World::new(Setup {
        rules: Rules::default().with_app(APP, app_rules),
        ..Setup::default()
    });
    let row = UserRow {
        app: APP.into(),
        user: "ann".into(),
        preferences: BTreeMap::new(),
        online: None,
        status_at: None,
        online_until: None,
        clears,
    };
    let name = (APP.into(), "ann".into());
    world.records.tables().users.insert(name, row);
    world
}

/// What the notification of a request clears.
fn cleared(request: &network::Request) -> Vec<String> {
    let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
    let list = body["clear"].as_array();
    let ids = list.into_iter().flatten().map(|id| id.as_str().unwrap());
    ids.map(Into::into).collect()
}

#[tokio::test(start_paused = true)]
async fn a_notification_clears_what_the_user_has_read() {
    let now = Time::now().millis;
    let read = ReplaceId([1; 16]);
    let old = (ReplaceId([2; 16]), now - 86_400_000);
    let world = clearing_world(vec![(read, now), old]);
    world.register([
        device("ann", "phone", apns("a1")),
        device("ann", "tablet", apns("a2")),
        device("ben", "phone", apns("b1")),
    ]);
    world.send([message([user("ann"), user("ben")])]);
    world.finish().await;
    let mut requests = world.network.requests();
    requests.sort_by(|one, other| one.address.cmp(&other.address));
    let ids: Vec<_> = requests.iter().map(cleared).collect();
    assert_eq!(ids, [vec![read.text()], vec![read.text()], Vec::new()]);
    assert_eq!(world.records.calls("load_users"), 1);
    assert_eq!(world.records.calls("forget_clears"), 0);
}

#[tokio::test(start_paused = true)]
async fn news_with_the_same_key_is_shown_and_not_cleared_again() {
    let now = Time::now().millis;
    let (key, other) = (ReplaceId([1; 16]), ReplaceId([2; 16]));
    let world = clearing_world(vec![(key, now - 1), (other, now - 1)]);
    world.register([device("ann", "phone", apns("a1"))]);
    let news = Message {
        replace_id: Some(key),
        ..message([user("ann")])
    };
    // The second one goes out with it, so it must not take it away.
    world.send([news, message([user("ann")])]);
    world.finish().await;
    let requests = world.network.requests();
    assert_eq!(requests.len(), 2);
    for request in &requests {
        assert_eq!(cleared(request), [other.text()]);
    }
    let left = |world: &World| {
        let tables = world.records.tables();
        tables.users[&(APP.into(), "ann".into())].clears.clone()
    };
    assert_eq!(left(&world), [(other, now - 1)]);

    // A failure to forget it stops nothing.
    world
        .records
        .tables()
        .users
        .values_mut()
        .for_each(|row| row.clears = vec![(key, now - 1)]);
    world.records.fail("forget_clears", 1, Failure::NotStored);
    let sent = world.send([Message {
        replace_id: Some(key),
        ..message([user("ann")])
    }]);
    world.finish().await;
    let ended = world.ended(sent[0].id, "ann", "phone");
    assert_eq!(ended.status, Status::Accepted);
    assert_eq!(left(&world), [(key, now - 1)]);
}

#[tokio::test(start_paused = true)]
async fn a_message_that_was_read_while_a_device_waited_ends() {
    let world = clearing_world(Vec::new());
    world.register([
        device("ann", "phone", apns("a1")),
        device("ann", "tablet", fcm("a2")),
    ]);
    world.network.reply("a2", [Reply::RetryAfter(600)]);
    let sent = world.send([message([user("ann")])]);
    sleep(SECOND * 5).await;
    assert_eq!(world.records.tables().waiting.len(), 1);
    // As when a node held the message, so that the report could not end it.
    let clears = vec![(sent[0].replaces(), Time::now().millis)];
    world
        .records
        .tables()
        .users
        .values_mut()
        .for_each(|row| row.clears = clears.clone());
    let preview = world.dispatcher.preview(&sent[0], 10).await.unwrap();
    assert_eq!(preview.counts.reasons, [(Reason::AlreadyRead, 1)].into());
    assert_eq!(preview.counts.send, 0);
    world.finish().await;
    let tablet = world.ended(sent[0].id, "ann", "tablet");
    let end = (tablet.status, tablet.reason);
    assert_eq!(end, (Status::Skipped, Some(Reason::AlreadyRead)));
    assert_eq!(world.network.count_sent(sent[0].id), 2);
}

/// Apple allows few silent updates, which says nothing about notifications.
#[tokio::test(start_paused = true)]
async fn too_many_silent_updates_do_not_hold_back_a_notification() {
    let world = World::new(Setup::default());
    world.register([device("ann", "phone", apns("a1"))]);
    world.network.reply("a1", [Reply::Status(423)]);
    let silent = world.send([silent_message()]);
    sleep(SECOND).await;
    let shown = world.send([message([user("ann")])]);
    sleep(SECOND).await;
    let shown = world.ended(shown[0].id, "ann", "phone");
    assert_eq!((shown.status, shown.tries), (Status::Accepted, 1));
    assert!(waits(&shown).is_empty());
    world.finish().await;
    let silent = world.ended(silent[0].id, "ann", "phone");
    assert_eq!((silent.status, silent.tries), (Status::Accepted, 2));

    // One that is shown says something about the others.
    world.network.reply("a1", [Reply::Status(423)]);
    world.send([message([user("ann")])]);
    sleep(SECOND).await;
    let next = world.send([message([user("ann")])]);
    world.finish().await;
    let next = world.ended(next[0].id, "ann", "phone");
    assert_eq!(waits(&next), [Reason::DeviceThrottled]);
}
