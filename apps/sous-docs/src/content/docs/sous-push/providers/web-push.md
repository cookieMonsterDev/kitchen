---
title: Web Push
description: Create a VAPID key for messages to browsers, configure it in sous-push, change it later, and solve problems.
order: 4
---

Messages to browsers use Web Push, an open standard. Each browser has a push service of its maker (Google, Mozilla, Apple or Microsoft), which still delivers the messages and gives your site an address there; `accepted` means the push service accepted the request—not that the browser received or showed the notification. You need no account, only a key pair that you create yourself, called a VAPID key. It shows the push services that a message is from you.

## Create a VAPID key

With OpenSSL, on any computer:

```sh
openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 -out vapid.pem
openssl pkey -in vapid.pem -pubout -outform DER | tail -c 65 \
  | base64 | tr '+/' '-_' | tr -d '=\n'
```

The first command writes the private key to `vapid.pem`, for sous-push. The second one prints the public key, for your site:

```text
BLwCqoIvJA5CjAHtc_Xpz0Cs9_hY_un6sZ1QGPxGWyouARZ0RTlgtVTq1zCkZSVCu59mpmmVHqhuTs8tvUmsLGM
```

Keep the private key as long as you use push. **Without it, all browsers must subscribe again**, which happens only when people visit the site.

## Configure sous-push

```toml
[shop]
client_origins = ["https://shop.example"]

[shop.web_push]
subject = "mailto:push@shop.example"
private_key_file = "/run/secrets/vapid.pem"
default_link = "https://shop.example"
```

- **`client_origins`** are the sites whose pages may register a browser, each with its scheme and port and without a path.
- **`subject`** is where a push service can reach you when something is wrong with your messages: `mailto:` with an address, or a page with `https:`.
- **`private_key_file`** is the file of the first command. A key from another tool works too, as 32 bytes in base64url. `private_key` takes the text itself.
- **`default_link`** is the page that opens after a click on a message without a `link`. If you leave it out, every message of the app needs a `link`.

[Configuration](../../reference/configuration/) has the other settings. The server must reach the push services on port 443:

| Browser | Address |
| --- | --- |
| Chrome and most browsers built on it | `fcm.googleapis.com`, `jmt17.google.com` |
| Firefox | `*.push.services.mozilla.com` |
| Safari | `*.push.apple.com` |
| Edge on Windows | `*.notify.windows.com` |

Other browsers can have other addresses. sous-push takes them all, unless they are in a private network.

## Change the key

A browser subscribes for one VAPID key, and only this key can send to it. So a new key needs some time next to the old one:

1. Give sous-push both keys, in place of `private_key_file`:

   ```toml
   [shop.web_push]
   subject = "mailto:push@shop.example"
   default_link = "https://shop.example"

   [[shop.web_push.keys]]
   private_key_file = "/run/secrets/vapid-old.pem"

   [[shop.web_push.keys]]
   private_key_file = "/run/secrets/vapid-new.pem"
   ```

2. Change the public key on your site. The code of the [page for websites](../../clients/web/) then subscribes again when somebody visits. It also sends `vapid_key` with each registration, which is required as soon as there are two keys.
3. After some weeks or months, take the old key away. Browsers that have not come back until then get no more messages, with the reason `vapid_key_missing`.

## What browsers get

The content is encrypted for the one browser, so its push service cannot read it. It has the format of [Declarative Web Push](https://www.w3.org/TR/push-api/#declarative-push-message), which some browsers show without a service worker.

| In the message | In the browser |
| --- | --- |
| `title` | `title`. Without one, the subtitle or the text takes its place. |
| `subtitle`, `text` | `body`, in two lines |
| `link` | `navigate`, or `default_link` when it is missing |
| `data` | `data` of the notification, beside `sous_push` with the ID of the message |
| `category` | not sent |
| `urgency` | the header `Urgency`: `low`, `normal` or `high`. A device can hold back `low` ones to save its battery. |
| `replace_key` | the header `Topic` for a message that still waits, and `tag` for the one on the screen |
| `expires_in` | the header `TTL` |

[The preview](../../guides/stories-and-preview/) shows the content and the headers for your message.

## Limits

- **Size.** The content can have 3993 bytes, and encryption fills it up to the 4096 that every push service must take. Firefox on Android takes [only about 2,700](https://mozilla-services.github.io/autopush-rs/http.html). sous-push cannot know this in advance, so such a message fails with `payload_too_large` after it was sent.
- **Replacing.** Safari does not support `tag`. A message that comes twice, or replaces an older one, can show up as a second one there.
- **Icon.** sous-push sends none. The service worker can add one, but Safari always shows the icon of the site.
- **Messages that people ignore.** Chrome [slows down sites](https://developer.chrome.com/blog/web-push-rate-limits) with many messages and few people who react to them, for days or weeks.

## Problems

These are the [reasons](../../reference/reasons/) that you can meet with browsers.

| Reason | What to do |
| --- | --- |
| `vapid_key_missing` | The browser subscribed with a key that sous-push no longer has. Add it again, or wait until the user visits the site. |
| `credentials_refused` | The push service refuses the signature, and the delivery has failed. Check that the site subscribes with the public key of this private key, that `subject` is a real address, and the clock of the server. |
| `address_invalid` | The host or the keys of the address cannot be used. sous-push checks both at the registration, so this is rare. The site has to register the browser again. |
| `device_gone` | The user turned off the messages or deleted the data of the browser. sous-push has removed the device. It comes back with the next visit, if the user still allows messages. |
| `endpoint_not_found` | A push server that sous-push does not know says 404, but has not taken any message lately. sous-push keeps the device, since the server itself may be broken. |
| `endpoint_blocked` | The address of the browser is in a private network. If this is a push server of your own, allow it with [`SOUS_PUSH_ALLOWED_PRIVATE_ADDRESSES`](../../reference/configuration/). |
| `provider_throttled`, `device_throttled` | The push service asks to slow down. sous-push waits and tries again. |
| `dropped_by_provider` | The service of Microsoft took the message and then dropped it, because of an error or because the user does not want notifications from the site. |
| `domain_blocked` | Microsoft blocks your server. Only Microsoft can change this. The device is kept. |
| `provider_unreachable` | Check DNS and the firewall of the server for the addresses above. |

Each push service is a target of its own: when one has a problem, messages to the others go on.

One `credentials_refused` can be the fault of a single browser, so nothing else happens. After 20 of them in a row, sous-push pauses the push service, tries one message from time to time, and sends the [event](../../guides/webhooks/) `provider.alert`. From then on the messages wait. Correct the configuration and restart sous-push. The messages that have not expired then go out, but not those that failed before.

## Other push servers

Any device can register an endpoint, so it can name a server that is slow or refuses everything. sous-push is careful with every push server that is not in the [table above](#configure-sous-push), also with one of your own:

- **It gets at most 16 places in the memory of a node** for normal messages, and as many for urgent ones. More messages wait in the database, with the reason [`provider_busy`](../../reference/reasons/). The first ones that find no place wait for about 5 seconds, because sous-push does not know yet how fast the server is.
- **All of them share what a node has for them.** It sends to at most 192 such servers at a time, and looks up 64 of their names. Messages to the services in the table do not wait for these. `fcm.googleapis.com`, `jmt17.google.com`, `updates.push.services.mozilla.com` and `web.push.apple.com` always have a place. All other names below the domains in the table share 64 places, because a device can invent them. Edge on Windows gets such names.
- **Its answers `400`, `401` and `403` say nothing about your key.** These deliveries fail with `credentials_refused`, but nothing is paused, and no [alert](../../reference/reasons/#reasons-for-an-alert) comes from what such a server refuses. There is still one when it cannot be reached.
- **A server that never answers is paused** after 10 requests without an answer, and then gets single messages until it answers one. Fewer requests than for other providers are enough, because it has fewer at a time. A server that only speaks HTTP/1.1 is not paused for this: it has at most 8 requests at a time, which is too few to judge it.
