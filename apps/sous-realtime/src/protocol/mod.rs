//! The messages of Centrifugo's bidirectional client protocol.
//!
//! The field names and numbers are those of `definitions/client.proto` in
//! <https://github.com/centrifugal/protocol>. Names are the contract for JSON, numbers that for
//! Protobuf. Map subscriptions, delta compression and filters by tag are left out, and both decoders
//! skip fields that they do not know.

mod json;
mod protobuf;

use std::{borrow::Cow, collections::BTreeMap};

use bytes::Bytes;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

/// How the messages of a connection are encoded, for its whole lifetime.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Encoding {
    Json,
    Protobuf,
}

#[derive(Debug, thiserror::Error)]
#[error("a message cannot be decoded")]
pub struct DecodeError;

/// Whether a payload is JSON.
pub fn is_json(payload: &[u8]) -> bool {
    serde_json::from_slice::<&RawValue>(payload).is_ok()
}

/// The payload of a message is not JSON, so it cannot be sent to a client that uses JSON.
#[derive(Debug, thiserror::Error)]
#[error("a payload is not JSON")]
pub struct NotJson;

impl Encoding {
    /// Takes the first command from a message, which has at least one. After the last one the
    /// message is empty.
    pub fn take_command(self, message: &mut &[u8]) -> Result<Command, DecodeError> {
        match self {
            Self::Json => json::take_command(message),
            Self::Protobuf => protobuf::take_command(message),
        }
    }

    pub fn read_emulation(self, body: &[u8]) -> Result<EmulationRequest, DecodeError> {
        match self {
            Self::Json => serde_json::from_slice(body).map_err(|_| DecodeError),
            Self::Protobuf => prost::Message::decode(body).map_err(|_| DecodeError),
        }
    }

    /// Appends one reply to `output`, so that it can stand alone in a transport frame. For
    /// Protobuf that includes the length in front of it.
    pub fn write_reply(self, reply: &Reply, output: &mut Vec<u8>) -> Result<(), NotJson> {
        match self {
            Self::Json => json::write_reply(reply, output),
            Self::Protobuf => {
                protobuf::write_reply(reply, output);
                Ok(())
            }
        }
    }
}

/// The body of a request with which a client sends that receives in another way.
#[derive(Clone, PartialEq, prost::Message, Deserialize)]
#[serde(default)]
pub struct EmulationRequest {
    /// The ID of the node, from the reply to `connect`.
    #[prost(string, tag = "1")]
    pub node: String,
    /// From the reply to `connect`.
    #[prost(string, tag = "2")]
    pub session: String,
    /// A message with commands. JSON has it as text.
    #[prost(bytes = "bytes", tag = "3")]
    #[serde(deserialize_with = "json::text")]
    pub data: Bytes,
}

fn is_default<T: Default + PartialEq>(value: &T) -> bool {
    *value == T::default()
}

/// Exactly one request is set. A command without one is the answer to a ping.
#[derive(Clone, PartialEq, prost::Message, Deserialize)]
#[serde(default)]
pub struct Command {
    #[prost(uint32, tag = "1")]
    pub id: u32,
    #[prost(message, optional, tag = "4")]
    pub connect: Option<ConnectRequest>,
    #[prost(message, optional, tag = "5")]
    pub subscribe: Option<SubscribeRequest>,
    #[prost(message, optional, tag = "6")]
    pub unsubscribe: Option<ChannelRequest>,
    #[prost(message, optional, tag = "7")]
    pub publish: Option<PublishRequest>,
    #[prost(message, optional, tag = "8")]
    pub presence: Option<ChannelRequest>,
    #[prost(message, optional, tag = "9")]
    pub presence_stats: Option<ChannelRequest>,
    #[prost(message, optional, tag = "10")]
    pub history: Option<HistoryRequest>,
    #[prost(message, optional, tag = "11")]
    pub ping: Option<Empty>,
    #[prost(message, optional, tag = "12")]
    pub send: Option<Empty>,
    #[prost(message, optional, tag = "13")]
    pub rpc: Option<RpcRequest>,
    #[prost(message, optional, tag = "14")]
    pub refresh: Option<RefreshRequest>,
    #[prost(message, optional, tag = "15")]
    pub sub_refresh: Option<SubRefreshRequest>,
}

impl Command {
    /// The number of requests in it. Only one makes sense.
    pub fn count_requests(&self) -> usize {
        let requests = [
            self.connect.is_some(),
            self.subscribe.is_some(),
            self.unsubscribe.is_some(),
            self.publish.is_some(),
            self.presence.is_some(),
            self.presence_stats.is_some(),
            self.history.is_some(),
            self.ping.is_some(),
            self.send.is_some(),
            self.rpc.is_some(),
            self.refresh.is_some(),
            self.sub_refresh.is_some(),
        ];
        requests.into_iter().map(usize::from).sum()
    }
}

/// The answer to a command, or a push when `id` is zero. An empty one is a ping.
#[derive(Clone, PartialEq, prost::Message, Serialize)]
pub struct Reply {
    #[prost(uint32, tag = "1")]
    #[serde(skip_serializing_if = "is_default")]
    pub id: u32,
    #[prost(message, optional, tag = "2")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorReply>,
    #[prost(message, optional, tag = "4")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub push: Option<Push>,
    #[prost(message, optional, tag = "5")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connect: Option<ConnectResult>,
    #[prost(message, optional, tag = "6")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subscribe: Option<SubscribeResult>,
    #[prost(message, optional, tag = "7")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unsubscribe: Option<Empty>,
    #[prost(message, optional, tag = "8")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub publish: Option<Empty>,
    #[prost(message, optional, tag = "9")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub presence: Option<PresenceResult>,
    #[prost(message, optional, tag = "10")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub presence_stats: Option<PresenceStatsResult>,
    #[prost(message, optional, tag = "11")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub history: Option<HistoryResult>,
    #[prost(message, optional, tag = "13")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rpc: Option<RpcResult>,
    #[prost(message, optional, tag = "14")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refresh: Option<RefreshResult>,
    #[prost(message, optional, tag = "15")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sub_refresh: Option<Expiry>,
}

#[derive(Clone, PartialEq, prost::Message, Serialize)]
pub struct ErrorReply {
    #[prost(uint32, tag = "1")]
    pub code: u32,
    #[prost(string, tag = "2")]
    pub message: String,
    #[prost(bool, tag = "3")]
    #[serde(skip_serializing_if = "is_default")]
    pub temporary: bool,
}

#[derive(Clone, PartialEq, prost::Message, Serialize)]
pub struct Push {
    #[prost(string, tag = "2")]
    #[serde(skip_serializing_if = "is_default")]
    pub channel: String,
    #[prost(message, optional, tag = "4")]
    #[serde(rename = "pub", skip_serializing_if = "Option::is_none")]
    pub publication: Option<Publication>,
    #[prost(message, optional, tag = "5")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub join: Option<JoinOrLeave>,
    #[prost(message, optional, tag = "6")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub leave: Option<JoinOrLeave>,
    #[prost(message, optional, tag = "7")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unsubscribe: Option<UnsubscribePush>,
    #[prost(message, optional, tag = "9")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subscribe: Option<SubscribePush>,
    #[prost(message, optional, tag = "11")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disconnect: Option<DisconnectPush>,
    #[prost(message, optional, tag = "12")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refresh: Option<Expiry>,
}

impl From<Push> for Reply {
    fn from(push: Push) -> Self {
        Self {
            push: Some(push),
            ..Self::default()
        }
    }
}

impl Push {
    pub fn join(client: ClientInfo) -> Self {
        Self {
            join: Some(JoinOrLeave { info: Some(client) }),
            ..Self::default()
        }
    }

    pub fn leave(client: ClientInfo) -> Self {
        Self {
            leave: Some(JoinOrLeave { info: Some(client) }),
            ..Self::default()
        }
    }
}

impl From<Publication> for Push {
    fn from(publication: Publication) -> Self {
        Self {
            publication: Some(publication),
            ..Self::default()
        }
    }
}

/// Copies a publication that is only borrowed.
impl From<Cow<'_, Publication>> for Push {
    fn from(publication: Cow<'_, Publication>) -> Self {
        publication.into_owned().into()
    }
}

#[derive(Clone, PartialEq, prost::Message, Serialize)]
pub struct Publication {
    #[prost(bytes = "bytes", tag = "4")]
    #[serde(with = "json::raw")]
    pub data: Bytes,
    #[prost(message, optional, tag = "5")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub info: Option<ClientInfo>,
    /// Zero when the channel has no history.
    #[prost(uint64, tag = "6")]
    #[serde(skip_serializing_if = "is_default")]
    pub offset: u64,
    #[prost(btree_map = "string, string", tag = "7")]
    #[serde(skip_serializing_if = "is_default")]
    pub tags: BTreeMap<String, String>,
}

impl Publication {
    /// About how many bytes it takes in a reply. Scripts for Redis count alike, in `read`.
    pub fn size(&self) -> usize {
        // The rest is for the names of the fields in JSON.
        prost::Message::encoded_len(self) + 32
    }
}

#[derive(Clone, PartialEq, prost::Message, Serialize)]
pub struct ClientInfo {
    #[prost(string, tag = "1")]
    pub user: String,
    #[prost(string, tag = "2")]
    pub client: String,
    #[prost(bytes = "bytes", tag = "3")]
    #[serde(with = "json::raw", skip_serializing_if = "is_default")]
    pub conn_info: Bytes,
    #[prost(bytes = "bytes", tag = "4")]
    #[serde(with = "json::raw", skip_serializing_if = "is_default")]
    pub chan_info: Bytes,
}

/// A client that joined or left a channel.
#[derive(Clone, PartialEq, prost::Message, Serialize)]
pub struct JoinOrLeave {
    #[prost(message, optional, tag = "1")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub info: Option<ClientInfo>,
}

/// Why the server ended a subscription.
#[derive(Clone, PartialEq, prost::Message, Serialize)]
pub struct UnsubscribePush {
    #[prost(uint32, tag = "2")]
    pub code: u32,
    #[prost(string, tag = "3")]
    pub reason: String,
}

/// Why the server ends the connection, for transports without a close frame.
#[derive(Clone, PartialEq, prost::Message, Serialize)]
pub struct DisconnectPush {
    #[prost(uint32, tag = "1")]
    pub code: u32,
    #[prost(string, tag = "2")]
    pub reason: String,
}

/// The server subscribed the client to a channel.
#[derive(Clone, PartialEq, prost::Message, Serialize)]
pub struct SubscribePush {
    #[prost(bool, tag = "1")]
    #[serde(skip_serializing_if = "is_default")]
    pub recoverable: bool,
    #[prost(string, tag = "4")]
    #[serde(skip_serializing_if = "is_default")]
    pub epoch: String,
    #[prost(uint64, tag = "5")]
    #[serde(skip_serializing_if = "is_default")]
    pub offset: u64,
    #[prost(bool, tag = "6")]
    #[serde(skip_serializing_if = "is_default")]
    pub positioned: bool,
    #[prost(bytes = "bytes", tag = "7")]
    #[serde(with = "json::raw", skip_serializing_if = "is_default")]
    pub data: Bytes,
}

#[derive(Clone, PartialEq, prost::Message, Deserialize)]
#[serde(default)]
pub struct ConnectRequest {
    #[prost(string, tag = "1")]
    pub token: String,
    #[prost(bytes = "bytes", tag = "2")]
    #[serde(with = "json::raw")]
    pub data: Bytes,
    #[prost(btree_map = "string, message", tag = "3")]
    pub subs: BTreeMap<String, SubscribeRequest>,
    #[prost(string, tag = "4")]
    pub name: String,
    #[prost(string, tag = "5")]
    pub version: String,
    #[prost(btree_map = "string, string", tag = "6")]
    pub headers: BTreeMap<String, String>,
}

#[derive(Clone, PartialEq, prost::Message, Serialize)]
pub struct ConnectResult {
    #[prost(string, tag = "1")]
    pub client: String,
    #[prost(string, tag = "2")]
    pub version: String,
    #[prost(bool, tag = "3")]
    #[serde(skip_serializing_if = "is_default")]
    pub expires: bool,
    #[prost(uint32, tag = "4")]
    #[serde(skip_serializing_if = "is_default")]
    pub ttl: u32,
    #[prost(bytes = "bytes", tag = "5")]
    #[serde(with = "json::raw", skip_serializing_if = "is_default")]
    pub data: Bytes,
    #[prost(message, repeated, tag = "6")]
    #[serde(serialize_with = "json::map", skip_serializing_if = "is_default")]
    pub subs: Vec<SubscribeEntry>,
    /// Seconds between pings.
    #[prost(uint32, tag = "7")]
    #[serde(skip_serializing_if = "is_default")]
    pub ping: u32,
    #[prost(bool, tag = "8")]
    #[serde(skip_serializing_if = "is_default")]
    pub pong: bool,
    #[prost(string, tag = "9")]
    #[serde(skip_serializing_if = "is_default")]
    pub session: String,
    #[prost(string, tag = "10")]
    #[serde(skip_serializing_if = "is_default")]
    pub node: String,
}

/// An entry of what is a map from channels to results in the schema. A map of `prost` leaves out a
/// value that is empty, and the JavaScript SDK then fails.
#[derive(Clone, PartialEq, prost::Message)]
pub struct SubscribeEntry {
    #[prost(string, tag = "1")]
    pub channel: String,
    #[prost(message, required, tag = "2")]
    pub result: SubscribeResult,
}

#[derive(Clone, PartialEq, prost::Message, Deserialize)]
#[serde(default)]
pub struct SubscribeRequest {
    #[prost(string, tag = "1")]
    pub channel: String,
    #[prost(string, tag = "2")]
    pub token: String,
    #[prost(bool, tag = "3")]
    pub recover: bool,
    #[prost(string, tag = "6")]
    pub epoch: String,
    #[prost(uint64, tag = "7")]
    pub offset: u64,
    #[prost(bytes = "bytes", tag = "8")]
    #[serde(with = "json::raw")]
    pub data: Bytes,
    #[prost(bool, tag = "11")]
    pub join_leave: bool,
    /// A filter by tags, which this server does not have. It only notices that there is one.
    #[prost(message, optional, tag = "13")]
    #[serde(rename = "tf")]
    pub tags_filter: Option<Empty>,
    #[prost(int64, tag = "14")]
    pub flag: i64,
    /// Zero for an ordinary subscription. Others are for features that do not exist here.
    #[prost(int32, tag = "15")]
    #[serde(rename = "type")]
    pub kind: i32,
}

#[derive(Clone, PartialEq, prost::Message, Serialize)]
pub struct SubscribeResult {
    #[prost(bool, tag = "1")]
    #[serde(skip_serializing_if = "is_default")]
    pub expires: bool,
    #[prost(uint32, tag = "2")]
    #[serde(skip_serializing_if = "is_default")]
    pub ttl: u32,
    #[prost(bool, tag = "3")]
    #[serde(skip_serializing_if = "is_default")]
    pub recoverable: bool,
    #[prost(string, tag = "6")]
    #[serde(skip_serializing_if = "is_default")]
    pub epoch: String,
    #[prost(message, repeated, tag = "7")]
    #[serde(skip_serializing_if = "is_default")]
    pub publications: Vec<Publication>,
    #[prost(bool, tag = "8")]
    #[serde(skip_serializing_if = "is_default")]
    pub recovered: bool,
    #[prost(uint64, tag = "9")]
    #[serde(skip_serializing_if = "is_default")]
    pub offset: u64,
    #[prost(bool, tag = "10")]
    #[serde(skip_serializing_if = "is_default")]
    pub positioned: bool,
    #[prost(bytes = "bytes", tag = "11")]
    #[serde(with = "json::raw", skip_serializing_if = "is_default")]
    pub data: Bytes,
    #[prost(bool, tag = "12")]
    #[serde(skip_serializing_if = "is_default")]
    pub was_recovering: bool,
}

/// Of the commands that need nothing else.
#[derive(Clone, PartialEq, prost::Message, Deserialize)]
#[serde(default)]
pub struct ChannelRequest {
    #[prost(string, tag = "1")]
    pub channel: String,
}

#[derive(Clone, PartialEq, prost::Message, Deserialize)]
#[serde(default)]
pub struct PublishRequest {
    #[prost(string, tag = "1")]
    pub channel: String,
    #[prost(bytes = "bytes", tag = "2")]
    #[serde(with = "json::raw")]
    pub data: Bytes,
    /// Zero for an ordinary publication.
    #[prost(int32, tag = "3")]
    #[serde(rename = "type")]
    pub kind: i32,
}

#[derive(Clone, PartialEq, prost::Message, Serialize)]
pub struct PresenceResult {
    /// By the ID of the client.
    #[prost(btree_map = "string, message", tag = "1")]
    pub presence: BTreeMap<String, ClientInfo>,
}

#[derive(Clone, PartialEq, prost::Message, Serialize)]
pub struct PresenceStatsResult {
    #[prost(uint32, tag = "1")]
    pub num_clients: u32,
    #[prost(uint32, tag = "2")]
    pub num_users: u32,
}

/// A place in the history of a channel. Offsets of different epochs have nothing to do with each
/// other.
#[derive(Clone, PartialEq, Eq, prost::Message, Serialize, Deserialize)]
#[serde(default)]
pub struct StreamPosition {
    #[prost(uint64, tag = "1")]
    pub offset: u64,
    #[prost(string, tag = "2")]
    pub epoch: String,
}

#[derive(Clone, PartialEq, prost::Message, Deserialize)]
#[serde(default)]
pub struct HistoryRequest {
    #[prost(string, tag = "1")]
    pub channel: String,
    /// Zero asks only for the position, and -1 for everything.
    #[prost(int32, tag = "7")]
    pub limit: i32,
    #[prost(message, optional, tag = "8")]
    pub since: Option<StreamPosition>,
    #[prost(bool, tag = "9")]
    pub reverse: bool,
}

#[derive(Clone, PartialEq, prost::Message, Serialize)]
pub struct HistoryResult {
    #[prost(message, repeated, tag = "1")]
    pub publications: Vec<Publication>,
    #[prost(string, tag = "2")]
    pub epoch: String,
    #[prost(uint64, tag = "3")]
    pub offset: u64,
}

#[derive(Clone, PartialEq, prost::Message, Deserialize)]
#[serde(default)]
pub struct RpcRequest {
    #[prost(bytes = "bytes", tag = "1")]
    #[serde(with = "json::raw")]
    pub data: Bytes,
    #[prost(string, tag = "2")]
    pub method: String,
}

#[derive(Clone, PartialEq, prost::Message, Serialize)]
pub struct RpcResult {
    #[prost(bytes = "bytes", tag = "1")]
    #[serde(with = "json::raw", skip_serializing_if = "is_default")]
    pub data: Bytes,
}

#[derive(Clone, PartialEq, prost::Message, Deserialize)]
#[serde(default)]
pub struct RefreshRequest {
    #[prost(string, tag = "1")]
    pub token: String,
}

/// How long a subscription, or a connection that the server refreshed, stays valid. It has the
/// fields of [`RefreshResult`] with other numbers.
#[derive(Clone, PartialEq, prost::Message, Serialize)]
pub struct Expiry {
    #[prost(bool, tag = "1")]
    #[serde(skip_serializing_if = "is_default")]
    pub expires: bool,
    #[prost(uint32, tag = "2")]
    #[serde(skip_serializing_if = "is_default")]
    pub ttl: u32,
}

/// How long the connection stays valid after the client refreshed it.
#[derive(Clone, PartialEq, prost::Message, Serialize)]
pub struct RefreshResult {
    #[prost(bool, tag = "3")]
    #[serde(skip_serializing_if = "is_default")]
    pub expires: bool,
    #[prost(uint32, tag = "4")]
    #[serde(skip_serializing_if = "is_default")]
    pub ttl: u32,
}

#[derive(Clone, PartialEq, prost::Message, Deserialize)]
#[serde(default)]
pub struct SubRefreshRequest {
    #[prost(string, tag = "1")]
    pub channel: String,
    #[prost(string, tag = "2")]
    pub token: String,
}

#[derive(Clone, PartialEq, prost::Message, Serialize, Deserialize)]
pub struct Empty {}

#[cfg(test)]
mod tests {
    use prost::Message;

    use super::*;

    /// The commands of a message up to the first error, which is `None`.
    pub fn read_all(encoding: Encoding, mut message: &[u8]) -> Vec<Option<Command>> {
        let mut commands = Vec::new();
        while commands.is_empty() || (commands.last() != Some(&None) && !message.is_empty()) {
            commands.push(encoding.take_command(&mut message).ok());
        }
        commands
    }

    fn text(text: &str) -> String {
        text.to_owned()
    }

    fn payload(json: &'static str) -> Bytes {
        Bytes::from_static(json.as_bytes())
    }

    fn client_info() -> ClientInfo {
        ClientInfo {
            user: text("42"),
            client: text("c1"),
            conn_info: payload(r#"{"name":"Ann"}"#),
            chan_info: payload("[1]"),
        }
    }

    fn publication() -> Publication {
        Publication {
            data: payload(r#"{"a":1}"#),
            info: Some(client_info()),
            offset: 7,
            tags: BTreeMap::from([(text("k"), text("v"))]),
        }
    }

    fn subscription() -> SubscribeResult {
        SubscribeResult {
            expires: true,
            ttl: 60,
            recoverable: true,
            epoch: text("e"),
            publications: vec![Publication {
                data: payload("1"),
                ..Default::default()
            }],
            recovered: true,
            offset: u64::MAX,
            positioned: true,
            data: payload("null"),
            was_recovering: true,
        }
    }

    fn push(push: Push) -> Reply {
        Reply {
            push: Some(push),
            ..Default::default()
        }
    }

    /// Replies that together set every field, with their JSON.
    fn replies() -> Vec<(Reply, &'static str)> {
        let expiry = Expiry {
            expires: true,
            ttl: 60,
        };
        let join_or_leave = JoinOrLeave {
            info: Some(client_info()),
        };
        vec![
            (Reply::default(), "{}"),
            (
                Reply {
                    id: 1,
                    error: Some(ErrorReply {
                        code: 100,
                        message: text("internal server error"),
                        temporary: true,
                    }),
                    ..Default::default()
                },
                r#"{"id":1,"error":{"code":100,"message":"internal server error","temporary":true}}"#,
            ),
            (
                Reply {
                    id: 1,
                    connect: Some(ConnectResult {
                        client: text("9ac9de4e-5289-4ad6-9aa7-8447f007083e"),
                        version: text("0.0.0"),
                        ping: 25,
                        pong: true,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                r#"{"id":1,"connect":{"client":"9ac9de4e-5289-4ad6-9aa7-8447f007083e","version":"0.0.0","ping":25,"pong":true}}"#,
            ),
            (
                Reply {
                    id: 1,
                    connect: Some(ConnectResult {
                        client: text("c1"),
                        version: text("0.0.0"),
                        expires: true,
                        ttl: 60,
                        data: payload("{}"),
                        subs: vec![SubscribeEntry {
                            channel: text("#42"),
                            result: SubscribeResult::default(),
                        }],
                        ping: 25,
                        pong: true,
                        session: text("s"),
                        node: text("n"),
                    }),
                    ..Default::default()
                },
                r##"{"id":1,"connect":{"client":"c1","version":"0.0.0","expires":true,"ttl":60,"data":{},"subs":{"#42":{}},"ping":25,"pong":true,"session":"s","node":"n"}}"##,
            ),
            (
                Reply {
                    id: 2,
                    subscribe: Some(subscription()),
                    ..Default::default()
                },
                r#"{"id":2,"subscribe":{"expires":true,"ttl":60,"recoverable":true,"epoch":"e","publications":[{"data":1}],"recovered":true,"offset":18446744073709551615,"positioned":true,"data":null,"was_recovering":true}}"#,
            ),
            (
                Reply {
                    id: 3,
                    unsubscribe: Some(Empty {}),
                    ..Default::default()
                },
                r#"{"id":3,"unsubscribe":{}}"#,
            ),
            (
                Reply {
                    id: 4,
                    publish: Some(Empty {}),
                    ..Default::default()
                },
                r#"{"id":4,"publish":{}}"#,
            ),
            (
                Reply {
                    id: 5,
                    presence: Some(PresenceResult {
                        presence: BTreeMap::from([(text("c1"), client_info())]),
                    }),
                    ..Default::default()
                },
                r#"{"id":5,"presence":{"presence":{"c1":{"user":"42","client":"c1","conn_info":{"name":"Ann"},"chan_info":[1]}}}}"#,
            ),
            (
                Reply {
                    id: 6,
                    presence_stats: Some(PresenceStatsResult {
                        num_clients: 2,
                        num_users: 1,
                    }),
                    ..Default::default()
                },
                r#"{"id":6,"presence_stats":{"num_clients":2,"num_users":1}}"#,
            ),
            (
                Reply {
                    id: 7,
                    history: Some(HistoryResult {
                        publications: vec![publication()],
                        epoch: text("e"),
                        offset: 7,
                    }),
                    ..Default::default()
                },
                r#"{"id":7,"history":{"publications":[{"data":{"a":1},"info":{"user":"42","client":"c1","conn_info":{"name":"Ann"},"chan_info":[1]},"offset":7,"tags":{"k":"v"}}],"epoch":"e","offset":7}}"#,
            ),
            (
                Reply {
                    id: 8,
                    rpc: Some(RpcResult {
                        data: payload(r#""text""#),
                    }),
                    ..Default::default()
                },
                r#"{"id":8,"rpc":{"data":"text"}}"#,
            ),
            (
                Reply {
                    id: 9,
                    refresh: Some(RefreshResult {
                        expires: true,
                        ttl: 60,
                    }),
                    ..Default::default()
                },
                r#"{"id":9,"refresh":{"expires":true,"ttl":60}}"#,
            ),
            (
                Reply {
                    id: 10,
                    sub_refresh: Some(expiry.clone()),
                    ..Default::default()
                },
                r#"{"id":10,"sub_refresh":{"expires":true,"ttl":60}}"#,
            ),
            (
                push(Push {
                    channel: text("a\"\n"),
                    publication: Some(publication()),
                    ..Default::default()
                }),
                r#"{"push":{"channel":"a\"\n","pub":{"data":{"a":1},"info":{"user":"42","client":"c1","conn_info":{"name":"Ann"},"chan_info":[1]},"offset":7,"tags":{"k":"v"}}}}"#,
            ),
            (
                push(Push {
                    channel: text("a"),
                    join: Some(join_or_leave.clone()),
                    ..Default::default()
                }),
                r#"{"push":{"channel":"a","join":{"info":{"user":"42","client":"c1","conn_info":{"name":"Ann"},"chan_info":[1]}}}}"#,
            ),
            (
                push(Push {
                    channel: text("a"),
                    leave: Some(join_or_leave),
                    ..Default::default()
                }),
                r#"{"push":{"channel":"a","leave":{"info":{"user":"42","client":"c1","conn_info":{"name":"Ann"},"chan_info":[1]}}}}"#,
            ),
            (
                push(Push {
                    channel: text("a"),
                    unsubscribe: Some(UnsubscribePush {
                        code: 2500,
                        reason: text("insufficient state"),
                    }),
                    ..Default::default()
                }),
                r#"{"push":{"channel":"a","unsubscribe":{"code":2500,"reason":"insufficient state"}}}"#,
            ),
            (
                push(Push {
                    channel: text("a"),
                    subscribe: Some(SubscribePush {
                        recoverable: true,
                        epoch: text("e"),
                        offset: 7,
                        positioned: true,
                        data: payload("{}"),
                    }),
                    ..Default::default()
                }),
                r#"{"push":{"channel":"a","subscribe":{"recoverable":true,"epoch":"e","offset":7,"positioned":true,"data":{}}}}"#,
            ),
            (
                push(Push {
                    disconnect: Some(DisconnectPush {
                        code: 3001,
                        reason: text("shutdown"),
                    }),
                    ..Default::default()
                }),
                r#"{"push":{"disconnect":{"code":3001,"reason":"shutdown"}}}"#,
            ),
            (
                push(Push {
                    refresh: Some(expiry),
                    ..Default::default()
                }),
                r#"{"push":{"refresh":{"expires":true,"ttl":60}}}"#,
            ),
        ]
    }

    #[test]
    fn writes_replies_as_json() {
        for (reply, json) in replies() {
            let mut output = Vec::new();
            Encoding::Json.write_reply(&reply, &mut output).unwrap();
            assert_eq!(String::from_utf8(output).unwrap(), json);
        }
    }

    #[test]
    fn writes_replies_as_protobuf() {
        let mut output = Vec::new();
        for (reply, _) in replies() {
            Encoding::Protobuf.write_reply(&reply, &mut output).unwrap();
        }
        let mut unread = output.as_slice();
        for (reply, json) in replies() {
            let read = Reply::decode_length_delimited(&mut unread).unwrap();
            assert_eq!(read, reply, "{json}");
        }
        assert!(unread.is_empty());
    }

    /// A round trip does not notice a wrong number, so this has the bytes of the most common reply.
    #[test]
    fn writes_the_field_numbers_of_the_schema() {
        let reply = push(Push {
            channel: text("a"),
            publication: Some(Publication {
                data: payload("{}"),
                offset: 7,
                ..Default::default()
            }),
            ..Default::default()
        });
        let mut output = Vec::new();
        Encoding::Protobuf.write_reply(&reply, &mut output).unwrap();
        assert_eq!(output, b"\x0D\x22\x0B\x12\x01a\x22\x06\x22\x02{}\x30\x07");
    }

    #[test]
    fn a_publication_knows_about_how_large_it_is() {
        let large = |len| Bytes::from(format!("\"{}\"", "a".repeat(len)));
        for publication in [
            publication(),
            Publication {
                data: large(1000),
                ..Default::default()
            },
            Publication {
                info: Some(ClientInfo {
                    conn_info: large(1000),
                    ..client_info()
                }),
                ..publication()
            },
            Publication {
                tags: BTreeMap::from([(text("k"), "a".repeat(1000))]),
                ..publication()
            },
        ] {
            let actual = serde_json::to_string(&publication).unwrap().len();
            let size = publication.size();
            assert!(
                (actual / 2..=actual * 2).contains(&size),
                "{size}, {actual}"
            );
        }
    }

    #[test]
    fn protobuf_takes_a_payload_that_is_not_json() {
        let reply = Reply {
            rpc: Some(RpcResult {
                data: payload("not JSON"),
            }),
            ..Default::default()
        };
        assert!(Encoding::Json.write_reply(&reply, &mut Vec::new()).is_err());
        let mut output = Vec::new();
        Encoding::Protobuf.write_reply(&reply, &mut output).unwrap();
        assert_eq!(output, b"\x0C\x6A\x0A\x0A\x08not JSON");
    }
}
