---
title: Webhooks
description: Let your backend learn when channels get subscribers or lose them, and when users come or go.
order: 5
---

sous-realtime can tell your backend when a channel gets its first subscriber or loses the last one, and when a user comes online or goes offline. So your backend can, for example, read prices only while somebody looks at them, or send an email to those who are offline.

It sends events to one endpoint, as [Standard Webhooks](https://github.com/standard-webhooks/standard-webhooks/blob/main/spec/standard-webhooks.md) describes it, so its libraries can verify every request.

This is not how your backend [decides what a client may do](../authentication/#ask-your-backend). No client waits for a webhook.

## Turn it on

Make a secret next to [the others](../hosting/#create-the-secrets). Your backend needs it too:

```sh
echo "whsec_$(openssl rand -base64 32)" > secrets/webhook
```

Then add it to the [Compose file](../hosting/#start-it):

```yaml
services:
  sous-realtime:
    environment:
      SOUS_REALTIME_WEBHOOK_URL: https://app.example.com/realtime/events
      SOUS_REALTIME_WEBHOOK_SECRETS_FILE: /run/secrets/webhook
    secrets: [token-secret, api-keys, webhook]
secrets:
  webhook: { file: secrets/webhook }
```

Without Docker, the [service](../hosting/#run-it-without-docker) needs one more `LoadCredential`, and two more lines with `Environment` for these variables. The file is then `%d/webhook`.

Use `https` outside a private network: the signature protects an event from changes, not from being read.

Now choose what your backend learns:

```toml
# SOUS_REALTIME_NAMESPACES
[prices]
subscribe = "everyone"
webhooks = true
empty_delay = "10s"
```

```sh
export SOUS_REALTIME_STATUSES="online,away"
export SOUS_REALTIME_STATUS_WEBHOOKS=true
```

## Events

| Type | Sent when | `data` |
| --- | --- | --- |
| `channel.occupied` | A channel has subscribers, and had none before | `channel` |
| `channel.empty` | A channel has had no subscribers for the time `empty_delay` of its namespace, 10 seconds by default | `channel` |
| `user.online` | A user has any [status](../status/), and was `offline` before | `id` |
| `user.offline` | A user is `offline`, after the [delay for that](../../reference/configuration/#statuses) | `id`, and `last_active` if the server knows it |

Your backend also gets these events about [hidden](../status/#hide-somebody) users, as they really are. A change between other statuses, such as from `online` to `away`, causes no event.

## Body

A request brings up to 100 events:

```json
{
  "type": "batch",
  "timestamp": "2026-12-25T12:27:43.012Z",
  "data": {
    "events": [
      {
        "type": "channel.occupied",
        "timestamp": "2026-12-25T12:27:42.345Z",
        "data": { "channel": "prices:gold" }
      },
      {
        "type": "user.offline",
        "timestamp": "2026-12-25T12:27:42.498Z",
        "data": { "id": "42", "last_active": 1798201600 }
      }
    ]
  }
}
```

The `timestamp` of an event is when that was true. Answer `2xx` to types you do not know and ignore fields you do not know. Both may be added.

## They tell a state, not a history

An event says what is true now, and not everything that has happened. When a channel is empty for a moment, or somebody comes and goes before your backend has learned about it, there is no event. So after a failure of your backend you get the current state, and not all the changes that you have missed.

- **Expect duplicates.** An event is sent until your backend has answered. When the answer gets lost, the event comes again, and can then be in another request with another `webhook-id`. So handle it in a way that does no harm twice, such as by storing `online = true`.
- **Of two events about the same channel or user, the one with the later `timestamp` counts.** They are never sent at the same time. But a request that has timed out can still be at work in your backend while the next one arrives.

## Verify

Every request has these headers:

| Header | Value |
| --- | --- |
| `webhook-id` | ID of the request |
| `webhook-timestamp` | Unix time at which it was sent, in seconds |
| `webhook-signature` | One `v1,<base64>` for each configured secret, with spaces between them |
| `traceparent` | The trace, with [telemetry](../telemetry/#traces-and-logs) |
| `user-agent` | `sous-realtime/` and the version |

Verify the body as you received it, before you parse it. With the [`standardwebhooks`](https://www.npmjs.com/package/standardwebhooks) package:

```js
import { Webhook } from "standardwebhooks";

export async function takeEvents(request, secret, handle) {
  const body = await request.text();
  let batch;
  try {
    batch = new Webhook(secret).verify(body, Object.fromEntries(request.headers));
  } catch {
    return new Response(null, { status: 400 });
  }
  for (const { type, timestamp, data } of batch.data.events) {
    await handle(type, new Date(timestamp), data);
  }
  return new Response(null, { status: 204 });
}
```

There are [libraries for other languages](https://github.com/standard-webhooks/standard-webhooks/tree/main/libraries). To verify without one:

1. Reject the request if `webhook-timestamp` is more than 5 minutes away from now.
2. Decode the part of your secret after `whsec_` from base64. This is the key.
3. Join `webhook-id`, `webhook-timestamp` and the raw body with dots: `<id>.<timestamp>.<body>`.
4. Compute its HMAC-SHA256 with the key and encode it in base64.
5. Accept the request if any signature in `webhook-signature` equals `v1,<result>`. Compare in constant time.

## Answer

Answer with any `2xx` status within 15 seconds. It counts for all events of the request, and the body of the answer is ignored. Everything else is a failed try: another status, a timeout, a connection error, or a redirect, which is never followed.

After a failed try, the node waits for about a second. The wait then doubles up to 5 minutes, and nothing is given up: what is true at that time is sent. If your backend answers with a `Retry-After`, the node waits at least that long, but also not longer than 5 minutes. A node has at most 4 requests on their way at the same time.

The metric [`sous_realtime.webhook.events`](../telemetry/#metrics) counts the events that your backend has taken, and those of failed tries.

## When a node stops

One node keeps in its memory what your backend knows. Before it stops, it says that its channels are empty and its users offline, for up to 5 seconds. After a crash it cannot do that. So when your backend has to be sure, it compares what it knows with [`channels`](../../reference/api/#channels) and [`status`](../../reference/api/#status) after a restart.

[Several nodes with Redis](../hosting/#run-several-nodes) keep it there, and another node sends what is left. After a crash this takes about 20 seconds, and about a minute for what the node was sending just then. When Redis itself loses its data, your backend learns again about everything that is there, but not about what has ended in the meantime.

## Rotate the secret

1. Create a new secret and put it first: `SOUS_REALTIME_WEBHOOK_SECRETS="whsec_new whsec_old"`. Restart every node. Each request now has a signature for both.
2. Switch your backend to the new secret.
3. Remove the old secret from the setting and restart every node.
