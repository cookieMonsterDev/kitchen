---
title: Telemetry
description: Export metrics, traces and logs with OpenTelemetry, and know which of them should wake you up.
order: 6
---

sous-push always writes JSON logs to standard output. It can also export metrics, traces and logs with [OpenTelemetry](https://opentelemetry.io), which most monitoring services and the OpenTelemetry Collector accept. This is off by default.

To know what happened to one message, you need no telemetry. Ask the [API](../../reference/api/#read-a-message).

## Turn it on

```sh
SOUS_PUSH_OTEL_ENABLED=true
OTEL_EXPORTER_OTLP_ENDPOINT=http://collector:4318
```

The export uses OTLP over HTTP with protobuf, usually on port 4318. gRPC, usually on port 4317, is not supported, and neither is compression.

If the collector needs credentials, put them in `SOUS_PUSH_OTEL_HEADERS` or in the file named by `SOUS_PUSH_OTEL_HEADERS_FILE`, with special characters percent-encoded:

```sh
SOUS_PUSH_OTEL_HEADERS="authorization=Bearer%20abc,x-tenant=push"
```

The [standard variables](https://opentelemetry.io/docs/specs/otel/configuration/sdk-environment-variables/) configure the rest. These are the useful ones:

| Variable | Default | Meaning |
| --- | --- | --- |
| `OTEL_TRACES_EXPORTER`, `OTEL_METRICS_EXPORTER`, `OTEL_LOGS_EXPORTER` | `otlp` | `none` turns off one kind of telemetry |
| `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` | the endpoint with `/v1/traces` | Full URL for one kind of telemetry. `METRICS` and `LOGS` have the same |
| `OTEL_SERVICE_NAME` | `sous-push` | Name of the service |
| `OTEL_RESOURCE_ATTRIBUTES` | none | More attributes, such as `service.instance.id=node-1` |
| `OTEL_TRACES_SAMPLER` | `parentbased_always_on` | Which traces to export |
| `OTEL_TRACES_SAMPLER_ARG` | `1.0` | The share of traces for a `traceidratio` sampler |
| `OTEL_METRIC_EXPORT_INTERVAL` | `60000` | Milliseconds between exports of metrics |

An invalid endpoint, or an exporter other than `otlp` and `none`, stops startup. Other invalid `OTEL_` values are ignored without a message.

With many requests, export only a share of the traces, for example 5% with `OTEL_TRACES_SAMPLER=parentbased_traceidratio` and `OTEL_TRACES_SAMPLER_ARG=0.05`.

## Metrics

No attribute names a user, a device, an address or the host of a push service. `app` is the name in your [configuration](../../reference/configuration/#apps), `provider` is `apns`, `fcm` or `web_push`, and `reason` is the code of a [reason](../../reference/reasons/). `lane` is `urgent` for [urgent](../sending/) messages, `campaign` for campaigns, and `direct` for the others.

**What happens to messages:**

| Name | Type, unit | Attributes | Meaning |
| --- | --- | --- | --- |
| `sous_push.message.accepted` | counter | `app`, `lane` | Messages that your backend sent and that were stored. It does not say that a provider took them |
| `sous_push.delivery.finished` | counter | `app`, `provider`, `status`, `reason` | Deliveries that have ended. One without a device has no `provider`, and an accepted one has no `reason` |
| `sous_push.delivery.queue.duration` | histogram, s | `lane` | Time from when a delivery was due until its first request to a provider |
| `sous_push.campaign.devices` | counter | `app` | Devices to which campaigns have begun to send |
| `sous_push.campaign.running` | gauge | `app` | Campaigns that are running. All nodes count the same ones, so take the highest value and not the sum |
| `sous_push.device.registered` | counter | `app`, `provider` | Registrations of devices |
| `sous_push.device.removed` | counter | `app`, `provider`, `reason` | Devices that were removed |

**The providers:**

| Name | Type, unit | Attributes | Meaning |
| --- | --- | --- | --- |
| `sous_push.provider.request.duration` | histogram, s | `provider`, `outcome` | Requests to providers. `outcome` is `accepted`, `later` for a new try, `gone`, `failed`, `refused` for the credentials, or `no_answer` |
| `sous_push.provider.paused` | gauge | `app`, `provider`, `reason` | `1` while messages for a provider, or one of its hosts, are held back, else `0` |
| `sous_push.provider.throttled` | counter | `app`, `provider`, `reason` | How often the provider asked for a pause, and the seconds in which the limit of your configuration held deliveries back |
| `sous_push.provider.connections` | gauge | `app`, `provider` | Open connections of this node |
| `sous_push.provider.in_flight` | gauge | `app`, `provider` | Requests of this node without an answer |
| `sous_push.provider.connection.closed` | counter | `app`, `provider`, `reason` | Connections that ended. Here, `reason` is a word such as `unused`, `closed`, `broken`, `goaway`, `no_pong`, `error` or `failed` |

**Your webhooks:**

| Name | Type, unit | Attributes | Meaning |
| --- | --- | --- | --- |
| `sous_push.webhook.request.duration` | histogram, s | `webhook`, `outcome` | Requests to your webhooks. `outcome` is `delivered`, `later` for a new try, or `failed` after the last one |
| `sous_push.webhook.events` | counter | `webhook`, `outcome` | Events in these requests. Each try counts |

**The node and its database:**

| Name | Type, unit | Attributes | Meaning |
| --- | --- | --- | --- |
| `http.server.request.duration` | histogram, s | `http.request.method`, `http.route`, `http.response.status_code`, `url.scheme` | Requests to the API |
| `sous_push.queue.size` | gauge | `queue`, `lane` | Rows that wait in the database and that no node has |
| `sous_push.queue.oldest.age` | gauge, s | `queue`, `lane` | For how long the oldest of them has been due. `0` when it waits for a later time |
| `sous_push.store.commit.duration` | histogram, s | `kind` | Transactions that write. `kind` is `accept`, `record`, `take` or `other` |
| `sous_push.store.commit.rows` | histogram | `kind` | Rows of these transactions |
| `sous_push.memory.used` | gauge, By | `buffer` | Memory for messages. `buffer` is `requests`, `intake`, `in_flight` or `events` |
| `sous_push.lease.lost` | counter | | How often the node could not renew its [lease](../hosting/#when-a-node-crashes) in time |
| `sous_push.clock.difference` | gauge, s | | Difference to the clock of PostgreSQL. Not there with SQLite |

`queue` is `open` for messages that no node has begun, `waiting` for deliveries that wait for a new try, and `events` for batches of events. A long `waiting` queue with the age `0` is normal while a provider has a problem. An age that grows is not: then the nodes do not keep up. With the lane `campaign`, a row is a batch of up to 1,000 devices.

**Take the highest value of all nodes for `sous_push.queue`, not the sum.** All nodes measure the same tables. In Prometheus, for example:

```text
max by (queue, lane) (sous_push_queue_oldest_age_seconds)
```

A node reads these two from the database every 30 seconds. If that fails, it does not export new values.

## What to alert on

Metrics tell you about sous-push. To learn about a problem of a provider without any telemetry, use the event [`provider.alert`](../webhooks/#events).

| Alert when | Meaning |
| --- | --- |
| `sous_push.provider.paused` is `1` with the reason `credentials_refused`, `topic_refused` or `domain_blocked` | Nobody gets messages of this app through this provider, until a person changes something. [Reasons](../../reference/reasons/#all-reasons) says what. Alert at once and not only after some minutes: the first pause lasts one minute, and after it the gauge is `0` until the next message |
| `sous_push.provider.paused` is `1` for more than 5 minutes with another reason | The provider is down, the node cannot reach it, or your quota is used up. |
| `sous_push.queue.oldest.age` with the lane `urgent` is more than some seconds, or with `direct` more than a minute | The nodes do not keep up. Look at the database and add a node |
| `sous_push.queue.oldest.age` with the queue `events` grows, or `sous_push.webhook.events` has the outcome `failed` | Your webhook is down or too slow. After `failed`, [send the events again](../../reference/api/#send-events-again) |
| The share of `failed` in `sous_push.delivery.finished` rises, for one `reason` | `address_invalid` or `address_of_other_app` after a release of your app mostly mean a wrong environment or project |
| `sous_push.device.removed` rises suddenly | A release of your app may have a mistake, or many old devices got a message for the first time in a long while |
| `http.server.request.duration` has status `503` | The database or a node is overloaded or down |
| `sous_push.clock.difference` is above 1 or below -1 | Repair the clock. Above 2.5 seconds the node says that it is [not ready](../hosting/#keep-the-clocks-in-sync) |
| `sous_push.lease.lost` rises | The node could not reach its database for a while, or was suspended |
| The metrics are missing | No node runs, or the export fails |

What is normal differs a lot between apps. Watch a value for some days before you choose a limit for it.

## Traces

A span is one piece of work: a request to the API (with its route as the name), `accept` and `record` for transactions, `load` for reading the devices of messages, `webhook` for a request to your webhook, and `login` for a new access token from Google. There is none for a single message, because millions of them would cost more than the sending.

You can still follow a message between services. Send a [`traceparent`](https://www.w3.org/TR/trace-context/) header with the request to sous-push. If your trace is sampled, the [events](../webhooks/#body) about this message have a `traceparent` of the same trace in their `data`, even days later. This works without telemetry in sous-push too. A webhook request also has a `traceparent` header, but only when sous-push exports traces. It is the trace of that request, which can have events of many messages.

## Logs

The logs have starts, stops, problems and totals, and never a line for each message. They do not name users, devices or addresses, and have no content. [`SOUS_PUSH_LOG`](../../reference/configuration/) filters them.

An outage is logged once, not for every failure:

| Message | Level | When |
| --- | --- | --- |
| `an outage began` | `WARN` | The first failure |
| `the outage lasts` | `WARN` | Every 5 minutes while it lasts |
| `the outage is over` | `INFO` | It works again, and nothing has failed for 30 seconds |

`subject` says what fails: `the database`, `the webhook main` or `fcm of shop`, for example. `error` has the reason, `outage_seconds` the length and `failures` the number of failures. A single wait that a provider asks for also begins an outage, and is over when it accepts the next message.

An outage of the database has more lines: `background work` is a second subject, `cannot renew the lease of this node` is repeated, and the driver of the database adds warnings of its own. `SOUS_PUSH_LOG=info,sqlx=error` hides those of the driver.

These messages are worth an alert if you have no metrics:

| Message | Meaning |
| --- | --- |
| `this node lost its lease, so other nodes send its messages` | The node could not reach the database for too long |
| `a read is too slow, so it is repeated with less at once` | The database needed 8 seconds or more for one read, so messages go out later. Look at its load. `name` says what was read, and `count` for how many recipients or messages |
| `released the work of a node that stopped or lost the database` | A node [crashed](../hosting/#when-a-node-crashes) |
| `gave up on an event batch` | A webhook did not take it in any of its [tries](../webhooks/#retries) |
| `the clocks of this node and of the database differ` | [Repair the clock](../hosting/#keep-the-clocks-in-sync) |
| `sous-push made a mistake` | A bug in sous-push. `place` is where it is in the code. Its text is left out, because it can quote a message |

## When the collector fails

Messages do not wait for the collector. What cannot be exported is dropped, and `cannot export telemetry` is logged with the reason, at most every 5 minutes for each kind of telemetry. A node exports what is left when it [stops](../../reference/configuration/#stopping-a-node).
