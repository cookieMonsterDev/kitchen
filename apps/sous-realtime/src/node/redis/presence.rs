//! Who is in a channel on any node.

use std::sync::Arc;

use bytes::Bytes;
use prost::Message;

use super::{
    Down, Redis,
    link::Session,
    scripts::{ENTER, EXIT, PRESENCE, PRESENCE_STATS},
};
use crate::protocol::{ClientInfo, PresenceResult, PresenceStatsResult};

/// The channel, and the ID of the client.
pub type Place = (Arc<str>, Box<str>);

/// A client that is present in a channel.
pub struct Present {
    pub client: ClientInfo,
    /// Whether others are to learn when it is gone.
    pub announces: bool,
    /// Whether others learn that it is here if they think that it is gone. Otherwise the client has
    /// just come, and announces itself.
    pub returns: bool,
}

impl Redis {
    pub async fn write_presence(&self, session: &Session) -> Result<(), Down> {
        let keys = &session.keys;
        let write = |((channel, client), present): &(Place, Option<Present>)| {
            let script = if present.is_some() { &ENTER } else { &EXIT };
            let mut call = script.call(&[&keys.prefix]);
            call.arg(&**channel).arg(&keys.node).arg(&**client);
            if let Some(present) = present {
                call.arg(&present.client.user)
                    .arg(present.announces)
                    .arg(present.client.encode_to_vec())
                    .arg(present.returns);
            }
            call
        };
        loop {
            let batch = self.presence.take().await;
            session.run_each(batch.entries.iter().map(write)).await?;
            batch.finish();
        }
    }

    pub async fn presence(&self, channel: &str) -> Result<PresenceResult, Down> {
        let session = self.link.session()?;
        let mut call = PRESENCE.call(&[&session.keys.prefix]);
        let clients: Vec<Bytes> = session.run(call.arg(channel)).await?;
        let clients = clients.into_iter().filter_map(|client| {
            let client = ClientInfo::decode(client).ok()?;
            Some((client.client.clone(), client))
        });
        Ok(PresenceResult {
            presence: clients.collect(),
        })
    }

    pub async fn presence_stats(&self, channel: &str) -> Result<PresenceStatsResult, Down> {
        let session = self.link.session()?;
        let mut call = PRESENCE_STATS.call(&[&session.keys.prefix]);
        let (num_clients, num_users) = session.run(call.arg(channel)).await?;
        Ok(PresenceStatsResult {
            num_clients,
            num_users,
        })
    }
}
