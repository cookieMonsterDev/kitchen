# sous-realtime glossary

The domain language of this app. Use these words in code, docs, and reviews. They are those of Centrifugo where it has one.

## Clients

**Connection**:
One open link between a client and a node, with an ID of its own. A client that comes back gets a new one.
_Avoid_: session, socket

**Client**:
The program at the other end of a connection, usually an SDK in a browser or an app.
_Avoid_: consumer, device

**User**:
The person or account that a connection belongs to, by the ID that the backend chose. One user can have many connections.
_Avoid_: account, member

**Backend**:
The app's own server. It decides what users may do, and publishes through the server API.
_Avoid_: application, origin

**Anonymous**:
A connection without a user.
_Avoid_: guest

**Stranger**:
A new connection that has neither become a WebSocket nor brought a request with an API key.
_Avoid_: unknown client

## Channels

**Channel**:
A name to which messages are published and to which connections subscribe. It exists while it is used.
_Avoid_: topic, room

**Namespace**:
The settings of all channels whose names start with the same prefix and a colon. Channels without a prefix are in the namespace `default`.
_Avoid_: group, channel type

**Subscription**:
The right and the wish of one connection to get the messages of one channel.
_Avoid_: membership, listener

**Publication**:
One message that was published to a channel.
_Avoid_: event, post

## Protocol

**Command**:
A request of a client, such as `subscribe`.
_Avoid_: call, action

**Reply**:
The answer to one command.
_Avoid_: response (that is one of HTTP)

**Push**:
A message to a client that answers no command, such as a publication.
_Avoid_: notification

**Encoding**:
How a connection writes its messages: JSON or Protobuf.
_Avoid_: format, codec

**Disconnect**:
The end of a connection by the server, with a code that tells the client whether to come back.
_Avoid_: kick

## Nodes

**Node**:
One running process of sous-realtime.
_Avoid_: instance, server (in documentation about several)

**Shard**:
A thread of a node with a part of its connections.
_Avoid_: worker (except in the setting for their number)

**Congested**:
Said of a node when messages arrive faster than one of its shards passes them on. It then holds back whoever brings more.
_Avoid_: overloaded, blocked (that is a client whose connection is full)

**Server API**:
The HTTP requests with which the backend controls a node, such as `publish`.
_Avoid_: HTTP API (clients can use HTTP too)

**API key**:
A credential of the backend for the server API.
_Avoid_: token, account
