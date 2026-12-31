---
title: Only when needed
description: Send a push only to users who are not using your app right now, with reports from your backend or signed events from sous-realtime.
order: 18
---

Somebody who has your app open sees a new message there, and needs no push for it. With `only_when_needed`, sous-push waits a moment, and then sends the message only if the user is not online.

This is an **optional feature** and is off by default for every app. A request with `only_when_needed` then gets `409 feature_off`.

## Turn it on

```toml
# SOUS_PUSH_APPS
[shop.only_when_needed]
wait = 10          # seconds, 1 to 300
online_for = 120   # seconds, 1 to 86400
```

- **`wait`** is how long each message with `only_when_needed` waits. The app has this time to say that the user is online, or that they [read the message](../reading-and-clearing/).
- **`online_for`** is how long a report through the API counts. If your backend crashes and never says that a user went offline, the user gets pushes again after this time.

## Send a message

```sh
curl https://push.example.com/v1/apps/shop/messages \
  --header "Authorization: Bearer $SOUS_PUSH_API_KEY" \
  --json '{
    "to": { "user": "ann" },
    "title": "Bob",
    "text": "Are you free for lunch?",
    "only_when_needed": true
  }'
```

1. The message waits with the reason `waiting_for_user`, also when the user is online now. A message with `send_at` or `send_at_local` waits from that time.
2. At the end of the wait, sous-push looks at the user. If they are online, the message ends as `skipped` with the reason `user_online`. Otherwise it is sent.

- **This is decided for the user, not for each device.** If the user is online on the laptop, the phone gets nothing either.
- **Do not use it for messages that must arrive,** such as login codes. Being online does not prove that the user saw the message. `urgency: urgent` does not skip the wait.
- **The message must live longer than the wait.** Otherwise the request gets `422 invalid_request`.
- **Campaigns** do not have this field.

The [preview](../stories-and-preview/) shows the wait. What the user does until it ends is not known yet.

## Report from your backend

Your backend says when a user comes and goes. The API key needs the permission `users:write`:

```sh
curl --request PUT https://push.example.com/v1/apps/shop/users/ann/status \
  --header "Authorization: Bearer $SOUS_PUSH_API_KEY" \
  --json '{ "online": true }'
```

Repeat `"online": true` more often than every `online_for` seconds while the user is there, for example every minute. Send `"online": false` when they leave. The newest report counts.

## Let sous-realtime report

[sous-realtime](../../../sous-realtime/start/introduction/) knows who is connected, and can tell sous-push itself. Your backend then has nothing to do.

1. Create a secret that both servers get:

   ```sh
   echo "whsec_$(openssl rand -base64 32)"
   ```

2. Let sous-push check the events with it:

   ```toml
   [shop.only_when_needed]
   realtime_secrets_file = "/run/secrets/realtime"
   ```

3. Let sous-realtime send them, by its [settings for webhooks](../../../sous-realtime/reference/configuration/#webhooks):

   ```sh
   export SOUS_REALTIME_STATUSES="online,away"
   export SOUS_REALTIME_STATUS_WEBHOOKS=true
   export SOUS_REALTIME_WEBHOOK_URL=https://push.example.com/v1/apps/shop/user-status-events
   export SOUS_REALTIME_WEBHOOK_SECRETS_FILE=/run/secrets/realtime
   ```

The IDs of the users must be the same in both servers. sous-realtime has one address for all its events. If your backend needs them too, let it take them, and report to sous-push as above.

- **The time of an event decides, not the order in which events arrive.** An older event that comes late changes nothing.
- **`online_for` does not count for these events,** because sous-realtime tells only changes. A user stays online until the event `user.offline`, but for at most 24 hours. This limit is for the case that the event is lost. Somebody who is connected for longer than that gets pushes again.
- **A request without a valid signature of the last five minutes gets `401`.** So the clocks of both servers must be right.
- **Other events** of sous-realtime are taken and ignored.
- To replace the secret, put both into `realtime_secrets`, with a space between them, until sous-realtime uses the new one.

## What is stored

For each user: whether they are online, since when, and until when that counts. It is deleted about a day after it stopped meaning anything, and at once when you [erase the user](../../reference/api/#erase-a-user).
