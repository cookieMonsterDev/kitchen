//! Who is in a channel on any node.

use std::sync::Arc;

use bytes::Bytes;
use prost::Message;

use super::{
    Down, MAX_BATCH, Redis,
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
        loop {
            let batch = self.presence.take().await;
            for entries in batch.entries.chunks(MAX_BATCH) {
                // Many clients can come at once, and one call for all of them is much less work for
                // Redis. Each place is there once, so the order of the calls does not matter.
                let mut enter = ENTER.call(&[&keys.prefix]);
                enter.arg(&keys.node);
                let mut has_entered = false;
                let mut calls = Vec::new();
                for ((channel, client), present) in entries {
                    let Some(present) = present else {
                        let mut exit = EXIT.call(&[&keys.prefix]);
                        exit.arg(&**channel).arg(&keys.node).arg(&**client);
                        calls.push(exit);
                        continue;
                    };
                    enter
                        .arg(&**channel)
                        .arg(&**client)
                        .arg(&present.client.user)
                        .arg(present.announces)
                        .arg(present.client.encode_to_vec())
                        .arg(present.returns);
                    has_entered = true;
                }
                if has_entered {
                    calls.push(enter);
                }
                session.run_each(calls).await?;
            }
            batch.finish();
        }
    }

    pub async fn presence(&self, channel: &str) -> Result<PresenceResult, Down> {
        let session = self.link.session()?;
        let mut call = PRESENCE.call(&[&session.keys.prefix]);
        let parts: Vec<Vec<Bytes>> = session.run(call.arg(channel)).await?;
        let clients = parts.into_iter().flatten().filter_map(|value| {
            let client = ClientInfo::decode(info(value)?).ok()?;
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

/// What others see of a client, in what its node has written about it. `lib/presence.lua` describes
/// that.
fn info(value: Bytes) -> Option<Bytes> {
    let colon = value.iter().position(|byte| *byte == b':')?;
    let user_len: usize = str::from_utf8(value.get(1..colon)?).ok()?.parse().ok()?;
    let rest = value.slice(colon + 1..);
    (user_len <= rest.len()).then(|| rest.slice(user_len..))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_what_others_see_of_a_client() {
        for (value, expected) in [
            ("10:info", Some("info")),
            ("05:robotinfo", Some("info")),
            // A user can have any name, and it is measured in bytes.
            ("13:a:binfo", Some("info")),
            ("14:7:\u{e4}info", Some("info")),
            ("15:robot", Some("")),
            ("16:robot", None),
            ("1:info", None),
            ("1x:info", None),
            ("118446744073709551615:info", None),
            (":", None),
            ("", None),
        ] {
            let found = info(Bytes::from(value));
            assert_eq!(found.as_deref(), expected.map(str::as_bytes), "{value:?}");
        }
    }
}
