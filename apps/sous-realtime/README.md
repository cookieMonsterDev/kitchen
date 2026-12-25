<p align="center">
  <img src="../sous-docs/public/logos/sous-realtime.svg" alt="" width="96" height="96">
</p>

<h1 align="center">sous-realtime</h1>

A self-hosted server that keeps connections to the users of your app and delivers messages to them in real time. It speaks the client protocol of [Centrifugo](https://centrifugal.dev), for which there are official client SDKs.

> **Status:** in development.

**[Documentation](https://cookiemonsterdev.github.io/kitchen/docs/sous-realtime/start/introduction/)** · [Glossary](GLOSSARY.md)

## In this folder

- [`src/`](src): the server
- [`Dockerfile`](Dockerfile): the image
- [`benches/`](benches): the load generator, and the comparison with Centrifugo

The source of the documentation is in [`sous-docs`](../sous-docs/src/content/docs/sous-realtime).

## Test it

```sh
cargo test -p sous-realtime
```

The same end-to-end tests also run against the Docker image:

```sh
docker build -f apps/sous-realtime/Dockerfile -t sous-realtime:test .
TEST_IMAGE=sous-realtime:test cargo test -p sous-realtime --test e2e
```

The tests with the official SDKs of Centrifugo need Node.js, pnpm and Python. [Their README](tests/sdk/README.md) explains them:

```sh
apps/sous-realtime/scripts/test-sdk.sh
```

The [comparison with Centrifugo](https://cookiemonsterdev.github.io/kitchen/docs/sous-realtime/reference/performance/#how-it-was-measured) needs Docker too. It can also compare a change with an earlier build, to which you have given a tag:

```sh
docker tag sous-realtime-bench:server sous-realtime-bench:before
cargo bench -p sous-realtime --bench compare -- --servers sous-realtime@before,sous-realtime
```

## Licenses

sous-realtime is under the [MIT License](../../LICENSE). It is an implementation of its own: it follows the public documentation of Centrifugo and the [schema of its client protocol](https://github.com/centrifugal/protocol), and contains no code of Centrifugo. The project is not affiliated with Centrifugal Labs.
