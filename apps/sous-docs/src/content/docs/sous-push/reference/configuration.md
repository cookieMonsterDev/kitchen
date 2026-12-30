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
| `webhook` | none | Name of the [webhook](#webhooks) that gets the events of this app. Without one, the app has no events |
| `client_secrets` | none | List of secrets of at least 32 bytes that sign [client tokens](../api/#client-tokens) with HS256 |
| `client_public_keys` | none | List of P-256 public keys in PEM, with the line `BEGIN PUBLIC KEY`, that check client tokens with ES256 |
| `client_origins` | none | List of origins, such as `https://shop.example.com`, whose pages may use `/v1/client`. No `*` and no path. An app in a web view can have one such as `capacitor://localhost` |
| `categories` | none | [Categories](#categories) that messages may name |
| `apns`, `fcm`, `web_push` | none | Credentials of the providers. A provider without its table is off, and a registration for it gets [`feature_off`](../api/#errors) |

Without `client_secrets` and `client_public_keys`, no client token is valid for the app, and only your backend can register devices.

A key or secret in the tables below can be in the field itself or in a file that the field with `_file` names. The path should be absolute. Both fields together, a missing file and an empty file are errors.

### Categories

```toml
[shop.categories.orders]
name = "Orders"

[shop.categories.offers]
```

The name of the table is what a message has in `category`: 1 to 32 characters from `a-z`, `0-9`, `-` and `_`. `name` is a name for people, and optional. sous-push does not show it anywhere, so it is only for the reader of the file.

Once an app lists a category, a message with any other is refused with `unknown_category`. This protects from typing mistakes, because Android shows a message with an unknown channel in the default one. An app without a list takes any category of up to 64 bytes. A message never needs a category.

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
| `users:read` | Read users and their devices |
| `users:write` | Register and remove devices |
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
| `events` | all but `message.accepted` | List of [events](../../guides/webhooks/#events), or patterns such as `message.*`. An empty list is an error |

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
- **Batches of events** that could not be delivered.
- **Removed devices,** which stay until then to explain what happened to them.

These have other rules:

- **The title, text and data of a message** are deleted as soon as the message is finished, whatever the setting is. Nobody can read them through the API, not even before.
- **An `Idempotency-Key`** is kept for 24 hours.
- **Devices that are registered and messages that wait** are never deleted because of their age. A message waits for 28 days at most.

To delete everything about one user, [erase the user](../api/#erase-a-user). [Hosting](../../guides/hosting/#plan-the-size-of-the-database) says how much space the records need.

## Stopping a node

After `SIGTERM` a node takes no more work and finishes what fits in `SOUS_PUSH_SHUTDOWN_TIMEOUT_SECONDS`. It gives the rest back for another node or the next start. This, closing the database and exporting the last telemetry can take 15 more seconds. Give the container that much time: Docker kills it after 10 seconds by default.

```yaml
stop_grace_period: 45s # Docker Compose
terminationGracePeriodSeconds: 45 # Kubernetes
```

Messages that were given back have [`server_restarted`](../reasons/) in their story, or `no_answer` when a provider had them and did not answer in time.
