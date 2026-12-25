//! Handles the commands of clients.

use std::rc::Rc;

use serde_json::value::RawValue;

use super::{
    Shard,
    connection::{Connection, Phase},
};
use crate::{
    codes::{ClientError, Disconnect},
    config::{DataFormat, Namespace},
    protocol::{
        ClientInfo, Command, ConnectRequest, ConnectResult, Empty, Encoding, PublishRequest, Reply,
        SubscribeRequest, SubscribeResult, UnsubscribeRequest,
    },
};

/// Channels to which one connection may subscribe.
const MAX_SUBSCRIPTIONS: usize = 128;

/// Of subscriptions and publications. The protocol has others, for features that this server
/// does not have.
const ORDINARY: i32 = 0;

impl Shard {
    /// Handles the commands in one message of a client.
    pub fn receive(&self, connection: &Rc<Connection>, message: &[u8]) -> Result<(), Disconnect> {
        for command in connection.encoding.commands(message) {
            let command = command.map_err(|_| Disconnect::BAD_REQUEST)?;
            self.handle(connection, command)?;
        }
        Ok(())
    }

    fn handle(&self, connection: &Rc<Connection>, command: Command) -> Result<(), Disconnect> {
        let has_request = command
            != Command {
                id: command.id,
                ..Command::default()
            };
        if !has_request && command.id == 0 {
            return receive_pong(connection);
        }
        if let Some(request) = command.connect {
            return self.connect(connection, command.id, &request);
        }
        if connection.phase.get() == Phase::New {
            return Err(Disconnect::BAD_REQUEST);
        }
        if command.send.is_some() {
            // Nobody receives these messages, and the protocol has no reply to them.
            return Ok(());
        }
        if command.id == 0 || !has_request {
            return Err(Disconnect::BAD_REQUEST);
        }
        let mut reply = Reply {
            id: command.id,
            ..Reply::default()
        };
        let result = if let Some(request) = command.subscribe {
            let result = self.subscribe(connection, &request);
            result.map(|result| reply.subscribe = Some(result))
        } else if let Some(request) = command.unsubscribe {
            self.unsubscribe(connection, &request);
            reply.unsubscribe = Some(Empty {});
            Ok(())
        } else if let Some(request) = command.publish {
            let result = self.publish(connection, request);
            result.map(|()| reply.publish = Some(Empty {}))
        } else {
            Err(ClientError::METHOD_NOT_FOUND)
        };
        reply.error = result.err().map(Into::into);
        connection.reply(&reply);
        Ok(())
    }

    fn connect(
        &self,
        connection: &Rc<Connection>,
        id: u32,
        request: &ConnectRequest,
    ) -> Result<(), Disconnect> {
        let is_allowed = request.token.is_empty() && self.node.config.allow_anonymous;
        if id == 0 || connection.phase.get() != Phase::New || !is_allowed {
            return Err(Disconnect::BAD_REQUEST);
        }
        let ping_interval = self.node.config.timeouts.ping_interval;
        connection.phase.set(Phase::Connected);
        self.set_timer(connection, ping_interval);
        let result = ConnectResult {
            client: connection.id.to_string(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            ping: ping_interval.as_secs() as u32,
            pong: true,
            ..ConnectResult::default()
        };
        connection.reply(&Reply {
            id,
            connect: Some(result),
            ..Reply::default()
        });
        Ok(())
    }

    fn subscribe(
        &self,
        connection: &Rc<Connection>,
        request: &SubscribeRequest,
    ) -> Result<SubscribeResult, ClientError> {
        let namespace = self.node.namespace(&request.channel)?;
        if request.kind != ORDINARY {
            return Err(ClientError::NOT_AVAILABLE);
        }
        if !(namespace.allow_subscribe_for_client && namespace.allow_subscribe_for_anonymous) {
            return Err(ClientError::PERMISSION_DENIED);
        }
        let mut subscriptions = connection.subscriptions.borrow_mut();
        if subscriptions
            .iter()
            .any(|subscription| *subscription.channel == *request.channel)
        {
            return Err(ClientError::ALREADY_SUBSCRIBED);
        }
        if subscriptions.len() == MAX_SUBSCRIPTIONS {
            return Err(ClientError::LIMIT_EXCEEDED);
        }
        subscriptions.push(self.add_subscriber(connection, &request.channel));
        Ok(SubscribeResult::default())
    }

    fn unsubscribe(&self, connection: &Rc<Connection>, request: &UnsubscribeRequest) {
        let mut subscriptions = connection.subscriptions.borrow_mut();
        let position = subscriptions
            .iter()
            .position(|subscription| *subscription.channel == *request.channel);
        if let Some(position) = position {
            let subscription = subscriptions.swap_remove(position);
            self.remove_subscriber(connection.encoding, &subscription);
        }
    }

    fn publish(
        &self,
        connection: &Rc<Connection>,
        request: PublishRequest,
    ) -> Result<(), ClientError> {
        let namespace = self.node.namespace(&request.channel)?;
        if request.kind != ORDINARY {
            return Err(ClientError::NOT_AVAILABLE);
        }
        if !(namespace.allow_publish_for_client && namespace.allow_publish_for_anonymous) {
            return Err(ClientError::PERMISSION_DENIED);
        }
        if !is_publishable(namespace, connection.encoding, &request.data) {
            return Err(ClientError::BAD_REQUEST);
        }
        let info = ClientInfo {
            client: connection.id.to_string(),
            ..ClientInfo::default()
        };
        self.node
            .publish(&request.channel, request.data, Some(info));
        Ok(())
    }
}

/// Whether the namespace accepts the payload. Subscribers with JSON are disconnected by one that is
/// not JSON, so most namespaces accept none.
fn is_publishable(namespace: &Namespace, encoding: Encoding, data: &[u8]) -> bool {
    match namespace.publication_data_format {
        DataFormat::Binary => true,
        // The decoder of JSON messages has already checked their payloads.
        DataFormat::Json if encoding == Encoding::Json => !data.is_empty(),
        DataFormat::Json => serde_json::from_slice::<&RawValue>(data).is_ok(),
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
