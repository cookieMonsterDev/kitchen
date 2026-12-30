---
title: Reasons
description: Every reason why a message waits, fails or stops, why a device was removed, and what to do about it.
order: 3
---

sous-push always says why a message waited or did not go out. The same reasons are in the [story of a message](../api/#read-a-message), the [preview](../api/#preview-a-message), "[why not](../api/#ask-why-a-user-got-nothing)", the state of the [providers](../api/#look-at-the-providers), the [webhooks](../../guides/webhooks/#events) and the [metrics](../../guides/telemetry/#metrics).

The API gives a reason as an object:

```json
{
  "code": "provider_unavailable",
  "sentence": "The provider answered that it cannot take messages now.",
  "remedy": "Nothing. Use another way for messages that cannot wait.",
  "answer": "ServiceUnavailable"
}
```

- **`code` is for programs.** It never changes. New ones can be added, so treat one you do not know like any other failure.
- **`sentence` and `remedy` are for people.** Their text can change. There is no `remedy` where nothing can be done.
- **`answer` is the word of the provider,** such as `BadDeviceToken` from Apple. It is only in a story, and only when the provider said something.

Webhooks and metrics have only the code.

## All reasons

| Code | Sentence | Remedy |
| --- | --- | --- |
| `server_busy` | The server had no room in memory for this message, or could not reach its database, so the message waited there. | Send to large audiences with a campaign. Otherwise check whether the database or a provider is slow, or whether a limit is reached. If not, add a node. |
| `node_stopped` | The node that had this message failed, or lost its database, before the result was stored. It may have been sent twice. | If it happens often, look at the logs of the node. |
| `stored_data_unreadable` | The server could not read this message, or a device that it is for, from its database. | Look at the log of the server. For a short time this is normal while nodes of different versions run. |
| `server_restarted` | The server was stopped before it sent this message. It was sent after the restart, or by another node. | |
| `internal_error` | The server made a mistake while it handled this message. | Report it. The log has an error with the ID of the message. |
| `speed_limit` | The limit for this provider in the configuration was reached. | Raise `messages_per_minute` if the provider allows more. |
| `provider_busy` | All connections to the provider were in use. | Check why answers are slow. For Apple and Firebase, you can also raise `max_connections`. |
| `provider_throttled` | The provider asked to send more slowly for the whole app. | Lower the speed of campaigns, send to large audiences with a campaign, or ask the provider for a higher quota. |
| `device_throttled` | The provider limits messages to this one device. | Send fewer messages to it, or use a replace key. |
| `provider_unavailable` | The provider answered that it cannot take messages now. | Nothing. Use another way for messages that cannot wait. |
| `provider_unreachable` | No connection to the provider could be opened. | Check DNS, firewall and certificates of the server. |
| `no_answer` | The push service did not answer in time, or the connection to it broke. | Nothing. It may have taken the message. Then a repeat replaces the first notification where the platform can. |
| `connection_closed` | The provider closed the connection before it looked at the message. It was sent again at once. | |
| `credentials_refused` | The provider refused the credentials of the app. | Check the key, its ID and team, or the service account. |
| `topic_refused` | Apple does not accept this bundle ID with this key. | Check `topic` in the configuration and the rights of the key. |
| `domain_blocked` | The push service blocks this server. | Contact the push service. |
| `expired` | The message expired before it could be sent. | Send it with a longer `expires_in`, or see the wait before it. |
| `cancelled_by_request` | The message was cancelled through the API. | |
| `user_erased` | The data of the user was deleted. | |
| `replaced_by_newer` | A newer message with the same replace key was sent while this one waited. | |
| `no_device` | The user has no device. | Register a device of the user first. |
| `all_devices_removed` | All devices of the user were removed. | The app must register again. See the reason of each device. |
| `device_removed` | This device was removed. | The app must register again. |
| `device_gone` | The provider says that this address no longer exists, so the device was removed. | Nothing. The app registers again when it is opened. |
| `device_registered_again` | The provider refused the address, but the device registered later than that. It was kept. | Nothing, unless it repeats. |
| `address_invalid` | The provider does not know this address. The device was kept. | Check that the app registers with the right environment and project. |
| `address_of_other_app` | The address belongs to another app or project. | Check the bundle ID or the Firebase project of the app build. |
| `endpoint_not_found` | The push server does not know this endpoint, but it has not accepted anything lately either. The device was kept. | Check the push server. |
| `endpoint_blocked` | The endpoint is in a private network that is not allowed. | Add it to `SOUS_PUSH_ALLOWED_PRIVATE_ADDRESSES` if it is yours. |
| `endpoint_redirected` | The push server answered with a redirect, which is not followed. | Register the final address. |
| `payload_too_large` | The message is larger than this provider allows. | Shorten the text or the data. |
| `request_refused` | The provider refused the request as wrong. | This is a mistake of sous-push or of the content. See `answer`. |
| `unexpected_answer` | The provider answered in a way that sous-push does not know. | See `answer`, and report it. |
| `dropped_by_provider` | The provider took the message and said that it drops it. | |
| `provider_not_configured` | The app has no credentials for the provider of this device. | Add them to the configuration. |
| `vapid_key_missing` | The browser subscribed with a VAPID key that is no longer in the configuration. | Add the key again next to the new one, or let the site subscribe with the new one. |
| `app_not_configured` | The app is no longer in the configuration. | Add it again, or ignore this. |
| `registered_elsewhere` | Another device or user registered this address. | Nothing. This is normal after a change of account. |
| `replaced_registration` | The app replaced this address with a new one. | |
| `unregistered` | The app or the backend removed the device. | |
| `too_many_devices` | The user had more than 100 devices, so the oldest was removed. | |
| `many_invalid_addresses` | The provider refused the addresses of many devices as invalid. The devices were kept. | Pause running campaigns and check the credentials and the environment. |
| `many_devices_gone` | The provider reported many devices as gone, and they were removed. | Nothing after a message to devices that were quiet for long. Otherwise check the last release of the app. |
| `not_a_recipient` | The message does not name this user. A user whose data was deleted is not named any more either. | |
| `records_deleted` | It cannot be known, because the records were deleted. | |
| `scheduled` | The message is planned for later. | |
| `campaign_speed` | The campaign sends at its own speed. | Raise `speed`. |
| `campaign_paused` | The campaign was paused by a request. | Resume it. |
| `campaign_cancelled` | The campaign was cancelled by a request. | |
| `category_off` | The user turned this category off. | |
| `quiet_hours` | It is night for the user, so the message waits until the morning. | Use `urgency: urgent` if it cannot wait. |
| `quiet_hours_dropped` | It was night for the user, and the app drops such messages. | Use `urgency: urgent` if it must arrive. |
| `grouping` | The message waits a moment, so that several become one. | |
| `combined` | The message became part of a newer one of its group. | |
| `limit_reached` | The user already got as many messages in this time as the app allows. | Raise the limit, or use `urgency: urgent`. |
| `not_supported` | The platform of this device cannot show this kind of message. | See the table of platforms. |
| `activity_unknown` | The device has no token for this Live Activity. | The app must send its token after the start. |
| `waiting_for_user` | The server waits a moment, in case the user sees the message without a push. | |
| `user_online` | The user was online, so no push was needed. | |
| `already_read` | The user has read the message, so no push was needed. | |
| `not_opened` | The user did not open the message in time. | |
| `endpoint_not_confirmed` | The device has not confirmed its endpoint yet. | The app must return the code that it got. |
| `encryption_key_missing` | The device has no key for encryption. | Update the app, so that it registers one. |
| `sealed_content_missing` | The request has no encrypted content for this device. | Encrypt the content for each device of the user. |
| `device_offline` | The device is not connected. The message waits for it. | |
| `provider_quota` | Huawei allows no more messages of this kind today. | Ask Huawei for the right category. |
| `content_refused` | The provider refused the content of the message. | Check the text and the category. |
| `not_in_audience` | The campaign was not for this user. | |
| `registered_later` | The user registered after the campaign had passed. | |
| `not_reached_yet` | The campaign has not come to this user yet. | |
| `not_recorded` | A campaign keeps counts, and not each result. | |
| `changed_since` | Something that decides about this user changed after the campaign. | |

To reach a large audience, send several messages of up to [1,000 users](../api/#recipients) each.

A replace key is the field [`replace_key`](../api/#send-a-message) of a message. [Private addresses](../configuration/#private-addresses) explains `SOUS_PUSH_ALLOWED_PRIVATE_ADDRESSES`.

## Reasons to wait

A message with one of these is not lost. sous-push tries again by itself until the message expires:

- **Because of sous-push:** `server_busy`, `node_stopped`, `server_restarted`, `speed_limit` and `provider_busy`. With `provider_busy`, a message in the database waits for at most a minute at a time, or five minutes for an [unknown push server](../../providers/web-push/#other-push-servers). With `speed_limit`, it is also at most five minutes. When the message expires during such a wait, it ends as `expired` with the reason `expired`.
- **Because of the database:** `stored_data_unreadable`. sous-push tries every minute to read the message, or the device that it is for. Other devices get the message meanwhile. When it expires before that works, it ends as `failed` with this reason. For a device, that can be up to a minute earlier. A message that cannot be read ends at once when somebody [erases a user](../api/#erase-a-user) of the app, because it may name this user.
- **Because of a mistake in sous-push:** `internal_error`. sous-push tries again every minute. When the message expires before that works, it ends as `failed` with this reason. A mistake while sous-push decides about a user, or makes the request for a provider, is no wait: the delivery fails at once.
- **Because of the provider or the way to it:** `provider_throttled`, `device_throttled`, `provider_unavailable`, `provider_unreachable`, `no_answer`, `credentials_refused`, `topic_refused` and `domain_blocked`. When the message would expire before the next try, it ends at once as `failed` with this reason. Your backend knows then, and not only when the time is over.

`credentials_refused` is not always a wait. It ends a delivery at once with [Web Push](../../providers/web-push/#problems), and when Firebase says that its [key for Apple](../../providers/fcm/#problems) is wrong.

After `connection_closed` there is no wait. The message is sent again at once. The same is true for `device_registered_again` when the device has a new address. When it registered the same one again, the delivery fails with this reason.

[Sending](../../guides/sending/#what-happens-when-a-provider-has-a-problem) says how long the waits are.

## Reasons for the end of a message

- **The user or the device:** `no_device`, `all_devices_removed`, `device_removed`, `device_gone`, `device_registered_again`, `address_invalid`, `address_of_other_app`, `vapid_key_missing`.
- **The endpoint of a browser:** `endpoint_not_found`, `endpoint_blocked`, `endpoint_redirected`.
- **The message:** `payload_too_large`, `request_refused`, `unexpected_answer`, `dropped_by_provider`, `expired`.
- **The configuration:** `provider_not_configured`, `app_not_configured`, `credentials_refused`.
- **Something you did:** `cancelled_by_request`, `replaced_by_newer`, `user_erased`.
- **sous-push itself:** `internal_error`, `stored_data_unreadable`.

Accepted messages have no reason. "Accepted" means that the provider took the message. No provider says whether the device showed it.

## Reasons why a device was removed

A [removed device](../api/#read-a-user-and-their-devices) has one of `device_gone`, `registered_elsewhere`, `replaced_registration`, `unregistered` and `too_many_devices`. It gets no more messages until the app registers it again.

Only `device_gone` comes from a provider. `address_invalid`, `address_of_other_app` and `endpoint_not_found` do not remove a device: they are more often a mistake in the configuration than the fault of the device, and the devices of all your users would be lost.

## Reasons for an alert

The state of a [provider](../api/#look-at-the-providers) and the event [`provider.alert`](../../guides/webhooks/#events) tell about problems that a person has to solve:

| Alert | Begins |
| --- | --- |
| `credentials_refused`, `topic_refused`, `domain_blocked` | With the first pause for this reason. Also when Firebase says that its key for Apple is wrong, which pauses nothing |
| `provider_unreachable` | After 5 minutes without a connection, while there is something to send |
| `many_invalid_addresses` | When at least 50 addresses were invalid in 10 minutes, and they are 20% of all answers or more |
| `many_devices_gone` | When 200 or more answers came in 10 minutes, and 30% of them or more said that the device is gone |

The last two do not count the answers of [push servers that sous-push does not know](../../providers/web-push/#other-push-servers).

An alert ends when the provider accepts a message again and there are no longer so many of these answers, or after an hour without another case.

## Reasons only in "why not"

`not_a_recipient` and `records_deleted` are answers to the question [why a user got nothing](../api/#ask-why-a-user-got-nothing). No message ends with them.
