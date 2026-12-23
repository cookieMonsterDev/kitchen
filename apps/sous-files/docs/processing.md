# Processing

sous-files can run jobs on a verified file with ffmpeg, and stores what they make in the same bucket. It makes thumbnails and converts still images; video and audio are not supported yet.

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

# Has no match, so it runs only when a request names it.
[[recipe]]
name = "avatar"

[[recipe.job]]
name = "square"
kind = "thumbnail"
format = "jpeg"
sizes = [128]
```

The Docker image contains ffmpeg. Outside of it, `ffmpeg` and `ffprobe` must be in the `PATH`. The image has version 9.1, and 7.1 is too old. A node that has recipes and runs jobs does not start without them. [Configuration](configuration.md) lists the variables for limits, and the bucket credentials need [write access](storage.md#permissions).

## Recipes

| Field | Meaning |
| --- | --- |
| `name` | Required and unique: 1 to 32 characters from `a-z`, `0-9`, `-` and `_`. `none` is reserved |
| `match` | Content types to run on, such as `image/png` or `image/*` |
| `[[recipe.job]]` | One table for each job, at least one |

An upload gets its recipe when it is created:

- By default it is the first recipe, in the order of the file, whose `match` fits the `content_type` of the upload.
- The request can name another one in [`recipe`](api.md#create-an-upload). It must support the `content_type`, but its `match` does not matter.
- `"recipe": "none"` skips processing.

A pattern stands only for the types in the [table below](#conversions). `image/*` therefore does not match SVG, and such an upload completes without processing.

The jobs are created when the upload completes, from the recipe as it is configured then. Later changes do not affect them. While a recipe is missing from the configuration, the uploads that need it do not complete, so keep it until they have ended.

A node refuses to start when a recipe asks for something that cannot work, for example a `match` that fits no supported type.

## Jobs

| Field | Meaning |
| --- | --- |
| `name` | Required and unique in the recipe, with the same characters as above. It is part of the [output names](#outputs) |
| `kind` | `thumbnail` or `convert` |
| `format` | `jpeg`, `png`, `webp` or `avif` |
| `sizes` | Only for `thumbnail`, and required there: 1 to 10 different numbers from 16 to 8192 |

- **`thumbnail`** makes one image for each size. The size limits the longer side in pixels, and the shorter one follows. An image is never enlarged.
- **`convert`** makes one image with the resolution of the original.

## Conversions

Both kinds of job read every input and write every format:

| Input | `content_type` |
| --- | --- |
| JPEG | `image/jpeg` |
| PNG | `image/png` |
| WebP | `image/webp` |
| AVIF | `image/avif` |
| HEIC | `image/heic`, `image/heif` |
| GIF | `image/gif` |

| `format` | File | `content_type` | Transparency | Longest side |
| --- | --- | --- | --- | --- |
| `jpeg` | `.jpg` | `image/jpeg` | Shown on white | 65,500 pixels |
| `png` | `.png` | `image/png` | Kept | no limit |
| `webp` | `.webp` | `image/webp` | Kept | 16,383 pixels |
| `avif` | `.avif` | `image/avif` | Kept | 65,535 pixels |

- **Animated GIFs** become a still image of their first frame. An animated WebP is refused as `invalid_file`.
- **Orientation** is applied, so an output needs no EXIF data to be shown upright.
- **Metadata** such as EXIF, GPS position and camera is removed. The original keeps it.
- **Colors** look as in the original, also for a photo in a wide color space. A photo in CMYK can come out too vivid.
- **Quality** is fixed: 80 of 100 for WebP and about the same for JPEG and AVIF. PNG has no loss, but 8 bits per color.

## Outputs

Outputs are stored next to the original, under names that never change:

| Job | Key | For `ann/cat.png` |
| --- | --- | --- |
| `thumbnail` | `<key>.outputs/<job>/<size>.<extension>` | `ann/cat.png.outputs/thumbnail/320.webp` |
| `convert` | `<key>.outputs/<job>/file.<extension>` | `ann/cat.png.outputs/web/file.avif` |

`<size>` is the configured size, also when the image is smaller. The keys, with the size and dimensions of each file, are in the [answers](api.md#read-an-upload) and [events](webhooks.md#job-events). An upload cannot use such a key itself.

- A repeated attempt or a [retry](api.md#retry-a-job) replaces the outputs of the job.
- sous-files never deletes outputs. When you delete the original, delete everything under `<key>.outputs/` as well.
- After a failed job, some of its files may be in the bucket. Use only those listed in `outputs`.

## Failures

A failed attempt is repeated after 10 seconds and then after a minute. After the third one the job fails. These failures are final at once: `invalid_file`, `limit_exceeded` and `file_changed`.

| `error.code` | Meaning | What to do |
| --- | --- | --- |
| `invalid_file` | The file is damaged, or is not what its content type says | Upload another file |
| `limit_exceeded` | The image has more pixels than [allowed](#limits), or is longer than the [format](#conversions) can be. `message` says which | For too many pixels, raise the limit and retry. For a side that is too long, change the recipe and upload the image under a new key |
| `file_changed` | The verified file was replaced or deleted | Upload it again under a new key |
| `conversion_failed` | ffmpeg failed, took too long or ran out of memory, three times | Retry. If it fails again, look at the [limits](#limits) |
| `interrupted` | The node stopped during the last of the three attempts, for example because it ran out of memory | Look at the logs of the nodes before you retry |
| `unavailable` | The bucket, the temporary disk or ffmpeg did not work for 24 hours | Solve the cause, then retry |

While the bucket or the disk does not work, the job stays `pending` and is tried again, at least every 15 minutes. This does not count as an attempt.

A failed job does not affect the others or the upload, which stays `completed`. [Retry](api.md#retry-a-job) it through the API.

## Limits

[Configuration](configuration.md) has the variables and their defaults.

- **Pixels** are checked before the image is decoded, because a small file can hold a huge image. Conversions need memory for every pixel, about 50 bytes in the worst case. Change `SOUS_FILES_IMAGE_MEMORY_BYTES` together with `SOUS_FILES_MAX_IMAGE_PIXELS`.
- **Memory and time** are limited for each run of ffmpeg.
- **Threads** are not. A large HEIC image needs about 200, so do not limit the container to fewer than 256 for each image job, for example with `--pids-limit`.
- **Jobs at the same time** are limited for each node. ffmpeg can then use up to `SOUS_FILES_IMAGE_JOBS` times `SOUS_FILES_IMAGE_MEMORY_BYTES`, in addition to the memory of the node itself. With the defaults that is 5 GiB, but only while it converts two images of 50 megapixels. If your machine has less, lower one of the limits: a node that runs out of memory is stopped by the system.

### Temporary disk

A job downloads the original to `SOUS_FILES_TEMP_DIR` and writes its outputs there before it stores them. The disk needs room for the originals and outputs of all jobs that a node has taken, which are at most twice `SOUS_FILES_IMAGE_JOBS` for each bucket. If it is full, the jobs wait.

Put it on another disk than the database, which stops working when its disk is full. Everything is deleted when the job ends. After a crash, the next node that starts with the same directory deletes what is left.

Every node that runs jobs needs this directory, even without recipes. A container with a read-only file system therefore needs a volume or a `tmpfs` for it. A `tmpfs` takes its space from the memory, so give it a size, such as `--tmpfs /tmp:size=4g`. sous-files limits each file that ffmpeg writes, but not how many.

## Separate nodes

By default every node does everything. To keep conversions from slowing down the API, run nodes with [different roles](configuration.md#roles).

## Security

ffmpeg reads files that anybody may have sent, so it runs as a separate process with as few rights as possible:

- It has no network, and gets none of the node's secrets.
- Memory, CPU time, file size and open files are limited.
- It reads only the format that the content type stands for. The ffmpeg of the image is built without the formats that sous-files does not need.
- It can read only installed programs, their libraries and the files of its job. This needs Landlock in the Linux kernel; without it, ffmpeg can read and change every file that the node can, and a node with recipes logs a warning when it starts.

On macOS only the limits, without that for memory, and the empty environment apply. Use it for development, not for files of strangers.
