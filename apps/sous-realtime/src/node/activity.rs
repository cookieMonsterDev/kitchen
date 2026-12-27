//! What clients are doing in the channels right now. The app names the kinds, such as `typing` or
//! `cursor`.

use std::{
    collections::{BTreeMap, HashMap},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering::SeqCst},
    },
};

use bytes::Bytes;
use serde::Serialize;
use serde_json::value::{RawValue, to_raw_value};
use tokio::time::Instant;
use uuid::Uuid;

use super::{
    agenda::{Agenda, Clock, WINDOW},
    redis::Outdated,
    shared,
    stripes::Stripes,
};
use crate::config::ActivityKind;

/// Who is active in which channel, and what the followers of the channel know about it.
#[derive(Default)]
pub struct Activities {
    stripes: Stripes<Stripe>,
    /// The number of the last message, whatever its channel is.
    number: AtomicU64,
    clock: Clock,
    /// Learns what every actor does, instead of the followers. These are on several nodes then.
    nodes: Option<Arc<Doings>>,
}

/// What actors do now, for other nodes. `None` when they have stopped.
pub type Doings = Outdated<Doing, Option<Arc<Entry>>>;

/// Who does what where.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Doing {
    pub channel: Arc<str>,
    pub kind: Arc<str>,
    pub actor: Actor,
}

#[derive(Default)]
struct Stripe {
    channels: HashMap<Arc<str>, Channel>,
    agenda: Agenda<Chore>,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Chore {
    /// The followers of the channel learn what has changed.
    Tell(Arc<str>),
    /// The lifetime of an activity is over, unless it was renewed.
    Expire { doing: Doing, connection: Uuid },
}

/// Who is active. Connections with the same user count as one.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(untagged)]
pub enum Actor {
    User(Arc<str>),
    /// An anonymous connection.
    Connection(Uuid),
}

#[derive(Default)]
struct Channel {
    kinds: BTreeMap<Arc<str>, Kind>,
    /// Whether [`Chore::Tell`] is on the agenda.
    is_planned: bool,
}

/// All activities of one kind in a channel.
struct Kind {
    max_listed: usize,
    actors: HashMap<Actor, Activity>,
    /// From the one who began first.
    order: BTreeMap<u64, Actor>,
    /// What the followers know.
    told: Told,
}

#[derive(Default)]
struct Told {
    count: usize,
    listed: Vec<Arc<Entry>>,
}

/// What one actor does.
struct Activity {
    /// The place in [`Kind::order`].
    place: u64,
    /// At least one. The last one was the last to say something new.
    connections: Vec<Contribution>,
}

struct Contribution {
    connection: Uuid,
    entry: Arc<Entry>,
    /// `None` when somebody else knows when it ends.
    until: Option<Instant>,
    /// When it is on the agenda. Renewals do not move it.
    due: Option<Instant>,
}

/// What followers see of an activity.
#[derive(Debug, Serialize)]
#[serde(transparent)]
pub struct Entry {
    #[serde(skip)]
    actor: Actor,
    json: Box<RawValue>,
}

impl Entry {
    /// `data` has to be JSON, or empty. What the backend has said about the client can be anything
    /// for clients with Protobuf, and is left out if it is not JSON.
    pub fn new(actor: Actor, conn_info: &Bytes, chan_info: &Bytes, data: &Bytes) -> Arc<Self> {
        #[derive(Serialize)]
        struct Fields<'a> {
            id: &'a Actor,
            #[serde(skip_serializing_if = "std::ops::Not::not")]
            anonymous: bool,
            #[serde(skip_serializing_if = "Option::is_none")]
            conn_info: Option<&'a RawValue>,
            #[serde(skip_serializing_if = "Option::is_none")]
            chan_info: Option<&'a RawValue>,
            #[serde(skip_serializing_if = "Option::is_none")]
            data: Option<&'a RawValue>,
        }
        let fields = Fields {
            id: &actor,
            anonymous: matches!(actor, Actor::Connection(_)),
            conn_info: serde_json::from_slice(conn_info).ok(),
            chan_info: serde_json::from_slice(chan_info).ok(),
            data: serde_json::from_slice(data).ok(),
        };
        let json = to_raw_value(&fields).expect("raw JSON and strings can be written as JSON");
        Arc::new(Self { actor, json })
    }

    /// Takes the [`Self::json`] of an entry on another node.
    pub fn from_json(actor: Actor, json: Box<RawValue>) -> Arc<Self> {
        Arc::new(Self { actor, json })
    }

    pub fn json(&self) -> &str {
        self.json.get()
    }

    fn is_same(&self, other: &Self) -> bool {
        self.json() == other.json()
    }
}

/// A message for the followers of a channel: the kinds in which something has changed.
#[derive(Default, Serialize)]
pub struct Changes(BTreeMap<Arc<str>, Change>);

#[derive(Serialize)]
struct Change {
    count: usize,
    /// Those that are new in the list or have changed.
    active: Vec<Arc<Entry>>,
    /// Those that are no longer in the list.
    ended: Vec<Actor>,
}

impl Activities {
    /// Tells other nodes what happens, and not the followers.
    pub fn for_nodes(nodes: Arc<Doings>) -> Self {
        Self {
            nodes: Some(nodes),
            ..Self::default()
        }
    }

    /// Begins, renews or changes what a connection does in a channel.
    pub fn set(
        &self,
        channel: &str,
        kind: (&str, &ActivityKind),
        connection: Uuid,
        entry: Arc<Entry>,
    ) {
        let now = Instant::now();
        let (kind, settings) = kind;
        let until = now.checked_add(settings.lifetime);
        let mut stripe = self.stripes.of(channel);
        let Stripe { channels, agenda } = &mut *stripe;
        let name = shared(channels.get_key_value(channel), channel);
        let channel = channels.entry(Arc::clone(&name)).or_default();
        let kind_name = shared(channel.kinds.get_key_value(kind), kind);
        let kind = channel.kinds.entry(Arc::clone(&kind_name));
        let kind = kind.or_insert_with(|| Kind::new(settings.max_listed));

        let actor = entry.actor.clone();
        let (is_new, is_changed) = kind.set(connection, entry, until);
        let doing = Doing {
            channel: name,
            kind: kind_name,
            actor,
        };
        if is_new && let Some(until) = until {
            let expiry = Chore::Expire {
                doing: doing.clone(),
                connection,
            };
            agenda.add(until, expiry);
        }
        if is_changed {
            self.announce(&mut stripe, doing, now);
        }
        if is_new || is_changed {
            self.clock.wake();
        }
    }

    /// Lets others learn soon what an actor does after a change.
    fn announce(&self, stripe: &mut Stripe, doing: Doing, now: Instant) {
        let mut channel = stripe.channels.get_mut(&doing.channel);
        let Some(nodes) = &self.nodes else {
            if let Some(channel) = channel {
                channel.plan(&doing.channel, &mut stripe.agenda, now);
            }
            return;
        };
        let latest = channel.as_ref().and_then(|channel| channel.latest(&doing));
        if let Some(channel) = &mut channel {
            channel.kinds.retain(|_, kind| !kind.actors.is_empty());
            if channel.kinds.is_empty() {
                remove(&mut stripe.channels, &doing.channel);
            }
        }
        nodes.add(doing, latest);
    }

    /// Tells other nodes what every actor does.
    pub fn tell_all(&self) {
        let Some(nodes) = &self.nodes else {
            return;
        };
        for index in 0..Stripes::<()>::COUNT {
            // They learn what changes after that in the right order, because of the lock.
            for (name, channel) in &self.stripes.at(index).channels {
                for doing in channel.doings(name) {
                    let latest = channel.latest(&doing);
                    nodes.add(doing, latest);
                }
            }
        }
    }

    /// What goes on in a channel, with those who said it.
    pub fn all_in(&self, channel: &str) -> Vec<(Doing, Uuid)> {
        let stripe = self.stripes.of(channel);
        let Some((name, channel)) = stripe.channels.get_key_value(channel) else {
            return Vec::new();
        };
        let all = channel.doings(name).flat_map(|doing| {
            let activity = channel.kinds.get(&doing.kind);
            let activity = activity.and_then(|kind| kind.actors.get(&doing.actor));
            let connections = activity.map_or(&[][..], |activity| &activity.connections);
            let connections = connections.iter().map(|other| other.connection);
            connections.map(move |connection| (doing.clone(), connection))
        });
        all.collect()
    }

    /// Ends everything, and tells the followers.
    pub fn end_all(&self) {
        for index in 0..Stripes::<()>::COUNT {
            let mut stripe = self.stripes.at(index);
            let Stripe { channels, agenda } = &mut *stripe;
            for (name, channel) in channels {
                for kind in channel.kinds.values_mut() {
                    kind.actors.clear();
                    kind.order.clear();
                }
                channel.plan(name, agenda, Instant::now());
            }
        }
        self.clock.wake();
    }

    /// Tells the followers of a channel at once what has changed, so that [`Self::state`] is what is
    /// true now. `tell` is the one of [`Self::run`], and must not run at the same time.
    pub fn tell_now(&self, channel: &str, tell: impl Fn(&str, u64, &Changes)) {
        self.tell(&mut self.stripes.of(channel).channels, channel, tell);
    }

    fn tell(
        &self,
        channels: &mut HashMap<Arc<str>, Channel>,
        name: &str,
        tell: impl Fn(&str, u64, &Changes),
    ) {
        let Some(channel) = channels.get_mut(name) else {
            return;
        };
        let changes = channel.changes();
        if !changes.0.is_empty() {
            tell(name, self.number.fetch_add(1, SeqCst) + 1, &changes);
        }
        if channel.kinds.is_empty() {
            remove(channels, name);
        }
    }

    /// Forgets a channel that has no followers.
    pub fn forget(&self, channel: &str) {
        remove(&mut self.stripes.of(channel).channels, channel);
    }

    /// Ends what a connection does in a channel: one kind, or everything.
    pub fn clear(&self, channel: &str, kind: Option<&str>, actor: &Actor, connection: Uuid) {
        let mut stripe = self.stripes.of(channel);
        let Stripe { channels, agenda } = &mut *stripe;
        let Some((name, _)) = channels.get_key_value(channel) else {
            return;
        };
        let name = Arc::clone(name);
        let Some(channel) = channels.get_mut(&name) else {
            return;
        };
        let mut ended = Vec::new();
        for (kind_name, state) in &mut channel.kinds {
            if kind.is_some_and(|kind| *kind != **kind_name) {
                continue;
            }
            let Some(contribution) = state.clear(actor, connection) else {
                continue;
            };
            let doing = Doing {
                channel: Arc::clone(&name),
                kind: Arc::clone(kind_name),
                actor: actor.clone(),
            };
            let expiry = Chore::Expire {
                doing: doing.clone(),
                connection,
            };
            if let Some(due) = contribution.due {
                agenda.remove(due, expiry);
            }
            ended.push(doing);
        }
        for doing in ended {
            self.announce(&mut stripe, doing, Instant::now());
            self.clock.wake();
        }
    }

    /// What the followers of the channel know, and the number of the last message. Whoever gets
    /// this must also get every message with a higher number.
    pub fn state(&self, channel: &str) -> (Changes, u64) {
        let stripe = self.stripes.of(channel);
        let number = self.number.load(SeqCst);
        let Some(channel) = stripe.channels.get(channel) else {
            return (Changes::default(), number);
        };
        let kinds = channel.kinds.iter().filter(|(_, kind)| kind.told.count > 0);
        let kinds = kinds.map(|(name, kind)| {
            let change = Change {
                count: kind.told.count,
                active: kind.told.listed.clone(),
                ended: Vec::new(),
            };
            (Arc::clone(name), change)
        });
        (Changes(kinds.collect()), number)
    }

    /// Ends what nobody renews, and calls `tell` with the channel, the number of the message and
    /// what has changed. Calls for one channel do not overlap. `admit` waits while there is too
    /// much to tell. The node needs this once.
    pub async fn run<A: Future<Output = ()>>(
        &self,
        tell: impl Fn(&str, u64, &Changes),
        admit: impl Fn() -> A,
    ) {
        let next_in = |index| self.stripes.at(index).agenda.next();
        let visit = |index, now| self.visit(index, now, &tell);
        self.clock.run(next_in, visit, admit).await;
    }

    fn visit(&self, index: usize, now: Instant, tell: impl Fn(&str, u64, &Changes)) {
        let mut stripe = self.stripes.at(index);
        while let Some(chore) = stripe.agenda.take_due(now) {
            let Stripe { channels, agenda } = &mut *stripe;
            match chore {
                Chore::Tell(name) => self.tell(channels, &name, &tell),
                Chore::Expire { doing, connection } => {
                    let Some(channel) = channels.get_mut(&doing.channel) else {
                        continue;
                    };
                    let Some(state) = channel.kinds.get_mut(&doing.kind) else {
                        continue;
                    };
                    if let Some(until) = state.renewed_until(&doing.actor, connection, now) {
                        agenda.add(until, Chore::Expire { doing, connection });
                    } else if state.clear(&doing.actor, connection).is_some() {
                        self.announce(&mut stripe, doing, now);
                    }
                }
            }
        }
    }
}

/// Removes a channel, and gives memory back when many have gone.
fn remove(channels: &mut HashMap<Arc<str>, Channel>, name: &str) {
    channels.remove(name);
    if channels.len() < channels.capacity() / 4 {
        channels.shrink_to(channels.len() * 2);
    }
}

impl Channel {
    /// Lets the followers learn soon what has changed.
    fn plan(&mut self, name: &Arc<str>, agenda: &mut Agenda<Chore>, now: Instant) {
        if !self.is_planned {
            self.is_planned = true;
            agenda.add(now + WINDOW, Chore::Tell(Arc::clone(name)));
        }
    }

    fn doings<'a>(&'a self, name: &'a Arc<str>) -> impl Iterator<Item = Doing> + 'a {
        self.kinds.iter().flat_map(move |(kind_name, kind)| {
            kind.actors.keys().map(move |actor| Doing {
                channel: Arc::clone(name),
                kind: Arc::clone(kind_name),
                actor: actor.clone(),
            })
        })
    }

    /// The newest that the connections of an actor have said.
    fn latest(&self, doing: &Doing) -> Option<Arc<Entry>> {
        let activity = self.kinds.get(&doing.kind)?.actors.get(&doing.actor)?;
        let latest = activity.connections.last()?;
        Some(Arc::clone(&latest.entry))
    }

    /// What the followers do not know yet. They count as told afterwards.
    fn changes(&mut self) -> Changes {
        self.is_planned = false;
        let changes = self.kinds.iter_mut().filter_map(|(name, kind)| {
            let change = kind.change()?;
            Some((Arc::clone(name), change))
        });
        let changes = Changes(changes.collect());
        self.kinds.retain(|_, kind| !kind.actors.is_empty());
        changes
    }
}

impl Kind {
    fn new(max_listed: usize) -> Self {
        Self {
            max_listed,
            actors: HashMap::new(),
            order: BTreeMap::new(),
            told: Told::default(),
        }
    }

    /// Returns whether the connection has just begun, and whether others may see a difference.
    fn set(&mut self, connection: Uuid, entry: Arc<Entry>, until: Option<Instant>) -> (bool, bool) {
        let activity = self.actors.entry(entry.actor.clone());
        let activity = activity.or_insert_with(|| {
            let last = self.order.last_key_value();
            let place = last.map_or(0, |(place, _)| place + 1);
            self.order.insert(place, entry.actor.clone());
            Activity {
                place,
                connections: Vec::with_capacity(1),
            }
        });
        let connections = &mut activity.connections;
        let index = connections
            .iter()
            .position(|other| other.connection == connection);
        if let Some(index) = index
            && connections[index].entry.is_same(&entry)
        {
            // Another connection may have said something newer, which stays what others see.
            connections[index].until = until;
            return (false, false);
        }
        let is_changed = connections
            .last()
            .is_none_or(|last| !last.entry.is_same(&entry));
        let earlier = index.map(|index| connections.remove(index));
        connections.push(Contribution {
            connection,
            entry,
            until,
            due: earlier.as_ref().map_or(until, |earlier| earlier.due),
        });
        (earlier.is_none(), is_changed)
    }

    /// Returns the contribution, if there was one.
    fn clear(&mut self, actor: &Actor, connection: Uuid) -> Option<Contribution> {
        let activity = self.actors.get_mut(actor)?;
        let connections = &mut activity.connections;
        let index = connections
            .iter()
            .position(|other| other.connection == connection)?;
        let contribution = connections.remove(index);
        if connections.is_empty() {
            self.order.remove(&activity.place);
            self.actors.remove(actor);
        }
        Some(contribution)
    }

    /// Returns until when the contribution lasts, if it is still there and not over.
    fn renewed_until(&mut self, actor: &Actor, connection: Uuid, now: Instant) -> Option<Instant> {
        let connections = &mut self.actors.get_mut(actor)?.connections;
        let mut connections = connections.iter_mut();
        let contribution = connections.find(|other| other.connection == connection)?;
        let until = contribution.until.filter(|until| *until > now)?;
        contribution.due = Some(until);
        Some(until)
    }

    /// What the followers do not know yet. They count as told afterwards.
    fn change(&mut self) -> Option<Change> {
        let listed = self.order.values().take(self.max_listed);
        let listed = listed.filter_map(|actor| self.actors.get(actor)?.connections.last());
        let listed: Vec<_> = listed.map(|last| Arc::clone(&last.entry)).collect();
        let count = self.actors.len();

        let told = self.told.listed.iter();
        let mut told: BTreeMap<_, _> = told.map(|entry| (&entry.actor, entry)).collect();
        let mut active = Vec::new();
        for entry in &listed {
            let known = told.remove(&entry.actor);
            if known.is_none_or(|known| !known.is_same(entry)) {
                active.push(Arc::clone(entry));
            }
        }
        // Only those who are no longer listed are left.
        let ended: Vec<_> = told.into_keys().cloned().collect();
        if active.is_empty() && ended.is_empty() && count == self.told.count {
            return None;
        }
        self.told = Told { count, listed };
        Some(Change {
            count,
            active,
            ended,
        })
    }
}

impl Changes {
    pub fn to_json(&self) -> Bytes {
        let json = serde_json::to_vec(self);
        json.expect("raw JSON and strings can be written as JSON")
            .into()
    }
}

#[cfg(test)]
mod tests {
    use std::{future::ready, time::Duration};

    use serde_json::{Value, json};
    use tokio::{select, task::AbortHandle, time::sleep};

    use super::{
        super::testing::{self, PATIENCE, id},
        *,
    };
    use crate::random::Random;

    const CHANNEL: &str = "room";

    /// Each with its number.
    type Messages = testing::Messages<(u64, Value)>;

    fn start() -> (Arc<Activities>, Messages, AbortHandle) {
        run(Activities::default())
    }

    fn run(activities: Activities) -> (Arc<Activities>, Messages, AbortHandle) {
        let activities = Arc::new(activities);
        let messages = Messages::default();
        let (running, log) = (Arc::clone(&activities), Arc::clone(&messages));
        let run = async move {
            let tell = |channel: &str, number, changes: &Changes| {
                assert_eq!(channel, CHANNEL);
                log.lock().unwrap().push((number, value(changes)));
            };
            running.run(tell, || ready(())).await;
        };
        (activities, messages, tokio::spawn(run).abort_handle())
    }

    fn value(changes: &Changes) -> Value {
        serde_json::from_slice(&changes.to_json()).unwrap()
    }

    async fn told(messages: &Messages) -> Vec<Value> {
        let messages = testing::told(messages).await.into_iter();
        messages.map(|(_, message)| message).collect()
    }

    fn kind(seconds: u64, max_listed: usize) -> ActivityKind {
        ActivityKind {
            lifetime: Duration::from_secs(seconds),
            max_listed,
            ..ActivityKind::default()
        }
    }

    fn user(name: &str) -> Actor {
        Actor::User(name.into())
    }

    fn entry(actor: &Actor, data: &str) -> Arc<Entry> {
        let data = Bytes::from(data.to_owned());
        Entry::new(actor.clone(), &Bytes::new(), &Bytes::new(), &data)
    }

    impl Activities {
        fn is_empty(&self) -> bool {
            let len = |stripe: &Stripe| stripe.channels.len() + stripe.agenda.len();
            self.stripes.sum(len) == 0
        }
    }

    #[tokio::test(start_paused = true)]
    async fn tells_only_what_has_changed() {
        let (activities, messages, _) = start();
        let kind = ("scan", &kind(5, 10));
        let robot = user("robot-1");
        let set = |data: &str| activities.set(CHANNEL, kind, id(1), entry(&robot, data));
        set("");
        set("1");
        let active = json!({ "id": "robot-1", "data": 1 });
        let expected = json!({ "scan": { "count": 1, "active": [active], "ended": [] } });
        assert_eq!(told(&messages).await, [expected]);

        // A renewal is no news.
        for _ in 0..10 {
            sleep(Duration::from_secs(4)).await;
            set("1");
        }
        assert!(told(&messages).await.is_empty());
        set("2");
        let active = json!({ "id": "robot-1", "data": 2 });
        let expected = json!({ "scan": { "count": 1, "active": [active], "ended": [] } });
        assert_eq!(told(&messages).await, [expected]);

        // Data that never stops changing causes one message for each window.
        for number in 0..100 {
            set(&number.to_string());
            sleep(WINDOW / 10).await;
        }
        assert!((5..=11).contains(&told(&messages).await.len()));

        // What others never knew is no news either.
        activities.set(CHANNEL, kind, id(2), entry(&user("robot-2"), ""));
        activities.clear(CHANNEL, Some("scan"), &user("robot-2"), id(2));
        assert!(told(&messages).await.is_empty());

        activities.clear(CHANNEL, Some("other"), &robot, id(1));
        activities.clear(CHANNEL, Some("scan"), &robot, id(1));
        let expected = json!({ "scan": { "count": 0, "active": [], "ended": ["robot-1"] } });
        assert_eq!(told(&messages).await, [expected]);
        assert!(activities.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn channels_that_are_gone_need_little_memory() {
        const CHANNELS: u32 = 10_000;
        let activities = Activities::default();
        let capacity = || activities.stripes.sum(|stripe| stripe.channels.capacity());
        let work = async {
            let kind = kind(2, 10);
            for number in 0..CHANNELS {
                let entry = entry(&user("robot"), "");
                activities.set(&number.to_string(), ("scan", &kind), id(1), entry);
            }
            assert!(capacity() >= CHANNELS);
            sleep(Duration::from_secs(3)).await;
            assert!(activities.is_empty());
            assert!(capacity() < CHANNELS / 10);
        };
        select! {
            () = activities.run(|_, _, _| {}, || ready(())) => {}
            () = work => {}
        }
    }

    #[tokio::test(start_paused = true)]
    async fn ends_without_a_renewal() {
        let (activities, messages, _) = start();
        let (short, long) = (kind(2, 10), kind(3600, 10));
        let visitor = Actor::Connection(id(1));
        activities.set(CHANNEL, ("draw", &short), id(1), entry(&visitor, ""));
        activities.set(CHANNEL, ("look", &long), id(1), entry(&visitor, ""));
        let own_id = id(1).to_string();
        let first = &told(&messages).await[0];
        let active = json!([{ "id": own_id, "anonymous": true }]);
        assert_eq!(first["draw"]["active"], active);
        assert_eq!(first["look"]["active"], active);

        sleep(Duration::from_secs(1)).await;
        assert!(messages.lock().unwrap().is_empty());
        sleep(Duration::from_secs(1)).await;
        let expected = json!({ "draw": { "count": 0, "active": [], "ended": [own_id] } });
        assert_eq!(told(&messages).await, [expected]);
        sleep(Duration::from_secs(3600)).await;
        assert!(told(&messages).await[0]["look"]["ended"][0] == own_id);
        assert!(activities.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn other_nodes_learn_what_begins_and_ends() {
        async fn changes(doings: &Doings) -> BTreeMap<(String, Actor), Option<String>> {
            let changes = doings.take().await.entries.into_iter();
            let changes = changes.map(|(doing, entry)| {
                let data = entry.map(|entry| value_of(&entry)["data"].to_string());
                ((doing.kind.to_string(), doing.actor), data)
            });
            changes.collect()
        }
        fn value_of(entry: &Entry) -> Value {
            serde_json::from_str(entry.json()).unwrap()
        }

        let doings = Arc::new(Doings::default());
        doings.open();
        let (activities, messages, _) = run(Activities::for_nodes(Arc::clone(&doings)));
        let (short, long) = (kind(2, 10), kind(3600, 10));
        let (ann, visitor) = (user("ann"), Actor::Connection(id(3)));
        let set = |settings: (&str, &_), number, actor: &Actor, data: &str| {
            activities.set(CHANNEL, settings, id(number), entry(actor, data));
        };
        set(("draw", &short), 1, &ann, "1");
        set(("draw", &short), 2, &ann, "2");
        set(("look", &long), 1, &ann, "3");
        set(("look", &long), 3, &visitor, "4");
        let of = |kind: &str, actor: &Actor, data: Option<&str>| {
            ((kind.to_owned(), actor.clone()), data.map(str::to_owned))
        };
        let everything = BTreeMap::from([
            of("draw", &ann, Some("2")),
            of("look", &ann, Some("3")),
            of("look", &visitor, Some("4")),
        ]);
        assert_eq!(changes(&doings).await, everything);
        activities.tell_all();
        assert_eq!(changes(&doings).await, everything);

        // What the other connection says is true again.
        activities.clear(CHANNEL, None, &ann, id(2));
        let expected = BTreeMap::from([of("draw", &ann, Some("1"))]);
        assert_eq!(changes(&doings).await, expected);
        sleep(Duration::from_secs(3)).await;
        let expected = BTreeMap::from([of("draw", &ann, None)]);
        assert_eq!(changes(&doings).await, expected);

        set(("draw", &long), 3, &visitor, "5");
        activities.clear(CHANNEL, None, &ann, id(1));
        activities.clear(CHANNEL, None, &visitor, id(3));
        let expected = BTreeMap::from([
            of("draw", &visitor, None),
            of("look", &visitor, None),
            of("look", &ann, None),
        ]);
        assert_eq!(changes(&doings).await, expected);
        assert!(activities.is_empty());
        assert!(messages.lock().unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn combines_the_connections_of_a_user() {
        let (activities, messages, _) = start();
        let kind = ("edit", &kind(5, 10));
        let ann = user("ann");
        activities.set(CHANNEL, kind, id(1), entry(&ann, "1"));
        activities.set(CHANNEL, kind, id(2), entry(&ann, "2"));
        let message = &told(&messages).await[0];
        assert_eq!(message["edit"]["count"], 1);
        assert_eq!(message["edit"]["active"][0]["data"], 2);

        // The other connection has the latest word now.
        activities.clear(CHANNEL, None, &ann, id(2));
        let message = &told(&messages).await[0];
        assert_eq!(message["edit"]["active"][0]["data"], 1);
        assert_eq!(message["edit"]["ended"], json!([]));

        // Renewals say nothing new, so none of them takes the word from the other.
        activities.set(CHANNEL, kind, id(3), entry(&ann, "3"));
        assert_eq!(told(&messages).await.len(), 1);
        for number in [1, 3, 1, 3, 1] {
            activities.set(CHANNEL, kind, id(number), entry(&ann, &number.to_string()));
            assert!(told(&messages).await.is_empty());
        }
        sleep(Duration::from_secs(4)).await;
        activities.set(CHANNEL, kind, id(1), entry(&ann, "1"));
        sleep(Duration::from_secs(1)).await;
        // The time of the other one is over.
        let [message] = &told(&messages).await[..] else {
            panic!("expected one message");
        };
        assert_eq!(message["edit"]["active"][0]["data"], 1);

        activities.set(CHANNEL, kind, id(3), entry(&ann, "1"));
        activities.clear(CHANNEL, None, &ann, id(1));
        assert!(told(&messages).await.is_empty());
        activities.clear(CHANNEL, None, &ann, id(3));
        assert_eq!(told(&messages).await[0]["edit"]["ended"], json!(["ann"]));
        assert!(activities.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn lists_only_the_first_ones() {
        let (activities, messages, _) = start();
        let kind = ("play", &kind(60, 2));
        let actors: Vec<_> = (0..5).map(|number| user(&number.to_string())).collect();
        for (number, actor) in actors.iter().enumerate() {
            activities.set(CHANNEL, kind, id(number), entry(actor, ""));
        }
        let listed = json!([{ "id": "0" }, { "id": "1" }]);
        let expected = json!({ "play": { "count": 5, "active": listed, "ended": [] } });
        assert_eq!(told(&messages).await, [expected]);

        activities.set(CHANNEL, kind, id(4), entry(&actors[4], "1"));
        assert!(told(&messages).await.is_empty());
        activities.clear(CHANNEL, None, &actors[4], id(4));
        let expected = json!({ "play": { "count": 4, "active": [], "ended": [] } });
        assert_eq!(told(&messages).await, [expected]);
        activities.clear(CHANNEL, None, &actors[0], id(0));
        let expected = json!({ "play": { "count": 3, "active": [{ "id": "2" }], "ended": ["0"] } });
        assert_eq!(told(&messages).await, [expected]);
    }

    #[tokio::test(start_paused = true)]
    async fn leaves_out_what_is_not_json() {
        let info = |text: &'static str| Bytes::from_static(text.as_bytes());
        let entry = Entry::new(user("a"), &info("{\"n\":1}"), &info("no"), &info(""));
        assert_eq!(entry.json.get(), r#"{"id":"a","conn_info":{"n":1}}"#);
    }

    /// Follows the channel like a client: first the state, then every message after it.
    #[derive(Debug, PartialEq)]
    struct Follower {
        since: u64,
        kinds: BTreeMap<String, (Value, BTreeMap<String, Value>)>,
    }

    impl Follower {
        fn new(activities: &Activities) -> Self {
            let (state, since) = activities.state(CHANNEL);
            let mut follower = Self {
                since,
                kinds: BTreeMap::new(),
            };
            follower.apply(&value(&state));
            follower
        }

        fn apply(&mut self, message: &Value) {
            for (kind, change) in message.as_object().unwrap() {
                let (count, listed) = self.kinds.entry(kind.clone()).or_default();
                *count = change["count"].clone();
                for id in change["ended"].as_array().unwrap() {
                    listed.remove(id.as_str().unwrap()).unwrap();
                }
                for entry in change["active"].as_array().unwrap() {
                    let id = entry["id"].as_str().unwrap().to_owned();
                    listed.insert(id, entry.clone());
                }
                if *count == 0 {
                    assert!(listed.is_empty());
                    self.kinds.remove(kind);
                }
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn followers_know_the_state_whenever_they_came() {
        let (activities, messages, _) = start();
        let kinds = [("a", kind(1, 3)), ("b", kind(2, 3))];
        let mut random = Random(7);
        let mut followers = Vec::new();
        for _ in 0..1500 {
            let connection = random.below(12);
            let actor = match connection {
                0..6 => user(&(connection / 2).to_string()),
                _ => Actor::Connection(id(connection)),
            };
            let connection = id(connection);
            let (name, settings) = &kinds[random.below(2)];
            match random.below(4) {
                0 => activities.clear(CHANNEL, Some(name), &actor, connection),
                1 => activities.clear(CHANNEL, None, &actor, connection),
                _ => {
                    let entry = entry(&actor, &random.below(3).to_string());
                    activities.set(CHANNEL, (name, settings), connection, entry);
                }
            }
            if random.below(10) == 0 {
                followers.push(Follower::new(&activities));
            }
            sleep(Duration::from_millis(random.below(120) as u64)).await;
        }
        for connection in 0..3 {
            let entry = entry(&Actor::Connection(id(connection)), "9");
            activities.set(CHANNEL, ("a", &kinds[0].1), id(connection), entry);
        }
        sleep(WINDOW + PATIENCE).await;
        followers.push(Follower::new(&activities));
        assert!(!followers.last().unwrap().kinds.is_empty());

        // Whoever starts with a state must know what somebody knows who got every message so far.
        let mut everything = Follower::new(&Activities::default());
        let mut followers = followers.into_iter().peekable();
        for (number, message) in &*messages.lock().unwrap() {
            while let Some(follower) = followers.next_if(|follower| follower.since < *number) {
                assert_eq!(follower, everything);
            }
            everything.apply(message);
            everything.since = *number;
        }
        assert!(followers.all(|follower| follower == everything));
    }
}
