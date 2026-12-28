//! Handles the commands of clients.

use std::{borrow::Cow, pin::Pin, rc::Rc, sync::Arc};

use super::{
    Shard,
    connection::{Connection, Phase},
};
use crate::{
    backend::PublishGrant,
    codes::{ClientError, Disconnect, Refusal, Unsubscribe},
    config::Access,
    node::Control,
    protocol::{
        self, ChannelRequest, Command, Empty, Encoding, HistoryRequest, HistoryResult,
        PresenceResult, PresenceStatsResult, Publication, PublishRequest, Reply, RpcRequest,
        RpcResult,
    },
    rate::Verdict,
};

/// Work for one connection. Until it ends, no other command of the client is handled.
pub type Job = Pin<Box<dyn Future<Output = Result<(), Disconnect>>>>;

/// What the server does to a connection by itself.
pub enum Task {
    Control(Arc<Control>),
    /// Lets the client begin anew in a channel, because it has missed something there.
    Resynchronize(Arc<str>),
    /// Ends or refreshes what has expired.
    CheckExpiry,
}

/// Of subscriptions and publications. The protocol has others, for features that this server
/// does not have.
pub const ORDINARY: i32 = 0;

impl Shard {
    /// Counts something that a client sent. Returns whether that is still allowed.
    pub fn count_command(&self, connection: &Connection) -> Result<bool, Disconnect> {
        let limits = &self.node.config.limits;
        let now = self.node.nanos();
        let mut verdict = connection.commands.count(now, limits.commands_per_second);
        if let Some(user) = connection.user() {
            let of_user = user.commands.count(now, limits.user_commands_per_second);
            verdict = verdict.max(of_user);
        }
        match verdict {
            Verdict::Allowed => Ok(true),
            Verdict::TooFast => Ok(false),
            Verdict::Relentless => Err(Disconnect::TOO_MANY_REQUESTS),
        }
    }

    /// Starts to handle a command. There is no job when nothing is left to do.
    pub fn handle(
        self: &Rc<Self>,
        connection: &Rc<Connection>,
        command: Command,
    ) -> Result<Option<Job>, Disconnect> {
        let is_allowed = self.count_command(connection)?;
        if command == Command::default() {
            return receive_pong(connection).map(|()| None);
        }
        let id = command.id;
        let is_connect = command.connect.is_some();
        if command.send.is_some() {
            return Err(Disconnect::NOT_AVAILABLE);
        }
        // With several requests, one could pass the checks for another.
        if id == 0
            || command.count_requests() != 1
            || is_connect != (connection.phase.get() == Phase::New)
        {
            return Err(Disconnect::BAD_REQUEST);
        }
        // An SDK connects again when it cannot unsubscribe, which would cost more.
        if !is_allowed && command.unsubscribe.is_none() {
            connection.fail(id, ClientError::TOO_MANY_REQUESTS);
            return Ok(None);
        }
        Ok(Some(self.start(connection, id, command)?))
    }

    fn start(
        self: &Rc<Self>,
        connection: &Rc<Connection>,
        id: u32,
        command: Command,
    ) -> Result<Job, Disconnect> {
        let shard = Rc::clone(self);
        let connection = Rc::clone(connection);
        let count = |method| connection.stats.commands.add(method);
        Ok(if let Some(request) = command.publish {
            count("publish");
            needs_channel(&request.channel)?;
            answer(Rc::clone(&connection), id, set_publish, async move {
                shard.publish(&connection, request).await
            })
        } else if let Some(request) = command.connect {
            count("connect");
            Box::pin(async move { shard.connect(&connection, id, request).await })
        } else if let Some(request) = command.subscribe {
            count("subscribe");
            needs_channel(&request.channel)?;
            Box::pin(async move { shard.subscribe(&connection, id, request).await })
        } else if let Some(request) = command.unsubscribe {
            count("unsubscribe");
            needs_channel(&request.channel)?;
            answer(Rc::clone(&connection), id, set_unsubscribe, async move {
                shard.unsubscribe(&connection, &request).await
            })
        } else if let Some(request) = command.presence {
            count("presence");
            needs_channel(&request.channel)?;
            let set = |reply: &mut Reply, result| reply.presence = Some(result);
            answer(Rc::clone(&connection), id, set, async move {
                shard.presence(&connection, &request.channel).await
            })
        } else if let Some(request) = command.presence_stats {
            count("presence_stats");
            needs_channel(&request.channel)?;
            let set = |reply: &mut Reply, result| reply.presence_stats = Some(result);
            answer(Rc::clone(&connection), id, set, async move {
                shard.presence_stats(&connection, &request.channel).await
            })
        } else if let Some(request) = command.history {
            count("history");
            needs_channel(&request.channel)?;
            let set = |reply: &mut Reply, result| reply.history = Some(result);
            answer(Rc::clone(&connection), id, set, async move {
                shard.history(&connection, request).await
            })
        } else if let Some(request) = command.rpc {
            count("rpc");
            let set = |reply: &mut Reply, result| reply.rpc = Some(result);
            answer(Rc::clone(&connection), id, set, async move {
                shard.rpc(&connection, &request).await
            })
        } else if let Some(request) = command.refresh {
            count("refresh");
            let set = |reply: &mut Reply, result| reply.refresh = Some(result);
            answer(Rc::clone(&connection), id, set, async move {
                shard.refresh(&connection, &request.token).await
            })
        } else if let Some(request) = command.sub_refresh {
            count("sub_refresh");
            needs_channel(&request.channel)?;
            let set = |reply: &mut Reply, result| reply.sub_refresh = Some(result);
            answer(Rc::clone(&connection), id, set, async move {
                shard.refresh_subscription(&connection, &request).await
            })
        } else {
            return Err(Disconnect::BAD_REQUEST);
        })
    }

    async fn publish(
        &self,
        connection: &Connection,
        request: PublishRequest,
    ) -> Result<(), Refusal> {
        let namespace = self.node.namespace(&request.channel)?;
        if request.kind != ORDINARY {
            return Err(ClientError::PERMISSION_DENIED.into());
        }
        if !namespace.accepts(|| is_json(connection.wire.encoding(), &request.data)) {
            return Err(ClientError::BAD_REQUEST.into());
        }
        let grant = if namespace.publish == Access::Backend {
            let caller = connection.caller();
            self.node.backend.publish(&caller, &request).await?
        } else if connection.may(&request.channel, namespace.publish) {
            PublishGrant::default()
        } else {
            return Err(ClientError::PERMISSION_DENIED.into());
        };
        if let Some(data) = &grant.data
            && !namespace.accepts(|| is_json(Encoding::Protobuf, data))
        {
            return Err(ClientError::INTERNAL.into());
        }
        let publication = Publication {
            data: grant.data.unwrap_or(request.data),
            info: Some(connection.info(connection.channel_info(&request.channel))),
            tags: grant.tags,
            ..Publication::default()
        };
        let publication = Cow::Owned(publication);
        let published = self
            .node
            .publish(&request.channel, namespace, publication, &grant.options);
        published.await?;
        Ok(())
    }

    async fn unsubscribe(
        &self,
        connection: &Connection,
        request: &ChannelRequest,
    ) -> Result<Empty, Refusal> {
        self.end_subscription(connection, &request.channel).await;
        self.end_bound_feed(connection, &request.channel, &Unsubscribe::SERVER)
            .await;
        Ok(Empty {})
    }

    async fn presence(
        &self,
        connection: &Connection,
        channel: &str,
    ) -> Result<PresenceResult, Refusal> {
        self.check_presence(connection, channel)?;
        Ok(self.node.presence(channel).await?)
    }

    async fn presence_stats(
        &self,
        connection: &Connection,
        channel: &str,
    ) -> Result<PresenceStatsResult, Refusal> {
        self.check_presence(connection, channel)?;
        Ok(self.node.presence_stats(channel).await?)
    }

    fn check_presence(&self, connection: &Connection, channel: &str) -> Result<(), ClientError> {
        let namespace = self.node.namespace(channel)?;
        if !namespace.presence {
            return Err(ClientError::NOT_AVAILABLE);
        }
        if !connection.may(channel, namespace.read_presence) {
            return Err(ClientError::PERMISSION_DENIED);
        }
        Ok(())
    }

    async fn history(
        &self,
        connection: &Connection,
        mut request: HistoryRequest,
    ) -> Result<HistoryResult, Refusal> {
        let namespace = self.node.namespace(&request.channel)?;
        if !namespace.has_history() {
            return Err(ClientError::NOT_AVAILABLE.into());
        }
        if !connection.may(&request.channel, namespace.read_history) {
            return Err(ClientError::PERMISSION_DENIED.into());
        }
        let max = i32::try_from(namespace.max_history_page).unwrap_or(i32::MAX);
        if request.limit < 0 || request.limit > max {
            request.limit = max;
        }
        let max_bytes = self.node.config.limits.waiting_bytes.get();
        Ok(self.node.history(namespace, &request, max_bytes).await?)
    }

    async fn rpc(
        &self,
        connection: &Connection,
        request: &RpcRequest,
    ) -> Result<RpcResult, Refusal> {
        let data = match self.call_own_method(connection, request) {
            Some(result) => result?,
            None => self.node.backend.rpc(&connection.caller(), request).await?,
        };
        Ok(RpcResult { data })
    }
}

impl Connection {
    /// Whether the client may do what the namespace of the channel leaves to these clients.
    pub fn may(&self, channel: &str, access: Access) -> bool {
        access.allows(self.user().is_some(), || self.is_subscribed(channel))
    }

    /// Tells the client why a command failed. A disconnect is left to the caller.
    pub fn refuse(&self, id: u32, refusal: Refusal) -> Result<(), Disconnect> {
        match refusal {
            Refusal::Error(error) => {
                self.fail(id, error);
                Ok(())
            }
            Refusal::Disconnect(disconnect) => Err(disconnect),
        }
    }

    pub fn fail(&self, id: u32, error: ClientError) {
        self.stats.errors.add(error.code);
        self.reply(&Reply {
            id,
            error: Some(error.into()),
            ..Reply::default()
        });
    }
}

/// Sends a reply when `result` is there, for which `set` says where it belongs.
fn answer<T: 'static>(
    connection: Rc<Connection>,
    id: u32,
    set: fn(&mut Reply, T),
    result: impl Future<Output = Result<T, Refusal>> + 'static,
) -> Job {
    Box::pin(async move {
        match result.await {
            Ok(result) => {
                let mut reply = Reply {
                    id,
                    ..Reply::default()
                };
                set(&mut reply, result);
                connection.reply(&reply);
                Ok(())
            }
            Err(refusal) => connection.refuse(id, refusal),
        }
    })
}

fn set_publish(reply: &mut Reply, (): ()) {
    reply.publish = Some(Empty {});
}

fn set_unsubscribe(reply: &mut Reply, result: Empty) {
    reply.unsubscribe = Some(result);
}

fn needs_channel(channel: &str) -> Result<(), Disconnect> {
    if channel.is_empty() {
        return Err(Disconnect::BAD_REQUEST);
    }
    Ok(())
}

fn is_json(encoding: Encoding, data: &[u8]) -> bool {
    match encoding {
        // The decoder has already checked the payloads.
        Encoding::Json => !data.is_empty(),
        Encoding::Protobuf => protocol::is_json(data),
    }
}

/// The answer to a ping is a command without anything in it. A late one means nothing any more.
fn receive_pong(connection: &Connection) -> Result<(), Disconnect> {
    match connection.phase.get() {
        Phase::New => return Err(Disconnect::BAD_REQUEST),
        Phase::AwaitingPong => connection.phase.set(Phase::Answered),
        Phase::Connected | Phase::Answered => {}
    }
    Ok(())
}
