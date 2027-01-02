---
name: sous-push-hosting
description: >
  Use when deploying or operating sous-push: SOUS_PUSH_* environment variables, _FILE secrets and
  TOML configuration, SQLite vs multi-node PostgreSQL, turning on optional features, setting up
  provider credentials (APNs, FCM, Web Push, UnifiedPush with known_servers, KaiOS, Huawei HMS,
  HarmonyOS Next with delivery receipts, Ubuntu Touch, Windows WNS, direct WebSocket), SSRF and
  private-address rules, OpenTelemetry metrics/traces/logs, SIGTERM graceful shutdown, non-root
  multi-arch Docker image, backups, retention, erasure, upgrades and performance tuning.
metadata:
  purpose: >-
    Takes a deployment from nothing to a running, hardened sous-push server on one or many nodes,
    with configured providers, monitoring, backups and clean upgrades.
  type: lifecycle
  library: 'sous-push'
  library_version: '0.1.0'
requires:
  - sous-push
sources:
  - 'cookieMonsterDev/kitchen:apps/sous-push/README.md'
  - 'cookieMonsterDev/kitchen:apps/sous-push/Dockerfile'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-push/guides/hosting.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-push/reference/configuration.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-push/guides/telemetry.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-push/guides/webhooks.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-push/reference/performance.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-push/providers/platforms.md'
---

# sous-push hosting

This skill builds on `sous-push`. Read it first for shared rules and vocabulary.

## Setup

Use the multi-arch (`amd64`, `arm64`) non-root distroless Docker image
`ghcr.io/cookiemonsterdev/sous-push:<version>` (UID `65532`, no shell, built-in `HEALTHCHECK`), or
the release binary with systemd (`DynamicUser=yes` and `LoadCredential=`). Follow the
[hosting guide](https://cookiemonsterdev.github.io/kitchen/docs/sous-push/guides/hosting/):

- Put secrets in uncommitted files mounted into `/run/secrets/` and referenced via `SOUS_PUSH_*_FILE`
  (and `*_file` keys inside `apps.toml`). Never set both a variable and its `_FILE` form.
- Store only SHA-256 hex hashes (`secret_sha256`) in `api-keys.toml`.
- Keep `/data` (SQLite) on a local disk volume, never NFS/SMB.
- Bind `127.0.0.1:8080` behind a TLS reverse proxy with `client_max_body_size 5m` (batches can be
  4 MiB) and `keepalive_timeout < 75s`. Expose only `/v1/client/` publicly if apps register
  directly; add `Upgrade: websocket` and `Connection: Upgrade` for `/v1/client/socket` if using
  direct transport.
- Set `stop_grace_period: 45s` (Docker) or `TimeoutStopSec=45` (systemd).
- Keep mounted secret files readable by UID `65532`, with `chmod 700` on their host folder.

## Core Patterns

### Configuration (`SOUS_PUSH_*` and TOML)

Every env var has a `_FILE` variant. Invalid configuration stops startup with all errors listed and
no secret values printed. Unknown `SOUS_PUSH_*` variables are logged and ignored (safe rollbacks),
while unknown TOML fields are errors. All nodes sharing a database must run the same configuration.

| Variable | Default | Purpose |
| --- | --- | --- |
| `SOUS_PUSH_DATABASE_PATH` | `/data/sous-push.db` in image | SQLite file path (ignored when `DATABASE_URL` is set) |
| `SOUS_PUSH_DATABASE_URL` | none | PostgreSQL URL (`sslmode=verify-full`) for multi-node |
| `SOUS_PUSH_APPS` (`_FILE`) | required | TOML `[<app>]` tables: providers, categories, optional features |
| `SOUS_PUSH_API_KEYS` (`_FILE`) | required | TOML `[<name>]` tables: `secret_sha256`, `apps`, `permissions`, limits |
| `SOUS_PUSH_WEBHOOKS` (`_FILE`) | none | TOML `[<name>]` tables: `url`, `secrets`, optional `events` |
| `SOUS_PUSH_LISTEN_ADDR` | `0.0.0.0:8080` | HTTP/1.1 listen address |
| `SOUS_PUSH_RETENTION_DAYS` | `30` | Days (1–400) to keep finished messages, campaigns, removed devices |
| `SOUS_PUSH_ALLOWED_PRIVATE_ADDRESSES` | none | Space-separated hosts/IPs/CIDRs exempt from private-network block |
| `SOUS_PUSH_EXTRA_CA_FILE` | none | PEM bundle of extra trusted CAs for providers and webhooks |
| `SOUS_PUSH_MAX_CONCURRENT_REQUESTS` | `1024` | Open API requests per node |
| `SOUS_PUSH_LEASE_SECONDS` | `30` | Node crash takeover window (5–300 s) |
| `SOUS_PUSH_SHUTDOWN_TIMEOUT_SECONDS` | `30` | Drain budget on `SIGTERM` (1–600 s) |
| `SOUS_PUSH_LOG` | `info` | `EnvFilter` (e.g. `info,sqlx=error`) |
| `SOUS_PUSH_OTEL_ENABLED` | `false` | Export OTLP/HTTP protobuf traces, metrics and logs |
| `SOUS_PUSH_OTEL_HEADERS` (`_FILE`) | none | Percent-encoded OTLP auth headers |

### SQLite vs PostgreSQL (multi-node)

- **SQLite (one node):** WAL + `synchronous=FULL` on local disk; zero external dependencies. Never
  share one SQLite file across machines or network file systems.
- **PostgreSQL (several nodes):** use PostgreSQL 18 (dedicated database), `sslmode=verify-full`,
  and allow **14 connections per node** plus rolling-upgrade headroom. With PgBouncer, use session
  mode and `ignore_startup_parameters = extra_float_digits`.
- **Clock sync:** run NTP everywhere. Above 2 s drift from PostgreSQL, a node logs a warning; above
  2.5 s, `/health/ready` returns `503`.
- **Limits across nodes:** API key rate limits count per node; FCM `messages_per_minute` is shared.
  Migrations run automatically on startup and stay backward-compatible for rolling upgrades.

### Optional features (all off by default)

Add a feature's TOML table under `[<app>]` to turn it on. When off, it runs no background tasks,
adds zero database queries to sending, and returns `409 feature_off` naming the missing setting:

| Table | Key settings |
| --- | --- |
| `[<app>.templates]` | `fallback_language` (required) |
| `[<app>.quiet_hours]` | `from`, `to` (`HH:MM`), `then` (`"postpone"` \| `"drop"`), optional `categories` |
| `[[<app>.limits]]` | Up to 20 rules: `name`, optional `category`, `messages`, `per` (`hour`\|`day`\|`week`) |
| `[<app>.grouping]` | `window` (5–3600 s), `text = { en = "{{count}} new messages" }` |
| `[<app>.live_activities]` | Empty table; requires `apns` (or `fcm` for migrated iOS) |
| `[<app>.only_when_needed]` | `wait` (10 s), `online_for` (120 s), optional `realtime_secrets_file` |
| `[<app>.clear_everywhere]` | `silent_updates = false \| true` |
| `[<app>.fallback]` | Empty table; requires `webhook` on the app |
| `[<app>.tracking]` | `key_file` (≥32 bytes) |
| `[<app>.encryption]` | `neutral_text = { en = "..." }`, `required = false \| true` |
| `[<app>.unified_push]` | Requires `web_push`; `confirm = false \| true`, `known_servers = [...]` |
| `[<app>.kaios]` | Empty table; requires `web_push` |
| `[<app>.direct]` | `ping = 60` (10–300 s) |

### Providers and credentials

Configure only the providers an app uses (all support `*_file` for secrets):

| Provider table | Required credentials & key notes |
| --- | --- |
| `[<app>.apns]` | `team_id`, `topic` (optional `macos_topic`), `key_id`, `key_file` (`.p8`), optional `sandbox_key_*`, `retry_after` (default `900` s per Apple), `max_connections` (`8`). Keep HTTP/2 open on `:443`. |
| `[<app>.fcm]` | `service_account_file` (JSON; needs **FCM API Admin** role for `--read-topics`), `messages_per_minute` (`600000`), `max_connections` (`16`). |
| `[<app>.web_push]` | `subject` (`mailto:` or `https://`), `private_key_file` (or `[[<app>.web_push.keys]]` for zero-downtime VAPID rotation), `default_link`. |
| `[<app>.unified_push]` | Uses `web_push`. Add operator-trusted origins (e.g. `https://ntfy.example.org`) to `known_servers` to bypass the 16-place unknown-server cap (192 stranger origins/node). |
| `[<app>.kaios]` | Uses `web_push`; supports `aes128gcm` (3/4) and `aesgcm` (2.5). |
| `[<app>.hms]` | AppGallery Connect OAuth `client_id`, `client_secret_file`, `max_connections` (`8`). |
| `[<app>.harmonyos]` | Service account JSON `service_account_file`, `category` (default `MARKETING`), optional `[<app>.harmonyos.receipts]` (`user`, `key_file`) for `POST /v1/apps/{app}/huawei-receipts` (needed to detect uninstalled tokens). |
| `[<app>.ubuntu_touch]` | `app_id` (`<package>_<app>`), optional `clear_pending`, `max_connections` (`4`). No credentials. |
| `[<app>.wns]` | Microsoft Entra ID `tenant_id`, `client_id`, `client_secret_file`, `max_connections` (`8`). |
| `[<app>.direct]` | `ping` (60 s); reverse proxy must pass WebSocket upgrades to `/v1/client/socket`. Max 10,000 sockets/node. |

### SSRF and network protection

- Web Push, UnifiedPush and KaiOS endpoints come from untrusted devices: sous-push blocks private,
  loopback, link-local, CGNAT and IPv4-mapped/NAT64 IPv6 addresses at registration **and** after DNS
  resolution (dialing the checked IP directly), and never follows HTTP redirects.
- Allow internal push distributors or `http://` webhooks only by listing single hosts/IPs in
  `SOUS_PUSH_ALLOWED_PRIVATE_ADDRESSES`. Trust private CAs with `SOUS_PUSH_EXTRA_CA_FILE`.

### Telemetry, health and graceful shutdown

- **Health:** `GET /health/live` (process alive) and `GET /health/ready` (DB writable, disk not
  full, PostgreSQL clock drift ≤2.5 s). Neither depends on external providers or webhooks.
- **Logs:** JSON on stdout; never logs content, addresses, tokens, keys or webhook bodies. Outages
  log once (`an outage began`, `the outage lasts` every 5 min, `the outage is over`).
- **OpenTelemetry:** `SOUS_PUSH_OTEL_ENABLED=true` + `OTEL_EXPORTER_OTLP_ENDPOINT=http://collector:4318`
  (OTLP/HTTP protobuf only; no gRPC). Use `parentbased_traceidratio` under heavy traffic.
- **Alerts:** alert on `sous_push.provider.paused == 1` (especially `credentials_refused`,
  `topic_refused`, `domain_blocked`), growing `sous_push.queue.oldest.age`, `sous_push.lease.lost`,
  `sous_push.clock.difference`, `503` responses, and `provider.alert` webhooks. For
  `sous_push.queue.*` and `sous_push.campaign.running`, take `max` across nodes, not `sum`.
- **Graceful shutdown (`SIGTERM`):** stops accepting new work, finishes in-flight requests up to
  `SOUS_PUSH_SHUTDOWN_TIMEOUT_SECONDS` (30 s), closes direct sockets (`1001`), returns remaining
  messages immediately (no 30 s lease wait), and flushes telemetry.

### Backup, retention, erasure and performance tuning

- **SQLite backup:** use `sqlite3 /data/sous-push.db "VACUUM INTO '/backup/...'"` (never raw `cp`
  on a live DB and never `.backup`, which restarts on writes). Reclaim disk offline with `VACUUM`.
- **Retention & privacy:** `SOUS_PUSH_RETENTION_DAYS` (default 30) prunes finished messages,
  campaigns, failed event batches (≥4 days) and removed devices hourly. Message title/text/data are
  deleted as soon as the message finishes. Remember that reverse-proxy access logs contain user IDs
  in paths and are outside sous-push erasure.
- **Performance tuning:** keep PostgreSQL close to the nodes (accept waits on DB commit); tune
  `campaigns.speed`, `fcm.messages_per_minute`, `max_connections` and `unified_push.known_servers`;
  budget ~150 MB RAM per node (and up to 10,000 direct WebSockets per node).

## Common Mistakes

- **CRITICAL — Running SQLite on NFS/EFS or across two containers.** Locking breaks and corrupts the
  database. Use a local volume for one node or PostgreSQL for multiple nodes.
- **CRITICAL — Exposing port 8080 without TLS or leaving `/v1/apps/*` public.** API keys and message
  contents cross HTTP/1.1 in plaintext; keep admin routes private and TLS-terminated.
- **HIGH — Leaving Docker's default 10 s stop timeout.** Work is cut off mid-flight and waits for
  lease expiry (25–35 s). Set `stop_grace_period: 45s`.
- **HIGH — Replacing a single VAPID key directly.** Existing browser subscriptions break with
  `vapid_key_missing`. Add both under `[[<app>.web_push.keys]]` during rotation.
- **HIGH — Backing up live SQLite with `cp` or `.backup`.** Use `VACUUM INTO` instead.
- **HIGH — Summing `sous_push.queue.*` across nodes.** Every node reports the shared queue; take
  the maximum.
- **MEDIUM — Adding a new TOML field before upgrading all nodes.** Older nodes reject unknown TOML
  fields on startup. Upgrade every node first, then deploy config using new fields.
- **MEDIUM — Forgetting `known_servers` for a self-hosted UnifiedPush distributor.** Without it,
  traffic is capped at 16 places per lane like an unknown stranger server.

## Completion

- `/health/ready` returns `200`, logs show `listening` with no unknown-variable warnings, and
  `GET /v1/apps/{app}/providers` lists all configured providers.
- Test message and webhook succeed, and survive a container restart without losing devices or state.
- Secrets live only in uncommitted files mounted read-only; `stop_grace_period` is `45s`.

## References

- [Hosting](https://cookiemonsterdev.github.io/kitchen/docs/sous-push/guides/hosting/), [Configuration](https://cookiemonsterdev.github.io/kitchen/docs/sous-push/reference/configuration/) and [Telemetry](https://cookiemonsterdev.github.io/kitchen/docs/sous-push/guides/telemetry/).
- [Performance](https://cookiemonsterdev.github.io/kitchen/docs/sous-push/reference/performance/) and [Platforms](https://cookiemonsterdev.github.io/kitchen/docs/sous-push/providers/platforms/).
