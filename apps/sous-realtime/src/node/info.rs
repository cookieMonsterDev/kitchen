//! What nodes tell about themselves.

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{Node, ShardIndex, Stats};
use crate::codes::ClientError;

/// What the server API tells about a node.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeInfo {
    pub id: Uuid,
    pub name: String,
    pub connections: u32,
    pub users: u32,
    pub subscriptions: u32,
    pub channels: u32,
    pub uptime_seconds: u32,
}

impl Node {
    /// Describes every node.
    pub async fn info(&self) -> Result<Vec<NodeInfo>, ClientError> {
        let mut nodes = match &self.redis {
            Some(redis) => redis.nodes().await?,
            None => Vec::new(),
        };
        // What others know about this one is a little older.
        nodes.retain(|node| node.id != self.id);
        nodes.push(self.own_info());
        Ok(nodes)
    }

    /// Describes this node.
    pub(super) fn own_info(&self) -> NodeInfo {
        NodeInfo {
            id: self.id,
            name: self.config.name.clone(),
            connections: self.connections(),
            users: self.users.len(),
            subscriptions: self.subscriptions(),
            channels: self.channels.len(),
            uptime_seconds: self.started_at.elapsed().as_secs() as u32,
        }
    }

    /// What has happened on each shard.
    pub fn stats(&self) -> impl Iterator<Item = &Stats> {
        self.shards.iter().map(|shard| &**shard.stats())
    }

    pub fn stats_of(&self, shard: ShardIndex) -> Arc<Stats> {
        Arc::clone(self.shards[usize::from(shard)].stats())
    }

    pub fn subscriptions(&self) -> u32 {
        self.stats().map(|stats| stats.subscriptions.get()).sum()
    }
}
