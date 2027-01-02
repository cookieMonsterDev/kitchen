---
title: Getting started
description: Run sous-push on your computer with simulated providers, send a first message, and read what happened to it.
order: 2
---

This needs [Rust](https://rustup.rs), and no account at Apple or Google. The repository has a simulator that behaves like the providers. It accepts messages and shows them to nobody. At the end, you [replace it](#send-to-a-real-device) with your own credentials.

## Start the simulated providers

```sh
git clone https://github.com/cookieMonsterDev/kitchen.git
cd kitchen
cargo run -p sous-push --example simulator -- --credentials /tmp/sous-push
```

The first build takes a few minutes. The simulator is ready when it prints `control: http://127.0.0.1:8081`. It has written `apps.toml` to that directory, with an app `shop` that uses the simulated providers. The keys next to it are made up, and new at each start.

## Start the server

In a second terminal, in the same folder:

```sh
export SOUS_PUSH_LISTEN_ADDR=127.0.0.1:8080
export SOUS_PUSH_DATABASE_PATH=/tmp/sous-push/sous-push.db
export SOUS_PUSH_APPS_FILE=/tmp/sous-push/apps.toml
export SOUS_PUSH_EXTRA_CA_FILE=/tmp/sous-push/ca.pem
export SOUS_PUSH_ALLOWED_PRIVATE_ADDRESSES=127.0.0.1
export SOUS_PUSH_API_KEYS="
  [backend]
  secret_sha256 = '$(printf local-secret | openssl dgst -sha256 -r | cut -d' ' -f1)'
  apps = ['shop']
  permissions = ['users:read', 'users:write', 'messages:send', 'messages:read']
"
cargo run -p sous-push
```

The server is ready when it logs `listening`. The certificate and the private address are only needed for the simulator. [Configuration](../../reference/configuration/) has every setting.

## Register a device

The other commands run in a third terminal. In your product, the app does this step when it starts:

```sh
curl -X PUT http://localhost:8080/v1/apps/shop/users/ann/devices/phone \
  -H 'Authorization: Bearer local-secret' \
  -H 'Content-Type: application/json' \
  -d '{"platform":"android","address":{"fcm":{"token":"a-made-up-token"}}}'
```

`ann` is the ID of a user in your product, and `phone` is an ID that the app has chosen for itself. Users do not have to be created first.

## Preview a message

Ask what would happen to a message for `ann` and for `bob`, who has no device:

```sh
curl http://localhost:8080/v1/apps/shop/messages/preview \
  -H 'Authorization: Bearer local-secret' \
  -H 'Content-Type: application/json' \
  -d '{"to":{"users":["ann","bob"]},"title":"Your order is on its way","text":"It arrives between 12:00 and 13:00."}'
```

Nothing is sent. The answer begins with what each device would get:

```json
{
  "devices": [
    { "user": "ann", "device": "phone", "provider": "fcm", "verdict": "send", "at": "now", "payload": 0 },
    {
      "user": "bob",
      "device": null,
      "provider": null,
      "verdict": "fail",
      "reason": {
        "code": "no_device",
        "sentence": "The user has no device.",
        "remedy": "Register a device of the user first."
      }
    }
  ]
}
```

After that come the numbers, the exact payload for Firebase, and what the preview cannot know.

## Send it

The same body, to another address:

```sh
curl http://localhost:8080/v1/apps/shop/messages \
  -H 'Authorization: Bearer local-secret' \
  -H 'Content-Type: application/json' \
  -H 'Idempotency-Key: first' \
  -d '{"to":{"users":["ann","bob"]},"title":"Your order is on its way","text":"It arrives between 12:00 and 13:00."}'
```

The answer has the ID of the message, such as `{"id":"msg_01a2c2f195fc72b489eec19d9c3e76ae"}`. Read what happened to it:

```sh
curl http://localhost:8080/v1/apps/shop/messages/<id> \
  -H 'Authorization: Bearer local-secret'
```

The status is `accepted`, because one device got the message. `deliveries` has the story of each device: the one of `ann` was sent and accepted, and the one of `bob` failed with the reason from the preview.

## Watch a provider fail

Tell the simulator to answer the next message for Firebase with an error:

```sh
curl -X PUT http://localhost:8081/behaviour \
  -H 'Content-Type: application/json' \
  -d '{"rules":[{"service":"fcm","matching":"any","ending":{"answer":{"status":503}},"times":1}]}'
```

Send the message again, now with the `Idempotency-Key` `second`. With `first`, you would only get the ID of the message from before. Then ask at once why `ann` does not have it:

```sh
curl http://localhost:8080/v1/apps/shop/messages/<id>/users/ann \
  -H 'Authorization: Bearer local-secret'
```

The message waits. Its story says for what, and until when:

```json
{
  "at": "2026-12-29T17:55:43.278Z",
  "step": "waiting",
  "until": "2026-12-29T17:55:53.294Z",
  "reason": {
    "code": "provider_unavailable",
    "sentence": "The provider answered that it cannot take messages now.",
    "remedy": "Nothing. Use another way for messages that cannot wait.",
    "answer": "status 503"
  }
}
```

Ask again after about 10 seconds. The story now goes on with a second try, and the message is accepted.

## Send to a real device

1. Get the credentials of a provider: [Apple](../../providers/apns/), [Firebase](../../providers/fcm/) or [Web Push](../../providers/web-push/).
2. Put them into a TOML file of your own, set `SOUS_PUSH_APPS_FILE` to it, and unset `SOUS_PUSH_EXTRA_CA_FILE` and `SOUS_PUSH_ALLOWED_PRIVATE_ADDRESSES`.
3. Let your app or site get its address: [iOS and macOS](../../clients/ios-and-macos/), [Android](../../clients/android/), [Web](../../clients/web/), [React Native and Flutter](../../clients/react-native-and-flutter/). For a first test, print it and register it with `curl`, as above.
4. Send a message. If it does not arrive, read its story first. If the provider accepted it, see [what can hide it](../../guides/stories-and-preview/#when-a-message-was-accepted-but-nobody-saw-it).

## Next steps

- Decide how [devices](../../guides/devices/) register, and what happens when a user signs out.
- Choose the [urgency and the expiry](../../guides/sending/#how-urgent-it-is) of your messages.
- Receive [webhooks](../../guides/webhooks/) when messages fail or devices are removed.
- Run it on a [server](../../guides/hosting/).
