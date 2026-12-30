# kitchen-config

How the apps read their configuration from environment variables. The settings themselves are in the apps.

Part of the [packages](../../CONTRIBUTING.md#packages) of this repository: it is not published and has no releases of its own. The apps that use it are [`sous-files`](../../apps/sous-files), [`sous-realtime`](../../apps/sous-realtime) and [`sous-push`](../../apps/sous-push).

## What is in it

- `EnvReader`: reads the variables of one app and collects every problem, so that one failed start reports all of them
- `Secret`: text that must not reach logs or error messages
- `SecretHash` and `parse_hash`: a hashed secret read from a variable
- `listen_addr` and `listen_addr_from_env`: the address that a server listens on
- `expected` and `safe_hint`: error messages that name a variable and quote nothing that it holds

## Local development

```sh
cargo test -p kitchen-config
```

The source has the details, in the documentation comments of each item.
