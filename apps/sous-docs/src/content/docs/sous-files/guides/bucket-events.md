---
title: Bucket events
description: Let your provider report each stored file, so that it is checked even when the client disappears.
order: 4
---

Providers can report each file they store. sous-files then checks the file at once, even if the browser or app was closed before your backend could [ask for a check](../../reference/api/#ask-for-a-check).

Bucket events are optional. Without them and without that call, a file is still found by the scheduled checks, only later: the first one runs `SOUS_FILES_FIRST_CHECK_SECONDS` after the upload was created, and the time between them grows. If your clients always report their uploads, you do not need events.

An event only starts a check. Everything else in it is ignored, so a forged, repeated or late event proves nothing, and a lost one only means waiting for the schedule.

## Turn them on

Create a random token for the bucket. The provider gets the token, and sous-files its hash:

```sh
mkdir -p secrets && chmod 700 secrets && echo '*' > secrets/.gitignore
openssl rand -hex 32 | tr -d '\n' > secrets/event-token
openssl dgst -sha256 -r < secrets/event-token | cut -d' ' -f1
token=$(cat secrets/event-token)
```

Add the hash, which is all that this prints, to the [bucket](../../reference/configuration/#buckets) and restart the node:

```toml
[photos]
# …
event_token_sha256 = "<64 hexadecimal digits>"
```

Then let the provider send its events to `https://files.example.com/v1/bucket-events/photos`, where `photos` is the alias of the bucket. The page of your [provider](../storage/#providers) has the steps, which use `$token` from above. Garage has no events, and DigitalOcean documents none for Spaces.

- **Token:** use a header where the sender allows it, because proxies often log the URL with its query. sous-files itself logs neither. Someone who knows the token can start checks, and delay the events of others by keeping requests open, but no more. When you replace it, events are refused until both sides have the new one, and files wait for the schedule.
- **Files sent in parts:** the provider reports the file only after sous-files has joined its parts. For a [multipart upload](../../reference/api/#send-a-large-file-in-parts), still ask for a check.
- **Other files:** events about files that no upload waits for, such as the outputs of jobs, are ignored. They cost little, but let the provider send only events about created files.
