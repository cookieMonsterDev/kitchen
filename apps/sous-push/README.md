<p align="center">
  <img src="../sous-docs/public/logos/sous-push.svg" alt="" width="96" height="96">
</p>

<h1 align="center">sous-push</h1>

A self-hosted server that sends push notifications to phones and browsers. Your backend makes one request for a message. sous-push finds the devices of its users, sends it through Apple, Firebase and Web Push, tries again when a provider has a problem, and can say of each message what happened to it and why.

**[Documentation](https://cookiemonsterdev.github.io/kitchen/docs/sous-push/start/introduction/)** · [Getting started](https://cookiemonsterdev.github.io/kitchen/docs/sous-push/start/getting-started/) · [Hosting](https://cookiemonsterdev.github.io/kitchen/docs/sous-push/guides/hosting/) · [API](https://cookiemonsterdev.github.io/kitchen/docs/sous-push/reference/api/) · [Glossary](GLOSSARY.md)

It is in development and has no release yet.

## In this folder

- [`src/`](src): the server
- [`migrations/`](migrations): the schema of its database, for SQLite and PostgreSQL
- [`Dockerfile`](Dockerfile): the image
- [`simulator/`](simulator): simulated providers for tests and benchmarks
- [`benches/`](benches): the load generator, the [comparison with Gorush](https://cookiemonsterdev.github.io/kitchen/docs/sous-push/reference/performance/#how-it-was-measured), and the test of what a message costs

The source of the documentation is in [`sous-docs`](../sous-docs/src/content/docs/sous-push).

## Test it

```sh
cargo test -p sous-push                       # no services needed
apps/sous-push/scripts/test-e2e.sh            # also the tests that take a minute
apps/sous-push/scripts/test-e2e.sh --image    # the same against the Docker image
apps/sous-push/scripts/test-e2e.sh --postgres # the same with PostgreSQL, also with two nodes
```

The two options work together, and need Docker. The script starts the pinned PostgreSQL of [`compose.test.yaml`](compose.test.yaml) and removes it afterwards. Only one run at a time is possible on a machine, also with several worktrees: a second one stops with a message.

Other arguments of the script choose tests, as for `cargo test`: `test-e2e.sh --postgres --test e2e -- outages`.

Without `--postgres`, the tests of the database use SQLite. To run only these with PostgreSQL, name a temporary server. Each test creates a database there and leaves it:

```sh
TEST_DATABASE_URL=postgres://postgres:test@127.0.0.1:5432/postgres cargo test -p sous-push store::
```

No test sends anything to a real provider.

## Licenses

sous-push is under the [MIT License](../../LICENSE).
