<p align="center">
  <img src="../sous-docs/public/logos/sous-files.svg" alt="" width="96" height="96">
</p>

<h1 align="center">sous-files</h1>

A self-hosted server that replaces the cloud functions apps use to confirm bucket uploads. It issues presigned URLs, detects and verifies the uploaded files, processes them with ffmpeg, and reports to your API through webhooks.

**[Documentation](https://cookiemonsterdev.github.io/kitchen/docs/sous-files/start/introduction/)** · [Getting started](https://cookiemonsterdev.github.io/kitchen/docs/sous-files/start/getting-started/) · [Hosting](https://cookiemonsterdev.github.io/kitchen/docs/sous-files/guides/hosting/) · [API](https://cookiemonsterdev.github.io/kitchen/docs/sous-files/reference/api/) · [Glossary](GLOSSARY.md)

Each [release](https://github.com/cookieMonsterDev/kitchen/releases) has a Docker image and programs for Linux and macOS. [Hosting](https://cookiemonsterdev.github.io/kitchen/docs/sous-files/guides/hosting/) says how to run them.

## In this folder

- [`src/`](src): the server
- [`migrations/`](migrations): the schema of its database, for SQLite and PostgreSQL
- [`skills/`](skills): [skills for coding agents](https://cookiemonsterdev.github.io/kitchen/docs/sous-files/start/agent-skills/) that use or host sous-files
- [`Dockerfile`](Dockerfile): the image, with its own build of ffmpeg
- [`benches/`](benches): the [benchmark](https://cookiemonsterdev.github.io/kitchen/docs/sous-files/reference/performance/#how-it-was-measured)

The source of the documentation is in [`sous-docs`](../sous-docs/src/content/docs/sous-files).

## Test it

```sh
cargo test -p sous-files                       # no services needed
apps/sous-files/scripts/test-e2e.sh            # also with real buckets
apps/sous-files/scripts/test-e2e.sh --image    # the same against the Docker image
apps/sous-files/scripts/test-e2e.sh --postgres # the same with PostgreSQL instead of SQLite
```

Some tests need the image: those of jobs and of the sandbox around ffmpeg, and that of a full disk. Others need the plain program. Each does nothing and passes in the other case, so run both. The two options work together. The script needs Docker. It starts the pinned services of [`compose.test.yaml`](compose.test.yaml) and removes them afterwards. Only one run at a time is possible on a machine, also with several worktrees: a second one stops with a message.

## Licenses

The source of sous-files is under the [MIT License](../../LICENSE).

The programs of a release do not contain ffmpeg. The Docker image does, built with `--enable-gpl` and libx264. That ffmpeg build is under the [GNU GPL, version 2 or later](https://www.gnu.org/licenses/old-licenses/gpl-2.0.html); the license text is in the image at `/usr/share/doc/ffmpeg/COPYING.GPLv2`. sous-files runs it as a separate program and does not link to it.

If you distribute the image, the GPL requires you to offer the corresponding source of ffmpeg and of the GPL libraries in it. Each [release](https://github.com/cookieMonsterDev/kitchen/releases) has those of ffmpeg and x264, and the [Dockerfile](Dockerfile) has the build options. For an image of your own, `docker build -f apps/sous-files/Dockerfile --target gpl-sources --output sources .` writes them to `sources/`. The other packages are unmodified ones of Debian, whose sources are at [snapshot.debian.org](https://snapshot.debian.org). Running the image on your own servers is not distribution.
