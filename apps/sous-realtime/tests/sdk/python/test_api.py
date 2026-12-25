"""The official Python SDK of the server API: every method and what it returns."""

import asyncio

import cent

import support


class ApiTest(support.SdkTest):
    async def client_in(self, channel):
        """An anonymous client that is subscribed to the channel."""
        client = await self.connected()
        await self.api().subscribe(user="", client=client.id, channel=channel)
        await client.events.next("subscribed")
        return client

    async def test_publish_and_history(self):
        api, channel = self.api(), support.channel_in("history")
        first = await api.publish(channel=channel, data={"number": 1}, tags={"kind": "news"})
        self.assertEqual(first.offset, 1)
        for number in range(2, 6):
            await api.publish(channel=channel, data={"number": number})

        history = await api.history(channel=channel, limit=2)
        self.assertEqual((history.offset, history.epoch), (5, first.epoch))
        self.assertEqual([publication.offset for publication in history.publications], [1, 2])
        self.assertEqual(history.publications[0].data, {"number": 1})
        self.assertEqual(history.publications[0].tags, {"kind": "news"})

        later = await api.history(channel=channel, limit=10, since=first.position())
        self.assertEqual([publication.offset for publication in later.publications], [2, 3, 4, 5])
        newest = await api.history(channel=channel, limit=1, reverse=True)
        self.assertEqual([publication.offset for publication in newest.publications], [5])
        every = [publication.offset async for publication in api.history_all(channel=channel, limit=2)]
        self.assertEqual(every, [1, 2, 3, 4, 5])
        self.assertEqual((await api.history(channel=channel)).publications, [])

    async def test_a_position_of_another_epoch(self):
        api, channel = self.api(), support.channel_in("history")
        await api.publish(channel=channel, data=1)
        with self.assertRaises(cent.UnrecoverablePositionError):
            await api.history(channel=channel, limit=1, since=cent.StreamPosition(offset=1, epoch="other"))

    async def test_history_remove(self):
        api, channel = self.api(), support.channel_in("history")
        before = await api.publish(channel=channel, data=1)
        await api.history_remove(channel=channel)
        history = await api.history(channel=channel, limit=10)
        self.assertEqual(history.publications, [])
        # The numbers go on, so that clients see that something is gone.
        self.assertEqual((history.offset, history.epoch), (1, before.epoch))
        self.assertEqual((await api.publish(channel=channel, data=2)).offset, 2)

    async def test_an_idempotency_key(self):
        api, channel = self.api(), support.channel_in("history")
        first = await api.publish(channel=channel, data=1, idempotency_key="key")
        self.assertEqual(await api.publish(channel=channel, data=1, idempotency_key="key"), first)
        self.assertEqual((await api.history(channel=channel)).offset, 1)

    async def test_broadcast(self):
        api, channels = self.api(), [support.channel_in("history"), support.channel_in("history")]
        result = await api.broadcast(channels=channels, data="hello", idempotency_key="key")
        self.assertEqual([each.result.offset for each in result.channels], [1, 1])
        again = await api.broadcast(channels=channels, data="hello", idempotency_key="key")
        self.assertEqual([each.result.offset for each in again.channels], [1, 1])

        with self.assertRaises(cent.BroadcastFailedChannelsError) as caught:
            await api.broadcast(channels=[channels[0], "nowhere:a"], data="hello")
        [failed] = caught.exception.failed
        self.assertEqual((failed.channel, failed.error.code), ("nowhere:a", 102))

    async def test_presence(self):
        api, channel = self.api(), support.channel_in("presence")
        clients = [await self.client_in(channel), await self.client_in(channel)]
        presence = (await api.presence(channel=channel)).presence
        self.assertEqual(set(presence), {client.id for client in clients})
        self.assertEqual(presence[clients[0].id].user, "")
        stats = await api.presence_stats(channel=channel)
        self.assertEqual((stats.num_clients, stats.num_users), (2, 1))

    async def test_subscribe_and_unsubscribe(self):
        api, channel = self.api(), support.channel_in("closed")
        client = await self.connected()
        await api.subscribe(
            user="",
            client=client.id,
            channel=channel,
            info={"role": "cook"},
            data={"topic": "soup"},
            override=cent.SubscribeOptionOverride(force_recovery=True),
        )
        start = await client.events.next("subscribed")
        self.assertEqual((start.channel, start.data, start.recoverable), (channel, {"topic": "soup"}, True))
        self.assertEqual((await api.presence(channel=channel)).presence[client.id].chan_info, {"role": "cook"})
        await api.unsubscribe(user="", client=client.id, channel=channel)
        self.assertEqual((await api.presence(channel=channel)).presence, {})

    async def test_subscribe_with_missed_messages(self):
        api, channel = self.api(), support.channel_in("recovery")
        first = await api.publish(channel=channel, data=1)
        for number in [2, 3]:
            await api.publish(channel=channel, data=number)
        client = await self.connected()
        await api.subscribe(user="", client=client.id, channel=channel, recover_since=first.position())
        # The client hears of the old position, and then gets the messages like new ones.
        self.assertEqual((await client.events.next("subscribed")).stream_position.offset, 1)
        missed = [(await client.events.next("publication")).pub for _ in range(2)]
        self.assertEqual([(publication.data, publication.offset) for publication in missed], [(2, 2), (3, 3)])

    async def test_disconnect(self):
        api, client = self.api(), await self.connected()
        await api.disconnect(user="", client=client.id, disconnect=cent.Disconnect(code=4500, reason="closed"))
        self.assertEqual(await client.events.next_code("disconnected"), "4500 closed")

    async def test_refresh(self):
        api, client = self.api(), await self.connected()
        await client.events.next("connecting")
        await api.refresh(user="", client=client.id, expired=True)
        self.assertEqual(await client.events.next_code("connecting"), "3005 connection expired")

    async def test_channels(self):
        api, name = self.api(), support.channel_in()
        channels = [f"members:{name}-1", f"members:{name}-2", f"users:{name}"]
        for channel in channels:
            await self.client_in(channel)
        await self.client_in(channels[0])
        found = (await api.channels(pattern=f"members:{name}*")).channels
        self.assertEqual({channel: info.num_clients for channel, info in found.items()}, dict(zip(channels[:2], [2, 1])))
        self.assertLessEqual(set(channels), set((await api.channels()).channels))
        self.assertEqual((await api.channels(pattern=f"nobody:{name}*")).channels, {})

    async def test_info(self):
        await self.client_in(support.channel_in())
        fields = ["num_clients", "num_users", "num_subs", "num_channels"]

        async def counted():
            # A node may count only every few seconds.
            while True:
                nodes = (await self.api().info()).nodes
                if all(sum(getattr(node, field) for node in nodes) >= 1 for field in fields):
                    return nodes
                await asyncio.sleep(0.1)

        nodes = await asyncio.wait_for(counted(), support.PATIENCE_SECONDS)
        self.assertEqual(len({node.uid for node in nodes}), support.node_count())
        self.assertTrue(all(node.name and node.version for node in nodes))

    async def test_batch(self):
        api, channel = self.api(), support.channel_in("history")
        for parallel in [False, True]:
            batch = api.new_batch(parallel=parallel)
            publication = batch.publish(channel=channel, data=1)
            wrong = batch.publish(channel="nowhere:a", data=1)
            info = batch.info()
            with self.assertRaises(cent.BatchFailedCommandsError):
                await batch.send()
            self.assertGreaterEqual(publication.result().offset, 1)
            with self.assertRaises(cent.UnknownChannelError):
                wrong.result()
            self.assertEqual(len(info.result().nodes), support.node_count())

    async def test_a_batch_keeps_its_order(self):
        api, channel = self.api(), support.channel_in("history")
        batch = api.new_batch()
        for number in range(1, 11):
            batch.publish(channel=channel, data=number)
        history = batch.history(channel=channel, limit=10)
        await batch.send()
        self.assertEqual([publication.data for publication in history.result().publications], list(range(1, 11)))

    async def test_a_wrong_key(self):
        async with cent.AsyncClient(f"http://{support.address_of()}/api", api_key="wrong") as api:
            with self.assertRaises(cent.UnauthorizedError):
                await api.info()

    async def test_the_blocking_client(self):
        with cent.Client(f"http://{support.address_of()}/api", api_key=support.API_KEY) as api:
            self.assertEqual(api.publish(channel=support.channel_in("history"), data=1).offset, 1)
