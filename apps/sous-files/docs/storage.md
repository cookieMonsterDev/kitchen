# Storage

Clients upload directly to your bucket with a presigned `PUT`. The URL is valid only for the promised size and content type, except at [Azure](#azure-blob-storage). Depending on the provider, it also enforces the checksum and refuses to replace an existing file. A large file can be sent in [parts](#multipart-uploads).

Buckets are configured by alias in `SOUS_FILES_BUCKETS`.

## Providers

| `provider` | `endpoint` | `region` | Create-only `PUT` | SHA-256 enforced | File version | Tested against |
| --- | --- | --- | --- | --- | --- | --- |
| `aws` | from the region | required | yes | yes | version ID | **untested** |
| `r2` | required | `auto` | yes | yes | ETag | **untested** |
| `b2` | from the region | required | no | no | version ID | **untested** |
| `spaces` | from the region | required | no | sent, effect undocumented | ETag | **untested** |
| `wasabi` | from the region | required | no | sent, documented only for the console | version ID | **untested** |
| `seaweedfs` | required | `us-east-1` | yes | yes | version ID | 4.59, local server |
| `garage` | required | `garage` | no | yes | ETag | 2.6.0, local server |
| `ceph` | required | `us-east-1` | yes | sent, effect undocumented | version ID | **untested** |
| `gcs` | `https://storage.googleapis.com` | `auto` | yes | no | generation | **untested** |
| `azure` | from the account | not allowed | yes | no | version ID | 3.38.0 of Azurite, local server; **untested** with a real account |

**Untested** means never tried with a real account or server. Those rows follow the provider's documentation. The request signatures are checked against the published examples of AWS and Google. Azure publishes none, so its signature is checked against OpenSSL and Azurite, Microsoft's local server for tests.

- **Endpoint and region:** the table shows the defaults. Set `endpoint` or `region` to override them. The bucket name is always part of the URL path, not of the host name.
- **SHA-256:** when the provider does not report it for a stored file, sous-files downloads the file once to verify a promised checksum. B2 does not list the header for `PutObject`, and a provider that rejects it would refuse every upload, so it is not sent. Google Cloud Storage and Azure have no SHA-256.
- **Other headers:** a client can add headers such as `Content-Disposition`, `Cache-Control` and `Content-Encoding` to its `PUT`. No URL forbids them, and sous-files does not look at them. Set the ones you need yourself when you serve the files.
- **File version:** later reads name this version, so they never return other bytes. With an ETag, or in a bucket without versioning, a replaced file can no longer be read and counts as changed.

### Without create-only uploads

With `b2`, `spaces`, `wasabi` and `garage`, a `PUT` can replace a file until its URL expires, even after the upload has completed. sous-files refuses a key that is already taken when it creates an upload, but cannot take back a URL it has handed out. To limit the damage:

- use a new, unpredictable key for each upload,
- promise a checksum, so only the same bytes are accepted where SHA-256 is enforced,
- keep `SOUS_FILES_UPLOAD_URL_LIFETIME_SECONDS` short.

With create-only uploads, a URL works again once its file has been deleted, until it expires.

While an upload is waiting, its key belongs to sous-files. A file that something else stores there is verified like any other, and deleted when it does not match. After a rejection this lasts until a minute after the URL has expired.

### Azure Blob Storage

Azure has other names and other rules than S3. The bucket is a container, the access key ID is the name of the storage account, and the secret is one of its two [account keys](#account-key-of-azure).

- **Size, content type and checksum:** a URL signed with an account key enforces none of them, so a client can send any file. The check compares the file with the promise and deletes it when it does not match, as at every provider. To verify a promised checksum, sous-files downloads the file once. Until the URL expires, a client can also send blocks that never become a file. They take up space until Azure deletes them after a week.
- **Create-only:** the URL has only the right to create a file. When the key already has one, Azure answers `403` instead of the `409` or `412` of other providers.
- **Size of a `PUT`:** a single `PUT` and each part can have at most 4000 MiB, instead of 5 GiB elsewhere. The largest file has 1000 such parts.
- **Kind of account:** use one without a hierarchical namespace (Data Lake Storage). With one, clients have more ways to create files, and none of them was tested. Do not turn on immutability for single versions either: a client may then be able to lock its file, and nobody could delete a rejected one.
- **Keys:** Microsoft advises against names in which a segment ends with a `.`.
- **Changes by your app:** in Azure the ETag changes with the metadata and properties of a file too. Without versioning, change them only after `file.ready`, or the jobs treat the file as changed.
- **Snapshots:** until its URL expires, a client can also make snapshots of its file. Azure refuses to delete a file that has some with `409`, unless the request has the header `x-ms-delete-snapshots: include`. Send it when your app deletes files. sous-files always does.
- **Files that cannot be checked:** a client can store its file in the archive tier, encrypt it with a key of its own, let Azure copy it from another place, or give it a time at which it disappears. The check rejects such a file as `unreadable` and deletes it, a copied one only if the copy is still running, because its content is not there yet. Azure refuses to delete such a file while the copy runs, which can take up to two weeks, and its key is taken until then. If you archive files with a lifecycle rule, leave sous-files a few days to check them first.

Reading a file by its version ID is untested, because Azurite refuses the signature for a single version. Leave versioning off in Azurite, or no upload completes there.

## Multipart uploads

For a file that is [sent in parts](api.md#send-a-large-file-in-parts), sous-files starts a multipart upload at the provider and presigns a `PUT` for each part. The check joins the parts to the file once all are there.

| `provider` | Joining refuses to replace a file | Good to know |
| --- | --- | --- |
| `aws` | yes | |
| `r2` | yes | Deletes unfinished uploads after 7 days, unless you change the bucket's lifecycle rule |
| `b2` | not documented | Its large files need at least two parts, so use `multipart` only above 16 MiB |
| `spaces`, `wasabi`, `ceph` | not documented | |
| `seaweedfs` | yes | |
| `garage` | no | Another `PUT` or `DELETE` of the key ends the multipart upload |
| `gcs` | no | |
| `azure` | yes | Has no multipart uploads. The parts are blocks of the file |

Only `seaweedfs`, `garage` and `azure` were tested, in the versions above. **Azurite 3.38.0 refuses the URLs of parts** with `AuthorizationPermissionMismatch`. According to Azure's documentation, the right to create a file has been enough for them since version 2026-04-06 of its API, but Azurite still wants the right to overwrite. The tests therefore send the parts with a signature of their own, and your app cannot send parts to Azurite.

- **Taken keys:** where joining can replace a file, it replaces one that something else stored at the key after the upload was created.
- **Late requests:** the URL of a part stops working when the parts are joined or deleted. It cannot replace the file, as the URL of a single `PUT` can at some providers. At Azure it works until it expires, but cannot change the file either, and a part that comes too late is never used.
- **Size of the parts:** the URL of a part is valid only for the size of that part, except at Azure. Google documents the header for it only for a whole file. Where the size is not enforced, a client can send up to 5 GiB for each part, and sous-files finds that only when the parts are joined or the upload expires.
- **SHA-256:** the providers do not know it for a whole file that was sent in parts. To verify a promised checksum, sous-files downloads the file once.

### Unfinished uploads

sous-files deletes the parts of an upload that expires, except at Azure. Parts can stay behind when the bucket refuses that, or when the database is lost. They cost money but are missing from the list of files, so add a lifecycle rule. Its number of days must be longer than the [lifetime of the URLs and the grace period](configuration.md) together.

For S3 and compatible providers, save this as `lifecycle.json`. The command replaces all lifecycle rules of the bucket, so include those it already has:

```json
{
  "Rules": [
    {
      "ID": "delete-unfinished-uploads",
      "Status": "Enabled",
      "Filter": { "Prefix": "" },
      "AbortIncompleteMultipartUpload": { "DaysAfterInitiation": 2 }
    }
  ]
}
```

```sh
aws s3api put-bucket-lifecycle-configuration --bucket example-photos --lifecycle-configuration file://lifecycle.json
```

For Google Cloud Storage:

```json
{
  "rule": [
    {
      "action": { "type": "AbortIncompleteMultipartUpload" },
      "condition": { "age": 2 }
    }
  ]
}
```

```sh
gcloud storage buckets update gs://example-photos --lifecycle-file=lifecycle.json
```

Azure needs no rule. It has no request to delete parts, and deletes them itself a week after the last one arrived.

B2 calls the setting `daysFromStartingToCancelingUnfinishedLargeFiles`. For SeaweedFS, run `s3.clean.uploads -timeAgo=48h` in `weed shell` from time to time.

## Examples

Amazon S3:

```toml
[photos]
provider = "aws"
bucket = "example-photos"
region = "eu-central-1"
access_key_id = "AKIA..."
secret_access_key = "..."
```

Cloudflare R2, with the endpoint from the bucket's settings:

```toml
[photos]
provider = "r2"
bucket = "example-photos"
endpoint = "https://<account-id>.r2.cloudflarestorage.com"
access_key_id = "..."
secret_access_key = "..."
```

A self-hosted server that clients reach under another address. `public_endpoint` is used in presigned URLs, and a reverse proxy there must pass the `Host` header on unchanged, because it is signed:

```toml
[photos]
provider = "seaweedfs"
bucket = "photos"
endpoint = "http://seaweedfs:8333"
public_endpoint = "https://files.example.com"
access_key_id = "..."
secret_access_key = "..."
```

Google Cloud Storage, with an [HMAC key](https://cloud.google.com/storage/docs/authentication/hmackeys) of a service account:

```toml
[photos]
provider = "gcs"
bucket = "example-photos"
access_key_id = "GOOG1E..."
secret_access_key = "..."
```

Azure Blob Storage, with the name of the container, the name of the storage account and one of its account keys:

```toml
[photos]
provider = "azure"
bucket = "example-photos"
access_key_id = "exampleuploads"
secret_access_key = "..."
```

The endpoint is `https://<account>.blob.core.windows.net`. Set `endpoint` for another cloud or for Azurite, where it includes the account: `http://127.0.0.1:10000/devstoreaccount1`.

## Browser uploads

A browser asks the bucket for permission before it sends the `PUT`, so the bucket needs a CORS rule that names your site and every header of the presigned request. The rules below also cover the parts of a large file. Wasabi allows all sites by default.

For S3 and compatible providers, save this as `cors.json`:

```json
{
  "CORSRules": [
    {
      "AllowedOrigins": ["https://app.example.com"],
      "AllowedMethods": ["PUT"],
      "AllowedHeaders": ["content-type", "if-none-match", "x-amz-checksum-sha256"],
      "MaxAgeSeconds": 3600
    }
  ]
}
```

```sh
aws s3api put-bucket-cors --bucket example-photos --cors-configuration file://cors.json
```

Add `--endpoint-url` for a provider other than AWS. The settings pages of AWS and R2 take only the list inside `CORSRules`.

For Google Cloud Storage:

```json
[
  {
    "origin": ["https://app.example.com"],
    "method": ["PUT"],
    "responseHeader": ["content-type", "x-goog-if-generation-match", "x-goog-content-length-range"],
    "maxAgeSeconds": 3600
  }
]
```

```sh
gcloud storage buckets update gs://example-photos --cors-file=cors.json
```

For Azure, the rule applies to all containers of the storage account. You can also add it in the portal, under "Resource sharing (CORS)":

```sh
az storage cors add --account-name exampleuploads --services b --methods PUT \
  --origins https://app.example.com --allowed-headers content-type x-ms-blob-type --max-age 3600
```

## Permissions

Keep the bucket private. In a public one, everybody can open a file before it was checked, and the originals with metadata such as GPS positions. Serve files through your backend, or a CDN with signed URLs or cookies, once their upload has completed.

Use credentials that reach only the configured buckets. On AWS:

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

- `s3:ListBucket` is required. Without it S3 answers 403 instead of 404 for a missing file, and sous-files cannot tell that the file has not arrived.
- `s3:PutObject` is for the presigned uploads and for the [outputs](processing.md#outputs) of jobs, which are under `<key>.outputs/`. If you limit it to some keys, include these.
- `s3:ListMultipartUploadParts` and `s3:AbortMultipartUpload` are needed only for [multipart uploads](#multipart-uploads).
- A bucket policy that demands `if-none-match` for every `PUT` refuses outputs, because a repeated job replaces them. It also refuses parts, unless it [exempts them](https://docs.aws.amazon.com/AmazonS3/latest/userguide/conditional-writes-enforce.html).
- `s3:GetObjectVersion` is needed only for buckets with versioning.
- A bucket encrypted with your own KMS key also needs `kms:Decrypt` and `kms:GenerateDataKey` on that key.

On Google Cloud Storage, give the service account the role `roles/storage.objectUser` on the bucket. Elsewhere, use a key with read, write, list and delete access to the bucket.

### Account key of Azure

An account key cannot be limited: whoever has it can read, change and delete everything in the storage account. To limit the damage:

- use a storage account of its own for the uploads, with nothing else in it,
- pass the key in a file, with `SOUS_FILES_BUCKETS_FILE`, and give it to nothing else,
- replace it regularly. An account has two keys for this: configure the second one, restart all nodes, wait until the URLs signed with the first one have expired, and then regenerate the first one. That ends all URLs signed with it at once, so do it immediately when a key has leaked.

The URLs that clients get cannot read, change or delete anything. They can create the one file they are for, and snapshots of it. The setting "Allow storage account key access" of the storage account must stay on, or Azure refuses every request.

## Versioned buckets

Deleting a rejected file hides it, but its bytes remain as an old version, and so do those of a replaced file or output. Add a lifecycle rule that removes old versions. B2 keeps all versions by default; choose "Keep only the last version of the file" in the bucket's lifecycle settings.

Azure has two settings of the storage account that keep deleted files. With versioning, add a lifecycle rule that deletes previous versions. With soft delete, a deleted file costs money until its retention period ends, and then disappears by itself. Neither gets in the way of sous-files.
