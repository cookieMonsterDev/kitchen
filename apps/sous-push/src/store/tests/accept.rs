use std::{sync::Arc, time::Duration};

use serde_json::json;
use tokio::time::timeout;

use super::{Hold, accept, accept_as, number, settle, text};
use crate::{
    message::{Content, Message},
    model::{Lane, MessageId, ReplaceId, Urgency, now},
    reason::Reason,
    store::{
        Accepted, IdempotencyKey, NewMessage, Queue, Store, StoreError, testing::TestDatabase,
        writer::testing::LostAnswer,
    },
    testing::{message, urgent_message, user, user_device},
};

const COUNT: &str = "SELECT count(*) FROM open_messages";

fn new(message: &Arc<Message>) -> NewMessage {
    NewMessage {
        message: Arc::clone(message),
        waits_for: None,
    }
}

fn key(app: &str, key: &str, body: &str) -> Option<IdempotencyKey> {
    let key = IdempotencyKey::new(&app.into(), key, "/messages", body.as_bytes());
    Some(key)
}

fn some_message() -> Arc<Message> {
    Arc::new(message([user("ann")]))
}

/// Messages of one request.
fn request(count: u32) -> Vec<Arc<Message>> {
    let first = MessageId::new();
    let messages = (0..count).map(|position| Message {
        id: first.nth(position),
        ..message([user("ann")])
    });
    messages.map(Arc::new).collect()
}

#[tokio::test]
async fn a_message_comes_back_as_it_was_accepted() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let content = json!({
        "title": "Tür \"3\" \u{1f511}",
        "text": "a\nb\\",
        "data": { "order": "1" },
        "link": "https://shop.example/a?b=c",
    });
    let content: Content = serde_json::from_str(&content.to_string()).unwrap();
    let full = Message {
        urgency: Urgency::Low,
        category: Some("orders".into()),
        replace_id: Some(ReplaceId::of(&"shop".into(), "order-1")),
        content,
        traceparent: Some("00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01".into()),
        ..message([user("ann"), user_device("bob's", "phone \"1\"")])
    };
    let messages = [Arc::new(full), some_message()];
    accept_as(&store, &messages, false).await;

    let mut taken = store.take_messages_now(Lane::Direct, 10).await.unwrap();
    taken.sort_by_key(|message| message.id);
    assert_eq!(taken.len(), 2);
    for (taken, message) in taken.iter().zip(&messages) {
        assert_eq!((taken.id, &taken.app), (message.id, &message.app));
        assert_eq!((taken.lane, taken.urgency), (message.lane, message.urgency));
        assert_eq!(taken.category, message.category);
        assert_eq!(taken.replace_id, message.replace_id);
        assert_eq!(taken.expires_at, message.expires_at);
        assert_eq!(taken.recipients, message.recipients);
        assert_eq!(taken.traceparent, message.traceparent);
        let [title, text] = [&taken.content, &message.content]
            .map(|content| (content.title.clone(), content.text.clone()));
        assert_eq!(title, text);
        assert_eq!(taken.content.link, message.content.link);
        // It waited since it was accepted, because the node had no room.
        let [entry] = taken.story.entries() else {
            panic!("{:?}", taken.story);
        };
        assert_eq!(entry.reason, Some(Reason::ServerBusy.into()));
        assert!((now() - 10_000..=now()).contains(&entry.at));
    }
    let data = taken[0].content.data.as_ref().unwrap().get();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(data).unwrap(),
        json!({ "order": "1" })
    );
}

/// Somebody may ask before a node has room for it.
#[tokio::test]
async fn a_message_that_waits_for_room_tells_why() {
    let database = TestDatabase::new();
    let store = database.open().await;
    for waits_for in [None, Some(Reason::ServerBusy), Some(Reason::SpeedLimit)] {
        let message = some_message();
        let new = NewMessage {
            message: Arc::clone(&message),
            waits_for: waits_for.map(|reason| (now(), reason)),
        };
        store.accept_now(vec![new], None).await.unwrap();
        let why = store.why(&message.app, message.id, "ann").await;
        let story = why.unwrap().unwrap().story;
        let reasons = story.entries().iter().map(|entry| entry.reason.clone());
        let expected = waits_for.map(|reason| Some(reason.into()));
        assert!(reasons.eq(expected), "{story:?}");
    }
}

#[tokio::test]
async fn a_message_with_a_lease_is_not_taken() {
    let database = TestDatabase::new();
    let (store, other) = (database.open().await, database.open().await);
    accept(&store, &[some_message(), urgent_message([user("ann")])]).await;
    for store in [&store, &other] {
        for lane in [Lane::Urgent, Lane::Direct] {
            assert_eq!(store.take_messages_now(lane, 10).await.unwrap().len(), 0);
        }
    }
}

#[tokio::test]
async fn the_same_request_is_accepted_once() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let first = request(3);
    let accept = async |messages: &[Arc<Message>], key| {
        let messages = messages.iter().map(new).collect();
        store.accept_now(messages, key).await.unwrap()
    };
    assert_eq!(
        accept(&first, key("shop", "a", "1")).await,
        Accepted::Stored
    );
    let repeated = Accepted::Repeated {
        first: first[0].id,
        count: 3,
    };
    assert_eq!(accept(&request(3), key("shop", "a", "1")).await, repeated);
    assert_eq!(
        accept(&request(3), key("shop", "a", "2")).await,
        Accepted::Conflict
    );
    assert_eq!(
        accept(&request(3), key("blog", "a", "1")).await,
        Accepted::Stored
    );
    assert_eq!(accept(&request(1), None).await, Accepted::Stored);
    let mut connection = database.connect().await;
    assert_eq!(number(&mut connection, COUNT).await, 7);
    // Nothing of the repeated requests waits for its release.
    assert!(store.unclaimed.is_empty());
}

#[tokio::test]
async fn repeats_in_one_transaction_are_noticed() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let old = request(1);
    store
        .accept_now(old.iter().map(new).collect(), key("shop", "old", "1"))
        .await
        .unwrap();
    let hold = Hold::start(&store, Queue::Accept).await;
    let calls = [
        ("a", "1"),
        ("a", "1"),
        ("a", "2"),
        ("old", "1"),
        ("b", "1"),
        ("old", "2"),
    ];
    let mut requests = Vec::new();
    for (name, body) in calls {
        let (store, request) = (store.clone(), request(2));
        let first = request[0].id;
        let accept = async move {
            let messages = request.iter().map(new).collect();
            store.accept_now(messages, key("shop", name, body)).await
        };
        requests.push((first, tokio::spawn(accept)));
        settle().await;
    }
    hold.end().await;
    let first = requests[0].0;
    let mut answers = Vec::new();
    for (_, request) in requests {
        answers.push(request.await.unwrap().unwrap());
    }
    let expected = [
        Accepted::Stored,
        Accepted::Repeated { first, count: 2 },
        Accepted::Conflict,
        Accepted::Repeated {
            first: old[0].id,
            count: 1,
        },
        Accepted::Stored,
        Accepted::Conflict,
    ];
    assert_eq!(answers, expected);
    let mut connection = database.connect().await;
    assert_eq!(number(&mut connection, COUNT).await, 5);
}

/// Two nodes get the same request at the same time.
#[tokio::test]
async fn only_one_of_two_nodes_accepts_a_request() {
    let database = TestDatabase::new();
    let stores = [database.open().await, database.open().await];
    for round in 0..20 {
        let accepts = stores.iter().map(|store| {
            let messages = request(1);
            let key = key("shop", &format!("{round}"), "1");
            async move {
                let messages = messages.iter().map(new).collect();
                store.accept_now(messages, key).await.unwrap()
            }
        });
        let answers = futures_util::future::join_all(accepts).await;
        let stored = answers.iter().filter(|it| **it == Accepted::Stored);
        assert_eq!(stored.count(), 1, "{answers:?}");
        let is_repeated = |answer: &Accepted| matches!(answer, Accepted::Repeated { count: 1, .. });
        assert!(answers.iter().any(is_repeated), "{answers:?}");
    }
    let mut connection = database.connect().await;
    assert_eq!(number(&mut connection, COUNT).await, 20);
}

#[tokio::test]
async fn a_wrong_request_does_not_fail_the_others() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let stored = some_message();
    accept(&store, &[Arc::clone(&stored)]).await;
    let hold = Hold::start(&store, Queue::Accept).await;
    let requests = (0..7).map(|position| {
        let store = store.clone();
        let message = match position {
            // The database has this ID already.
            4 => Arc::clone(&stored),
            _ => some_message(),
        };
        tokio::spawn(async move { store.accept_now(vec![new(&message)], None).await })
    });
    let requests: Vec<_> = requests.collect();
    settle().await;
    hold.end().await;
    for (position, request) in requests.into_iter().enumerate() {
        let result = request.await.unwrap();
        assert_eq!(result.is_ok(), position != 4, "{result:?}");
    }
    // The message that was stored before keeps its lease.
    assert!(store.unclaimed.is_empty());
}

/// The node lost its lease while they waited. The first one was reserved before that.
#[tokio::test]
async fn requests_that_wait_together_have_the_lease_that_each_was_made_for() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let hold = Hold::start(&store, Queue::Accept).await;
    let current = store.lease().node();
    let requests = [current + 1, current, current, current + 1].map(|node| {
        let store = store.clone();
        let messages = vec![new(&some_message())];
        tokio::spawn(async move { store.accept(node, messages, None).await })
    });
    settle().await;
    hold.end().await;
    let mut stored = Vec::new();
    for request in requests {
        stored.push(request.await.unwrap().is_ok());
    }
    assert_eq!(stored, [false, true, true, false]);
    let mut connection = database.connect().await;
    assert_eq!(number(&mut connection, COUNT).await, 2);
}

#[tokio::test]
async fn requests_are_refused_when_too_many_bytes_wait() {
    let database = TestDatabase::new();
    let store = database.open().await;
    // PostgreSQL has a transaction for each, and SQLite one for all.
    let hold = Hold::start(&store, Queue::Accept).await;
    let large = || {
        let text = Some("x".repeat(1024 * 1024).into());
        let content = Content {
            text,
            ..Content::default()
        };
        Arc::new(Message {
            content,
            ..message([user("ann")])
        })
    };
    let requests = (0..3).map(|_| {
        let store = store.clone();
        tokio::spawn(async move { store.accept_now(vec![new(&large())], None).await })
    });
    let requests: Vec<_> = requests.collect();
    settle().await;
    let refused = store.accept_now(vec![new(&large())], None).await;
    assert!(matches!(refused, Err(StoreError::Busy)), "{refused:?}");
    // Urgent messages have room of their own.
    let urgent = tokio::spawn({
        let store = store.clone();
        async move { accept(&store, &[urgent_message([user("ann")])]).await }
    });
    settle().await;
    hold.end().await;
    urgent.await.unwrap();
    for request in requests {
        assert_eq!(request.await.unwrap().unwrap(), Accepted::Stored);
    }
    accept(&store, &[some_message()]).await;
}

#[tokio::test]
async fn nothing_is_stored_for_a_caller_who_left_before() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let hold = Hold::start(&store, Queue::Accept).await;
    let request = tokio::spawn({
        let store = store.clone();
        async move { accept(&store, &[some_message()]).await }
    });
    settle().await;
    request.abort();
    hold.end().await;
    accept(&store, &[some_message()]).await;
    let mut connection = database.connect().await;
    assert_eq!(number(&mut connection, COUNT).await, 1);
    assert!(store.unclaimed.is_empty());
}

/// The messages that a lost caller or a lost answer leaves behind are due after their release.
async fn check_release(database: &TestDatabase, store: &Store, expected: usize) {
    let mut connection = database.connect().await;
    let leased = "SELECT count(*) FROM open_messages WHERE lease IS NOT NULL";
    assert_eq!(number(&mut connection, leased).await, expected as i64);
    let unclaimed = timeout(Duration::from_secs(5), store.unclaimed.added());
    unclaimed.await.expect("nobody has them");
    store.release_unclaimed().await.unwrap();
    let explained = "SELECT count(*) FROM open_messages WHERE story LIKE '%server_busy%'";
    assert_eq!(number(&mut connection, explained).await, expected as i64);
    let taken = store.take_messages_now(Lane::Direct, 10).await.unwrap();
    assert_eq!(taken.len(), expected);
    // The search goes on for a while, but never takes them away again.
    store.release_unclaimed().await.unwrap();
    assert_eq!(number(&mut connection, leased).await, expected as i64);
}

#[tokio::test]
async fn messages_of_a_caller_who_left_during_the_commit_are_released() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let messages = request(2);
    let mut call = Box::pin(store.accept_now(messages.iter().map(new).collect(), None));
    assert!(futures_util::poll!(&mut call).is_pending());
    let mut connection = database.connect().await;
    while number(&mut connection, COUNT).await == 0 {
        settle().await;
    }
    settle().await;
    drop(call);
    check_release(&database, &store, 2).await;
}

#[tokio::test]
async fn messages_without_an_answer_are_released_when_they_were_stored() {
    for answer in LostAnswer::ALL {
        let database = TestDatabase::new();
        let store = database.open().await;
        store.writer.lose_answer(0, answer);
        let messages = request(2);
        let result = store
            .accept_now(messages.iter().map(new).collect(), key("shop", "a", "1"))
            .await;
        assert!(
            matches!(result, Err(StoreError::Unconfirmed(_))),
            "{result:?}"
        );
        let expected = if answer == LostAnswer::Stored { 2 } else { 0 };
        check_release(&database, &store, expected).await;
        // The caller repeats the request, and learns whether it was stored.
        let repeated = store
            .accept_now(request(2).iter().map(new).collect(), key("shop", "a", "1"))
            .await;
        let first = messages[0].id;
        let expected = match answer {
            LostAnswer::Stored => Accepted::Repeated { first, count: 2 },
            LostAnswer::NotStored => Accepted::Stored,
        };
        assert_eq!(repeated.unwrap(), expected);
    }
}

/// Nobody would look for its rows again.
#[tokio::test]
async fn a_node_that_another_one_took_over_accepts_nothing() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let mut connection = database.connect().await;
    sqlx::query("UPDATE nodes SET lease_until = 0")
        .execute(&mut connection)
        .await
        .unwrap();
    let result = store
        .accept_now(vec![new(&some_message())], key("shop", "a", "1"))
        .await;
    assert!(matches!(result, Err(StoreError::Refused(_))), "{result:?}");
    assert_eq!(number(&mut connection, COUNT).await, 0);
    let keys = "SELECT count(*) FROM idempotency_keys";
    assert_eq!(number(&mut connection, keys).await, 0);
    let story = "SELECT max(story) FROM open_messages";
    assert_eq!(text(&mut connection, story).await, None);
}
