---
title: Telemetry
description: Export traces, metrics and logs with OpenTelemetry, and what each metric means.
order: 7
---

sous-realtime always writes JSON logs to standard output. It can also export traces, metrics and logs with [OpenTelemetry](https://opentelemetry.io), which most monitoring services and the OpenTelemetry Collector accept. This is off by default.

## Turn it on

```sh
export SOUS_REALTIME_OTEL_ENABLED=true
export OTEL_EXPORTER_OTLP_ENDPOINT=http://collector:4318
export OTEL_RESOURCE_ATTRIBUTES=service.instance.id=node-1
```

The export uses OTLP over HTTP with protobuf, usually on port 4318. gRPC, usually on port 4317, is not supported, and neither is compression. With several nodes, each needs its own `service.instance.id`, or their metrics overwrite each other.

If the collector needs credentials, put them in `SOUS_REALTIME_OTEL_HEADERS` or in the file named by `SOUS_REALTIME_OTEL_HEADERS_FILE`. The format is that of `OTEL_EXPORTER_OTLP_HEADERS`, with special characters percent-encoded, such as `authorization=Bearer%20abc,x-tenant=chat`. Do not put credentials in the endpoint. They are not sent.

The [standard variables](https://opentelemetry.io/docs/specs/otel/configuration/sdk-environment-variables/) configure the rest, such as `OTEL_TRACES_EXPORTER=none` to turn off one kind, `OTEL_TRACES_SAMPLER` for the share of traces, and `OTEL_METRIC_EXPORT_INTERVAL`. An invalid endpoint, or an exporter other than `otlp` and `none`, stops startup. Other invalid `OTEL_` values are ignored without a message.

## Metrics

| Name | Attributes | Meaning |
| --- | --- | --- |
| `sous_realtime.connection.count` | | Open connections |
| `sous_realtime.user.count` | | Users with a connection |
| `sous_realtime.subscription.count` | | Subscriptions of all connections |
| `sous_realtime.channel.count` | | Channels with subscribers |
| `sous_realtime.client.messages` | `network.io.direction` | Messages from clients (`receive`), and replies and pushes to them (`transmit`) |
| `sous_realtime.client.io` | `network.io.direction` | Their size in bytes |
| `sous_realtime.commands` | `method` | Commands of clients |
| `sous_realtime.command.errors` | `code` | Commands that failed, by the [code](../../reference/api/#errors) |
| `sous_realtime.disconnects` | `code` | Connections that the server ended, by the [code](../../reference/api/#disconnects) |
| `sous_realtime.recoveries` | `outcome` | Clients that came back and asked for what they missed: `recovered` or `not_recovered` |
| `sous_realtime.shard.queue.size` | | Bytes of messages that the node has not passed on yet |
| `sous_realtime.node.congested` | | `1` while the node [holds back](../../internals/design-decisions/#delivery) whoever brings messages |
| `sous_realtime.redis.up` | | `1` while the node is connected to Redis. Only with [several nodes](../hosting/#run-several-nodes) |
| `sous_realtime.redis.interruptions` | | How often it has lost that connection |
| `sous_realtime.backend.duration` | `method`, `outcome` | Duration of requests to your backend, in seconds, with the time in which they wait for their turn when too many are on their way. `method` is the [question](../authentication/#ask-your-backend), such as `connect`, or `webhook`, and `outcome` is `answered` or `failed` |
| `sous_realtime.webhook.events` | `outcome` | Events for your backend: `delivered`, or `failed` for each [failed try](../webhooks/#answer) |
| `http.server.request.duration` | `http.request.method`, `http.route`, `http.response.status_code`, `url.scheme` | Duration of requests to the server API, in seconds |

A code that your backend chose counts as `other`. No metric has the name of a channel, a user or a namespace.

Watch these:

- `disconnects` with the code `3008`: clients that were too slow. A few are normal on mobile networks.
- `recoveries` with `not_recovered`: the history is too short for the time that your users are away, or they missed more than a client may recover at once.
- `node.congested`: the node has more to do than its CPUs can handle.
- `redis.up` with `0`: [clients cannot publish or subscribe](../hosting/#when-something-fails), and messages of other nodes are missing.
- `backend.duration` and `webhook.events` with `failed`: your backend does not answer in time, or not as it should.

## Traces and logs

There is one span for each request to the server API, one for each question to your backend, and one for each request with [webhooks](../webhooks/). Send a [`traceparent`](https://www.w3.org/TR/trace-context/) header with a request to continue your trace. Your backend gets one with each question and each webhook. Messages to clients have no spans, because there are too many.

Logs are what sous-realtime itself logs, filtered by `SOUS_REALTIME_LOG`. Messages of the libraries that it uses are only on standard output.

Tokens, secrets, message contents, users and the names of channels are never exported.

## When the collector fails

Nothing waits for the collector. What cannot be exported is dropped, and `cannot export telemetry` is logged with the reason, at most every 5 minutes for each kind of telemetry. A node that stops exports what is left, for at most 5 seconds.
