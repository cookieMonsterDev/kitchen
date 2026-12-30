use serde_json::json;

use super::*;
use crate::{
    decision::{End, Verdict},
    dispatch::{Assumption, Preview, PreviewCounts},
    model::Millis,
};

fn of_devices(preview: &Preview) -> Vec<(&str, Option<&str>, Verdict, Option<usize>)> {
    let devices = preview.devices.iter();
    let devices = devices.map(|device| {
        let name = device.device.as_deref();
        (&*device.user, name, device.verdict, device.payload)
    });
    devices.collect()
}

const fn failed(reason: Reason) -> Verdict {
    Verdict::End {
        end: End::Failed,
        reason,
    }
}

#[tokio::test(start_paused = true)]
async fn shows_what_each_device_would_get_and_sends_nothing() {
    let world = World::new(Setup::default());
    world.register([
        device("ann", "phone", apns("a1")),
        device("ann", "tablet", apns("a2")),
        device("ben", "phone", fcm("b1")),
        device("eve", "browser", web_push("https://push.example/e1")),
    ]);
    let message = message(["ann", "ben", "eve", "zoe"].map(user));
    let preview = world.dispatcher.preview(&message, 4).await.unwrap();
    assert_eq!(
        of_devices(&preview),
        [
            ("ann", Some("phone"), Verdict::Send, Some(0)),
            ("ann", Some("tablet"), Verdict::Send, Some(0)),
            ("ben", Some("phone"), Verdict::Send, Some(1)),
            (
                "eve",
                Some("browser"),
                failed(Reason::ProviderNotConfigured),
                None
            ),
        ]
    );
    assert_eq!(preview.devices[2].provider, Some(ProviderKind::Fcm));
    assert_eq!(preview.more, 1);
    let reasons = [(Reason::NoDevice, 1), (Reason::ProviderNotConfigured, 1)];
    let expected = PreviewCounts {
        send: 3,
        wait: 0,
        fail: 2,
        expire: 0,
        skip: 0,
        replace: 0,
        reasons: reasons.into(),
    };
    assert_eq!(preview.counts, expected);
    let payloads = preview.payloads.iter();
    let payloads = payloads.map(|payload| (payload.provider, payload.body["platform"].clone()));
    let expected = [
        (ProviderKind::Apns, json!("ios")),
        (ProviderKind::Fcm, json!("android")),
    ];
    assert_eq!(payloads.collect::<Vec<_>>(), expected);
    assert_eq!(preview.payloads[0].size, message.content.size());
    assert_eq!(preview.assumptions, [Assumption::ProviderDecides]);

    sleep(SECOND * 5).await;
    assert!(world.network.requests().is_empty());
    assert!(world.dispatcher.targets(&APP.into()).is_empty());
}

#[tokio::test(start_paused = true)]
async fn names_a_device_that_the_message_asks_for_when_it_gets_nothing() {
    let world = World::new(Setup::default());
    world.register([
        Device {
            address: None,
            removed: Some((0, Reason::Unregistered.into())),
            ..device("ben", "old", apns("x"))
        },
        device("ben", "phone", apns("b1")),
    ]);
    let recipients = [user_device("ben", "old"), user_device("ben", "none")];
    let message = now_accepted(message(recipients));
    let preview = world.dispatcher.preview(&message, 10).await.unwrap();
    let expected = [
        ("ben", Some("old"), failed(Reason::DeviceRemoved), None),
        ("ben", Some("none"), failed(Reason::NoDevice), None),
    ];
    assert_eq!(of_devices(&preview), expected);
    let sent = world.send([message]);
    world.finish().await;
    for (user, device, ..) in expected {
        let ended = world.ended(sent[0].id, user, device.unwrap());
        assert_eq!(ended.status, Status::Failed);
    }
}

#[tokio::test(start_paused = true)]
async fn tells_that_a_provider_is_paused_only_on_this_node() {
    let world = World::new(Setup::default());
    world.register(phones(0..1));
    world.network.reply("0", [Reply::Status(429)]);
    world.send(to_each(0..1));
    sleep(SECOND).await;
    let message = now_accepted(to_all(0..1));
    let preview = world.dispatcher.preview(&message, 10).await.unwrap();
    let report = &world.dispatcher.targets(&APP.into())[0];
    let (until, reason) = report.paused.unwrap();
    assert_eq!(preview.devices[0].verdict, Verdict::Wait { until, reason });
    assert_eq!(preview.counts.wait, 1);
    assert_eq!(preview.assumptions, UNCERTAIN);
}

#[tokio::test(start_paused = true)]
async fn shows_no_payload_for_a_device_that_gets_nothing() {
    let world = World::new(Setup::default());
    world.register(phones(0..1));
    world.network.reply("0", [Reply::Status(429)]);
    world.send(to_each(0..1));
    sleep(SECOND).await;
    // It would expire before the end of the pause.
    let short = to_all(0..1);
    let message = now_accepted(Message {
        expires_at: short.id.created_at() + 2_000,
        ..short
    });
    let preview = world.dispatcher.preview(&message, 10).await.unwrap();
    let verdict = failed(Reason::ProviderThrottled);
    assert_eq!(of_devices(&preview), [("0", Some("phone"), verdict, None)]);
    assert!(preview.payloads.is_empty());

    let late = Message {
        id: MessageId::first_at(0),
        expires_at: 60_000,
        ..message
    };
    let preview = world.dispatcher.preview(&late, 10).await.unwrap();
    assert_eq!((preview.counts.fail, preview.counts.expire), (0, 1));
}

#[tokio::test(start_paused = true)]
async fn counts_its_own_devices_for_a_small_push_server() {
    let setup = Setup {
        has_push_services: true,
        ..Setup::default()
    };
    let is_open = [false, true];
    for is_open in is_open {
        let world = World::new(setup.clone());
        let browser = |number: usize| {
            let endpoint = format!("https://push.example/{number}");
            device(&number.to_string(), "browser", web_push(&endpoint))
        };
        world.register((0..200).map(browser));
        if is_open {
            world.send(to_each(199..200));
            world.finish().await;
        }
        let message = now_accepted(to_all(0..150));
        let preview = world.dispatcher.preview(&message, 200).await.unwrap();
        let (shown_now, shown_later): (Vec<_>, Vec<_>) = preview
            .devices
            .iter()
            .partition(|device| device.verdict == Verdict::Send);
        assert_eq!((shown_now.len(), shown_later.len()), (16, 134));
        assert_eq!(preview.assumptions, UNCERTAIN);

        let sent = world.send([message]);
        world.finish().await;
        for device in shown_now {
            let ended = world.ended(sent[0].id, &device.user, "browser");
            assert_eq!(waits(&ended), []);
        }
        for device in shown_later {
            let Verdict::Wait { until, reason } = device.verdict else {
                panic!("{device:?}");
            };
            let ended = world.ended(sent[0].id, &device.user, "browser");
            let waits = waits(&ended);
            // The time is an estimate, as the preview says.
            assert!(!waits.is_empty() && waits.iter().all(|wait| *wait == reason));
            assert!(ended.finished_at >= until);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn says_when_the_end_depends_on_the_speed_of_a_provider() {
    let world = World::new(Setup::default());
    world.register(phones(0..5_000));
    for (users, expected) in [
        (4_000, &[Assumption::ProviderDecides][..]),
        (5_000, &UNCERTAIN),
    ] {
        let message = now_accepted(to_all(0..users));
        let preview = world.dispatcher.preview(&message, 1).await.unwrap();
        assert_eq!(preview.counts.send as usize, users);
        assert_eq!(preview.assumptions, expected);
    }
}

#[tokio::test(start_paused = true)]
async fn tells_that_a_message_goes_to_too_many_push_servers() {
    let world = World::new(Setup {
        has_push_services: true,
        ..Setup::default()
    });
    world.register((0..200).map(|number| {
        let endpoint = format!("https://{number}.example/push");
        device(&number.to_string(), "browser", web_push(&endpoint))
    }));
    for (users, expected) in [(190, &[Assumption::ProviderDecides][..]), (200, &UNCERTAIN)] {
        let message = now_accepted(to_all(0..users));
        let preview = world.dispatcher.preview(&message, 1).await.unwrap();
        assert_eq!(preview.assumptions, expected);
    }
}

#[tokio::test(start_paused = true)]
async fn assumes_nothing_when_no_provider_is_asked() {
    let world = World::new(Setup::default());
    let message = Message {
        app: "other".into(),
        ..to_all(0..1)
    };
    let preview = world.dispatcher.preview(&message, 10).await.unwrap();
    let verdict = failed(Reason::AppNotConfigured);
    assert_eq!(of_devices(&preview), [("0", None, verdict, None)]);
    assert!(preview.assumptions.is_empty() && preview.payloads.is_empty());
}

#[tokio::test(start_paused = true)]
async fn fails_when_the_database_does() {
    let world = World::new(Setup::default());
    world.records.fail("load", 1, Failure::NotStored);
    let preview = world.dispatcher.preview(&to_all(0..1), 10).await;
    assert!(preview.is_err());
}

/// The end of the wait that a preview shows for its only device.
async fn shown_end(world: &World, message: &Message) -> (Millis, Vec<Assumption>) {
    let preview = world.dispatcher.preview(message, 10).await.unwrap();
    let [device] = &preview.devices[..] else {
        panic!("{preview:?}");
    };
    let Verdict::Wait { until, reason } = device.verdict else {
        panic!("{preview:?}");
    };
    assert_eq!(reason, Reason::SpeedLimit);
    (until, preview.assumptions)
}

const UNCERTAIN: [Assumption; 2] = [
    Assumption::ProviderDecides,
    Assumption::TargetStateOfThisNode,
];

#[tokio::test(start_paused = true)]
async fn says_how_long_the_configured_limit_holds_a_message_back() {
    for queued in [1, 50] {
        let world = World::new(Setup {
            limit: Some(60),
            ..Setup::default()
        });
        world.register(phones(0..queued + 1));
        world.send(to_each(0..queued));
        sleep(Duration::from_millis(100)).await;
        let message = now_accepted(to_all(queued..queued + 1));
        let (until, assumptions) = shown_end(&world, &message).await;
        assert_eq!(assumptions, UNCERTAIN);

        let sent = world.send([message]);
        world.finish().await;
        let ended = world.ended(sent[0].id, &queued.to_string(), "phone");
        assert_eq!(waits(&ended), [Reason::SpeedLimit]);
        let late = ended.finished_at - until;
        assert!((0..1_000).contains(&late), "{late}");
    }
}

#[tokio::test(start_paused = true)]
async fn its_own_devices_wait_for_the_configured_limit_too() {
    let is_open = [false, true];
    for is_open in is_open {
        let world = World::new(Setup {
            limit: Some(60),
            ..Setup::default()
        });
        world.register(phones(0..31));
        if is_open {
            world.send(to_each(30..31));
            world.finish().await;
            sleep(SECOND * 5).await;
        }
        let message = now_accepted(to_all(0..30));
        let preview = world.dispatcher.preview(&message, 30).await.unwrap();
        assert_eq!(preview.assumptions, UNCERTAIN);
        let ends = preview.devices.iter().map(|device| match device.verdict {
            Verdict::Wait { until, .. } => until,
            _ => 0,
        });
        let shown = ends.max().unwrap();

        world.send([message]);
        world.finish().await;
        let tables = world.records.tables();
        let real = tables.deliveries.values().map(|ended| ended.finished_at);
        let late = real.max().unwrap() - shown;
        assert!((0..1_000).contains(&late), "{late}");
    }
}

/// Behind the few that a target has in memory, and behind those that wait in the table for it.
#[tokio::test(start_paused = true)]
async fn knows_that_a_message_would_expire_in_the_queue() {
    for (is_full, lifetime) in [(false, 2_000), (true, 30_000)] {
        let world = World::new(Setup {
            limit: Some(60),
            ..Setup::default()
        });
        world.register(phones(0..51));
        if is_full {
            world.network.close(ProviderKind::Apns);
        }
        world.send(to_each(0..50));
        sleep(SECOND).await;
        let message = now_accepted(to_all(50..51));
        let message = now_accepted(Message {
            expires_at: message.id.created_at() + lifetime,
            ..message
        });
        let preview = world.dispatcher.preview(&message, 10).await.unwrap();
        let verdict = Verdict::End {
            end: End::Expired,
            reason: Reason::Expired,
        };
        assert_eq!(preview.devices[0].verdict, verdict);
        assert_eq!(preview.assumptions, [Assumption::TargetStateOfThisNode]);
        let sent = world.send([message]);
        world.finish().await;
        let ended = world.ended(sent[0].id, "50", "phone");
        assert_eq!(ended.status, Status::Expired);
    }
}

#[tokio::test(start_paused = true)]
async fn tells_that_other_messages_are_in_front() {
    let world = World::new(Setup {
        streams: 4,
        latency: SECOND,
        ..Setup::default()
    });
    world.register(phones(0..20_001));
    world.send(to_each(0..60));
    sleep(SECOND * 2).await;
    let message = now_accepted(to_all(20_000..20_001));
    let preview = world.dispatcher.preview(&message, 10).await.unwrap();
    assert_eq!(preview.devices[0].verdict, Verdict::Send);
    assert_eq!(preview.assumptions, UNCERTAIN);

    // An urgent one goes before the others.
    let urgent = Message {
        lane: Lane::Urgent,
        ..message
    };
    let preview = world.dispatcher.preview(&urgent, 10).await.unwrap();
    assert_eq!(preview.assumptions, [Assumption::ProviderDecides]);
}

/// No connection takes it yet, because only the stream for urgent ones is free.
#[tokio::test(start_paused = true)]
async fn tells_that_a_delivery_whose_wait_is_over_is_in_front() {
    let world = World::new(Setup {
        streams: 4,
        latency: Duration::from_millis(2_300),
        ..Setup::default()
    });
    world.register(phones(0..5));
    world.network.reply("0", [Reply::RetryAfter(1)]);
    world.send(to_each(0..1));
    sleep(SECOND * 2).await;
    world.send(["1", "2", "3"].map(urgent));
    sleep(SECOND / 2).await;
    let (until, _) = world.dispatcher.targets(&APP.into())[0].paused.unwrap();
    // From the millisecond in which the wait ends.
    for wait in [until - Time::now().millis, 1, 200] {
        sleep(Duration::from_millis(wait.unsigned_abs())).await;
        let message = now_accepted(to_all(4..5));
        let preview = world.dispatcher.preview(&message, 10).await.unwrap();
        assert_eq!(preview.devices[0].verdict, Verdict::Send);
        assert_eq!(preview.assumptions, UNCERTAIN);
    }
}

/// The loader waits for the target of an app, so messages to another one wait too.
#[tokio::test(start_paused = true)]
async fn tells_that_messages_wait_to_be_loaded() {
    let world = World::new(Setup {
        latency: SECOND * 5,
        ..Setup::default()
    });
    world.register(phones(0..10_000));
    world.register([device("ben", "tablet", fcm("b1"))]);
    world.send(to_each(0..10_000));
    sleep(Duration::from_millis(500)).await;
    let message = now_accepted(message([user("ben")]));
    let preview = world.dispatcher.preview(&message, 10).await.unwrap();
    assert_eq!(preview.devices[0].verdict, Verdict::Send);
    assert_eq!(preview.assumptions, UNCERTAIN);
}

/// Messages of all apps share it. Those that find no room wait in the table, behind the others there.
#[tokio::test(start_paused = true)]
async fn tells_that_the_memory_for_messages_is_full() {
    let world = World::new(Setup::default());
    world.register(phones(0..1));
    let others = world.reserve(Lane::Direct, 18_000).unwrap();
    let message = now_accepted(to_all(0..1));
    let preview = world.dispatcher.preview(&message, 10).await.unwrap();
    assert_eq!(preview.devices[0].verdict, Verdict::Send);
    assert_eq!(preview.assumptions, UNCERTAIN);

    let sent = world.send([message]);
    sleep(SECOND * 5).await;
    assert!(world.network.requests().is_empty());
    drop(others);
    world.finish().await;
    let ended = world.ended(sent[0].id, "0", "phone");
    assert_eq!(ended.status, Status::Accepted);
}

/// The one that got the pause goes out alone after it.
#[tokio::test(start_paused = true)]
async fn tells_that_one_message_tries_whether_the_provider_works_again() {
    let world = World::new(Setup {
        latency: SECOND * 10,
        ..Setup::default()
    });
    world.register(phones(0..2));
    world.network.reply("0", [Reply::Status(429)]);
    world.send(to_each(0..1));
    while world.network.requests().len() < 2 {
        sleep(SECOND).await;
    }
    let message = now_accepted(to_all(1..2));
    let preview = world.dispatcher.preview(&message, 10).await.unwrap();
    assert_eq!(preview.devices[0].verdict, Verdict::Send);
    assert_eq!(preview.assumptions, UNCERTAIN);

    let sent = world.send([message]);
    world.finish().await;
    let took = world.ended(sent[0].id, "1", "phone").finished_at - sent[0].id.created_at();
    // It waits for the answer to the other one.
    assert!(took > 15_000, "{took}");
}
