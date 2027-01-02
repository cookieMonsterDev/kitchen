---
title: React Native and Flutter apps
description: Use the native code for iOS and Android from an app in React Native or Flutter.
order: 4
---

sous-push has no package for React Native or Flutter. Both have native projects inside, in the folders `ios` and `android`, and the code for [iOS](../ios-and-macos/) and [Android](../android/) runs there. JavaScript or Dart only triggers registration, read reporting and Live Activity channel joins, and receives opened notification links.

## What runs natively vs in JavaScript or Dart

Set up the native projects as the [iOS](../ios-and-macos/) and [Android](../android/) pages describe: Push Notifications (and Background Modes / Notification Service Extension / Live Activities as needed) in Xcode, and the permissions, `PushService` and Firebase settings in Android's manifest. Add `Push.swift`, `Push.kt`, `PushService.kt`, plus whichever optional files you use (`Tracking`, `Reading`, `PushEncryption`, `LiveActivities`).

| Capability | Native side (iOS and Android) | JavaScript or Dart |
| --- | --- | --- |
| Registration | `Push.swift` and `Push.kt` register and remove the device | Passes the backend's [client token](../../guides/devices/) into `turnOn`, `start`, `signOut` |
| Tracking | `Tracking.report` runs automatically in `AppDelegate` / `NotificationService` (iOS) and `PushService` / `MainActivity` (Android) | Nothing to call |
| Clear everywhere | `Reading.clear` runs natively on incoming pushes and silent updates; `Reading.report` posts to `/v1/client/read` | Calls `reportRead` when the user opens a screen or chat |
| RFC 8291 encryption | `PushEncryption` keeps the P-256 private key and `auth` secret natively, sends `encryption` fields in `Push.register`, and decrypts in `EncryptedNotificationService` (iOS) or `PushService.onMessageReceived` (Android) | Never touches keys or ciphertext |
| Live Activities (iOS) | `LiveActivities.startObserving()` runs at launch in `AppDelegate` and syncs start and update tokens | Optionally calls `joinActivityChannel` on iOS 18+ (no-op on Android) |

Only JavaScript or Dart knows the session of the user, so replace `clientToken()` in `Push.swift` and `Push.kt` to read the token passed across the bridge:

In `Push.swift`, replace `clientToken()` with this:

```swift
    static var token = ""

    static func clientToken() async throws -> String { token }
```

In `Push.kt`, replace it with this:

```kotlin
    @Volatile
    var token = ""

    private fun clientToken() = token
```

If `[<app>.encryption]` is enabled, generate and persist the device credentials once in `Push.swift` / `Push.kt` using `PushEncryption.generateCredentials()` (in an App Group Keychain on iOS so the Notification Service Extension can read them) and include `PushEncryption.registrationFields(...)` under `"encryption"` inside `Push.register`.

## Flutter

Flutter calls native code through a [method channel](https://docs.flutter.dev/platform-integration/platform-channels). This is the Dart side, where `clientToken()` asks your backend for a token with `"devices"` (and `"read"` if you use `reportRead`) in `can`:

```dart
// push.dart
import 'package:flutter/services.dart';

const _channel = MethodChannel('shop.example/push');

/// Asks your backend for a client token of the user who is signed in.
Future<String> clientToken() async => throw UnimplementedError();

/// Asks the user for the permission.
Future<void> turnOnPush() async =>
    _channel.invokeMethod<void>('turnOn', await clientToken());

/// Call it at each start of the app and each time a user signs in.
Future<void> startPush() async =>
    _channel.invokeMethod<void>('start', await clientToken());

/// Call it before a user signs out.
Future<void> signOutPush() async =>
    _channel.invokeMethod<void>('signOut', await clientToken());

/// Tells sous-push what the user read here (`{'replace_key': 'chat-12'}` or `{'messages': [id]}`).
Future<void> reportRead(Map<String, Object> what) async =>
    _channel.invokeMethod<void>('reportRead', {
      'token': await clientToken(),
      'what': what,
    });

/// Starts a Live Activity subscribed to an Apple broadcast channel on iOS 18+ (no-op on Android).
Future<void> joinActivityChannel(String channelId, String orderId) async =>
    _channel.invokeMethod<void>('joinActivityChannel', {
      'channelId': channelId,
      'orderId': orderId,
    });

/// Call it once, at the start of the app. A message that started the app waits for it.
void onPushOpened(void Function(Uri link) show) {
  _channel.setMethodCallHandler((call) async {
    if (call.method == 'opened') show(Uri.parse(call.arguments as String));
  });
}
```

On iOS, the app delegate connects the channel to `Push`, `Reading`, `Tracking` and `LiveActivities`. This is the form for Flutter 3.41 and later:

```swift
// AppDelegate.swift
import Flutter
import UIKit
import UserNotifications

@main
@objc class AppDelegate: FlutterAppDelegate, FlutterImplicitEngineDelegate {
    private var channel: FlutterMethodChannel? { didSet { passLinkOn() } }
    private var link: String? { didSet { passLinkOn() } }

    /// A tap can start the app before Flutter has started.
    private func passLinkOn() {
        guard let channel, let link else { return }
        channel.invokeMethod("opened", arguments: link)
        self.link = nil
    }

    override func application(
        _ application: UIApplication,
        didFinishLaunchingWithOptions options: [UIApplication.LaunchOptionsKey: Any]?
    ) -> Bool {
        UNUserNotificationCenter.current().delegate = self
        LiveActivities.startObserving()
        return super.application(application, didFinishLaunchingWithOptions: options)
    }

    func didInitializeImplicitFlutterEngine(_ engineBridge: FlutterImplicitEngineBridge) {
        GeneratedPluginRegistrant.register(with: engineBridge.pluginRegistry)
        let messenger = engineBridge.applicationRegistrar.messenger()
        let channel = FlutterMethodChannel(name: "shop.example/push", binaryMessenger: messenger)
        channel.setMethodCallHandler { call, result in
            Task { @MainActor in
                do {
                    switch call.method {
                    case "turnOn":
                        Push.token = call.arguments as? String ?? ""
                        try await Push.turnOn()
                    case "start":
                        Push.token = call.arguments as? String ?? ""
                        await Push.start()
                    case "signOut":
                        Push.token = call.arguments as? String ?? ""
                        try await Push.signOut()
                    case "reportRead":
                        guard let args = call.arguments as? [String: Any],
                              let token = args["token"] as? String,
                              let what = args["what"] as? [String: Any]
                        else {
                            return result(FlutterError(code: "args", message: "missing token or what", details: nil))
                        }
                        let payload = ReadPayload(
                            messages: what["messages"] as? [String],
                            replace_key: what["replace_key"] as? String,
                            group: what["group"] as? String
                        )
                        try await Reading.report(payload, clientToken: token)
                    case "joinActivityChannel":
                        if #available(iOS 18.0, *),
                           let args = call.arguments as? [String: String],
                           let channelID = args["channelId"],
                           let orderId = args["orderId"]
                        {
                            try LiveActivities.joinChannel(channelID, orderId: orderId)
                        }
                    default:
                        return result(FlutterMethodNotImplemented)
                    }
                    result(nil)
                } catch {
                    result(FlutterError(code: "push", message: "\(error)", details: nil))
                }
            }
        }
        self.channel = channel
    }

    override func application(
        _ application: UIApplication,
        didRegisterForRemoteNotificationsWithDeviceToken deviceToken: Data
    ) {
        Task {
            do {
                try await Push.register(deviceToken)
            } catch {
                print("Not registered, the next start tries again: \(error)")
            }
        }
    }

    override func application(
        _ application: UIApplication,
        didReceiveRemoteNotification userInfo: [AnyHashable: Any],
        fetchCompletionHandler completionHandler: @escaping (UIBackgroundFetchResult) -> Void
    ) {
        Reading.clear(from: userInfo)
        completionHandler(.noData)
    }

    override func userNotificationCenter(
        _ center: UNUserNotificationCenter,
        willPresent notification: UNNotification,
        withCompletionHandler completionHandler: @escaping (UNNotificationPresentationOptions) -> Void
    ) {
        completionHandler([.banner, .list, .sound])
    }

    override func userNotificationCenter(
        _ center: UNUserNotificationCenter,
        didReceive response: UNNotificationResponse,
        withCompletionHandler completionHandler: @escaping () -> Void
    ) {
        let content = response.notification.request.content.userInfo
        Task { await Tracking.report("opened", from: content) }
        let message = content["sous_push"] as? [String: Any]
        link = message?["link"] as? String
        completionHandler()
    }
}

private struct ReadPayload: Encodable, Sendable {
    let messages: [String]?
    let replace_key: String?
    let group: String?
}
```

On Android, the main activity does the same, calling `Push`, `Reading` and `Tracking` off the main thread where they use the network:

```kotlin
// MainActivity.kt
package com.example.shop

import android.content.Intent
import android.os.Bundle
import io.flutter.embedding.android.FlutterActivity
import io.flutter.embedding.engine.FlutterEngine
import io.flutter.plugin.common.MethodChannel
import java.io.IOException
import kotlin.concurrent.thread
import org.json.JSONException
import org.json.JSONObject

class MainActivity : FlutterActivity() {
    private var channel: MethodChannel? = null

    override fun configureFlutterEngine(flutterEngine: FlutterEngine) {
        super.configureFlutterEngine(flutterEngine)
        val messenger = flutterEngine.dartExecutor.binaryMessenger
        val channel = MethodChannel(messenger, "shop.example/push")
        channel.setMethodCallHandler { call, result ->
            when (call.method) {
                "turnOn" -> {
                    Push.token = call.arguments as? String ?: ""
                    Push.turnOn(this)
                    result.success(null)
                }
                "start" -> {
                    Push.token = call.arguments as? String ?: ""
                    Push.start(this)
                    result.success(null)
                }
                "signOut" -> {
                    Push.token = call.arguments as? String ?: ""
                    runBackground(result) { Push.signOut(this) }
                }
                "reportRead" -> {
                    val args = call.arguments as? Map<*, *>
                    val token = args?.get("token") as? String ?: ""
                    val what = (args?.get("what") as? Map<*, *>)?.let(::JSONObject) ?: JSONObject()
                    runBackground(result) { Reading.report(what, token) }
                }
                "joinActivityChannel" -> result.success(null) // Live Activities are iOS-only.
                else -> result.notImplemented()
            }
        }
        this.channel = channel
    }

    private fun runBackground(result: MethodChannel.Result, work: () -> Unit) {
        thread {
            val problem = try {
                work()
                null
            } catch (error: IOException) {
                error.message
            }
            runOnUiThread {
                if (problem == null) result.success(null) else result.error("push", problem, null)
            }
        }
    }

    override fun onCreate(state: Bundle?) {
        super.onCreate(state)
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
        thread { Tracking.report("opened", message) }
        val link = try {
            JSONObject(message).optString("link")
        } catch (_: JSONException) {
            return
        }
        if (link.isNotEmpty()) {
            channel?.invokeMethod("opened", link)
        }
    }
}
```

A tap can start the app before Dart listens. Nothing is lost then: Flutter [keeps the last message of a channel](https://api.flutter.dev/flutter/dart-ui/ChannelBuffers-class.html) until `onPushOpened` is called. For RFC 8291 encryption and delivered tracking in the background, add `EncryptedNotificationService.swift` (or `NotificationService.swift`) to your Xcode extension target and `PushService.kt` (with `PushEncryption.unseal`, `Reading.clear`, and `Tracking.report("delivered", ...)`) to `android/`.

## React Native

React Native calls native code through a [Turbo Native Module](https://reactnative.dev/docs/turbo-native-modules-introduction). Put this specification in `specs/NativePush.ts` and point `codegenConfig` in `package.json` at `specs`:

```ts
// NativePush.ts
import type { CodegenTypes, TurboModule } from 'react-native'
import { TurboModuleRegistry } from 'react-native'

export interface Spec extends TurboModule {
  turnOn(token: string): Promise<void>
  start(token: string): Promise<void>
  signOut(token: string): Promise<void>
  reportRead(token: string, whatJson: string): Promise<void>
  joinActivityChannel(channelId: string, orderId: string): Promise<void>
  takeLink(): string | null
  readonly onOpened: CodegenTypes.EventEmitter<string>
}

export default TurboModuleRegistry.getEnforcing<Spec>('NativePush')
```

### iOS native module

Implement the logic in Swift (`NativePushBridge.swift`) and call it from your generated `NativePush.mm` TurboModule wrapper (forwarding `emitOnOpened` from `onLink`). Keep the `UNUserNotificationCenterDelegate`, `didRegisterForRemoteNotificationsWithDeviceToken`, `didReceiveRemoteNotification` (`Reading.clear`), and `LiveActivities.startObserving()` in your `AppDelegate`, calling `NativePushBridge.recordOpened(userInfo)` on notification taps:

```swift
// NativePushBridge.swift
import Foundation

@MainActor
@objc final class NativePushBridge: NSObject {
    @objc static let shared = NativePushBridge()
    @objc var onLink: ((String) -> Void)?
    private var pendingLink: String?

    @objc func recordOpened(_ userInfo: [AnyHashable: Any]) {
        Task { await Tracking.report("opened", from: userInfo) }
        guard let message = userInfo["sous_push"] as? [String: Any],
              let link = message["link"] as? String
        else { return }
        pendingLink = link
        onLink?(link)
    }

    @objc func takeLink() -> String? {
        defer { pendingLink = nil }
        return pendingLink
    }

    @objc func turnOn(
        _ token: String,
        resolve: @escaping @Sendable () -> Void,
        reject: @escaping @Sendable (String) -> Void
    ) {
        Task {
            Push.token = token
            do { try await Push.turnOn(); resolve() } catch { reject("\(error)") }
        }
    }

    @objc func start(_ token: String, resolve: @escaping @Sendable () -> Void) {
        Task {
            Push.token = token
            await Push.start()
            resolve()
        }
    }

    @objc func signOut(
        _ token: String,
        resolve: @escaping @Sendable () -> Void,
        reject: @escaping @Sendable (String) -> Void
    ) {
        Task {
            Push.token = token
            do { try await Push.signOut(); resolve() } catch { reject("\(error)") }
        }
    }

    @objc func reportRead(
        _ token: String,
        whatJson: String,
        resolve: @escaping @Sendable () -> Void,
        reject: @escaping @Sendable (String) -> Void
    ) {
        Task {
            do {
                let data = Data(whatJson.utf8)
                let what = try JSONDecoder().decode(ReadPayload.self, from: data)
                try await Reading.report(what, clientToken: token)
                resolve()
            } catch {
                reject("\(error)")
            }
        }
    }

    private struct ReadPayload: Codable, Sendable {
        let messages: [String]?
        let replace_key: String?
        let group: String?
    }

    @objc func joinActivityChannel(
        _ channelID: String,
        orderId: String,
        resolve: @escaping @Sendable () -> Void,
        reject: @escaping @Sendable (String) -> Void
    ) {
        if #available(iOS 18.0, *) {
            do {
                try LiveActivities.joinChannel(channelID, orderId: orderId)
            } catch {
                return reject("\(error)")
            }
        }
        resolve()
    }
}
```

### Android native module

On Android, extend the codegen-generated `NativePushSpec` and register the module in your `ReactPackage`. In `MainActivity.onCreate` and `onNewIntent`, call `NativePushModule.handleIntent(intent)` (leave out `Push.start(this)` on app launch because JavaScript passes the token after sign-in):

```kotlin
// NativePushModule.kt
package com.example.shop

import android.content.Intent
import com.facebook.react.bridge.Promise
import com.facebook.react.bridge.ReactApplicationContext
import java.io.IOException
import kotlin.concurrent.thread
import org.json.JSONException
import org.json.JSONObject

class NativePushModule(
    reactContext: ReactApplicationContext,
) : NativePushSpec(reactContext) {
    init {
        active = this
    }

    override fun turnOn(token: String, promise: Promise) {
        Push.token = token
        val activity = reactApplicationContext.currentActivity
        if (activity != null) {
            Push.turnOn(activity)
        } else {
            Push.start(reactApplicationContext)
        }
        promise.resolve(null)
    }

    override fun start(token: String, promise: Promise) {
        Push.token = token
        Push.start(reactApplicationContext)
        promise.resolve(null)
    }

    override fun signOut(token: String, promise: Promise) {
        Push.token = token
        runBackground(promise) { Push.signOut(reactApplicationContext) }
    }

    override fun reportRead(token: String, whatJson: String, promise: Promise) {
        runBackground(promise) { Reading.report(JSONObject(whatJson), token) }
    }

    override fun joinActivityChannel(channelId: String, orderId: String, promise: Promise) {
        promise.resolve(null) // Live Activities are iOS-only.
    }

    override fun takeLink(): String? = synchronized(lock) {
        val link = pendingLink
        pendingLink = null
        link
    }

    private fun runBackground(promise: Promise, work: () -> Unit) {
        thread {
            try {
                work()
                promise.resolve(null)
            } catch (error: Exception) {
                promise.reject("push", error.message ?: IOException().message, error)
            }
        }
    }

    companion object {
        private val lock = Any()
        @Volatile private var active: NativePushModule? = null
        private var pendingLink: String? = null

        fun handleIntent(intent: Intent?) {
            val message = intent?.getStringExtra("sous_push") ?: return
            thread { Tracking.report("opened", message) }
            val link = try {
                JSONObject(message).optString("link")
            } catch (_: JSONException) {
                return
            }
            if (link.isEmpty()) return
            synchronized(lock) { pendingLink = link }
            active?.emitOnOpened(link)
        }
    }
}
```

### JavaScript and TypeScript usage

The rest of your React Native app calls these helpers:

```ts
// push.ts
import NativePush from './NativePush'

/** Asks your backend for a client token of the user who is signed in. */
async function clientToken(): Promise<string> {
  const response = await fetch('https://shop.example/push-token')
  if (!response.ok) throw new Error(`no client token: ${response.status}`)
  return response.text()
}

/** Asks the user for the permission. */
export async function turnOnPush() {
  await NativePush.turnOn(await clientToken())
}

/** Call it at each start of the app and each time a user signs in. */
export async function startPush() {
  await NativePush.start(await clientToken())
}

/** Call it before a user signs out. */
export async function signOutPush() {
  await NativePush.signOut(await clientToken())
}

/** Tells sous-push what the user read here (`{ replace_key: 'chat-12' }`, `{ group: 'chat-12' }`, or `{ messages: [id] }`). */
export async function reportRead(
  what: { replace_key: string } | { group: string } | { messages: string[] },
) {
  await NativePush.reportRead(await clientToken(), JSON.stringify(what))
}

/** Starts a Live Activity subscribed to an Apple broadcast channel on iOS 18+ (no-op on Android). */
export async function joinActivityChannel(channelId: string, orderId: string) {
  await NativePush.joinActivityChannel(channelId, orderId)
}

/** Call it once, at the start of the app. */
export function onPushOpened(show: (link: string) => void) {
  const subscription = NativePush.onOpened((link) => {
    NativePush.takeLink()
    show(link)
  })
  const link = NativePush.takeLink()
  if (link) show(link)
  return subscription
}
```

With Expo, native code of your own needs a development build, since Expo Go has no place for it. If `npx expo prebuild` makes the native folders, it also overwrites changes in them, so they belong in [a config plugin or a local module](https://docs.expo.dev/workflow/customizing/).

## When something does not work

Look first at the native side, in the log of Xcode or Android Studio, where the app writes why a registration failed. The problems are those of [iOS](../ios-and-macos/#when-nothing-arrives) and [Android](../android/#when-nothing-arrives).
