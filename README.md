<p align="center">
  <img src="apps/sous-docs/public/logos/kitchen.svg" alt="Kitchen logo" width="96" height="96">
</p>

<h1 align="center">kitchen</h1>

<p align="center">
  <strong>Self-hosted Rust services to cut costs on SaaS.</strong><br>
  Focused infrastructure services that run alongside your app — without vendor lock-in or per-event billing.
</p>

<p align="center">
  <a href="https://github.com/cookieMonsterDev/kitchen/actions/workflows/ci.yml"><img src="https://github.com/cookieMonsterDev/kitchen/actions/workflows/ci.yml/badge.svg?branch=master" alt="CI"></a>
  <a href="https://cookiemonsterdev.github.io/kitchen/"><img src="https://img.shields.io/badge/docs-kitchen-ff6324.svg" alt="Documentation"></a>
  <a href="Cargo.toml"><img src="https://img.shields.io/badge/rust-edition%202024-120c0a.svg?logo=rust" alt="Rust Edition 2024"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-blue.svg" alt="MIT License"></a>
</p>

<p align="center">
  <a href="https://cookiemonsterdev.github.io/kitchen/">Documentation</a> ·
  <a href="#apps">Apps</a> ·
  <a href="#quick-start">Quick start</a> ·
  <a href="https://cookiemonsterdev.github.io/kitchen/llms.txt">llms.txt</a> ·
  <a href="CONTRIBUTING.md">Contributing</a>
</p>

---

## Why Kitchen?

Modern apps often rely on a patchwork of hosted third-party services for everyday backend capabilities — file uploads and media processing, real-time messaging, push notifications, and mobile deep links. Each adds per-event billing, vendor lock-in, and another external dependency to manage.

**Kitchen** is a collection of focused, self-hosted Rust services you run alongside your own backend on infrastructure you control:

- **Own your infrastructure, cut SaaS costs** — Run dedicated services on your own servers instead of paying per-event fees for managed third-party platforms.
- **One job per service** — Each app handles one piece of backend infrastructure cleanly, starts on a single machine, and scales out with PostgreSQL or Redis when needed.
- **Independent apps, one workspace** — Every crate under [`apps/`](apps) stands alone with no cross-app dependencies, sharing one `Cargo.lock`, one CI pipeline, and small internal crates under [`packages/`](packages).
- **Built for humans and agents** — Full docs with Markdown mirrors (`index.md`), [`llms.txt`](https://cookiemonsterdev.github.io/kitchen/llms.txt), and installable [agent skills](#for-coding-agents).

## Apps

| App | Replaces | What it does | Links | Status |
| --- | --- | --- | --- | --- |
| **Sous Files** ([`sous-files`](apps/sous-files)) | Managed upload & media services | Direct-to-storage uploads, verification, media processing with `ffmpeg`, and signed webhooks | [Docs](https://cookiemonsterdev.github.io/kitchen/docs/sous-files/start/introduction/) · [Getting started](https://cookiemonsterdev.github.io/kitchen/docs/sous-files/start/getting-started/) · [API](https://cookiemonsterdev.github.io/kitchen/docs/sous-files/reference/api/) · [Glossary](apps/sous-files/GLOSSARY.md) | Complete |
| **Sous Realtime** ([`sous-realtime`](apps/sous-realtime)) | Hosted pub/sub & WebSocket services | Real-time pub/sub messaging with channels, history, presence, activity, and status | [Docs](https://cookiemonsterdev.github.io/kitchen/docs/sous-realtime/start/introduction/) · [Getting started](https://cookiemonsterdev.github.io/kitchen/docs/sous-realtime/start/getting-started/) · [API](https://cookiemonsterdev.github.io/kitchen/docs/sous-realtime/reference/api/) · [Glossary](apps/sous-realtime/GLOSSARY.md) | Complete |
| **Sous Push** ([`sous-push`](apps/sous-push)) | Hosted push notification services | Push notifications for phones, browsers and desktops, with campaigns, delivery rules, encryption, and the reason for each delay and failure | [Docs](https://cookiemonsterdev.github.io/kitchen/docs/sous-push/start/introduction/) · [Getting started](https://cookiemonsterdev.github.io/kitchen/docs/sous-push/start/getting-started/) · [API](https://cookiemonsterdev.github.io/kitchen/docs/sous-push/reference/api/) · [Glossary](apps/sous-push/GLOSSARY.md) | Complete |
| **Sous Docs** ([`sous-docs`](apps/sous-docs)) | — | Documentation site for all apps in this repository | [Live site](https://cookiemonsterdev.github.io/kitchen/) · [README](apps/sous-docs/README.md) · [`llms.txt`](https://cookiemonsterdev.github.io/kitchen/llms.txt) | Published from `master` |

### Sous Files at a glance

- **Direct-to-bucket uploads** — Presigned single-part and multipart `PUT` URLs across 10 [storage providers](https://cookiemonsterdev.github.io/kitchen/docs/sous-files/guides/storage/#providers) (S3, R2, GCS, Azure, Backblaze B2, Spaces, Wasabi, SeaweedFS, Garage, Ceph).
- **Detection & verification** — Detects uploaded files via [bucket events](https://cookiemonsterdev.github.io/kitchen/docs/sous-files/guides/bucket-events/), API notification, or polling, and verifies size, content type, and checksums.
- **Sandboxed media processing** — Generates thumbnails, converts media, and prepares HLS streams with `ffmpeg` via declarative [recipes](https://cookiemonsterdev.github.io/kitchen/docs/sous-files/guides/processing/).
- **Webhooks & observability** — Delivers signed [webhooks](https://cookiemonsterdev.github.io/kitchen/docs/sous-files/guides/webhooks/) back to your API and exports OpenTelemetry traces, metrics, and logs ([telemetry](https://cookiemonsterdev.github.io/kitchen/docs/sous-files/guides/telemetry/)).

### Sous Realtime at a glance

- **No silent gaps** — [Channels](https://cookiemonsterdev.github.io/kitchen/docs/sous-realtime/guides/channels/) with recovery give clients what they missed, or tell them clearly that they have to reload.
- **Activity & status** — Shows [what clients are doing](https://cookiemonsterdev.github.io/kitchen/docs/sous-realtime/guides/activity/) right now, such as typing or moving a cursor, and [who is online](https://cookiemonsterdev.github.io/kitchen/docs/sous-realtime/guides/status/), without requests to your backend.
- **One node or many** — Starts as one process that keeps everything in memory, and shares its work through Redis or Valkey when you [add nodes](https://cookiemonsterdev.github.io/kitchen/docs/sous-realtime/guides/hosting/#run-several-nodes).
- **Measured** — [Performance](https://cookiemonsterdev.github.io/kitchen/docs/sous-realtime/reference/performance/) has the throughput, the latency, and the memory per connection, and how they were measured.
- **Standard transports** — Clients connect over [WebSocket, HTTP streaming or SSE](https://cookiemonsterdev.github.io/kitchen/docs/sous-realtime/guides/clients/) using any WebSocket library and newline-delimited JSON (or Protobuf).

### Sous Push at a glance

- **One request for all devices** — Your backend names users, topics or segments. Devices receive messages through [Apple](https://cookiemonsterdev.github.io/kitchen/docs/sous-push/providers/apns/), [Firebase](https://cookiemonsterdev.github.io/kitchen/docs/sous-push/providers/fcm/), [Web Push](https://cookiemonsterdev.github.io/kitchen/docs/sous-push/providers/web-push/), [UnifiedPush](https://cookiemonsterdev.github.io/kitchen/docs/sous-push/providers/unifiedpush/), [Huawei/HarmonyOS](https://cookiemonsterdev.github.io/kitchen/docs/sous-push/providers/harmonyos/), [KaiOS](https://cookiemonsterdev.github.io/kitchen/docs/sous-push/providers/kaios/), [Ubuntu Touch](https://cookiemonsterdev.github.io/kitchen/docs/sous-push/providers/ubuntu-touch/), [Windows](https://cookiemonsterdev.github.io/kitchen/docs/sous-push/providers/windows/) or [direct WebSocket](https://cookiemonsterdev.github.io/kitchen/docs/sous-push/providers/direct/).
- **Every message can explain itself** — A [preview](https://cookiemonsterdev.github.io/kitchen/docs/sous-push/guides/stories-and-preview/#preview-a-message) says what would happen before you send. The [story](https://cookiemonsterdev.github.io/kitchen/docs/sous-push/guides/stories-and-preview/#read-the-story) and ["why not"](https://cookiemonsterdev.github.io/kitchen/docs/sous-push/guides/stories-and-preview/#ask-why-a-user-got-nothing) give a [reason](https://cookiemonsterdev.github.io/kitchen/docs/sous-push/reference/reasons/) for every delay and failure.
- **Urgent messages first** — A login code has [its own way](https://cookiemonsterdev.github.io/kitchen/docs/sous-push/guides/sending/#how-urgent-it-is) through the server, and does not wait behind [campaigns](https://cookiemonsterdev.github.io/kitchen/docs/sous-push/guides/campaigns/).
- **Optional rules and encryption** — Off by default with zero cost until turned on: [templates](https://cookiemonsterdev.github.io/kitchen/docs/sous-push/guides/templates/), [quiet hours](https://cookiemonsterdev.github.io/kitchen/docs/sous-push/guides/quiet-hours/), [limits and grouping](https://cookiemonsterdev.github.io/kitchen/docs/sous-push/guides/limits-and-grouping/), [Live Activities](https://cookiemonsterdev.github.io/kitchen/docs/sous-push/guides/live-activities/), [only when needed](https://cookiemonsterdev.github.io/kitchen/docs/sous-push/guides/only-when-needed/), [clear everywhere](https://cookiemonsterdev.github.io/kitchen/docs/sous-push/guides/reading-and-clearing/), [fallback](https://cookiemonsterdev.github.io/kitchen/docs/sous-push/guides/fallback/), [tracking](https://cookiemonsterdev.github.io/kitchen/docs/sous-push/guides/tracking/) and [RFC 8291 encryption](https://cookiemonsterdev.github.io/kitchen/docs/sous-push/guides/encryption/).
- **Your backend hears of problems** — Signed [webhooks](https://cookiemonsterdev.github.io/kitchen/docs/sous-push/guides/webhooks/) report failures, campaign progress, removed devices, fallback triggers and provider alerts.

### Planned services

Future `sous-*` apps will cover other common backend infrastructure pieces:

- **Deep links** — Branch.io-like link routing, attribution, and fallback handling.

## Quick start

Each [release](https://github.com/cookieMonsterDev/kitchen/releases) of an app has a Docker image and programs for Linux and macOS. The hosting guides of [`sous-files`](https://cookiemonsterdev.github.io/kitchen/docs/sous-files/guides/hosting/), [`sous-realtime`](https://cookiemonsterdev.github.io/kitchen/docs/sous-realtime/guides/hosting/) and [`sous-push`](https://cookiemonsterdev.github.io/kitchen/docs/sous-push/guides/hosting/) run them on a server, with or without Docker.

To work on the code, install [rustup](https://rustup.rs). It picks up the toolchain and components from [`rust-toolchain.toml`](rust-toolchain.toml).

```sh
git clone https://github.com/cookieMonsterDev/kitchen.git
cd kitchen

cargo test                                 # run all workspace tests
cargo clippy --all-targets -- -D warnings  # run lints
cargo run -p sous-files                    # run a specific app
```

To try an app on your machine, follow [Getting started with sous-files](https://cookiemonsterdev.github.io/kitchen/docs/sous-files/start/getting-started/), [Getting started with sous-realtime](https://cookiemonsterdev.github.io/kitchen/docs/sous-realtime/start/getting-started/) or [Getting started with sous-push](https://cookiemonsterdev.github.io/kitchen/docs/sous-push/start/getting-started/).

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
│   ├── sous-files/     # Rust crate: file uploads, verification & media processing
│   ├── sous-realtime/  # Rust crate: real-time messaging, presence & status
│   ├── sous-push/      # Rust crate: push notifications & the story of each message
│   └── sous-docs/      # Astro site: user documentation for every app
├── packages/           # Internal Rust crates with code that apps share
├── Cargo.toml          # Cargo workspace (Edition 2024)
├── CONTRIBUTING.md     # Dev commands, branch/commit conventions, releasing
├── AGENTS.md           # Operating contract for AI coding agents
└── SECURITY.md         # Private vulnerability reporting
```

## For coding agents

- **Documentation index:** [`llms.txt`](https://cookiemonsterdev.github.io/kitchen/llms.txt) lists every page's Markdown URL.
- **App skills:** Install the skills of [`sous-files`](https://cookiemonsterdev.github.io/kitchen/docs/sous-files/start/agent-skills/), [`sous-realtime`](https://cookiemonsterdev.github.io/kitchen/docs/sous-realtime/start/agent-skills/) and [`sous-push`](https://cookiemonsterdev.github.io/kitchen/docs/sous-push/start/agent-skills/) to teach your coding agent how to integrate and host them.
- **Contributing with agents:** Repository rules live in [`AGENTS.md`](AGENTS.md) and each app's `AGENTS.md` and `GLOSSARY.md`.

## Contributing

Read [CONTRIBUTING.md](CONTRIBUTING.md) for local development commands, git hooks, Conventional Commits, adding a new app, and releasing. Report security vulnerabilities privately following [SECURITY.md](SECURITY.md).

## License

[MIT](LICENSE) © Mykhailo Toporkov. The `sous-files` Docker image bundles a GPL-licensed `ffmpeg` build; see [`apps/sous-files/README.md#licenses`](apps/sous-files/README.md#licenses) for details.
