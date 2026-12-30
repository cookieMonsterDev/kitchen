use std::sync::Arc;

use super::*;
use crate::{
    model::{EventBatchId, EventBatchStatus, Lane},
    store::{EventBatchFilter, EventBatchState, Page, Queue, events::insert_events},
    webhooks::{EventBatch, EventQueue, EventsEnd, EventsEnded},
};

fn batch(webhook: &str, lane: Lane) -> EventBatch {
    EventBatch {
        id: EventBatchId::new(),
        webhook: webhook.into(),
        lane,
        tries: 0,
        count: 2,
        // The spaces and the escapes belong to the signed text.
        body: r#"{"b":1,  "a":"\u00fc ü\" \u0000"}"#.into(),
    }
}

fn ended(id: EventBatchId, end: EventsEnd) -> Vec<EventsEnded> {
    vec![EventsEnded { id, end }]
}

impl Setup {
    /// Stores a batch as the recorder does.
    async fn batch(&self, webhook: &str, lane: Lane, due_at: Millis) -> EventBatchId {
        let batch = batch(webhook, lane);
        let id = batch.id;
        self.insert(batch, None, due_at).await;
        id
    }

    async fn insert(&self, batch: EventBatch, lease: Option<NodeId>, due_at: Millis) {
        let engine = self.store.engine;
        let insert = self
            .store
            .writer
            .run(Queue::Other, batch, move |batch, connection| {
                let batches = std::slice::from_ref(batch);
                Box::pin(insert_events(connection, engine, batches, lease, due_at))
            });
        insert.await.unwrap();
    }

    async fn take(&self, webhook: &str, limit: u32) -> Vec<EventBatchId> {
        let batches = self.store.take_events(webhook, limit).await.unwrap();
        batches.iter().map(|batch| batch.id).collect()
    }

    /// The IDs of a page, and where the next one begins.
    async fn list_batches(
        &self,
        webhooks: &[&str],
        status: Option<EventBatchStatus>,
        page: Page<EventBatchId>,
    ) -> (Vec<EventBatchId>, Option<EventBatchId>) {
        let webhooks = webhooks.iter().map(|name| Arc::from(*name)).collect();
        let filter = EventBatchFilter { webhooks, status };
        let page = self.store.event_batches(&filter, page).await.unwrap();
        let batches = page.batches.iter().map(|batch| batch.id);
        (batches.collect(), page.next)
    }

    /// State, tries and error of the only batch of a webhook.
    async fn state(&self, webhook: &str) -> (EventBatchState, u32, Option<Box<str>>) {
        let filter = EventBatchFilter {
            webhooks: [webhook.into()].into(),
            status: None,
        };
        let page = Page {
            limit: 9,
            after: None,
        };
        let batches = self.store.event_batches(&filter, page).await.unwrap();
        let [batch] = &batches.batches[..] else {
            panic!("{batches:?}");
        };
        (batch.state, batch.tries, batch.last_error.clone())
    }
}

#[tokio::test]
async fn a_batch_keeps_its_exact_text() {
    let mut setup = Setup::new().await;
    let node = setup.store.lease().node();
    let of_node = batch("other", Lane::Urgent);
    setup.insert(of_node, Some(node), now()).await;
    // The node that stored it sends it at once, as its first try.
    let tries = "SELECT tries FROM event_batches WHERE lease IS NOT NULL";
    assert_eq!(setup.number(tries).await, 1);
    assert!(setup.take("other", 9).await.is_empty());

    let stored = batch("main", Lane::Urgent);
    setup.insert(stored.clone(), None, now()).await;
    let taken = setup.store.take_events("main", 9).await.unwrap();
    assert_eq!(taken, [EventBatch { tries: 1, ..stored }]);
}

#[tokio::test]
async fn a_batch_with_damaged_numbers_stops_no_other_one() {
    let mut setup = Setup::new().await;
    let damaged = setup.batch("main", Lane::Direct, now() - 20).await;
    let change = "UPDATE event_batches SET tries = -5, event_count = -5";
    setup.execute(change).await;
    let other = setup.batch("main", Lane::Direct, now() - 10).await;
    assert_eq!(setup.take("main", 9).await, [damaged, other]);
}

/// The list goes on after a page that has only such a batch.
#[tokio::test]
async fn a_batch_of_a_newer_version_hides_no_other_one() {
    let mut setup = Setup::new().await;
    let mut batches = Vec::new();
    for _ in 0..4 {
        batches.insert(0, setup.batch("main", Lane::Direct, now()).await);
    }
    for (id, change) in [(batches[1], "lane = 99"), (batches[2], "tries = -5")] {
        let change = format!("UPDATE event_batches SET {change} WHERE id = $1");
        let change = sqlx::query(sqlx::AssertSqlSafe(change)).bind(id.0.to_vec());
        change.execute(&mut setup.connection).await.unwrap();
    }
    let mut found = Vec::new();
    let mut after = None;
    loop {
        let (batches, next) = setup
            .list_batches(&["main"], None, Page { limit: 1, after })
            .await;
        found.extend(batches);
        if next.is_none() {
            break;
        }
        after = next;
    }
    assert_eq!(found, [batches[0], batches[3]]);
}

#[tokio::test]
async fn takes_urgent_batches_first_and_only_those_that_are_due() {
    let setup = Setup::new().await;
    let now = now();
    let late = setup.batch("main", Lane::Direct, now - 10).await;
    let early = setup.batch("main", Lane::Direct, now - 20).await;
    let campaign = setup.batch("main", Lane::Campaign, now - 30).await;
    let urgent = setup.batch("main", Lane::Urgent, now).await;
    let later = setup.batch("main", Lane::Urgent, now + 60_000).await;
    let other = setup.batch("other", Lane::Urgent, now).await;

    assert_eq!(setup.take("main", 2).await, [urgent, early]);
    assert_eq!(setup.take("main", 9).await, [late, campaign]);
    assert!(setup.take("main", 9).await.is_empty());
    assert_eq!(setup.take("other", 9).await, [other]);
    let filter = EventBatchFilter {
        webhooks: ["main".into()].into(),
        status: None,
    };
    let page = Page {
        limit: 1,
        after: None,
    };
    let newest = setup.store.event_batches(&filter, page).await.unwrap();
    let newest = newest.batches;
    assert_eq!(newest[0].id, later);
    assert_eq!(newest[0].state, EventBatchState::Waiting(now + 60_000));
}

#[tokio::test(flavor = "multi_thread")]
async fn two_nodes_never_take_the_same_batch() {
    let setup = Setup::new().await;
    let mut expected = Vec::new();
    for _ in 0..60 {
        expected.push(setup.batch("main", Lane::Direct, now() - 1).await);
    }
    let mut tasks = Vec::new();
    for _ in 0..3 {
        let store = setup.database.open().await;
        tasks.push(tokio::spawn(async move {
            let mut taken = Vec::new();
            // Another node can have those that it found, so an empty answer is not the end.
            for _ in 0..30 {
                let batches = store.take_events("main", 5).await.unwrap();
                taken.extend(batches.into_iter().map(|batch| batch.id));
            }
            taken
        }));
    }
    let mut taken = Vec::new();
    for task in tasks {
        taken.extend(task.await.unwrap());
    }
    taken.sort_unstable();
    expected.sort_unstable();
    assert_eq!(taken, expected);
}

#[tokio::test]
async fn a_batch_ends_in_one_of_four_ways() {
    let mut setup = Setup::new().await;
    let id = setup.batch("main", Lane::Direct, now() - 5).await;
    let end = async |setup: &Setup, end| {
        assert_eq!(setup.take("main", 9).await, [id]);
        setup.store.end_events(ended(id, end)).await.unwrap();
    };

    end(&setup, EventsEnd::GivenBack).await;
    let (state, tries, error) = setup.state("main").await;
    assert!(matches!(state, EventBatchState::Waiting(at) if at <= now()));
    assert_eq!((tries, error), (0, None));

    let due_at = now();
    let error = "status 500";
    let later = EventsEnd::Later {
        due_at,
        error: error.into(),
    };
    end(&setup, later).await;
    let expected = (EventBatchState::Waiting(due_at), 1, Some(error.into()));
    assert_eq!(setup.state("main").await, expected);

    // One that goes back keeps the error of its last try.
    end(&setup, EventsEnd::GivenBack).await;
    let (_, tries, last_error) = setup.state("main").await;
    assert_eq!((tries, last_error.as_deref()), (1, Some(error)));

    let failed = EventsEnd::Failed {
        error: "status 410".into(),
    };
    end(&setup, failed).await;
    let expected = (EventBatchState::Failed, 2, Some("status 410".into()));
    assert_eq!(setup.state("main").await, expected);
    assert!(setup.take("main", 9).await.is_empty());

    let webhooks = ["main".into()].into();
    let batch = setup.store.redeliver(&webhooks, id).await.unwrap();
    let batch = batch.unwrap();
    assert!(matches!(batch.state, EventBatchState::Waiting(_)));
    assert_eq!((batch.id, batch.tries, batch.count), (id, 0, 2));
    end(&setup, EventsEnd::Delivered).await;
    let count = "SELECT count(*) FROM event_batches";
    assert_eq!(setup.number(count).await, 0);
    let gone = setup.store.redeliver(&webhooks, id).await.unwrap();
    assert_eq!(gone, None);
}

#[tokio::test]
async fn a_node_without_the_lease_can_only_tell_that_a_batch_was_delivered() {
    let setup = Setup::new().await;
    let id = setup.batch("main", Lane::Direct, now()).await;
    let other = setup.database.open().await;
    let taken = other.take_events("main", 9).await.unwrap();
    assert_eq!(taken.len(), 1);
    let failed = EventsEnd::Failed {
        error: "status 410".into(),
    };
    for end in [failed, EventsEnd::GivenBack] {
        setup.store.end_events(ended(id, end)).await.unwrap();
        let expected = (EventBatchState::Sending, 1, None);
        assert_eq!(setup.state("main").await, expected);
    }
    // One that is on its way is not sent twice.
    let webhooks = ["main".into()].into();
    let batch = setup.store.redeliver(&webhooks, id).await.unwrap();
    assert_eq!(batch.unwrap().state, EventBatchState::Sending);
    assert_eq!(setup.state("main").await.1, 1);

    let delivered = ended(id, EventsEnd::Delivered);
    setup.store.end_events(delivered).await.unwrap();
    let gone = setup.store.redeliver(&webhooks, id).await.unwrap();
    assert_eq!(gone, None);
}

#[tokio::test]
async fn lists_the_batches_of_the_webhooks_of_a_key() {
    let setup = Setup::new().await;
    let mut main = Vec::new();
    for _ in 0..3 {
        main.insert(0, setup.batch("main", Lane::Direct, now()).await);
    }
    setup.batch("other", Lane::Direct, now()).await;
    setup.take("main", 1).await;
    let failed = EventsEnd::Failed { error: "".into() };
    let failed = ended(main[2], failed);
    setup.store.end_events(failed).await.unwrap();
    assert_eq!(setup.take("main", 1).await, [main[1]]);

    let page = |limit, after| Page { limit, after };
    let first = setup.list_batches(&["main"], None, page(2, None)).await;
    assert_eq!(first, (main[..2].into(), Some(main[1])));
    let second = setup.list_batches(&["main"], None, page(2, first.1)).await;
    assert_eq!(second, (main[2..].into(), None));
    let full = setup.list_batches(&["main"], None, page(3, None)).await;
    assert_eq!(full, (main.clone(), None));
    let statuses = [
        EventBatchStatus::Waiting,
        EventBatchStatus::Sending,
        EventBatchStatus::Failed,
    ];
    for (id, status) in main.iter().zip(statuses) {
        let found = setup
            .list_batches(&["main"], Some(status), page(9, None))
            .await;
        assert_eq!(found, (vec![*id], None));
    }
    let both = setup
        .list_batches(&["main", "other"], None, page(9, None))
        .await;
    assert_eq!(both.0.len(), 4);
    assert_eq!(
        setup.list_batches(&[], None, page(9, None)).await,
        (vec![], None)
    );

    let others = ["other".into()].into();
    let of_other_app = setup.store.redeliver(&others, main[2]).await.unwrap();
    assert_eq!(of_other_app, None);
}
