# kitchen-telemetry

JSON logs on standard output, and the optional export of traces, metrics and logs with OpenTelemetry. The spans and metrics of an app itself are in the app.

Part of the [packages](../../CONTRIBUTING.md#packages) of this repository: it is not published and has no releases of its own. The apps that use it are [`sous-files`](../../apps/sous-files), [`sous-realtime`](../../apps/sous-realtime) and [`sous-push`](../../apps/sous-push).

## What is in it

- `init` and `Telemetry`: set up the pipeline and shut it down
- `TelemetryConfig`: what the `OTEL_*` variables do not cover
- `REQUEST_BUCKETS` and `duration_histogram`: shared buckets and histograms for request durations
- `current_traceparent` and `context_of`: carry a trace across a request
- `ExportFailure`: tells the app what went wrong, because this crate logs nothing itself
- `testing` (feature): helpers for the tests of apps; only development dependencies turn it on

## Local development

```sh
cargo test -p kitchen-telemetry
```

The source has the details, in the documentation comments of each item.
