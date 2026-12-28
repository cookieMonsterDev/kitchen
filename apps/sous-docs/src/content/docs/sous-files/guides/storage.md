---
title: Storage
description: What sous-files needs from a bucket at any provider, and how the providers differ.
order: 1
---

Clients upload directly to your bucket with a presigned `PUT`. The URL is valid only for the promised size and content type, except at [Azure](../../providers/azure-blob-storage/#what-differs-from-s3). Depending on the provider, it also enforces the checksum and refuses to replace an existing file. A large file can be sent in [parts](#multipart-uploads).

Buckets are configured by alias in [`SOUS_FILES_BUCKETS`](../../reference/configuration/#buckets). This page has what is common to all providers. The page of each one has its settings and commands.

## Providers

| Provider | `provider` | `endpoint` | `region` | Create-only `PUT` | SHA-256 enforced | File version | Tested |
| --- | --- | --- | --- | --- | --- | --- | --- |
| [Amazon S3](../../providers/amazon-s3/) | `aws` | from the region | required | yes | yes | version ID | no |
| [Cloudflare R2](../../providers/cloudflare-r2/) | `r2` | required | `auto` | yes | yes | ETag | no |
| [Google Cloud Storage](../../providers/google-cloud-storage/) | `gcs` | `https://storage.googleapis.com` | `auto` | yes | no | generation | no |
| [Azure Blob Storage](../../providers/azure-blob-storage/) | `azure` | from the account | not allowed | yes | no | version ID | only a local server for tests |
| [Backblaze B2](../../providers/backblaze-b2/) | `b2` | from the region | required | no | no | version ID | no |
| [DigitalOcean Spaces](../../providers/digitalocean-spaces/) | `spaces` | from the region | required | no | sent, effect undocumented | ETag | no |
| [Wasabi](../../providers/wasabi/) | `wasabi` | from the region | required | no | sent, documented only for the console | version ID | no |
| [SeaweedFS](../../providers/seaweedfs/) | `seaweedfs` | required | `us-east-1` | yes | yes | version ID | yes |
| [Garage](../../providers/garage/) | `garage` | required | `garage` | no | yes | ETag | yes |
| [Ceph](../../providers/ceph/) | `ceph` | required | `us-east-1` | yes | sent, effect undocumented | version ID | no |

**Not tested** means never tried with a real account or server. Those rows follow the provider's documentation. The request signatures are checked against the published examples of AWS and Google. Azure publishes none, so its signature is checked against OpenSSL and Azurite, Microsoft's local server for tests.

- **Endpoint and region:** the table shows the defaults. Set `endpoint` or `region` to override them. The bucket name is always part of the URL path, not of the host name.
- **SHA-256:** when the provider does not report it for a stored file, sous-files downloads the file once to verify a promised checksum.
- **Other headers:** a client can add headers such as `Content-Disposition`, `Cache-Control` and `Content-Encoding` to its `PUT`. No URL forbids them, and sous-files does not look at them. A download has them too, unless you [replace them](#download-urls).
- **File version:** later reads name this version, so they never return other bytes. With an ETag, or in a bucket without versioning, a replaced file can no longer be read and counts as changed.

### Without create-only uploads

With Backblaze B2, Spaces, Wasabi and Garage, a `PUT` can replace a file until its URL expires, even after the upload has completed. sous-files refuses a key that is already taken when it creates an upload, but cannot take back a URL it has handed out. To limit the damage:

- use a new, unpredictable key for each upload,
- promise a checksum, so only the same bytes are accepted where SHA-256 is enforced,
- keep `SOUS_FILES_UPLOAD_URL_LIFETIME_SECONDS` short.

With create-only uploads, a URL works again once its file has been deleted, until it expires.

While an upload is waiting, its key belongs to sous-files. A file that something else stores there is verified like any other, and deleted when it does not match. After a rejection or a [deletion](../../reference/api/#delete-an-upload) this lasts until a minute after the [grace period](../../reference/configuration/) of the URL, and for a cancelled multipart upload at least until 11 minutes after the cancellation. Deleting an upload whose rejected file was kept removes the file that is at the key then, whoever stored it. Deleting an expired upload removes none.

## Multipart uploads

For a file that is [sent in parts](../../reference/api/#send-a-large-file-in-parts), sous-files starts a multipart upload at the provider and presigns a `PUT` for each part. The check joins the parts to the file once all are there.

| Provider | Joining refuses to replace a file |
| --- | --- |
| Amazon S3, Cloudflare R2, SeaweedFS, Azure | yes |
| Google Cloud Storage, Garage | no |
| Backblaze B2, Spaces, Wasabi, Ceph | not documented |

Only SeaweedFS, Garage and Azure's local server were tested.

- **Taken keys:** where joining can replace a file, it replaces one that something else stored at the key after the upload was created.
- **Late requests:** the URL of a part stops working when the parts are joined or deleted. It cannot replace the file, as the URL of a single `PUT` can at some providers.
- **Size of the parts:** the URL of a part is valid only for the size of that part, except at Azure and maybe at [Google Cloud Storage](../../providers/google-cloud-storage/#files-in-parts).
- **SHA-256:** the providers do not know it for a whole file that was sent in parts. To verify a promised checksum, sous-files downloads the file once.

### Unfinished uploads

sous-files deletes the parts of an upload that expires or is cancelled, except at Azure. Parts can stay behind when the bucket refuses that, or when the database is lost. They cost money but are missing from the list of files, so add a lifecycle rule. Its number of days must be longer than the [lifetime of the URLs and the grace period](../../reference/configuration/) together.

Most providers take the rule in the format of S3. Save it as `lifecycle.json`, and send it with the command on the page of your provider. That replaces all lifecycle rules of the bucket, so include those it already has:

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

## Download URLs

Your backend can ask for a [download URL](../../reference/api/#download-a-file) for a completed file or one of its outputs. sous-files signs it without a request to the bucket. The URL can replace three headers with which the file is stored, if the provider supports that:

| Provider | `filename`, `disposition` | `content_type` | `cache_control` |
| --- | --- | --- | --- |
| Amazon S3, Azure | yes | yes | yes |
| SeaweedFS, Garage | yes, tested | yes, tested | yes, tested |
| Ceph | in its source | in its source | in its source |
| Google Cloud Storage | yes | yes | not documented |
| Backblaze B2 | not documented | yes | yes |
| DigitalOcean Spaces | not documented | yes | not documented |
| Cloudflare R2, Wasabi | not documented | not documented | not documented |

**Not documented** means that sous-files signs the header, but the provider may ignore it or refuse the URL. **In its source** means that Ceph does not document it either, but its source code supports it. Neither was tested, so try it with your bucket first. A URL without these fields does not need that.

- **Replaced files:** when the provider reported a [version ID](#providers) for the file of the upload, the URL names it, so it never returns other bytes. Otherwise it returns the file that is at the key when it is used. The URL of an output always does that.
- **Long lifetimes:** a URL signed for S3 works for at most 7 days. sous-files has this limit at every provider, also at Azure. When you replace the access key of the bucket, all URLs signed with the old one end.
- **Scripts:** a link, an image or a video needs no CORS rule. To read a download with `fetch`, allow `GET` in the [rule of the bucket](#browser-uploads).

### HTML and SVG

A browser runs the scripts in an HTML page or an SVG image that it opens. With `inline`, or with neither `disposition` nor `filename`, a file of one user can then run scripts for another one, on the domain of the bucket. The check does not prevent this: it only compares a file with the promised type, and `text/html` or `image/svg+xml` can be promised.

- Use `"disposition": "attachment"` for everything that you need not show, and `inline` only for types that you know, such as images, video, audio and PDF.
- Never set `content_type` to `text/html` or `image/svg+xml` for a file of a user.
- Give the bucket, its [`public_endpoint`](#another-address-for-clients) or your CDN a domain of its own, not that of your app or a subdomain of it. Scripts there could otherwise reach cookies of your app.

## Another address for clients

A self-hosted server often has one address for sous-files and another one for clients. Set the second one as `public_endpoint`, which is used in presigned URLs:

```toml
endpoint = "http://seaweedfs:8333"
public_endpoint = "https://s3.example.com"
```

A reverse proxy there must pass the `Host` header on unchanged, because it is signed.

## Browser uploads

A browser asks the bucket for permission before it sends the `PUT`, so the bucket needs a CORS rule that names your site and every header of the presigned request. The rule also covers the parts of a large file.

Most providers take the rule in the format of S3. Save it as `cors.json`, and send it with the command on the page of your provider:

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

## Permissions

Keep the bucket private. In a public one, everybody can open a file before it was checked, and the originals with metadata such as GPS positions. Serve files with [download URLs](#download-urls), through your backend, or with a CDN that has signed URLs or cookies, once their upload has completed.

Use credentials that reach only the configured buckets, with the rights to read, write, list and delete. They also write the [outputs](../processing/#outputs) of jobs, which are under `<key>.outputs/`. [Deleting an upload](../../reference/api/#delete-an-upload) lists that folder to find them, and an [import](../../reference/api/#import-a-file) to make sure that it is empty.

The commands that set CORS, lifecycle rules and events need more rights than that. Run them with your own credentials, and never give those to sous-files.

## Versioned buckets

Deleting a file hides it, but its bytes remain as an old version, and so do those of a replaced file or output. Add a lifecycle rule that removes old versions. Until then, a [download URL](#download-urls) for the file of an upload still works after the deletion, because it names the version, but not longer than its lifetime. One for an output ends with the deletion.
