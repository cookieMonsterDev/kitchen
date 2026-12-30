use std::sync::Arc;

use kitchen_telemetry::testing::Logs;
use serde_json::json;

use super::{devices::registration, *};
use crate::{
    model::{EventBatchId, Lane, Platform},
    reason::StoredReason,
    store::{Chore, ChoreGuard, Page, Partial, Registration, Results, events::insert_events},
    testing::{APP, apns, ended, message, user, user_device},
    webhooks::{EventBuilder, MessageEnded, RemovedEvent, batches},
};

const DAY: Millis = 86_400_000;

impl Setup {
    async fn erase(&self, user: &str) {
        self.store.erase(&APP.into(), user).await.unwrap();
    }

    /// Runs a whole pass, and returns how many users are gone.
    async fn erase_pass(&self) -> u64 {
        let guard = self.store.take_chore(Chore::Erase).await.unwrap();
        self.pass(guard.unwrap()).await
    }

    async fn pass(&self, guard: ChoreGuard) -> u64 {
        let mut next = self.store.begin_erasures(&guard).await.unwrap();
        let mut users = 0;
        while let Some(pass) = next {
            let step = self.store.erase_step(pass).await.unwrap();
            let is_blocked = step.users == 0 && step.next == Some(pass);
            assert!(!is_blocked, "a node has a message");
            users += step.users;
            next = step.next;
        }
        self.store.end_chore(guard, now()).await.unwrap();
        users
    }

    /// The types of the events that name a user.
    async fn events_with(&mut self, user: &str) -> Vec<String> {
        let events = self.events().await.into_iter();
        let events = events.filter(|(_, data)| data.to_string().contains(user));
        events.map(|(kind, _)| kind).collect()
    }

    /// Waiting deliveries, those that were stopped, and the recipients of an open message.
    async fn open(&mut self, id: MessageId) -> Option<(i64, i64, String)> {
        let query = "SELECT waiting, stopped, recipients FROM open_messages WHERE id = $1";
        let query = sqlx::query(query).bind(id.0.to_vec());
        let row = query.fetch_optional(&mut self.connection).await.unwrap()?;
        Some((row.get(0), row.get(1), row.get(2)))
    }

    fn event_builder(&self) -> EventBuilder {
        self.store.events.clone()
    }

    async fn store_events(&self, events: Vec<crate::webhooks::Event>) -> Vec<EventBatchId> {
        let events = batches(events, now());
        let ids = events.iter().map(|batch| batch.id).collect();
        let engine = self.store.engine;
        let insert = self
            .store
            .writer
            .run(Queue::Other, events, move |events, connection| {
                Box::pin(insert_events(connection, engine, events, None, 0))
            });
        insert.await.unwrap();
        ids
    }
}

fn to_app(app: &str, mut message: Message) -> Message {
    message.app = app.into();
    message
}

#[tokio::test]
async fn an_erasure_finds_the_user_in_every_table() {
    let mut setup = Setup::new().await;
    // Two apps can have users with the same name, and only the one of the shop goes.
    let device = "INSERT INTO devices (app, user_id, device_id, platform, provider, address, \
                  created_at, registered_at, changed_at) VALUES ('shop', 'ann', 'a', 1, 1, '1', 1, \
                  1, 1), ('shop', 'bob', 'b', 1, 1, '2', 1, 1, 1), ('bare', 'ann', 'a', 1, 1, '3', \
                  1, 1, 1)";
    setup.execute(device).await;

    let only = message([user("ann")]);
    setup.open_message(&only, None, Some(now())).await;
    let both = message([user_device("ann", "a"), user("bob"), user("ann")]);
    setup.open_message(&both, None, Some(now())).await;
    // Some deliveries have ended, and the rest waits.
    let waits = message([user("ann"), user("bob")]);
    setup.open_message(&waits, None, None).await;
    setup.delivery(waits.id, &accepted("ann", "a")).await;
    for (user, device) in [("ann", "b"), ("ann", "c"), ("bob", "b")] {
        setup.waiting(waits.id, user, device, None).await;
    }
    let of_other_app = to_app("bare", message([user("ann")]));
    setup.open_message(&of_other_app, None, Some(now())).await;

    let done = message([user("ann"), user("bob")]);
    let deliveries = [accepted("ann", "a"), accepted("bob", "b")];
    setup.finished(&done, &deliveries, now()).await;
    let other_done = to_app("bare", message([user("ann")]));
    let deliveries = [accepted("ann", "a")];
    setup.finished(&other_done, &deliveries, now()).await;

    let events = setup.event_builder();
    let removed = |user| {
        events.device_removed(&RemovedEvent {
            app: APP,
            user,
            device: "a",
            platform: Platform::Ios,
            reason: Reason::DeviceGone,
            at: now(),
        })
    };
    let problems = ["ann", "bob"].map(|user| {
        let reason = Some(Reason::DeviceGone);
        ended(user, "a", Status::Failed, reason)
    });
    let failed = events.message_ended(&MessageEnded {
        id: done.id,
        app: APP,
        lane: done.lane,
        status: Status::Failed,
        reason: None,
        recipients: 2,
        counts: Counts::of(&problems),
        finished_at: now(),
        deliveries: &problems,
        traceparent: None,
    });
    let mixed = [removed("ann"), removed("bob"), failed];
    setup
        .store_events(mixed.into_iter().flatten().collect())
        .await;
    setup
        .store_events(removed("ann").into_iter().collect())
        .await;

    setup.erase("ann").await;
    // The devices go at once, so nothing is sent to them meanwhile.
    let devices = "SELECT count(*) FROM devices WHERE app = 'shop' AND user_id = 'ann'";
    assert_eq!(setup.number(devices).await, 0);
    assert_eq!(setup.erase_pass().await, 1);

    let of_ann = "SELECT (SELECT count(*) FROM devices WHERE user_id = 'ann')
        + (SELECT count(*) FROM waiting WHERE user_id = 'ann')
        + (SELECT count(*) FROM deliveries WHERE user_id = 'ann')
        + (SELECT count(*) FROM open_messages WHERE recipients LIKE '%ann%')";
    // Those of the other app: a device, a delivery and an open message.
    assert_eq!(setup.number(of_ann).await, 3);
    assert_eq!(setup.number("SELECT count(*) FROM erasures").await, 0);
    assert_eq!(setup.events_with("ann").await, ["user.erased"]);

    assert_eq!(setup.open(only.id).await, None);
    let (waiting, stopped, recipients) = setup.open(both.id).await.unwrap();
    assert_eq!((waiting, stopped, &*recipients), (0, 2, r#"[["bob"]]"#));
    let (waiting, stopped, recipients) = setup.open(waits.id).await.unwrap();
    assert_eq!((waiting, stopped, &*recipients), (1, 2, r#"[["bob"]]"#));
    let app = APP.into();
    let why = setup
        .store
        .why(&app, done.id, "bob")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(why.deliveries.len(), 1);
    assert_eq!(why.message.recipients, 2);

    let events = setup.events().await;
    let of = |kind| {
        let of_kind = events.iter().filter(move |(other, _)| other == kind);
        of_kind.map(|(_, data)| data).collect::<Vec<_>>()
    };
    assert_eq!(of("device.removed").len(), 1);
    let failed = of("message.failed")[0];
    assert_eq!(failed["problems"].as_array().unwrap().len(), 1);
    assert_eq!(failed["more_problems"], json!(1));
    let cancelled = of("message.cancelled");
    assert_eq!(cancelled.len(), 1);
    assert_eq!(cancelled[0]["id"], json!(only.id));
    assert_eq!(cancelled[0]["reason"], json!("user_erased"));
    assert_eq!(of("user.erased"), [&json!({ "app": APP, "user": "ann" })]);
    let count = "SELECT CAST(sum(event_count) AS BIGINT) FROM event_batches";
    assert_eq!(setup.number(count).await, events.len() as i64);
}

#[tokio::test]
async fn a_message_whose_last_delivery_was_erased_ends_with_what_is_known() {
    let mut setup = Setup::new().await;
    let sent = message([user("ann"), user("bob")]);
    setup.open_message(&sent, None, None).await;
    setup.execute("UPDATE open_messages SET accepted = 1").await;
    setup.delivery(sent.id, &accepted("bob", "b")).await;
    setup.waiting(sent.id, "ann", "a", None).await;
    setup.erase("ann").await;
    setup.erase_pass().await;
    let why = setup.store.why(&APP.into(), sent.id, "bob").await;
    let summary = why.unwrap().unwrap().message;
    assert_eq!((summary.status, summary.reason), (Status::Accepted, None));
    let counts = Counts {
        accepted: 1,
        failed: 0,
        stopped: 1,
    };
    assert_eq!((summary.recipients, summary.counts), (2, counts));
    assert_eq!(setup.number("SELECT count(*) FROM waiting").await, 0);
}

/// The delivery of the erased user is gone, but the message still counts it.
#[tokio::test]
async fn a_message_that_ends_after_an_erasure_still_knows_that_it_was_accepted() {
    let mut setup = Setup::new().await;
    let sent = message([user_device("ann", "a"), user_device("bob", "b")]);
    setup.open_message(&sent, None, None).await;
    setup.execute("UPDATE open_messages SET accepted = 1").await;
    setup.delivery(sent.id, &accepted("ann", "a")).await;
    setup.waiting(sent.id, "bob", "b", None).await;
    setup.erase("ann").await;
    setup.erase_pass().await;

    let waits = setup.store.take_waiting_now(Lane::Direct, 1).await.unwrap();
    let failed = ended("bob", "b", Status::Failed, Some(Reason::AddressInvalid));
    let results = Results {
        partial: vec![Partial {
            message: Arc::clone(&waits[0].message),
            deliveries: vec![failed],
            were_waiting: true,
            gives_up_lease: false,
        }],
        ..Results::default()
    };
    assert_eq!(setup.store.record_now(results).await.unwrap().lost, []);
    let why = setup.store.why(&APP.into(), sent.id, "bob").await;
    let summary = why.unwrap().unwrap().message;
    assert_eq!((summary.counts.accepted, summary.counts.failed), (1, 1));
    assert_eq!((summary.status, summary.reason), (Status::Accepted, None));
}

/// Nobody can say whether such a message names the user, so it goes as a whole.
#[tokio::test]
async fn a_message_that_cannot_be_read_goes_with_an_erasure() {
    for damage in ["{", "\"x\"", "[1]"] {
        let mut setup = Setup::new().await;
        let node = setup.store.lease().node();
        let sent = message(["ann", "bob", "cid"].map(user));
        setup.open_message(&sent, None, Some(now())).await;
        for (user, lease) in [("ann", None), ("bob", Some(node))] {
            setup.waiting(sent.id, user, "a", lease).await;
        }
        let of_other_app = to_app("bare", message([user("ann")]));
        setup.open_message(&of_other_app, None, Some(now())).await;
        let change = sqlx::query("UPDATE open_messages SET lane = 9, recipients = $1").bind(damage);
        change.execute(&mut setup.connection).await.unwrap();
        let readable = message([user("ann"), user("bob")]);
        setup.open_message(&readable, None, Some(now())).await;

        // A node still sends to one of the users.
        setup.erase("ann").await;
        let guard = setup.store.take_chore(Chore::Erase).await.unwrap().unwrap();
        let pass = setup.store.begin_erasures(&guard).await.unwrap().unwrap();
        let blocked = setup.store.erase_step(pass).await.unwrap().next.unwrap();
        let again = setup.store.erase_step(blocked).await.unwrap().next;
        assert_eq!(again, Some(blocked));
        let ann = "SELECT count(*) FROM waiting WHERE user_id = 'ann'";
        assert_eq!(setup.number(ann).await, 0);
        assert_eq!(setup.open(sent.id).await.unwrap().0, 1);

        setup.execute("UPDATE waiting SET lease = NULL").await;
        assert_eq!(setup.pass(guard).await, 1);
        assert_eq!(setup.open(sent.id).await, None);
        assert!(setup.open(of_other_app.id).await.is_some());
        let (.., recipients) = setup.open(readable.id).await.unwrap();
        assert_eq!(recipients, r#"[["bob"]]"#);
        let named = "SELECT (SELECT count(*) FROM waiting) + (SELECT count(*) FROM deliveries)";
        assert_eq!(setup.number(named).await, 0);

        let page = Page {
            limit: 1,
            after: None,
        };
        let found = setup.store.message(&APP.into(), sent.id, page).await;
        let summary = found.unwrap().unwrap().summary;
        let reason = StoredReason::from(Reason::StoredDataUnreadable);
        let end = (summary.status, summary.reason);
        assert_eq!(end, (Status::Failed, Some(reason)));
        assert_eq!((summary.recipients, summary.counts.failed), (3, 2));
        assert_eq!(setup.events_with("ann").await, ["user.erased"]);
        assert!(setup.events_with("bob").await.is_empty());
        let failed = setup.events().await.into_iter();
        let mut failed = failed.filter(|(kind, _)| kind == "message.failed");
        assert_eq!(failed.next().unwrap().1["id"], json!(sent.id));
    }
}

/// All that a newer version can have stored in a message, besides its recipients.
#[tokio::test]
async fn a_user_is_taken_out_of_a_message_of_a_newer_version() {
    let mut setup = Setup::new().await;
    let sent = message([user("ann"), user("bob")]);
    let only = message([user("ann")]);
    for message in [&sent, &only] {
        setup.open_message(message, None, Some(now())).await;
        setup.delivery(message.id, &accepted("ann", "a")).await;
    }
    for change in [
        "UPDATE open_messages SET urgency = 9, lane = 9, content = 'x', story = 'x'",
        "UPDATE deliveries SET status = 99",
    ] {
        setup.execute(change).await;
    }
    setup.erase("ann").await;
    assert_eq!(setup.erase_pass().await, 1);
    let (.., recipients) = setup.open(sent.id).await.unwrap();
    assert_eq!(recipients, r#"[["bob"]]"#);
    assert_eq!(setup.open(only.id).await, None);
}

#[tokio::test]
async fn events_that_cannot_be_read_go_with_an_erasure() {
    let (logs, _guards) = Logs::collect();
    let mut setup = Setup::new().await;
    let events = setup.event_builder();
    let mut ids = Vec::new();
    for user in ["ann", "bob"] {
        let removed = events.device_removed(&RemovedEvent {
            app: APP,
            user,
            device: "a",
            platform: Platform::Ios,
            reason: Reason::DeviceGone,
            at: now(),
        });
        ids.extend(setup.store_events(removed.into_iter().collect()).await);
    }
    let damage = sqlx::query("UPDATE event_batches SET body = '{\"content' WHERE id = $1");
    let damage = damage.bind(ids[0].0.to_vec());
    damage.execute(&mut setup.connection).await.unwrap();

    setup.erase("bob").await;
    assert_eq!(setup.erase_pass().await, 1);
    let kinds = setup.events().await.into_iter().map(|(kind, _)| kind);
    assert_eq!(kinds.collect::<Vec<_>>(), ["user.erased"]);
    let lines = logs.lines().into_iter();
    let lines: Vec<_> = lines.filter(|line| line.contains("ERROR")).collect();
    assert_eq!(lines.len(), 1, "{lines:#?}");
    assert!(lines[0].contains(&ids[0].to_string()), "{lines:#?}");
    assert!(!lines[0].contains("content"), "{lines:#?}");
}

#[tokio::test]
async fn an_erasure_waits_for_the_node_that_has_a_message() {
    let mut setup = Setup::new().await;
    let node = setup.store.lease().node();
    let held = message([user("ann")]);
    setup.open_message(&held, Some(node), Some(now())).await;
    let retried = message([user("ann"), user("bob")]);
    setup.open_message(&retried, None, None).await;
    setup.waiting(retried.id, "ann", "a", Some(node)).await;
    setup.waiting(retried.id, "ann", "b", None).await;
    setup.waiting(retried.id, "bob", "b", None).await;

    setup.erase("ann").await;
    let guard = setup.store.take_chore(Chore::Erase).await.unwrap().unwrap();
    let pass = setup.store.begin_erasures(&guard).await.unwrap().unwrap();
    let blocked = setup.store.erase_step(pass).await.unwrap().next.unwrap();
    let again = setup.store.erase_step(blocked).await.unwrap().next;
    assert_eq!(again, Some(blocked));

    // The node sent it, and its result is there.
    setup
        .execute("DELETE FROM open_messages WHERE lease IS NOT NULL")
        .await;
    setup.finished(&held, &[accepted("ann", "a")], now()).await;
    let blocked = setup.store.erase_step(blocked).await.unwrap().next.unwrap();
    let again = setup.store.erase_step(blocked).await.unwrap().next;
    assert_eq!(again, Some(blocked));
    let (waiting, stopped, _) = setup.open(retried.id).await.unwrap();
    assert_eq!((waiting, stopped), (2, 1));

    setup.execute("UPDATE waiting SET lease = NULL").await;
    let mut step = setup.store.erase_step(blocked).await.unwrap();
    assert_ne!(step.next, Some(blocked));
    while let Some(pass) = step.next {
        step = setup.store.erase_step(pass).await.unwrap();
    }
    assert_eq!(step.users, 1);
    let (waiting, stopped, recipients) = setup.open(retried.id).await.unwrap();
    assert_eq!((waiting, stopped, &*recipients), (1, 2, r#"[["bob"]]"#));
    let deliveries = "SELECT count(*) FROM deliveries";
    assert_eq!(setup.number(deliveries).await, 0);
}

/// A phone does not know that its user is being erased. Its token can still be valid for a day, as long
/// as the pass can take to begin.
#[tokio::test]
async fn devices_that_register_during_an_erasure_go_with_it() {
    let mut setup = Setup::new().await;
    let other = setup.database.open().await;
    let register = async |store: &Store, user: &str, device: &str| {
        let registered = store.register(vec![registration(user, device, apns(device))]);
        registered.await.unwrap();
    };
    register(&setup.store, "bob", "b").await;
    setup.erase("ann").await;
    register(&setup.store, "ann", "before").await;
    let guard = setup.store.take_chore(Chore::Erase).await.unwrap().unwrap();
    let mut pass = setup.store.begin_erasures(&guard).await.unwrap().unwrap();
    register(&other, "ann", "during").await;
    let of_other_app = Registration {
        app: "bare".into(),
        ..registration("ann", "a", apns("a"))
    };
    other.register(vec![of_other_app]).await.unwrap();
    while !pass.to_string().ends_with("end") {
        pass = setup.store.erase_step(pass).await.unwrap().next.unwrap();
    }
    register(&other, "ann", "last").await;
    assert_eq!(setup.store.erase_step(pass).await.unwrap().users, 1);

    let left = "SELECT count(*) FROM devices WHERE app = 'shop' AND user_id = 'ann'";
    assert_eq!(setup.number(left).await, 0);
    assert_eq!(setup.number("SELECT count(*) FROM devices").await, 2);
    // The backend asked for it, so it gets no event for each device.
    let kinds = setup.events().await.into_iter().map(|(kind, _)| kind);
    assert_eq!(kinds.collect::<Vec<_>>(), ["user.erased"]);
}

#[tokio::test]
async fn a_user_who_is_erased_again_meanwhile_waits_for_the_next_pass() {
    let mut setup = Setup::new().await;
    setup.erase("ann").await;
    let guard = setup.store.take_chore(Chore::Erase).await.unwrap().unwrap();
    let mut next = setup.store.begin_erasures(&guard).await.unwrap();
    setup.erase("ann").await;
    setup.erase("bob").await;
    let mut users = 0;
    while let Some(pass) = next {
        let step = setup.store.erase_step(pass).await.unwrap();
        users += step.users;
        next = step.next;
    }
    assert_eq!(users, 0);
    assert_eq!(setup.number("SELECT count(*) FROM erasures").await, 2);
    setup.store.end_chore(guard, now() + DAY).await.unwrap();

    // The next pass counts from this one, however many ask for it.
    setup.erase("cid").await;
    let early = setup.store.take_chore(Chore::Erase).await.unwrap();
    assert!(early.is_none());
    setup.execute("UPDATE chores SET due_at = 0").await;
    assert_eq!(setup.erase_pass().await, 3);
    let kinds = setup.events().await.into_iter().map(|(kind, _)| kind);
    assert_eq!(kinds.collect::<Vec<_>>(), ["user.erased"; 3]);

    // Without anybody who waits, there is nothing to do until the next erasure.
    let guard = setup.store.take_chore(Chore::Erase).await.unwrap().unwrap();
    assert_eq!(setup.store.begin_erasures(&guard).await.unwrap(), None);
    assert_eq!(setup.number("SELECT count(*) FROM chores").await, 0);
    assert!(
        setup
            .store
            .take_chore(Chore::Erase)
            .await
            .unwrap()
            .is_none()
    );
    setup.erase("dan").await;
    assert_eq!(setup.erase_pass().await, 1);
}

#[tokio::test]
async fn another_node_goes_on_where_a_pass_stopped() {
    let setup = Setup::new().await;
    setup.erase("ann").await;
    let mut guard = setup.store.take_chore(Chore::Erase).await.unwrap().unwrap();
    let pass = setup.store.begin_erasures(&guard).await.unwrap().unwrap();
    let next = setup.store.erase_step(pass).await.unwrap().next;
    guard.cursor = Some(next.unwrap().to_string().into());
    assert!(setup.store.save_chore(&guard).await.unwrap());
    setup.store.end_chore(guard, now()).await.unwrap();

    let other = setup.database.open().await;
    let guard = other.take_chore(Chore::Erase).await.unwrap().unwrap();
    assert_eq!(other.begin_erasures(&guard).await.unwrap(), next);
    // The first node may not know yet that it lost the chore, and must not end the pass.
    let mut last = next;
    while let Some(pass) = last {
        let step = setup.store.erase_step(pass).await.unwrap();
        assert_eq!(step.users, 0);
        last = step.next;
    }
    let mut users = 0;
    let mut last = next;
    while let Some(pass) = last {
        let step = other.erase_step(pass).await.unwrap();
        users += step.users;
        last = step.next;
    }
    assert_eq!(users, 1);
}

/// The chore is deleted when nobody waits, which can be at the time of the next request.
#[tokio::test(flavor = "multi_thread")]
async fn no_erasure_is_forgotten_when_a_pass_ends_at_the_same_time() {
    const USERS: usize = 40;
    let mut setup = Setup::new().await;
    let other = setup.database.open().await;
    let requests = tokio::spawn(async move {
        for i in 0..USERS {
            let user = format!("user{i}");
            other.erase(&APP.into(), &user).await.unwrap();
        }
    });
    let mut users = 0;
    while !requests.is_finished() || setup.number("SELECT count(*) FROM erasures").await > 0 {
        if let Some(guard) = setup.store.take_chore(Chore::Erase).await.unwrap() {
            users += setup.pass(guard).await;
        } else {
            let waiting = "SELECT count(*) FROM erasures WHERE NOT EXISTS (SELECT 1 FROM chores)";
            assert_eq!(setup.number(waiting).await, 0);
        }
    }
    requests.await.unwrap();
    assert_eq!(users, USERS as u64);
    assert_eq!(setup.events().await.len(), USERS);
}

/// More rows than one step reads, and one message with more deliveries than a step.
#[tokio::test]
async fn a_pass_reads_the_rows_in_pages() {
    let mut setup = Setup::new().await;
    // Users 2 to 4000 have a message of their own, and all are recipients of the first one.
    for insert in [
        "INSERT INTO messages SELECT id, 'shop', NULL, 1, 1, NULL, 1, 1, 0, 0, 1, NULL FROM n",
        "INSERT INTO deliveries (message_id, user_id, device_id, status, tries, finished_at) \
         SELECT id, 'u' || i, 'd', 1, 1, 1 FROM n WHERE i > 1",
        "INSERT INTO deliveries (message_id, user_id, device_id, status, tries, finished_at) \
         SELECT (SELECT id FROM n WHERE i = 1), 'u' || i, 'd', 1, 1, 1 FROM n",
        "INSERT INTO open_messages (id, app, lane, due_at, recipients, recipient_count, urgency, \
         expires_at, content) SELECT id, 'shop', 1, 1, '[[\"u' || i || '\"],[\"x\"]]', 2, 1, 1, '{}' \
         FROM n WHERE i <= 1000",
        "INSERT INTO erasures SELECT 'shop', 'u' || i, 1 FROM n WHERE i % 5 = 0",
    ] {
        setup.insert_many(4000, 1, insert).await;
    }
    setup
        .execute("INSERT INTO chores (name, due_at) VALUES ('erase', 0)")
        .await;
    assert_eq!(setup.erase_pass().await, 800);
    let left = "SELECT count(*) FROM deliveries";
    assert_eq!(setup.number(left).await, 3199 + 3200);
    let shrunk = "SELECT count(*) FROM open_messages WHERE recipients = '[[\"x\"]]'";
    assert_eq!(setup.number(shrunk).await, 200);
    assert_eq!(setup.events().await.len(), 800);
}
