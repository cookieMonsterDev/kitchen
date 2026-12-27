---
title: Telemetry
description: Export traces, metrics and logs with OpenTelemetry, to a collector or to a service such as Sentry.
order: 6
---

sous-files always writes JSON logs to standard output. It can also export traces, metrics and logs with [OpenTelemetry](https://opentelemetry.io), which most monitoring services and the OpenTelemetry Collector accept. This is off by default.

## Turn it on

```sh
SOUS_FILES_OTEL_ENABLED=true
OTEL_EXPORTER_OTLP_ENDPOINT=http://collector:4318
```

The export uses OTLP over HTTP with protobuf, usually on port 4318. gRPC, usually on port 4317, is not supported, and neither is compression.

If the collector needs credentials, put them in `SOUS_FILES_OTEL_HEADERS` or in the file named by `SOUS_FILES_OTEL_HEADERS_FILE`. The format is that of `OTEL_EXPORTER_OTLP_HEADERS`, with special characters percent-encoded:

```sh
SOUS_FILES_OTEL_HEADERS="authorization=Bearer%20abc,x-tenant=media"
```

Do not put credentials in the endpoint. They are not sent, and `SOUS_FILES_LOG=trace` would log them.

The [standard variables](https://opentelemetry.io/docs/specs/otel/configuration/sdk-environment-variables/) configure the rest. These are the useful ones:

| Variable | Default | Meaning |
| --- | --- | --- |
| `OTEL_TRACES_EXPORTER`, `OTEL_METRICS_EXPORTER`, `OTEL_LOGS_EXPORTER` | `otlp` | `none` turns off one kind of telemetry |
| `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` | the endpoint with `/v1/traces` | Full URL for one kind of telemetry. `METRICS` and `LOGS` have the same |
| `OTEL_SERVICE_NAME` | `sous-files` | Name of the service |
| `OTEL_RESOURCE_ATTRIBUTES` | none | More attributes, such as `service.instance.id=node-1` |
| `OTEL_TRACES_SAMPLER` | `parentbased_always_on` | Which traces to export |
| `OTEL_TRACES_SAMPLER_ARG` | `1.0` | The share of traces for a `traceidratio` sampler |
| `OTEL_METRIC_EXPORT_INTERVAL` | `60000` | Milliseconds between exports of metrics |

An invalid endpoint, or an exporter other than `otlp` and `none`, stops startup. Other invalid `OTEL_` values are ignored without a message.

With many requests, export only a share of the traces, for example 5% with `OTEL_TRACES_SAMPLER=parentbased_traceidratio` and `OTEL_TRACES_SAMPLER_ARG=0.05`. Spans that do not fit in the queue (`OTEL_BSP_MAX_QUEUE_SIZE`) are dropped.

## Sentry and other services

A service that accepts OTLP over HTTP with protobuf needs only its endpoint and token. For [Sentry](https://docs.sentry.io/concepts/otlp/), take the values from **Project Settings > Client Keys (DSN)**:

```sh
SOUS_FILES_OTEL_ENABLED=true
SOUS_FILES_OTEL_HEADERS="x-sentry-auth=sentry%20sentry_key=<public key>"
OTEL_EXPORTER_OTLP_ENDPOINT=https://o<organization>.ingest.sentry.io/api/<project>/integration/otlp
OTEL_METRICS_EXPORTER=none
```

Sentry shows the traces and logs, and accepts no OTLP metrics. Its documentation does not promise that failures arriving this way become issues, so set up alerts on the logs or traces instead.

This is tested with a local receiver, not with a real account of Sentry or of another service.

To send to several services, or to one that accepts another format, put an [OpenTelemetry Collector](https://opentelemetry.io/docs/collector/) in between. `SOUS_FILES_OTEL_HEADERS` goes to every endpoint, so do not give the three kinds of telemetry endpoints of different services.

## What is exported

**Traces.** One span for each API request, each check, each attempt to run a job, each try to delete the files of a completed upload and each try to deliver an event. Health probes and unknown paths have none.

**Metrics.** Five histograms, in seconds:

| Name | Attributes |
| --- | --- |
| `http.server.request.duration` | `http.request.method`, `http.route`, `http.response.status_code`, `url.scheme` |
| `sous_files.check.duration` | `outcome` |
| `sous_files.job.duration` | `outcome`, `kind` |
| `sous_files.deletion.duration` | `outcome` |
| `sous_files.delivery.try.duration` | `outcome` |

| Outcome of a check | Meaning |
| --- | --- |
| `completed` | The file passed verification |
| `rejected` | The file differs from what the upload promised |
| `absent` | The bucket has no file yet |
| `expired` | The bucket still had no file at the end of the grace period |
| `deleted` | The file of a rejected or cancelled upload was deleted |
| `postponed` | Too many large files of the bucket are being read. The check is repeated after 5 seconds |
| `failed` | The bucket did not answer as expected, or the recipe is no longer configured. The check is repeated |
| `unrecorded` | The result could not be stored. The check is repeated |
| `interrupted` | A shutdown or a lost lease ended the check. It is repeated |

| Outcome of a job | Meaning |
| --- | --- |
| `completed` | The outputs are in the bucket, if the job makes any |
| `failed` | The job has ended without outputs |
| `retried` | ffmpeg failed. Another attempt follows |
| `postponed` | The bucket or the node failed. The job is repeated, and this attempt does not count |
| `unrecorded` | The result could not be stored. The job is repeated |
| `interrupted` | A shutdown or a lost lease ended the attempt. It is repeated |

The duration of a job includes the time to transfer files and to wait for other jobs.

| Outcome of a deletion | Meaning |
| --- | --- |
| `deleted` | The file and its outputs are gone |
| `postponed` | They are gone, but a node with an older version had started a job again, which may store more. The deletion is repeated when it can no longer do that |
| `failed` | The bucket did not answer as expected. The deletion is repeated |
| `unrecorded` | The result could not be stored. The deletion is repeated |
| `interrupted` | A shutdown or a lost lease ended the deletion. It is repeated |

| Outcome of a delivery | Meaning |
| --- | --- |
| `delivered` | The endpoint accepted the event |
| `undelivered` | This try failed. The event is sent again later |
| `failed` | The last try failed. The event waits for a redelivery |
| `unrecorded` | The result could not be stored. The event is sent again |
| `interrupted` | A shutdown or a lost lease ended the try. It is repeated |

**Logs.** What sous-files itself logs, filtered by `SOUS_FILES_LOG`, with the trace and span it belongs to. Messages of the libraries it uses are only on standard output.

Secrets, presigned URLs, bucket keys, owners, metadata, webhook bodies and the messages of ffmpeg, which can quote a file, are never exported.

## Traces across services

Send a [`traceparent`](https://www.w3.org/TR/trace-context/) header when you create an upload. The checks, jobs, deletions and webhooks of that upload then belong to your trace, even hours later:

```
your request
└── POST /v1/uploads
    ├── check
    ├── job
    ├── delivery ── your webhook handler
    └── delivery ── your webhook handler
```

Each webhook request carries a `traceparent` that your handler can continue. Without telemetry, it is the one you sent.

## When the collector fails

Requests, checks, jobs, deletions and deliveries do not wait for the collector. What cannot be exported is dropped, and `cannot export telemetry` is logged with the reason, at most every 5 minutes for each kind of telemetry.

A node exports what is left when it [stops](../../reference/configuration/#stopping-a-node).

## When the database fails

A node that cannot take work from its database asks again all the time, but does not log every failure. All its workers together log one outage:

| Message | Level | When |
| --- | --- | --- |
| `cannot take work` | `WARN` | The outage begins |
| `still cannot take work` | `WARN` | Every 5 minutes while it lasts |
| `can take work again` | `INFO` | Work can be taken, and nothing has failed for 30 seconds |

`outage_seconds` is the time since the first failure, and in the last message the length of the outage, without those 30 seconds. `failures` counts how often any of the workers asked for work and got an error. The warnings also have the `error` of the latest failure and its `worker`: `checks`, `jobs`, `deletions` or `webhooks`. If the reminders keep naming the same `worker` and `error` while other work goes on, only that kind of work fails, not the whole database.

Requests, health probes and work that was running when the outage began log their own failures. When the lease on such work cannot be renewed several times in a row, only the first failure is logged.
