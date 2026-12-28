---
title: Amazon S3
description: Connect an Amazon S3 bucket, with its policy, CORS, lifecycle rule and events.
order: 1
---

> **Not tested with a real account yet.** This page follows the documentation of the provider.

```toml
[photos]
provider = "aws"
bucket = "example-photos"
region = "eu-central-1"
access_key_id = "AKIA..."
secret_access_key = "..."
```

The endpoint follows from the region.

## Permissions

Give the user or role of the access key this policy:

```json
{
  "Version": "2012-10-17",
  "Statement": [
    {
      "Effect": "Allow",
      "Action": [
        "s3:PutObject",
        "s3:GetObject",
        "s3:GetObjectVersion",
        "s3:DeleteObject",
        "s3:ListMultipartUploadParts",
        "s3:AbortMultipartUpload"
      ],
      "Resource": "arn:aws:s3:::example-photos/*"
    },
    {
      "Effect": "Allow",
      "Action": "s3:ListBucket",
      "Resource": "arn:aws:s3:::example-photos"
    }
  ]
}
```

- `s3:ListBucket` is required. Without it S3 answers 403 instead of 404 for a missing file, and sous-files cannot tell that the file has not arrived. It also needs the right to find the outputs of an upload that you [delete](../../reference/api/#delete-an-upload), and for [imports](../../reference/api/#import-a-file).
- `s3:PutObject` is for the presigned uploads and for the [outputs](../../guides/processing/#outputs) of jobs, which are under `<key>.outputs/`. If you limit it to some keys, include these.
- `s3:ListMultipartUploadParts` and `s3:AbortMultipartUpload` are needed only for [multipart uploads](../../guides/storage/#multipart-uploads).
- A bucket policy that demands `if-none-match` for every `PUT` refuses outputs, because a repeated job replaces them. It also refuses parts, unless it [exempts them](https://docs.aws.amazon.com/AmazonS3/latest/userguide/conditional-writes-enforce.html).
- `s3:GetObject` is also for [download URLs](../../guides/storage/#download-urls), which have the rights of the access key.
- `s3:GetObjectVersion` is needed only for buckets with versioning.
- A bucket encrypted with your own KMS key also needs `kms:Decrypt` and `kms:GenerateDataKey` on that key.

## Browser uploads

Save [`cors.json`](../../guides/storage/#browser-uploads), then:

```sh
aws s3api put-bucket-cors --bucket example-photos --cors-configuration file://cors.json
```

The settings page of the bucket takes only the list inside `CORSRules`.

## Unfinished uploads

Save [`lifecycle.json`](../../guides/storage/#unfinished-uploads), then:

```sh
aws s3api put-bucket-lifecycle-configuration --bucket example-photos \
  --lifecycle-configuration file://lifecycle.json
```

## Bucket events

First [create the token](../../guides/bucket-events/#turn-them-on), which the examples use as `$token` or `<token>`.

S3 sends its events to an SNS topic in the same region, and the topic forwards them. Allow the bucket to use the topic in `policy.json`:

```json
{
  "Version": "2012-10-17",
  "Statement": [
    {
      "Effect": "Allow",
      "Principal": { "Service": "s3.amazonaws.com" },
      "Action": "SNS:Publish",
      "Resource": "arn:aws:sns:<region>:<account-id>:example-photos",
      "Condition": {
        "ArnEquals": { "aws:SourceArn": "arn:aws:s3:::example-photos" },
        "StringEquals": { "aws:SourceAccount": "<account-id>" }
      }
    }
  ]
}
```

Name the events in `notification.json`. This replaces all event notifications of the bucket, so include those it already has:

```json
{
  "TopicConfigurations": [
    {
      "TopicArn": "arn:aws:sns:<region>:<account-id>:example-photos",
      "Events": ["s3:ObjectCreated:*"]
    }
  ]
}
```

```sh
topic=arn:aws:sns:<region>:<account-id>:example-photos
aws sns create-topic --name example-photos --attributes Policy@=file://policy.json
aws sns subscribe --topic-arn "$topic" --protocol https \
  --notification-endpoint "https://sns:$token@files.example.com/v1/bucket-events/photos"
aws s3api put-bucket-notification-configuration --bucket example-photos \
  --notification-configuration file://notification.json
```

sous-files confirms the subscription by itself. For that it must reach `https://sns.<region>.amazonaws.com`. If the subscription stays pending, look for a warning in the log. Raw message delivery works on or off.

If you use EventBridge instead, turn it on for the bucket with `"EventBridgeConfiguration": {}` in `notification.json`, which takes effect after about five minutes. Then match the detail type `Object Created` of the source `aws.s3`, and send the whole event to an API destination. Its connection has the authorization type API key, with the name `Authorization` and the value `Bearer <token>`.
