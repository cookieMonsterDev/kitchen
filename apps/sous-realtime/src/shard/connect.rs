//! Lets clients connect, and refreshes their connections.

use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    rc::Rc,
    sync::Arc,
    time::Duration,
};

use tokio::time::timeout;

use super::{
    Shard,
    connection::{Connection, Identity, Link, Phase},
    tasks::{Renewer, expiry},
};
use crate::{
    access::{Admission, Credentials, Extension, Grant, is_over},
    auth::TokenError,
    codes::{ClientError, Disconnect, Refusal},
    config::personal_channel,
    protocol::{
        ConnectRequest, ConnectResult, Publication, RefreshResult, Reply, SubscribeEntry,
        SubscribeRequest,
    },
};

/// Time for a client to get its turn when many connect at once. SDKs give up after five seconds,
/// so a longer wait would be for clients that are gone. Refused ones come back later, each after
/// another time.
const TURN_TIMEOUT: Duration = Duration::from_secs(3);

/// While it exists, the orders of the backend also reach a connection of which nobody knows yet whose
/// it is. The backend can let a client in and take that back before its first answer is here.
struct Entering<'a> {
    shard: &'a Shard,
    place: usize,
}

impl<'a> Entering<'a> {
    fn new(shard: &'a Shard, place: usize) -> Self {
        shard.entering.borrow_mut().insert(place);
        Self { shard, place }
    }
}

impl Drop for Entering<'_> {
    fn drop(&mut self) {
        self.shard.entering.borrow_mut().remove(&self.place);
    }
}

impl Shard {
    pub async fn connect(
        &self,
        connection: &Rc<Connection>,
        id: u32,
        request: ConnectRequest,
    ) -> Result<(), Disconnect> {
        if connection.identity.get().is_some() {
            return Err(Disconnect::BAD_REQUEST);
        }
        let turn = timeout(TURN_TIMEOUT, self.node.connects.acquire()).await;
        let _turn = turn.map_err(|_| Disconnect::TOO_MANY_REQUESTS)?;
        let has_token = !request.token.is_empty();
        match self.admit(connection, request).await {
            Ok(result) => {
                connection.phase.set(Phase::Connected);
                self.set_timer(connection, self.node.config.timeouts.ping_interval);
                self.schedule_expiry(connection);
                connection.reply(&Reply {
                    id,
                    connect: Some(result),
                    ..Reply::default()
                });
                let channels = connection.channels();
                for channel in &channels {
                    self.open_subscription(connection, channel);
                }
                for channel in &channels {
                    self.announce(connection, channel).await;
                }
                Ok(())
            }
            Err(refusal) if has_token => connection.refuse(id, refusal.for_token()),
            Err(refusal) => connection.refuse(id, refusal),
        }
    }

    async fn admit(
        &self,
        connection: &Rc<Connection>,
        request: ConnectRequest,
    ) -> Result<ConnectResult, Refusal> {
        if !connection.headers.borrow().have_room_for(&request.headers) {
            return Err(Disconnect::BAD_REQUEST.into());
        }
        let admission = {
            let _entering = Entering::new(self, connection.place);
            self.permit_connection(connection, &request).await?
        };
        let expire_at = admission.credentials.expire_at;
        if is_over(expire_at) {
            return Err(ClientError::EXPIRED.into());
        }
        let renewer = Renewer::new(self.node.backend.refreshes(), !request.token.is_empty());
        let is_hidden = admission.credentials.is_hidden;
        self.identify(connection, admission.credentials, renewer)?;
        if let Some(reason) = self.is_to_go(connection) {
            return Err(reason.into());
        }
        let expiry = expiry(expire_at, renewer);
        self.node
            .backend
            .keep_after_connect(&mut connection.headers.borrow_mut(), &request);
        let mut subscriptions = admission.subscriptions;
        if let Some(namespace) = &self.node.config.personal_namespace
            && let Some(channel) = personal_channel(namespace, connection.user_name())
            // The name of the user can make that of the channel too long, for example.
            && self.node.namespace(&channel).is_ok()
        {
            subscriptions.push((channel, Grant::default()));
        }
        let subs = self.subscribe_all(connection, request.subs, subscriptions);
        let subs = subs.await?;
        // Only now it is sure that the client gets in.
        if let Some(user) = connection.user() {
            let entered = self.node.enter_status(&user.name, connection.id, is_hidden);
            entered.await?;
        }
        let mut result = ConnectResult {
            client: connection.id.to_string(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            expires: expiry.expires,
            ttl: expiry.ttl,
            data: admission.data,
            subs,
            ping: self.node.config.timeouts.ping_interval.as_secs() as u32,
            pong: true,
            ..ConnectResult::default()
        };
        if let Link::Stream(stream) = &connection.link {
            result.session = stream.session(self.index, connection.place).to_string();
            result.node = self.node.id.to_string();
        }
        Ok(result)
    }

    async fn permit_connection(
        &self,
        connection: &Connection,
        request: &ConnectRequest,
    ) -> Result<Admission, Refusal> {
        if !request.token.is_empty() {
            let admission = self.node.auth.admission(&request.token).await;
            let mut admission = admission.map_err(|error| match error {
                TokenError::Expired => ClientError::TOKEN_EXPIRED.into(),
                TokenError::Invalid => Disconnect::INVALID_TOKEN.into(),
                TokenError::Unavailable => Refusal::from(ClientError::INTERNAL),
            })?;
            // The token may be from before the user was hidden, so it does not show them again.
            admission.credentials.is_hidden.take_if(|hidden| !*hidden);
            return Ok(admission);
        }
        if self.node.backend.admits() {
            let backend = &self.node.backend;
            return backend.connect(connection.caller(), request).await;
        }
        if self.node.config.allow_anonymous {
            return Ok(Admission::default());
        }
        Err(Disconnect::BAD_REQUEST.into())
    }

    fn identify(
        &self,
        connection: &Connection,
        credentials: Credentials,
        renewer: Renewer,
    ) -> Result<(), Disconnect> {
        let name = &credentials.user;
        let user = if name.is_empty() {
            None
        } else {
            let limit = self.node.config.limits.user_connections;
            let user = self.node.users.enter(name, limit);
            let user = user.ok_or(Disconnect::CONNECTION_LIMIT)?;
            let mut users = self.users.borrow_mut();
            let connections = users.entry(Arc::clone(&user.name)).or_default();
            connections.push(connection.place);
            Some(user)
        };
        let identity = Identity {
            user,
            info: RefCell::new(credentials.info),
            meta: RefCell::new(credentials.meta),
            expire_at: Cell::new(credentials.expire_at),
            renewer: Cell::new(renewer),
        };
        let _ = connection.identity.set(Box::new(identity));
        Ok(())
    }

    /// Ends what [`Self::identify`] started.
    pub fn forget_user(&self, connection: &Connection) {
        let Some(user) = connection.user() else {
            return;
        };
        // Until then the client was not let in, so it has no status.
        if connection.phase.get() != Phase::New {
            self.node.statuses.leave(&user.name, connection.id);
        }
        self.node.users.leave(user);
        let mut users = self.users.borrow_mut();
        if let Some(connections) = users.get_mut(&user.name) {
            connections.retain(|place| *place != connection.place);
            if connections.is_empty() {
                users.remove(&user.name);
            }
        }
    }

    /// Subscribes a client to channels that the server has chosen. `positions` says where the
    /// client was in them.
    async fn subscribe_all(
        &self,
        connection: &Rc<Connection>,
        mut positions: BTreeMap<String, SubscribeRequest>,
        channels: Vec<(String, Grant)>,
    ) -> Result<Vec<SubscribeEntry>, Refusal> {
        // All results are in one reply.
        let mut max_bytes = self.node.config.limits.waiting_bytes.get();
        let mut results = Vec::new();
        for (channel, grant) in channels {
            if connection.is_subscribed(&channel) {
                continue;
            }
            let request = SubscribeRequest {
                channel: channel.clone(),
                ..positions.remove(&channel).unwrap_or_default()
            };
            let result = self.start_subscription(connection, &request, grant, true, max_bytes);
            let result = result.await?;
            let sizes = result.publications.iter().map(Publication::size);
            max_bytes = max_bytes.saturating_sub(sizes.sum());
            results.push(SubscribeEntry { channel, result });
        }
        Ok(results)
    }

    pub async fn refresh(
        &self,
        connection: &Connection,
        token: &str,
    ) -> Result<RefreshResult, Refusal> {
        if token.is_empty() {
            return Err(Disconnect::BAD_REQUEST.into());
        }
        let admission = self.node.auth.admission(token).await;
        let credentials = admission.map_err(|error| match error {
            TokenError::Expired => Disconnect::EXPIRED.into(),
            TokenError::Invalid => Disconnect::INVALID_TOKEN.into(),
            TokenError::Unavailable => Refusal::from(ClientError::INTERNAL),
        });
        let credentials = credentials?.credentials;
        if credentials.user != connection.user_name() {
            return Err(Disconnect::INVALID_TOKEN.into());
        }
        let expire_at = credentials.expire_at;
        if is_over(expire_at) {
            return Err(Disconnect::EXPIRED.into());
        }
        let extension = Extension {
            expire_at,
            info: Some(credentials.info),
            meta: None,
            is_hidden: credentials.is_hidden,
        };
        let renewer = Renewer::new(self.node.backend.refreshes(), true);
        if let Some(identity) = connection.identity.get() {
            identity.renewer.set(renewer);
        }
        self.extend_connection(connection, extension).await?;
        let expiry = expiry(expire_at, renewer);
        Ok(RefreshResult {
            expires: expiry.expires,
            ttl: expiry.ttl,
        })
    }

    /// Gives a connection new credentials. It fails, and changes nothing, when the user cannot be
    /// hidden or shown now.
    pub async fn extend_connection(
        &self,
        connection: &Connection,
        extension: Extension,
    ) -> Result<(), ClientError> {
        let Some(identity) = connection.identity.get() else {
            return Ok(());
        };
        if let Some(is_hidden) = extension.is_hidden
            && let Some(user) = &identity.user
        {
            self.node.hide(&user.name, is_hidden).await?;
        }
        identity.expire_at.set(extension.expire_at);
        if let Some(meta) = extension.meta {
            identity.meta.replace(meta);
        }
        if let Some(info) = extension.info
            && identity.info.replace(info.clone()) != info
        {
            for channel in connection.channels() {
                // When Redis fails, it gets everything again later.
                let _ = self.update_presence(connection, &channel).await;
            }
        }
        self.schedule_expiry(connection);
        Ok(())
    }
}
