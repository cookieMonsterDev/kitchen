//! What the handlers need of the node behind them.

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use tokio::time::Instant;
use tokio_util::task::TaskTracker;

use crate::{
    dispatch::{Dispatcher, Preview},
    locks::lock,
    message::Message,
    model::{AppName, Lane, now},
    outage::OutageLog,
    providers::Providers,
    reason::Reason,
    shutdown::Shutdown,
    socket::SocketRegistry,
    store::{Accepted, IdempotencyKey, NewMessage, Registered, Registration, Store, StoreError},
    telemetry::Metrics,
};

/// How long a node is not ready after the database took no messages, unless it takes some before. Nothing
/// is written to find that out, so the next request may have to.
const FULL_TIME: Duration = Duration::from_secs(30);

/// This node.
#[derive(Clone)]
pub struct Node {
    pub store: Store,
    pub dispatcher: Arc<Dispatcher>,
    pub providers: Arc<Providers>,
    pub sockets: Arc<SocketRegistry>,
    pub metrics: Metrics,
    /// Shared by all parts of the node. Without it, each request would log that the database is down.
    pub database_outages: Arc<OutageLog>,
    /// When the database last took no messages, although it answered. The lease can be renewed on a full
    /// disk, because that needs no new room.
    pub full_at: Arc<Mutex<Option<Instant>>>,
    /// Tracks detached background tasks (such as in-flight `submit` commits and `read::look_again`)
    /// so graceful shutdown waits for them before releasing the lease and closing the store.
    pub tasks: TaskTracker,
    pub shutdown: Shutdown,
}

impl Node {
    /// Waits for the store, and notes whether it works. Each call of a request goes through it.
    pub async fn ask<T>(
        &self,
        question: impl Future<Output = Result<T, StoreError>>,
    ) -> Result<T, StoreError> {
        let answer = question.await;
        match &answer {
            Ok(_) => self.database_outages.record_success(),
            Err(error) => self.database_outages.record_failure(error),
        }
        answer
    }

    async fn store_and_send(
        &self,
        messages: Vec<Message>,
        key: Option<IdempotencyKey>,
    ) -> Result<Accepted, StoreError> {
        let messages: Vec<_> = messages.into_iter().map(Arc::new).collect();
        let node = self.store.lease().node();
        let accepted_at = now();
        let scheduled_at = |message: &Message| {
            message
                .options
                .as_deref()
                .and_then(|options| options.send_at)
                .filter(|&at| at > accepted_at)
        };
        let reserve = |lane: &Lane| {
            let immediate: Vec<_> = messages
                .iter()
                .filter(|message| message.lane == *lane && scheduled_at(message).is_none())
                .cloned()
                .collect();
            let first = immediate.first()?;
            let bytes = immediate.iter().map(|message| message.memory()).sum();
            let reserved = self
                .dispatcher
                .reserve(node, &first.app, *lane, immediate.len(), bytes);
            Some((immediate, reserved))
        };
        let lanes: Vec<_> = Lane::ALL.iter().map(reserve).collect();
        let mut has_scheduled = false;
        let new_messages: Vec<_> = messages
            .iter()
            .map(|message| {
                let waits_for = if let Some(send_at) = scheduled_at(message) {
                    has_scheduled = true;
                    Some((send_at, Reason::Scheduled))
                } else {
                    lanes[message.lane as usize]
                        .as_ref()
                        .and_then(|(_, reserved)| reserved.as_ref().err().copied())
                        .map(|reason| (accepted_at, reason))
                };
                NewMessage {
                    message: Arc::clone(message),
                    waits_for,
                }
            })
            .collect();
        let accepted = self.store.accept(node, new_messages, key).await?;
        if accepted == Accepted::Stored {
            for lane in Lane::ALL {
                let mut count = 0u64;
                let mut app = None;
                for message in messages.iter().filter(|message| message.lane == *lane) {
                    app.get_or_insert(&message.app);
                    count += 1;
                }
                if let Some(app) = app {
                    self.metrics.messages_accepted(app, *lane, count);
                }
            }
            for (immediate, reserved) in lanes.into_iter().flatten() {
                match reserved {
                    Ok(reservation) => self.dispatcher.send(immediate, reservation),
                    Err(_) => self.dispatcher.wake(),
                }
            }
            if has_scheduled {
                self.dispatcher.wake();
            }
        }
        Ok(accepted)
    }

    /// Why the node cannot do its work now.
    pub async fn problem(&self) -> Option<&'static str> {
        match self.ask(self.store.ping()).await {
            Ok(()) => {}
            Err(StoreError::Clock(_)) => {
                return Some("the clocks of this node and of the database differ too much");
            }
            Err(_) => return Some("the database cannot be read"),
        }
        let is_full = lock(&self.full_at).is_some_and(|at| at.elapsed() < FULL_TIME);
        if is_full {
            return Some(
                "the database takes no messages, because its disk is full or it only reads",
            );
        }
        let is_held = self.store.lease().is_held();
        (!is_held).then_some("the node cannot renew its lease in the database")
    }

    fn note_room(&self, accepted: &Result<Accepted, StoreError>) {
        match accepted {
            Ok(Accepted::Stored) => *lock(&self.full_at) = None,
            Err(error) if self.store.is_full(error) => *lock(&self.full_at) = Some(Instant::now()),
            _ => {}
        }
    }

    /// Stores the messages of one request and sends them. The answer comes after the commit.
    pub async fn submit(
        &self,
        messages: Vec<Message>,
        key: Option<IdempotencyKey>,
    ) -> Result<Accepted, StoreError> {
        let node = self.clone();
        // On a task of its own, because it has to end even when the client goes away: nobody would send
        // messages that are stored with the lease of this node.
        let work = self.tasks.spawn(async move {
            let accepted = node.store_and_send(messages, key).await;
            node.note_room(&accepted);
            accepted
        });
        self.ask(async {
            work.await
                .expect("the task neither panics nor is cancelled")
        })
        .await
    }

    pub async fn preview(&self, message: &Message, limit: usize) -> Result<Preview, StoreError> {
        self.ask(self.dispatcher.preview(message, limit)).await
    }

    pub async fn register(&self, registration: Registration) -> Result<Registered, StoreError> {
        let registered = self.ask(self.store.register(vec![registration])).await?;
        Ok(registered[0])
    }

    pub async fn erase(&self, app: &AppName, user: &str) -> Result<(), StoreError> {
        self.ask(self.store.erase(app, user)).await?;
        // The rest is a chore, which the dispatcher then finds at once.
        self.dispatcher.wake();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{iter, time::Duration};

    use kitchen_telemetry::testing::Logs;
    use tokio::time::sleep;

    use super::*;
    use crate::{
        api::testing::{TestApi, skip},
        config::Config,
        model::Status,
        reason::Reason,
        store::{StoreOptions, testing::TestDatabase},
        testing::{APP, message, user},
        webhooks::EventBuilder,
    };

    #[tokio::test]
    async fn stores_a_message_whose_client_went_away() {
        let api = TestApi::new().await;
        let mut answer = Box::pin(api.node.submit(vec![message([user("ann")])], None));
        assert!(futures_util::poll!(&mut answer).is_pending());
        drop(answer);

        let stored = async {
            loop {
                if let Some(message) = api.messages().await.pop() {
                    break message;
                }
                sleep(Duration::from_millis(10)).await;
            }
        };
        let stored = tokio::time::timeout(Duration::from_secs(10), stored).await;
        // This node holds it, although nothing runs here that sends it.
        assert_eq!(stored.unwrap().status, Status::Sending);
    }

    #[tokio::test]
    async fn a_message_without_room_is_stored_for_any_node_with_the_reason() {
        let api = TestApi::new().await;
        let (store, dispatcher) = (&api.node.store, &api.node.dispatcher);
        let node = store.lease().node();
        let reserve = || dispatcher.reserve(node, &APP.into(), Lane::Direct, 1_000, 1);
        let reservations: Vec<_> = iter::from_fn(|| reserve().ok()).collect();
        let sent = message([user("ann")]);
        api.node.submit(vec![sent], None).await.unwrap();
        drop(reservations);

        let taken = store.take_messages_now(Lane::Direct, 10).await.unwrap();
        let reasons = taken.iter().map(|it| &it.story.entries()[0].reason);
        assert!(reasons.eq([&Some(Reason::ServerBusy.into())]));
    }

    #[tokio::test]
    async fn a_scheduled_message_is_stored_without_a_lease_until_send_at() {
        let api = TestApi::new().await;
        let send_at = now() + 60_000;
        let mut msg = message([user("ann")]);
        msg.options = Some(Box::new(crate::message::Options {
            send_at: Some(send_at),
            ..crate::message::Options::default()
        }));
        msg.expires_at = send_at + 60_000;
        let id = msg.id;

        api.node.submit(vec![msg], None).await.unwrap();

        // Not taken yet because `send_at` is in the future.
        assert!(
            api.node
                .store
                .take_messages_now(Lane::Direct, 10)
                .await
                .unwrap()
                .is_empty()
        );
        let due = api.node.store.next_due().await.unwrap();
        assert_eq!(due.messages, Some(send_at));
        let why = api
            .node
            .store
            .why(&APP.into(), id, "ann")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(why.message.status, Status::Queued);
        assert_eq!(
            why.story.entries()[0].reason,
            Some(Reason::Scheduled.into())
        );
        assert_eq!(why.story.entries()[0].until, Some(send_at));
    }

    #[tokio::test]
    async fn logs_once_that_the_database_is_down() {
        let api = TestApi::new().await;
        let node = &api.node;
        assert_eq!(node.problem().await, None);
        node.store.close().await;
        let app = APP.into();
        let (logs, _guards) = Logs::collect();
        for _ in 0..3 {
            assert!(node.problem().await.is_some());
            let devices = node.ask(node.store.devices(&app, "hunter2")).await;
            assert!(devices.is_err());
        }
        let lines = logs.lines();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(!lines[0].contains("hunter2"));
    }

    #[tokio::test]
    async fn is_not_ready_without_its_lease() {
        let config = Config::for_tests("/unused".as_ref());
        let options = StoreOptions {
            lease_duration: Duration::from_millis(1),
            events: EventBuilder::new(&config.apps, &config.webhooks),
            metrics: Metrics::default(),
        };
        let database = TestDatabase::new();
        let node = Node {
            store: database.open_with(options).await.unwrap(),
            ..TestApi::new().await.node
        };
        sleep(Duration::from_millis(5)).await;
        let problem = "the node cannot renew its lease in the database";
        assert_eq!(node.problem().await, Some(problem));
    }

    #[tokio::test]
    async fn is_not_ready_while_the_database_takes_no_messages() {
        let api = TestApi::new().await;
        let send = async || api.node.submit(vec![message([user("ann")])], None).await;
        let problem = "the database takes no messages, because its disk is full or it only reads";
        api.node.store.refuse_next_write().await;
        send().await.unwrap_err();
        assert_eq!(api.node.problem().await, Some(problem));
        // One that is stored tells that there is room again.
        send().await.unwrap();
        assert_eq!(api.node.problem().await, None);

        api.node.store.refuse_next_write().await;
        send().await.unwrap_err();
        skip(FULL_TIME - Duration::from_secs(5)).await;
        assert_eq!(api.node.problem().await, Some(problem));
        // Without requests, nothing else would tell.
        skip(Duration::from_secs(5)).await;
        assert_ne!(api.node.problem().await, Some(problem));
    }

    /// No node would be ready for a while after each restart of the server. SQLite has none.
    #[tokio::test]
    async fn is_ready_as_soon_as_the_database_is_back() {
        let api = TestApi::new().await;
        if api.node.store.end_next_write(&api.database).await {
            let sent = vec![message([user("ann")])];
            api.node.submit(sent, None).await.unwrap_err();
            assert_eq!(api.node.problem().await, None);
        }
    }
}
