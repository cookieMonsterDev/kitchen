//! How many statements the way of a message needs.

use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, Mutex},
    thread::ThreadId,
    time::Duration,
};

use sqlx::{AssertSqlSafe, Executor};
use tracing::{
    Event, Subscriber,
    field::{Field, Visit},
    subscriber::set_global_default,
};
use tracing_subscriber::{Layer, filter, layer::Context, prelude::*};

use super::{accept, settle};
use crate::{
    config::Config,
    message::Message,
    model::{Lane, ProviderKind, Status, now},
    reason::Reason,
    store::{
        Asked, Finished, Held, NewMessage, NewWait, Partial, Queue, Results, Store, StoreOptions,
        testing::TestDatabase,
    },
    story::{Entry, Story},
    telemetry::Metrics,
    testing::{ended, message, user, user_device},
    webhooks::{EventBuilder, EventFilter, EventKind},
};

/// The statements of all threads, by their first words. SQLite runs them on a thread of its connection.
static SEEN: LazyLock<Mutex<HashMap<ThreadId, Vec<String>>>> = LazyLock::new(|| {
    let layer = Statements.with_filter(filter::filter_fn(|event| event.target() == "sqlx::query"));
    // `init` would also set the logger of the process, and fail when another test did so before.
    set_global_default(tracing_subscriber::registry().with(layer)).unwrap();
    Mutex::default()
});

struct Statements;

impl<S: Subscriber> Layer<S> for Statements {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        struct Summary(String);
        impl Visit for Summary {
            fn record_str(&mut self, field: &Field, value: &str) {
                if field.name() == "summary" {
                    value.clone_into(&mut self.0);
                }
            }
            fn record_debug(&mut self, _: &Field, _: &dyn std::fmt::Debug) {}
        }
        let mut summary = Summary(String::new());
        event.record(&mut summary);
        // The first statement can come while the layer is set.
        if let Some(seen) = LazyLock::get(&SEEN) {
            let mut seen = seen.lock().unwrap();
            let thread = seen.entry(std::thread::current().id()).or_default();
            thread.push(summary.0);
        }
    }
}

/// The connection on which statements are counted.
#[derive(Clone, Copy)]
enum On {
    Writer,
    Loader,
}

/// The statements that `work` runs on this connection, without the start and the end of transactions, and
/// without the settings of new connections.
async fn statements(store: &Store, on: On, work: impl Future<Output = ()>) -> Vec<String> {
    LazyLock::force(&SEEN);
    let marks = ["start", "end"].map(|mark| format!("{mark}_{}", fastrand::u64(..)));
    mark(store, on, &marks[0]).await;
    work.await;
    mark(store, on, &marks[1]).await;
    let mut seen = SEEN.lock().unwrap();
    let find = |thread: &[String], mark| thread.iter().position(|it| it.contains(mark));
    let thread = seen
        .values_mut()
        .find(|thread| find(thread, &marks[1]).is_some());
    let thread = thread.expect("the marks are logged");
    let [start, end] = marks.each_ref().map(|mark| find(thread, mark).unwrap());
    let statements = thread.drain(start..=end).collect::<Vec<_>>();
    let is_counted = |statement: &String| {
        !["BEGIN", "COMMIT", "SET "]
            .iter()
            .any(|word| statement.starts_with(word))
    };
    let statements = statements[1..end - start].iter();
    statements.filter(|it| is_counted(it)).cloned().collect()
}

async fn mark(store: &Store, on: On, mark: &str) {
    let query = format!("SELECT '{mark}'");
    match on {
        On::Writer => {
            let mark = store.writer.run(Queue::Other, query, |query, connection| {
                let query = AssertSqlSafe(query.clone());
                Box::pin(async move { connection.execute(query).await.map(|_| ()) })
            });
            mark.await.unwrap();
        }
        On::Loader => {
            let mut connection = store.loader(Lane::Direct).acquire().await.unwrap();
            connection.execute(AssertSqlSafe(query)).await.unwrap();
        }
    }
}

/// Messages to a user, a device and another device.
fn messages(count: usize) -> Vec<Arc<Message>> {
    let recipients = || {
        [
            user("ann"),
            user_device("bob", "phone"),
            user_device("cat", "phone"),
        ]
    };
    (0..count)
        .map(|_| Arc::new(message(recipients())))
        .collect()
}

/// The steps of so many messages of which a first delivery ends, a second one waits, and the third one
/// ends last.
async fn steps(count: usize, events: &EventFilter) -> Vec<Vec<String>> {
    let database = TestDatabase::new();
    let mut config = Config::for_tests("/unused".as_ref());
    config.webhooks[0].events = events.clone();
    let options = StoreOptions {
        lease_duration: Duration::from_secs(30),
        events: EventBuilder::new(&config.apps, &config.webhooks),
        metrics: Metrics::default(),
    };
    let store = &database.open_with(options).await.unwrap();
    let messages = messages(count);
    let writes = async |work: std::pin::Pin<Box<dyn Future<Output = ()> + '_>>| {
        statements(store, On::Writer, work).await
    };
    let mut steps = Vec::new();

    let finished = |message: &Arc<Message>| Finished {
        message: Arc::clone(message),
        finished_at: now(),
        deliveries: ["ann", "bob", "cat"]
            .map(|user| ended(user, "phone", Status::Accepted, None))
            .into(),
    };
    steps.push(writes(Box::pin(accept(store, &messages))).await);
    let results = Results {
        finished: messages.iter().map(finished).collect(),
        ..Results::default()
    };
    steps.push(
        writes(Box::pin(async {
            store.record_now(results).await.unwrap();
        }))
        .await,
    );

    let messages = self::messages(count);
    accept(store, &messages).await;
    let partial = |message: &Arc<Message>| Partial {
        message: Arc::clone(message),
        deliveries: vec![ended(
            "ann",
            "phone",
            Status::Failed,
            Some(Reason::DeviceGone),
        )],
        were_waiting: false,
        gives_up_lease: true,
    };
    let new_wait = |message: &Arc<Message>| {
        let mut story = Story::default();
        story.push(Entry::waiting(now(), Reason::SpeedLimit, None));
        NewWait {
            message: Arc::clone(message),
            user: "bob".into(),
            device: "phone".into(),
            provider: Some(ProviderKind::Fcm),
            due_at: now(),
            reason: Reason::SpeedLimit,
            tries: 1,
            story,
            was_waiting: false,
        }
    };
    let results = Results {
        partial: messages.iter().map(partial).collect(),
        waits: messages.iter().map(new_wait).collect(),
        ..Results::default()
    };
    steps.push(
        writes(Box::pin(async {
            store.record_now(results).await.unwrap();
        }))
        .await,
    );

    let mut waits = Vec::new();
    let take = async {
        waits = store.take_waiting_now(Lane::Direct, 1000).await.unwrap();
    };
    steps.push(writes(Box::pin(take)).await);
    assert_eq!(waits.len(), count);
    let held = Held {
        messages: Vec::new(),
        waits: waits
            .iter()
            .map(|wait| (wait.message.id, wait.user.clone(), wait.device.clone()))
            .collect(),
    };
    let release = async {
        store
            .release_now(held, Reason::ServerRestarted)
            .await
            .unwrap();
    };
    steps.push(writes(Box::pin(release)).await);
    let waits = store.take_waiting_now(Lane::Direct, 1000).await.unwrap();
    let results = Results {
        waits: waits
            .iter()
            .map(|wait| NewWait {
                was_waiting: true,
                ..new_wait(&wait.message)
            })
            .collect(),
        ..Results::default()
    };
    steps.push(
        writes(Box::pin(async {
            let recorded = store.record_now(results).await.unwrap();
            assert_eq!(recorded.lost, []);
        }))
        .await,
    );
    let waits = store.take_waiting_now(Lane::Direct, 1000).await.unwrap();
    let results = Results {
        partial: waits
            .into_iter()
            .map(|wait| Partial {
                deliveries: vec![ended(&wait.user, &wait.device, Status::Accepted, None)],
                message: wait.message,
                were_waiting: true,
                gives_up_lease: false,
            })
            .collect(),
        ..Results::default()
    };
    steps.push(
        writes(Box::pin(async {
            let recorded = store.record_now(results).await.unwrap();
            assert_eq!(recorded.lost, []);
        }))
        .await,
    );

    let messages = self::messages(count);
    let news = messages.iter().map(|message| NewMessage {
        message: Arc::clone(message),
        waits_for: Some((now(), Reason::ServerBusy)),
    });
    store.accept_now(news.collect(), None).await.unwrap();
    let take = async {
        let taken = store.take_messages_now(Lane::Direct, 1000).await.unwrap();
        assert_eq!(taken.len(), count);
    };
    steps.push(writes(Box::pin(take)).await);

    let ids: Vec<_> = messages.iter().map(|message| message.id).collect();
    let app = &messages[0].app;
    let user = "ann";
    let asked = vec![
        Asked {
            app,
            user,
            device: None
        };
        count
    ];
    let load = async {
        store.load(Lane::Direct, &asked, false).await.unwrap();
        store.handled_before(&ids).await.unwrap();
        store.replace_older(&messages).await.unwrap();
    };
    steps.push(statements(store, On::Loader, load).await);
    settle().await;
    steps
}

#[tokio::test]
async fn a_thousand_messages_need_as_many_statements_as_one() {
    let all = EventFilter::parse(EventKind::ALL.iter().map(|kind| kind.name())).unwrap();
    // Accept, finish, record in part, take the waits, release them, let them wait again, finish the last
    // ones, take messages, load. Messages that were accepted have events only when a webhook asks for them.
    for (events, expected) in [
        (EventFilter::default(), [1, 3, 3, 1, 1, 3, 6, 1, 2]),
        (all, [1, 4, 3, 1, 1, 3, 7, 1, 2]),
    ] {
        let one = steps(1, &events).await;
        assert_eq!(one, steps(1000, &events).await);
        let counts: Vec<_> = one.iter().map(Vec::len).collect();
        assert_eq!(counts, expected, "{one:#?}");
    }
}
