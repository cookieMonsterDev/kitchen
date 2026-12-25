//! Does what the backend asks for.

use std::{collections::BTreeMap, sync::Arc};

use serde::{Serialize, Serializer, ser::SerializeMap};
use serde_json::value::{RawValue, to_raw_value};

use super::{
    pattern,
    requests::{
        Call, ChannelRequest, ChannelsRequest, ControlRequest, Outgoing, PublishRequest,
        StatusRequest, StatusUpdateRequest, payload,
    },
};
use crate::{
    access::{self, Extension, Grant, Overrides, is_over},
    codes::{ClientError, Disconnect, Unsubscribe},
    config::{ApiKey, ApiMethod, Namespace},
    node::{Feed, Node, Order, Status},
    protocol::{
        Empty, ErrorReply, HistoryRequest, HistoryResult, PresenceResult, PresenceStatsResult,
        StreamPosition,
    },
};

/// A node, and the key with which the backend may use it.
#[derive(Clone, Copy)]
pub struct KeyedNode<'a> {
    pub node: &'a Arc<Node>,
    pub key: &'a Arc<ApiKey>,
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
    /// Returns the result as JSON.
    pub async fn call(
        self,
        method: ApiMethod,
        call: Call<'_>,
    ) -> Result<Box<RawValue>, ClientError> {
        if !self.key.allows_method(method) {
            return Err(ClientError::PERMISSION_DENIED);
        }
        match call {
            Call::Publish(request) => json(&self.publish(request).await?),
            Call::Broadcast(request) => json(&self.broadcast(request).await?),
            Call::Subscribe(request) => json(&self.subscribe(request).await?),
            Call::Unsubscribe(request) => json(&self.unsubscribe(request).await?),
            Call::Disconnect(request) => json(&self.disconnect(request).await?),
            Call::Refresh(request) => json(&self.refresh(request).await?),
            Call::Presence(request) => json(&self.presence(request).await?),
            Call::PresenceStats(request) => json(&self.presence_stats(request).await?),
            Call::History(request) => json(&self.history(request).await?),
            Call::HistoryRemove(request) => json(&self.remove_history(request).await?),
            Call::Channels(request) => json(&self.channels(request).await?),
            Call::Info => json(&self.info().await?),
            Call::Status(request) => json(&self.status(request).await?),
            Call::StatusUpdate(request) => json(&self.update_status(request).await?),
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
        self.send(&channel.0, request.try_into()?).await
    }

    async fn broadcast(
        &self,
        mut request: PublishRequest<'_>,
    ) -> Result<BroadcastResult, ClientError> {
        let channels = request.channels.take().unwrap_or_default().0;
        if channels.is_empty() {
            return Err(ClientError::BAD_REQUEST);
        }
        let outgoing = Outgoing::try_from(request)?;
        let mut responses = Vec::with_capacity(channels.len());
        for channel in &channels {
            let result = self.send(&channel.0, outgoing.clone()).await;
            responses.push(Answer {
                name: "result",
                result,
            });
        }
        Ok(BroadcastResult { responses })
    }

    async fn send(&self, channel: &str, outgoing: Outgoing) -> Result<PublishResult, ClientError> {
        let namespace = self.namespace(channel)?;
        if !namespace.accepts(|| outgoing.is_json) {
            return Err(ClientError::BAD_REQUEST);
        }
        self.node.admit().await;
        let Outgoing {
            publication,
            options,
            ..
        } = outgoing;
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
        let order = Order::Unsubscribe {
            channel,
            reason: Unsubscribe::SERVER,
        };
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
        let pattern = request.pattern.unwrap_or_default();
        let regex = match pattern.as_str() {
            "" => None,
            pattern => Some(pattern::compile(pattern).ok_or(ClientError::BAD_REQUEST)?),
        };
        let (node, key) = (Arc::clone(self.node), Arc::clone(self.key));
        let filter = move |channel: &str| {
            let is_wanted = regex.as_ref().is_none_or(|regex| regex.is_match(channel));
            is_wanted && allows_channel(&node, &key, channel)
        };
        let channels = self.node.channels(Arc::new(filter)).await?;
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
        let statuses = ids.into_iter().map(|id| {
            let status = self.node.statuses.current(&id);
            (id, status)
        });
        Ok(StatusResult {
            statuses: statuses.collect(),
        })
    }

    async fn update_status(&self, request: StatusUpdateRequest) -> Result<Empty, ClientError> {
        self.require_statuses()?;
        let id = request.id.filter(|id| !id.is_empty());
        let (Some(id), Some(is_hidden)) = (id, request.hidden) else {
            return Err(ClientError::BAD_REQUEST);
        };
        self.node.statuses.hide(&id, is_hidden);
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

/// Fails when a payload from the history or the presence is not JSON.
fn json<T: Serialize>(result: &T) -> Result<Box<RawValue>, ClientError> {
    to_raw_value(result).map_err(|_| ClientError::NOT_AVAILABLE)
}

/// The time at which something ends. Zero and less mean never.
fn end(expire_at: Option<i64>) -> Option<u64> {
    access::end(expire_at.and_then(|time| u64::try_from(time).ok()))
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;

    use super::*;
    use crate::protocol::{ClientInfo, Publication};

    fn history(data: &'static str) -> Result<Box<RawValue>, ClientError> {
        let publication = Publication {
            data: Bytes::from(data),
            info: Some(ClientInfo {
                user: "42".to_owned(),
                client: "c".to_owned(),
                ..ClientInfo::default()
            }),
            offset: 2,
            tags: BTreeMap::new(),
        };
        json(&HistoryResult {
            publications: vec![publication],
            epoch: "qFhv".to_owned(),
            offset: 4,
        })
    }

    #[test]
    fn writes_results_as_centrifugo_does() {
        let result = history(r#"{"text":"hello"}"#);
        let answer = Answer {
            name: "result",
            result,
        };
        assert_eq!(
            serde_json::to_string(&answer).unwrap(),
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

    /// Centrifugo answers the whole request with the status 500.
    #[test]
    fn a_payload_that_is_not_json_fails_only_its_own_call() {
        assert_eq!(history("x").err(), Some(ClientError::NOT_AVAILABLE));
    }
}
