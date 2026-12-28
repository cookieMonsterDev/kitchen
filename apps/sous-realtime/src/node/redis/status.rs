//! The statuses of users, combined from all nodes.

use std::sync::Arc;

use uuid::Uuid;

use super::{
    Down, MAX_BATCH, Redis,
    keys::Topic,
    link::Session,
    notes::Note,
    scripts::{SET_STATUS, STATUS, WATCH},
};
use crate::{config::OFFLINE, node::Status};

/// What watchers know about a user, as the scripts write it: when the user last had the first status
/// of the list, or nothing, then a space, and the status, or nothing for somebody who is offline.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Seen(String);

impl Default for Seen {
    fn default() -> Self {
        Self(" ".to_owned())
    }
}

impl Seen {
    pub fn read(text: &[u8]) -> Self {
        Self(String::from_utf8_lossy(text).into_owned())
    }

    pub fn is_offline(&self) -> bool {
        self.0.ends_with(' ')
    }

    pub fn status(&self) -> Status {
        let (last_active, name) = self.0.split_once(' ').unwrap_or_default();
        status(name, last_active, false)
    }
}

/// `name` is empty for somebody who is offline.
fn status(name: &str, last_active: &str, hidden: bool) -> Status {
    let name = if name.is_empty() { OFFLINE } else { name };
    Status {
        status: name.to_owned(),
        last_active: last_active.parse().ok(),
        hidden,
    }
}

impl Redis {
    /// Tells the others which status users have on this node.
    pub async fn write_statuses(&self, session: &Session) -> Result<(), Down> {
        let keys = &session.keys;
        let write = |(user, status): &(Arc<str>, Status)| {
            let name = Some(&*status.status).filter(|name| *name != OFFLINE);
            let last_active = status.last_active.map(|time| time.to_string());
            let mut call = SET_STATUS.call(&[&keys.prefix]);
            call.arg(&**user)
                .arg(&keys.node)
                .arg(&self.status_names)
                .arg(self.status_webhooks)
                .arg(name.unwrap_or_default())
                .arg(last_active.unwrap_or_default())
                .arg(status.hidden);
            call
        };
        loop {
            let batch = self.statuses.take().await;
            session.run_each(batch.entries.iter().map(write)).await?;
            batch.finish();
        }
    }

    /// What is true about some users, also if it is hidden. `is_hidden` changes that before.
    pub async fn statuses_of(
        &self,
        users: &[Arc<str>],
        is_hidden: Option<bool>,
    ) -> Result<Vec<Status>, Down> {
        let session = self.link.session()?;
        let mut statuses = Vec::with_capacity(users.len());
        for users in users.chunks(MAX_BATCH) {
            let mut calls = redis::pipe();
            for user in users {
                let mut call = STATUS.call(&[&session.keys.prefix]);
                call.arg(&**user).arg(&self.status_names).arg(is_hidden);
                calls.add_command(call);
            }
            let found: Vec<(String, String, bool)> = session.run_all(&calls).await?;
            let found = found.iter();
            let found = found.map(|(name, last_active, hidden)| status(name, last_active, *hidden));
            statuses.extend(found);
        }
        Ok(statuses)
    }
}

/// Asks Redis to send this node what watchers know about a user.
pub fn watch_call(session: &Session, user: &str, own_id: Uuid) -> redis::Cmd {
    let mut call = WATCH.call(&[&session.keys.prefix]);
    let note = Note::Status {
        user: user.to_owned(),
    };
    call.arg(user)
        .arg(Topic::Node(own_id).to_string())
        .arg(note.start());
    call
}
