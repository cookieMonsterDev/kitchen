use crate::{
    access::{Extension, Grant},
    codes::{Disconnect, Unsubscribe},
    protocol::StreamPosition,
};

/// Something that the backend wants to be done to the connections of a user.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Control {
    pub target: Target,
    pub order: Order,
}

/// All connections of a user, or one of them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Target {
    /// Empty for the anonymous connections.
    pub user: String,
    /// Only the connection with this ID.
    pub client: Option<String>,
    /// Only the connection with this session.
    pub session: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Order {
    Subscribe {
        channel: String,
        grant: Grant,
        /// Also send what was published after this.
        since: Option<StreamPosition>,
    },
    Unsubscribe {
        channel: String,
        reason: Unsubscribe,
    },
    Disconnect {
        reason: Disconnect,
        /// The IDs of connections that stay.
        except: Vec<String>,
    },
    Refresh(Extension),
}
