---
title: Azure Blob Storage
description: Connect a container of Azure Blob Storage, with its account key, CORS, events, and what differs from S3.
order: 4
---

> **Not tested with a real account yet**, only with [Azurite](#azurite) 3.38.0, Microsoft's local server for tests. This page follows the documentation of Azure.

Azure has other names and other rules than S3. The bucket is a container, the access key ID is the name of the storage account, and the secret is one of its two [account keys](#account-key):

```toml
[photos]
provider = "azure"
bucket = "example-photos"
access_key_id = "exampleuploads"
secret_access_key = "..."
```

The endpoint is `https://<account>.blob.core.windows.net`. Set `endpoint` for another cloud.

Use an account without a hierarchical namespace (Data Lake Storage). With one, clients have more ways to create files, and none of them was tested. Do not turn on immutability for single versions either: a client may then be able to lock its file, and nobody could delete a rejected one.

## Account key

An account key cannot be limited: whoever has it can read, change and delete everything in the storage account. To limit the damage:

- use a storage account of its own for the uploads, with nothing else in it,
- pass the key in a file, with `SOUS_FILES_BUCKETS_FILE`, and give it to nothing else,
- replace it regularly. An account has two keys for this: configure the second one, restart all nodes, wait until the URLs signed with the first one have expired, and then regenerate the first one. That ends all URLs signed with it at once, so do it immediately when a key has leaked.

The URLs that clients get to send a file cannot read, change or delete anything. They can create the one file they are for, and snapshots of it. A [download URL](../../reference/api/#download-a-file) can only read its one file. The setting "Allow storage account key access" of the storage account must stay on, or Azure refuses every request.

## Browser uploads

The rule applies to all containers of the storage account. You can also add it in the portal, under "Resource sharing (CORS)":

```sh
az storage cors add --account-name exampleuploads --services b --methods PUT \
  --origins https://app.example.com --allowed-headers content-type x-ms-blob-type --max-age 3600
```

## What differs from S3

- **Size, content type and checksum:** a URL signed with an account key enforces none of them, so a client can send any file. The check compares the file with the promise and deletes it when it does not match, as at every provider. To verify a promised checksum, sous-files downloads the file once. Until the URL expires, a client can also send blocks that never become a file. They take up space until Azure deletes them after a week.
- **Create-only:** the URL has only the right to create a file. When the key already has one, Azure answers `403` instead of the `409` or `412` of other providers.
- **Size of a `PUT`:** a single `PUT` and each part can have at most 4000 MiB, instead of 5 GiB elsewhere. The largest file has 1000 such parts.
- **Keys:** Microsoft advises against names in which a segment ends with a `.`.
- **Changes by your app:** in Azure the ETag changes with the metadata and properties of a file too. Without versioning, change them only after `file.ready`, or the jobs treat the file as changed.
- **Snapshots:** until its URL expires, a client can also make snapshots of its file. Azure refuses to delete a file that has some with `409`, unless the request has the header `x-ms-delete-snapshots: include`. Send it when your app deletes files. sous-files always does.
- **Files that cannot be checked:** a client can store its file in the archive tier, encrypt it with a key of its own, let Azure copy it from another place, or give it a time at which it disappears. The check rejects such a file as `unreadable` and deletes it, a copied one only if the copy is still running, because its content is not there yet. Azure refuses to delete such a file while the copy runs, which can take up to two weeks, and its key is taken until then. If you archive files with a lifecycle rule, leave sous-files a few days to check them first.

## Files in parts

Azure has no multipart uploads. The parts are blocks of the file. Their URLs work until they expire, but cannot change a file that has been joined, and a part that comes too late is never used.

Unfinished uploads need no lifecycle rule. Azure has no request to delete parts, and deletes them itself a week after the last one arrived.

## Deleted files

Two settings of the storage account keep deleted files. With versioning, add a lifecycle rule that deletes previous versions. With soft delete, a deleted file costs money until its retention period ends, and then disappears by itself. Neither gets in the way of sous-files.

## Bucket events

First [create the token](../../guides/bucket-events/#turn-them-on), which the examples use as `$token` or `<token>`.

```sh
az eventgrid event-subscription create --name sous-files \
  --source-resource-id "/subscriptions/<subscription-id>/resourceGroups/<group>/providers/Microsoft.Storage/storageAccounts/<account>" \
  --included-event-types Microsoft.Storage.BlobCreated \
  --subject-begins-with /blobServices/default/containers/<container>/ \
  --endpoint "https://files.example.com/v1/bucket-events/photos?token=$token"
```

sous-files must be running, because Event Grid asks it for permission first. Keep the Event Grid schema, which is the default, because sous-files does not read CloudEvents. If you turn on batches, allow at most 1000 events and 200 KB in one.

## Azurite

Its endpoint includes the account: `http://127.0.0.1:10000/devstoreaccount1`. Two things do not work there:

- **Versioning.** Azurite refuses the signature for a single version, so leave versioning off, or no upload completes. Reading a file by its version ID, also with a download URL, is therefore untested.
- **Files in parts.** Azurite 3.38.0 refuses the URLs of parts with `AuthorizationPermissionMismatch`. According to Azure's documentation, the right to create a file has been enough for them since version 2026-04-06 of its API, but Azurite still wants the right to overwrite. The tests therefore send the parts with a signature of their own.
