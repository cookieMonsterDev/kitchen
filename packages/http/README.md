# kitchen-http

What the apps share around HTTP and their process. Their servers, limits and error bodies are in the apps, because they differ on purpose.

Part of the [packages](../../CONTRIBUTING.md#packages) of this repository: it is not published and has no releases of its own. The apps that use it are [`sous-files`](../../apps/sous-files), [`sous-realtime`](../../apps/sous-realtime) and [`sous-push`](../../apps/sous-push).

## What is in it

- `client`: starts a `reqwest` client builder that follows no redirects; `describe` names all causes of a request error, but not the URL
- `healthcheck`: calls `GET /health/live` of the app, so that a Docker image needs no other program for its health check
- `termination_signal`: waits for `SIGTERM` or `SIGINT`
- `Throttle`: lets something be logged only once in a while

## Local development

```sh
cargo test -p kitchen-http
```

The source has the details, in the documentation comments of each item.
