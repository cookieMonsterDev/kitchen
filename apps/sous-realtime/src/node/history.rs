//! The history of channels: what was published last, and what a client has missed.

use std::{borrow::Cow, time::Duration};

use base64::{Engine, prelude::BASE64_URL_SAFE_NO_PAD};
use tokio::time::sleep;
use uuid::Uuid;

use super::Node;
use crate::{
    codes::ClientError,
    config::Namespace,
    protocol::{HistoryRequest, HistoryResult, Publication, StreamPosition},
};

/// How long a message with the same idempotency key is not published again.
pub const KEY_LIFETIME: Duration = Duration::from_mins(5);

/// About how long what has expired stays in the memory.
const CLEANUP_INTERVAL: Duration = Duration::from_secs(5);

/// How a message is published.
#[derive(Clone, Debug, Default)]
pub struct PublishOptions {
    /// Another message to the channel with the same key is not published during [`KEY_LIFETIME`].
    pub idempotency_key: Option<String>,
    pub skip_history: bool,
    /// With a history, a message is not published when its version is not above that of the last
    /// one. Zero means that it has none.
    pub version: u64,
    /// Versions of different epochs are not compared.
    pub version_epoch: String,
}

/// What a client that subscribes gets of the history.
#[derive(Clone, Debug, PartialEq)]
pub struct Recovery {
    /// Where the channel is. The publications after it arrive at the shard.
    pub position: StreamPosition,
    /// What the client missed, from the oldest to the newest.
    pub publications: Vec<Publication>,
    /// Whether that is everything. If not, there are no publications.
    pub is_complete: bool,
}

/// Eight random letters that name one run of offsets.
pub struct Epoch([u8; 8]);

impl Epoch {
    pub fn new() -> Self {
        let mut letters = [0; 8];
        let random = &Uuid::new_v4().into_bytes()[..6];
        BASE64_URL_SAFE_NO_PAD
            .encode_slice(random, &mut letters)
            .expect("six bytes are eight letters in base64");
        Self(letters)
    }

    pub fn as_str(&self) -> &str {
        str::from_utf8(&self.0).expect("base64 is ASCII")
    }
}

impl Node {
    /// Publishes a message to the channel, whoever sent it. Returns where it is in the history, or
    /// zero without one. When it was published before, that is the earlier position.
    ///
    /// Here and below, `namespace` is that of the channel.
    pub async fn publish(
        &self,
        channel: &str,
        namespace: &Namespace,
        publication: Cow<'_, Publication>,
        options: &PublishOptions,
    ) -> Result<StreamPosition, ClientError> {
        if self.feed(channel).is_some() {
            return Err(ClientError::NOT_AVAILABLE);
        }
        let has_history = namespace.has_history() && !options.skip_history;
        if let Some(redis) = &self.redis {
            let history = has_history.then_some(namespace);
            let published = redis.publish(channel, history, &publication, options);
            return Ok(published.await?);
        }
        if !has_history && options.idempotency_key.is_none() {
            self.broadcast(channel, publication, StreamPosition::default());
            return Ok(StreamPosition::default());
        }
        let history = has_history.then_some(namespace);
        let position = self.memory.publish(
            channel,
            history,
            publication.into_owned(),
            options,
            |stored, position| {
                self.broadcast(channel, stored, position);
            },
        );
        Ok(position)
    }

    /// Returns a part of the history of the channel, with as many publications as fit into
    /// `max_bytes`, but at least one. The caller checks that there is a history.
    pub async fn history(
        &self,
        namespace: &Namespace,
        request: &HistoryRequest,
        max_bytes: usize,
    ) -> Result<HistoryResult, ClientError> {
        let since = request.since.as_ref();
        if request.reverse && since.is_some_and(|since| since.offset == 0) {
            // Nothing is before the start.
            return Err(ClientError::BAD_REQUEST);
        }
        match &self.redis {
            Some(redis) => redis.history(namespace, request, max_bytes).await,
            None => self.memory.history(namespace, request, max_bytes),
        }
    }

    /// Takes the publications of the channel away. Its position stays.
    pub async fn remove_history(&self, channel: &str) -> Result<(), ClientError> {
        match &self.redis {
            Some(redis) => redis.remove_history(channel).await?,
            None => self.memory.remove_history(channel),
        }
        Ok(())
    }

    /// Returns where the channel is, and what was published after `since`. The caller waits for
    /// [`Self::joined`] before that, so that nothing is lost in between. Nothing is recovered if it
    /// would take more than `max_bytes`. The caller checks that there is a history.
    pub async fn recover(
        &self,
        channel: &str,
        namespace: &Namespace,
        since: Option<&StreamPosition>,
        max_bytes: usize,
    ) -> Result<Recovery, ClientError> {
        match &self.redis {
            Some(redis) => Ok(redis.recover(channel, namespace, since, max_bytes).await?),
            None => Ok(self.memory.recover(channel, namespace, since, max_bytes)),
        }
    }

    /// The settings of the channel, if it has a history.
    pub(super) fn history_of(&self, channel: &str) -> Option<&Namespace> {
        let namespace = self.namespace(channel).ok()?;
        namespace.has_history().then_some(namespace)
    }

    /// Frees the memory of what has expired, again and again. The node needs this once, on any
    /// thread.
    pub async fn clean_up(&self) {
        let has_positions =
            |channel: &str| self.history_of(channel).is_some() && self.channels.contains(channel);
        loop {
            self.memory.clean_up(has_positions).await;
            sleep(CLEANUP_INTERVAL).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        num::NonZeroUsize,
        pin::pin,
        sync::Arc,
        task::{Context, Waker},
    };

    use super::{
        super::{
            ShardMessage,
            memory::Memory,
            stripes::Stripes,
            testing::{message, node},
        },
        *,
    };

    const HISTORY: &str = r#"
        [default]
        history_size = 10
        history_ttl = "1h"
        position_ttl = "2h"
        [plain]
    "#;

    #[tokio::test]
    async fn subscribers_get_the_position_of_a_publication() {
        let (node, mut inboxes) = node(HISTORY, 1);
        node.join("news", 0);
        let namespace = node.namespace("news").unwrap();
        let start = node.recover("news", namespace, None, usize::MAX);
        let start = start.await.unwrap().position;
        let mut options = PublishOptions::default();
        for skip_history in [false, true] {
            options.skip_history = skip_history;
            let result = node.publish("news", namespace, Cow::Owned(message("1")), &options);
            result.await.unwrap();
        }
        let mut messages = Vec::new();
        inboxes[0].try_receive(&mut messages, 10);
        let positions = messages.iter().map(|message| match message {
            ShardMessage::Broadcast(broadcast) => broadcast.position.clone(),
            _ => panic!("not a broadcast"),
        });
        let first = StreamPosition { offset: 1, ..start };
        assert!(positions.eq([first, StreamPosition::default()]));
    }

    #[tokio::test]
    async fn nothing_is_before_the_start_of_a_history() {
        let (node, _inboxes) = node(HISTORY, 1);
        let namespace = node.namespace("news").unwrap();
        for (offset, reverse, expected) in [
            (0, true, Err(ClientError::BAD_REQUEST)),
            (0, false, Ok(vec![])),
            (1, true, Ok(vec![])),
        ] {
            let request = HistoryRequest {
                channel: "news".to_owned(),
                limit: -1,
                since: Some(StreamPosition {
                    offset,
                    ..StreamPosition::default()
                }),
                reverse,
            };
            let result = node.history(namespace, &request, usize::MAX).await;
            let publications = result.map(|result| result.publications);
            assert_eq!(publications, expected, "{offset} {reverse}");
        }
    }

    /// Cleans up once after some time.
    fn clean_up_after(node: &mut Arc<Node>, time: Duration) {
        Arc::get_mut(node).unwrap().memory.advance(time);
        let mut cleanup = pin!(node.clean_up());
        let mut context = Context::from_waker(Waker::noop());
        for _ in 0..1000 {
            assert!(cleanup.as_mut().poll(&mut context).is_pending());
        }
    }

    #[tokio::test]
    async fn the_cleanup_spares_the_positions_that_subscribers_have() {
        let (mut node, _inboxes) = node(HISTORY, 1);
        let recover = async |node: &Node, channel, since| {
            let namespace = node.namespace(channel).unwrap();
            let recovery = node.recover(channel, namespace, since, usize::MAX);
            recovery.await.unwrap()
        };
        let mut positions = Vec::new();
        for channel in ["left", "joined"] {
            node.join(channel, 0);
            positions.push(recover(&node, channel, None).await.position);
        }
        let is_known = async |node: &Node, channel, position| {
            recover(node, channel, Some(position)).await.is_complete
        };

        // A client that has just left may come back.
        Arc::get_mut(&mut node)
            .unwrap()
            .memory
            .advance(Duration::from_hours(3));
        node.leave("left", 0);
        clean_up_after(&mut node, Duration::ZERO);
        assert!(is_known(&node, "left", &positions[0]).await);

        clean_up_after(&mut node, Duration::from_hours(3));
        assert!(!is_known(&node, "left", &positions[0]).await);
        assert!(is_known(&node, "joined", &positions[1]).await);
    }

    #[tokio::test]
    async fn only_channels_without_subscribers_push_out_idle_ones() {
        const LIMIT: usize = 5_000;
        let (mut node, _inboxes) = node(HISTORY, 2);
        Arc::get_mut(&mut node).unwrap().memory = Memory::new(NonZeroUsize::new(LIMIT).unwrap());
        let recover = async |node: &Node, channel: &str, since| {
            let namespace = node.namespace(channel).unwrap();
            let recovery = node.recover(channel, namespace, since, usize::MAX);
            recovery.await.unwrap()
        };
        let mut busy = Vec::new();
        for number in 0..4 * LIMIT {
            let channel = number.to_string();
            node.join(&channel, 0);
            node.join(&channel, 1);
            let position = recover(&node, &channel, None).await.position;
            busy.push((channel, position));
        }
        // The first visit finds all of them with subscribers.
        clean_up_after(&mut node, Duration::ZERO);
        let idle = recover(&node, "idle", None).await.position;
        clean_up_after(&mut node, Duration::from_secs(1));
        busy.iter().for_each(|(channel, _)| node.leave(channel, 0));
        clean_up_after(&mut node, Duration::ZERO);
        assert!(recover(&node, "idle", Some(&idle)).await.is_complete);

        busy.iter().for_each(|(channel, _)| node.leave(channel, 1));
        clean_up_after(&mut node, Duration::ZERO);
        let mut known = 0;
        for (channel, position) in &busy {
            let recovery = recover(&node, channel, Some(position)).await;
            known += usize::from(recovery.is_complete);
        }
        assert!(known <= LIMIT + Stripes::<()>::COUNT, "{known}");
    }
}
