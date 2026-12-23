# sous-files

A self-hosted server that replaces the cloud functions apps use to confirm bucket uploads. It issues presigned URLs, detects and verifies the uploaded files, processes them with ffmpeg, and reports to your API through webhooks.

> **Status:** in development. This version starts, prepares its database and answers health checks. The upload API follows.

- [Configuration](docs/configuration.md)
- [Design decisions](docs/decisions.md)
- [Glossary](GLOSSARY.md)

## Run it

From the repository root:

```sh
SOUS_FILES_DATABASE_URL=sqlite:///tmp/sous-files.db cargo run -p sous-files
curl -i http://localhost:8080/health/ready
```

Or as a container, which includes ffmpeg:

```sh
docker build -f apps/sous-files/Dockerfile -t sous-files .
docker run -p 8080:8080 -v sous-files-data:/data \
  -e SOUS_FILES_DATABASE_URL=sqlite:///data/sous-files.db sous-files
```

The image runs as the non-root user `10001` and builds for `linux/amd64` and `linux/arm64`.

## Test it

```sh
cargo test -p sous-files                    # no services needed
apps/sous-files/scripts/test-e2e.sh         # everything, with SQLite and PostgreSQL
apps/sous-files/scripts/test-e2e.sh --image # the same, against the Docker image
```

The script needs Docker. It starts the pinned services of [`compose.test.yaml`](compose.test.yaml) and removes them afterwards.

## Licenses

The source of sous-files is under the [MIT License](../../LICENSE).

The Docker image also contains ffmpeg, built with `--enable-gpl` and libx264. That ffmpeg build is under the [GNU GPL, version 2 or later](https://www.gnu.org/licenses/old-licenses/gpl-2.0.html); the license text is in the image at `/usr/share/doc/ffmpeg/COPYING.GPLv2`. sous-files runs it as a separate program and does not link to it.

If you distribute the image, the GPL requires you to offer the corresponding source of ffmpeg and of the GPL libraries in it. The [Dockerfile](Dockerfile) names the exact ffmpeg version, its source URL and its build options. The libraries are unmodified Debian packages, whose sources are at [snapshot.debian.org](https://snapshot.debian.org). Running the image on your own servers is not distribution.
