//! Connections that answer by a script and never open a socket.

use std::{
    collections::{BTreeSet, HashMap, VecDeque},
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use bytes::Bytes;
use futures_util::{StreamExt, stream::FuturesUnordered};
use http::{HeaderMap, StatusCode, header::RETRY_AFTER};
use tokio::{sync::watch, task::AbortHandle, time::sleep};

use crate::{
    dispatch::{Connect, TargetWork, clock::Time, delivery::Delivery},
    model::{Lane, MessageId, Millis, ProviderKind},
    transport::{Answer, PushRequest, SendError, TargetHandle, Work},
};

/// The free requests of a connection that only urgent messages can use.
const RESERVE: usize = 8;

#[derive(Clone)]
pub struct Network(Arc<State>);

struct State {
    /// How many requests a connection can have at the same time.
    streams: usize,
    closed: watch::Sender<BTreeSet<ProviderKind>>,
    script: Mutex<Script>,
}

#[derive(Default)]
struct Script {
    /// The time until the answer of each request.
    latency: Duration,
    /// The next answers for an address. After them it accepts everything.
    replies: HashMap<String, VecDeque<Reply>>,
    /// The answer for all other addresses.
    always: Option<Reply>,
    requests: Vec<Request>,
    /// Messages and addresses of requests that no provider processed.
    not_processed: BTreeSet<(MessageId, String)>,
    /// The messages of those whose connection ended before it told that.
    unknown_refusals: Vec<MessageId>,
    connections: Vec<AbortHandle>,
}

#[derive(Clone, Copy, Debug)]
pub enum Reply {
    Status(u16),
    /// It is not available, and asks for this many seconds.
    RetryAfter(u64),
    /// The connection closes instead of an answer.
    NotProcessed,
    NoAnswer,
}

/// What a provider got.
#[derive(Clone, Debug)]
pub struct Request {
    pub address: String,
    pub message: MessageId,
    pub lane: Lane,
    pub at: Millis,
    pub body: Bytes,
}

impl Network {
    pub fn new(streams: usize, latency: Duration) -> Self {
        Self(Arc::new(State {
            streams,
            closed: watch::Sender::default(),
            script: Mutex::new(Script {
                latency,
                ..Script::default()
            }),
        }))
    }

    pub fn connect(&self) -> Connect {
        let network = self.clone();
        Box::new(move |work, _| {
            let task = tokio::spawn(network.clone().serve(work));
            let mut script = network.script();
            script.connections.push(task.abort_handle());
            TargetHandle::default()
        })
    }

    /// Lets nothing through to a provider until it opens again. Requests that are on their way have no
    /// answer until then.
    pub fn close(&self, provider: ProviderKind) {
        self.0.closed.send_modify(|closed| {
            closed.insert(provider);
        });
    }

    pub fn open(&self, provider: ProviderKind) {
        self.0.closed.send_modify(|closed| {
            closed.remove(&provider);
        });
    }

    /// For the requests from now on.
    pub fn set_latency(&self, latency: Duration) {
        self.script().latency = latency;
    }

    pub fn reply(&self, address: &str, replies: impl IntoIterator<Item = Reply>) {
        let mut script = self.script();
        let known = script.replies.entry(address.into()).or_default();
        known.extend(replies);
    }

    pub fn always_reply(&self, reply: Option<Reply>) {
        self.script().always = reply;
    }

    pub fn requests(&self) -> Vec<Request> {
        self.script().requests.clone()
    }

    /// Whether an earlier request for this message to this address was not processed.
    pub fn is_repeat(&self, request: &Request) -> bool {
        let name = (request.message, request.address.clone());
        self.script().not_processed.contains(&name)
    }

    /// How many requests for this message went out, as far as sous-push can know.
    pub fn count_sent(&self, message: MessageId) -> usize {
        let script = self.script();
        let requests = script.requests.iter().map(|request| request.message);
        let sent = requests.chain(script.unknown_refusals.iter().copied());
        sent.filter(|id| *id == message).count()
    }

    /// The addresses that got a request, in this order.
    pub fn addresses(&self) -> Vec<String> {
        let requests = self.requests().into_iter();
        requests.map(|request| request.address).collect()
    }

    /// Ends all connections without an answer, as `shutdown.abort` does.
    pub fn abort(&self) {
        for connection in &self.script().connections {
            connection.abort();
        }
    }

    fn script(&self) -> MutexGuard<'_, Script> {
        self.0.script.lock().expect("no panic while locked")
    }

    fn next_reply(&self, job: &Delivery, request: PushRequest) -> Reply {
        let address = request.path.path().trim_start_matches('/').to_owned();
        let mut script = self.script();
        let next = script
            .replies
            .get_mut(&address)
            .and_then(VecDeque::pop_front);
        let reply = next.or(script.always).unwrap_or(Reply::Status(200));
        let message = job.tracked.message.id;
        if matches!(reply, Reply::NotProcessed) {
            script.not_processed.insert((message, address));
        } else {
            script.requests.push(Request {
                address,
                message,
                lane: job.lane(),
                at: Time::now().millis,
                body: request.body,
            });
        }
        reply
    }

    async fn serve(self, work: Arc<TargetWork>) {
        let provider = work.key().provider;
        let mut closed = self.0.closed.subscribe();
        let mut in_flight = InFlight {
            network: self.clone(),
            work: Arc::clone(&work),
            jobs: HashMap::new(),
        };
        let mut answers = FuturesUnordered::new();
        let mut next = 0_u64;
        let mut finished = Vec::new();
        loop {
            let can_take = !closed.borrow_and_update().contains(&provider);
            let free = self.0.streams - answers.len();
            let reserve = RESERVE.min(self.0.streams / 4);
            let mut taken = Vec::new();
            if can_take && free > 0 {
                work.take(free, reserve, &mut taken);
            }
            let free = free - taken.len();
            for mut job in taken {
                let request = match work.request(&mut job) {
                    Ok(request) => request,
                    Err(refusal) => {
                        finished.push((job, Err(SendError::Refused(refusal))));
                        continue;
                    }
                };
                let reply = self.next_reply(&job, request);
                next += 1;
                in_flight.jobs.insert(next, (job, reply));
                let (number, latency) = (next, self.script().latency);
                let mut closed = closed.clone();
                answers.push(async move {
                    sleep(latency).await;
                    let _ = closed.wait_for(|closed| !closed.contains(&provider)).await;
                    number
                });
            }
            if !finished.is_empty() {
                work.done(&mut finished);
                continue;
            }
            tokio::select! {
                Some(number) = answers.next() => {
                    let mut done = Vec::from_iter(in_flight.finish(number));
                    work.done(&mut done);
                }
                () = work.wanted(free <= reserve), if can_take && free > 0 => {}
                _ = closed.changed() => {}
            }
        }
    }
}

/// The jobs of a connection with their answers. They are given back when it is dropped.
struct InFlight {
    network: Network,
    work: Arc<TargetWork>,
    jobs: HashMap<u64, (Delivery, Reply)>,
}

impl InFlight {
    fn finish(&mut self, number: u64) -> Option<(Delivery, Result<Answer, SendError>)> {
        let (job, reply) = self.jobs.remove(&number)?;
        let answer = |status, headers| Answer {
            status: StatusCode::from_u16(status).unwrap(),
            headers,
            body: Bytes::new(),
        };
        let result = match reply {
            Reply::Status(status) => Ok(answer(status, HeaderMap::new())),
            Reply::RetryAfter(seconds) => {
                let header = (RETRY_AFTER, seconds.into());
                Ok(answer(503, HeaderMap::from_iter([header])))
            }
            Reply::NotProcessed => Err(SendError::NotProcessed),
            Reply::NoAnswer => Err(SendError::NoAnswer),
        };
        Some((job, result))
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        let jobs = self.jobs.drain().map(|(_, (job, reply))| {
            if matches!(reply, Reply::NotProcessed) {
                let message = job.tracked.message.id;
                self.network.script().unknown_refusals.push(message);
            }
            (job, Err(SendError::NoAnswer))
        });
        let mut jobs: Vec<_> = jobs.collect();
        if !jobs.is_empty() {
            self.work.done(&mut jobs);
        }
    }
}
