---
title: Wasabi
description: Connect a Wasabi bucket, with a lifecycle rule and events.
order: 7
---

> **Not tested with a real account yet.** This page follows the documentation of the provider.

```toml
[photos]
provider = "wasabi"
bucket = "example-photos"
region = "eu-central-1"
access_key_id = "..."
secret_access_key = "..."
```

The endpoint follows from the region: `https://s3.<region>.wasabisys.com`.

A client can replace a file until its URL expires, even after the upload has completed. See [how to limit the damage](../../guides/storage/#without-create-only-uploads).

[Storage](../../guides/storage/#download-urls) says which headers a download URL can replace at each provider.

## Permissions

Use a key with read, write, list and delete access to this bucket only. The commands below [need more rights](../../guides/storage/#permissions).

## Browser uploads

Wasabi allows all sites by default, so it needs no CORS rule.

## Unfinished uploads

Save [`lifecycle.json`](../../guides/storage/#unfinished-uploads), then:

```sh
aws s3api put-bucket-lifecycle-configuration --bucket example-photos \
  --lifecycle-configuration file://lifecycle.json \
  --endpoint-url https://s3.<region>.wasabisys.com
```

## Bucket events

Wasabi sends its events to a topic of Amazon SNS, with access keys of your AWS account. Its [guide](https://docs.wasabi.com/docs/how-do-i-configure-event-notifications-on-my-wasabi-bucket-using-aws-sns) has the steps:

1. Create the topic and its subscription [as for Amazon S3](../amazon-s3/#bucket-events), without the notification of the bucket.
2. Create an IAM user for nothing else, with the policy from the guide. In the policy of the topic, allow this user instead of `s3.amazonaws.com`, without the conditions.
3. Enter the access keys of the user in the settings of Wasabi, and turn on the events about created objects in the settings of the bucket.
