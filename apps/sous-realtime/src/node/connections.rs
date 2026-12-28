//! Where the connections of the node are, and how a message of a client reaches its connection.

use bytes::Bytes;
use tokio::sync::oneshot;
use uuid::Uuid;

use super::{Arrival, Node, ShardIndex, ShardMessage, inbox::Outbox};
use crate::{codes::ClientError, shard::SessionId};

/// Connections that a shard may always have more than another before it hands one over. A smaller
/// number would move connections back and forth while there are few.
const TOLERATED_CONNECTIONS: u32 = 16;

impl Node {
    pub fn connections(&self) -> u32 {
        self.shards.iter().map(Outbox::connections).sum()
    }

    /// Whether there are as many connections as the node may have.
    pub fn is_full(&self) -> bool {
        let limit = self.config.limits.connections;
        limit.is_some_and(|limit| self.connections() >= limit.get())
    }

    /// Chooses the shard of a new connection, and counts the connection there. It is the one where
    /// it arrived, unless that has clearly more connections than another.
    pub fn place(&self, arrived_at: ShardIndex) -> ShardIndex {
        let shards = (0..).zip(&self.shards);
        let least = shards
            .map(|(index, shard)| (shard.connections(), index))
            .min();
        let (least, emptiest) = least.expect("a node has shards");
        let own = self.shards[usize::from(arrived_at)].connections();
        // About three percent more do not matter.
        let is_uneven = own > least + least / 32 + TOLERATED_CONNECTIONS;
        let shard = if is_uneven { emptiest } else { arrived_at };
        self.add_connection(shard);
        shard
    }

    /// Counts a connection that has to stay on the shard where it arrived.
    pub fn add_connection(&self, shard: ShardIndex) {
        self.shards[usize::from(shard)].add_connection();
    }

    /// Ends what [`Self::place`] or [`Self::add_connection`] started.
    pub fn remove_connection(&self, shard: ShardIndex) {
        self.shards[usize::from(shard)].remove_connection();
    }

    /// Gives a connection to the shard that [`Self::place`] has chosen.
    pub fn hand_over(&self, shard: ShardIndex, arrival: Arrival<std::net::TcpStream>) {
        self.shards[usize::from(shard)].send(ShardMessage::Arrival(Box::new(arrival)));
    }

    /// Gives a message to the client with this session on a node. Returns whether there is one.
    pub async fn pass_on(
        &self,
        node: Uuid,
        session: SessionId,
        message: Bytes,
    ) -> Result<bool, ClientError> {
        match &self.redis {
            Some(redis) if node != self.id => {
                Ok(redis.pass_on(self.id, node, session, &message).await?)
            }
            _ => Ok(node == self.id && self.pass_on_here(session, message).await),
        }
    }

    pub(super) async fn pass_on_here(&self, session: SessionId, message: Bytes) -> bool {
        let Some(shard) = self.shards.get(usize::from(session.shard)) else {
            return false;
        };
        let (sender, answer) = oneshot::channel();
        shard.send(ShardMessage::Request(session, message, sender));
        answer.await.unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use super::super::testing::node;

    #[test]
    fn connections_are_spread_over_the_shards() {
        let (node, _inboxes) = node("", 2);
        let mut connections = [0; 2];
        for _ in 0..1000 {
            connections[usize::from(node.place(0))] += 1;
        }
        assert!(connections[0] - connections[1] < 35, "{connections:?}");
        node.remove_connection(0);
    }
}
