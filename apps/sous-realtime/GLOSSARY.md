# sous-realtime glossary

The domain language of this app. Use these words in code, docs, and reviews. What the client SDKs name too has the same name here.

## Clients

**Connection**:
One open link between a client and a node, with an ID of its own. A client that comes back gets a new one.
_Avoid_: socket

**Client**:
The program at the other end of a connection, usually an SDK in a browser or an app.
_Avoid_: consumer, device

**User**:
Who or what a connection belongs to, by an ID that the backend chose: a person, a device, a service. One user can have many connections, and an app need not have any users.
_Avoid_: account, member

**Backend**:
The app's own server. It decides what users may do, and publishes through the server API.
_Avoid_: application, origin

**Anonymous**:
A connection without a user. In some apps that is every connection.
_Avoid_: guest

**Stranger**:
An HTTP connection that has not shown yet, or not lately, that it belongs to a client or to the backend.
_Avoid_: unknown client

**Identity**:
Who is behind a connection: the user, and what is known about them. It is there once `connect` was accepted.
_Avoid_: session

**Token**:
A JWT with which a client connects or subscribes. The backend or an identity provider signs it.
_Avoid_: API key

**Session**:
What tells the server which connection a request belongs to, when a client sends with requests of their own.
_Avoid_: using it for a connection

**Expiry**:
The end of the time for which a connection or a subscription is allowed. The client or the backend can renew it before that.
_Avoid_: timeout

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

**History**:
The last publications of a channel, limited by number and age.
_Avoid_: log, archive

**Offset**:
The number of a publication in the history of its channel. Each is one more than the last.
_Avoid_: ID, sequence

**Epoch**:
A name for one run of offsets. A channel gets a new one when its history was lost.
_Avoid_: generation, version

**Position**:
An offset with its epoch: how far a client, or a channel, is.
_Avoid_: cursor

**Recovery**:
Giving a client that comes back the publications after its position.
_Avoid_: replay, resume

**Idle channel**:
A channel without subscribers and messages, of which the node remembers only the position.
_Avoid_: empty channel, unused channel

**Presence**:
Who is subscribed to a channel.
_Avoid_: roster

**Personal channel**:
A channel for one user, to which the server subscribes all connections of that user.
_Avoid_: private channel

## Activity and status

**Activity**:
What somebody is doing in a channel right now. It ends by itself when nobody renews it, and is never stored.
_Avoid_: event, indicator

**Kind**:
A sort of activity, with a name and settings that the app chose, such as `typing`.
_Avoid_: type

**Actor**:
Who has an activity: a user with all their connections, or one anonymous connection.
_Avoid_: author

**Status**:
Whether and how a user is there, combined from all their connections. The app names the statuses, except `offline`.
_Avoid_: presence (that is about one channel), state

**Hidden**:
Said of a user whom others see as offline, whatever the truth is.
_Avoid_: invisible

**Feed**:
A channel whose messages come from the server itself: the activity of another channel, or statuses.
_Avoid_: system channel

**Follow**:
To subscribe to the feed with the activity of a channel.
_Avoid_: observe

**Watch**:
To subscribe to the statuses of some users.
_Avoid_: follow (that is for activity)

## Webhooks

**Webhook**:
An HTTP request that tells the backend what has happened. Unlike a question, it decides nothing.
_Avoid_: callback, notification

**Event**:
What a webhook says about one channel or user: that it is there now, or is not any more.
_Avoid_: using it for a publication

**Occupied**:
Said of a channel that has subscribers on any node. The opposite is empty.
_Avoid_: active, open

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

**Transport**:
How a client is connected: WebSocket, HTTP streaming or SSE.
_Avoid_: protocol

**Stream**:
A connection over HTTP streaming or SSE, whose output is the body of a response.
_Avoid_: using it for the history of a channel in the documentation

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

**Redis**:
The server through which several nodes share what they know. It can also be Valkey.
_Avoid_: broker, store

**Interruption**:
The time in which a node is not connected to Redis.
_Avoid_: outage, disconnect (that is about a client)

**Redis session**:
The time between two interruptions, in which a node has one ID for the others.
_Avoid_: session alone (that is about a client), except in the code that talks to Redis

**Topic**:
What a node listens to in Redis, such as the messages of one channel.
_Avoid_: channel (as Redis calls it)

**Congested**:
Said of a node when messages arrive faster than one of its shards passes them on. It then holds back whoever brings more.
_Avoid_: overloaded, blocked (that is a client whose connection is full)

**Server API**:
The HTTP requests with which the backend controls a node, such as `publish`.
_Avoid_: HTTP API (clients can use HTTP too)

**Order**:
What the backend wants to be done to the connections of a user through the server API, such as to disconnect them. It is for all nodes, because any of them can have such connections.
_Avoid_: command (that is one of a client), instruction

**Question**:
An HTTP request to the backend about what a client may do.
_Avoid_: webhook, callback

**Grant**:
What a client gets with the permission for something, such as its info in a channel.
_Avoid_: capability

**API key**:
A credential of the backend for the server API.
_Avoid_: token, account
