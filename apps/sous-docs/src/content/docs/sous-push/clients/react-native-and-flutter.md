---
title: React Native and Flutter apps
description: Use the native code for iOS and Android from an app in React Native or Flutter.
order: 4
---

sous-push has no package for React Native or Flutter. Both have native projects inside, in the folders `ios` and `android`, and the code for [iOS](../ios-and-macos/) and [Android](../android/) runs there. JavaScript or Dart only tells it when to start and gets the link of a message that the user opened.

## What changes in the native code

Set up the native projects as those two pages describe: the capability in Xcode, and the permissions, the service and the settings of Firebase in the manifest. Then add `Push.swift`, `Push.kt` and `PushService.kt`, with one change: only JavaScript or Dart knows the session of the user, so it asks your backend for the [client token](../../guides/devices/) and passes it on with each call.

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

These functions are then all that JavaScript or Dart needs:

| Call it | iOS | Android |
| --- | --- | --- |
| from a button that says what the messages are about | `await Push.turnOn()` | `Push.turnOn(activity)` |
| at each start of the app and each time a user signs in | `await Push.start()` | `Push.start(context)` |
| before a user signs out | `await Push.signOut()` | `Push.signOut(context)`, not on the main thread |

## Flutter

Flutter calls native code through a [method channel](https://docs.flutter.dev/platform-integration/platform-channels). This is the Dart side, where `clientToken()` is yours:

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

/// Call it once, at the start of the app. A message that started the app waits for it.
void onPushOpened(void Function(Uri link) show) {
  _channel.setMethodCallHandler((call) async {
    if (call.method == 'opened') show(Uri.parse(call.arguments as String));
  });
}
```

On iOS, the app delegate connects the channel to `Push`. This is the form for Flutter 3.41 and later:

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
        return super.application(application, didFinishLaunchingWithOptions: options)
    }

    func didInitializeImplicitFlutterEngine(_ engineBridge: FlutterImplicitEngineBridge) {
        GeneratedPluginRegistrant.register(with: engineBridge.pluginRegistry)
        let messenger = engineBridge.applicationRegistrar.messenger()
        let channel = FlutterMethodChannel(name: "shop.example/push", binaryMessenger: messenger)
        channel.setMethodCallHandler { call, result in
            Task { @MainActor in
                Push.token = call.arguments as? String ?? ""
                do {
                    switch call.method {
                    case "turnOn": try await Push.turnOn()
                    case "start": await Push.start()
                    case "signOut": try await Push.signOut()
                    default: return result(FlutterMethodNotImplemented)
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
        let message = content["sous_push"] as? [String: Any]
        link = message?["link"] as? String
        completionHandler()
    }
}
```

On Android, the main activity does the same:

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
            Push.token = call.arguments as? String ?: ""
            when (call.method) {
                "turnOn" -> Push.turnOn(this)
                "start" -> Push.start(this)
                "signOut" -> return@setMethodCallHandler signOut(result)
                else -> return@setMethodCallHandler result.notImplemented()
            }
            result.success(null)
        }
        this.channel = channel
    }

    private fun signOut(result: MethodChannel.Result) {
        thread {
            val problem = try {
                Push.signOut(this)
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

A tap can start the app before Dart listens. Nothing is lost then: Flutter [keeps the last message of a channel](https://api.flutter.dev/flutter/dart-ui/ChannelBuffers-class.html) until `onPushOpened` is called.

## React Native

React Native calls native code through a [native module](https://reactnative.dev/docs/turbo-native-modules-introduction). Its guide shows the files that each platform needs around it, which follow the version of React Native. This is the description of the module, and `codegenConfig` in `package.json` must name its folder:

```ts
// NativePush.ts
import type { CodegenTypes, TurboModule } from 'react-native'
import { TurboModuleRegistry } from 'react-native'

export interface Spec extends TurboModule {
  turnOn(token: string): Promise<void>
  start(token: string): Promise<void>
  signOut(token: string): Promise<void>
  takeLink(): string | null
  readonly onOpened: CodegenTypes.EventEmitter<string>
}

export default TurboModuleRegistry.getEnforcing<Spec>('NativePush')
```

- `turnOn`, `start` and `signOut` save the token in `Push.token` and call the function of the same name from the table above.
- Your `AppDelegate` gets the methods of the delegate on the iOS page, and your `MainActivity` those of the activity on the Android page. Leave out the call of `Push.start()` when the app starts: there is no token yet.
- `show()` in both saves the link and [sends the event](https://reactnative.dev/docs/the-new-architecture/native-modules-custom-events) `onOpened`. `takeLink()` returns the saved link once. JavaScript needs both, since a tap can start the app before JavaScript listens.

The rest of the app then uses these functions:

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
