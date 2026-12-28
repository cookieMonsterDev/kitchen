//! Who is in a channel, and who learns that somebody comes or goes.

use super::{Node, redis::Present};
use crate::{
    codes::ClientError,
    protocol::{ClientInfo, PresenceResult, PresenceStatsResult, Push, StreamPosition},
};

impl Node {
    /// Adds a client to the presence of the channel, or renews it. `announces` says whether others
    /// are to learn when it is gone together with its node.
    pub async fn enter(
        &self,
        channel: &str,
        client: &ClientInfo,
        announces: bool,
    ) -> Result<(), ClientError> {
        self.memory.enter(channel, client, announces);
        if let Some(redis) = &self.redis {
            let present = Present {
                client: client.clone(),
                announces,
                returns: false,
            };
            let place = (channel.into(), client.client.as_str().into());
            redis.presence.add(place, Some(present));
            redis.presence.written().await?;
        }
        Ok(())
    }

    /// Ends what [`Self::enter`] started.
    pub fn exit(&self, channel: &str, client: &str) {
        self.memory.exit(channel, client);
        if let Some(redis) = &self.redis {
            redis.presence.add((channel.into(), client.into()), None);
        }
    }

    pub async fn presence(&self, channel: &str) -> Result<PresenceResult, ClientError> {
        match &self.redis {
            Some(redis) => Ok(redis.presence(channel).await?),
            None => Ok(self.memory.presence(channel)),
        }
    }

    pub async fn presence_stats(&self, channel: &str) -> Result<PresenceStatsResult, ClientError> {
        match &self.redis {
            Some(redis) => Ok(redis.presence_stats(channel).await?),
            None => Ok(self.memory.presence_stats(channel)),
        }
    }

    /// Tells the subscribers who want to know it that a client joined the channel.
    pub async fn announce_join(&self, channel: &str, client: ClientInfo) {
        match &self.redis {
            Some(redis) => redis.announce(channel, &client, true).await,
            None => self.broadcast(channel, Push::join(client), StreamPosition::default()),
        }
    }

    /// Tells the subscribers who want to know it that a client left the channel.
    pub async fn announce_leave(&self, channel: &str, client: ClientInfo) {
        match &self.redis {
            Some(redis) => redis.announce(channel, &client, false).await,
            None => self.broadcast(channel, Push::leave(client), StreamPosition::default()),
        }
    }
}
