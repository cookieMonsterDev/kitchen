//! A node that loses its lease, its database or its connections, or that stops.

use super::*;
use crate::{
    dispatch::{Records, budget::Size},
    model::{Platform, ReplaceId},
    store::{
        Chore, Held, MessageSummary, NewMessage, Partial, Registration, Results, Store,
        testing::TestDatabase,
    },
    story::Entry,
    testing::ended,
};

/// Whether nothing is in memory any more.
fn is_empty(world: &World) -> bool {
    let places = &world.dispatcher.hub.places;
    let intake = &world.dispatcher.intake.budget;
    let begun = &world.dispatcher.begun;
    if world.shutdown.stop.is_cancelled() {
        // Nothing looks after them any more.
        begun.clean_up();
    }
    let begun = begun.count();
    ([places.used(), intake.used()], begun) == ([Size::default(); 2], 0)
}

/// The addresses that got more than one request.
fn repeated(world: &World) -> usize {
    let mut addresses = world.network.addresses();
    let count = addresses.len();
    addresses.sort_unstable();
    addresses.dedup();
    count - addresses.len()
}

#[tokio::test(start_paused = true)]
async fn a_lost_lease_frees_the_memory_and_no_result_of_before_is_stored() {
    let world = World::new(Setup {
        streams: 10,
        ..Setup::default()
    });
    world.register(phones(0..1_200));
    world.send(to_each(0..200));
    world.send([to_all(200..1_200)]);
    sleep(Duration::from_millis(130)).await;
    let lease = world.records.lease();
    let node = lease.node();
    lease.lose();
    let stored = world.records.tables().deliveries.len();
    assert!((1..=20).contains(&stored), "{stored}");
    let over = world.records.tables().finished.len();
    sleep(SECOND * 3).await;
    assert!(is_empty(&world));
    assert_eq!(world.records.tables().deliveries.len(), stored);

    world.records.free_rows_of(node);
    world.finish().await;
    assert_eq!(count_by_end(&world), all_accepted(1_200));
    // Those that had a request or an answer, but no result in the table yet.
    let repeated = repeated(&world);
    assert!(repeated <= 30, "{repeated} went out twice");
    let tables = world.records.tables();
    let stories = tables.finished.values().map(|(_, story)| story.entries());
    let was_stopped = |entry: &Entry| entry.reason == Some(Reason::NodeStopped.into());
    let stopped = stories.filter(|entries| entries.first().is_some_and(was_stopped));
    assert_eq!(stopped.count(), 201 - over);
}

#[tokio::test(start_paused = true)]
async fn a_node_that_cannot_renew_its_lease_begins_no_request() {
    let world = World::new(Setup {
        lease: SECOND * 30,
        ..Setup::default()
    });
    world.register(phones(0..20));
    world.network.close(ProviderKind::Apns);
    world.send(to_each(0..10));
    sleep(SECOND * 21).await;
    world.network.open(ProviderKind::Apns);
    assert_eq!(
        world.reserve(Lane::Urgent, 1).err(),
        Some(Reason::ServerBusy)
    );
    world.send(to_each(10..20));
    sleep(SECOND * 5).await;
    assert!(world.network.requests().is_empty());
    assert_eq!(world.records.calls("take_messages"), 0);

    let lease = world.records.lease();
    let node = lease.node();
    lease.lose();
    // Its caller read the number before that.
    let reservation = world
        .dispatcher
        .reserve(node, &APP.into(), Lane::Urgent, 1, 1);
    assert_eq!(reservation.err(), Some(Reason::ServerBusy));
    world.records.free_rows_of(node);
    world.finish().await;
    assert_eq!(count_by_end(&world), all_accepted(20));
    assert_eq!(world.network.requests().len(), 20);
}

#[tokio::test(start_paused = true)]
async fn messages_that_a_lost_node_accepted_are_left_to_the_table() {
    let world = World::new(Setup::default());
    world.register(phones(0..1));
    let sent: Vec<_> = to_each(0..1).map(now_accepted).map(Arc::new).collect();
    let node = world.records.lease().node();
    let reservation = world.reserve(Lane::Direct, 1).unwrap();
    world.records.accept(&sent[0], Ok(node));
    world.records.lease().lose();
    world.dispatcher.send(sent, reservation);
    sleep(SECOND * 5).await;
    assert!(is_empty(&world));
    assert!(world.network.requests().is_empty());
    world.records.free_rows_of(node);
    world.finish().await;
    assert_eq!(world.network.requests().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_message_goes_on_together_with_its_deliveries_that_wait() {
    let world = World::new(Setup::default());
    world.register([
        device("0", "phone", apns("0")),
        device("1", "phone", fcm("1")),
        device("2", "phone", apns("2")),
    ]);
    world.network.reply("0", [Reply::Status(503)]);
    world.network.close(ProviderKind::Fcm);
    let sent = world.send([to_all(0..2)]);
    sleep(SECOND).await;
    assert_eq!(world.records.tables().waiting.len(), 1);
    let lease = world.records.lease();
    let node = lease.node();
    lease.lose();
    world.network.open(ProviderKind::Fcm);

    // The loader is busy until both are in memory.
    world.records.hold("load");
    world.send(to_each(2..3));
    world.records.free_rows_of(node);
    sleep(SECOND * 60).await;
    assert_eq!(world.records.calls("take_messages"), 1);
    assert_eq!(world.records.calls("take_waiting"), 1);
    world.records.let_go("load");
    world.finish().await;
    assert_eq!(count_by_end(&world), all_accepted(3));
    assert_eq!(world.ended(sent[0].id, "0", "phone").tries, 2);
}

const ALL_CALLS: [&str; 8] = [
    "load",
    "handled_before",
    "replace_older",
    "record",
    "remove_gone",
    "next_due",
    "take_messages",
    "take_waiting",
];

const UNCONFIRMED: [Failure; 2] = [
    Failure::Unconfirmed { is_stored: true },
    Failure::Unconfirmed { is_stored: false },
];

/// Sends messages that need every call: new ones and some from the table, one of them with a result, one
/// that replaces older ones, a gone address, and one that waits for a while. Every request has to be
/// the only one for its answer.
async fn use_every_call(world: &World) {
    world.register(phones(0..13));
    world.network.reply("1", [Reply::Status(410)]);
    world.network.reply("2", [Reply::Status(503)]);
    world.send(to_each(0..2));
    world.send([to_all(2..5)]);
    world.send([Message {
        replace_id: Some(ReplaceId([7; 16])),
        ..to_all(5..6)
    }]);
    for message in to_each(6..11) {
        let message = Arc::new(now_accepted(message));
        world.records.accept(&message, Err(Reason::ServerBusy));
    }
    let partial = Arc::new(now_accepted(to_all(11..13)));
    world.records.accept_partial(&partial);
    world.dispatcher.wake();
    world.finish().await;
    let mut expected = all_accepted(12);
    expected.insert((Status::Failed, Some(Reason::DeviceGone)), 1);
    assert_eq!(count_by_end(world), expected);
    assert_eq!(world.network.requests().len(), 13);
    // It can still ask whether the last results are there.
    sleep(SECOND * 5).await;
    assert!(is_empty(world));
}

#[tokio::test(start_paused = true)]
async fn nothing_is_lost_or_sent_twice_when_the_database_fails_for_a_while() {
    for call in ALL_CALLS {
        let world = World::new(Setup::default());
        world.records.fail(call, 4, Failure::NotStored);
        use_every_call(&world).await;
        assert!(world.records.calls(call) >= 5, "{call}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_table_that_always_fails_does_not_hold_back_the_others() {
    let world = World::new(Setup::default());
    world.register(phones(0..2));
    world.network.reply("0", [Reply::Status(503)]);
    let waiting = world.send(to_each(0..1));
    sleep(SECOND).await;
    let calls = usize::MAX;
    world
        .records
        .fail("take_messages", calls, Failure::NotStored);
    let urgent = Arc::new(now_accepted(urgent("1")));
    world.records.accept(&urgent, Err(Reason::ServerBusy));
    sleep(SECOND * 60).await;
    let ended = world.ended(waiting[0].id, "0", "phone");
    assert_eq!((ended.status, ended.tries), (Status::Accepted, 2));
    world.records.stop_failing();
    world.finish().await;
    assert_eq!(count_by_end(&world), all_accepted(2));
}

#[tokio::test(start_paused = true)]
async fn results_are_stored_once_when_their_commit_has_no_answer() {
    for failure in UNCONFIRMED {
        for times in 1..6 {
            let world = World::new(Setup::default());
            world.records.fail("record", times, failure);
            use_every_call(&world).await;
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_database_that_fails_does_not_stop_what_is_in_memory() {
    let world = World::new(Setup::default());
    world.register(phones(0..20));
    world.records.hold("record");
    world.records.hold("next_due");
    for number in 0..20 {
        world.send(to_each(number..number + 1));
        sleep(SECOND).await;
    }
    assert_eq!(world.network.requests().len(), 20);
    world.records.let_go("record");
    world.finish().await;
    assert_eq!(count_by_end(&world), all_accepted(20));
}

#[tokio::test(start_paused = true)]
async fn results_of_a_message_do_not_wait_for_a_slow_device() {
    let world = World::new(Setup::default());
    world.register([
        device("ann", "phone", apns("a")),
        device("ann", "tablet", fcm("b")),
    ]);
    world.network.close(ProviderKind::Fcm);
    let sent = world.send([message([user("ann")])]);
    sleep(Duration::from_millis(500)).await;
    assert!(world.records.tables().deliveries.is_empty());
    sleep(SECOND).await;
    let fast = world.ended(sent[0].id, "ann", "phone");
    assert_eq!(fast.status, Status::Accepted);
    assert_eq!(world.records.tables().open.len(), 1);
    world.network.open(ProviderKind::Fcm);
    world.finish().await;
    assert_eq!(count_by_end(&world), all_accepted(2));
    assert_eq!(world.records.calls("record"), 2);
}

#[tokio::test(start_paused = true)]
async fn a_stop_gives_back_what_was_not_sent_and_the_next_node_sends_only_that() {
    let mut world = World::new(Setup {
        streams: 10,
        ..Setup::default()
    });
    world.register(phones(0..3_000));
    world.send(to_each(0..100));
    world.send([to_all(100..1_100)]);
    for first in (1_100..3_000).step_by(100) {
        world.send(to_each(first..first + 100));
    }
    sleep(Duration::from_millis(120)).await;
    let took = world.stop().await;
    assert!(took <= Duration::from_millis(60), "{took:?}");
    assert!(is_empty(&world));
    let sent = world.network.requests().len();
    assert!((20..=40).contains(&sent), "{sent}");
    {
        let tables = world.records.tables();
        assert_eq!(tables.deliveries.len(), sent);
        assert!(tables.open.values().all(|open| open.lease.is_none()));
        assert!(tables.waiting.is_empty());
        let reasons = tables.open.values().map(|open| &open.story.entries()[0]);
        let mut reasons = reasons.map(|entry| entry.reason.clone());
        assert!(reasons.all(|reason| reason == Some(Reason::ServerRestarted.into())));
    }
    let reservation = world.reserve(Lane::Urgent, 1);
    assert_eq!(reservation.err(), Some(Reason::ServerRestarted));

    let world = world.restarted();
    world.finish().await;
    assert_eq!(count_by_end(&world), all_accepted(3_000));
    assert_eq!(world.network.requests().len(), 3_000);
}

/// The API stores messages at this moment, and hands them over after that.
#[tokio::test(start_paused = true)]
async fn a_stop_waits_for_messages_that_are_being_accepted() {
    let mut world = World::new(Setup::default());
    world.register(phones(0..1));
    let sent = Arc::new(now_accepted(to_all(0..1)));
    let node = world.records.lease().node();
    let reservation = world.reserve(Lane::Direct, 1).unwrap();
    let (dispatcher, records) = (Arc::clone(&world.dispatcher), world.records.clone());
    let accept = async move {
        sleep(SECOND * 5).await;
        records.accept(&sent, Ok(node));
        dispatcher.send(vec![sent], reservation);
    };
    let (took, ()) = tokio::join!(world.stop(), accept);
    assert_eq!(took.as_secs(), 5);
    let tables = world.records.tables();
    assert!(tables.open.values().all(|open| open.lease.is_none()));
}

#[tokio::test(start_paused = true)]
async fn a_stop_keeps_the_story_of_a_delivery() {
    let mut world = World::new(Setup {
        limit: Some(60),
        ..Setup::default()
    });
    world.register(phones(0..1));
    world.network.reply("0", [Reply::NotProcessed]);
    let sent = world.send(to_each(0..1));
    sleep(Duration::from_millis(100)).await;
    world.stop().await;
    let world = world.restarted();
    world.finish().await;
    let ended = world.ended(sent[0].id, "0", "phone");
    let reasons = [Reason::ConnectionClosed, Reason::ServerRestarted];
    assert_eq!(waits(&ended), reasons);
}

#[tokio::test(start_paused = true)]
async fn a_stop_keeps_the_reason_for_a_request_that_was_lost_meanwhile() {
    let mut world = World::new(Setup {
        latency: SECOND * 5,
        ..Setup::default()
    });
    world.register(phones(0..1));
    world.network.reply("0", [Reply::NotProcessed]);
    let sent = world.send(to_each(0..1));
    sleep(SECOND).await;
    world.stop().await;
    let world = world.restarted();
    world.finish().await;
    let ended = world.ended(sent[0].id, "0", "phone");
    let entries = ended.story.entries().iter();
    let entries = entries.map(|it| ((it.at - sent[0].id.created_at()) / 1000, it.reason.clone()));
    let expected = [Reason::ConnectionClosed, Reason::ServerRestarted];
    let expected = [0, 5]
        .into_iter()
        .zip(expected.map(|reason| Some(reason.into())));
    assert!(entries.eq(expected), "{ended:?}");
}

#[tokio::test(start_paused = true)]
async fn a_stop_keeps_the_reason_of_a_delay() {
    let mut world = World::new(Setup::default());
    world.register(phones(0..1));
    world.network.close(ProviderKind::Apns);
    let sent = world.send(to_each(0..1));
    sleep(SECOND * 5).await;
    world.stop().await;
    let world = world.restarted();
    world.network.open(ProviderKind::Apns);
    world.finish().await;
    let ended = world.ended(sent[0].id, "0", "phone");
    let reasons = [Reason::ProviderUnreachable, Reason::ServerRestarted];
    assert_eq!(waits(&ended), reasons);
}

#[tokio::test(start_paused = true)]
async fn a_stop_waits_for_open_requests_only_until_the_abort() {
    let mut world = World::new(Setup::default());
    world.register(phones(0..5));
    let sent = world.send(to_each(0..5));
    sleep(Duration::from_millis(20)).await;
    world.network.close(ProviderKind::Apns);
    let (network, abort) = (world.network.clone(), world.shutdown.abort.clone());
    let deadline = tokio::spawn(async move {
        sleep(SECOND * 20).await;
        abort.cancel();
        sleep(SECOND).await;
        network.abort();
    });
    let took = world.stop().await;
    deadline.await.unwrap();
    assert!((21..23).contains(&took.as_secs()), "{took:?}");
    assert!(is_empty(&world));
    assert_eq!(world.records.tables().waiting.len(), 5);
    world.network.open(ProviderKind::Apns);
    let world = world.restarted();
    world.finish().await;
    let ended = world.ended(sent[0].id, "0", "phone");
    assert_eq!((ended.status, ended.tries), (Status::Accepted, 2));
    assert_eq!(waits(&ended)[0], Reason::NoAnswer);
}

#[tokio::test(start_paused = true)]
async fn a_stop_does_not_wait_forever_for_the_database_or_the_connections() {
    let failures: [fn(&World); 4] = [
        |world| world.records.fail("record", usize::MAX, Failure::NotStored),
        |world| world.records.hold("record"),
        |world| {
            world.records.hold("load");
            world.send(to_each(5..6));
        },
        |world| world.network.close(ProviderKind::Apns),
    ];
    for fail in failures {
        let mut world = World::new(Setup::default());
        world.register(phones(0..6));
        world.send(to_each(0..5));
        sleep(Duration::from_millis(20)).await;
        fail(&world);
        sleep(Duration::from_millis(10)).await;
        let abort = world.shutdown.abort.clone();
        tokio::spawn(async move {
            sleep(SECOND * 20).await;
            abort.cancel();
        });
        let took = world.stop().await;
        assert!((20..=24).contains(&took.as_secs()), "{took:?}");
        // The next node gets them when the lease ends.
        assert!(!world.records.tables().open.is_empty());
    }
}

/// Otherwise the memory for them would grow, and older messages would end for no reason.
#[tokio::test(start_paused = true)]
async fn messages_with_a_replace_key_are_forgotten_whatever_happens_to_them() {
    let interruptions: [fn(&World); 4] = [
        |_| {},
        |world| world.records.lease().lose(),
        |world| world.shutdown.stop.cancel(),
        |world| {
            world.shutdown.stop.cancel();
            world.shutdown.abort.cancel();
            world.network.abort();
        },
    ];
    for interrupt in interruptions {
        let world = World::new(Setup {
            streams: 10,
            ..Setup::default()
        });
        world.register(phones(0..500));
        let with_key = |message| Message {
            replace_id: Some(ReplaceId([7; 16])),
            ..message
        };
        world.send([with_key(to_all(0..500))]);
        world.send(to_each(0..500).map(with_key));
        sleep(Duration::from_millis(120)).await;
        assert!(world.dispatcher.begun.count() > 0);
        interrupt(&world);
        sleep(SECOND * 10).await;
        // These tables have the messages themselves, unlike those of a database.
        world.records.tables().open.clear();
        sleep(SECOND).await;
        assert!(is_empty(&world));
    }
}

/// Whatever is wrong with a device, only its own delivery fails, and with a reason.
#[tokio::test(start_paused = true)]
async fn a_panic_about_one_device_does_not_stop_the_others() {
    for panics_in in ["target", "prepare", "connection_to", "request", "outcome"] {
        let world = World::new(Setup {
            has_push_services: true,
            panics_in,
            ..Setup::default()
        });
        world.register([
            device("ann", "browser", web_push("https://bad.example/ann")),
            device("ann", "phone", apns("a")),
            device("ben", "phone", apns("b")),
        ]);
        let sent = world.send([message([user("ann")]), message([user("ben")])]);
        world.finish().await;
        let browser = world.ended(sent[0].id, "ann", "browser");
        assert_eq!((browser.status, browser.reason), MISTAKE);
        let mut ends = all_accepted(2);
        ends.insert(MISTAKE, 1);
        assert_eq!(count_by_end(&world), ends, "{panics_in}");
        // The parts of the node that did it go on.
        world.register(phones(0..1));
        world.send(to_each(0..1));
        world.finish().await;
        world.check();
        sleep(SECOND).await;
        assert!(is_empty(&world), "{panics_in}");
    }
}

const MISTAKE: (Status, Option<Reason>) = (Status::Failed, Some(Reason::InternalError));

/// Nobody knows which of its devices the panic was about, so the recipient ends as a whole.
#[tokio::test(start_paused = true)]
async fn a_panic_about_one_recipient_does_not_stop_the_others() {
    let world = World::new(Setup {
        has_push_services: true,
        panics_in: "kind",
        ..Setup::default()
    });
    // The provider of a phone is found before the one that panics.
    world.register(phones(0..3));
    world.register([device(
        "ann",
        "browser",
        web_push("https://push.example/ann"),
    )]);
    let sent = world.send([message([user("0"), user("ann"), user("1")]), to_all(2..3)]);
    world.finish().await;
    let ann = world.ended(sent[0].id, "ann", "");
    assert_eq!((ann.status, ann.reason), MISTAKE);
    let mut ends = all_accepted(3);
    ends.insert(MISTAKE, 1);
    assert_eq!(count_by_end(&world), ends);
    world.check();
    sleep(SECOND).await;
    assert!(is_empty(&world));
}

#[tokio::test(start_paused = true)]
async fn a_call_that_can_never_succeed_for_one_message_does_not_stop_the_others() {
    let calls = ["load", "handled_before", "replace_older"];
    let traps = [Trap::Panics, Trap::IsRefused];
    for (call, trap) in calls.map(|call| traps.map(|trap| (call, trap))).concat() {
        let world = World::new(Setup::default());
        world.records.trap(call, trap);
        world.register(phones(0..40));
        world.register([
            device(BAD_USER, "phone", apns("bad")),
            device("first", "phone", apns("first")),
        ]);
        // Each has two recipients, and a node sent it to the first one before.
        for number in 0..=40 {
            let to = match number {
                20 => user(BAD_USER),
                40 => user("20"),
                _ => user(&number.to_string()),
            };
            let message = Arc::new(now_accepted(Message {
                replace_id: Some(ReplaceId([number; 16])),
                ..message([user("first"), to])
            }));
            world.records.accept_partial(&message);
        }
        world.dispatcher.wake();
        sleep(SECOND * 5).await;
        let finished = world.records.tables().finished.len();
        assert_eq!(finished, 40, "{call} {trap:?}");
        world.finish().await;
        let mut ends = all_accepted(41 + 40);
        ends.insert(MISTAKE, 1);
        assert_eq!(count_by_end(&world), ends, "{call} {trap:?}");
        assert_eq!(world.network.requests().len(), 40, "{call}");
        world.check();
        sleep(SECOND).await;
        assert!(is_empty(&world), "{call}");
    }
}

/// Nothing is put off or fails because of that, and another app has its messages in the same reads.
#[tokio::test(start_paused = true)]
async fn a_read_that_is_too_slow_for_many_messages_does_not_stop_them() {
    for call in ["load", "handled_before"] {
        let world = World::new(Setup::default());
        world.records.trap(call, Trap::IsTooSlow);
        world.register(phones(0..100));
        world.register([
            device(BAD_USER, "phone", apns("bad")),
            device("first", "phone", apns("first")),
        ]);
        for number in 0..=100 {
            let to = match number {
                50 => user(BAD_USER),
                100 => user("50"),
                _ => user(&number.to_string()),
            };
            let app = if number % 2 == 0 { APP } else { OTHER_APP };
            let message = Message {
                app: app.into(),
                ..message([user("first"), to])
            };
            let message = Arc::new(now_accepted(message));
            world.records.accept_partial(&message);
        }
        world.dispatcher.wake();
        sleep(SECOND * 2).await;
        assert_eq!(count_by_end(&world), all_accepted(202), "{call}");
        assert_eq!(world.network.requests().len(), 101, "{call}");
        assert_eq!(world.records.calls("put_off"), 0, "{call}");
    }
}

/// Without the pause, it would come back about twice a second. A node with another version may know better
/// what to do with it.
#[tokio::test(start_paused = true)]
async fn what_cannot_be_loaded_comes_back_once_a_minute_until_it_expires() {
    const MINUTES: u8 = 5;
    let world = World::new(Setup::default());
    world.records.trap("load", Trap::Panics);
    world.register(phones(0..2));
    let expires_at = |sent: &Message| sent.id.created_at() + i64::from(MINUTES) * 60_000;
    let to = |users: &[&str]| {
        let sent = message(users.iter().map(|name| user(name)));
        Message {
            expires_at: expires_at(&sent),
            ..sent
        }
    };
    let sent = world.send([to(&["0", BAD_USER]), to(&[BAD_USER, "1"])]);
    let waits = Arc::new(now_accepted(to(&[BAD_USER])));
    world.records.accept(&waits, Err(Reason::ServerBusy));
    {
        let mut tables = world.records.tables();
        tables.open.get_mut(&waits.id).unwrap().due_at = None;
        let row = records::WaitingRow {
            lease: None,
            provider: Some(ProviderKind::Apns),
            due_at: Time::now().millis,
            reason: Reason::SpeedLimit,
            tries: 1,
            story: Story::default(),
        };
        let name = (waits.id, BAD_USER.into(), "phone".into());
        tables.waiting.insert(name, row);
    }
    world.finish().await;
    assert!((expires_at(&waits)..expires_at(&waits) + 2_000).contains(&Time::now().millis));
    let tries = world.records.calls("put_off");
    assert_eq!(tries, 3 * (usize::from(MINUTES) + 1));

    // Before and after the one that cannot be loaded.
    for (message, user) in [(&sent[0], "0"), (&sent[1], "1")] {
        let other = world.ended(message.id, user, "phone");
        assert_eq!(other.status, Status::Accepted);
        assert!(other.finished_at < message.id.created_at() + 1_000);
    }
    let mut ends = all_accepted(2);
    ends.insert(MISTAKE, 3);
    assert_eq!(count_by_end(&world), ends);
    for message in &sent {
        let tables = world.records.tables();
        let story = &tables.finished[&message.id].1;
        let reasons = story.entries().iter().map(|entry| entry.reason.clone());
        assert_eq!(Vec::from_iter(reasons), [MISTAKE.1.map(Into::into)]);
    }
    world.check();
    sleep(SECOND).await;
    assert!(is_empty(&world));
}

/// Of two recipients, one is erased while the message waits in the table: before or after its delivery.
#[tokio::test]
async fn a_message_that_goes_on_after_an_erasure_still_counts_all_recipients() {
    let mut ends = Vec::new();
    for was_sent in [true, false] {
        let database = TestDatabase::new();
        let store = database.open().await;
        let sent = Arc::new(message([
            user_device("ann", "phone"),
            user_device("bob", "phone"),
        ]));
        let accepting = NewMessage {
            message: Arc::clone(&sent),
            waits_for: None,
        };
        store.accept_now(vec![accepting], None).await.unwrap();
        if was_sent {
            let first = Partial {
                message: Arc::clone(&sent),
                deliveries: vec![ended("ann", "phone", Status::Accepted, None)],
                were_waiting: false,
                gives_up_lease: false,
            };
            let results = Results {
                partial: vec![first],
                ..Results::default()
            };
            store.record_now(results).await.unwrap();
        }
        let held = Held {
            messages: vec![sent.id],
            waits: Vec::new(),
        };
        let reason = Reason::ServerRestarted;
        store.release_now(held, reason).await.unwrap();
        store.erase(&sent.app, "ann").await.unwrap();
        let guard = store.take_chore(Chore::Erase).await.unwrap().unwrap();
        let mut next = store.begin_erasures(&guard).await.unwrap();
        while let Some(pass) = next {
            next = store.erase_step(pass).await.unwrap().next;
        }

        let node = StoreNode::start(&store, Duration::from_millis(1));
        // The other recipient has no device.
        let end = node.end_of(&sent, "bob").await;
        node.stop().await;
        ends.push((end.recipients, end.counts.accepted, end.counts.stopped));
    }
    assert_eq!(ends, [(2, 1, 0), (2, 0, 1)]);
}

/// The request of the older one is on its way when the newer one goes out, and its answer is 503.
#[tokio::test]
async fn an_older_message_does_not_go_out_after_a_newer_one() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let phone = Registration {
        app: APP.into(),
        user: "ann".into(),
        device: "phone".into(),
        platform: Platform::Ios,
        address: apns("0"),
        language: None,
        time_zone: None,
        app_version: None,
        version_number: None,
        attributes: None,
        encryption: None,
        replaces: None,
        confirm_hash: None,
    };
    store.register(vec![phone]).await.unwrap();
    let node = StoreNode::start(&store, SECOND / 2);
    node.network.reply("0", [Reply::Status(503)]);
    let send = async || {
        let message = Arc::new(Message {
            replace_id: Some(ReplaceId([7; 16])),
            ..message([user("ann")])
        });
        let accepting = NewMessage {
            message: Arc::clone(&message),
            waits_for: Some((crate::model::now(), Reason::ServerBusy)),
        };
        store.accept_now(vec![accepting], None).await.unwrap();
        node.dispatcher.wake();
        message
    };
    let older = send().await;
    while node.network.requests().is_empty() {
        sleep(Duration::from_millis(1)).await;
    }
    let newer = send().await;
    let end = node.end_of(&newer, "ann").await;
    assert_eq!(end.status, Status::Accepted);

    // It would go out again after 10 seconds.
    let mut connection = database.connect().await;
    let due = sqlx::query("UPDATE waiting SET due_at = 1");
    let changed = due.execute(&mut connection).await.unwrap();
    assert_eq!(changed.rows_affected(), 1);
    node.dispatcher.wake();
    let end = node.end_of(&older, "ann").await;
    let replaced = (Status::Replaced, Some(Reason::ReplacedByNewer.into()));
    assert_eq!((end.status, end.reason), replaced);
    let requests = node.network.requests();
    let sent = requests.iter().map(|request| request.message);
    assert_eq!(Vec::from_iter(sent), [older.id, newer.id]);
    node.stop().await;
}

/// A dispatcher with a real store.
struct StoreNode {
    store: Store,
    network: Network,
    dispatcher: Arc<Dispatcher>,
    shutdown: Shutdown,
    run: JoinHandle<()>,
    /// Keeps the way to the webhooks open.
    _events: EventReceiver,
}

impl StoreNode {
    fn start(store: &Store, latency: Duration) -> Self {
        let network = Network::new(100, latency);
        let provider: Arc<dyn Provider> = Arc::new(FakeProvider::new(APP, ProviderKind::Apns));
        let (event_sender, events) = handoff();
        let dispatcher = Dispatcher::new(Parts {
            records: store.clone(),
            providers: Arc::new(Providers::fake(APP, vec![provider])),
            rules: Arc::new(Rules::default()),
            connect: network.connect(),
            events: EventBuilder::default(),
            event_sender,
            chores: Arc::new(Notify::new()),
            metrics: Metrics::default(),
            database_outages: Arc::new(OutageLog::new("the database")),
        });
        let shutdown = Shutdown::default();
        let run = tokio::spawn({
            let (dispatcher, shutdown) = (Arc::clone(&dispatcher), shutdown.clone());
            async move { dispatcher.run_without_alerts(&shutdown).await }
        });
        Self {
            store: store.clone(),
            network,
            dispatcher,
            shutdown,
            run,
            _events: events,
        }
    }

    /// Waits until a message with this recipient has ended.
    async fn end_of(&self, message: &Message, user: &str) -> MessageSummary {
        let end = async {
            loop {
                let why = self.store.why(&message.app, message.id, user).await;
                let summary = why.unwrap().unwrap().message;
                if summary.finished_at.is_some() {
                    return summary;
                }
                sleep(Duration::from_millis(10)).await;
            }
        };
        timeout(SECOND * 20, end).await.expect("the message ends")
    }

    async fn stop(self) {
        self.shutdown.stop.cancel();
        self.run.await.unwrap();
    }
}
