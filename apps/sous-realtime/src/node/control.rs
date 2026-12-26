use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tokio::sync::Barrier;
use tokio_util::task::TaskTracker;

use super::{Node, ShardMessage};
use crate::{
    access::{Extension, Grant},
    codes::{ClientError, Disconnect},
    protocol::StreamPosition,
};

/// An order, and the connections that it is for.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Control {
    pub target: Target,
    pub order: Order,
}

/// All connections of a user, or one of them.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Target {
    /// Empty for the anonymous connections.
    pub user: String,
    /// Only the connection with this ID.
    pub client: Option<String>,
    /// Only the connection with this session.
    pub session: Option<String>,
}

/// What the backend wants to be done to the connections of a user.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Order {
    Subscribe {
        channel: String,
        grant: Grant,
        /// Also send what was published after this.
        since: Option<StreamPosition>,
    },
    Unsubscribe {
        channel: String,
    },
    Disconnect {
        reason: Disconnect,
        /// The IDs of connections that stay.
        except: Vec<String>,
    },
    Refresh(Extension),
}

impl Node {
    /// Does something to the connections of a user. They may still be on it when this returns, but
    /// all of them know of it, so it counts for whatever they do from then on. A connection about
    /// which the backend is being asked can still end first, also if the order gives it more time.
    pub async fn control(&self, target: Target, order: Order) -> Result<(), ClientError> {
        let control = Control { target, order };
        match &self.redis {
            Some(redis) => redis.control(self.id, control).await?,
            None => self.control_here(control).await,
        }
        Ok(())
    }

    /// Gives the order to the shards at once. The result ends when their connections know of it.
    pub(super) fn control_here(&self, control: Control) -> impl Future<Output = ()> + use<> {
        let control = Arc::new(control);
        let taking = TaskTracker::new();
        for shard in &self.shards {
            shard.send(ShardMessage::Control(Arc::clone(&control), taking.token()));
        }
        taking.close();
        async move { taking.wait().await }
    }

    /// Lets all clients that are here now connect again, so that what they may do is checked again.
    pub(super) fn send_clients_away(&self) {
        let barrier = Arc::new(Barrier::new(self.shards.len()));
        for shard in &self.shards {
            shard.send(ShardMessage::SendClientsAway(Arc::clone(&barrier)));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{pin::pin, task::Poll};

    use futures_util::poll;

    use super::{super::testing::node, *};

    #[tokio::test]
    async fn an_order_waits_until_every_shard_has_taken_it() {
        let (node, mut inboxes) = node("", 2);
        let channel = "news".to_owned();
        let order = node.control(Target::default(), Order::Unsubscribe { channel });
        let mut order = pin!(order);
        for inbox in &mut inboxes {
            assert!(poll!(&mut order).is_pending());
            let mut messages = Vec::new();
            inbox.try_receive(&mut messages, 1);
            assert_eq!(messages.len(), 1);
        }
        assert_eq!(poll!(order), Poll::Ready(Ok(())));
    }
}
