//! The history of channels in Redis.

use std::time::Duration;

use base64::{Engine, prelude::BASE64_URL_SAFE_NO_PAD};
use bytes::Bytes;
use prost::Message;
use redis::{Cmd, FromRedisValue, Value};
use uuid::Uuid;

use super::{
    Down, Redis,
    keys::Topic,
    link::Session,
    messages::{PUBLICATION, without_position},
    scripts::{HISTORY, PUBLISH, RECOVER, Script},
};
use crate::{
    codes::ClientError,
    config::Namespace,
    node::{PublishOptions, Recovery},
    protocol::{HistoryRequest, HistoryResult, Publication, StreamPosition},
};

/// How long a message with the same key is not published again.
const KEY_TTL: Duration = Duration::from_secs(5 * 60);

/// How long the position of a channel is remembered at least after its last use. The node uses it
/// again and again while it has subscribers, see [`Redis::keep_positions`].
const MIN_POSITION_TTL: Duration = Duration::from_hours(1);

/// Epoch, offset, whether it is complete, and offsets and messages in turn.
type Recovered = (String, u64, bool, Vec<Value>);

impl Redis {
    /// Adds the publication to the history if there is one, and sends it to all nodes with
    /// subscribers, unless its key or version tells that it was published before.
    pub async fn publish(
        &self,
        channel: &str,
        history: Option<&Namespace>,
        publication: &Publication,
        options: &PublishOptions,
    ) -> Result<StreamPosition, Down> {
        let session = self.link.session()?;
        let message = publication.encode_to_vec();
        if history.is_none() && options.idempotency_key.is_none() {
            let topic = Topic::Channel(channel);
            let message = without_position(PUBLICATION, &message);
            session.publish(topic, message).await?;
            return Ok(StreamPosition::default());
        }
        let topic = session.keys.topic(Topic::Channel(channel));
        let (position, log) = (session.keys.position(channel), session.keys.log(channel));
        let once = options.idempotency_key.as_ref();
        let once = once.map(|key| session.keys.once(channel, key));
        let keys = [&*position, &*log, &*topic].into_iter();
        let keys: Vec<_> = keys.chain(once.as_deref()).collect();
        let mut call = PUBLISH.call(&keys);
        call.arg(message)
            .arg(new_epoch())
            .arg(history.map_or(0, |namespace| namespace.history_size))
            .arg(history.map_or(0, |namespace| millis(namespace.history_ttl)))
            .arg(history.map_or(0, |namespace| millis(position_ttl(namespace))))
            // As texts of the same length they compare like numbers, which Lua cannot do.
            .arg(format!("{:020}", options.version))
            .arg(&options.version_epoch)
            .arg(millis(KEY_TTL));
        let (offset, epoch) = session.run(&call).await?;
        Ok(StreamPosition { offset, epoch })
    }

    /// Fails with `UNRECOVERABLE_POSITION` when `since` is of another epoch.
    pub async fn history(
        &self,
        namespace: &Namespace,
        request: &HistoryRequest,
        max_bytes: usize,
    ) -> Result<HistoryResult, ClientError> {
        let since = request.since.as_ref();
        if request.reverse && since.is_some_and(|since| since.offset == 0) {
            return Err(ClientError::BAD_REQUEST);
        }
        let session = self.link.session()?;
        let mut call = stream_call(&session, &HISTORY, &request.channel, namespace);
        call.arg(request.limit)
            .arg(max_bytes)
            .arg(u8::from(request.reverse));
        add_position(&mut call, since);
        let result: Vec<Value> = session.run(&call).await?;
        let Ok::<[_; 3], _>([epoch, offset, messages]) = result.try_into() else {
            return Err(ClientError::UNRECOVERABLE_POSITION);
        };
        let read = || {
            Ok((
                String::from_redis_value(epoch)?,
                u64::from_redis_value(offset)?,
                read_messages(Vec::from_redis_value(messages)?)?,
            ))
        };
        let (epoch, offset, messages) = session.check(read())?;
        let publications = decode(messages).ok_or(ClientError::INTERNAL)?;
        Ok(HistoryResult {
            publications,
            epoch,
            offset,
        })
    }

    /// Takes the publications of the channel away. Its position stays.
    pub async fn remove_history(&self, channel: &str) -> Result<(), Down> {
        let session = self.link.session()?;
        session
            .run(redis::cmd("UNLINK").arg(session.keys.log(channel)))
            .await
    }

    pub async fn recover(
        &self,
        channel: &str,
        namespace: &Namespace,
        since: Option<&StreamPosition>,
        max_bytes: usize,
    ) -> Result<Recovery, Down> {
        let session = self.link.session()?;
        let call = recover_call(&session, channel, namespace, since, max_bytes);
        let recovered = session.run(&call).await?;
        session.check(recovery(recovered))
    }
}

/// Asks where the channel is, and for what was published after `since`. [`recovery`] reads the
/// answer.
pub fn recover_call(
    session: &Session,
    channel: &str,
    namespace: &Namespace,
    since: Option<&StreamPosition>,
    max_bytes: usize,
) -> Cmd {
    let mut call = stream_call(session, &RECOVER, channel, namespace);
    add_position(&mut call, since);
    if since.is_some() {
        call.arg(namespace.max_recovered).arg(max_bytes);
    }
    call
}

pub fn recovery((epoch, offset, is_complete, messages): Recovered) -> redis::RedisResult<Recovery> {
    let publications = decode(read_messages(messages)?).filter(|_| is_complete);
    Ok(Recovery {
        position: StreamPosition { offset, epoch },
        is_complete: publications.is_some(),
        publications: publications.unwrap_or_default(),
    })
}

/// Begins a call with what `recover` and `history` have in common.
fn stream_call(session: &Session, script: &Script, channel: &str, namespace: &Namespace) -> Cmd {
    let keys = &session.keys;
    let mut call = script.call(&[&keys.position(channel), &keys.log(channel)]);
    call.arg(new_epoch())
        .arg(millis(namespace.history_ttl))
        // Clients can ask for channels with any name, and most of these never get a message.
        .arg(millis(MIN_POSITION_TTL))
        .arg(millis(position_ttl(namespace)));
    call
}

fn add_position(call: &mut Cmd, position: Option<&StreamPosition>) {
    if let Some(position) = position {
        call.arg(position.offset).arg(&position.epoch);
    }
}

/// Reads offsets and messages that come in turn.
fn read_messages(values: Vec<Value>) -> redis::RedisResult<Vec<(u64, Bytes)>> {
    Ok(Vec::from_redis_value(Value::Array(values))?)
}

/// Returns `None` if somebody else has written something into the history.
fn decode(messages: Vec<(u64, Bytes)>) -> Option<Vec<Publication>> {
    let publications = messages.into_iter().map(|(offset, message)| {
        let publication = Publication::decode(message).ok()?;
        Some(Publication {
            offset,
            ..publication
        })
    });
    publications.collect()
}

pub fn position_ttl(namespace: &Namespace) -> Duration {
    namespace.position_ttl.max(MIN_POSITION_TTL)
}

pub fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// Eight random letters. Redis takes them if the channel has no epoch.
fn new_epoch() -> String {
    BASE64_URL_SAFE_NO_PAD.encode(&Uuid::new_v4().into_bytes()[..6])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_history_that_nobody_can_read_is_not_complete() {
        let good = Publication::default().encode_to_vec();
        for (message, is_readable) in [(good, true), (b"\xff".to_vec(), false)] {
            let messages = vec![Value::Int(1), Value::BulkString(message)];
            let found = recovery(("a".to_owned(), 1, true, messages)).unwrap();
            assert_eq!(found.is_complete, is_readable);
            assert_eq!(found.publications.len(), usize::from(is_readable));
        }
    }
}
