use std::sync::Arc;

use serde::{Deserialize, Serialize};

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
    /// Does something to the connections of a user. They may still be on it when this returns.
    pub async fn control(&self, target: Target, order: Order) -> Result<(), ClientError> {
        let control = Control { target, order };
        match &self.redis {
            Some(redis) => redis.control(self.id, control).await?,
            None => self.control_here(control),
        }
        Ok(())
    }

    pub(super) fn control_here(&self, control: Control) {
        let control = Arc::new(control);
        for shard in &self.shards {
            shard.send(ShardMessage::Control(Arc::clone(&control)));
        }
    }

    /// Lets all clients that are here now connect again, so that what they may do is checked again.
    pub(super) fn send_clients_away(&self) {
        for shard in &self.shards {
            shard.send(ShardMessage::SendClientsAway);
        }
    }
}
