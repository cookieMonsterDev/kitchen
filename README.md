<p align="center">
  <img src="apps/sous-docs/public/logos/kitchen.svg" alt="Kitchen logo" width="96" height="96">
</p>

<h1 align="center">kitchen</h1>

<p align="center">
  <strong>Self-hosted Rust services to cut costs on SaaS.</strong><br>
  Single-binary backends that replace paid cloud functions and managed SaaS.
</p>

<p align="center">
  <a href="https://github.com/cookieMonsterDev/kitchen/actions/workflows/ci.yml"><img src="https://github.com/cookieMonsterDev/kitchen/actions/workflows/ci.yml/badge.svg?branch=master" alt="CI"></a>
  <a href="https://cookiemonsterdev.github.io/kitchen/"><img src="https://img.shields.io/badge/docs-kitchen-ff6324.svg" alt="Documentation"></a>
  <a href="Cargo.toml"><img src="https://img.shields.io/badge/rust-edition%202024-120c0a.svg?logo=rust" alt="Rust Edition 2024"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-blue.svg" alt="MIT License"></a>
</p>

<p align="center">
  <a href="https://cookiemonsterdev.github.io/kitchen/">Documentation</a> ·
  <a href="https://cookiemonsterdev.github.io/kitchen/docs/sous-files/start/getting-started/">Getting started</a> ·
  <a href="https://cookiemonsterdev.github.io/kitchen/docs/sous-files/start/agent-skills/">Agent skills</a> ·
  <a href="https://cookiemonsterdev.github.io/kitchen/llms.txt">llms.txt</a> ·
  <a href="CONTRIBUTING.md">Contributing</a>
</p>

---

## Why Kitchen?

Modern apps end up depending on a dozen small cloud services and serverless glue functions — a Lambda to confirm bucket uploads, a hosted service for push notifications, a managed WebSocket cluster for realtime updates, a third-party platform for mobile deep links. Each one adds vendor lock-in, per-event billing, and operational sprawl.

**kitchen** is a collection of focused, self-hosted Rust services built to cut SaaS costs and replace cloud glue on your own infrastructure:

- **Replace cloud glue, keep control** — Purpose-built services you deploy alongside your app instead of wiring together cloud functions and proprietary SaaS.
- **One job, one binary** — Each service does one piece of backend plumbing cleanly, starts on a single machine, and scales out with PostgreSQL or Redis when needed.
- **Independent apps, one workspace** — Every crate under [`apps/`](apps) stands alone with no cross-app dependencies, sharing one `Cargo.lock`, one CI pipeline and small internal crates under [`packages/`](packages).
- **Built for humans and agents** — Full docs with Markdown mirrors (`index.md`), [`llms.txt`](https://cookiemonsterdev.github.io/kitchen/llms.txt), and installable [agent skills](https://cookiemonsterdev.github.io/kitchen/docs/sous-files/start/agent-skills/).

## Apps

| App | Replaces | What it does | Links | Status |
| --- | --- | --- | --- | --- |
| [`sous-files`](apps/sous-files) | Upload-confirmation Lambdas & media workers | Issues presigned URLs, verifies bucket uploads, processes media with `ffmpeg`, and sends signed webhooks | [Docs](https://cookiemonsterdev.github.io/kitchen/docs/sous-files/start/introduction/) · [Getting started](https://cookiemonsterdev.github.io/kitchen/docs/sous-files/start/getting-started/) · [API](https://cookiemonsterdev.github.io/kitchen/docs/sous-files/reference/api/) · [Glossary](apps/sous-files/GLOSSARY.md) | Complete |
| [`sous-realtime`](apps/sous-realtime) | Hosted pub/sub & WebSocket services | Keeps connections to the clients of your app and delivers messages to them in real time, with history, presence, activity and status | [Docs](https://cookiemonsterdev.github.io/kitchen/docs/sous-realtime/start/introduction/) · [Getting started](https://cookiemonsterdev.github.io/kitchen/docs/sous-realtime/start/getting-started/) · [API](https://cookiemonsterdev.github.io/kitchen/docs/sous-realtime/reference/api/) · [Glossary](apps/sous-realtime/GLOSSARY.md) | Complete |
| [`sous-docs`](apps/sous-docs) | — | Documentation site for all apps in this repository | [Live site](https://cookiemonsterdev.github.io/kitchen/) · [README](apps/sous-docs/README.md) · [`llms.txt`](https://cookiemonsterdev.github.io/kitchen/llms.txt) | Published from `master` |

### `sous-files` at a glance

- **Direct-to-bucket uploads** — Presigned single-part and multipart `PUT` URLs across 10 [storage providers](https://cookiemonsterdev.github.io/kitchen/docs/sous-files/guides/storage/#providers) (S3, R2, GCS, Azure, Backblaze B2, Spaces, Wasabi, SeaweedFS, Garage, Ceph).
- **Detection & verification** — Detects uploaded files via [bucket events](https://cookiemonsterdev.github.io/kitchen/docs/sous-files/guides/bucket-events/), API notification, or polling, and verifies size, content type, and checksums.
- **Sandboxed media processing** — Generates thumbnails, converts media, and prepares HLS streams with `ffmpeg` via declarative [recipes](https://cookiemonsterdev.github.io/kitchen/docs/sous-files/guides/processing/).
- **Webhooks & observability** — Delivers signed [webhooks](https://cookiemonsterdev.github.io/kitchen/docs/sous-files/guides/webhooks/) back to your API and exports OpenTelemetry traces, metrics, and logs ([telemetry](https://cookiemonsterdev.github.io/kitchen/docs/sous-files/guides/telemetry/)).

### `sous-realtime` at a glance

- **No silent gaps** — [Channels](https://cookiemonsterdev.github.io/kitchen/docs/sous-realtime/guides/channels/) with recovery give clients what they missed, or tell them clearly that they have to reload.
- **Activity & status** — Shows [what clients are doing](https://cookiemonsterdev.github.io/kitchen/docs/sous-realtime/guides/activity/) right now, such as typing or moving a cursor, and [who is online](https://cookiemonsterdev.github.io/kitchen/docs/sous-realtime/guides/status/), without requests to your backend.
- **One node or many** — Starts as one process that keeps everything in memory, and shares its work through Redis or Valkey when you [add nodes](https://cookiemonsterdev.github.io/kitchen/docs/sous-realtime/guides/hosting/#run-several-nodes).
- **Measured** — [Performance](https://cookiemonsterdev.github.io/kitchen/docs/sous-realtime/reference/performance/) has the throughput, the latency, and the memory per connection, and how they were measured.
- **Client SDKs** — Clients connect over WebSocket, HTTP streaming or SSE with the official [SDKs](https://cookiemonsterdev.github.io/kitchen/docs/sous-realtime/reference/compatibility/#sdks) of [Centrifugo](https://centrifugal.dev), whose client protocol the server speaks.

### Planned services

Future `sous-*` apps will tackle other common cloud-dependent backend pieces:

- **Push notifications** — Self-hosted delivery gateway for mobile and web push notifications.
- **Deep links** — Branch.io-like link routing, attribution, and fallback handling.

## Quick start

Each [release](https://github.com/cookieMonsterDev/kitchen/releases) of an app has a Docker image and programs for Linux and macOS. The hosting guides of [`sous-files`](https://cookiemonsterdev.github.io/kitchen/docs/sous-files/guides/hosting/) and [`sous-realtime`](https://cookiemonsterdev.github.io/kitchen/docs/sous-realtime/guides/hosting/) run them on a server, with or without Docker.

To work on the code, install [rustup](https://rustup.rs). It picks up the toolchain and components from [`rust-toolchain.toml`](rust-toolchain.toml).

```sh
git clone https://github.com/cookieMonsterDev/kitchen.git
cd kitchen

cargo test                                 # run all workspace tests
cargo clippy --all-targets -- -D warnings  # run lints
cargo run -p sous-files                    # run a specific app
```

To try an app on your machine, follow [Getting started with sous-files](https://cookiemonsterdev.github.io/kitchen/docs/sous-files/start/getting-started/) or [Getting started with sous-realtime](https://cookiemonsterdev.github.io/kitchen/docs/sous-realtime/start/getting-started/).

To run the documentation site locally (requires Node.js 24+ and pnpm 12):

```sh
cd apps/sous-docs
pnpm install
pnpm dev
```

## Workspace layout

```text
kitchen/
├── apps/
│   ├── sous-files/     # Rust crate: bucket upload verification & media processing
│   ├── sous-realtime/  # Rust crate: real-time messages, activity & status
│   └── sous-docs/      # Astro site: user documentation for every app
├── packages/           # Internal Rust crates with code that apps share
├── Cargo.toml          # Cargo workspace (Edition 2024)
├── CONTRIBUTING.md     # Dev commands, branch/commit conventions, releasing
├── AGENTS.md           # Operating contract for AI coding agents
└── SECURITY.md         # Private vulnerability reporting
```

## For coding agents

- **Documentation index:** [`llms.txt`](https://cookiemonsterdev.github.io/kitchen/llms.txt) lists every page's Markdown URL.
- **App skills:** Install the skills of [`sous-files`](https://cookiemonsterdev.github.io/kitchen/docs/sous-files/start/agent-skills/) and [`sous-realtime`](https://cookiemonsterdev.github.io/kitchen/docs/sous-realtime/start/agent-skills/) to teach your coding agent how to integrate and host them.
- **Contributing with agents:** Repository rules live in [`AGENTS.md`](AGENTS.md) and each app's `AGENTS.md` and `GLOSSARY.md`.

## Contributing

Read [CONTRIBUTING.md](CONTRIBUTING.md) for local development commands, git hooks, Conventional Commits, adding a new app, and releasing. Report security vulnerabilities privately following [SECURITY.md](SECURITY.md).

## License

[MIT](LICENSE) © Mykhailo Toporkov. The `sous-files` Docker image bundles a GPL-licensed `ffmpeg` build; see [`apps/sous-files/README.md#licenses`](apps/sous-files/README.md#licenses) for details.
