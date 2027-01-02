---
title: Configuration
description: Every environment variable, and every field of the apps, API keys and webhooks.
order: 2
---

Every setting is an environment variable. Each also has a `_FILE` form that names a file holding the value, for example `SOUS_PUSH_API_KEYS_FILE=/run/secrets/api-keys`. Setting both forms is an error. An empty value counts as not set.

An invalid configuration stops startup with a list of all problems, which never shows a value. Unknown `SOUS_PUSH_` variables are logged and ignored, so an older version still starts during a rollback. An unknown field in the TOML of the apps, API keys or webhooks is an error, because it is mostly a typing mistake. A change needs a restart. Nodes that share a database need the same configuration.

| Variable | Default | Meaning |
| --- | --- | --- |
| `SOUS_PUSH_DATABASE_PATH` | required without a URL, `/data/sous-push.db` in the image | Absolute path of the [SQLite](#sqlite) file, which is created when it is missing |
| `SOUS_PUSH_DATABASE_URL` | none | URL of a [PostgreSQL](#postgresql) database, such as `postgres://user:password@host/database`. The path is then ignored |
| `SOUS_PUSH_APPS` | required | Your [apps](#apps) with the credentials of their providers, in TOML |
| `SOUS_PUSH_API_KEYS` | required | [API keys](#api-keys) for your backends, in TOML |
| `SOUS_PUSH_WEBHOOKS` | none | [Webhooks](#webhooks) that get the events of the apps, in TOML |
| `SOUS_PUSH_LISTEN_ADDR` | `0.0.0.0:8080` | Address of the HTTP server |
| `SOUS_PUSH_RETENTION_DAYS` | `30` | Days after which the records of finished messages are deleted, 1 to 400. See [Retention](#retention) |
| `SOUS_PUSH_ALLOWED_PRIVATE_ADDRESSES` | none | [Private addresses](#private-addresses) that sous-push may connect to, separated by spaces |
| `SOUS_PUSH_EXTRA_CA_FILE` | none | File with [certificates of authorities](#private-certificates), in PEM, to trust in addition to the public ones |
| `SOUS_PUSH_MAX_CONCURRENT_REQUESTS` | `1024` | Open API requests for each node. See [Limits](../api/#limits) |
| `SOUS_PUSH_LEASE_SECONDS` | `30` | How long after a crash another node takes over the work, 5 to 300. See [Several nodes](../../guides/hosting/#run-several-nodes) |
| `SOUS_PUSH_SHUTDOWN_TIMEOUT_SECONDS` | `30` | How long to finish open work after `SIGTERM`, 1 to 600. See [Stopping a node](#stopping-a-node) |
| `SOUS_PUSH_LOG` | `info` | [Log filter](https://docs.rs/tracing-subscriber/latest/tracing_subscriber/filter/struct.EnvFilter.html), such as `info,sous_push=debug` |
| `SOUS_PUSH_OTEL_ENABLED` | `false` | Export [telemetry](../../guides/telemetry/), configured with the standard `OTEL_` variables |
| `SOUS_PUSH_OTEL_HEADERS` | none | Headers for the collector, such as `authorization=Bearer%20abc` |

## Complete example

An app with all three providers, its backend and its webhook. The three files hold the settings, and the keys are in files next to them:

```toml
# apps.toml, which SOUS_PUSH_APPS_FILE names
[shop]
webhook = "main"
default_expiry = 86_400
client_origins = ["https://shop.example.com"]
client_secrets = ["<at least 32 random characters>"]

[shop.categories.orders]
name = "Orders"

[shop.categories.offers]
name = "Offers"

[shop.apns]
team_id = "TEAM123456"
topic = "com.example.shop"
key_id = "KEY1234567"
key_file = "/run/secrets/apns-key"

[shop.fcm]
service_account_file = "/run/secrets/firebase"

[shop.web_push]
subject = "mailto:push@example.com"
private_key_file = "/run/secrets/vapid-key"
default_link = "https://shop.example.com/"
```

```toml
# api-keys.toml, which SOUS_PUSH_API_KEYS_FILE names
[backend]
secret_sha256 = "<64 hexadecimal digits>"
apps = ["shop"]
permissions = ["messages:send", "messages:read", "users:read", "users:write", "users:erase"]
messages_per_user_per_minute = 60
```

```toml
# webhooks.toml, which SOUS_PUSH_WEBHOOKS_FILE names
[main]
url = "https://api.example.com/webhooks/push"
secrets = "whsec_..."
```

[Hosting](../../guides/hosting/#create-the-secrets) shows how to create the secrets, and a Compose file that uses these files. An app needs only the providers that it uses.

## Apps

`SOUS_PUSH_APPS` has one table for each app. Its name is the `{app}` in the paths of the [API](../api/), and has 1 to 32 characters from `a-z`, `0-9` and `-`. Apps know nothing of each other: each has its own users, devices, messages and credentials.

| Field | Default | Meaning |
| --- | --- | --- |
| `default_expiry` | `86400` | For how many seconds a message without [`expires_in`](../api/#send-a-message) can be sent, 0 to 2419200, which is 28 days |
| `time_zone` | none | Fallback IANA time zone (such as `Europe/Berlin`) for local-time sending and quiet hours when a device has none |
| `webhook` | none | Name of the [webhook](#webhooks) that gets the events of this app. Without one, the app has no events |
| `client_secrets` | none | List of secrets of at least 32 bytes that sign [client tokens](../api/#client-tokens) with HS256 |
| `client_public_keys` | none | List of P-256 public keys in PEM, with the line `BEGIN PUBLIC KEY`, that check client tokens with ES256 |
| `client_origins` | none | List of origins, such as `https://shop.example.com`, whose pages may use `/v1/client`. No `*` and no path. An app in a web view can have one such as `capacitor://localhost` |
| `categories` | none | [Categories](#categories) that messages may name, with preference defaults |
| `campaigns` | none | Default settings for [campaigns](#campaigns) |
| `apns`, `fcm`, `web_push`, `hms`, `harmonyos`, `ubuntu_touch`, `wns` | none | Credentials of the providers. A provider without its table is off, and a registration for it gets [`feature_off`](../api/#errors) |
| `templates`, `quiet_hours`, `limits`, `grouping`, `live_activities`, `only_when_needed`, `clear_everywhere`, `fallback`, `tracking`, `encryption`, `unified_push`, `kaios`, `direct` | off | [Optional features](#optional-features). Each is off until its table is configured |

Without `client_secrets` and `client_public_keys`, no client token is valid for the app, and only your backend can register devices.

A key or secret in the tables below can be in the field itself or in a file that the field with `_file` names. The path should be absolute. Both fields together, a missing file and an empty file are errors.

### Categories

```toml
[shop.categories.orders]
name = "Orders"
required = true

[shop.categories.offers]
default = "off"
```

The name of the table is what a message has in `category`: 1 to 32 characters from `a-z`, `0-9`, `-` and `_`. `name` is a name for people, and optional. `required` (default `false`) prevents users from turning the category off in preferences. `default` is `"on"` (default) or `"off"`, and cannot be `"off"` together with `required = true`.

Once an app lists a category, a message with any other is refused with `unknown_category`. This protects from typing mistakes, because Android shows a message with an unknown channel in the default one. An app without a list takes any category of up to 64 bytes. A message never needs a category.

### Campaigns

```toml
[shop.campaigns]
speed = 300000
```

| Field | Default | Meaning |
| --- | --- | --- |
| `speed` | none | How many devices a [campaign](../../guides/campaigns/#speed) of this app reaches in a minute with each provider. The `speed` of a campaign goes first. Without both, it is 200,000 with Firebase, and there is no limit with the others |

### Apple

```toml
[shop.apns]
team_id = "TEAM123456"
topic = "com.example.shop"
key_id = "KEY1234567"
key_file = "/run/secrets/apns-key"
```

| Field | Default | Meaning |
| --- | --- | --- |
| `team_id` | required | The 10 letters and digits of your team in the Apple developer account |
| `topic` | required | Bundle ID of the app for iOS |
| `macos_topic` | that of `topic` | Bundle ID of the app for macOS |
| `key_id` | required | The 10 letters and digits of the key |
| `key` or `key_file` | required | The whole text of the `.p8` file from Apple |
| `sandbox_key_id`, `sandbox_key` or `sandbox_key_file` | those of the key above | Another key for devices of the environment `sandbox`. Set the ID and the key, or neither |
| `retry_after` | `900` | Seconds to wait when Apple answers that it cannot take messages, 10 to 3600. Apple asks for at least 15 minutes |
| `max_connections` | `8` | Connections of each node to each of the two environments |
| `url`, `sandbox_url` | those of Apple | Another host, such as `https://127.0.0.1:8443`, without a path. For tests with a simulated Apple |

[Apple](../../providers/apns/) shows where these values come from.

### Firebase

```toml
[shop.fcm]
service_account_file = "/run/secrets/firebase"
```

| Field | Default | Meaning |
| --- | --- | --- |
| `service_account` or `service_account_file` | required | The JSON of a service account key, which has the ID of the project too |
| `messages_per_minute` | `600000` | The quota of your project. All nodes share it |
| `max_connections` | `16` | Connections of each node to Firebase |
| `url`, `token_url` | those of Google | Other addresses, for tests with a simulated Firebase |

[Firebase](../../providers/fcm/) shows how to create the account.

### Web Push

```toml
[shop.web_push]
subject = "mailto:push@example.com"
private_key_file = "/run/secrets/vapid-key"
default_link = "https://shop.example.com/"
```

| Field | Default | Meaning |
| --- | --- | --- |
| `subject` | required | How the operator of a push service can reach you: `mailto:name@host` or a URL with `https` |
| `private_key` or `private_key_file` | required without `keys` | The VAPID key: a P-256 key, as 32 bytes in base64url or in PEM |
| `keys` | none | Several VAPID keys instead of the one above, each with `private_key` or `private_key_file` |
| `default_link` | none | URL of at most 1,000 bytes that opens after a click on a message without `link`. Without it, every message of this app needs a [`link`](../api/#send-a-message) |

A browser subscribes with one VAPID key, and takes messages only from that key. To change it, give both with `keys`, and remove the old one when no browser uses it any more:

```toml
[shop.web_push]
subject = "mailto:push@example.com"

[[shop.web_push.keys]]
private_key_file = "/run/secrets/vapid-key-2027"

[[shop.web_push.keys]]
private_key_file = "/run/secrets/vapid-key-2026"
```

With several keys, a registration has to say which one the browser used, in [`vapid_key`](../api/#register-a-device). [Web Push](../../providers/web-push/) shows how to create a key.

### Huawei HMS

```toml
[shop.hms]
client_id = "100000001"
client_secret_file = "/run/secrets/hms-secret"
```

| Field | Default | Meaning |
| --- | --- | --- |
| `client_id` | required | OAuth client ID of your AppGallery Connect app |
| `client_secret` or `client_secret_file` | required | OAuth client secret |
| `max_connections` | `8` | Connections of each node to Huawei HMS |
| `url`, `token_url` | those of Huawei | Other addresses, for tests with a simulated HMS |

[Huawei HMS](../../providers/huawei/) explains setup, limits and error handling.

### HarmonyOS

```toml
[shop.harmonyos]
service_account_file = "/run/secrets/harmonyos"
category = "MARKETING"

[shop.harmonyos.receipts]
user = "harmony-receipt-user"
key_file = "/run/secrets/huawei-receipt-key"
```

| Field | Default | Meaning |
| --- | --- | --- |
| `service_account` or `service_account_file` | required | Huawei service account JSON (`project_id`, `key_id`, `sub_account`, `private_key`) |
| `client_id` | none | Optional client ID (reserved for notification revocation) |
| `category` | `"MARKETING"` | Default Huawei notification category when a message does not specify a documented Huawei category |
| `receipts` | none | Optional `[<app>.harmonyos.receipts]` with `user` and `key` / `key_file` for signed delivery receipts |
| `max_connections` | `8` | Connections of each node to Huawei Push Kit |
| `url` | that of Huawei | Another address, for tests with a simulated HarmonyOS push server |

[HarmonyOS Next](../../providers/harmonyos/) explains setup, limits, delivery receipts and error handling.

### Ubuntu Touch

```toml
[shop.ubuntu_touch]
app_id = "shop.example_shop"
```

| Field | Default | Meaning |
| --- | --- | --- |
| `app_id` | required | Ubuntu Touch application ID (`<package>_<app>`) |
| `clear_pending` | `false` | Clear pending messages on the server when sending a new one |
| `max_connections` | `4` | Connections of each node to the UBports push server |
| `url` | that of UBports | Another address, for tests with a simulated UBports server |

[Ubuntu Touch](../../providers/ubuntu-touch/) explains setup, limits and error handling.

### Windows (WNS)

```toml
[shop.wns]
tenant_id = "00000000-0000-0000-0000-000000000000"
client_id = "11111111-1111-1111-1111-111111111111"
client_secret_file = "/run/secrets/wns-secret"
```

| Field | Default | Meaning |
| --- | --- | --- |
| `tenant_id` | required | Microsoft Entra tenant ID |
| `client_id` | required | Application (client) ID |
| `client_secret` or `client_secret_file` | required | Client secret |
| `max_connections` | `8` | Connections of each node to WNS |
| `url`, `token_url` | those of Microsoft | Other addresses, for tests with a simulated WNS and Entra ID server |

[Windows (WNS)](../../providers/windows/) explains setup, limits, encryption and error handling.

### Optional features

Each optional feature is off until its table is added to an app. Calling an endpoint or using a field whose feature is off returns `409 feature_off`.

#### Templates (`[<app>.templates]`)

```toml
[shop.templates]
fallback_language = "en"
```

| Field | Default | Meaning |
| --- | --- | --- |
| `fallback_language` | required | BCP 47 language tag used when a device has no matching translation |

#### Quiet hours (`[<app>.quiet_hours]`)

```toml
[shop.quiet_hours]
from = "22:00"
to = "08:00"
then = "postpone"
```

| Field | Default | Meaning |
| --- | --- | --- |
| `from`, `to` | required | Start and end local time (`HH:MM`) |
| `then` | `"postpone"` | `"postpone"` until `to`, or `"drop"` |
| `categories` | all non-required | Categories covered by quiet hours |

#### Frequency caps (`[[<app>.limits]]`)

Up to 20 limit rules per app:

```toml
[[shop.limits]]
name = "marketing"
category = "offers"
messages = 3
per = "week"
```

| Field | Default | Meaning |
| --- | --- | --- |
| `name` | required | Unique rule name (1 to 32 chars from `a-z`, `0-9`, `-`, `_`) |
| `category` | all | Restrict this rule to one category |
| `messages` | required | Maximum messages per user in the period |
| `per` | required | `"hour"`, `"day"`, or `"week"` |

#### Grouping (`[<app>.grouping]`)

```toml
[shop.grouping]
window = 30
text = { en = "{{count}} new messages" }
```

| Field | Default | Meaning |
| --- | --- | --- |
| `window` | required | Batching window in seconds (5 to 3600) |
| `text` | required | Summary text per language; must include `{{count}}` |

#### Live Activities (`[<app>.live_activities]`)

```toml
[shop.live_activities]
```

Turns on Apple Live Activities endpoints for the app.

#### Only when needed (`[<app>.only_when_needed]`)

```toml
[shop.only_when_needed]
wait = 10
online_for = 120
realtime_secrets_file = "/run/secrets/realtime-secret"
```

| Field | Default | Meaning |
| --- | --- | --- |
| `wait` | `10` | Seconds that each message with `only_when_needed` waits, 1 to 300 |
| `online_for` | `120` | For how many seconds a report through the API that a user is online counts, 1 to 86400. It does not count for the events of sous-realtime, which hold until the next one, for at most 24 hours |
| `realtime_secrets` or `realtime_secrets_file` | none | The secrets (`whsec_…`) with which sous-realtime signs its events, with spaces between them. Without one, its events are refused |

The guide is [Only when needed](../../guides/only-when-needed/).

#### Clear everywhere (`[<app>.clear_everywhere]`)

```toml
[shop.clear_everywhere]
silent_updates = true
```

| Field | Default | Meaning |
| --- | --- | --- |
| `silent_updates` | `false` | Send a silent update to the user's other devices as soon as something was read. Without it, only the next notification clears |

The table alone turns the feature on. The guide is [Reading and clearing](../../guides/reading-and-clearing/).

#### Fallback (`[<app>.fallback]`)

Requires `webhook` on the app:

```toml
[shop]
webhook = "main"

[shop.fallback]
```

Turns on the field `fallback_after` of messages, and the event `message.fallback` when a message did not arrive or was not opened in time. See [Fallback](../../guides/fallback/).

#### Tracking (`[<app>.tracking]`)

```toml
[shop.tracking]
key_file = "/run/secrets/tracking-key"
```

| Field | Default | Meaning |
| --- | --- | --- |
| `key` or `key_file` | required | Signing key of at least 32 bytes for anonymous delivery and open tokens |

#### Encryption (`[<app>.encryption]`)

```toml
[shop.encryption]
neutral_text = { en = "You have a new message." }
required = false
```

| Field | Default | Meaning |
| --- | --- | --- |
| `neutral_text` | required | Non-sensitive placeholder text per language shown if the app cannot decrypt |
| `required` | `false` | When `true`, devices without a key fail with `encryption_key_missing`, and Live Activities, silent updates, and Windows toasts are skipped with `not_supported`. See [Payload encryption](../../guides/encryption/) |

#### UnifiedPush and KaiOS (`[<app>.unified_push]`, `[<app>.kaios]`)

Both require `[<app>.web_push]`:

```toml
[shop.web_push]
subject = "mailto:push@example.com"
private_key_file = "/run/secrets/vapid-key"

[shop.unified_push]
confirm = true
known_servers = ["https://ntfy.sh"]

[shop.kaios]
```

| Field | Default | Meaning |
| --- | --- | --- |
| `unified_push.confirm` | `false` | Require device confirmation before sending to UnifiedPush endpoints |
| `unified_push.known_servers` | none | Origins of known UnifiedPush distributors (such as `https://ntfy.sh`) that are exempt from the 16-place unknown-server cap |

See [UnifiedPush](../../providers/unifiedpush/) and [KaiOS](../../providers/kaios/).

#### Direct connection (`[<app>.direct]`)

```toml
[shop.direct]
ping = 60
```

| Field | Default | Meaning |
| --- | --- | --- |
| `ping` | `60` | WebSocket keepalive interval in seconds (10 to 300) |

See [Direct WebSocket](../../providers/direct/).

## API keys

```toml
[backend]
secret_sha256 = "<64 hexadecimal digits>"
apps = ["shop"]
permissions = ["messages:send", "messages:read"]
```

| Field | Default | Meaning |
| --- | --- | --- |
| `secret_sha256` | required | SHA-256 of the key that your backend sends, in hexadecimal. Two tables cannot have the same |
| `apps` | required | List of the apps that the key may use |
| `permissions` | required | List of what it may do |
| `requests_per_second` | no limit | API requests of this key |
| `recipients_per_second` | no limit | Recipients of the messages that this key sends |
| `messages_per_user_per_minute` | no limit | Messages of this key to each user. It protects your users from a mistake in your backend |

The name of the table is only for you. Create a long random key for each backend:

```sh
openssl rand -hex 32 | tr -d '\n' > secrets/api-key
openssl dgst -sha256 -r < secrets/api-key | cut -d' ' -f1
```

The last command prints the value of `secret_sha256`. sous-push knows only this hash, so nobody can read the key from its configuration.

To change a key without a break, add a second table with the new one, switch your backend, and remove the old table.

Each node counts for itself, so two nodes allow twice as much. The [API](../api/#limits) says what happens above a limit.

### Permissions

A key can do nothing that its list does not name:

| Permission | Allows |
| --- | --- |
| `messages:send` | Send, preview and cancel messages |
| `messages:read` | Read messages, their stories and "why not" |
| `campaigns:write` | Start, preview, pause, resume and cancel campaigns |
| `campaigns:read` | Read and preview campaigns, and ask why a user got nothing |
| `content:write` | Create, update and delete templates and segments |
| `content:read` | Read templates and segments, and count an audience |
| `users:read` | Read users, their devices, topics and preferences |
| `users:write` | Register, import and remove devices, change topics, update preferences, report status, mark read and send Live Activities |
| `users:erase` | Delete everything about a user |
| `events:read` | List the batches of events that were not delivered |
| `events:write` | Send such a batch again |
| `providers:read` | Read the state of the providers |

## Webhooks

`SOUS_PUSH_WEBHOOKS` has one table for each webhook, which apps name in `webhook`. Several apps can name the same one. The [guide](../../guides/webhooks/) explains the events and how to check their signature.

```toml
[main]
url = "https://api.example.com/webhooks/push"
secrets = "whsec_..."
events = ["message.failed", "message.expired", "device.removed", "provider.*"]
```

| Field | Default | Meaning |
| --- | --- | --- |
| `url` | required | Where the events are sent. It must have `https`, except for a host or address in [`SOUS_PUSH_ALLOWED_PRIVATE_ADDRESSES`](#private-addresses) |
| `secrets` | required | One text with the signing secrets, separated by spaces, the current one first. Each is `whsec_` and 24 to 64 bytes in base64 |
| `events` | all but `message.accepted` and `message.opened` | List of [events](../../guides/webhooks/#events), or patterns such as `message.*` or `campaign.*`. An empty list is an error |

## Network

A node speaks plain HTTP/1.1. API keys, tokens and the content of messages cross that connection, so put a [reverse proxy with TLS](../../guides/hosting/#put-a-reverse-proxy-in-front-of-it) in front of it unless the network is private. A node accepts 4096 connections. It closes one that sends no complete request for 75 seconds, or that reads nothing for 30 seconds.

A node opens connections to these hosts on port 443. They need no way in from the internet:

| Host | For |
| --- | --- |
| `api.push.apple.com`, `api.sandbox.push.apple.com` | Apple |
| `fcm.googleapis.com`, `oauth2.googleapis.com` | Firebase |
| The hosts of the endpoints that browsers register | Web Push. Each browser has its own push service |
| The hosts of your webhooks | Events |

Apple and Firebase need HTTP/2, which a firewall between must let through. Your webhooks must accept HTTP/1.1, as nearly all servers do.

### Private addresses

The endpoint of a browser comes from a device, so an attacker could register one that names a server in your network. sous-push therefore refuses endpoints with a private or reserved address: at the registration when the address is in the URL, and before it connects when a name leads to one. It also follows no redirects.

If you run a push server or a webhook in a private network, allow it. The list has networks, addresses and names of hosts:

```sh
SOUS_PUSH_ALLOWED_PRIVATE_ADDRESSES="192.168.1.7 fd00::12 push.internal"
```

Devices can then name these addresses in their endpoints too, so list single hosts and not networks. A webhook with `https` needs no entry, because its URL comes from you and not from a device. One with `http` does.

sous-push does not check which address the name of a webhook has. With `http`, make sure that DNS gives it only private addresses, because the events are not encrypted on the way.

### Private certificates

`SOUS_PUSH_EXTRA_CA_FILE` names the certificates of your own authorities. sous-push trusts them in addition to the public ones, for providers and webhooks. PostgreSQL has [`sslrootcert`](#postgresql) for this.

## Database

### SQLite

The database is one file, for one node. It must be on a local disk, never on a network file system, because SQLite's locking is unreliable there. It runs with WAL and `synchronous=FULL`, so an accepted message survives a power loss. It uses the files `<name>-wal` and `<name>-shm` next to it, which are part of the database.

Only the user who runs the node can read a new database. The mode of an existing file stays as it is.

### PostgreSQL

[Several nodes](../../guides/hosting/#run-several-nodes) need PostgreSQL. A node creates its tables in the first schema of the user's search path, which is usually `public`. Give sous-push a database of its own. The URL can have these parameters, and no others:

| Parameter | Meaning |
| --- | --- |
| `sslmode` | `verify-full` encrypts and checks the certificate and the name of the server, `verify-ca` only the certificate. `require` encrypts without a check, and the default, `prefer`, only if the server supports it |
| `sslrootcert` | File with the certificates of the authorities to trust, in addition to the public ones |
| `sslcert`, `sslkey` | Files with the certificate and key of the client |

Encode special characters of the password, such as `%23` for `#`.

## Retention

sous-push deletes old records by itself. Every hour, a node looks for those that are older than `SOUS_PUSH_RETENTION_DAYS`:

- **Finished messages,** with their deliveries and stories. After that, "[why not](../api/#ask-why-a-user-got-nothing)" answers that it cannot be known any more. The days count from the end of the message.
- **Finished campaigns,** with their parts, counts and tracking.
- **Batches of events** that could not be delivered (not before 4 days after their `due_at`).
- **Removed devices,** which stay until then to explain what happened to them.

These have other rules:

- **The title, text and data of a message** are deleted as soon as the message is finished, whatever the setting is. Nobody can read them through the API, not even before.
- **An `Idempotency-Key`** is kept for 24 hours.
- **Whether a user is online** is deleted about a day after it stopped counting.
- **What a user has read** is deleted about a day later, except for the time `read_at` of a delivery.
- **Devices that are registered and messages that wait** are never deleted because of their age. A message waits for 28 days at most.

To delete everything about one user, [erase the user](../api/#erase-a-user). [Hosting](../../guides/hosting/#plan-the-size-of-the-database) says how much space the records need.

## Stopping a node

After `SIGTERM` a node takes no more work and finishes what fits in `SOUS_PUSH_SHUTDOWN_TIMEOUT_SECONDS`. It gives the rest back for another node or the next start. This, closing the database and exporting the last telemetry can take 15 more seconds. Give the container that much time: Docker kills it after 10 seconds by default.

```yaml
stop_grace_period: 45s # Docker Compose
terminationGracePeriodSeconds: 45 # Kubernetes
```

Messages that were given back have [`server_restarted`](../reasons/) in their story, or `no_answer` when a provider had them and did not answer in time.
