---
title: Introduction
description: What sous-files does, how an upload goes through it, and what it needs to run.
order: 1
---

sous-files is a self-hosted server that replaces the cloud functions apps use to confirm bucket uploads. It issues presigned URLs, detects and verifies the uploaded files, processes them with ffmpeg, and reports to your API through webhooks.

## How it works

1. Your backend [creates an upload](../../reference/api/#create-an-upload), with the ID of its own record of the file, and passes the presigned URL to the browser or app.
2. The client sends the file directly to your bucket.
3. sous-files finds the file, after your backend or the [bucket](../../guides/bucket-events/) reported it or by itself. It verifies the file, and tells your API with a [webhook](../../guides/webhooks/), which names your record.
4. If you configured a [recipe](../../guides/processing/), sous-files makes thumbnails, converts the file or prepares it for streaming, stores these outputs next to the file in your bucket, and sends another webhook. A recipe can also only find out the dimensions, duration and codecs of the file.
5. When a user wants the file or an output, your backend asks for a short-lived [download URL](../../reference/api/#download-a-file).

Files that were in the bucket before, and files whose recipe has changed, can be [processed](../../guides/processing/#process-files-again) without sending them again.

## What it needs

- A bucket at one of the [supported providers](../../guides/storage/#providers), or your own SeaweedFS, Garage or Ceph.
- One machine with a local disk. The database is a SQLite file, so no database server is needed, and [one node](../../reference/performance/) is enough for most apps. For nodes on several machines, use [PostgreSQL](../../guides/hosting/#use-several-machines).
- An endpoint in your backend that receives [webhooks](../../guides/webhooks/).

## Where to go next

- [Getting started](../getting-started/) runs it on your computer with a local bucket.
- [Hosting](../../guides/hosting/) runs it on a server.
- [Agent skills](../agent-skills/) teach a coding agent to do either.
- The [glossary](https://github.com/cookieMonsterDev/kitchen/blob/master/apps/sous-files/GLOSSARY.md) defines the terms used here.
