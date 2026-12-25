use std::{
    collections::{BTreeMap, btree_map::Entry},
    sync::Arc,
};

use bytes::Bytes;

use crate::protocol::{ClientInfo, PresenceResult, PresenceStatsResult};

/// Who is in a channel.
#[derive(Default)]
pub struct Members {
    /// By the ID of the client. Boxed, because most channels are small and each node of the tree
    /// has room for eleven.
    clients: BTreeMap<Box<str>, Box<Member>>,
    /// How many of the clients each user has, so that nobody has to count them.
    users: BTreeMap<Arc<str>, u32>,
}

struct Member {
    user: Arc<str>,
    conn_info: Bytes,
    chan_info: Bytes,
    announces: bool,
}

impl Members {
    /// Adds a client, or replaces what is known about it.
    pub fn enter(&mut self, client: &ClientInfo, announces: bool) {
        self.exit(&client.client);
        let user = match self.users.get_key_value(client.user.as_str()) {
            Some((user, _)) => Arc::clone(user),
            None => Arc::from(client.user.as_str()),
        };
        *self.users.entry(Arc::clone(&user)).or_default() += 1;
        let member = Member {
            user,
            conn_info: client.conn_info.clone(),
            chan_info: client.chan_info.clone(),
            announces,
        };
        let id = client.client.as_str().into();
        self.clients.insert(id, Box::new(member));
    }

    pub fn exit(&mut self, client: &str) {
        let Some(member) = self.clients.remove(client) else {
            return;
        };
        if let Entry::Occupied(mut clients) = self.users.entry(member.user) {
            *clients.get_mut() -= 1;
            if *clients.get() == 0 {
                clients.remove();
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        self.clients.is_empty()
    }

    /// The clients, each with whether it announces itself.
    pub fn iter(&self) -> impl Iterator<Item = (ClientInfo, bool)> {
        self.clients.iter().map(|(id, member)| {
            let client = ClientInfo {
                user: member.user.as_ref().to_owned(),
                client: id.as_ref().to_owned(),
                conn_info: member.conn_info.clone(),
                chan_info: member.chan_info.clone(),
            };
            (client, member.announces)
        })
    }

    pub fn all(&self) -> PresenceResult {
        let clients = self
            .iter()
            .map(|(client, _)| (client.client.clone(), client));
        PresenceResult {
            presence: clients.collect(),
        }
    }

    pub fn stats(&self) -> PresenceStatsResult {
        PresenceStatsResult {
            num_clients: self.clients.len() as u32,
            num_users: self.users.len() as u32,
        }
    }
}
