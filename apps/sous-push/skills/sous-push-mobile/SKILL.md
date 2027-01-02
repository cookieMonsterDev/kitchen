---
name: sous-push-mobile
description: >
  Use when integrating client apps or websites with sous-push: signing short-lived client tokens on
  the backend, registering and removing devices from iOS/macOS (Swift, APNs, Live Activities,
  UNNotificationServiceExtension RFC 8291 decryption), Android (Kotlin, FCM installation IDs,
  UnifiedPush distributors and confirmation, standalone WebSocket with Doze exemptions, RFC 8291
  decryption), Web and KaiOS (JavaScript Service Worker, VAPID, aes128gcm and aesgcm), HarmonyOS
  Next (ArkTS Push Kit), Linux mobile and desktop (WebSocket to D-Bus/libnotify and systemd user
  services), React Native and Flutter native bridges, reporting delivered/opened tracking events,
  and reporting or clearing read notifications.
metadata:
  purpose: >-
    Writes direct, minimal client code for every platform supported by sous-push without installing
    or inventing a third-party push SDK.
  type: sub-skill
  library: 'sous-push'
  library_version: '0.1.0'
requires:
  - sous-push
sources:
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-push/clients/ios-and-macos.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-push/clients/android.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-push/clients/web.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-push/clients/harmonyos.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-push/clients/linux.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-push/clients/react-native-and-flutter.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-push/guides/encryption.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-push/guides/tracking.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-push/guides/reading-and-clearing.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-push/providers/direct.md'
  - 'cookieMonsterDev/kitchen:apps/sous-docs/src/content/docs/sous-push/providers/unifiedpush.md'
---

# sous-push mobile and clients

This skill builds on `sous-push`. Read it first for shared rules and vocabulary.

**Do not invent, install, or wrap a third-party push SDK.** sous-push has no client SDK by design.
Use direct, small platform snippets against the native OS push APIs and plain HTTP/WebSocket calls.
iOS and macOS apps need no Firebase SDK at all.

## Setup: client tokens

Apps call `/v1/client/*` directly using a short-lived JWT signed by your backend (HS256 with a
secret in `apps.<app>.client_secrets`, or ES256 with the public key in `client_public_keys`):

```ts
// Backend endpoint (e.g. GET /push-token) after authenticating the user session.
import { createHmac } from 'node:crypto';

const b64 = (v: unknown) => Buffer.from(JSON.stringify(v)).toString('base64url');

export function signClientToken(userId: string, secret: string, opts?: { device?: string; can?: string[] }) {
  const now = Math.floor(Date.now() / 1000);
  const claims = {
    aud: 'sous-push/shop',
    sub: userId,
    iat: now,
    exp: now + 600, // keep short (minutes); max 24 h
    ...(opts?.device && { device: opts.device }),
    ...(opts?.can && { can: opts.can }),
  };
  const body = `${b64({ alg: 'HS256', typ: 'JWT' })}.${b64(claims)}`;
  return `${body}.${createHmac('sha256', secret).update(body).digest('base64url')}`;
}
```

- `can` defaults to `["devices"]`. Add `"topics"`, `"preferences"`, `"read"` or `"socket"` only
  when the client calls those endpoints.
- Direct WebSocket (`GET /v1/client/socket`) **requires** both `"socket"` in `can` and a `device`
  claim.
- Browsers and WebViews require their exact origin (scheme + host + port, no path, no `*`) in
  `apps.<app>.client_origins`. Limit is 60 client requests per user per minute.
- **Lifecycle on every platform:** persist one stable per-installation `device` ID, call
  `PUT /v1/client/devices/{device}` on every app start and sign-in (sending all fields), and call
  `DELETE /v1/client/devices/{device}` before signing out while the session is still valid.

## Core Patterns

### iOS and macOS (Swift)

- **Capabilities:** enable **Push Notifications** (plus **Time Sensitive Notifications** for urgent
  alerts, and **Background Modes → Remote notifications** only if using silent updates).
- **Registration:** call `registerForRemoteNotifications()`, hex-encode `deviceToken`, and `PUT
  /v1/client/devices/{device}` with `platform: "ios"` or `"macos"` and
  `address: { "apns": { "token": "<hex>", "environment": "production" | "sandbox" } }`. Use
  `UIDevice.current.identifierForVendor` on iOS (UUID in `UserDefaults` on macOS). When migrating an
  iOS app off Firebase, pass `"replaces": "<old-fcm-token>"` until Firebase is removed.
- **Live Activities (`[<app>.live_activities]`):**
  - Register push-to-start tokens (iOS 17.2+) with `PUT /v1/client/devices/{device}/activity-start-tokens/{kind}`
    (`{ "token": "<hex>" }`).
  - Register per-activity update tokens with `PUT /v1/client/devices/{device}/activities/{name}`
    (`{ "kind", "token" }`), and remove on end with `DELETE .../activities/{name}`.
  - For broadcast channels (iOS 18+), start with `Activity.request(..., pushType: .channel(channelID))`
    or let the backend start via `POST /activities` with `channel`.
- **RFC 8291 decryption (`UNNotificationServiceExtension`):**
  - Generate a P-256 key pair + 16-byte random `auth` secret, store private key + `auth` in a shared
    App Group Keychain, and include `encryption: { "p256dh": "<65B base64url>", "auth": "<16B base64url>" }`
    when registering.
  - In `didReceive(_:withContentHandler:)`, read `userInfo["sous_push"]["sealed"]`, decrypt RFC 8291
    `aes128gcm` (16B salt, 4B `rs`, 1B `idlen=65`, 65B ephemeral pubkey, AES-128-GCM ciphertext with
    trailing `0x02` delimiter) using CryptoKit, and populate `title`/`subtitle`/`body`/`sound`/`badge`.
  - If decryption fails, deliver the unmodified content so the user sees `neutral_text`.
- See [iOS and macOS apps](https://cookiemonsterdev.github.io/kitchen/docs/sous-push/clients/ios-and-macos/) for the complete Swift snippets.

### Android (Kotlin)

- **FCM (Google Play devices):**
  - Use `com.google.firebase:firebase-messaging`, enable `firebase_messaging_installation_id_enabled`
    and set `firebase_messaging_auto_init_enabled` to `false` in `AndroidManifest.xml`.
  - Create one `NotificationChannel` per app `category` (same ID). Register with `platform: "android"`
    and `address: { "fcm": { "fid": "<installation-id>" } }` (or `token` for legacy tokens).
  - Never run HTTP calls on the main thread.
- **UnifiedPush (de-Googled Android: GrapheneOS, CalyxOS, LineageOS, /e/OS):**
  - Use `org.unifiedpush.android:connector` to obtain endpoint + Web Push keys, and register with
    `platform: "android"` and `address: { "web_push": { "endpoint", "keys": { "p256dh", "auth" }, "vapid_key" } }`.
  - The connector decrypts RFC 8291 `aes128gcm` payloads for you. If `[<app>.unified_push]` has
    `confirm = true`, extract `notification.data.sous_push.confirm` and `POST /v1/client/devices/{device}/confirm`
    with `{ "code": "..." }` and the client token.
- **Standalone direct WebSocket (no Google Play or UnifiedPush):**
  - Register `platform: "android"`, `address: { "socket": {} }`, open `GET /v1/client/socket` with a
    client token carrying `can: ["devices", "socket"]` and `device`, display each JSON frame, and
    reply `{"received": "<id>"}` within 30 seconds.
  - Run inside a foreground service (`foregroundServiceType="specialUse"`) and document/request
    Android Doze / battery-optimization exemption (`ACTION_REQUEST_IGNORE_BATTERY_OPTIMIZATIONS`) so
    the OS does not kill the socket while asleep.
- **RFC 8291 decryption:** store P-256 private key + 16-byte `auth` in Android Keystore /
  `EncryptedSharedPreferences`, register `encryption: { p256dh, auth }`, and decrypt
  `JSONObject(message.data["sous_push"]).getString("sealed")` inside `FirebaseMessagingService.onMessageReceived`
  (showing `neutral` if decryption fails).
- See [Android apps](https://cookiemonsterdev.github.io/kitchen/docs/sous-push/clients/android/) for complete Kotlin code.

### Web and KaiOS (JavaScript Service Worker)

- **Web browsers:** register a root service worker (`/push-worker.js`), request `Notification.requestPermission()`
  from a user click (Safari requires a user gesture, and iOS/iPadOS Safari requires **Add to Home
  Screen** on iOS 16.4+), subscribe via `pushManager.subscribe({ userVisibleOnly: true, applicationServerKey: VAPID_KEY })`,
  and `PUT /v1/client/devices/{device}` with `platform: "web"` and `address: { "web_push": { ...subscription.toJSON(), vapid_key: VAPID_KEY } }`.
- **Service worker:** sous-push sends the W3C Declarative Web Push JSON shape (`event.data.json().notification`).
  Always call `self.registration.showNotification(...)` inside `event.waitUntil(...)` — Chrome, Edge
  and Safari forbid silent web pushes (Safari revokes permission). Pass navigation targets in `link`
  (`notification.navigate`), not only in `data`.
- **KaiOS:** enable `[<app>.web_push]` and `[<app>.kaios]`.
  - **KaiOS 2.5 (Gecko 48):** declare `"push"`, `"serviceworker"` and `"desktop-notification"` in
    `manifest.webapp`, write ES5-safe JS (no `?.`), register `platform: "kaios"` with
    `"encoding": "aesgcm"`, and fall back to `self.clients.openApp()` when `openWindow` is absent.
  - **KaiOS 3.0 / 4.0:** use standard `"encoding": "aes128gcm"` (default).
- See [Websites and KaiOS](https://cookiemonsterdev.github.io/kitchen/docs/sous-push/clients/web/).

### HarmonyOS Next (ArkTS)

- Declare `ohos.permission.INTERNET` and the `action.ohos.push.listener` skill on one `UIAbility`
  in `module.json5`.
- Register `pushService.receiveMessage('BACKGROUND', ...)` and `'DEFAULT'` synchronously in
  `onCreate` (before any `await`), listen to `tokenUpdate`, call `pushService.getToken()`, and `PUT`
  with `platform: "harmonyos"` and `address: { "harmonyos": { "token": "..." } }`.
- Read tap links from `want.parameters['sous_push']['link']` in `onCreate` and `onNewWant`.
- See [HarmonyOS Next apps](https://cookiemonsterdev.github.io/kitchen/docs/sous-push/clients/harmonyos/).

### Linux mobile and desktop

- **Prefer UnifiedPush (KUnifiedPush) when available** so all apps share one connection.
- **Otherwise use direct WebSocket:** register `platform: "linux"`, `address: { "socket": {} }`,
  connect to `wss://.../v1/client/socket` with `Authorization: Bearer <token>` (`can: ["devices", "socket"]`
  and `device`), map `replace_id` to D-Bus notification handles, send `{"received": "<id>"}` per
  frame, and reconnect with jittered exponential backoff.
- Forward to `org.freedesktop.Notifications` / `libnotify` (or XDG `org.freedesktop.portal.Notification`
  inside Flatpak). Escape `<`, `>` and `&` for markup daemons, never pass untrusted notification
  text through a shell, and run as a `systemd` user service under `graphical-session.target` (no
  `network-online.target` in user units).
- See [Linux mobile and desktop](https://cookiemonsterdev.github.io/kitchen/docs/sous-push/clients/linux/).

### React Native and Flutter

- Keep the native Swift (`ios/`) and Kotlin (`android/`) files directly inside the app project. Do
  not install a third-party push wrapper.
- Have JavaScript or Dart fetch the client token from your backend and pass it into thin native
  methods (`turnOn`, `start`, `signOut`) via a **Turbo Native Module** (React Native) or
  **`MethodChannel`** (Flutter).
- Handle cold-start notification taps cleanly: buffer the opened link natively until JS/Dart mounts
  (`takeLink()` + `onOpened` in React Native; `ChannelBuffers` in Flutter). With Expo, use a
  development build and a config plugin or local module (not Expo Go).
- See [React Native and Flutter apps](https://cookiemonsterdev.github.io/kitchen/docs/sous-push/clients/react-native-and-flutter/).

### Tracking, read reporting and clearing

- **Delivery & open tracking (`POST /v1/client/track`):** no API key and no client token needed, so
  background extensions and service workers can call it without a session. Read the 48-char
  `sous_push.token` and post `{ "events": [{ "token", "event": "delivered" | "opened", "at"?: "<RFC 3339>" }] }`
  (up to 100 events). Report `delivered` in iOS NSE / Android `FirebaseMessagingService` / Web
  `push` handler, and `opened` in tap / `notificationclick` handlers.
- **Report read (`POST /v1/client/read`):** call with a client token carrying `can: ["read"]` (and
  `device` so the reading device skips the silent update) with `{ "messages": [...] }`,
  `{ "replace_key": "..." }` or `{ "group": "..." }`.
- **Clear on other devices:** inspect `sous_push.clear` (array of up to 20 22-char tags/collapse
  IDs) in silent updates and incoming notifications:
  - iOS/macOS: `UNUserNotificationCenter.removeDeliveredNotifications(withIdentifiers:)` (both in
    silent push handler and NSE).
  - Android: `NotificationManager.cancel(tag, NOTIFICATION_ID)`.
  - Web: `self.registration.getNotifications({ tag })` then `notification.close()`.

## Common Mistakes

- **CRITICAL — Adding a third-party push SDK or Firebase SDK on iOS.** Use APNs directly in Swift
  and plain HTTP/WebSocket calls on every platform.
- **CRITICAL — Passing remote notification text to a shell command on Linux.** Use `libnotify`/D-Bus
  directly or `subprocess` argv arrays with `--`, and escape markup.
- **HIGH — Using a new random device ID on every app launch.** That creates duplicate devices until
  hitting the 100-device cap and doubles notifications. Persist one ID per installation.
- **HIGH — Mixing APNs `sandbox` and `production` environments.** Match `environment` to the app's
  code signing profile (`DEBUG` vs release/TestFlight).
- **HIGH — Failing to acknowledge direct WebSocket frames.** Missing `{"received": "<id>"}` within
  30 seconds closes the socket (`1008`) and parks messages as `device_offline`.
- **HIGH — Leaving the device registered on sign-out.** Call `DELETE /v1/client/devices/{device}` so
  the next user of the phone does not receive the previous user's notifications.
- **MEDIUM — Calling `POST /v1/client/track` with a user auth token or forgetting `client_origins`.**
  Tracking needs no auth header, only the signed `sous_push.token` (and `client_origins` for CORS
  in browsers).

## Completion

- App registers on launch and sign-in (`200`/`201`), updates metadata on restart with the same
  device ID, and removes the device on sign-out (`204`).
- Tapping a notification opens the target `link` from both cold start and foreground.
- If encryption, tracking, clearing, Live Activities or direct WebSocket are enabled, each path is
  wired and fails safely (e.g. `neutral_text` shown on decryption failure).

## References

- [iOS & macOS](https://cookiemonsterdev.github.io/kitchen/docs/sous-push/clients/ios-and-macos/), [Android](https://cookiemonsterdev.github.io/kitchen/docs/sous-push/clients/android/), [Web & KaiOS](https://cookiemonsterdev.github.io/kitchen/docs/sous-push/clients/web/), [HarmonyOS Next](https://cookiemonsterdev.github.io/kitchen/docs/sous-push/clients/harmonyos/), [Linux](https://cookiemonsterdev.github.io/kitchen/docs/sous-push/clients/linux/), [React Native & Flutter](https://cookiemonsterdev.github.io/kitchen/docs/sous-push/clients/react-native-and-flutter/).
- [Platforms & untested list](https://cookiemonsterdev.github.io/kitchen/docs/sous-push/providers/platforms/#not-tested-with-a-real-device).
