---
title: HarmonyOS Next apps
description: Register a HarmonyOS 5+ device with sous-push, receive background messages, and read tap data in ArkTS.
order: 5
---

A HarmonyOS 5+ (HarmonyOS Next) app gets its push token from `@kit.PushKit` and sends it to sous-push with a [client token](../../guides/devices/). Huawei shows notifications while the app is closed and hands `clickAction.data` to your `UIAbility` when the user taps one.

Before you start, [set up HarmonyOS Next](../../providers/harmonyos/) in sous-push, enable Push Kit in AppGallery Connect, sign the app with a profile created after enabling Push Kit, and configure `client_secrets` or `client_public_keys`.

## Prepare `module.json5`

Give exactly one `UIAbility` the Push Kit listener skill so HarmonyOS delivers background (`push-type: 6`) and foreground notifications to it:

```json
{
  "module": {
    "requestPermissions": [
      { "name": "ohos.permission.INTERNET" }
    ],
    "abilities": [
      {
        "name": "EntryAbility",
        "skills": [
          {
            "entities": ["entity.system.home"],
            "actions": ["action.system.home"]
          },
          {
            "actions": ["action.ohos.push.listener"]
          }
        ]
      }
    ]
  }
}
```

## Register the device and handle messages

Call `pushService.getToken()` and `pushService.receiveMessage(...)` directly in `onCreate` (before any `await`), and request notification permission in `onWindowStageCreate`:

```ts
// EntryAbility.ets
import { AbilityConstant, UIAbility, Want } from '@kit.AbilityKit';
import { hilog } from '@kit.PerformanceAnalysisKit';
import { notificationManager } from '@kit.NotificationKit';
import { pushService } from '@kit.PushKit';
import { http } from '@kit.NetworkKit';
import { window } from '@kit.ArkUI';

const SERVER = 'https://push.example.com/v1/client/devices';

export default class EntryAbility extends UIAbility {
  onCreate(want: Want, _launchParam: AbilityConstant.LaunchParam): void {
    // Register listeners synchronously in onCreate.
    pushService.receiveMessage('BACKGROUND', this, (payload) => {
      this.handleBackground(payload.data);
    });
    pushService.receiveMessage('DEFAULT', this, (payload) => {
      this.handleBackground(payload.data);
    });
    // Wearables can rotate tokens when crossing regions.
    pushService.on('tokenUpdate', this, (token) => {
      void this.registerToken(token);
    });

    void this.syncPushToken();
    this.handleTap(want);
  }

  onNewWant(want: Want): void {
    this.handleTap(want);
  }

  onWindowStageCreate(windowStage: window.WindowStage): void {
    windowStage.loadContent('pages/Index');
    notificationManager.requestEnableNotification(this.context).catch(() => {
      // User declined or notifications are already enabled.
    });
  }

  private async syncPushToken(): Promise<void> {
    try {
      const token = await pushService.getToken();
      if (token.length > 0) {
        await this.registerToken(token);
      }
    } catch (err) {
      // Error 1000900010 means AppGallery Connect app authentication failed.
      hilog.error(0x0000, 'Push', 'getToken failed: %{public}s', String(err));
    }
  }

  private async registerToken(token: string): Promise<void> {
    const clientToken = await this.fetchClientToken();
    const deviceId = this.stableDeviceId();
    const request = http.createHttp();
    try {
      await request.request(`${SERVER}/${encodeURIComponent(deviceId)}`, {
        method: http.RequestMethod.PUT,
        header: {
          'Content-Type': 'application/json',
          Authorization: `Bearer ${clientToken}`,
        },
        extraData: JSON.stringify({
          platform: 'harmonyos',
          address: { harmonyos: { token } },
        }),
      });
    } finally {
      request.destroy();
    }
  }

  private handleTap(want: Want): void {
    const sous = want.parameters?.['sous_push'] as Record<string, unknown> | undefined;
    const link = typeof sous?.['link'] === 'string' ? sous['link'] : undefined;
    if (link) {
      // Route to the screen for `link`.
    }
  }

  private handleBackground(rawData: string): void {
    try {
      const parsed = JSON.parse(rawData) as Record<string, unknown>;
      // Handle silent update fields from `parsed` and `parsed['sous_push']`.
      void parsed;
    } catch {
      // Ignore malformed payloads.
    }
  }

  private async fetchClientToken(): Promise<string> {
    // Ask your backend for a short-lived client token for the signed-in user.
    throw new Error('implement fetchClientToken');
  }

  private stableDeviceId(): string {
    // Persist one UUID in app preferences so token refreshes update the same device.
    return 'harmony-device-1';
  }
}
```

## Notes

- Call `syncPushToken()` at every app start: Huawei rotates tokens after reinstall, factory reset, `deleteToken`, or `deleteAAID`.
- Keep `stableDeviceId()` in app preferences so a new token replaces the old address on the same device.
- On sign-out, call `DELETE /v1/client/devices/{device}` so the previous account stops receiving notifications.
- See [Not tested with a real device](../../providers/platforms/#not-tested-with-a-real-device) for the verification status of this ArkTS example.
