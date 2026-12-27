//! Does what the backend asks for.

use std::{borrow::Cow, collections::BTreeMap, sync::Arc};

use futures_util::future::join_all;
use serde::{Serialize, Serializer, ser::SerializeMap};
use serde_json::value::{RawValue, to_raw_value};

use super::requests::{
    Call, ChannelRequest, ChannelsRequest, ControlRequest, Outgoing, PublishRequest, StatusRequest,
    StatusUpdateRequest, Text, payload,
};
use crate::{
    access::{self, Extension, Grant, Overrides, is_over},
    codes::{ClientError, Disconnect},
    config::{ApiKey, ApiMethod, Namespace},
    node::{Feed, Node, Order, PublishOptions, Status},
    protocol::{
        Empty, ErrorReply, HistoryRequest, HistoryResult, PresenceResult, PresenceStatsResult,
        Publication, StreamPosition,
    },
};

/// Bytes of a broadcast that are on the way to Redis at the same time, unless a single message has
/// more. One that takes too long ends the connection to Redis that all of the node share.
const BYTES_AT_ONCE: usize = 4 * 1024 * 1024;

/// A node, and the key with which the backend may use it.
#[derive(Clone, Copy)]
pub struct KeyedNode<'a> {
    pub node: &'a Arc<Node>,
    pub key: &'a Arc<ApiKey>,
    /// To how many channels a broadcast publishes at the same time, if the message is not large.
    pub channels_at_once: usize,
}

/// An object with either what a call returned, under `name`, or an error.
pub struct Answer<T> {
    pub name: &'static str,
    pub result: Result<T, ClientError>,
}

impl<T: Serialize> Serialize for Answer<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut object = serializer.serialize_map(Some(1))?;
        match &self.result {
            Ok(result) => object.serialize_entry(self.name, result)?,
            Err(error) => object.serialize_entry("error", &ErrorReply::from(error.clone()))?,
        }
        object.end()
    }
}

#[derive(Serialize)]
struct PublishResult {
    #[serde(skip_serializing_if = "Option::is_none")]
    offset: Option<u64>,
    #[serde(skip_serializing_if = "String::is_empty")]
    epoch: String,
}

#[derive(Serialize)]
struct BroadcastResult {
    /// In the order of the channels.
    responses: Vec<Answer<PublishResult>>,
}

#[derive(Serialize)]
struct ChannelsResult {
    channels: BTreeMap<String, ChannelInfo>,
}

#[derive(Serialize)]
struct ChannelInfo {
    num_clients: u32,
}

#[derive(Serialize)]
struct StatusResult {
    statuses: BTreeMap<String, Status>,
}

#[derive(Serialize)]
struct InfoResult {
    nodes: Vec<NodeResult>,
}

#[derive(Serialize)]
struct NodeResult {
    uid: String,
    name: String,
    version: &'static str,
    num_clients: u32,
    num_users: u32,
    num_subs: u32,
    num_channels: u32,
    uptime: u32,
}

impl KeyedNode<'_> {
    /// Returns the whole answer as JSON, with the result under `name`.
    pub async fn call(
        self,
        method: ApiMethod,
        name: &'static str,
        call: Call<'_>,
    ) -> Result<Box<RawValue>, ClientError> {
        if !self.key.allows_method(method) {
            return Err(ClientError::PERMISSION_DENIED);
        }
        match call {
            Call::Info => json(name, self.info().await?),
            Call::Publish(request) => json(name, self.publish(request).await?),
            Call::Broadcast(request) => json(name, self.broadcast(request).await?),
            Call::Subscribe(request) => json(name, self.subscribe(request).await?),
            Call::Unsubscribe(request) => json(name, self.unsubscribe(request).await?),
            Call::Disconnect(request) => json(name, self.disconnect(request).await?),
            Call::Refresh(request) => json(name, self.refresh(request).await?),
            Call::Presence(request) => json(name, self.presence(request).await?),
            Call::PresenceStats(request) => json(name, self.presence_stats(request).await?),
            Call::History(request) => json(name, self.history(request).await?),
            Call::HistoryRemove(request) => json(name, self.remove_history(request).await?),
            Call::Channels(request) => json(name, self.channels(request).await?),
            Call::Status(request) => json(name, self.status(request).await?),
            Call::StatusUpdate(request) => json(name, self.update_status(request).await?),
        }
    }

    /// The settings of a channel that the key allows.
    fn namespace(&self, channel: &str) -> Result<&Namespace, ClientError> {
        if !allows_channel(self.node, self.key, channel) {
            return Err(ClientError::PERMISSION_DENIED);
        }
        self.node.namespace(channel)
    }

    async fn publish(&self, mut request: PublishRequest<'_>) -> Result<PublishResult, ClientError> {
        let channel = request.channel.take().unwrap_or_default();
        let Outgoing {
            publication,
            options,
            is_json,
        } = request.try_into()?;
        self.node.admit().await;
        self.send(&channel.0, Cow::Owned(publication), &options, is_json)
            .await
    }

    async fn broadcast(
        &self,
        mut request: PublishRequest<'_>,
    ) -> Result<BroadcastResult, ClientError> {
        let channels = request.channels.take().unwrap_or_default().0;
        if channels.is_empty() {
            return Err(ClientError::BAD_REQUEST);
        }
        let Outgoing {
            publication,
            options,
            is_json,
        } = &request.try_into()?;
        let send = async |channel: &Text<'_>| Answer {
            name: "result",
            result: self
                .send(&channel.0, Cow::Borrowed(publication), options, *is_json)
                .await,
        };
        let mut responses = Vec::with_capacity(channels.len());
        for channels in channels.chunks(at_once(publication, self.channels_at_once)) {
            // Once for all of them, so that they begin in this order. A channel can be there twice.
            self.node.admit().await;
            responses.extend(join_all(channels.iter().map(&send)).await);
        }
        Ok(BroadcastResult { responses })
    }

    async fn send(
        &self,
        channel: &str,
        publication: Cow<'_, Publication>,
        options: &PublishOptions,
        is_json: bool,
    ) -> Result<PublishResult, ClientError> {
        let namespace = self.namespace(channel)?;
        if !namespace.accepts(|| is_json) {
            return Err(ClientError::BAD_REQUEST);
        }
        let published = self.node.publish(channel, namespace, publication, options);
        let position = published.await?;
        Ok(PublishResult {
            offset: Some(position.offset).filter(|offset| *offset > 0),
            epoch: position.epoch,
        })
    }

    async fn subscribe(&self, mut request: ControlRequest) -> Result<Empty, ClientError> {
        let channel = request.channel.take().unwrap_or_default();
        self.namespace(&channel)?;
        if self.node.feed(&channel) == Some(Feed::Status) {
            // Nothing here says whom the client is to watch.
            return Err(ClientError::NOT_AVAILABLE);
        }
        let target = request.take_target()?;
        let expire_at = end(request.expire_at);
        if is_over(expire_at) {
            return Err(ClientError::BAD_REQUEST);
        }
        let mut overrides = Overrides::from(request.r#override.unwrap_or_default());
        if request.recover_since.is_some() {
            // The backend decides, so it does not matter what clients may ask for.
            overrides.force_recovery.get_or_insert(true);
        }
        let grant = Grant {
            info: payload(request.info, request.b64info)?,
            data: payload(request.data, request.b64data)?,
            expire_at,
            ids: None,
            overrides,
        };
        let order = Order::Subscribe {
            channel,
            grant,
            since: request.recover_since.map(StreamPosition::from),
        };
        self.node.control(target, order).await?;
        Ok(Empty {})
    }

    async fn unsubscribe(&self, mut request: ControlRequest) -> Result<Empty, ClientError> {
        let channel = request.channel.take().unwrap_or_default();
        self.namespace(&channel)?;
        let order = Order::Unsubscribe { channel };
        self.node.control(request.take_target()?, order).await?;
        Ok(Empty {})
    }

    async fn disconnect(&self, mut request: ControlRequest) -> Result<Empty, ClientError> {
        self.require_every_namespace()?;
        let order = Order::Disconnect {
            reason: request
                .disconnect
                .take()
                .map_or(Some(Disconnect::FORCED), |fields| {
                    Disconnect::of_app(fields.code.unwrap_or_default(), fields.reason)
                })
                .ok_or(ClientError::BAD_REQUEST)?,
            except: request.whitelist.take().unwrap_or_default(),
        };
        self.node.control(request.take_target()?, order).await?;
        Ok(Empty {})
    }

    async fn refresh(&self, mut request: ControlRequest) -> Result<Empty, ClientError> {
        self.require_every_namespace()?;
        let expire_at = end(request.expire_at);
        let is_expired = request.expired == Some(true) || is_over(expire_at);
        let order = if is_expired {
            Order::Disconnect {
                reason: Disconnect::EXPIRED,
                except: Vec::new(),
            }
        } else {
            // As in Centrifugo, only an extension has new information.
            let info = request.info.take().filter(|_| expire_at.is_some());
            Order::Refresh(Extension {
                expire_at,
                info: info.map(|info| payload(Some(info), None)).transpose()?,
                ..Extension::default()
            })
        };
        self.node.control(request.take_target()?, order).await?;
        Ok(Empty {})
    }

    async fn presence(&self, request: ChannelRequest) -> Result<PresenceResult, ClientError> {
        self.node.presence(&self.present_channel(request)?).await
    }

    async fn presence_stats(
        &self,
        request: ChannelRequest,
    ) -> Result<PresenceStatsResult, ClientError> {
        let channel = self.present_channel(request)?;
        self.node.presence_stats(&channel).await
    }

    /// The channel of a request that needs presence.
    fn present_channel(&self, request: ChannelRequest) -> Result<String, ClientError> {
        let channel = request.channel.unwrap_or_default();
        match self.namespace(&channel)?.presence {
            true => Ok(channel),
            false => Err(ClientError::NOT_AVAILABLE),
        }
    }

    async fn history(&self, request: ChannelRequest) -> Result<HistoryResult, ClientError> {
        let request = HistoryRequest {
            channel: request.channel.unwrap_or_default(),
            // Every negative number asks for everything.
            limit: request.limit.unwrap_or_default().max(-1),
            since: request.since.map(StreamPosition::from),
            reverse: request.reverse.unwrap_or_default(),
        };
        let namespace = self.namespace_with_history(&request.channel)?;
        self.node.history(namespace, &request, usize::MAX).await
    }

    async fn remove_history(&self, request: ChannelRequest) -> Result<Empty, ClientError> {
        let channel = request.channel.unwrap_or_default();
        self.namespace_with_history(&channel)?;
        self.node.remove_history(&channel).await?;
        Ok(Empty {})
    }

    fn namespace_with_history(&self, channel: &str) -> Result<&Namespace, ClientError> {
        let namespace = self.namespace(channel)?;
        match namespace.has_history() {
            true => Ok(namespace),
            false => Err(ClientError::NOT_AVAILABLE),
        }
    }

    /// Lists the channels of the namespaces that the key allows.
    async fn channels(&self, request: ChannelsRequest) -> Result<ChannelsResult, ClientError> {
        let pattern = request.pattern.unwrap_or_default().try_into();
        let pattern = pattern.map_err(|_| ClientError::BAD_REQUEST)?;
        let mut channels = self.node.channels(pattern).await?;
        channels.retain(|channel, _| allows_channel(self.node, self.key, channel));
        let info = |(channel, num_clients)| (channel, ChannelInfo { num_clients });
        Ok(ChannelsResult {
            channels: channels.into_iter().map(info).collect(),
        })
    }

    async fn info(&self) -> Result<InfoResult, ClientError> {
        self.require_every_namespace()?;
        let nodes = self.node.info().await?;
        let nodes = nodes.into_iter().map(|node| NodeResult {
            uid: node.id.to_string(),
            name: node.name,
            version: env!("CARGO_PKG_VERSION"),
            num_clients: node.connections,
            num_users: node.users,
            num_subs: node.subscriptions,
            num_channels: node.channels,
            uptime: node.uptime_seconds,
        });
        Ok(InfoResult {
            nodes: nodes.collect(),
        })
    }

    /// The statuses of some users, also of those who are hidden from others.
    async fn status(&self, request: StatusRequest) -> Result<StatusResult, ClientError> {
        self.require_statuses()?;
        let ids = request.ids.unwrap_or_default().0;
        let users: Vec<_> = ids.iter().map(|id| Arc::from(id.as_str())).collect();
        let statuses = self.node.statuses(&users).await?;
        Ok(StatusResult {
            statuses: ids.into_iter().zip(statuses).collect(),
        })
    }

    async fn update_status(&self, request: StatusUpdateRequest) -> Result<Empty, ClientError> {
        self.require_statuses()?;
        let id = request.id.filter(|id| !id.is_empty());
        let (Some(id), Some(is_hidden)) = (id, request.hidden) else {
            return Err(ClientError::BAD_REQUEST);
        };
        self.node.hide(&id.into(), is_hidden).await?;
        Ok(Empty {})
    }

    fn require_statuses(&self) -> Result<(), ClientError> {
        self.require_every_namespace()?;
        match self.node.statuses.is_enabled() {
            true => Ok(()),
            false => Err(ClientError::NOT_AVAILABLE),
        }
    }

    /// Refuses a key that is limited to namespaces what reaches beyond them.
    fn require_every_namespace(&self) -> Result<(), ClientError> {
        match self.key.allows_every_namespace() {
            true => Ok(()),
            false => Err(ClientError::PERMISSION_DENIED),
        }
    }
}

/// The activity in a channel belongs to the namespace of that one, and statuses to none.
fn allows_channel(node: &Node, key: &ApiKey, channel: &str) -> bool {
    match node.feed(channel) {
        Some(Feed::Activity(source)) => key.allows_channel(source),
        Some(Feed::Status) => key.allows_every_namespace(),
        None => key.allows_channel(channel),
    }
}

/// To how many channels the message goes at the same time, which is at most `most`.
fn at_once(message: &Publication, most: usize) -> usize {
    let tags = message.tags.iter();
    let tag_bytes: usize = tags.map(|(name, value)| name.len() + value.len()).sum();
    (BYTES_AT_ONCE / (message.data.len() + tag_bytes).max(1)).clamp(1, most)
}

/// Fails when a payload from the history or the presence is not JSON.
fn json<T: Serialize>(name: &'static str, result: T) -> Result<Box<RawValue>, ClientError> {
    let result = Ok(result);
    to_raw_value(&Answer { name, result }).map_err(|_| ClientError::NOT_AVAILABLE)
}

/// The time at which something ends. Zero and less mean never.
fn end(expire_at: Option<i64>) -> Option<u64> {
    access::end(expire_at.and_then(|time| u64::try_from(time).ok()))
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;

    use super::*;
    use crate::protocol::ClientInfo;

    #[test]
    fn writes_results_as_centrifugo_does() {
        let publication = Publication {
            data: Bytes::from(r#"{"text":"hello"}"#),
            info: Some(ClientInfo {
                user: "42".to_owned(),
                client: "c".to_owned(),
                ..ClientInfo::default()
            }),
            offset: 2,
            tags: BTreeMap::new(),
        };
        let history = HistoryResult {
            publications: vec![publication],
            epoch: "qFhv".to_owned(),
            offset: 4,
        };
        assert_eq!(
            json("result", history).unwrap().get(),
            r#"{"result":{"publications":[{"data":{"text":"hello"},"info":{"user":"42","client":"c"},"offset":2}],"epoch":"qFhv","offset":4}}"#
        );
        let result = Ok(PublishResult {
            offset: Some(1),
            epoch: "e".to_owned(),
        });
        let answer = Answer {
            name: "publish",
            result,
        };
        assert_eq!(
            serde_json::to_string(&answer).unwrap(),
            r#"{"publish":{"offset":1,"epoch":"e"}}"#
        );
        let result: Result<(), _> = Err(ClientError::INTERNAL);
        let answer = Answer {
            name: "publish",
            result,
        };
        assert_eq!(
            serde_json::to_string(&answer).unwrap(),
            r#"{"error":{"code":100,"message":"internal server error","temporary":true}}"#
        );
    }

    #[test]
    fn a_large_message_goes_to_fewer_channels_at_once() {
        const MIB: usize = 1024 * 1024;
        for (data, tag, expected) in [
            (0, 0, 8),
            (MIB / 2, 0, 8),
            (MIB, 0, 4),
            (MIB, MIB, 2),
            (0, 3 * MIB, 1),
            (32 * MIB, 0, 1),
        ] {
            let message = Publication {
                data: Bytes::from(vec![b'1'; data]),
                tags: BTreeMap::from([(String::new(), "a".repeat(tag))]),
                ..Publication::default()
            };
            assert_eq!(at_once(&message, 8), expected, "{data} {tag}");
            assert_eq!(at_once(&message, 1), 1, "{data} {tag}");
        }
    }
}
