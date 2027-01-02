use std::{
    collections::{BTreeMap, VecDeque},
    sync::{Arc, Mutex, MutexGuard},
};

use futures_util::future::BoxFuture;
use sqlx::AnyConnection;
use tokio::sync::oneshot;

use super::{
    IdempotencyKey, Queue, Store, StoreError,
    engine::Engine,
    row,
    rows::{MAX_ROWS, Rows},
    sql,
    unclaimed::Claim,
    writer::{Write, Writer, crashed},
};
use crate::{
    locks::lock,
    message::Message,
    model::{Hex, Lane, MessageId, Millis, NodeId, now},
    reason::Reason,
    telemetry::CommitKind,
};

/// Limit of one transaction besides [`MAX_ROWS`]. A single request can have more of both.
const MAX_BYTES: usize = 1024 * 1024;

/// Bytes of the requests that wait, for urgent messages and for the others.
const CAPACITY: usize = 4 * 1024 * 1024;

/// A message that the API accepts.
pub struct NewMessage {
    pub message: Arc<Message>,
    /// When and why this message waits without a lease (room full, or planned for later).
    pub waits_for: Option<(Millis, Reason)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Accepted {
    Stored,
    /// The same request was accepted before, with these messages. Nothing was stored.
    Repeated {
        first: MessageId,
        count: u32,
    },
    /// The key belongs to another request. Nothing was stored.
    Conflict,
}

impl Store {
    /// Stores the messages of one request, whose IDs follow each other. All requests that wait share
    /// one transaction. An answer means that they are on the disk. The lease is that of `node`. When
    /// this node lost it, nothing is stored.
    pub async fn accept(
        &self,
        node: NodeId,
        messages: Vec<NewMessage>,
        key: Option<IdempotencyKey>,
    ) -> Result<Accepted, StoreError> {
        let Some(first) = messages.first() else {
            return Ok(Accepted::Stored);
        };
        let first = first.message.id;
        let is_urgent = |new: &NewMessage| new.message.lane == Lane::Urgent;
        let queue = if messages.iter().any(is_urgent) {
            Queue::Urgent
        } else {
            Queue::Accept
        };
        let mut rows = Rows::default();
        let accepted_at = now();
        for NewMessage { message, waits_for } in &messages {
            let (due_at, reason) = match waits_for {
                Some((due_at, reason)) => (*due_at, Some(reason.code())),
                None => (accepted_at, None),
            };
            rows.push(&(
                message.id.hex(),
                &message.app,
                message.lane.number(),
                reason,
                due_at,
                &message.recipients,
                message.recipients.len(),
                &message.category,
                message.urgency.number(),
                message.expires_at,
                &message.content,
                message.replace_id.map(|id| Hex::of(&id.0)),
                &message.traceparent,
                message.options.as_deref(),
                accepted_at,
            ));
        }
        let leased = messages.iter().filter(|new| new.waits_for.is_none());
        let leased = leased.map(|new| new.message.id).collect();
        let (reply, result) = oneshot::channel();
        let call = Call {
            node,
            first,
            rows,
            key,
            claim: self.unclaimed.accepting(leased),
            accepted: Accepted::Stored,
            reply,
        };
        self.accepts.push(&self.writer, queue, call)?;
        let (accepted, mut claim) = result.await.map_err(|_| crashed())??;
        claim.settle();
        Ok(accepted)
    }
}

/// The requests that wait for a transaction. One statement stores all that it has room for.
pub struct Accepts {
    engine: Engine,
    urgent: Mutex<Waiting>,
    others: Mutex<Waiting>,
}

#[derive(Default)]
struct Waiting {
    calls: VecDeque<Call>,
    bytes: usize,
    /// Whether a group that will take them waits for its turn in the writer.
    has_group: bool,
}

/// One request. Its claim is given up when nobody receives the reply.
struct Call {
    node: NodeId,
    first: MessageId,
    rows: Rows,
    key: Option<IdempotencyKey>,
    claim: Claim,
    accepted: Accepted,
    reply: oneshot::Sender<Result<(Accepted, Claim), StoreError>>,
}

impl Accepts {
    pub fn new(engine: Engine) -> Self {
        Self {
            engine,
            urgent: Mutex::default(),
            others: Mutex::default(),
        }
    }

    fn lock(&self, queue: Queue) -> MutexGuard<'_, Waiting> {
        let waiting = match queue {
            Queue::Urgent => &self.urgent,
            _ => &self.others,
        };
        lock(waiting)
    }

    fn push(
        self: &Arc<Self>,
        writer: &Writer,
        queue: Queue,
        mut call: Call,
    ) -> Result<(), StoreError> {
        let mut waiting = self.lock(queue);
        let size = call.rows.size();
        if !waiting.calls.is_empty() && waiting.bytes + size > CAPACITY {
            drop(waiting);
            call.claim.settle();
            return Err(StoreError::Busy);
        }
        waiting.bytes += size;
        waiting.calls.push_back(call);
        let needs_group = !std::mem::replace(&mut waiting.has_group, true);
        drop(waiting);
        if needs_group {
            self.push_group(writer, queue, None);
        }
        Ok(())
    }

    /// Without calls, the group takes those that wait at its turn.
    fn push_group(self: &Arc<Self>, writer: &Writer, queue: Queue, calls: Option<Vec<Call>>) {
        let group = Group {
            accepts: Arc::clone(self),
            writer: writer.clone(),
            queue,
            calls,
        };
        writer.push(queue, Box::new(group));
    }

    /// The calls of the next transaction, all with the same lease. When some are left, another group
    /// will take them.
    fn take(self: &Arc<Self>, writer: &Writer, queue: Queue) -> Vec<Call> {
        let mut calls: Vec<Call> = Vec::new();
        let (mut messages, mut bytes) = (0, 0);
        let mut waiting = self.lock(queue);
        while let Some(call) = waiting.calls.front() {
            let (count, size) = (call.rows.count(), call.rows.size());
            let is_full = messages + count > MAX_ROWS || bytes + size > MAX_BYTES;
            if calls
                .first()
                .is_some_and(|first| is_full || first.node != call.node)
            {
                break;
            }
            let mut call = waiting.calls.pop_front().expect("the first one is there");
            waiting.bytes -= size;
            if call.reply.is_closed() {
                call.claim.settle();
                continue;
            }
            messages += count;
            bytes += size;
            calls.push(call);
        }
        waiting.has_group = !waiting.calls.is_empty();
        let has_more = waiting.has_group;
        drop(waiting);
        if has_more {
            self.push_group(writer, queue, None);
        }
        calls
    }

    /// Stores the calls, except for those whose key is known.
    async fn store(&self, calls: &mut [Call], connection: &mut AnyConnection) -> sqlx::Result<()> {
        self.check_keys(calls, connection).await?;
        let new = calls
            .iter()
            .filter(|call| call.accepted == Accepted::Stored);
        let node = new.clone().next().map(|call| call.node);
        let rows = Rows::join(new.map(|call| &call.rows));
        if rows.is_empty() {
            return Ok(());
        }
        let insert = sqlx::query(sql::ACCEPT.text(self.engine))
            .bind(rows.text())
            .bind(node);
        let stored = insert.execute(connection).await?.rows_affected();
        row::expect(stored, rows.count())
    }

    /// Finds out which calls repeat an earlier one, which can be in the same transaction.
    async fn check_keys(
        &self,
        calls: &mut [Call],
        connection: &mut AnyConnection,
    ) -> sqlx::Result<()> {
        let mut keys = BTreeMap::new();
        for call in &*calls {
            if let Some(key) = &call.key {
                let entry = (key.request_hash, call.first, call.rows.count() as u32);
                keys.entry(key.key_hash).or_insert(entry);
            }
        }
        if keys.is_empty() {
            return Ok(());
        }
        // In this order, two nodes never wait for each other.
        let rows = Rows::of(keys.iter().map(|(key, (request, first, count))| {
            (Hex::of(key), Hex::of(request), first.hex(), *count)
        }));
        let insert = sqlx::query(sql::KEYS.text(self.engine)).bind(rows.text());
        let stored = insert.execute(&mut *connection).await?.rows_affected();
        if stored < rows.count() as u64 {
            let hashes = Rows::of(keys.keys().map(Hex::of));
            let find = sqlx::query(sql::FIND_KEYS.text(self.engine)).bind(hashes.text());
            let answer = find.fetch_one(connection).await?;
            for (key, request, first, count) in row::list::<(&str, &str, &str, u32)>(&answer, 0)? {
                let bytes = |digits| MessageId::from_hex(digits).map_err(row::wrong(0));
                keys.insert(bytes(key)?.0, (bytes(request)?.0, bytes(first)?, count));
            }
        }
        for call in calls {
            let Some(key) = &call.key else { continue };
            let (request, first, count) = keys[&key.key_hash];
            call.accepted = if first == call.first {
                Accepted::Stored
            } else if request == key.request_hash {
                Accepted::Repeated { first, count }
            } else {
                Accepted::Conflict
            };
        }
        Ok(())
    }
}

/// The calls that share a transaction.
struct Group {
    accepts: Arc<Accepts>,
    writer: Writer,
    queue: Queue,
    /// `None` until its turn.
    calls: Option<Vec<Call>>,
}

impl Group {
    fn calls(&mut self) -> &mut Vec<Call> {
        let take = || self.accepts.take(&self.writer, self.queue);
        self.calls.get_or_insert_with(take)
    }
}

impl Write for Group {
    fn kind(&self) -> CommitKind {
        CommitKind::Accept
    }

    fn apply<'a>(
        &'a mut self,
        connection: &'a mut AnyConnection,
    ) -> BoxFuture<'a, sqlx::Result<()>> {
        let accepts = Arc::clone(&self.accepts);
        let calls = self.calls();
        Box::pin(async move { accepts.store(calls, connection).await })
    }

    fn rows(&self) -> usize {
        let calls = self.calls.iter().flatten();
        calls.map(|call| call.rows.count()).sum()
    }

    fn finish(mut self: Box<Self>, result: Result<(), StoreError>) {
        // Without a turn, those that wait for this group fail with it.
        let mut calls = std::mem::take(self.calls());
        // Then one of them has a wrong value, and the others must not fail with it. Any other failure,
        // such as a full disk, is one of all.
        let is_wrong = match &result {
            Err(StoreError::Panicked) => true,
            Err(StoreError::Refused(error)) => error.as_database_error().is_some(),
            _ => false,
        };
        if is_wrong && calls.len() > 1 {
            let others = calls.split_off(calls.len() / 2);
            for calls in [calls, others] {
                self.accepts
                    .push_group(&self.writer, self.queue, Some(calls));
            }
            return;
        }
        for mut call in calls {
            let is_stored = match &result {
                Ok(()) => call.accepted == Accepted::Stored,
                Err(error) => matches!(error, StoreError::Unconfirmed(_)),
            };
            if !is_stored {
                call.claim.settle();
            }
            let result = result.clone().map(|()| (call.accepted, call.claim));
            // The caller may have gone away.
            let _ = call.reply.send(result);
        }
    }
}
