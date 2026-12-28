//! What clients do in channels on any node.

use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};

use serde_json::value::RawValue;
use uuid::Uuid;

use super::{Down, Redis, link::Session, scripts::ACT};
use crate::{
    config::{ActivityKind, Namespace},
    node::activity::{Activities, Actor, Entry},
};

impl Redis {
    pub async fn write_activities(&self, session: &Session) -> Result<(), Down> {
        let keys = &session.keys;
        let write = |(channel, changes): (&str, Vec<String>)| {
            let changes = serde_json::to_vec(&changes).expect("texts can be JSON");
            let mut call = ACT.call(&[&keys.prefix]);
            call.arg(channel).arg(&keys.node).arg(changes);
            call
        };
        loop {
            let batch = self.activities.take().await;
            let mut channels: HashMap<&str, Vec<String>> = HashMap::new();
            for (doing, entry) in &batch.entries {
                let changes = channels.entry(&doing.channel).or_default();
                changes.push(field(&doing.kind, &doing.actor));
                let entry = entry.as_ref().map(|entry| entry.json().to_owned());
                changes.push(entry.unwrap_or_default());
            }
            session.run_each(channels.into_iter().map(write)).await?;
            batch.finish();
        }
    }
}

/// Reads what a node says that has changed in a channel: fields and entries in turn.
pub fn change(view: &Activities, channel: &str, namespace: &Namespace, node: Uuid, changes: &[u8]) {
    let changes: Vec<String> = serde_json::from_slice(changes).unwrap_or_default();
    let (changes, _) = changes.as_chunks();
    for [field, entry] in changes {
        apply(view, channel, namespace, node, field, entry);
    }
}

/// Reads everything that goes on in a channel: nodes, fields and entries in turn.
pub fn replace(view: &Activities, channel: &str, namespace: &Namespace, state: &[u8]) {
    let state: Vec<String> = serde_json::from_slice(state).unwrap_or_default();
    let (state, _) = state.as_chunks();
    let current: HashSet<_> = state
        .iter()
        .map(|[node, field, _]| (&**node, &**field))
        .collect();
    for (doing, node) in view.all_in(channel) {
        let field = field(&doing.kind, &doing.actor);
        if !current.contains(&(&*node.simple().to_string(), &*field)) {
            view.clear(channel, Some(&doing.kind), &doing.actor, node);
        }
    }
    for [node, field, entry] in state {
        if let Ok(node) = node.parse() {
            apply(view, channel, namespace, node, field, entry);
        }
    }
}

fn apply(
    view: &Activities,
    channel: &str,
    namespace: &Namespace,
    node: Uuid,
    field: &str,
    entry: &str,
) {
    // Another node can have newer settings.
    let Some((kind, actor)) = read_field(field) else {
        return;
    };
    let Some(settings) = namespace.activity.get(&kind) else {
        return;
    };
    if entry.is_empty() {
        view.clear(channel, Some(&kind), &actor, node);
    } else if let Ok(json) = RawValue::from_string(entry.to_owned()) {
        let settings = ActivityKind {
            // The node of the client knows when it ends.
            lifetime: Duration::MAX,
            ..settings.clone()
        };
        let entry = Entry::from_json(actor, json);
        view.set(channel, (&kind, &settings), node, entry);
    }
}

/// The name of what somebody does in a channel, in Redis.
fn field(kind: &str, actor: &Actor) -> String {
    let (is_user, id) = match actor {
        Actor::User(name) => (true, name.to_string()),
        Actor::Connection(id) => (false, id.to_string()),
    };
    serde_json::to_string(&(kind, is_user, id)).expect("texts can be JSON")
}

fn read_field(text: &str) -> Option<(String, Actor)> {
    let (kind, is_user, id): (String, bool, String) = serde_json::from_str(text).ok()?;
    let actor = match is_user {
        true => Actor::User(id.into()),
        false => Actor::Connection(id.parse().ok()?),
    };
    Some((kind, actor))
}
