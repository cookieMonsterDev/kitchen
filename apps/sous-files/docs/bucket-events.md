# Bucket events

Providers can report each file they store. sous-files then checks the file at once, even if the browser or app was closed before your backend could [ask for a check](api.md#ask-for-a-check).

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

Add the hash, which is all that this prints, to the [bucket](configuration.md#buckets) and restart the node:

```toml
[photos]
# …
event_token_sha256 = "<64 hexadecimal digits>"
```

Then let the provider send its events to `https://files.example.com/v1/bucket-events/photos`, where `photos` is the alias of the bucket. The examples below use `$token` from above.

| Sender | Where the token goes | Tested against |
| --- | --- | --- |
| [Amazon S3](#amazon-s3) through SNS | password in the URL | **untested** |
| Amazon S3 through EventBridge | header `Authorization: Bearer <token>` of an API destination | **untested** |
| [Cloudflare R2](#cloudflare-r2) through a queue and a Worker | header set by the Worker | **untested** |
| [Google Cloud Storage](#google-cloud-storage) through Pub/Sub | `?token=` | **untested** |
| [Azure Blob Storage](#azure-blob-storage) through Event Grid | `?token=` | **untested** |
| [Backblaze B2](#backblaze-b2) | custom header | **untested** |
| [SeaweedFS](#seaweedfs) | `bearer_token` | 4.59, local server |
| [Ceph](#ceph) | `?token=` | **untested** |
| Wasabi, which uses Amazon SNS | as for Amazon S3 | **untested** |

**Untested** means never tried with a real account or server. Those rows follow the documentation of the sender. Garage has no events, and DigitalOcean documents none for Spaces.

- **Token:** use a header where the sender allows it, because proxies often log the URL with its query. sous-files itself logs neither. Someone who knows the token can start checks, and delay the events of others by keeping requests open, but no more. When you replace it, events are refused until both sides have the new one, and files wait for the schedule.
- **Files sent in parts:** the provider reports the file only after sous-files has joined its parts. For a [multipart upload](api.md#send-a-large-file-in-parts), still ask for a check.
- **Other files:** events about files that no upload waits for, such as the outputs of jobs, are ignored. They cost little, but let the provider send only events about created files.

## Amazon S3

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

## Cloudflare R2

R2 puts its events into a queue. A small Worker sends them on. In a new directory, save this as `worker.js`:

```js
export default {
  async queue(batch, env) {
    const response = await fetch(env.URL, {
      method: "POST",
      headers: { authorization: `Bearer ${env.TOKEN}` },
      body: JSON.stringify(batch.messages.map((message) => message.body)),
    });
    // The queue sends the batch again after an error.
    if (!response.ok) throw new Error(`sous-files answered ${response.status}`);
  },
};
```

And this as `wrangler.toml`:

```toml
name = "example-photos-events"
main = "worker.js"
compatibility_date = "2026-12-01"

[vars]
URL = "https://files.example.com/v1/bucket-events/photos"

[[queues.consumers]]
queue = "example-photos-events"
max_batch_timeout = 1 # seconds that an event waits for others
```

```sh
npx wrangler queues create example-photos-events
npx wrangler deploy
npx wrangler secret put TOKEN # asks for the token
npx wrangler r2 bucket notification create example-photos \
  --event-type object-create --queue example-photos-events
```

## Google Cloud Storage

The first command also creates the Pub/Sub topic:

```sh
gcloud storage buckets notifications create gs://example-photos \
  --topic=example-photos --event-types=OBJECT_FINALIZE
gcloud pubsub subscriptions create example-photos --topic=example-photos \
  --push-endpoint="https://files.example.com/v1/bucket-events/photos?token=$token"
```

The service agent of Cloud Storage needs the role `roles/pubsub.publisher` on the topic. Leave payload unwrapping off: it removes the attributes from which sous-files reads the name of the file.

## Azure Blob Storage

```sh
az eventgrid event-subscription create --name sous-files \
  --source-resource-id "/subscriptions/<subscription-id>/resourceGroups/<group>/providers/Microsoft.Storage/storageAccounts/<account>" \
  --included-event-types Microsoft.Storage.BlobCreated \
  --subject-begins-with /blobServices/default/containers/<container>/ \
  --endpoint "https://files.example.com/v1/bucket-events/photos?token=$token"
```

sous-files must be running, because Event Grid asks it for permission first. Keep the Event Grid schema, which is the default, because sous-files does not read CloudEvents. If you turn on batches, allow at most 1000 events and 200 KB in one.

## Backblaze B2

Backblaze turns event notifications on for an account on request. Then add a rule to the bucket, in its settings or with the API:

- event types: `b2:ObjectCreated:*`
- URL: `https://files.example.com/v1/bucket-events/photos`
- custom header: `Authorization` with the value `Bearer <token>`

A signing secret is not needed.

## SeaweedFS

The filer reads `/etc/seaweedfs/notification.toml` when it starts:

```toml
[notification.webhook]
enabled = true
endpoint = "https://files.example.com/v1/bucket-events/photos"
bearer_token = "<token>"
event_types = ["create", "update"]
path_prefixes = ["/buckets/example-photos/"]
```

For further buckets, add a section such as `[notification.webhook.videos]` with the same fields for each.

## Ceph

```sh
aws --endpoint-url https://ceph.example.com sns create-topic --name example-photos \
  --attributes "push-endpoint=https://files.example.com/v1/bucket-events/photos?token=$token,persistent=true"
```

`persistent` matters: without it, each upload waits until sous-files has answered. Then connect the bucket as [for Amazon S3](#amazon-s3), with `--endpoint-url` and the ARN that this command prints. A policy is not needed when the bucket and the topic have the same owner.
