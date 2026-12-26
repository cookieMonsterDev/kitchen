//! What the backend sends with a request.

use std::{borrow::Cow, collections::BTreeMap, fmt, marker::PhantomData};

use serde::{
    Deserialize, Deserializer,
    de::{DeserializeSeed, Error, IgnoredAny, MapAccess, SeqAccess, Visitor},
};
use serde_json::value::RawValue;

use crate::{
    access::{self, Overrides},
    codes::ClientError,
    config::ApiMethod,
    node::{PublishOptions, Target},
    protocol::{Publication, StreamPosition, is_json},
};

/// A method and what it is called with.
pub enum Call<'a> {
    Publish(PublishRequest<'a>),
    Broadcast(PublishRequest<'a>),
    Subscribe(ControlRequest),
    Unsubscribe(ControlRequest),
    Disconnect(ControlRequest),
    Refresh(ControlRequest),
    Presence(ChannelRequest),
    PresenceStats(ChannelRequest),
    History(ChannelRequest),
    HistoryRemove(ChannelRequest),
    Channels(ChannelsRequest),
    Info,
    Status(StatusRequest),
    StatusUpdate(StatusUpdateRequest),
}

/// Reads the request of the method. `None` stands for `null`.
impl<'de> DeserializeSeed<'de> for ApiMethod {
    type Value = Option<Call<'de>>;

    fn deserialize<D: Deserializer<'de>>(self, json: D) -> Result<Self::Value, D::Error> {
        Ok(match self {
            Self::Publish => Option::deserialize(json)?.map(Call::Publish),
            Self::Broadcast => Option::deserialize(json)?.map(Call::Broadcast),
            Self::Subscribe => Option::deserialize(json)?.map(Call::Subscribe),
            Self::Unsubscribe => Option::deserialize(json)?.map(Call::Unsubscribe),
            Self::Disconnect => Option::deserialize(json)?.map(Call::Disconnect),
            Self::Refresh => Option::deserialize(json)?.map(Call::Refresh),
            Self::Presence => Option::deserialize(json)?.map(Call::Presence),
            Self::PresenceStats => Option::deserialize(json)?.map(Call::PresenceStats),
            Self::History => Option::deserialize(json)?.map(Call::History),
            Self::HistoryRemove => Option::deserialize(json)?.map(Call::HistoryRemove),
            Self::Channels => Option::deserialize(json)?.map(Call::Channels),
            Self::Info => Option::deserialize(json)?.map(|IgnoredAny| Call::Info),
            Self::Status => Option::deserialize(json)?.map(Call::Status),
            Self::StatusUpdate => Option::deserialize(json)?.map(Call::StatusUpdate),
        })
    }
}

/// Reads the body of a request that calls one method.
pub fn read(method: ApiMethod, body: &[u8]) -> serde_json::Result<Option<Call<'_>>> {
    let mut json = serde_json::Deserializer::from_slice(body);
    let call = method.deserialize(&mut json)?;
    json.end()?;
    Ok(call)
}

/// Defines a JSON object as the documentation of Centrifugo promises to read it: the case of the
/// letters in a name does not matter, and unknown names are skipped.
macro_rules! object {
    (
        $(#[$meta:meta])*
        $name:ident $(<$lifetime:lifetime>)? { $($field:ident: $type:ty,)* }
    ) => {
        $(#[$meta])*
        #[derive(Default)]
        pub struct $name $(<$lifetime>)? { $(pub $field: $type,)* }

        impl<'de> Deserialize<'de> for $name $(<$lifetime>)? {
            fn deserialize<D: Deserializer<'de>>(json: D) -> Result<Self, D::Error> {
                struct Fields;

                impl<'de> Visitor<'de> for Fields {
                    type Value = $name $(<$lifetime>)?;

                    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                        formatter.write_str("an object")
                    }

                    fn visit_map<A: MapAccess<'de>>(
                        self,
                        mut map: A,
                    ) -> Result<Self::Value, A::Error> {
                        let mut object = Self::Value::default();
                        let find = |key: &str| name_of(key, &[$(stringify!($field)),*]);
                        while let Some(name) = map.next_key_seed(Key(find))? {
                            $(if name == Some(stringify!($field)) {
                                object.$field = map.next_value()?;
                                continue;
                            })*
                            map.next_value::<IgnoredAny>()?;
                        }
                        Ok(object)
                    }
                }

                json.deserialize_map(Fields)
            }
        }
    };
}

/// Finds the name of a field that the key stands for.
fn name_of(key: &str, names: &[&'static str]) -> Option<&'static str> {
    let is_key = |name: &&&str| {
        // A field with the name of a Rust keyword.
        let name = name.strip_prefix("r#").unwrap_or(name);
        name.eq_ignore_ascii_case(key)
    };
    names.iter().find(is_key).copied()
}

/// Reads a key of an object without a copy of it, and passes it to the function.
struct Key<F>(F);

impl<'de, T, F: FnOnce(&str) -> T> DeserializeSeed<'de> for Key<F> {
    type Value = T;

    fn deserialize<D: Deserializer<'de>>(self, key: D) -> Result<T, D::Error> {
        key.deserialize_identifier(self)
    }
}

impl<T, F: FnOnce(&str) -> T> Visitor<'_> for Key<F> {
    type Value = T;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("a name")
    }

    fn visit_str<E: Error>(self, key: &str) -> Result<T, E> {
        Ok(self.0(key))
    }
}

/// Text that is not copied if it has no escapes.
#[derive(Default, Deserialize)]
pub struct Text<'a>(#[serde(borrow)] pub Cow<'a, str>);

/// Any JSON. Unlike elsewhere, `null` is a value.
#[derive(Default)]
pub struct Json(Option<Box<RawValue>>);

impl<'de> Deserialize<'de> for Json {
    fn deserialize<D: Deserializer<'de>>(json: D) -> Result<Self, D::Error> {
        Box::deserialize(json).map(|value| Self(Some(value)))
    }
}

/// Commands of one batch. Two bytes can ask for one of them, which then takes some hundred.
const MAX_COMMANDS: usize = 10_000;

/// Channels in all broadcasts of one request, for the same reason.
pub const MAX_CHANNELS: usize = 100_000;

/// Users about whom one request asks. Each takes a lock for a moment.
const MAX_IDS: usize = 10_000;

/// A list with up to `MAX` elements.
#[derive(Default)]
pub struct List<T, const MAX: usize>(pub Vec<T>);

impl<'de, T: Deserialize<'de>, const MAX: usize> Deserialize<'de> for List<T, MAX> {
    fn deserialize<D: Deserializer<'de>>(json: D) -> Result<Self, D::Error> {
        struct Elements<T, const MAX: usize>(PhantomData<T>);

        impl<'de, T: Deserialize<'de>, const MAX: usize> Visitor<'de> for Elements<T, MAX> {
            type Value = List<T, MAX>;

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                write!(formatter, "up to {MAX} elements")
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut list: A) -> Result<Self::Value, A::Error> {
                let mut elements = Vec::new();
                while let Some(element) = list.next_element()? {
                    if elements.len() == MAX {
                        return Err(A::Error::custom("too many elements"));
                    }
                    elements.push(element);
                }
                Ok(List(elements))
            }
        }

        json.deserialize_seq(Elements(PhantomData))
    }
}

object! {
    /// For `publish` and `broadcast`, which differ only in `channel` and `channels`. Centrifugo has
    /// `delta` too, which only allows it to send less.
    PublishRequest<'de> {
        channel: Option<Text<'de>>,
        channels: Option<List<Text<'de>, MAX_CHANNELS>>,
        data: Json,
        b64data: Option<String>,
        skip_history: Option<bool>,
        tags: Option<BTreeMap<String, String>>,
        idempotency_key: Option<String>,
        version: Option<u64>,
        version_epoch: Option<String>,
    }
}

/// A message that is ready for any channel. Copies of it share the data.
#[derive(Clone)]
pub struct Outgoing {
    pub publication: Publication,
    pub options: PublishOptions,
    pub is_json: bool,
}

impl TryFrom<PublishRequest<'_>> for Outgoing {
    type Error = ClientError;

    fn try_from(request: PublishRequest) -> Result<Self, ClientError> {
        let may_be_binary = request.b64data.is_some();
        let data = payload(request.data.0, request.b64data)?;
        let is_json = match may_be_binary {
            true => is_json(&data),
            false => !data.is_empty(),
        };
        Ok(Self {
            publication: Publication {
                data,
                tags: request.tags.unwrap_or_default(),
                ..Publication::default()
            },
            options: PublishOptions {
                idempotency_key: not_empty(request.idempotency_key),
                skip_history: request.skip_history.unwrap_or_default(),
                version: request.version.unwrap_or_default(),
                version_epoch: request.version_epoch.unwrap_or_default(),
            },
            is_json,
        })
    }
}

object! {
    /// For the methods that act on connections: `subscribe`, `unsubscribe`, `disconnect` and
    /// `refresh`. Each has some of the fields.
    ControlRequest {
        user: Option<String>,
        client: Option<String>,
        session: Option<String>,
        label_filter: Option<IgnoredAny>,
        all_users: Option<bool>,

        channel: Option<String>,
        info: Option<Box<RawValue>>,
        b64info: Option<String>,
        data: Option<Box<RawValue>>,
        b64data: Option<String>,
        expire_at: Option<i64>,
        recover_since: Option<Position>,
        r#override: Option<OverrideFields>,

        whitelist: Option<Vec<String>>,
        disconnect: Option<DisconnectFields>,

        expired: Option<bool>,
    }
}

impl ControlRequest {
    /// Takes the fields that choose the connections. Without those that do not exist here, the
    /// request would reach other connections than the backend wants.
    pub fn take_target(&mut self) -> Result<Target, ClientError> {
        let user = self.user.take().unwrap_or_default();
        let is_for_all = user.is_empty() && self.all_users == Some(true);
        if self.label_filter.is_some() || is_for_all {
            return Err(ClientError::NOT_AVAILABLE);
        }
        Ok(Target {
            user,
            client: not_empty(self.client.take()),
            session: not_empty(self.session.take()),
        })
    }
}

object! {
    DisconnectFields {
        code: Option<u32>,
        reason: Option<String>,
    }
}

object! {
    OverrideFields {
        presence: Option<BoolValue>,
        join_leave: Option<BoolValue>,
        force_push_join_leave: Option<BoolValue>,
        force_positioning: Option<BoolValue>,
        force_recovery: Option<BoolValue>,
        activity: Option<BoolValue>,
    }
}

object! {
    BoolValue {
        value: Option<bool>,
    }
}

impl From<OverrideFields> for Overrides {
    fn from(fields: OverrideFields) -> Self {
        let value = |field: Option<BoolValue>| field.map(|field| field.value.unwrap_or_default());
        Self {
            presence: value(fields.presence),
            join_leave: value(fields.join_leave),
            force_push_join_leave: value(fields.force_push_join_leave),
            force_positioning: value(fields.force_positioning),
            force_recovery: value(fields.force_recovery),
            activity: value(fields.activity),
        }
    }
}

object! {
    Position {
        offset: Option<u64>,
        epoch: Option<String>,
    }
}

impl From<Position> for StreamPosition {
    fn from(position: Position) -> Self {
        Self {
            offset: position.offset.unwrap_or_default(),
            epoch: position.epoch.unwrap_or_default(),
        }
    }
}

object! {
    /// For the methods that read or remove what is kept about a channel. Only `history` has more
    /// than the channel.
    ChannelRequest {
        channel: Option<String>,
        limit: Option<i32>,
        since: Option<Position>,
        reverse: Option<bool>,
    }
}

object! {
    ChannelsRequest {
        pattern: Option<String>,
    }
}

object! {
    StatusRequest {
        ids: Option<List<String, MAX_IDS>>,
    }
}

object! {
    StatusUpdateRequest {
        id: Option<String>,
        hidden: Option<bool>,
    }
}

object! {
    BatchRequest<'de> {
        commands: Option<List<Command<'de>, MAX_COMMANDS>>,
        parallel: Option<bool>,
    }
}

/// One call of a batch: an object with the name of the method and its request. `None` when it has no
/// known method.
pub struct Command<'a>(pub Option<(ApiMethod, Call<'a>)>);

impl Command<'_> {
    /// The number of channels that it publishes to at once.
    pub fn channels(&self) -> usize {
        match &self.0 {
            Some((_, Call::Broadcast(request))) => request
                .channels
                .as_ref()
                .map_or(0, |channels| channels.0.len()),
            _ => 0,
        }
    }
}

impl<'de> Deserialize<'de> for Command<'de> {
    fn deserialize<D: Deserializer<'de>>(json: D) -> Result<Self, D::Error> {
        struct Methods;

        impl<'de> Visitor<'de> for Methods {
            type Value = Command<'de>;

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("an object with one method")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let find = |key: &str| {
                    let mut methods = ApiMethod::ALL.into_iter();
                    methods.find(|method| method.name().eq_ignore_ascii_case(key))
                };
                let mut command = None;
                while let Some(method) = map.next_key_seed(Key(find))? {
                    let Some(method) = method else {
                        map.next_value::<IgnoredAny>()?;
                        continue;
                    };
                    let Some(call) = map.next_value_seed(method)? else {
                        continue;
                    };
                    if command.replace((method, call)).is_some() {
                        return Err(A::Error::custom("a command has more than one method"));
                    }
                }
                Ok(Command(command))
            }
        }

        json.deserialize_map(Methods)
    }
}

pub fn payload(
    json: Option<Box<RawValue>>,
    base64: Option<String>,
) -> Result<bytes::Bytes, ClientError> {
    access::payload(json, base64).map_err(|_| ClientError::BAD_REQUEST)
}

/// An empty text is like a missing one.
fn not_empty(text: Option<String>) -> Option<String> {
    text.filter(|text| !text.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn outgoing(json: &str) -> Outgoing {
        let request: PublishRequest = serde_json::from_str(json).unwrap();
        Outgoing::try_from(request).unwrap()
    }

    #[test]
    fn passes_on_the_options_of_a_publication() {
        let json = r#"{
            "data": {"a": 1}, "skip_history": true, "tags": {"t": "1"}, "idempotency_key": "k",
            "version": 18446744073709551615, "version_epoch": "e"
        }"#;
        let outgoing = outgoing(json);
        assert_eq!(outgoing.publication.data, r#"{"a": 1}"#);
        assert!(outgoing.publication.info.is_none());
        assert_eq!(outgoing.publication.tags["t"], "1");
        assert_eq!(outgoing.options.idempotency_key.as_deref(), Some("k"));
        assert!(outgoing.options.skip_history);
        assert_eq!(outgoing.options.version, u64::MAX);
        assert_eq!(outgoing.options.version_epoch, "e");
    }

    #[test]
    fn an_empty_idempotency_key_is_none() {
        for json in [r#"{"idempotency_key":""}"#, "{}"] {
            assert!(outgoing(json).options.idempotency_key.is_none(), "{json}");
        }
    }

    #[test]
    fn copies_share_the_data() {
        let first = outgoing(r#"{"data":"text"}"#);
        let second = first.clone();
        assert_eq!(
            first.publication.data.as_ptr(),
            second.publication.data.as_ptr()
        );
    }

    #[test]
    fn a_name_without_escapes_is_not_copied() {
        for (json, is_copied) in [(r#"{"channel":"a"}"#, false), (r#"{"channel":"\n"}"#, true)] {
            let request: PublishRequest = serde_json::from_str(json).unwrap();
            let is_owned = matches!(request.channel.unwrap().0, Cow::Owned(_));
            assert_eq!(is_owned, is_copied, "{json}");
        }
    }

    #[test]
    fn knows_what_is_json() {
        for (json, is_json) in [
            (r#"{"data":null}"#, true),
            (r#"{"b64data":"e30="}"#, true),
            (r#"{"b64data":"eA=="}"#, false),
            (r#"{"b64data":""}"#, false),
            ("{}", false),
        ] {
            assert_eq!(outgoing(json).is_json, is_json, "{json}");
        }
    }

    #[test]
    fn reads_a_request_for_the_history() {
        let json = br#"{"channel":"a","Limit":-1,"since":{"offset":3},"reverse":true}"#;
        let Some(Call::History(request)) = read(ApiMethod::History, json).unwrap() else {
            panic!("not a request for the history");
        };
        assert_eq!(request.channel.as_deref(), Some("a"));
        assert_eq!(request.limit, Some(-1));
        let since = StreamPosition::from(request.since.unwrap());
        assert_eq!((since.offset, since.epoch.as_str()), (3, ""));
        assert_eq!(request.reverse, Some(true));
    }
}
