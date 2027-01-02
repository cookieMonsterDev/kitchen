# kitchen-webhooks

What the apps share to send webhooks as [Standard Webhooks](https://www.standardwebhooks.com) describes them. When they send one, and when they try again, is in the apps.

Part of the [packages](../../CONTRIBUTING.md#packages) of this repository: it is not published and has no releases of its own. The apps that use it are [`sous-files`](../../apps/sous-files), [`sous-realtime`](../../apps/sous-realtime) and [`sous-push`](../../apps/sous-push).

## What is in it

- `SigningKeys`: the keys that sign each webhook; the first is current and the others are for receivers that have not switched yet
- `parse_retry_after`: reads a `Retry-After` header, which holds seconds or a date

## Local development

```sh
cargo test -p kitchen-webhooks
```

The source has the details, in the documentation comments of each item.
