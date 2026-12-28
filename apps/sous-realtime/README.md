<p align="center">
  <img src="../sous-docs/public/logos/sous-realtime.svg" alt="" width="96" height="96">
</p>

<h1 align="center">sous-realtime</h1>

A self-hosted server that keeps connections to the clients of your app and delivers messages to them in real time. In channels with recovery, clients that come back get what they missed, or learn that they could not. Users can see who is online and what others are doing. It runs as one node, or as several that share everything through Redis or Valkey.

**[Documentation](https://cookiemonsterdev.github.io/kitchen/docs/sous-realtime/start/introduction/)** · [Getting started](https://cookiemonsterdev.github.io/kitchen/docs/sous-realtime/start/getting-started/) · [Hosting](https://cookiemonsterdev.github.io/kitchen/docs/sous-realtime/guides/hosting/) · [API](https://cookiemonsterdev.github.io/kitchen/docs/sous-realtime/reference/api/) · [Glossary](GLOSSARY.md)

Each [release](https://github.com/cookieMonsterDev/kitchen/releases) has a Docker image and programs for Linux and macOS. [Hosting](https://cookiemonsterdev.github.io/kitchen/docs/sous-realtime/guides/hosting/) says how to run them.

Clients connect with the official [SDKs](https://cookiemonsterdev.github.io/kitchen/docs/sous-realtime/reference/compatibility/#sdks) of [Centrifugo](https://centrifugal.dev), whose client protocol the server speaks.

## In this folder

- [`src/`](src): the server
- [`skills/`](skills): [skills for coding agents](https://cookiemonsterdev.github.io/kitchen/docs/sous-realtime/start/agent-skills/) that use or host sous-realtime
- [`Dockerfile`](Dockerfile): the image
- [`benches/`](benches): the load generator, and the comparison with Centrifugo

The source of the documentation is in [`sous-docs`](../sous-docs/src/content/docs/sous-realtime).

## Test it

```sh
cargo test -p sous-realtime                      # no services needed
apps/sous-realtime/scripts/test-e2e.sh           # end to end, also with the official SDKs of Centrifugo
apps/sous-realtime/scripts/test-e2e.sh --image   # the same against the Docker image
apps/sous-realtime/scripts/test-e2e.sh --redis   # the same with two nodes that share a Redis
apps/sous-realtime/scripts/test-e2e.sh --valkey  # the same with Valkey
```

The script needs Node.js, pnpm and Python for the [tests with the SDKs](tests/sdk/README.md), and Docker for its options. It starts the pinned Redis or Valkey of [`compose.test.yaml`](compose.test.yaml) and removes it afterwards.

The [tests of failures](tests/e2e/failures/mod.rs) stop Redis, nodes and clients. Those that need a Redis to break are ignored, and only `--redis` and `--valkey` run them. Each starts one of its own with Docker, from the image that `TEST_REDIS_IMAGE` names, which the script sets.

Other arguments of the script choose tests, as for `cargo test`: `test-e2e.sh --redis failures::nodes -- --nocapture`. The tests with the SDKs always run.

To test with another number of nodes, name your own Redis: `TEST_REDIS_URL=redis://127.0.0.1:6379 TEST_NODES=3 cargo test -p sous-realtime`.

The [comparison with Centrifugo](https://cookiemonsterdev.github.io/kitchen/docs/sous-realtime/reference/performance/#how-it-was-measured) needs Docker too. It can also compare a change with an earlier build. `sous-realtime-bench:server` is the last one that it has measured, so give that another tag before the next comparison:

```sh
docker tag sous-realtime-bench:server sous-realtime-bench:before
cargo bench -p sous-realtime --bench compare -- --nodes 1 --servers sous-realtime@before,sous-realtime
```

Without `--nodes 1`, it also measures two nodes that share their messages through Redis. All options are in [its source](benches/compare/main.rs).

## Licenses

sous-realtime is under the [MIT License](../../LICENSE). It is an implementation of its own: it follows the public documentation of Centrifugo and the [schema of its client protocol](https://github.com/centrifugal/protocol), and contains no code of Centrifugo. The project is not affiliated with Centrifugal Labs.
