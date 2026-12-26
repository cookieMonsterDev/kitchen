use std::fmt;

use uuid::Uuid;

/// The names of keys and topics in Redis, as one session uses them. The scripts know those of keys
/// that are not here.
pub struct Keys {
    /// What all names begin with.
    pub prefix: String,
    /// The history belongs to one run of Redis. A server that starts again can have an older state,
    /// and would use offsets twice. Nobody would notice then that messages are missing. So each run
    /// gets a number, and the history of earlier ones is never read again.
    pub run: u64,
    /// The node in this session.
    pub node: String,
}

/// What nodes can listen to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Topic<'a> {
    /// The messages for the subscribers of a channel, which can be a feed.
    Channel(&'a str),
    /// The status of a user.
    User(&'a str),
    /// What only the node with this ID needs.
    Node(Uuid),
    EveryNode,
}

impl fmt::Display for Topic<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Channel(channel) => write!(formatter, "c:{channel}"),
            Self::User(user) => write!(formatter, "u:{user}"),
            Self::Node(node) => write!(formatter, "n:{}", node.simple()),
            Self::EveryNode => formatter.write_str("nodes"),
        }
    }
}

impl<'a> Topic<'a> {
    pub fn parse(text: &'a str) -> Option<Self> {
        Some(match text.split_once(':') {
            Some(("c", channel)) => Self::Channel(channel),
            Some(("u", user)) => Self::User(user),
            Some(("n", node)) => Self::Node(node.parse().ok()?),
            None if text == "nodes" => Self::EveryNode,
            _ => return None,
        })
    }
}

/// The name of a topic in Redis.
pub fn topic_key(prefix: &str, name: impl fmt::Display) -> String {
    format!("{prefix}:t:{name}")
}

impl Keys {
    pub fn new(prefix: &str, run: u64, node: String) -> Self {
        Self {
            prefix: prefix.to_owned(),
            run,
            node,
        }
    }

    pub fn topic(&self, topic: Topic<'_>) -> String {
        self.topic_named(&topic.to_string())
    }

    /// `name` is the text of a [`Topic`].
    pub fn topic_named(&self, name: &str) -> String {
        topic_key(&self.prefix, name)
    }

    /// Reads what [`Self::topic`] has written.
    pub fn read_topic<'a>(&self, topic: &'a str) -> Option<Topic<'a>> {
        let topic = topic.strip_prefix(&self.prefix)?.strip_prefix(":t:")?;
        Topic::parse(topic)
    }

    /// The epoch, the offset and the version of a channel.
    pub fn position(&self, channel: &str) -> String {
        format!("{}:{}:position:{channel}", self.prefix, self.run)
    }

    /// The publications of a channel.
    pub fn history(&self, channel: &str) -> String {
        format!("{}:{}:history:{channel}", self.prefix, self.run)
    }

    /// Where the message with an idempotency key is.
    pub fn once(&self, channel: &str, key: &str) -> String {
        // The length tells where the name of the channel ends.
        let len = channel.len();
        format!("{}:{}:once:{len}:{channel}:{key}", self.prefix, self.run)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_topic_can_be_read_again() {
        let keys = Keys::new("app:1", 3, String::new());
        let node = Uuid::new_v4();
        for topic in [
            Topic::Channel("chat:1"),
            Topic::User("a:b"),
            Topic::Node(node),
            Topic::EveryNode,
        ] {
            assert_eq!(keys.read_topic(&keys.topic(topic)), Some(topic));
        }
        for text in [
            "",
            "app:1",
            "app:1:t:",
            "app:1:t:x:1",
            "app:2:t:c:1",
            "app:1:t:n:1",
        ] {
            assert_eq!(keys.read_topic(text), None, "{text}");
        }
    }
}
