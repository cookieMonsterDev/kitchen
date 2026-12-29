---
name: sous-realtime-activity
description: >
  Use when an app shows what others are doing right now or who is there, with sous-realtime: typing
  indicators, live cursors, somebody recording, viewing or editing, a machine that is busy, online,
  away and offline statuses, last active times, hiding a user, choosing kinds, lifetimes and
  statuses, the RPC methods activity:set, activity:clear and status:set, or the channels
  activity:<channel> and status.
metadata:
  purpose: >-
    Adds activity and status to an app over the standard WebSocket protocol, so that nobody seems
    to be typing or online forever, and nobody sees a status that they may not see.
  type: sub-skill
  library: 'sous-realtime'
  library_version: '1.0.0'
requires:
  - sous-realtime
sources:
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-realtime/guides/activity.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-realtime/guides/status.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-realtime/reference/configuration.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-realtime/reference/api.md'
---

# sous-realtime activity and status

This skill builds on `sous-realtime`. Read it first for the rules every task shares.

## Setup

First decide which one it is:

|                    | Activity                                  | Status                                        |
| ------------------ | ----------------------------------------- | --------------------------------------------- |
| Says               | What somebody does in one channel         | Whether somebody is there at all, and how     |
| Such as            | `typing`, `cursor`, `printing`            | `online`, `away`, `busy`                      |
| Ends               | After its lifetime, and with the subscription | Some seconds after the last connection    |
| Needs a user       | No, anonymous clients can do it too       | Yes, such as a person, a device or a service  |
| Who sees it        | The subscribers of the channel            | Only whom a token or the backend allows       |

For who is subscribed to a channel, use the [presence](https://cookiemonsterdev.github.io/kitchen/docs/sous-realtime/guides/channels/#presence) instead.

Nothing is built in. The app chooses the names of the kinds and of the statuses. Add the kinds to
namespaces in which clients can subscribe:

```toml
# SOUS_REALTIME_NAMESPACES
[chat.activity.typing]
lifetime = "5s"
max_data_bytes = 0

[board.activity.cursor]
min_interval = "50ms"
max_data_bytes = 64
```

```sh
export SOUS_REALTIME_STATUSES="online,away"
```

The order of the statuses counts. The first is that of somebody who has just come, and the only one that
counts as active for `last_active`. When the connections of a user differ, the earlier one wins.

## Core Patterns

### Say what a client does

Copy `startActivity` and `followActivity` from the
[activity guide](https://cookiemonsterdev.github.io/kitchen/docs/sous-realtime/guides/activity/#say-what-a-client-does).
The tests of the server run exactly these functions.

- `startActivity(client, channel, kind, data)` renews the activity until you call the function that it
  returns. The client must be subscribed to the channel. It tries again after every error, so call
  `activity:set` once directly to see why nothing happens.
- For typing, start with the first key, and stop some seconds after the last one and when the message
  is sent. Do not call the server for each key.
- For a cursor, call `activity:set` directly with the latest position, at most every `min_interval_ms`
  of the answer. Also call it before `lifetime_ms` is over if a resting cursor should stay.
- In another language, do what `startActivity` does: `activity:set` after every half of `lifetime_ms`
  and in the event `subscribed`, and `activity:clear` at the end.
- An anonymous client has another `id` after a reconnect. Put a name into `data`, or into the `info` of
  a token without `sub`.

### Show what others do

`followActivity(client, channel, onChange)` calls `onChange` with a map: for each kind the `count` of
all, and `listed`, a map by `id` of those who are named, with their `conn_info` and `data`. Show
"Ann, Ben and 12 others" from both. Leave out the own `id`, because a client also sees itself.

Do not add a timer that hides old entries. The server says when each one ends.

### Show who is there

Copy `watchStatuses` from the
[status guide](https://cookiemonsterdev.github.io/kitchen/docs/sous-realtime/guides/status/#watch-others).
A client names whom it wants to watch, up to 100 by default, and does not need a channel in common
with them.

Nobody may watch anybody until one of these says so:

1. A token for the channel `status` with the claim `ids`. Choose this if the list is known, such as
   the contacts of the user. Pass a function that gets it to `watchStatuses` as `getToken`.
2. The backend, with `SOUS_REALTIME_WATCH_STATUSES=backend`.
3. `SOUS_REALTIME_WATCH_STATUSES=users` or `everyone`, if every status is public.

Set the status of a client with `client.rpc("status:set", { status: "away" })`, for example after some
minutes without a click, and always in the event `connected`. Never set `offline`: only the server
notices that.

### Hide somebody

Use `"hidden": true` in the token, or [`status_update`](https://cookiemonsterdev.github.io/kitchen/docs/sous-realtime/reference/api/#status_update)
of the server API at any time. Others then see `offline`. Do both when the user changes the setting,
so that it lasts after a restart. The presence of channels and activity still show the user.

### Ask or learn in the backend

- `status` of the server API returns up to 10,000 users at once, as they really are.
- [Webhooks](https://cookiemonsterdev.github.io/kitchen/docs/sous-realtime/guides/webhooks/) say when users come online or go offline, for
  example to send an email to those who are offline.

## Common Mistakes

- **HIGH — Sending "stopped typing" as an ordinary message.** When it gets lost, somebody types
  forever. That is what activity is for.
- **HIGH — `SOUS_REALTIME_WATCH_STATUSES=users` in an app with private accounts.** Everybody who knows
  an ID then sees when that user is there.
- **HIGH — Calling `activity:set` for each key or each move of the mouse.** It fails with the error
  `111`. Send the latest state at most every `min_interval_ms`.
- **MEDIUM — Using `last_active` as a record.** The server forgets it. Store it in the database if it
  has to last.
- **MEDIUM — Activity for something that matters later**, such as "Ann has read this". Publish that.

## Completion

- One client starts, the other sees it, and it ends within the lifetime after the network of the first
  one was cut.
- Two devices of one user count once.
- Somebody who reloads the page does not seem to go offline.
- A client without permission to watch a user gets no status of that user.

## References

- [Clients](https://cookiemonsterdev.github.io/kitchen/docs/sous-realtime/guides/clients/): wire protocol and `createClient`.
- [Activity](https://cookiemonsterdev.github.io/kitchen/docs/sous-realtime/guides/activity/) and [Status](https://cookiemonsterdev.github.io/kitchen/docs/sous-realtime/guides/status/): the functions, messages and rules.
- [Configuration](https://cookiemonsterdev.github.io/kitchen/docs/sous-realtime/reference/configuration/#activity): the options of a kind, and the variables for statuses.
