"""The official Python client SDK, over WebSocket with JSON and with Protobuf."""

import json
from datetime import UTC, datetime, timedelta

import centrifuge
from cent import Disconnect, token

import support

KEY = token.Key.hmac(support.TOKEN_SECRET)


def connection_token(user, lifetime_seconds=60, **claims):
    return token.connection(KEY, token.ConnectionClaims(user=user, expires_at=_from_now(lifetime_seconds), **claims))


def subscription_token(user, channel, lifetime_seconds=60, **claims):
    expires_at = _from_now(lifetime_seconds)
    return token.subscription(KEY, token.SubscriptionClaims(user=user, channel=channel, expires_at=expires_at, **claims))


def _from_now(seconds):
    return datetime.now(UTC) + timedelta(seconds=seconds)


class JsonClientTest(support.SdkTest):
    USE_PROTOBUF = False

    def payload(self, value):
        """The value as clients with this encoding take and give it."""
        return json.dumps(value, separators=(",", ":")).encode() if self.USE_PROTOBUF else value

    async def connected_as(self, user, server="main", **claims):
        return await self.connected(server, token=connection_token(user, **claims), use_protobuf=self.USE_PROTOBUF)

    async def test_connect_without_a_token(self):
        client = await self.connected(use_protobuf=self.USE_PROTOBUF)
        self.assertRegex(client.id, "^[0-9a-f-]{36}$")

    async def test_connect_with_a_wrong_token(self):
        wrong = token.Key.hmac("another secret of at least 32 bytes")
        claims = token.ConnectionClaims(user="user", expires_at=token.NEVER)
        client = self.new_client("strict", token=token.connection(wrong, claims), use_protobuf=self.USE_PROTOBUF)
        await client.connect()
        self.assertEqual(await client.events.next_code("disconnected"), "3500 invalid token")

    async def test_the_sdk_replaces_an_expired_token(self):
        async def get_token():
            return connection_token("user")

        await self.connected(
            "strict",
            token=connection_token("user", lifetime_seconds=-60),
            get_token=get_token,
            use_protobuf=self.USE_PROTOBUF,
        )

    async def test_messages_go_both_ways(self):
        client = await self.connected_as("ann", info={"name": "Ann"})
        channel = support.channel_in("members")
        subscription = await self.subscribed(client, channel)

        await subscription.publish(self.payload({"text": "from the client"}))
        publication = await subscription.events.next("publication")
        self.assertEqual(publication.data, self.payload({"text": "from the client"}))
        self.assertEqual(publication.offset, 1)
        self.assertEqual((publication.info.client, publication.info.user), (client.id, "ann"))
        self.assertEqual(publication.info.conn_info, self.payload({"name": "Ann"}))

        await self.api().publish(channel=channel, data="from the API", tags={"kind": "news"})
        publication = await subscription.events.next("publication")
        self.assertEqual(publication.data, self.payload("from the API"))
        self.assertEqual(publication.tags, {"kind": "news"})

        history = await subscription.history(limit=10)
        self.assertEqual([publication.offset for publication in history.publications], [1, 2])
        newest = await subscription.history(limit=1, reverse=True)
        self.assertEqual(newest.publications[0].data, self.payload("from the API"))

    async def test_presence_joins_and_leaves(self):
        ann, bob = await self.connected_as("ann"), await self.connected_as("bob")
        channel = support.channel_in("presence")
        subscription = await self.subscribed(ann, channel)
        self.assertEqual((await subscription.events.next("join")).client, ann.id)
        other = await self.subscribed(bob, channel)
        self.assertEqual((await subscription.events.next("join")).client, bob.id)
        self.assertEqual(set((await subscription.presence()).clients), {ann.id, bob.id})
        stats = await subscription.presence_stats()
        self.assertEqual((stats.num_clients, stats.num_users), (2, 2))
        await other.unsubscribe()
        self.assertEqual((await subscription.events.next("leave")).client, bob.id)

    async def test_calls_reach_the_backend(self):
        client = await self.connected_as("user")
        question = {"backend": {"answer": {"result": {"data": {"sum": 3}}}}}
        self.assertEqual((await client.rpc("add", self.payload(question))).data, self.payload({"sum": 3}))

    async def test_errors_reach_the_application(self):
        client = await self.connected_as("user")
        with self.assertRaises(centrifuge.ReplyError) as caught:
            await client.publish(support.channel_in("nowhere"), self.payload(1))
        self.assertEqual((caught.exception.code, caught.exception.message), (102, "unknown channel"))
        subscription = self.new_subscription(client, support.channel_in("closed"))
        await subscription.subscribe()
        self.assertEqual(await subscription.events.next_code("unsubscribed"), "103 permission denied")

    async def test_subscribe_with_a_token(self):
        client = await self.connected_as("user")
        channel = support.channel_in("closed")
        subscription = await self.subscribed(
            client, channel, token=subscription_token("user", channel, data={"topic": "soup"})
        )
        self.assertEqual(subscription.start.data, self.payload({"topic": "soup"}))

    async def test_missed_messages_come_back(self):
        client = await self.connected_as("user")
        subscription = await self.subscribed(client, support.channel_in("recovery"))
        api = self.api()
        await client.disconnect()
        for number in range(5):
            await api.publish(channel=subscription.channel, data=number)
        await client.connect()
        start = await subscription.events.next("subscribed")
        self.assertEqual((start.was_recovering, start.recovered), (True, True))
        numbers = [(await subscription.events.next("publication")).data for _ in range(5)]
        self.assertEqual(numbers, [self.payload(number) for number in range(5)])

    async def test_server_side_subscriptions(self):
        user = support.channel_in()
        client = await self.connected_as(user)
        channel = (await client.events.next("subscribed")).channel
        self.assertEqual(channel, f"personal:#{user}")
        await self.api().publish(channel=channel, data="for you")
        publication = await client.events.next("publication")
        self.assertEqual((publication.channel, publication.pub.data), (channel, self.payload("for you")))

    @support.only_here
    async def test_activity_of_others(self):
        channel = support.channel_in("activity-tests")
        ann = await self.connected_as("ann")
        bob = await self.connected_as("bob")
        for client in ann, bob:
            await self.subscribed(client, channel)
        feed = await self.subscribed(bob, f"activity:{channel}")
        self.assertEqual(feed.start.data, self.payload({}))
        answer = await ann.rpc("activity:set", self.payload({"channel": channel, "kind": "scan"}))
        self.assertEqual(answer.data, self.payload({"lifetime_ms": 1000, "min_interval_ms": 100}))
        began = {"scan": {"count": 1, "active": [{"id": "ann"}], "ended": []}}
        self.assertEqual((await feed.events.next("publication")).data, self.payload(began))
        ended = {"scan": {"count": 0, "active": [], "ended": ["ann"]}}
        self.assertEqual((await feed.events.next("publication")).data, self.payload(ended))

    @support.only_here
    async def test_status_of_others(self):
        user = support.channel_in()
        watcher = await self.connected_as("watcher")
        subscription = await self.subscribed(watcher, "status", data=self.payload({"ids": [user]}))
        self.assertEqual(subscription.start.data, self.payload({user: {"status": "offline"}}))
        await self.connected_as(user)
        ready = self.payload({user: {"status": "ready"}})
        self.assertEqual((await subscription.events.next("publication")).data, ready)

    async def test_the_server_ends_the_connection(self):
        user = support.channel_in()
        client = await self.connected_as(user)
        await client.events.next("connecting")
        api = self.api()
        await api.disconnect(user=user, disconnect=Disconnect(code=4000, reason="moving"))
        self.assertEqual(await client.events.next_code("connecting"), "4000 moving")
        await client.events.next("connected")
        await api.disconnect(user=user)
        self.assertEqual(await client.events.next_code("disconnected"), "3503 force disconnect")


class ProtobufClientTest(JsonClientTest):
    USE_PROTOBUF = True

    async def test_binary_data_arrives_as_it_was_sent(self):
        client = await self.connected_as("user")
        subscription = await self.subscribed(client, support.channel_in("binary"))
        data = bytes(range(256))
        await subscription.publish(data)
        self.assertEqual((await subscription.events.next("publication")).data, data)
