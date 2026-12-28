---
title: Processing
description: Recipes that make thumbnails, convert images, video and audio, prepare video for streaming, and find out dimensions and duration.
order: 3
---

sous-files can run jobs on a verified file with ffmpeg, and stores what they make in the same bucket. It makes thumbnails, converts images, video and audio, and prepares video for streaming. It can also only [find out](#only-examine-files) the dimensions, duration and codecs of a file.

## Turn it on

Processing starts with a recipe. Write your recipes into a file, name it in `SOUS_FILES_RECIPES_FILE`, and restart every node:

```toml
[[recipe]]
name = "photo"
match = ["image/*"]

[[recipe.job]]
name = "thumbnail"
kind = "thumbnail"
format = "webp"
sizes = [320, 1280]

[[recipe.job]]
name = "web"
kind = "convert"
format = "avif"

[[recipe]]
name = "film"
match = ["video/*"]

[[recipe.job]]
name = "poster"
kind = "thumbnail"
format = "jpeg"
sizes = [640]

[[recipe.job]]
name = "stream"
kind = "hls"
resolutions = [1080, 720, 360]

# Has no match, so it runs only when a request names it.
[[recipe]]
name = "avatar"

[[recipe.job]]
name = "square"
kind = "thumbnail"
format = "jpeg"
sizes = [128]
fit = "cover"
```

The Docker image contains ffmpeg. Outside of it, `ffmpeg` and `ffprobe` must be in the `PATH`. The image has version 9.1, and 7.1 is too old. A node that has recipes and runs jobs does not start without them. [Configuration](../../reference/configuration/) lists the variables for limits, and the bucket credentials need [write access](../storage/#permissions).

## Recipes

| Field | Meaning |
| --- | --- |
| `name` | Required and unique: 1 to 32 characters from `a-z`, `0-9`, `-` and `_`. `none` is reserved |
| `match` | Content types to run on, such as `image/png` or `image/*` |
| `[[recipe.job]]` | One table for each job, at least one |

An upload gets its recipe when it is created:

- By default it is the first recipe, in the order of the file, whose `match` fits the `content_type` of the upload.
- The request can name another one in [`recipe`](../../reference/api/#create-an-upload). It must support the `content_type`, but its `match` does not matter.
- `"recipe": "none"` skips processing.

A pattern stands only for the types in the [table below](#conversions). `image/*` therefore does not match SVG, and such an upload completes without processing.

The jobs are created when the upload completes, from the recipe as it is configured then. Later changes do not affect them, but you can [process the file again](#process-files-again). While a recipe is missing from the configuration, the uploads that need it do not complete, so keep it until they have ended.

A node refuses to start when a recipe asks for something that cannot work, for example a `match` that fits no supported type, or a video made from a photo.

## Jobs

| Field | Meaning |
| --- | --- |
| `name` | Required and unique in the recipe, with the same characters as above. It is part of the [output names](#outputs) |
| `kind` | `thumbnail`, `convert`, `hls` or `probe` |
| `format` | For `thumbnail` and `convert`: the [format](#conversions) to make |
| `sizes` | For `thumbnail`: 1 to 10 different numbers from 16 to 8192 |
| `fit` | For `thumbnail`, optional: `contain` (default) or `cover` |
| `quality` | For `thumbnail` and `convert` to `jpeg`, `webp` or `avif`, optional: a [quality](#images) from 1 to 100, by default 80 |
| `resolutions` | For `hls`: 1 to 6 different numbers from 144 to 2160 |

A kind needs all of its fields that are not optional, and accepts no others.

- **`thumbnail`** makes one image for each size, in pixels. `fit` says what the size means:
  - `contain` shows the whole picture. The size limits the longer side, and the shorter one follows.
  - `cover` makes a square, for example for an avatar. It shows the center of the picture, and what is beyond the square on the longer side is cut off.

  An image is never enlarged. With `cover`, a photo of 300x200 therefore gives a square of 128x128 for the size 128, and one of 200x200 for the size 640.
- **`convert`** makes one file with the resolution of the original.
- **`hls`** makes a [stream](#streaming) in several resolutions, between which a player changes with the speed of the connection.
- **`probe`** makes no file, and only [examines](#only-examine-files) the original. It has no other fields.

With several nodes, [upgrade all of them](../hosting/#upgrade) before you use `fit` or `quality` for the first time.

### Only examine files

Every job that can read a file fills [`file.media`](../../reference/api/#read-an-upload) with its dimensions, duration and codecs. If you need nothing else, for example because your app shows the originals, use a `probe`:

```toml
[[recipe]]
name = "inspect"
match = ["image/*", "video/*", "audio/*"]

[[recipe.job]]
name = "media"
kind = "probe"
```

It supports every type in the [table below](#conversions), stores nothing in the bucket, and its `outputs` are empty. In a recipe with other jobs it adds nothing to `file.media`.

A probe also tells whether other jobs could use the file. It fails with `invalid_file` when the file is damaged or has a codec that is [not supported](#codecs), and with `limit_exceeded` when the file is beyond the [limits](#limits). A GIF has only the limits of an image, so its conversion to video can still fail with `limit_exceeded`. A probe decodes an image completely, but only the first frame of a GIF, the first readable picture of a video, and the first readable sound of an audio file. It does not notice damage after that, or in the sound of a video.

With several nodes, [upgrade all of them](../hosting/#upgrade) before you add the first `probe` to the recipes.

## Conversions

| Input | `content_type` | `thumbnail` | `convert` to | `hls` |
| --- | --- | --- | --- | --- |
| JPEG | `image/jpeg` | yes | images | no |
| PNG | `image/png` | yes | images | no |
| WebP | `image/webp` | yes | images | no |
| AVIF | `image/avif` | yes | images | no |
| HEIC | `image/heic`, `image/heif` | yes | images | no |
| GIF | `image/gif` | yes | images, video | no |
| MP4 | `video/mp4` | yes | images, video, audio | yes |
| MOV | `video/quicktime` | yes | images, video, audio | yes |
| WebM | `video/webm` | yes | images, video, audio | yes |
| MKV | `video/x-matroska`, `video/matroska` | yes | images, video, audio | yes |
| MP3 | `audio/mpeg`, `audio/mp3` | no | audio | no |
| M4A | `audio/mp4`, `audio/m4a`, `audio/x-m4a` | no | audio | no |
| Opus | `audio/ogg`, `audio/opus` | no | audio | no |
| FLAC | `audio/flac`, `audio/x-flac` | no | audio | no |
| WAV | `audio/wav`, `audio/x-wav`, `audio/wave`, `audio/vnd.wave` | no | audio | no |

### Codecs

A video or audio file is a container, and the codec inside decides whether sous-files can read it:

| Input | Video | Sound |
| --- | --- | --- |
| MP4, MOV | H.264, HEVC, AV1, VP9, MPEG-4, H.263, ProRes, DNxHD, Motion JPEG | AAC, ALAC, MP3, Opus, FLAC, AC-3, E-AC-3, PCM |
| WebM | VP8, VP9, AV1, H.264, HEVC | Opus, Vorbis, AAC, PCM (32-bit float) |
| MKV | H.264, HEVC, AV1, VP8, VP9, MPEG-4, ProRes, Motion JPEG | AAC, ALAC, MP3, Opus, Vorbis, FLAC, AC-3, E-AC-3, PCM |
| MP3 | | MP3 |
| M4A | | AAC, ALAC, Opus, FLAC, AC-3, E-AC-3 |
| Opus | | Opus, Vorbis |
| FLAC | | FLAC |
| WAV | | PCM |

Another codec fails the job as `invalid_file`, and `message` names it. An image of a video needs only the codec of the picture, everything else needs both.

- **One video track and one audio track** are used: the default ones of the file, or else the first. A track with a codec from the table goes before one without.
- **The sound that Chrome records** is often `audio/webm`, which has no conversions. Upload it as `video/webm` to convert it to audio.
- **Cover art, subtitles, time codes and other data** are ignored. An audio file therefore never has a picture. A `video/*` file with only sound can be converted to audio, but a thumbnail of it fails with `missing_track`.

### Images

A `thumbnail` has one of these formats, too.

| `format` | File | `content_type` | Transparency | Longest side |
| --- | --- | --- | --- | --- |
| `jpeg` | `.jpg` | `image/jpeg` | Shown on white | 65,500 pixels |
| `png` | `.png` | `image/png` | Kept | no limit |
| `webp` | `.webp` | `image/webp` | Kept | 16,383 pixels |
| `avif` | `.avif` | `image/avif` | Kept | 65,535 pixels |

- **Animated GIFs** become a still image of their first frame, or a video. An animated WebP is refused as `invalid_file`.
- **An image of a video** shows the frame at one tenth of the duration, because many videos begin with black. If that frame cannot be read, it is the next one that can. If there is none, or the frame takes too long to reach, it is the first readable one of the video.
- **Orientation** is applied, so an output needs no EXIF data to be shown upright.
- **Metadata** such as EXIF, GPS position and camera is removed. The original keeps it.
- **Colors** look as in the original, also for a photo in a wide color space. A photo in CMYK can come out too vivid. An HDR video gives images with normal colors (SDR).
- **Transparency** of a video is kept only from ProRes, not from WebM.
- **Pixels that are not square**, as on a DVD, become square by making one side longer: 720x576 in 16:9 gives 1024x576.
- **Quality** is 80 of 100, unless the job has another `quality`. The same number looks about the same in JPEG, WebP and AVIF. 100 is the best that sous-files makes, but not without loss, and gives files 2 to 4 times as large as 80. An AVIF then also takes up to twice as long. JPEG has only about 30 steps, so neighboring numbers can give the same file. PNG has no loss, but 8 bits per color, and accepts no `quality`.

### Video

| `format` | File | `content_type` | Codecs |
| --- | --- | --- | --- |
| `mp4` | `.mp4` | `video/mp4` | H.264 and AAC |
| `webm` | `.webm` | `video/webm` | VP9 and Opus |

- **Colors** become normal ones (SDR) with 8 bits, also those of an HDR video. Transparent parts of a GIF are shown on white.
- **Frame rate** is constant afterwards. A screen recording that pauses shows the same picture for that time, so its length does not change. A recording with irregular times gets its average rate. If its pictures come much faster at some times than at others, it gets 60 frames per second, or the highest allowed rate if that is lower, so that its motion stays smooth.
- **Resolution** stays, but a side with an odd number of pixels loses one.
- **Quality** is fixed. A video gets as many bits as its content needs, up to a limit that grows with resolution and frame rate: 1.6 Mbit/s for 360p, 4.5 for 720p, 8 for 1080p and 23 for 4K with 30 frames per second, and 1.4 times as much with 60. A long video gets fewer, so that the file stays below 5000 MiB, the most that Azure can store at once.
- **Interlaced video**, as from old cameras and TV, keeps its stripes.
- **Metadata** and chapters are removed. The original keeps them.

An MP4 starts to play before it has loaded completely.

### Audio

| `format` | File | `content_type` | Codec |
| --- | --- | --- | --- |
| `mp3` | `.mp3` | `audio/mpeg` | MP3 |
| `aac` | `.m4a` | `audio/mp4` | AAC |
| `opus` | `.opus` | `audio/ogg` | Opus |
| `flac` | `.flac` | `audio/flac` | FLAC |
| `wav` | `.wav` | `audio/wav` | PCM with 16 bits |

- **MP3, AAC and Opus**, also in a video, are mono or stereo with 44.1 or 48 kHz. Surround sound becomes stereo.
- **FLAC and WAV** keep the channels and the sample rate. FLAC keeps up to 24 bits if the original has no loss, otherwise it gets 16.
- **Metadata**, such as title and artist, and cover art are removed. The original keeps them.
- **Sound that starts later than the picture** of a video starts at once in the audio file, so that file is shorter than the video.

A job that makes audio from a video without sound fails with `missing_track`.

### Streaming

An `hls` job makes a stream that browsers and apps can play, on Safari directly and elsewhere with a library such as [hls.js](https://github.com/video-dev/hls.js). Give the player the address of `master.m3u8`. The segments are fragmented MP4 files of 6 seconds with H.264 and AAC.

A resolution limits the shorter side of the picture, so `720` stands for 1280x720 or, in portrait format, for 720x1280. A video is never enlarged. Of the resolutions that are not below its own, only the smallest is made, in the size of the video: one of 1066x600 with `[1080, 720, 360]` gives `720` with 1066x600, and `360` with 640x360.

`master.m3u8` lists the resolutions in the order of the recipe. Many players start with the first one, so begin with the one that most of your viewers can load at once.

Picture and sound both last as long as the file says. If the picture ends first, its last frame stays, and silence is added where sound is missing. A stream has at least 10 frames per second, for the same reason: every segment needs both. Otherwise its [frame rate](#video) is that of a converted video.

The player needs read access to all files of the job, and on another domain than that of your app also a CORS rule that allows `GET`. A [download URL](../../reference/api/#download-a-file) is not enough: it works for one file, and the playlists name the others without a signature. For a private stream, use a CDN with signed cookies, or a proxy in your backend that checks the user and passes on only the folder of the job.

## Outputs

Outputs are stored next to the original, under names that never change:

| Job | Key | For `ann/cat.png` |
| --- | --- | --- |
| `thumbnail` | `<key>.outputs/<job>/<size>.<extension>` | `ann/cat.png.outputs/thumbnail/320.webp` |
| `convert` | `<key>.outputs/<job>/file.<extension>` | `ann/cat.png.outputs/web/file.avif` |
| `hls` | `<key>.outputs/<job>/master.m3u8` | `ann/dog.mp4.outputs/stream/master.m3u8` |
| | `<key>.outputs/<job>/<resolution>.m3u8` | `ann/dog.mp4.outputs/stream/720.m3u8` |
| | `<key>.outputs/<job>/<resolution>_init.mp4` | `ann/dog.mp4.outputs/stream/720_init.mp4` |
| | `<key>.outputs/<job>/<resolution>_<number>.m4s` | `ann/dog.mp4.outputs/stream/720_00000.m4s` |

`<size>` is the configured size, also when the image is smaller. The keys, with the size and dimensions of each file, are in the [answers](../../reference/api/#read-an-upload) and [events](../webhooks/#job-events). An upload cannot use such a key itself.

Only the playlists of a stream are in `outputs`, because an hour in three resolutions has 1800 other files. Those are stored before the playlists, and `master.m3u8` comes last, so a stream that has it is complete. The playlists name their files without a folder, so you can serve them from anywhere.

- A repeated attempt or a [retry](../../reference/api/#retry-a-job) replaces the outputs of the job.
- [Deleting the upload](../../reference/api/#delete-an-upload) deletes the original and everything under `<key>.outputs/`. If you delete files in the bucket yourself, delete both. After a `probe` there is only the original.
- After a failed job, some of its files may be in the bucket. Use only those listed in `outputs`.

## Process files again

After you have changed a recipe or added one, the files that you already have keep their old outputs until you ask for new ones:

- **A completed upload:** [`POST /v1/uploads/{id}/process`](../../reference/api/#process-a-file-again) runs a recipe on its file, without a new upload. [List the uploads](../../reference/api/#list-uploads-jobs-and-events) of a bucket, or the jobs that failed, to find the IDs, and skip uploads with a `deleted_at` or with a `content_type` that the recipe does not support.
- **A file that sous-files does not know:** [`POST /v1/uploads/import`](../../reference/api/#import-a-file) creates an upload for a file in one of your buckets and runs a recipe on it. The file itself is never changed.

Change the recipes and restart every node before you send the first request. A node that still has the old recipe would create the jobs of that one.

The new outputs replace the old ones under the same keys, so your URLs stay the same. This has consequences:

- **A CDN or a browser may show the old file** for as long as it is cached. Clear the cache of the CDN when `file.ready` arrives, or add something that changes to the URLs in your app, such as `?v=2`. If you need the old and the new files side by side, give the job another name.
- **While the job runs, old and new files can be mixed,** because each one is replaced when it is made. For a stream this can disturb a player that has already started.
- **Stale outputs, which the job no longer makes, stay in the bucket,** for example those of a size that you removed or of another format. They are no longer in `outputs` and get no [download URL](../../reference/api/#download-a-file), but a URL of your own still finds them. [Deleting the upload](../../reference/api/#delete-an-upload) deletes them too.
- **If the new job fails,** the upload has no `outputs` for this name, although old files may still be there. [Retry](../../reference/api/#retry-a-job) it, or process the file again.

The jobs of many files wait in the same queue as those of new uploads, in the order in which you asked for them. To keep new uploads fast, process old files in small groups, and send the next one when `file.ready` has arrived for the last.

## Failures

A failed attempt is repeated after 10 seconds and then after a minute. After the third one the job fails. These failures are final at once: `invalid_file`, `limit_exceeded`, `missing_track` and `file_changed`.

| `error.code` | Meaning | What to do |
| --- | --- | --- |
| `invalid_file` | The file is damaged, is not what its content type says, or has a codec that is [not supported](#codecs) | Upload another file |
| `limit_exceeded` | The file is beyond a [limit](#limits), or the picture is longer than the [format](#images) can be. `message` says which | For a limit, raise it and retry. For a side that is too long, change the recipe and [process the file again](#process-files-again) |
| `missing_track` | The job needs a picture or sound, and the file has none | [Run another recipe](#process-files-again) on such files |
| `file_changed` | The verified file was replaced, archived or deleted | Upload it again under a new key, or restore the archived file and [retry](../../reference/api/#retry-a-job) the job |
| `conversion_failed` | ffmpeg failed, took too long or ran out of memory, three times | Retry. If it fails again, look at the [limits](#limits) |
| `interrupted` | The node stopped during the last of the three attempts, for example because it ran out of memory | Look at the logs of the nodes before you retry |
| `unavailable` | The bucket, the temporary disk or ffmpeg did not work for 24 hours | Solve the cause, then retry |
| `upload_deleted` | The [upload was deleted](../../reference/api/#delete-an-upload) before the job ended | Nothing. The job cannot be retried |

While the bucket or the disk does not work, the job stays `pending` and is tried again, at least every 15 minutes. This does not count as an attempt.

A failed job does not affect the others or the upload, which stays `completed`. [Retry](../../reference/api/#retry-a-job) it through the API.

When many jobs failed for one cause, such as a limit that was too low, solve it and get the jobs with [`GET /v1/jobs?status=failed`](../../reference/api/#list-uploads-jobs-and-events). Look at the `error.code` of each to decide which ones to retry.

## Limits

[Configuration](../../reference/configuration/) has the variables and their defaults.

- **Pixels** are checked before the image is converted, because a small file can hold a huge image. Conversions need memory for every pixel, about 80 bytes in the worst case, and 100 MiB more. Change `SOUS_FILES_IMAGE_MEMORY_BYTES` together with `SOUS_FILES_MAX_IMAGE_PIXELS`.
- **Duration and frame rate** are checked before a video or its sound is converted. An image of a video has no such limit. The frame rate is the average, and half a frame per second more is accepted.
- **Memory and time** are limited for each run of ffmpeg. The [table below](#what-a-video-needs) says what a video needs.
- **Threads** are not. A large HEIC image needs about 200, so do not limit the container to fewer than 256 for each image job, for example with `--pids-limit`.
- **Jobs at the same time** are limited for each node, separately for those that make images and those that make video or audio. A poster therefore never waits for an hour of encoding.
- **A `probe`** runs next to the jobs that make images, with their memory and time. For a video or audio file it has the limits of a conversion for pixels, duration and frame rate, such as `SOUS_FILES_MAX_VIDEO_PIXELS`.
- **Jobs of one owner** are not limited. Those of a bucket run in the order in which they were created, and the [limits for waiting uploads](../../reference/configuration/#api-keys) do not count them. One owner with many long videos therefore delays the videos of all others. If you do not know your users, limit in your backend how much each of them may send.
- **Memory of the machine:** ffmpeg can use up to `SOUS_FILES_IMAGE_JOBS` times `SOUS_FILES_IMAGE_MEMORY_BYTES` plus `SOUS_FILES_VIDEO_JOBS` times `SOUS_FILES_VIDEO_MEMORY_BYTES`, in addition to the memory of the node itself. With the defaults that is 12 GiB, but only while it converts two images of 50 megapixels and a 4K video at once. If your machine has less, lower one of the limits: a node that runs out of memory is stopped by the system.

### What a video needs

Measured on a virtual machine with 6 fast cores (Apple M5). A small server can be several times slower.

| Original | Memory | An hour to MP4 | To WebM | To a stream in 3 or 4 resolutions |
| --- | --- | --- | --- | --- |
| 1080p, 30 frames per second | up to 0.6 GiB | 9 to 18 minutes | 16 to 26 minutes | 13 to 21 minutes |
| 4K, 60 frames per second | up to 1.9 GiB | 1.5 hours | 1.7 hours | 2 hours |
| 4K HDR, 60 frames per second | up to 2.2 GiB | 2.7 hours | 3.1 hours | 3.2 hours |

- **The default time limit is too short for the longest 4K videos.** Such a job fails after three attempts, each as long as the limit. If you expect them, raise `SOUS_FILES_VIDEO_TIMEOUT_SECONDS`. If not, lower `SOUS_FILES_MAX_VIDEO_SECONDS` or `SOUS_FILES_MAX_VIDEO_PIXELS`, and they are refused at once.
- **The default memory limit is enough for every picture within the other limits.** The largest run needed 3 GiB, for a stream in six resolutions. If you lower it, lower `SOUS_FILES_MAX_VIDEO_PIXELS` too.
- **Sound that starts very late, or pauses for very long, needs more memory,** because ffmpeg makes all the silence at once. An hour of it takes about 1.7 GiB in stereo and 5 GiB with six channels.
- **An hour of a stream** can need 24 GB on the temporary disk in 2160, 1080, 720 and 360 lines with 60 frames per second, and 6.5 GB in 1080, 720 and 360 lines with 30. Usually it is less than half.

### Temporary disk

A job downloads the original to `SOUS_FILES_TEMP_DIR` and writes its outputs there before it stores them. The disk needs room for the originals and outputs of all jobs that a node has taken, which are at most twice `SOUS_FILES_IMAGE_JOBS` plus twice `SOUS_FILES_VIDEO_JOBS` for each bucket. If it is full, the jobs wait. A file that was [sent in parts](../../reference/api/#send-a-large-file-in-parts) can be far larger than 5 GiB, so set `max_file_bytes` of the [bucket](../../reference/configuration/#buckets) to what the disk can hold.

Put it on another disk than the database, which stops working when its disk is full. Everything is deleted when the job ends. After a crash, the next node that starts with the same directory deletes what is left.

Every node that runs jobs needs this directory, even without recipes. A container with a read-only file system therefore needs a volume or a `tmpfs` for it. A `tmpfs` takes its space from the memory, so give it a size, such as `--tmpfs /tmp:size=4g`. sous-files limits each file that ffmpeg writes, but not how many.

## Separate nodes

By default every node does everything. To keep conversions from slowing down the API, run nodes with [different roles](../../reference/configuration/#roles).

## Security

ffmpeg reads files that anybody may have sent, so it runs as a separate process with as few rights as possible:

- It has no network, and gets none of the node's secrets.
- Memory, CPU time, file size and open files are limited.
- It reads only the format that the content type stands for. The ffmpeg of the image is built without the formats that sous-files does not need.
- It can read only installed programs, their libraries and the files of its job. This needs Landlock in the Linux kernel; without it, ffmpeg can read and change every file that the node can, and a node with recipes logs a warning when it starts.

On macOS only the limits, without that for memory, and the empty environment apply. Use it for development, not for files of strangers.
