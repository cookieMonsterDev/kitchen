# Tests with the official SDKs

These tests use the server as applications do: with the unmodified client and server SDKs of Centrifugo. They also run against several nodes, and against Centrifugo itself, which shows that they expect the right things. Only what it does not have is skipped there: activity, status, and channels in a token that end before it.

| SDK                 | Language   | What it tests                                                                      |
| ------------------- | ---------- | ---------------------------------------------------------------------------------- |
| `centrifuge`        | JavaScript | The client protocol over WebSocket, HTTP streaming and SSE, with JSON and Protobuf |
| `centrifuge-python` | Python     | The client protocol over WebSocket, with JSON and Protobuf                         |
| `jscent`            | JavaScript | What the server API does to clients                                                |
| `cent`              | Python     | Every method of the server API, and what it returns                                |

## Run

You need Node.js 24, pnpm 12, Python 3.11 and, for the options below, Docker. From the repo root:

```sh
apps/sous-realtime/scripts/test-sdk.sh                 # target/debug/sous-realtime
apps/sous-realtime/scripts/test-sdk.sh --image         # the Docker image
apps/sous-realtime/scripts/test-sdk.sh --centrifugo    # Centrifugo
apps/sous-realtime/scripts/test-sdk.sh javascript/recovery.test.js python/test_api.py
TEST_REDIS_URL=redis://127.0.0.1:6379 TEST_NODES=2 apps/sous-realtime/scripts/test-sdk.sh
```

A run takes about 35 seconds. Most of it is the time that a server gives a client to refresh its token.

## How it works

- `run.js` starts three servers with different configurations and a small backend, runs all tests against them, and stops everything. A test starts a server of its own only to restart it, or to cut it off from Redis.
- `support/configuration.js` describes each configuration once, with the settings of sous-realtime, and translates it for Centrifugo.
- `support/backend.js` is the backend that the servers ask. The clients say in their data what it answers them.
- `support/link.js` is a network that a test can cut, or make silent.
- `support/examples.js` takes functions out of the documentation, so that the tests run what apps copy.

A test uses its own channels and users, because others run at the same time. It waits for events and never for a time. To check that something does not happen, it waits for something else that comes later.

## Update the SDKs

Also update the versions in the [compatibility page](../../../sous-docs/src/content/docs/sous-realtime/reference/compatibility.md).

For JavaScript, change `package.json` and run `pnpm install`. For Python, change `requirements.in` and run this in `python/` with [uv](https://docs.astral.sh/uv/):

```sh
uv pip compile --universal --python-version 3.11 --generate-hashes --no-build requirements.in -o requirements.txt
```
