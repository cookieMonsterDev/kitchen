//! The connections to Redis.

use std::{
    io,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use redis::{
    AsyncConnectionConfig, Client, Cmd, ErrorKind, FromRedisValue, InfoDict, Pipeline, RedisError,
    ServerErrorKind, Value,
    aio::{ConnectionLike, MultiplexedConnection, PubSubSink, PubSubStream},
};
use tokio::{sync::watch, time::timeout};
use tokio_util::sync::CancellationToken;
use tracing::warn;
use uuid::Uuid;

use super::{
    Down, MAX_BATCH,
    keys::{Keys, Topic, topic_key},
    scripts::{ALL, REGISTER, RELEASE},
};
use crate::outgoing::Throttle;

/// Time for a connection, with everything that is needed before the first command.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Time for the answer to a command. A server that needs longer counts as broken.
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(3);

/// Time between two messages in the log about refusals. A client can cause one after the other.
const LOG_INTERVAL: Duration = Duration::from_secs(10);

/// Time to write everything again after an interruption, before others clear up after what the node
/// was until then.
const MOVE_TIME: Duration = Duration::from_mins(1);

/// Time that all nodes have to come back after Redis has restarted. Until then no order succeeds.
const RETURN_TIME: Duration = Duration::from_secs(10);

/// The way to Redis, whether or not there is a connection now.
pub struct Link {
    client: Client,
    prefix: String,
    session: watch::Sender<Option<Session>>,
    /// The nodes that this one has been in earlier sessions, as far as others may still count them.
    former_nodes: Mutex<Vec<String>>,
    last_sign: Mutex<LastSign>,
    refusals: Arc<Throttle>,
}

/// What was true when Redis heard from this node for the last time.
#[derive(Default)]
struct LastSign {
    /// The name of the node.
    node: String,
    /// The number of the run of Redis.
    run: u64,
    /// The number of the last order of the backend. If the node has got others since then, it does not
    /// know whether these are all.
    order: u64,
}

/// One time without an interruption. Nobody knows which of the last commands before an interruption
/// Redis has carried out. So for others the node is a new one after it, and all that the former one
/// has left in Redis is removed, like that of a node that died.
#[derive(Clone)]
pub struct Session {
    pub keys: Arc<Keys>,
    connection: MultiplexedConnection,
    refusals: Arc<Throttle>,
    is_over: CancellationToken,
}

/// A new session, with what only its work needs.
pub struct Connected {
    pub session: Session,
    pub subscriber: Subscriber,
    /// Brings the messages of topics.
    pub stream: PubSubStream,
    /// Whether an order of the backend has succeeded without this node.
    pub has_missed_orders: bool,
}

/// Says which topics [`Connected::stream`] brings.
pub struct Subscriber {
    sink: PubSubSink,
    session: Session,
}

impl Subscriber {
    pub async fn subscribe(&mut self, topics: Vec<String>) -> Result<(), Down> {
        self.session.in_time(self.sink.subscribe(topics)).await
    }

    pub async fn unsubscribe(&mut self, topics: Vec<String>) -> Result<(), Down> {
        self.session.in_time(self.sink.unsubscribe(topics)).await
    }

    /// Ends the session if the connection no longer works. When something on the way has dropped it,
    /// nobody else would notice, because a topic can be silent for any time.
    pub async fn check(&mut self) -> Result<(), Down> {
        let _: Value = self.session.in_time(self.sink.ping()).await?;
        Ok(())
    }
}

impl Link {
    pub fn new(client: Client, prefix: String) -> Self {
        Self {
            client,
            prefix,
            session: watch::Sender::default(),
            former_nodes: Mutex::default(),
            last_sign: Mutex::default(),
            refusals: Arc::new(Throttle::new(LOG_INTERVAL)),
        }
    }

    /// The session, if there is one.
    pub fn session(&self) -> Result<Session, Down> {
        self.session.borrow().clone().ok_or(Down)
    }

    /// Waits until there is a session.
    pub async fn up(&self) {
        // It fails only without a sender, which is here.
        let _ = self.session.subscribe().wait_for(Option::is_some).await;
    }

    /// Lets everybody use the session, or nobody any.
    pub fn set_session(&self, session: Option<Session>) {
        self.session.send_replace(session);
    }

    /// Connects to Redis, and registers a new node there. Before that it listens to `topics`, so that
    /// every node that is registered gets what is for all.
    pub async fn connect(&self, topics: &[Topic<'_>]) -> Result<Connected, RedisError> {
        let connect = async {
            let config = AsyncConnectionConfig::new()
                .set_connection_timeout(Some(CONNECT_TIMEOUT))
                .set_response_timeout(Some(RESPONSE_TIMEOUT));
            let mut connection = self
                .client
                .get_multiplexed_async_connection_with_config(&config)
                .await?;
            let (mut sink, stream) = self.client.get_async_pubsub().await?.split();
            let topics = topics.iter().map(|topic| topic_key(&self.prefix, topic));
            sink.subscribe(topics.collect::<Vec<_>>()).await?;
            let mut load = Pipeline::new();
            for script in ALL {
                load.cmd("SCRIPT").arg("LOAD").arg(script.body()).ignore();
            }
            let () = load.query_async(&mut connection).await?;
            let info = redis::cmd("INFO").arg("server").to_owned();
            let info: InfoDict = info.query_async(&mut connection).await?;
            let run_id: Option<String> = info.get("run_id");
            if run_id.is_none() {
                warn!("Redis does not say when it has restarted, so gaps can be silent after that");
            }

            let node = Uuid::new_v4().simple().to_string();
            let mut register = REGISTER.call(&[&self.prefix]);
            register
                .arg(run_id.unwrap_or_default())
                .arg(MOVE_TIME.as_millis() as u64)
                .arg(RETURN_TIME.as_millis() as u64)
                .arg(&node)
                .arg(&lock(&self.last_sign).node);
            {
                let mut former = lock(&self.former_nodes);
                register.arg(&*former);
                // Nobody knows whether this works before the answer is here.
                former.push(node.clone());
            }
            let (run, order, was_there): (u64, u64, bool) =
                register.query_async(&mut connection).await?;
            let has_missed_orders = {
                let mut last = lock(&self.last_sign);
                let known = if last.run == run { last.order } else { 0 };
                *last = LastSign {
                    node: node.clone(),
                    run,
                    order,
                };
                // While the others counted on it, no order could succeed without its answer.
                !was_there && order != known
            };
            let session = Session {
                keys: Arc::new(Keys::new(&self.prefix, run, node)),
                connection,
                refusals: Arc::clone(&self.refusals),
                is_over: CancellationToken::new(),
            };
            let subscriber = Subscriber {
                sink,
                session: session.clone(),
            };
            Ok(Connected {
                session,
                subscriber,
                stream,
                has_missed_orders,
            })
        };
        let result = timeout(CONNECT_TIMEOUT * 2, connect).await;
        result.unwrap_or_else(|elapsed| Err(io::Error::from(elapsed).into()))
    }

    /// Lets others clear up after what this node was in earlier sessions, now that everything is
    /// written again.
    pub async fn leave_former_nodes(&self, session: &Session) -> Result<(), Down> {
        let is_former = |node: &mut String| *node != session.keys.node;
        let former: Vec<_> = lock(&self.former_nodes).extract_if(.., is_former).collect();
        if former.is_empty() {
            return Ok(());
        }
        session.run(RELEASE.call(&[&self.prefix]).arg(former)).await
    }

    /// Remembers the number of the last order that this node can have got.
    pub fn remember_order(&self, number: u64) {
        lock(&self.last_sign).order = number;
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Why there is no connection. The texts of other errors are not logged, because they can quote the
/// address or what was sent.
pub fn io_cause(error: &RedisError) -> Option<String> {
    error.is_io_error().then(|| error.to_string())
}

impl Session {
    pub async fn run<T: FromRedisValue>(&self, command: &Cmd) -> Result<T, Down> {
        let result = command.query_async(&mut self.connection.clone()).await;
        self.check(result)
    }

    /// Sends a message, and returns how many connections listen to the topic.
    pub async fn publish(&self, topic: Topic<'_>, message: Vec<u8>) -> Result<u32, Down> {
        let mut command = redis::cmd("PUBLISH");
        command.arg(self.keys.topic(topic)).arg(message);
        self.run(&command).await
    }

    pub async fn run_all<T: FromRedisValue>(&self, commands: &Pipeline) -> Result<T, Down> {
        let result = commands.query_async(&mut self.connection.clone()).await;
        self.check(result)
    }

    /// Runs any number of commands one after the other. Only their success matters.
    pub async fn run_each(&self, commands: impl IntoIterator<Item = Cmd>) -> Result<(), Down> {
        let mut commands = commands.into_iter().peekable();
        while commands.peek().is_some() {
            let mut batch = redis::pipe();
            for command in commands.by_ref().take(MAX_BATCH) {
                batch.add_command(command).ignore();
            }
            let () = self.run_all(&batch).await?;
        }
        Ok(())
    }

    /// Runs commands together, and returns an answer for [`Self::read`] to each. Redis can refuse some.
    pub async fn answers(&self, commands: &Pipeline) -> Result<Vec<Value>, Down> {
        let mut connection = self.connection.clone();
        let answers = connection.req_packed_commands(commands, 0, commands.len());
        self.check(answers.await)
    }

    pub fn read<T: FromRedisValue>(&self, answer: Value) -> Result<T, Down> {
        let answer = answer.extract_error();
        self.check(answer.and_then(|answer| Ok(T::from_redis_value(answer)?)))
    }

    /// Waits for the answer to something that the library itself would wait for without an end.
    async fn in_time<T>(
        &self,
        answer: impl Future<Output = Result<T, RedisError>>,
    ) -> Result<T, Down> {
        let answer = timeout(RESPONSE_TIMEOUT, answer).await;
        self.check(answer.unwrap_or_else(|elapsed| Err(io::Error::from(elapsed).into())))
    }

    /// Ends the session after an error, unless Redis only refused what was asked, for example
    /// because its memory is full.
    pub fn check<T>(&self, result: Result<T, RedisError>) -> Result<T, Down> {
        result.map_err(|error| {
            if self.is_over() {
                return Down;
            }
            let (kind, code, cause) = (error.kind(), error.code(), io_cause(&error));
            let is_refusal = matches!(
                kind,
                ErrorKind::Extension
                    | ErrorKind::Server(ServerErrorKind::ResponseError | ServerErrorKind::NoPerm)
            );
            if !is_refusal {
                warn!(?kind, code, cause, "Redis failed");
                self.end();
            } else if let Some(not_logged) = self.refusals.pass() {
                warn!(?kind, code, not_logged, "Redis refused a command");
            }
            Down
        })
    }

    pub fn is_over(&self) -> bool {
        self.is_over.is_cancelled()
    }

    pub fn end(&self) {
        self.is_over.cancel();
    }

    /// Waits until the session has ended.
    pub async fn ended(&self) {
        self.is_over.cancelled().await;
    }
}
