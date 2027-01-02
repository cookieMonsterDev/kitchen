---
title: iOS and macOS apps
description: Register an iPhone, iPad or Mac with sous-push, and show and open its messages, with Swift and no library.
order: 1
---

An app for iOS, iPadOS or macOS asks Apple for its address, a device token, and gives it to sous-push. After that, Apple shows the messages, also while the app is closed. The code on this page needs iOS 17 or macOS 14, and no library.

Before you start, [set up Apple's side](../../providers/apns/) and add `client_secrets` or `client_public_keys` to the app in sous-push.

## Prepare the project

In Xcode, open the target of the app, then **Signing & Capabilities**, and add **Push Notifications** ([Apple](https://developer.apple.com/documentation/usernotifications/registering-your-app-with-apns)). To let urgent messages through a Focus, add **Time Sensitive Notifications** too. Nothing else is needed for messages that are shown. Only for silent updates, such as those that [clear what was read](#clear-what-was-read), an iOS app also needs **Background Modes** with **Remote notifications**.

A Mac app does not have to come from the App Store. An app that is signed with a Developer ID gets messages in the same way.

## Talk to sous-push

This file does all the work. Two parts are yours: `server` is the public address of your sous-push, and `clientToken()` asks your backend for a [client token](../../guides/devices/) of the user who is signed in.

```swift
// Push.swift
import Foundation
import UserNotifications
#if os(macOS)
import AppKit
#else
import UIKit
#endif

@MainActor
enum Push {
    static let server = URL(string: "https://push.example.com/v1/client/devices")!

    /// Your backend knows who is signed in, and answers with a client token for this user.
    static func clientToken() async throws -> String {
        let url = URL(string: "https://shop.example/push-token")!
        return String(decoding: try await load(URLRequest(url: url)), as: UTF8.self)
    }

    /// Asks the user for the permission. Call it from a button that says what the messages are about.
    static func turnOn() async throws {
        let center = UNUserNotificationCenter.current()
        if try await center.requestAuthorization(options: [.alert, .sound]) {
            application.registerForRemoteNotifications()
        }
    }

    /// Call it at each start of the app and each time a user signs in.
    static func start() async {
        let settings = await UNUserNotificationCenter.current().notificationSettings()
        if settings.authorizationStatus == .authorized {
            application.registerForRemoteNotifications()
        }
    }

    /// Apple answers `registerForRemoteNotifications()` with this device token.
    static func register(_ deviceToken: Data) async throws {
        let token = deviceToken.map { String(format: "%02x", $0) }.joined()
        var registration: [String: Any] = [
            "platform": platform,
            "address": ["apns": ["token": token, "environment": environment]],
            "time_zone": TimeZone.current.identifier,
        ]
        registration["language"] = Locale.preferredLanguages.first
        registration["app_version"] = Bundle.main.infoDictionary?["CFBundleShortVersionString"]
        try await send("PUT", JSONSerialization.data(withJSONObject: registration))
    }

    /// Call it when the user signs out, while the session with your backend still works.
    static func signOut() async throws {
        application.unregisterForRemoteNotifications()
        try await send("DELETE")
    }

    private static func send(_ method: String, _ body: Data? = nil) async throws {
        var request = URLRequest(url: server.appending(path: try deviceID()))
        request.httpMethod = method
        request.httpBody = body
        request.setValue("application/json", forHTTPHeaderField: "Content-Type")
        request.setValue("Bearer \(try await clientToken())", forHTTPHeaderField: "Authorization")
        _ = try await load(request)
    }

    private static func load(_ request: URLRequest) async throws -> Data {
        let (answer, response) = try await URLSession.shared.data(for: request)
        guard let status = (response as? HTTPURLResponse)?.statusCode, 200..<300 ~= status else {
            throw Failure(answer: String(decoding: answer, as: UTF8.self))
        }
        return answer
    }

    struct Failure: Error {
        let answer: String
    }

    #if DEBUG
    private static let environment = "sandbox"
    #else
    private static let environment = "production"
    #endif

    #if os(macOS)
    private static let platform = "macos"
    private static var application: NSApplication { .shared }

    private static func deviceID() throws -> String {
        let id = UserDefaults.standard.string(forKey: "push-device") ?? UUID().uuidString
        UserDefaults.standard.set(id, forKey: "push-device")
        return id
    }
    #else
    private static let platform = "ios"
    private static var application: UIApplication { .shared }

    private static func deviceID() throws -> String {
        guard let id = UIDevice.current.identifierForVendor else {
            throw Failure(answer: "the phone was not unlocked since it started")
        }
        return id.uuidString
    }
    #endif
}
```

- **The system asks only once.** After a no, `turnOn()` does nothing, and only the user can change it, in the settings of the device. So ask when the user knows what for.
- **The device ID stays the same, the token may not.** Apple gives a new token after a restore, for example, and says not to save it. With one device ID, a new token replaces the old one, and the user does not have the same phone twice.
- **A device ID must not move to another device.** With the same ID on two devices of a user, only the one that started last gets messages. On iOS, [`identifierForVendor`](https://developer.apple.com/documentation/uikit/uidevice/identifierforvendor) differs on each device. On macOS, the example saves an ID in the settings of the app, which Migration Assistant copies to a new Mac.
- **`environment` follows the signature of the app, not the build.** Apple has [two environments](../../providers/apns/#sandbox-and-production) with different tokens. `#if DEBUG` is right as long as you run debug builds from Xcode and give away release builds, with TestFlight or in any other way.

## Connect it to the app

The delegate registers at each start, passes the token on, and handles the messages. It must be set before the app has finished its start, or the tap that started the app is lost.

```swift
// ShopApp.swift
import SwiftUI
import UserNotifications

@main
struct ShopApp: App {
    #if os(macOS)
    @NSApplicationDelegateAdaptor private var delegate: AppDelegate
    #else
    @UIApplicationDelegateAdaptor private var delegate: AppDelegate
    #endif

    var body: some Scene {
        WindowGroup {
            Button("Tell me when my order is on its way") {
                Task { try? await Push.turnOn() }
            }
        }
    }
}

final class AppDelegate: NSObject, UNUserNotificationCenterDelegate {
    func start() {
        UNUserNotificationCenter.current().delegate = self
        Task { await Push.start() }
    }

    func register(_ deviceToken: Data) {
        Task {
            do {
                try await Push.register(deviceToken)
            } catch {
                print("Not registered, the next start tries again: \(error)")
            }
        }
    }

    /// A message came while the app is open. Without this method, nothing is shown.
    func userNotificationCenter(
        _ center: UNUserNotificationCenter,
        willPresent notification: UNNotification,
        withCompletionHandler completionHandler: @escaping (UNNotificationPresentationOptions) -> Void
    ) {
        completionHandler([.banner, .list, .sound])
    }

    /// The user opened a message.
    func userNotificationCenter(
        _ center: UNUserNotificationCenter,
        didReceive response: UNNotificationResponse,
        withCompletionHandler completionHandler: @escaping () -> Void
    ) {
        let content = response.notification.request.content.userInfo
        let message = content["sous_push"] as? [String: Any]
        if let link = message?["link"] as? String, let url = URL(string: link) {
            show(url)
        }
        completionHandler()
    }

    func show(_ url: URL) {
        // Go to the screen of your app that belongs to this link.
    }
}

#if os(macOS)
extension AppDelegate: NSApplicationDelegate {
    func applicationWillFinishLaunching(_ notification: Notification) {
        start()
    }

    func application(
        _ application: NSApplication,
        didRegisterForRemoteNotificationsWithDeviceToken deviceToken: Data
    ) {
        register(deviceToken)
    }

    func application(
        _ application: NSApplication,
        didFailToRegisterForRemoteNotificationsWithError error: Error
    ) {
        print("Apple gave no device token: \(error)")
    }
}
#else
extension AppDelegate: UIApplicationDelegate {
    func application(
        _ application: UIApplication,
        didFinishLaunchingWithOptions options: [UIApplication.LaunchOptionsKey: Any]? = nil
    ) -> Bool {
        start()
        return true
    }

    func application(
        _ application: UIApplication,
        didRegisterForRemoteNotificationsWithDeviceToken deviceToken: Data
    ) {
        register(deviceToken)
    }

    func application(
        _ application: UIApplication,
        didFailToRegisterForRemoteNotificationsWithError error: Error
    ) {
        print("Apple gave no device token: \(error)")
    }
}
#endif
```

The `data` of a message is in `userInfo` too, beside `sous_push`: with `"data": { "order": "1042" }`, it is `content["order"]`.

## Sign in and sign out

- **At each start**, the app registers again. This brings back a device that sous-push has [removed](../../guides/devices/), and keeps the language, the time zone and the version up to date. If nobody is signed in, your backend gives no client token, and nothing is registered.
- **After a user signs in**, call `Push.start()`. If another user was signed in on this phone before, sous-push takes it away from that user.
- **Before a user signs out**, call `try? await Push.signOut()`, and then end the session. If the phone is offline at this moment, sous-push keeps the device, but [`unregisterForRemoteNotifications()`](https://developer.apple.com/documentation/uikit/uiapplication/unregisterforremotenotifications()) has already told the system to stop.

## When nothing arrives

- **The app gets no device token.** The printed error says why. Most often the capability is missing, or the device has no network.
- **The registration fails.** The printed answer of sous-push says what is wrong, such as an expired client token.
- **sous-push says `address_invalid` or `address_of_other_app`.** The `environment` or the `topic` is wrong. See [the problems with Apple](../../providers/apns/#problems).
- **sous-push says that Apple accepted the message.** Accepted means that Apple has it, not that the phone has shown it. Look at the permission and the Focus of the phone. Apple's [Push Notifications Console](https://developer.apple.com/documentation/usernotifications/testing-notifications-using-the-push-notification-console) can send a message to a device token without sous-push.

## Live Activities

To receive remote Live Activity starts (iOS 17.2+) and updates (iOS 16.1+), add **NSSupportsLiveActivities** (`YES`) to `Info.plist`, turn on `[<app>.live_activities]` in sous-push, and forward ActivityKit's start and update tokens using the same `deviceID()` and `clientToken()`.

```swift
// LiveActivities.swift
#if canImport(ActivityKit) && !os(macOS)
import ActivityKit
import Foundation
import UIKit

struct DeliveryAttributes: ActivityAttributes {
    struct ContentState: Codable, Hashable {
        var status: String
        var etaMinutes: Int
    }

    var orderId: String
}

enum LiveActivities {
    static let base = URL(string: "https://push.example.com/v1/client/devices")!

    /// Call once at app launch to upload the push-to-start token and track every started activity.
    static func startObserving() {
        if #available(iOS 17.2, *) {
            Task {
                for await tokenData in Activity<DeliveryAttributes>.pushToStartTokenUpdates {
                    let token = tokenData.map { String(format: "%02x", $0) }.joined()
                    try? await send(
                        "PUT",
                        path: "activity-start-tokens/DeliveryAttributes",
                        body: ["token": token]
                    )
                }
            }
        }
        Task {
            for await activity in Activity<DeliveryAttributes>.activityUpdates {
                observe(activity)
            }
        }
    }

    /// Observe update-token rotations and clean up when the activity ends.
    static func observe(_ activity: Activity<DeliveryAttributes>) {
        let name = "order-\(activity.attributes.orderId)"
        Task {
            for await tokenData in activity.pushTokenUpdates {
                let token = tokenData.map { String(format: "%02x", $0) }.joined()
                try? await send(
                    "PUT",
                    path: "activities/\(name)",
                    body: ["kind": "DeliveryAttributes", "token": token]
                )
            }
        }
        Task {
            for await state in activity.activityStateUpdates where state == .ended || state == .dismissed {
                try? await send("DELETE", path: "activities/\(name)")
                break
            }
        }
    }

    /// Start a Live Activity locally on the device subscribed to an Apple broadcast channel (iOS 18+).
    @available(iOS 18.0, *)
    static func joinChannel(_ channelID: String, orderId: String) throws {
        let attributes = DeliveryAttributes(orderId: orderId)
        let state = DeliveryAttributes.ContentState(status: "preparing", etaMinutes: 15)
        _ = try Activity.request(
            attributes: attributes,
            content: .init(state: state, staleDate: nil),
            pushType: .channel(channelID)
        )
    }

    private static func send(
        _ method: String,
        path: String,
        body: [String: String]? = nil
    ) async throws {
        let deviceID = await MainActor.run {
            UIDevice.current.identifierForVendor?.uuidString ?? ""
        }
        guard !deviceID.isEmpty else { return }
        var request = URLRequest(url: base.appending(path: "\(deviceID)/\(path)"))
        request.httpMethod = method
        request.setValue("Bearer \(try await Push.clientToken())", forHTTPHeaderField: "Authorization")
        if let body {
            request.setValue("application/json", forHTTPHeaderField: "Content-Type")
            request.httpBody = try JSONSerialization.data(withJSONObject: body)
        }
        _ = try await URLSession.shared.data(for: request)
    }
}
#endif
```

Call `LiveActivities.startObserving()` in `AppDelegate.start()`. Do not reuse the device APNs token as a Live Activity token — ActivityKit issues separate tokens for starts and for each running activity.

## Tracking

When `[<app>.tracking]` is enabled in sous-push, each notification carries a signed 48-character token in `userInfo["sous_push"]["token"]`. Report `"opened"` from `userNotificationCenter(_:didReceive:withCompletionHandler:)`, and report `"delivered"` from a Notification Service Extension (which runs for alerts with `mutable-content: 1`, as sous-push sends them when tracking is on). No client token is needed:

```swift
// Tracking.swift
import Foundation

enum Tracking {
    static let endpoint = URL(string: "https://push.example.com/v1/client/track")!

    static func report(_ event: String, from userInfo: [AnyHashable: Any]) async {
        guard
            let sousPush = userInfo["sous_push"] as? [String: Any],
            let token = sousPush["token"] as? String
        else { return }
        var request = URLRequest(url: endpoint)
        request.httpMethod = "POST"
        request.setValue("application/json", forHTTPHeaderField: "Content-Type")
        let body: [String: Any] = [
            "events": [
                [
                    "token": token,
                    "event": event,
                    "at": ISO8601DateFormatter().string(from: Date()),
                ]
            ]
        ]
        request.httpBody = try? JSONSerialization.data(withJSONObject: body)
        _ = try? await URLSession.shared.data(for: request)
    }
}
```

In `AppDelegate.userNotificationCenter(_:didReceive:withCompletionHandler:)`, call `Task { await Tracking.report("opened", from: content) }` before `completionHandler()`. In a Notification Service Extension's `didReceive(_:withContentHandler:)`, report `"delivered"` before calling `contentHandler(content)`. See [Delivery and open tracking](../../guides/tracking/).

## Clear what was read

When `[<app>.clear_everywhere]` is enabled in sous-push, the app can take away notifications that the user has [read on another device](../../guides/reading-and-clearing/). Their identifiers are in `userInfo["sous_push"]["clear"]`. The same file reports what the user reads here, with a client token whose `can` has `"read"`:

```swift
// Reading.swift
import Foundation
import UserNotifications

enum Reading {
    static let server = URL(string: "https://push.example.com/v1/client/read")!

    /// Tells sous-push what the user has read, such as `["replace_key": "chat-12"]` when a chat is opened,
    /// or `["messages": [id]]` with the `id` in `sous_push`.
    static func report(_ what: some Encodable & Sendable, clientToken: String) async throws {
        var request = URLRequest(url: server)
        request.httpMethod = "POST"
        request.httpBody = try JSONEncoder().encode(what)
        request.setValue("application/json", forHTTPHeaderField: "Content-Type")
        request.setValue("Bearer \(clientToken)", forHTTPHeaderField: "Authorization")
        _ = try await URLSession.shared.data(for: request)
    }

    /// Takes away the notifications that the user has read elsewhere.
    static func clear(from userInfo: [AnyHashable: Any]) {
        let message = userInfo["sous_push"] as? [String: Any]
        guard let read = message?["clear"] as? [String] else { return }
        UNUserNotificationCenter.current().removeDeliveredNotifications(withIdentifiers: read)
    }
}
```

Silent updates come to the delegate of the app. Add this to the iOS part of `AppDelegate`:

```swift
func application(
    _ application: UIApplication,
    didReceiveRemoteNotification userInfo: [AnyHashable: Any],
    fetchCompletionHandler completionHandler: @escaping (UIBackgroundFetchResult) -> Void
) {
    Reading.clear(from: userInfo)
    completionHandler(.noData)
}
```

On macOS, the method is `application(_:didReceiveRemoteNotification:)`, and it is only called while the app runs.

Apple limits silent updates, so the next notification clears the same. To run your code when it comes, add a target of the kind **Notification Service Extension** to the app, with `Reading.swift` in it too. sous-push sends `mutable-content: 1`, which starts it:

```swift
// NotificationService.swift, in the extension
@preconcurrency import UserNotifications

final class NotificationService: UNNotificationServiceExtension {
    override func didReceive(
        _ request: UNNotificationRequest,
        withContentHandler contentHandler: @escaping (UNNotificationContent) -> Void
    ) {
        Reading.clear(from: request.content.userInfo)
        // The system can stop the extension as soon as it answers, so wait until the others are gone.
        UNUserNotificationCenter.current().getDeliveredNotifications { _ in
            contentHandler(request.content)
        }
    }
}
```

The identifiers work because sous-push sends each message with an `apns-collapse-id`, which iOS uses as the [identifier of the notification](https://developer.apple.com/documentation/usernotifications/unnotificationrequest/identifier).

## Encryption

When `[<app>.encryption]` is enabled, sous-push encrypts each notification per device with RFC 8291 (`aes128gcm`), sets `aps.mutable-content = 1`, puts the app's neutral fallback text in `aps.alert.body`, and carries the base64url ciphertext in `userInfo["sous_push"]["sealed"]`. See [Payload encryption](../../guides/encryption/).

Generate a P-256 key pair and a 16-byte random auth secret once on the device, store both in a shared App Group Keychain item so the Notification Service Extension can read them, and include the public key (`p256dh`) and `auth` secret in the `encryption` object when registering the device:

```swift
// PushEncryption.swift (shared between the app target and the Notification Service Extension)
import CryptoKit
import Foundation
import Security

enum PushEncryption {
    struct DecryptedPayload: Decodable, Sendable {
        let title: String?
        let subtitle: String?
        let text: String?
        let sound: String?
        let badge: Int?
    }

    static func generateCredentials() -> (privateKey: P256.KeyAgreement.PrivateKey, auth: Data) {
        let privateKey = P256.KeyAgreement.PrivateKey()
        var authBytes = [UInt8](repeating: 0, count: 16)
        _ = SecRandomCopyBytes(kSecRandomDefault, authBytes.count, &authBytes)
        return (privateKey, Data(authBytes))
    }

    /// Fields for the `"encryption"` object of `PUT /v1/client/devices/{device}`.
    static func registrationFields(
        privateKey: P256.KeyAgreement.PrivateKey,
        auth: Data
    ) -> [String: String] {
        [
            "p256dh": base64URL(privateKey.publicKey.x963Representation),
            "auth": base64URL(auth),
        ]
    }

    /// Decrypts a base64url RFC 8291 (`aes128gcm`, single record) `sous_push.sealed` envelope.
    static func unseal(
        _ encoded: String,
        privateKey: P256.KeyAgreement.PrivateKey,
        auth: Data
    ) throws -> DecryptedPayload? {
        guard let raw = decodeBase64URL(encoded), raw.count > 86 + 16 else { return nil }
        let salt = raw[0..<16]
        let keyLen = raw[20]
        guard keyLen == 65 else { return nil }
        let serverPubBytes = raw[21..<86]
        let body = raw[86...]
        let ciphertext = body.dropLast(16)
        let tag = body.suffix(16)

        let serverPublicKey = try P256.KeyAgreement.PublicKey(x963Representation: serverPubBytes)
        let sharedSecret = try privateKey.sharedSecretFromKeyAgreement(with: serverPublicKey)
        let sharedData = sharedSecret.withUnsafeBytes { Data($0) }

        let prkKey = HMAC<SHA256>.authenticationCode(
            for: sharedData,
            using: SymmetricKey(data: auth)
        )
        var keyInfo = Data("WebPush: info\0".utf8)
        keyInfo.append(privateKey.publicKey.x963Representation)
        keyInfo.append(serverPubBytes)
        keyInfo.append(0x01)
        let ikm = HMAC<SHA256>.authenticationCode(
            for: keyInfo,
            using: SymmetricKey(data: Data(prkKey))
        )

        let prk = HMAC<SHA256>.authenticationCode(
            for: Data(ikm),
            using: SymmetricKey(data: Data(salt))
        )
        let prkSymmetric = SymmetricKey(data: Data(prk))
        let cek = Data(
            HMAC<SHA256>.authenticationCode(
                for: Data("Content-Encoding: aes128gcm\0\u{01}".utf8),
                using: prkSymmetric
            )
        ).prefix(16)
        let nonceBytes = Data(
            HMAC<SHA256>.authenticationCode(
                for: Data("Content-Encoding: nonce\0\u{01}".utf8),
                using: prkSymmetric
            )
        ).prefix(12)

        let box = try AES.GCM.SealedBox(
            nonce: AES.GCM.Nonce(data: nonceBytes),
            ciphertext: ciphertext,
            tag: tag
        )
        var plain = try AES.GCM.open(box, using: SymmetricKey(data: cek))
        while plain.last == 0x00 {
            plain.removeLast()
        }
        guard plain.last == 0x02 else { return nil }
        plain.removeLast()
        return try JSONDecoder().decode(DecryptedPayload.self, from: plain)
    }

    private static func base64URL(_ data: Data) -> String {
        data.base64EncodedString()
            .replacingOccurrences(of: "+", with: "-")
            .replacingOccurrences(of: "/", with: "_")
            .replacingOccurrences(of: "=", with: "")
    }

    private static func decodeBase64URL(_ text: String) -> Data? {
        var standard = text
            .replacingOccurrences(of: "-", with: "+")
            .replacingOccurrences(of: "_", with: "/")
        let remainder = standard.count % 4
        if remainder > 0 {
            standard.append(String(repeating: "=", count: 4 - remainder))
        }
        return Data(base64Encoded: standard)
    }
}
```

In your **Notification Service Extension**, decrypt `sous_push.sealed` synchronously before delivering the content. If decryption fails or the key is unavailable, pass `request.content` through unchanged so iOS displays the neutral fallback text:

```swift
// EncryptedNotificationService.swift, in the Notification Service Extension target
import CryptoKit
import Foundation
import UserNotifications

final class EncryptedNotificationService: UNNotificationServiceExtension {
    override func didReceive(
        _ request: UNNotificationRequest,
        withContentHandler contentHandler: @escaping (UNNotificationContent) -> Void
    ) {
        guard
            let mutable = request.content.mutableCopy() as? UNMutableNotificationContent,
            let sousPush = request.content.userInfo["sous_push"] as? [String: Any],
            let sealed = sousPush["sealed"] as? String,
            let (privateKey, auth) = loadCredentialsFromSharedKeychain(),
            let payload = try? PushEncryption.unseal(sealed, privateKey: privateKey, auth: auth)
        else {
            // Fall back to the neutral text in aps.alert.body.
            contentHandler(request.content)
            return
        }

        if let title = payload.title { mutable.title = title }
        if let subtitle = payload.subtitle { mutable.subtitle = subtitle }
        if let text = payload.text { mutable.body = text }
        if let badge = payload.badge { mutable.badge = NSNumber(value: badge) }
        if let sound = payload.sound {
            mutable.sound = sound == "default"
                ? .default
                : UNNotificationSound(named: UNNotificationSoundName(sound))
        }
        contentHandler(mutable)
    }

    private func loadCredentialsFromSharedKeychain() -> (P256.KeyAgreement.PrivateKey, Data)? {
        // Read the private key rawRepresentation and 16-byte auth secret from your App Group Keychain.
        nil
    }
}
```
