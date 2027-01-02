---
title: Android apps
description: Register an Android phone with sous-push through Firebase Cloud Messaging, and show and open its messages, with Kotlin.
order: 2
---

An Android app gets its messages through Google's Firebase Cloud Messaging, FCM. The app asks Firebase for its address and gives it to sous-push. While the app is closed or in the background, Android shows the messages without any code of yours. While it is open, the app shows them itself.

FCM needs a phone with Android 7 or later and [Google Play](https://firebase.google.com/docs/cloud-messaging/android/get-started). A phone without Google Play gets nothing. The code on this page needs Android 8 (`minSdk` 26), Firebase Messaging 25.1.2 or later, and no other library.

Before you start, [set up Firebase](../../providers/fcm/) and add `client_secrets` or `client_public_keys` to the app in sous-push.

## Prepare the project

[Add Firebase to your project](https://firebase.google.com/docs/android/setup), with the library `com.google.firebase:firebase-messaging`. Then add this to the manifest:

```xml
<!-- AndroidManifest.xml -->
<manifest xmlns:android="http://schemas.android.com/apk/res/android">
    <uses-permission android:name="android.permission.INTERNET" />
    <uses-permission android:name="android.permission.POST_NOTIFICATIONS" />

    <application>
        <activity
            android:name=".MainActivity"
            android:exported="true"
            android:launchMode="singleTop">
            <intent-filter>
                <action android:name="android.intent.action.MAIN" />
                <category android:name="android.intent.category.LAUNCHER" />
            </intent-filter>
        </activity>

        <service
            android:name=".PushService"
            android:exported="false">
            <intent-filter>
                <action android:name="com.google.firebase.MESSAGING_EVENT" />
            </intent-filter>
        </service>

        <!-- The address is the Firebase installation ID. The older tokens are deprecated. -->
        <meta-data
            android:name="firebase_messaging_installation_id_enabled"
            android:value="true" />
        <!-- The app registers when a user is signed in, not on its own at the first start. -->
        <meta-data
            android:name="firebase_messaging_auto_init_enabled"
            android:value="false" />
        <!-- For the messages that Android shows itself. -->
        <meta-data
            android:name="com.google.firebase.messaging.default_notification_icon"
            android:resource="@drawable/ic_notification" />
        <meta-data
            android:name="com.google.firebase.messaging.default_notification_channel_id"
            android:value="general" />
    </application>
</manifest>
```

`ic_notification` is a white shape on a transparent background. Without it, Android shows your app icon [in white](https://firebase.google.com/docs/cloud-messaging/android/receive-messages), which is often only a square. If your app uses Google Analytics, it also needs `firebase_analytics_collection_enabled` with `false` to [stop Firebase from registering on its own](https://firebase.google.com/docs/cloud-messaging/android/get-started#prevent-auto-initialization).

## Talk to sous-push

Two parts are yours: `SERVER` is the public address of your sous-push, and `clientToken()` asks your backend for a [client token](../../guides/devices/) of the user who is signed in.

```kotlin
// Push.kt
package com.example.shop

import android.Manifest
import android.app.Activity
import android.app.NotificationChannel
import android.app.NotificationManager
import android.content.Context
import android.os.Build
import com.google.firebase.messaging.FirebaseMessaging
import java.io.File
import java.io.IOException
import java.net.HttpURLConnection
import java.net.URL
import java.util.Locale
import java.util.TimeZone
import java.util.UUID
import org.json.JSONObject

object Push {
    const val DEFAULT_CHANNEL = "general"
    private const val SERVER = "https://push.example.com/v1/client/devices"

    /** Your backend knows who is signed in, and answers with a client token for this user. */
    private fun clientToken(): String {
        val connection = URL("https://shop.example/push-token").openConnection() as HttpURLConnection
        return load(connection)
    }

    /** Asks the user for the permission. Call it from a button that says what the messages are about. */
    fun turnOn(activity: Activity) {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            activity.requestPermissions(arrayOf(Manifest.permission.POST_NOTIFICATIONS), 0)
        } else {
            start(activity)
        }
    }

    /** Call it at each start of the app and each time a user signs in. */
    fun start(context: Context) {
        val manager = context.getSystemService(NotificationManager::class.java)
        val importance = NotificationManager.IMPORTANCE_HIGH
        manager.createNotificationChannel(NotificationChannel(DEFAULT_CHANNEL, "General", importance))
        // One channel for each category in the settings of sous-push, with the same ID.
        manager.createNotificationChannel(NotificationChannel("orders", "Orders", importance))
        if (manager.areNotificationsEnabled()) {
            FirebaseMessaging.getInstance().register()
        }
    }

    /** Firebase answers `register()` with this installation ID. Not for the main thread. */
    fun register(context: Context, installationId: String) {
        val info = context.packageManager.getPackageInfo(context.packageName, 0)
        val registration = JSONObject()
            .put("platform", "android")
            .put("address", JSONObject().put("fcm", JSONObject().put("fid", installationId)))
            .put("language", Locale.getDefault().toLanguageTag())
            .put("time_zone", TimeZone.getDefault().id)
            .put("app_version", info.versionName)
        send(context, "PUT", registration)
    }

    /**
     * Call it when the user signs out, while the session with your backend still works. Not for the
     * main thread.
     */
    fun signOut(context: Context) {
        FirebaseMessaging.getInstance().unregister()
        send(context, "DELETE", null)
    }

    private fun send(context: Context, method: String, body: JSONObject?) {
        val url = URL("$SERVER/${deviceId(context)}")
        val connection = url.openConnection() as HttpURLConnection
        connection.requestMethod = method
        connection.setRequestProperty("Authorization", "Bearer ${clientToken()}")
        if (body != null) {
            connection.doOutput = true
            connection.setRequestProperty("Content-Type", "application/json")
            connection.outputStream.use { it.write(body.toString().toByteArray()) }
        }
        load(connection)
    }

    private fun load(connection: HttpURLConnection): String {
        try {
            if (connection.responseCode !in 200..299) {
                val answer = connection.errorStream?.bufferedReader()?.readText()
                throw IOException("${connection.url} answered ${connection.responseCode}: $answer")
            }
            return connection.inputStream.bufferedReader().readText()
        } finally {
            connection.disconnect()
        }
    }

    /** The same at each start. It is not in the backup, which would bring it to a second phone. */
    @Synchronized
    private fun deviceId(context: Context): String {
        val file = File(context.noBackupFilesDir, "push-device")
        if (!file.exists()) {
            file.writeText(UUID.randomUUID().toString())
        }
        return file.readText()
    }
}
```

- **Android asks at most [twice](https://developer.android.com/training/permissions/requesting#handle-denial).** After that, `turnOn()` shows nothing, and only the user can change it, in the settings of the phone. So ask when the user knows what for.
- **The channel decides how a message looks and sounds.** Android 8 and later need a channel for each notification, and only the user can change it later. The `category` of a message is the ID of its channel. For a category without a channel, FCM takes the default channel of the manifest.
- **The device ID stays the same, the installation ID may not.** Firebase gives a new one when the app data is deleted, for example. With one device ID, the new address replaces the old one.
- **An app that still uses the older FCM tokens** registers with `"fcm": { "token": "..." }` instead. When it changes to installation IDs, the same device ID is all that is needed: Google refuses the old token from then on.

## Receive messages

Firebase starts this service when it has an address, and when a message comes while the app is open.

```kotlin
// PushService.kt
package com.example.shop

import android.app.Notification
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Intent
import android.util.Log
import com.google.firebase.messaging.FirebaseMessagingService
import com.google.firebase.messaging.RemoteMessage
import java.io.IOException

class PushService : FirebaseMessagingService() {
    override fun onRegistered(installationId: String) {
        try {
            Push.register(this, installationId)
        } catch (error: IOException) {
            Log.w("Push", "Not registered, the next start tries again", error)
        }
    }

    /** A message came while the app is open. Without this method, nothing is shown. */
    override fun onMessageReceived(message: RemoteMessage) {
        val content = message.notification ?: return
        val manager = getSystemService(NotificationManager::class.java)
        val channel = content.channelId?.takeIf { manager.getNotificationChannel(it) != null }
        val open = Intent(this, MainActivity::class.java)
        message.data.forEach { (name, value) -> open.putExtra(name, value) }
        val flags = PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE
        val notification = Notification.Builder(this, channel ?: Push.DEFAULT_CHANNEL)
            .setSmallIcon(R.drawable.ic_notification)
            .setContentTitle(content.title)
            .setContentText(content.body)
            .setStyle(Notification.BigTextStyle().bigText(content.body))
            .setContentIntent(PendingIntent.getActivity(this, content.tag.hashCode(), open, flags))
            .setAutoCancel(true)
            .build()
        // The tag is the same when a message comes twice, so that it is shown once.
        manager.notify(content.tag, 0, notification)
    }
}
```

## Open messages

A tap starts the main activity, with the `data` of the message and `sous_push` as extras. `sous_push` is a text with JSON in it, since FCM carries only texts.

```kotlin
// MainActivity.kt
package com.example.shop

import android.app.Activity
import android.content.Intent
import android.net.Uri
import android.os.Bundle
import org.json.JSONException
import org.json.JSONObject

class MainActivity : Activity() {
    override fun onCreate(state: Bundle?) {
        super.onCreate(state)
        Push.start(this)
        // After a rotation, the same intent comes again.
        if (state == null) {
            open(intent)
        }
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        open(intent)
    }

    override fun onRequestPermissionsResult(code: Int, names: Array<String>, results: IntArray) {
        super.onRequestPermissionsResult(code, names, results)
        Push.start(this)
    }

    private fun open(intent: Intent) {
        val message = intent.getStringExtra("sous_push") ?: return
        val link = try {
            JSONObject(message).optString("link")
        } catch (_: JSONException) {
            return
        }
        if (link.isNotEmpty()) {
            show(Uri.parse(link))
        }
    }

    private fun show(link: Uri) {
        // Go to the screen of your app that belongs to this link.
    }
}
```

With `"data": { "order": "1042" }`, the order is `intent.getStringExtra("order")`.

**Do not trust the extras.** Every app on the phone can start your main activity and send its own. Use the link and the data to choose a screen, never to do something for the user.

## Action buttons

FCM has no notification field for action buttons, so Android only shows buttons when your app builds the notification itself. sous-push places the `actions` array inside `data["sous_push"]`. Read it in `PushService.onMessageReceived` and attach each action with `addAction`:

```kotlin
import android.graphics.drawable.Icon
import org.json.JSONException
import org.json.JSONObject

private fun addActions(
    builder: Notification.Builder,
    message: RemoteMessage,
    requestBase: Int,
) {
    val raw = message.data["sous_push"] ?: return
    val actions = try {
        JSONObject(raw).optJSONArray("actions")
    } catch (_: JSONException) {
        null
    } ?: return
    val flags = PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE
    for (i in 0 until actions.length()) {
        val item = actions.optJSONObject(i) ?: continue
        val id = item.optString("id")
        val title = item.optString("title")
        if (id.isEmpty() || title.isEmpty()) continue
        val intent = Intent(this, MainActivity::class.java)
            .putExtra("sous_push", raw)
            .putExtra("sous_push_action", id)
        val link = item.optString("link")
        if (link.isNotEmpty()) {
            intent.putExtra("sous_push_action_link", link)
        }
        val pending = PendingIntent.getActivity(this, requestBase + i + 1, intent, flags)
        val action = Notification.Action.Builder(null as Icon?, title, pending).build()
        builder.addAction(action)
    }
}
```

Call `addActions(builder, message, content.tag.hashCode())` before `.build()` in `onMessageReceived`. While the app is in the background, Android's system tray shows FCM `notification` messages directly without calling `onMessageReceived`, so buttons appear only for notifications that your service builds itself.

## Sign in and sign out

- **At each start**, the app registers again, and `onRegistered` sends the address. This brings back a device that sous-push has [removed](../../guides/devices/), and keeps the language, the time zone and the version up to date. If nobody is signed in, your backend gives no client token, and nothing is registered.
- **After a user signs in**, call `Push.start(this)`. If another user was signed in on this phone before, sous-push takes it away from that user.
- **Before a user signs out**, call `Push.signOut(this)` on a thread of its own, and then end the session. An error in it should not stop the user. If the phone is offline at this moment, messages for this user can still arrive, until another user signs in on it or your backend removes the device.

## When nothing arrives

- **`onRegistered` is never called.** `register()` returns a task: add a listener to see its error. Without Google Play on the phone, there is no address.
- **The registration fails.** The log has the answer of sous-push, which says what is wrong, such as an expired client token.
- **Messages come only while the app is closed.** `onMessageReceived` is missing, or its channel does not exist.
- **sous-push says that Google accepted the message.** Accepted means that Google has it, not that the phone has shown it. Look at the permission and the channel in the settings of the phone. An app that the user has [stopped in the settings](https://developer.android.com/about/versions/15/behavior-changes-all#enhanced-stop-states) gets nothing until it is opened again.
- **sous-push names a problem.** See [the problems with Firebase](../../providers/fcm/#problems).

## Tracking

When `[<app>.tracking]` is enabled in sous-push, `data["sous_push"]` contains a JSON object with a signed 48-character `"token"` field. Report `"delivered"` in `PushService.onMessageReceived` (when the service handles the message) and `"opened"` in `MainActivity.open` on a background thread. No client token is needed:

```kotlin
// Tracking.kt
package com.example.shop

import java.net.HttpURLConnection
import java.net.URL
import java.time.Instant
import org.json.JSONArray
import org.json.JSONException
import org.json.JSONObject

object Tracking {
    private const val ENDPOINT = "https://push.example.com/v1/client/track"

    /** Call off the main thread with the raw `sous_push` JSON string from the message data or intent. */
    fun report(event: String, sousPushJson: String?) {
        val token = try {
            sousPushJson?.let { JSONObject(it).optString("token") }
        } catch (_: JSONException) {
            null
        }
        if (token.isNullOrEmpty()) return
        val item = JSONObject()
            .put("token", token)
            .put("event", event)
            .put("at", Instant.now().toString())
        val payload = JSONObject().put("events", JSONArray().put(item))
        val connection = URL(ENDPOINT).openConnection() as HttpURLConnection
        try {
            connection.requestMethod = "POST"
            connection.doOutput = true
            connection.setRequestProperty("Content-Type", "application/json")
            connection.outputStream.use { it.write(payload.toString().toByteArray()) }
            connection.responseCode
        } catch (_: Exception) {
            // Best effort: never block showing or opening the notification.
        } finally {
            connection.disconnect()
        }
    }
}
```

In `PushService.onMessageReceived`, call `Tracking.report("delivered", message.data["sous_push"])`. In `MainActivity.open`, run `Tracking.report("opened", message)` on a background executor. While the app is in the background, Android's system tray shows FCM `notification` messages without invoking `onMessageReceived`, so only `"opened"` is reported for those notifications. See [Delivery and open tracking](../../guides/tracking/).

## Clear what was read

When `[<app>.clear_everywhere]` is enabled in sous-push, the app can take away notifications that the user has [read on another device](../../guides/reading-and-clearing/). `data["sous_push"]` then has a list `clear` with their tags. The same file reports what the user reads here, with a client token whose `can` has `"read"`:

```kotlin
// Reading.kt
package com.example.shop

import android.app.NotificationManager
import android.content.Context
import java.io.IOException
import java.net.HttpURLConnection
import java.net.URL
import org.json.JSONException
import org.json.JSONObject

object Reading {
    private const val ENDPOINT = "https://push.example.com/v1/client/read"

    /**
     * Tells sous-push what the user has read, such as `{"replace_key": "chat-12"}` when a chat is opened,
     * or `{"messages": [id]}` with the `id` in `sous_push`. Not for the main thread.
     */
    fun report(what: JSONObject, clientToken: String) {
        val connection = URL(ENDPOINT).openConnection() as HttpURLConnection
        try {
            connection.requestMethod = "POST"
            connection.doOutput = true
            connection.setRequestProperty("Authorization", "Bearer $clientToken")
            connection.setRequestProperty("Content-Type", "application/json")
            connection.outputStream.use { it.write(what.toString().toByteArray()) }
            if (connection.responseCode != 200) {
                throw IOException("sous-push answered ${connection.responseCode}")
            }
        } finally {
            connection.disconnect()
        }
    }

    /** Takes away the notifications that the user has read elsewhere. */
    fun clear(context: Context, sousPushJson: String?) {
        val read = try {
            sousPushJson?.let { JSONObject(it).optJSONArray("clear") }
        } catch (_: JSONException) {
            null
        } ?: return
        val manager = context.getSystemService(NotificationManager::class.java)
        for (index in 0 until read.length()) {
            manager.cancel(read.optString(index), 0)
        }
    }
}
```

Call `Reading.clear(this, message.data["sous_push"])` at the start of `PushService.onMessageReceived`, before the line that returns when there is nothing to show. A silent update has only `data`, so it always comes to this method, also while the app is in the background.

**Turn on `silent_updates` for Android.** While the app is in the background, Android shows a normal notification without calling `onMessageReceived`, so the list in it clears nothing.

## UnifiedPush (de-Googled Android)

On Android phones without Google Play Services (GrapheneOS, CalyxOS, LineageOS, /e/OS), use [UnifiedPush](../../providers/unifiedpush/) with `org.unifiedpush.android:connector:3.3.6` (`minSdk` 16). Enable `[<app>.web_push]` and `[<app>.unified_push]` in sous-push first.

```kotlin
// build.gradle.kts: implementation("org.unifiedpush.android:connector:3.3.6")
package com.example.shop

import android.app.Notification
import android.app.NotificationManager
import org.json.JSONObject
import org.unifiedpush.android.connector.FailedReason
import org.unifiedpush.android.connector.PushService
import org.unifiedpush.android.connector.data.PushEndpoint
import org.unifiedpush.android.connector.data.PushMessage

class UnifiedPushService : PushService() {
    override fun onNewEndpoint(endpoint: PushEndpoint, instance: String) {
        val keys = endpoint.pubKeySet ?: return
        val address = JSONObject().put(
            "web_push",
            JSONObject()
                .put("endpoint", endpoint.url)
                .put("keys", JSONObject().put("p256dh", keys.pubKey).put("auth", keys.auth))
                .put("vapid_key", VAPID_PUBLIC_KEY),
        )
        // PUT /v1/client/devices/{deviceId} with platform = "android" and `address`
        registerUnifiedPush(this, address)
    }

    override fun onMessage(message: PushMessage, instance: String) {
        if (!message.decrypted) return
        val root = JSONObject(message.content.decodeToString())
        val notification = root.optJSONObject("notification") ?: return
        val sousPush = notification.optJSONObject("data")?.optJSONObject("sous_push")

        // When `[<app>.unified_push]` has `confirm = true`, return the code silently.
        val confirmCode = sousPush?.optString("confirm").orEmpty()
        if (confirmCode.isNotEmpty()) {
            confirmUnifiedPushEndpoint(this, confirmCode) // POST /v1/client/devices/{deviceId}/confirm
            return
        }

        val manager = getSystemService(NotificationManager::class.java)
        val built = Notification.Builder(this, Push.DEFAULT_CHANNEL)
            .setSmallIcon(R.drawable.ic_notification)
            .setContentTitle(notification.optString("title"))
            .setContentText(notification.optString("body"))
            .setAutoCancel(true)
            .build()
        manager.notify(notification.optString("tag"), 0, built)
    }

    override fun onRegistrationFailed(reason: FailedReason, instance: String) {
        // INTERNAL_ERROR, NETWORK, ACTION_REQUIRED, or VAPID_REQUIRED
    }

    override fun onUnregistered(instance: String) {
        // DELETE /v1/client/devices/{deviceId}
    }
}
```

Declare the service in `AndroidManifest.xml` (do not use the deprecated `MessagingReceiver`):

```xml
<service android:name=".UnifiedPushService" android:exported="false">
    <intent-filter>
        <action android:name="org.unifiedpush.android.connector.PUSH_EVENT" />
    </intent-filter>
</service>
```

Call `UnifiedPush.register` on every app start using **named arguments** (`vapid = VAPID_PUBLIC_KEY`), because the second positional parameter is `instance`:

```kotlin
UnifiedPush.tryUseCurrentOrDefaultDistributor(this) { success ->
    if (success) {
        UnifiedPush.register(context = this, vapid = VAPID_PUBLIC_KEY)
    }
}
```

- The connector library decrypts RFC 8291 (`aes128gcm`) messages for you (`message.decrypted` is `false` if decryption failed).
- Call `register` on every app start so endpoint updates reach sous-push. With `confirm = true`, re-registering the same endpoint stays confirmed; only a new endpoint triggers a new confirmation push.
- See [Not tested with a real device](../../providers/platforms/#not-tested-with-a-real-device) for the verification status of this example.

## Direct connection without Google Play or UnifiedPush

For Android devices without Google Play Services, **recommend UnifiedPush first**: a single distributor (such as ntfy or NextPush) keeps one shared connection for every app on the phone. Use sous-push's [direct WebSocket transport](../../providers/direct/) on Android only when neither Google Play Services nor a UnifiedPush distributor can be used (for example, standalone F-Droid or direct-download apps).

### Doze and battery-optimization exemptions

When Android enters **Doze**, the system cuts off network access, ignores wake locks, and defers background work—a plain WebSocket connection stops receiving messages until the next maintenance window.

To stay connected in Doze:

- Ask the user to exempt the app from battery optimization. Check `PowerManager.isIgnoringBatteryOptimizations(packageName)` first:
  - `Settings.ACTION_IGNORE_BATTERY_OPTIMIZATION_SETTINGS` opens the system battery optimization list (allowed for all apps; the user picks your app).
  - `Settings.ACTION_REQUEST_IGNORE_BATTERY_OPTIMIZATIONS` with data URI `package:<your.package>` prompts directly and requires `android.permission.REQUEST_IGNORE_BATTERY_OPTIMIZATIONS`.
- **Google Play policy:** Google classifies requesting the battery-optimization exemption for chat or messaging apps that can use FCM as **Not Acceptable**. This policy applies to Google Play distribution; it does not bind apps distributed via F-Droid or direct downloads.
- **Additional OS and vendor limits:**
  - From Android 13, an app unused for 8 days moves to the `restricted` standby bucket unless the user sets battery usage to **Unrestricted**.
  - After a user taps **Force stop** in system settings (stricter on Android 15), the app receives nothing and cannot restart until the user opens it again.
  - Device manufacturers can impose additional background restrictions beyond AOSP Doze.

### Foreground service (`specialUse`)

Keeping a WebSocket open in the background requires an Android foreground service with a persistent notification:

- Use `android:foregroundServiceType="specialUse"` with `FOREGROUND_SERVICE_SPECIAL_USE` and a `<property>` explaining why.
- Do **not** use `dataSync` (Android 15 stops `dataSync` foreground services after 6 hours in 24 hours and blocks starting them from `BOOT_COMPLETED`) or `remoteMessaging` (reserved for transferring text messages between a user's own devices).
- On Android 12+, starting a foreground service from the background is allowed from `BOOT_COMPLETED` and when the app is exempt from battery optimization.
- On Android 13+, request `POST_NOTIFICATIONS` so your notifications appear in the shade.

```xml
<!-- AndroidManifest.xml (direct WebSocket standalone build) -->
<uses-permission android:name="android.permission.INTERNET" />
<uses-permission android:name="android.permission.FOREGROUND_SERVICE" />
<uses-permission android:name="android.permission.FOREGROUND_SERVICE_SPECIAL_USE" />
<uses-permission android:name="android.permission.POST_NOTIFICATIONS" />
<uses-permission android:name="android.permission.REQUEST_IGNORE_BATTERY_OPTIMIZATIONS" />
<uses-permission android:name="android.permission.RECEIVE_BOOT_COMPLETED" />

<service
    android:name=".DirectPushService"
    android:exported="false"
    android:foregroundServiceType="specialUse">
    <property
        android:name="android.app.PROPERTY_SPECIAL_USE_FGS_SUBTYPE"
        android:value="Keeps a direct WebSocket connection to the user's sous-push server" />
</service>
```

### Connecting and confirming messages

Register the device with `"address": { "socket": {} }` (with a client token whose `can` includes `"devices"` and `"socket"` and whose `device` matches your persisted device ID), then connect from `DirectPushService` to `wss://<host>/v1/client/socket`:

```kotlin
// DirectPushService.kt (excerpt; uses OkHttp WebSocket)
package com.example.shop

import android.app.Notification
import android.app.NotificationManager
import android.app.Service
import android.content.Intent
import android.content.pm.ServiceInfo
import android.os.Build
import android.os.IBinder
import okhttp3.OkHttpClient
import okhttp3.Request
import okhttp3.Response
import okhttp3.WebSocket
import okhttp3.WebSocketListener
import org.json.JSONObject

class DirectPushService : Service() {
    private val client = OkHttpClient()
    private var socket: WebSocket? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        val ongoing = Notification.Builder(this, Push.DEFAULT_CHANNEL)
            .setSmallIcon(R.drawable.ic_notification)
            .setContentTitle("Connected for notifications")
            .setOngoing(true)
            .build()
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
            startForeground(1, ongoing, ServiceInfo.FOREGROUND_SERVICE_TYPE_SPECIAL_USE)
        } else {
            startForeground(1, ongoing)
        }
        connect()
        return START_STICKY
    }

    private fun connect() {
        val token = fetchSocketClientToken() // JWT with `device` and `can: ["socket"]`
        val request = Request.Builder()
            .url("wss://push.example.com/v1/client/socket")
            .header("Authorization", "Bearer $token")
            .build()
        socket = client.newWebSocket(request, object : WebSocketListener() {
            override fun onMessage(webSocket: WebSocket, text: String) {
                val frame = JSONObject(text)
                val id = frame.optString("id")
                if (id.isEmpty()) return
                showNotification(frame)
                webSocket.send(JSONObject().put("received", id).toString())
            }

            override fun onFailure(webSocket: WebSocket, t: Throwable, response: Response?) {
                // Reconnect with exponential backoff and random jitter; fetch a fresh client token.
            }
        })
    }

    private fun showNotification(frame: JSONObject) {
        if (frame.optBoolean("silent", false)) return
        val manager = getSystemService(NotificationManager::class.java)
        val tag = frame.optString("replace_id", frame.getString("id"))
        val notification = Notification.Builder(this, Push.DEFAULT_CHANNEL)
            .setSmallIcon(R.drawable.ic_notification)
            .setContentTitle(frame.optString("title"))
            .setContentText(frame.optString("text"))
            .setAutoCancel(true)
            .build()
        manager.notify(tag, 0, notification)
    }

    override fun onDestroy() {
        socket?.close(1000, "service stopped")
        super.onDestroy()
    }

    override fun onBind(intent: Intent?): IBinder? = null

    private fun fetchSocketClientToken(): String = TODO("request a short-lived socket client token from your backend")
}
```

See [Not tested with a real device](../../providers/platforms/#not-tested-with-a-real-device) for the verification status of this Android direct WebSocket example.

## Encryption

When `[<app>.encryption]` is enabled, sous-push sends Android FCM messages as data-only messages so `FirebaseMessagingService.onMessageReceived` runs even when the app is in the background. `data["sous_push"]` is a JSON string carrying `sealed` (RFC 8291 `aes128gcm` in unpadded base64url) and `neutral` (the fallback text to show if decryption fails). See [Payload encryption](../../guides/encryption/).

Generate a P-256 ECDH key pair and a 16-byte random auth secret once, store them securely on the device, and include the 65-byte uncompressed public key (`0x04 || X || Y`, unpadded base64url) and `auth` secret in the `encryption` object when registering the device:

```kotlin
// PushEncryption.kt
package com.example.shop

import android.util.Base64
import org.json.JSONObject
import java.math.BigInteger
import java.nio.charset.StandardCharsets
import java.security.AlgorithmParameters
import java.security.KeyFactory
import java.security.KeyPair
import java.security.KeyPairGenerator
import java.security.PrivateKey
import java.security.SecureRandom
import java.security.interfaces.ECPublicKey
import java.security.spec.ECGenParameterSpec
import java.security.spec.ECParameterSpec
import java.security.spec.ECPoint
import java.security.spec.ECPublicKeySpec
import javax.crypto.Cipher
import javax.crypto.KeyAgreement
import javax.crypto.Mac
import javax.crypto.spec.GCMParameterSpec
import javax.crypto.spec.SecretKeySpec

object PushEncryption {
    private const val HEADER_LEN = 86
    private const val TAG_LEN = 16

    fun generateCredentials(): Pair<KeyPair, ByteArray> {
        val generator = KeyPairGenerator.getInstance("EC")
        generator.initialize(ECGenParameterSpec("secp256r1"))
        val auth = ByteArray(16).also { SecureRandom().nextBytes(it) }
        return generator.generateKeyPair() to auth
    }

    /** Fields for the `"encryption"` object of `PUT /v1/client/devices/{device}`. */
    fun registrationFields(publicKey: ECPublicKey, auth: ByteArray): JSONObject =
        JSONObject()
            .put("p256dh", encodeBase64Url(uncompressedPoint(publicKey)))
            .put("auth", encodeBase64Url(auth))

    /** Decrypts a base64url RFC 8291 (`aes128gcm`, single record) `sous_push.sealed` envelope. */
    fun unseal(
        encoded: String,
        privateKey: PrivateKey,
        devicePublicKey: ECPublicKey,
        auth: ByteArray,
    ): JSONObject? = runCatching {
        val raw = Base64.decode(encoded, Base64.URL_SAFE or Base64.NO_WRAP or Base64.NO_PADDING)
        if (raw.size <= HEADER_LEN + TAG_LEN || raw[20].toInt() != 65) return null

        val salt = raw.copyOfRange(0, 16)
        val serverPubBytes = raw.copyOfRange(21, 86)
        val ciphertextWithTag = raw.copyOfRange(HEADER_LEN, raw.size)

        val serverPubKey = decodeUncompressedPoint(serverPubBytes)
        val shared = KeyAgreement.getInstance("ECDH").run {
            init(privateKey)
            doPhase(serverPubKey, true)
            generateSecret()
        }

        val devicePubBytes = uncompressedPoint(devicePublicKey)
        val prkKey = hmacSha256(auth, shared)
        val keyInfo = "WebPush: info\u0000".toByteArray(StandardCharsets.UTF_8) +
            devicePubBytes + serverPubBytes + byteArrayOf(0x01)
        val ikm = hmacSha256(prkKey, keyInfo)
        val prk = hmacSha256(salt, ikm)
        val cek = hmacSha256(prk, "Content-Encoding: aes128gcm\u0000\u0001".toByteArray(StandardCharsets.UTF_8))
            .copyOfRange(0, 16)
        val nonce = hmacSha256(prk, "Content-Encoding: nonce\u0000\u0001".toByteArray(StandardCharsets.UTF_8))
            .copyOfRange(0, 12)

        val cipher = Cipher.getInstance("AES/GCM/NoPadding")
        cipher.init(Cipher.DECRYPT_MODE, SecretKeySpec(cek, "AES"), GCMParameterSpec(128, nonce))
        val plain = cipher.doFinal(ciphertextWithTag)

        var end = plain.size
        while (end > 0 && plain[end - 1].toInt() == 0) end--
        if (end == 0 || plain[end - 1].toInt() != 0x02) return null

        JSONObject(String(plain, 0, end - 1, StandardCharsets.UTF_8))
    }.getOrNull()

    private fun hmacSha256(key: ByteArray, data: ByteArray): ByteArray =
        Mac.getInstance("HmacSHA256").run {
            init(SecretKeySpec(key, "HmacSHA256"))
            doFinal(data)
        }

    private fun uncompressedPoint(key: ECPublicKey): ByteArray {
        val x = fixedWidth32(key.w.affineX)
        val y = fixedWidth32(key.w.affineY)
        return byteArrayOf(0x04) + x + y
    }

    private fun fixedWidth32(value: BigInteger): ByteArray {
        val raw = value.toByteArray()
        return when {
            raw.size == 32 -> raw
            raw.size > 32 -> raw.copyOfRange(raw.size - 32, raw.size)
            else -> ByteArray(32 - raw.size) + raw
        }
    }

    private fun decodeUncompressedPoint(bytes: ByteArray): ECPublicKey {
        require(bytes.size == 65 && bytes[0].toInt() == 0x04)
        val x = BigInteger(1, bytes.copyOfRange(1, 33))
        val y = BigInteger(1, bytes.copyOfRange(33, 65))
        val params = AlgorithmParameters.getInstance("EC").apply {
            init(ECGenParameterSpec("secp256r1"))
        }.getParameterSpec(ECParameterSpec::class.java)
        return KeyFactory.getInstance("EC").generatePublic(ECPublicKeySpec(ECPoint(x, y), params)) as ECPublicKey
    }

    private fun encodeBase64Url(bytes: ByteArray): String =
        Base64.encodeToString(bytes, Base64.URL_SAFE or Base64.NO_WRAP or Base64.NO_PADDING)
}
```

In `FirebaseMessagingService.onMessageReceived`, decrypt `sous_push.sealed` when present and fall back to `sous_push.neutral` if decryption fails:

```kotlin
val sous = message.data["sous_push"]?.let(::JSONObject)
val sealed = sous?.optString("sealed").orEmpty()
if (sealed.isNotEmpty()) {
    val plain = PushEncryption.unseal(sealed, privateKey, publicKey, authSecret)
    val title = plain?.optString("title").orEmpty()
    val body = plain?.optString("text")?.takeIf { it.isNotEmpty() }
        ?: sous?.optString("neutral", "New message").orEmpty()
    val tag = sous?.optString("replace_id", sous.optString("id")).orEmpty()
    showLocalNotification(tag = tag, title = title, body = body)
    return
}
```
