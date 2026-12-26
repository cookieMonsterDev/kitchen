//! Which nodes there are, and what has to be done when one is gone.

use std::time::Duration;

use tokio::time::{Instant, MissedTickBehavior, interval};

use super::{
    Down, Redis,
    link::Session,
    millis,
    scripts::{BEAT, CLAIM, CLEAR_UP, NODES},
};
use crate::node::{Node, NodeInfo};

/// Time between two signs of life.
const BEAT_INTERVAL: Duration = Duration::from_secs(3);

/// A node that is silent for longer is gone.
const MAX_SILENCE: Duration = Duration::from_secs(15);

/// How long others leave it to one node to clear up, unless it says that it goes on.
const CLEAR_UP_TIME: Duration = Duration::from_secs(10);

impl Redis {
    /// Shows that this node is alive, and gives up others that are not.
    pub async fn beat(&self, node: &Node, session: &Session) -> Result<(), Down> {
        let keys = &session.keys;
        let started_at = Instant::now();
        let mut ticks = interval(BEAT_INTERVAL);
        ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            ticks.tick().await;
            let about = serde_json::to_vec(&node.own_info()).expect("texts can be JSON");
            // When nobody could reach Redis, the others are silent too, and need time to come back.
            let may_judge = started_at.elapsed() > MAX_SILENCE;
            let mut call = BEAT.call(&[&keys.prefix]);
            call.arg(&keys.node)
                .arg(about)
                .arg(millis(MAX_SILENCE))
                .arg(may_judge);
            // Without an answer, it was silent for too long. Everything has to be written again.
            let last_order: Option<u64> = session.run(&call).await?;
            self.link.remember_order(last_order.ok_or(Down)?);
        }
    }

    /// Removes what nodes have left behind that are gone.
    pub async fn clear_up_others(&self, session: &Session) -> Result<(), Down> {
        let mut ticks = interval(BEAT_INTERVAL);
        ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            ticks.tick().await;
            let mut claim = CLAIM.call(&[&session.keys.prefix]);
            let gone: Option<String> = session.run(claim.arg(millis(CLEAR_UP_TIME))).await?;
            if let Some(gone) = gone {
                self.clear_up(session, &gone).await?;
            }
        }
    }

    async fn clear_up(&self, session: &Session, node: &str) -> Result<(), Down> {
        let mut call = CLEAR_UP.call(&[&session.keys.prefix]);
        call.arg(node)
            .arg(&self.status_names)
            .arg(self.status_webhooks)
            .arg(millis(CLEAR_UP_TIME));
        while session.run(&call).await? {}
        Ok(())
    }

    /// What the nodes said last about themselves.
    pub async fn nodes(&self) -> Result<Vec<NodeInfo>, Down> {
        let session = self.link.session()?;
        let nodes: Vec<Vec<u8>> = session.run(&NODES.call(&[&session.keys.prefix])).await?;
        // Another node can have a newer version.
        let nodes = nodes
            .iter()
            .filter_map(|node| serde_json::from_slice(node).ok());
        Ok(nodes.collect())
    }
}
