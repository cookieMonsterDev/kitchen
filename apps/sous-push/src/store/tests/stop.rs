use std::{sync::Arc, time::Duration};

use kitchen_telemetry::testing::Logs;
use sqlx::{AnyConnection, Row};
use tokio::time::timeout;

use super::{
    accept, accept_as, blocked, go_on, new_wait, number, pause_before, refuse, store_waits,
};
use crate::{
    message::{Ended, Message, Recipient},
    model::{Lane, MessageId, ProviderKind, ReplaceId, Status, now},
    reason::Reason,
    store::{
        Cancelled, Engine, Finished, NewWait, Page, Partial, Results, Store, testing::TestDatabase,
    },
    testing::{ended, message, user, user_device},
};

/// User, device, status and reason of all deliveries, in this order.
async fn deliveries(connection: &mut AnyConnection) -> Vec<(String, String, i64, Option<String>)> {
    let query = "SELECT user_id, device_id, status, reason FROM deliveries \
                 ORDER BY message_id, user_id, device_id";
    let rows = sqlx::query(query).fetch_all(connection).await.unwrap();
    let rows = rows.iter();
    rows.map(|row| (row.get(0), row.get(1), row.get(2), row.get(3)))
        .collect()
}

fn delivery(
    user: &str,
    device: &str,
    status: Status,
    reason: Reason,
) -> (String, String, i64, Option<String>) {
    let reason = Some(reason.code().to_owned());
    (user.into(), device.into(), status.number(), reason)
}

fn cancelled(user: &str, device: &str) -> (String, String, i64, Option<String>) {
    delivery(user, device, Status::Cancelled, Reason::CancelledByRequest)
}

async fn cancel(store: &Store, id: MessageId) -> Cancelled {
    store.cancel(&"shop".into(), id).await.unwrap()
}

#[tokio::test]
async fn a_message_that_waits_for_room_is_cancelled_as_a_whole() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let mut connection = database.connect().await;
    let message = Arc::new(message([user("ann"), user_device("bob", "phone")]));
    accept_as(&store, &[Arc::clone(&message)], false).await;
    assert_eq!(cancel(&store, MessageId::new()).await, Cancelled::NotFound);
    let of_other_app = store.cancel(&"blog".into(), message.id).await.unwrap();
    assert_eq!(of_other_app, Cancelled::NotFound);

    let done = Cancelled::Done {
        status: Status::Cancelled,
        cancelled: 2,
        not_cancelled: 0,
    };
    assert_eq!(cancel(&store, message.id).await, done);
    let expected = [cancelled("ann", ""), cancelled("bob", "phone")];
    assert_eq!(deliveries(&mut connection).await, expected);
    assert_eq!(cancel(&store, message.id).await, Cancelled::Finished);
    let of_other_app = store.cancel(&"blog".into(), message.id).await.unwrap();
    assert_eq!(of_other_app, Cancelled::NotFound);
    assert!(
        store
            .take_messages_now(Lane::Direct, 10)
            .await
            .unwrap()
            .is_empty()
    );
    let events = "SELECT count(*) FROM event_batches WHERE lease IS NULL AND due_at IS NOT NULL";
    assert_eq!(number(&mut connection, events).await, 1);
}

#[tokio::test]
async fn what_a_node_holds_is_not_cancelled() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let mut connection = database.connect().await;
    let users = ["ann", "bob", "cat", "dan"].map(|user| user_device(user, "phone"));
    let message = Arc::new(message(users));
    accept(&store, &[Arc::clone(&message)]).await;
    assert_eq!(cancel(&store, message.id).await, Cancelled::Sending);

    // One has ended, one waits, the wait of one is over, and one is still in memory.
    let results = Results {
        partial: vec![Partial {
            message: Arc::clone(&message),
            deliveries: vec![ended("ann", "phone", Status::Accepted, None)],
            were_waiting: false,
            gives_up_lease: false,
        }],
        waits: vec![new_wait(&message, "bob", "phone", now())],
        ..Results::default()
    };
    store.record_now(results).await.unwrap();
    let wait = store.take_waiting_now(Lane::Direct, 10).await.unwrap();
    assert_eq!(wait.len(), 1);
    assert_eq!(cancel(&store, message.id).await, Cancelled::Sending);
    let results = Results {
        waits: vec![new_wait(&message, "cat", "phone", now())],
        ..Results::default()
    };
    store.record_now(results).await.unwrap();
    let done = Cancelled::Done {
        status: Status::Sending,
        cancelled: 1,
        not_cancelled: 3,
    };
    assert_eq!(cancel(&store, message.id).await, done);
    assert_eq!(
        deliveries(&mut connection).await[1..],
        [cancelled("cat", "phone")]
    );
    assert_eq!(cancel(&store, message.id).await, Cancelled::Sending);

    // The rest ends as usual, and the message with it.
    let partial = |message: &Arc<Message>, user, were_waiting| Partial {
        message: Arc::clone(message),
        deliveries: vec![ended(user, "phone", Status::Accepted, None)],
        were_waiting,
        gives_up_lease: true,
    };
    let results = Results {
        partial: vec![
            partial(&wait[0].message, "bob", true),
            partial(&message, "dan", false),
        ],
        ..Results::default()
    };
    assert_eq!(store.record_now(results).await.unwrap().lost, []);
    assert_eq!(cancel(&store, message.id).await, Cancelled::Finished);
    let query = "SELECT count(*) FROM messages WHERE accepted = 3 AND stopped = 1 AND status = 1";
    assert_eq!(number(&mut connection, query).await, 1);
}

/// A delivery has to wait once more, and a request cancels its message before that transaction ends.
#[tokio::test]
async fn a_wait_that_begins_again_is_cancelled() {
    let database = TestDatabase::new();
    let store = database.open().await;
    if store.engine == Engine::Sqlite {
        return;
    }
    let mut connection = database.connect().await;
    let message = Arc::new(message([user_device("ann", "phone")]));
    accept(&store, &[Arc::clone(&message)]).await;
    store_waits(&store, &[Arc::clone(&message)], now()).await;
    let wait = store.take_waiting_now(Lane::Direct, 1).await.unwrap();

    // Stops its transaction between the end of the old wait and the new one.
    pause_before(&mut connection, "INSERT ON waiting FOR EACH ROW").await;
    let recorded = tokio::spawn({
        let store = store.clone();
        let again = NewWait {
            was_waiting: true,
            ..new_wait(&wait[0].message, "ann", "phone", now())
        };
        async move {
            let results = Results {
                waits: vec![again],
                ..Results::default()
            };
            store.record_now(results).await
        }
    });
    blocked(&mut connection, 1).await;
    let cancelled = tokio::spawn({
        let (store, id) = (store.clone(), message.id);
        async move { cancel(&store, id).await }
    });
    blocked(&mut connection, 2).await;
    go_on(&mut connection).await;
    assert_eq!(recorded.await.unwrap().unwrap().lost, []);
    let done = Cancelled::Done {
        status: Status::Cancelled,
        cancelled: 1,
        not_cancelled: 0,
    };
    assert_eq!(cancelled.await.unwrap(), done);
}

#[tokio::test]
async fn waits_are_cancelled_with_their_story_and_provider() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let mut connection = database.connect().await;
    let message = Arc::new(message([user_device("ann", "phone")]));
    accept(&store, &[Arc::clone(&message)]).await;
    store_waits(&store, &[Arc::clone(&message)], now() + 60_000).await;
    let find = async || {
        let page = Page {
            limit: 9,
            after: None,
        };
        let found = store.message(&"shop".into(), message.id, page).await;
        let delivery = found.unwrap().unwrap().deliveries.remove(0);
        (delivery.status, delivery.provider)
    };
    let provider = Some(ProviderKind::Fcm);
    assert_eq!(find().await, (Status::Waiting, provider));
    let done = Cancelled::Done {
        status: Status::Cancelled,
        cancelled: 1,
        not_cancelled: 0,
    };
    assert_eq!(cancel(&store, message.id).await, done);
    assert_eq!(find().await, (Status::Cancelled, provider));
    assert_eq!(
        deliveries(&mut connection).await,
        [cancelled("ann", "phone")]
    );
    let query = "SELECT count(*) FROM deliveries WHERE tries = 1 AND story LIKE '%speed_limit%'";
    assert_eq!(number(&mut connection, query).await, 1);
    let left = "SELECT (SELECT count(*) FROM waiting) + (SELECT count(*) FROM open_messages)";
    assert_eq!(number(&mut connection, left).await, 0);
}

#[tokio::test]
async fn a_newer_message_replaces_the_waits_of_older_ones() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let mut connection = database.connect().await;
    let with_key = |key: &str, recipient| {
        let replace_id = Some(ReplaceId::of(&"shop".into(), key));
        Arc::new(Message {
            replace_id,
            ..message([recipient])
        })
    };
    let phone = || user_device("ann", "phone");
    let old = [
        with_key("order-1", phone()),
        with_key("order-1", user_device("ann", "tablet")),
        with_key("order-1", user_device("bob", "phone")),
        with_key("order-2", phone()),
        with_key("order-1", phone()),
    ];
    accept(&store, &old).await;
    // The last one has the lease of this node again, so it is on its way.
    store_waits(&store, &old[4..], now()).await;
    assert_eq!(
        store
            .take_waiting_now(Lane::Direct, 10)
            .await
            .unwrap()
            .len(),
        1
    );
    store_waits(&store, &old[..4], now() + 60_000).await;

    // Nothing is older than the oldest one, and without a key nothing is replaced.
    store.replace_older(&old[..1]).await.unwrap();
    store
        .replace_older(&[Arc::new(message([phone()]))])
        .await
        .unwrap();
    assert_eq!(deliveries(&mut connection).await, []);
    let replaced = |device| delivery("ann", device, Status::Replaced, Reason::ReplacedByNewer);
    store
        .replace_older(&[with_key("order-1", phone())])
        .await
        .unwrap();
    assert_eq!(deliveries(&mut connection).await, [replaced("phone")]);
    // A message to the user replaces those of all devices.
    let newest = with_key("order-1", user("ann"));
    store
        .replace_older(&[Arc::clone(&newest), newest])
        .await
        .unwrap();
    assert_eq!(
        deliveries(&mut connection).await,
        [replaced("phone"), replaced("tablet")]
    );
    let finished = "SELECT count(*) FROM messages WHERE status = 6 AND stopped = 1";
    assert_eq!(number(&mut connection, finished).await, 2);
    let of_provider = "SELECT count(*) FROM deliveries WHERE provider IS NOT NULL";
    assert_eq!(number(&mut connection, of_provider).await, 2);
}

fn with_key(recipients: impl IntoIterator<Item = Recipient>) -> Arc<Message> {
    Arc::new(Message {
        replace_id: Some(ReplaceId::of(&"shop".into(), "order-1")),
        ..message(recipients)
    })
}

/// Users and devices to which a message does not go any more.
async fn obsolete(store: &Store, message: &Arc<Message>) -> Vec<(Box<str>, Box<str>)> {
    let found = store.replace_older(&[Arc::clone(message)]).await.unwrap();
    let names = found.into_iter().map(|(id, user, device)| {
        assert_eq!(id, message.id);
        (user, device)
    });
    let mut names: Vec<_> = names.collect();
    names.sort();
    names
}

async fn end(store: &Store, message: &Arc<Message>, end: Ended) {
    let finished = Finished {
        message: Arc::clone(message),
        finished_at: now(),
        deliveries: vec![end],
    };
    let results = Results {
        finished: vec![finished],
        ..Results::default()
    };
    assert_eq!(store.record_now(results).await.unwrap().lost, []);
}

/// An older message can come back after a newer one, for example after an answer of 503. Each user has
/// one that is somewhere else. A node knows by itself what it has on its way.
#[tokio::test]
async fn a_newer_message_makes_an_older_one_obsolete_wherever_it_is() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let users = ["all", "ended", "failed", "taken", "waits"];
    // These never went out, or will go out later.
    let others = ["cancelled", "held", "open", "other key", "replaced"];
    let names = || users.into_iter().chain(others);
    let older = with_key(names().map(user));
    let of_tablets = with_key(names().map(|name| user_device(name, "tablet")));
    let of_phones = with_key(names().map(|name| user_device(name, "phone")));
    let newer = |name| with_key([user_device(name, "phone")]);

    let [ended_one, failed, replaced] = ["ended", "failed", "replaced"].map(newer);
    let without = with_key([user("all")]);
    accept(
        &store,
        &[&without, &ended_one, &failed, &replaced].map(Arc::clone),
    )
    .await;
    let no_device = Some(Reason::NoDevice);
    let without_device = ended("all", "", Status::Failed, no_device);
    end(&store, &without, without_device).await;
    let newer_one = Some(Reason::ReplacedByNewer);
    for (message, user, status, reason) in [
        (&ended_one, "ended", Status::Accepted, None),
        (
            &failed,
            "failed",
            Status::Failed,
            Some(Reason::AddressInvalid),
        ),
        (&replaced, "replaced", Status::Replaced, newer_one),
    ] {
        end(&store, message, ended(user, "phone", status, reason)).await;
    }
    let taken = newer("taken");
    accept(&store, &[Arc::clone(&taken)]).await;
    store_waits(&store, &[taken], now()).await;
    let waits = store.take_waiting_now(Lane::Direct, 10).await.unwrap();
    assert_eq!(waits.len(), 1);
    let waits = newer("waits");
    accept(&store, &[Arc::clone(&waits)]).await;
    store_waits(&store, &[waits], now() + 60_000).await;
    let other_key = Message {
        replace_id: Some(ReplaceId::of(&"shop".into(), "order-2")),
        ..message([user_device("other key", "phone")])
    };
    accept(&store, &[newer("held"), Arc::new(other_key)]).await;
    let cancelled = newer("cancelled");
    accept_as(&store, &[newer("open"), Arc::clone(&cancelled)], false).await;
    let done = cancel(&store, cancelled.id).await;
    assert!(matches!(done, Cancelled::Done { cancelled: 1, .. }));

    let all = ("all".into(), "".into());
    let phones = users[1..]
        .iter()
        .map(|user| ((*user).into(), "phone".into()));
    let expected = Vec::from_iter([all.clone()].into_iter().chain(phones));
    assert_eq!(obsolete(&store, &older).await, expected);
    assert_eq!(obsolete(&store, &of_phones).await, expected);
    assert_eq!(obsolete(&store, &of_tablets).await, [all]);
    assert_eq!(obsolete(&store, &with_key(names().map(user))).await, []);
}

/// Otherwise neither of them would go out.
#[tokio::test]
async fn only_the_newest_message_replaces_the_others() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let [oldest, middle, newest] = [(); 3].map(|()| with_key([user_device("ann", "phone")]));
    accept(&store, &[&oldest, &middle].map(Arc::clone)).await;
    store_waits(&store, &[Arc::clone(&middle)], now() + 60_000).await;
    assert_eq!(obsolete(&store, &newest).await, []);
    // The newest one has no result yet, and the one between them never goes out.
    accept(&store, &[Arc::clone(&newest)]).await;
    assert_eq!(obsolete(&store, &oldest).await, []);
    end(
        &store,
        &newest,
        ended("ann", "phone", Status::Accepted, None),
    )
    .await;
    let phone = [("ann".into(), "phone".into())];
    assert_eq!(obsolete(&store, &oldest).await, phone);
}

/// A story only explains, so its delivery goes on without it.
#[tokio::test]
async fn a_story_that_cannot_be_read_is_dropped() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let mut connection = database.connect().await;
    let messages = || {
        ["ann", "bob"].map(|user| {
            Arc::new(Message {
                replace_id: Some(ReplaceId::of(&"shop".into(), user)),
                ..message([user_device(user, "phone")])
            })
        })
    };
    let old = messages();
    accept(&store, &old).await;
    store_waits(&store, &old, now()).await;
    let damage = sqlx::query("UPDATE waiting SET story = '{' WHERE user_id = 'ann'");
    damage.execute(&mut connection).await.unwrap();

    let new = messages();
    accept(&store, &new).await;
    let replaced = store.replace_older(&new).await;
    assert!(replaced.is_ok(), "{replaced:?}");
    assert_eq!(
        deliveries(&mut connection).await,
        ["ann", "bob"]
            .map(|user| { delivery(user, "phone", Status::Replaced, Reason::ReplacedByNewer) })
    );
}

/// Newer messages wait until the older ones are replaced, so one of them must not stop their lane.
#[tokio::test]
async fn a_wait_that_cannot_end_stops_no_other_replacement() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let mut connection = database.connect().await;
    let users = ["ann", "bob", "eve", "zoe"];
    let messages = || {
        users.map(|user| {
            Arc::new(Message {
                replace_id: Some(ReplaceId::of(&"shop".into(), "order-1")),
                ..message([user_device(user, "phone")])
            })
        })
    };
    let old = messages();
    accept(&store, &old).await;
    store_waits(&store, &old, now() + 60_000).await;
    refuse(&store, &mut connection, "deliveries", "new.user_id = 'eve'").await;
    let (logs, _guards) = Logs::collect();
    let newer = messages();
    let replacing = timeout(Duration::from_secs(20), store.replace_older(&newer));
    let replaced = replacing
        .await
        .expect("it does not repeat what cannot work");
    replaced.unwrap();
    let replaced = ["ann", "bob", "zoe"]
        .map(|user| delivery(user, "phone", Status::Replaced, Reason::ReplacedByNewer));
    assert_eq!(deliveries(&mut connection).await, replaced);
    let logs = logs.lines();
    let id = old[2].id.to_string();
    let lines = logs.iter().filter(|line| line.contains(&id));
    assert_eq!(lines.count(), 1, "{logs:?}");
    assert!(logs.iter().all(|line| !line.contains("eve")), "{logs:?}");
}
