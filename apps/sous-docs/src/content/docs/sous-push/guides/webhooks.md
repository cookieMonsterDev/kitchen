---
title: Webhooks
description: The events that sous-push sends to your backend, how to check that they are genuine, and when they are sent again.
order: 4
---

sous-push can tell your backend when a message failed, when a device is gone, or when a provider has a problem. It sends such events to a URL of yours. Without a webhook everything else works the same, and you can always ask the [API](../../reference/api/#read-a-message).

It follows [Standard Webhooks](https://github.com/standard-webhooks/standard-webhooks/blob/main/spec/standard-webhooks.md), so the libraries for this standard can check every request.

## Turn it on

Create a secret. sous-push signs its requests with it, and your backend checks the signature:

```sh
echo "whsec_$(openssl rand -base64 32)"
```

Give the webhook a table in [`SOUS_PUSH_WEBHOOKS`](../../reference/configuration/#webhooks), and name it in each app that should use it:

```toml
# webhooks.toml
[main]
url = "https://api.example.com/webhooks/push"
secrets = "whsec_..."
```

```toml
# apps.toml
[shop]
webhook = "main"
```

An app without `webhook` has no events. Several apps can name the same webhook. Each event has the name of its `app`.

- **Give each app its own webhook if you have an API key for each app.** A key can [list the batches of a webhook and send them again](../../reference/api/#send-events-again) only if it may use every app that names this webhook.
- **Use `https` for a webhook outside of your private network.** sous-push does not [check the address](../../reference/configuration/#private-addresses) behind the name.

## Events

| Type | Sent when |
| --- | --- |
| `message.failed` | A message is finished, and no provider took it. At least one delivery failed |
| `message.expired` | It is finished, because it could not be sent in time |
| `message.cancelled` | It is finished, because you [cancelled](../../reference/api/#cancel-a-message) it or erased its user |
| `message.replaced` | It is finished, because a newer message with the same `replace_key` came before a provider took it |
| `message.skipped` | It is finished, no provider took it and nothing failed, but its deliveries stopped in different ways: one was replaced and another cancelled, for example |
| `message.delayed` | A provider makes a delivery wait for more than 30 seconds. Once for each delivery |
| `message.fallback` | A message with `fallback_after` was not delivered or opened in time |
| `campaign.started` | A campaign began sending |
| `campaign.paused` | A campaign was paused |
| `campaign.resumed` | A paused campaign resumed sending |
| `campaign.finished` | A campaign finished sending to its audience |
| `campaign.cancelled` | A campaign was cancelled |
| `campaign.progress` | The counts of a running campaign have changed. It comes about every 10 seconds |
| `device.removed` | A device lost its address, and not because you removed it: the provider says that it is gone, another device registered the address, the app replaced it, or the user has more than 100 devices |
| `provider.alert` | A provider has a [problem that a person has to solve](../../reference/reasons/#reasons-for-an-alert), such as refused credentials |
| `provider.recovered` | This problem is over |
| `user.erased` | Everything about an [erased user](../../reference/api/#erase-a-user) is deleted |
| `message.accepted` | A message is finished, and a provider took it for at least one device. **Off by default** |
| `message.opened` | A tracked notification was opened by the user. **Off by default** |

`message.accepted` and `message.opened` come for high-volume traffic that many backends do not need. To get them, name them in [`events`](../../reference/configuration/#webhooks):

```toml
[main]
url = "https://api.example.com/webhooks/push"
secrets = "whsec_..."
events = ["message.*", "device.removed", "provider.*", "user.erased"]
```

**A message that was accepted for one device but not for another ends as `accepted`.** So by default you get no event about the device that failed. If it is gone, `device.removed` tells you, and `provider.alert` if a provider has a problem.

## Body

Every request has a batch of 1 to 500 events, also when there is only one:

```json
{
  "type": "batch",
  "timestamp": "2026-12-29T17:53:25.792Z",
  "data": {
    "events": [
      {
        "type": "message.failed",
        "timestamp": "2026-12-29T17:53:25.792Z",
        "data": {
          "app": "shop",
          "id": "msg_01a2c2ef811e76248f25069f99592593",
          "reason": "no_device",
          "recipients": 1,
          "accepted": 0,
          "failed": 1,
          "stopped": 0,
          "problems": [{ "user": "bob", "device": null, "status": "failed", "reason": "no_device" }],
          "more_problems": 0
        }
      },
      {
        "type": "device.removed",
        "timestamp": "2026-12-29T17:53:25.801Z",
        "data": {
          "app": "shop",
          "user": "ann",
          "device": "ann-phone",
          "platform": "ios",
          "reason": "device_gone"
        }
      }
    ]
  }
}
```

The `data` of an event depends on its type:

| Type | Fields besides `app` |
| --- | --- |
| `message.accepted`, `.failed`, `.expired`, `.cancelled`, `.replaced`, `.skipped` | `id`, `reason`, `recipients`, `accepted`, `failed`, `stopped`, `problems`, `more_problems`, `traceparent` |
| `message.delayed` | `id`, `user`, `device`, `reason`, `until` |
| `message.fallback` | `id`, `user`, `category`, `reason`, `waited_seconds` |
| `message.opened` | `id`, `campaign`, `user`, `device`, `opened_at` |
| `campaign.started`, `.paused`, `.resumed`, `.finished`, `.cancelled` | `id`, `name`, `reason`, `scanned`, `devices`, `accepted`, `failed`, `stopped`, `reasons` |
| `campaign.progress` | `id`, `name`, `scanned`, `devices`, `accepted`, `failed`, `stopped`, `per_minute` |
| `device.removed` | `user`, `device`, `platform`, `reason` |
| `provider.alert`, `provider.recovered` | `provider`, `scope`, `reason`, `count`, `since` |
| `user.erased` | `user` |

- `reason` is the code of a [reason](../../reference/reasons/). It is missing when the deliveries of a message ended for different ones.
- `recipients` counts the users or devices that the message names, and `accepted`, `failed` and `stopped` the [deliveries](../../reference/api/#read-a-message). `accepted` can be larger than `recipients`, because a user can have several devices.
- `problems` has at most 100 deliveries that were not accepted. `more_problems` is the number of the others: those above 100, and those that ended earlier than the rest. [Read the message](../../reference/api/#read-a-message) to see all of them.
- `traceparent` is there only when the request that sent the message belongs to a [sampled trace](../telemetry/#traces).
- The title, text and data of a message are never in an event, and neither is the address of a device.

New types and fields can be added. Answer `2xx` to those you do not know, and ignore them.

## Check the signature

Anyone can send a request to your URL, so check that it is from sous-push before you use it. This is a complete receiver for Node.js without other packages:

```js
import { createHmac, timingSafeEqual } from "node:crypto";
import { createServer } from "node:http";

const secrets = process.env.WEBHOOK_SECRETS.split(" ");
const keys = secrets.map((secret) => Buffer.from(secret.slice("whsec_".length), "base64"));

function isGenuine(headers, body) {
  const id = headers["webhook-id"];
  const timestamp = headers["webhook-timestamp"];
  const age = Math.abs(Date.now() / 1000 - Number(timestamp));
  if (!(age <= 300)) return false;

  const signatures = (headers["webhook-signature"] ?? "").split(" ").map((text) => Buffer.from(text));
  return keys.some((key) => {
    const hmac = createHmac("sha256", key).update(`${id}.${timestamp}.`).update(body);
    const expected = Buffer.from(`v1,${hmac.digest("base64")}`);
    return signatures.some((signature) => signature.length === expected.length && timingSafeEqual(signature, expected));
  });
}

const server = createServer(async (request, response) => {
  const chunks = [];
  for await (const chunk of request) chunks.push(chunk);
  const body = Buffer.concat(chunks);
  if (!isGenuine(request.headers, body)) {
    response.writeHead(400).end();
    return;
  }
  for (const event of JSON.parse(body).data.events) {
    console.log(request.headers["webhook-id"], event.type, event.data);
  }
  response.writeHead(204).end();
});
server.listen(process.env.PORT ?? 3000);
```

- **Use the body as it arrived.** After parsing and writing the JSON again, the signature no longer matches.
- **Compare in constant time,** as `timingSafeEqual` does.
- **Refuse old timestamps,** here after 5 minutes. Otherwise someone who recorded a request can send it again later.

The headers of a request:

| Header | Value |
| --- | --- |
| `webhook-id` | ID of the batch, such as `evt_01a2…`. It is the same for every try |
| `webhook-timestamp` | Unix time of this try, in seconds |
| `webhook-signature` | One `v1,<base64>` for each configured secret, separated by spaces |
| `traceparent` | Trace of this request, when [telemetry](../telemetry/#traces) is on |
| `content-type` | `application/json` |
| `user-agent` | `sous-push/<version>` |

The signature is the HMAC-SHA256 of `<webhook-id>.<webhook-timestamp>.<body>`. Its key is the part of the secret after `whsec_`, decoded from base64. There are [libraries for many languages](https://github.com/standard-webhooks/standard-webhooks/tree/main/libraries).

## Answer

Answer with any `2xx` status within 15 seconds. Store the events and do slow work afterwards. Everything else is a failed try: another status, a timeout, a connection error, or a redirect, which is never followed.

- **Expect duplicates.** Every batch is sent at least once. It is repeated when your answer gets lost, for example. Remember each `webhook-id` that you handled.
- **Expect any order.** Batches are sent at the same time and retried separately, so `provider.recovered` can arrive before `provider.alert`. Compare the `timestamp` of the events.
- **Expect several requests at once,** up to 32 from each node. Events of [urgent](../sending/) messages have their own batches, and do not wait behind others.

A webhook that is slow or down never delays a message, and does not delay the events for another webhook.

## Retries

A failed batch is sent again after about 5 seconds. The wait then doubles up to 6 hours, with 10% of random variation. After 24 tries, which take about 3 days, the batch is `failed` and is not sent again by itself.

With a `429` or `503` answer you can send `Retry-After`. It is honoured when it is longer than the planned wait, up to 6 hours.

[`GET /v1/event-batches`](../../reference/api/#send-events-again) lists the batches that wait or failed, with the last error. After you repaired your endpoint, you can send each of them again at once. Failed batches are deleted at the end of the [retention](../../reference/configuration/#retention).

If a node cannot reach the endpoint, it logs `an outage began` with the name of the webhook. [Telemetry](../telemetry/#what-to-alert-on) shows how to watch this.

## Change the secret

1. Create a new secret and put it first: `secrets = "whsec_new whsec_old"`. Restart every node. Each request now has a signature for both.
2. Switch your receiver to the new secret.
3. Remove the old secret from the configuration and restart every node.

No event is lost in between. The receiver above can also know both secrets at the same time.

## Change or remove a webhook

A node looks up the URL and the secret of a webhook for every try. After a restart, a new URL therefore also counts for batches that wait.

Batches that wait for a webhook which is no longer in the configuration stay in the database, and are sent when it is back under the same name. They are deleted at the end of the [retention](../../reference/configuration/#retention), but not before they are 4 days old.

Batches with events of an app that does not use the webhook any more stay with the webhook. The API keys of the other apps can then list them and send them again, but never see what is in them.
