"""What the tests with the Python SDKs share. The runner tells them where the servers are."""

import asyncio
import collections
import itertools
import json
import os
import unittest

import cent
import centrifuge

# The longest wait for one thing that a server or an SDK should do soon.
PATIENCE_SECONDS = 10

_RUN = json.loads(os.environ["SDK_TESTS"])
API_KEY = _RUN["apiKey"]
TOKEN_SECRET = _RUN["tokenSecret"]
_NODES = _RUN["nodes"]
_turns = {name: itertools.cycle(addresses) for name, addresses in _NODES.items()}
_names = itertools.count(1)


# For tests of something that only sous-realtime has.
only_here = unittest.skipIf(os.environ.get("SERVER") == "centrifugo", "Centrifugo does not have this")


def address_of(server="main"):
    """An address of the server with this configuration. Its nodes take turns."""
    return next(_turns[server])


def node_count(server="main"):
    return len(_NODES[server])


def channel_in(namespace=None):
    """A name that no other test uses, in the namespace."""
    name = f"python-{os.getpid()}-{next(_names)}"
    return f"{namespace}:{name}" if namespace else name


class SdkTest(unittest.IsolatedAsyncioTestCase):
    """A test that ends its clients."""

    def api(self):
        client = cent.AsyncClient(f"http://{address_of()}/api", api_key=API_KEY)
        self.addAsyncCleanup(client.aclose)
        return client

    def new_client(self, server="main", **options):
        """A client that is not connected yet. It disconnects when the test ends."""
        events = ClientEvents()
        url = f"ws://{address_of(server)}/connection/websocket"
        client = centrifuge.Client(url, events=events, min_reconnect_delay=0.02, **options)
        client.events = events
        self.addAsyncCleanup(client.disconnect)
        return client

    async def connected(self, server="main", **options):
        client = self.new_client(server, **options)
        await client.connect()
        client.id = (await client.events.next("connected", unless="disconnected")).client
        return client

    async def subscribed(self, client, channel, **options):
        subscription = self.new_subscription(client, channel, **options)
        await subscription.subscribe()
        subscription.start = await subscription.events.next("subscribed", unless="unsubscribed")
        return subscription

    def new_subscription(self, client, channel, **options):
        events = SubscriptionEvents()
        subscription = client.new_subscription(channel, events=events, **options)
        subscription.events = events
        return subscription


class _Events:
    """Keeps all events, so that a test can ask for them in any order and misses none."""

    def __init__(self):
        self._unread = collections.defaultdict(list)
        self._log = []
        self._arrival = asyncio.Condition()

    async def _keep(self, name, context):
        code = getattr(context, "code", None)
        self._log.append(name if code is None else f"{name} ({code})")
        async with self._arrival:
            self._unread[name].append(context)
            self._arrival.notify_all()

    async def next(self, name, unless=None):
        """The next event with this name that was not read before.

        Fails at once when the event `unless` has come, after which there is nothing more to wait for.
        """
        try:
            async with asyncio.timeout(PATIENCE_SECONDS), self._arrival:
                await self._arrival.wait_for(lambda: self._unread[name] or self._unread[unless])
        except TimeoutError:
            pass
        if not self._unread[name]:
            raise AssertionError(f'no "{name}", so far: {", ".join(self._log)}')
        return self._unread[name].pop(0)

    async def next_code(self, name):
        """The code and reason of the next event with this name, such as `3500 invalid token`."""
        context = await self.next(name)
        return f"{context.code} {context.reason}"


class ClientEvents(_Events, centrifuge.ClientEventHandler):
    async def on_connecting(self, ctx):
        await self._keep("connecting", ctx)

    async def on_connected(self, ctx):
        await self._keep("connected", ctx)

    async def on_disconnected(self, ctx):
        await self._keep("disconnected", ctx)

    async def on_error(self, ctx):
        await self._keep("error", ctx)

    async def on_subscribed(self, ctx):
        await self._keep("subscribed", ctx)

    async def on_publication(self, ctx):
        await self._keep("publication", ctx)


class SubscriptionEvents(_Events, centrifuge.SubscriptionEventHandler):
    async def on_subscribing(self, ctx):
        await self._keep("subscribing", ctx)

    async def on_subscribed(self, ctx):
        await self._keep("subscribed", ctx)

    async def on_unsubscribed(self, ctx):
        await self._keep("unsubscribed", ctx)

    async def on_publication(self, ctx):
        await self._keep("publication", ctx.pub)

    async def on_join(self, ctx):
        await self._keep("join", ctx.info)

    async def on_leave(self, ctx):
        await self._keep("leave", ctx.info)

    async def on_error(self, ctx):
        await self._keep("error", ctx)
