---
title: Websites
description: Register a browser with sous-push, and show and open its messages with a service worker, with JavaScript and no library.
order: 3
---

A website asks the browser for a push subscription and gives it to sous-push. The browser gets the messages through the push service of its maker, also while the site is closed. The code on this page is plain JavaScript without a library.

Before you start, [create a VAPID key](../../providers/web-push/), and add the address of the site to `client_origins` and a key to `client_secrets` or `client_public_keys`. The site needs HTTPS. Only `http://localhost` works without it, and is a separate origin.

## Register the browser

Three parts are yours: the public address of your sous-push, the public VAPID key, and `clientToken()`, which asks your backend for a [client token](../../guides/devices/) of the user who is signed in.

```js
// push.js
const SERVER = 'https://push.example.com/v1/client/devices'
const VAPID_KEY = 'BLwCqoIvJA5CjAHtc_Xpz0Cs9_hY_un6sZ1QGPxGWyouARZ0RTlgtVTq1zCkZSVCu59mpmmVHqhuTs8tvUmsLGM'

/** Your backend knows who is signed in, and answers with a client token for this user. */
async function clientToken() {
  const response = await fetch('/push-token')
  if (!response.ok) throw new Error(`no client token: ${response.status}`)
  return response.text()
}

export function canPush() {
  return 'serviceWorker' in navigator && 'PushManager' in window && 'Notification' in window
}

/** Asks the user for the permission. Call it from a click on a button that says what the messages are about. */
export async function turnOnPush() {
  if ((await Notification.requestPermission()) === 'granted') await startPush()
}

/** Call it when a page loads and when a user signs in. */
export async function startPush() {
  if (!canPush() || Notification.permission !== 'granted') return
  await navigator.serviceWorker.register('/push-worker.js')
  const { pushManager } = await navigator.serviceWorker.ready
  const subscription = await subscribe(pushManager)
  await send('PUT', {
    platform: 'web',
    address: { web_push: { ...subscription.toJSON(), vapid_key: VAPID_KEY } },
    language: navigator.language,
    time_zone: Intl.DateTimeFormat().resolvedOptions().timeZone,
  })
}

/** Call it when the user signs out, while the session with your backend still works. */
export async function signOutPush() {
  if (!canPush()) return
  const registration = await navigator.serviceWorker.getRegistration()
  const subscription = await registration?.pushManager.getSubscription()
  if (!subscription) return
  await subscription.unsubscribe()
  await send('DELETE')
}

/** A subscription belongs to one VAPID key. After a change of the key, the site needs a new one. */
async function subscribe(pushManager) {
  const known = await pushManager.getSubscription()
  const key = known?.options?.applicationServerKey
  if (known && (!key || base64url(key) === VAPID_KEY)) return known
  await known?.unsubscribe()
  return pushManager.subscribe({ userVisibleOnly: true, applicationServerKey: VAPID_KEY })
}

function base64url(buffer) {
  const text = btoa(String.fromCharCode(...new Uint8Array(buffer)))
  return text.replaceAll('+', '-').replaceAll('/', '_').replaceAll('=', '')
}

/** The same at each visit, so that a new subscription replaces the old one. */
function deviceId() {
  const id = localStorage.getItem('push-device') ?? crypto.randomUUID()
  localStorage.setItem('push-device', id)
  return id
}

async function send(method, body) {
  const response = await fetch(`${SERVER}/${deviceId()}`, {
    method,
    headers: {
      Authorization: `Bearer ${await clientToken()}`,
      'Content-Type': 'application/json',
    },
    body: body && JSON.stringify(body),
  })
  if (!response.ok) {
    throw new Error(`sous-push answered ${response.status}: ${await response.text()}`)
  }
}
```

The page shows a button as long as the user has not decided:

```js
// page.js
import { canPush, startPush, turnOnPush } from './push.js'

const button = document.querySelector('#push')
button.hidden = !canPush() || Notification.permission !== 'default'
button.addEventListener('click', async () => {
  await turnOnPush()
  button.hidden = true
})

startPush().catch((error) => console.warn('Not registered, the next visit tries again', error))
```

- **Ask after a click.** Safari asks only then, and people who see the question without a reason say no. After a no, the site cannot ask again. Only the user can change it, in the settings of the browser.
- **On an iPhone or iPad, a site can have push only from the Home Screen.** It needs iOS 16.4 or later, and the user must first add the site with **Add to Home Screen** ([Apple](https://developer.apple.com/documentation/usernotifications/sending-web-push-notifications-in-web-apps-and-browsers)). In a normal Safari tab there, `canPush()` is `false`.
- **If the site has a content security policy**, `connect-src` must allow the address of sous-push.

## Show and open messages

The service worker must be at the root of the site, here `/push-worker.js`.

```js
// push-worker.js
self.addEventListener('push', (event) => {
  // Without data, the browser has read the message itself, and shows it when nothing is done here.
  if (!event.data) return
  const { title, navigate, data, ...options } = event.data.json().notification
  const shown = self.registration.showNotification(title, {
    ...options,
    icon: '/icon.png',
    data: { ...data, link: navigate },
  })
  event.waitUntil(shown)
})

self.addEventListener('notificationclick', (event) => {
  event.notification.close()
  event.waitUntil(open(event.notification.data.link))
})

async function open(link) {
  const windows = await self.clients.matchAll({ type: 'window', includeUncontrolled: true })
  const shown = windows.find((window) => window.url === link)
  return shown ? shown.focus() : self.clients.openWindow(link)
}
```

sous-push sends web messages in the format of [Declarative Web Push](https://www.w3.org/TR/push-api/#declarative-push-message). Safari 18.4 and Firefox 162 and later show such a message without the service worker, and open its link. All other browsers, such as Chrome and Edge, give it to the service worker, which reads the same JSON.

- **Always show something.** Chrome, Edge and Safari allow no silent push. A `push` event that shows nothing [costs a site its permission in Safari](https://developer.apple.com/documentation/usernotifications/sending-web-push-notifications-in-web-apps-and-browsers).
- **Put into the link what the page must know.** The `data` of a message reaches only the service worker, where it is `event.notification.data`. A browser that opens the link itself does not pass it on.

## Sign in and sign out

- **When a page loads**, the site registers again. This brings back a device that sous-push has [removed](../../guides/devices/), and keeps the subscription up to date, which the browser can change on its own. If nobody is signed in, your backend gives no client token, and nothing is registered. If your site loads a new page at every click, once per visit is enough: sous-push takes 60 of these requests a minute from one user.
- **After a user signs in**, call `startPush()`. If another user was signed in with this browser before, sous-push takes it away from that user.
- **Before a user signs out**, call `signOutPush()`, and then end the session. An error in it should not stop the user. The subscription is gone in any case, and sous-push removes the device when the push service refuses the next message.

## When nothing arrives

- **`startPush()` fails with a message about CORS.** The origin of the site is not in `client_origins`. An origin has the scheme and the port, and no path: `https://shop.example`.
- **The registration fails with 422.** The answer says what is wrong. Most often `VAPID_KEY` is not a public key that the app has in sous-push.
- **sous-push says that the push service accepted the message.** Accepted means that the push service has it, not that the browser has shown it. A browser that is closed gets it at its next start, if the message has not expired. Look also at the notification settings of the system, not only of the browser.
- **sous-push names a problem.** See [the problems with Web Push](../../providers/web-push/#problems).

## Tracking

When `[<app>.tracking]` is enabled in sous-push, each web notification includes a signed 48-character token in `notification.data.sous_push.token`. Your service worker can report `"delivered"` in its `push` handler and `"opened"` in its `notificationclick` handler without a client token. Make sure the site's origin is listed in `client_origins`:

```js
// Inside /push-worker.js
const TRACK_URL = 'https://push.example.com/v1/client/track'

function reportTrack(eventName, data) {
  const token = data?.sous_push?.token
  if (!token) return Promise.resolve()
  return fetch(TRACK_URL, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({
      events: [{ token, event: eventName, at: new Date().toISOString() }],
    }),
  }).catch(() => {})
}

self.addEventListener('push', (event) => {
  if (!event.data) return
  const { title, navigate, data, ...options } = event.data.json().notification
  const shown = self.registration.showNotification(title, {
    ...options,
    icon: '/icon.png',
    data: { ...data, link: navigate },
  })
  event.waitUntil(Promise.all([shown, reportTrack('delivered', data)]))
})

self.addEventListener('notificationclick', (event) => {
  event.notification.close()
  event.waitUntil(
    Promise.all([
      reportTrack('opened', event.notification.data),
      open(event.notification.data.link),
    ]),
  )
})
```

A browser with [Declarative Web Push](https://www.w3.org/TR/push-api/#declarative-push-message) shows the notification itself when your service worker does not. Those deliveries stay unknown unless opened. See [Delivery and open tracking](../../guides/tracking/).

## Clear what was read

When `[<app>.clear_everywhere]` is enabled in sous-push, the service worker can take away notifications that the user has [read on another device](../../guides/reading-and-clearing/). The next notification has a list `clear` with their tags in `data.sous_push`:

```js
// Inside /push-worker.js
async function clearRead(data) {
  const tags = data?.sous_push?.clear ?? []
  const found = await Promise.all(tags.map((tag) => self.registration.getNotifications({ tag })))
  for (const notification of found.flat()) notification.close()
}

self.addEventListener('push', (event) => {
  if (!event.data) return
  const { title, navigate, data, ...options } = event.data.json().notification
  const shown = self.registration.showNotification(title, {
    ...options,
    icon: '/icon.png',
    data: { ...data, link: navigate },
  })
  event.waitUntil(Promise.all([shown, clearRead(data)]))
})
```

Use one `push` handler: if the site has [tracking](#tracking) too, put all three calls into the same `Promise.all`. Browsers get no silent updates, so a notification stays until the next one comes.

The page reports what the user reads here, with a client token whose `can` has `"read"`. Add this to `push.js`:

```js
/** `what` is `{ replace_key: 'chat-12' }` when a chat is opened, or `{ messages: [id] }` with the ID in `sous_push`. */
export async function reportRead(what) {
  const response = await fetch('https://push.example.com/v1/client/read', {
    method: 'POST',
    headers: {
      Authorization: `Bearer ${await clientToken()}`,
      'Content-Type': 'application/json',
    },
    body: JSON.stringify(what),
  })
  if (!response.ok) throw new Error(`sous-push answered ${response.status}`)
}
```

## KaiOS

KaiOS apps use the same W3C Push API and Service Worker as websites. Enable `[<app>.web_push]` and `[<app>.kaios]` in sous-push first; see [KaiOS](../../providers/kaios/).

- **KaiOS 2.5** runs Gecko 48 (2016): declare `"push"`, `"serviceworker"`, and `"desktop-notification"` permissions in `manifest.webapp`, avoid newer JavaScript syntax such as optional chaining (`?.`), and register with `"platform": "kaios"` and `"encoding": "aesgcm"`.
- **KaiOS 3.0 and 4.0** need no `manifest.webapp` push permission and support standard `"encoding": "aes128gcm"` (the default when omitted).

```js
// kaios-worker.js (ES5/Gecko 48 safe; not tested on a real KaiOS device)
self.addEventListener('push', function (event) {
  if (!event.data) return
  var payload = event.data.json()
  var notification = payload && payload.notification
  if (!notification) return
  event.waitUntil(
    self.registration.showNotification(notification.title, {
      body: notification.body,
      tag: notification.tag,
      data: { url: notification.navigate },
    }),
  )
})

self.addEventListener('notificationclick', function (event) {
  event.notification.close()
  var url = event.notification.data && event.notification.data.url
  // KaiOS 2.5 uses clients.openApp(); KaiOS 3.0+ uses clients.openWindow(url).
  event.waitUntil(self.clients.openApp ? self.clients.openApp() : self.clients.openWindow(url))
})
```

When registering from a KaiOS 2.5 app, include `"encoding": "aesgcm"`:

```js
var sub = subscription.toJSON()
fetch(SERVER + '/' + deviceId(), {
  method: 'PUT',
  headers: {
    Authorization: 'Bearer ' + token,
    'Content-Type': 'application/json',
  },
  body: JSON.stringify({
    platform: 'kaios',
    address: {
      web_push: {
        endpoint: sub.endpoint,
        keys: sub.keys,
        vapid_key: VAPID_KEY,
        encoding: 'aesgcm',
      },
    },
  }),
})
```
