# Contributing

This repo is a Cargo workspace. Every folder under `apps/` is a separate binary crate with its own docs:

- `README.md`: what the app is, and how to work on it
- `AGENTS.md`: agent instructions specific to the app
- `GLOSSARY.md`: the app's domain terms

The exception is [`apps/sous-docs`](apps/sous-docs), the [documentation site](https://cookiemonsterdev.github.io/kitchen/). It is not a crate and has no glossary. The documentation for the users of every app is there, not in the folder of the app.

Folders under `packages/` are library crates with code that apps share. See [Packages](#packages), and each has a `README.md` that says what is in it.

Rules shared by all apps stay in the root files.

Coding agents use [AGENTS.md](AGENTS.md) as their operating contract. That file requires them to follow this document.

## Prerequisites

- [rustup](https://rustup.rs). [`rust-toolchain.toml`](rust-toolchain.toml) selects the toolchain and components.
- Docker, for the end-to-end tests.
- Node.js 24 or later and pnpm 12, only for the [documentation site](apps/sous-docs/README.md) and the [tests of `sous-realtime` with the official SDKs](apps/sous-realtime/tests/sdk/README.md). Those need Python 3.11 or later, too.

## Local development

From the repo root:

```sh
cargo build                                    # all apps and packages
cargo test                                     # all tests
cargo fmt                                      # format
cargo fmt --check                              # format check
cargo clippy --all-targets -- -D warnings      # lint, warnings fail
```

One app:

```sh
cargo run -p <app>
cargo test -p <app>
cargo add -p <app> <crate>
```

A package has the name of its crate there, such as `kitchen-config`.

All apps and packages share one `Cargo.lock` and one `target/` at the root. Commit `Cargo.lock`.

The commands of the documentation site are in [its README](apps/sous-docs/README.md#local-development), and the end-to-end tests of an app in that of the app.

### Git hooks

Turn them on once for each clone:

```sh
ln -s ../../.githooks/pre-commit ../../.githooks/commit-msg .git/hooks/
```

- `pre-commit` runs the format check, Clippy and the tests when Rust files are staged, and the format and type checks of the documentation site when its files are.
- `commit-msg` checks the subject of the [commit message](#commits).

These are links instead of `core.hooksPath`, so that a branch you check out cannot add hooks of its own.

## Adding an app

```sh
cargo new apps/<name>
cp apps/<existing-app>/*.md apps/<name>/
```

The `apps/*` glob in the root `Cargo.toml` picks it up, and the new crate inherits the fields in `[workspace.package]`. Use a kebab-case name, and replace the old app's name and content in the copied docs. Then add the app to:

- the table in [README.md](README.md)
- the documentation site, as in [Adding an app](apps/sous-docs/README.md#adding-an-app) there
- [`labels.yml`](.github/labels.yml), [`pr-labeler.yml`](.github/pr-labeler.yml) and the [issue templates](.github/ISSUE_TEMPLATE)

[CI](.github/workflows/ci.yml) and [Release](.github/workflows/release.yml) discover every crate under `apps/*/Cargo.toml` automatically, so a new app needs no edits there, unless it has lock files of its own. Two things are listed by hand: the folder of a `Dockerfile` in [`dependabot.yml`](.github/dependabot.yml), and lock files of the app's own, such as those of its tests, in `dependabot.yml`, in the dependency scan in `ci.yml` and in the `security` filter in [`discover-apps.mjs`](.github/scripts/discover-apps.mjs). If the app has end-to-end tests in `apps/<name>/scripts/test-e2e.sh`, CI runs them automatically (add `apps/<name>/scripts/e2e-matrix.json` for multiple matrix legs, and name the folder of a pnpm project there as `pnpm` when the script needs one). If it has a `Dockerfile`, Release publishes a multi-arch image to GHCR (and attaches GPL sources if the Dockerfile defines a `gpl-sources` stage). Optional per-app release overrides live in `apps/<name>/release.json` (`binaries`, `docker`, `targets`), and an optional custom binary smoke check in `apps/<name>/scripts/smoke-binary.sh`.

When two crates need the same dependency, declare it once under `[workspace.dependencies]` in the root `Cargo.toml` and reference it from each with `<crate>.workspace = true`.

## Packages

Packages are small library crates that only the apps of this repository use. The folder has a short name, and the crate the prefix `kitchen-`: `packages/config` is `kitchen-config`.

- Apps may depend on packages, and packages on other packages. Packages never depend on apps, and apps never on each other.
- A package has one purpose that at least two apps share, such as reading settings. Code belongs there when it serves that purpose, would change for the same reason in every app, and holds nothing of the domain of an app. Not every item needs two users.
- What differs between apps is a parameter, such as the prefix of variables, the name and the version. `env!("CARGO_PKG_VERSION")` in a package is the version of the package, not of the app.
- Packages log nothing. They return what went wrong, or hand it to a function of the app, and the app logs it. A message of a package would have the name of another crate, so a [log filter](https://docs.rs/tracing-subscriber/latest/tracing_subscriber/filter/struct.EnvFilter.html) such as `sous_files=debug` and the export of logs would miss it.
- Packages are not published and have no releases of their own. A `fix` in one [releases the apps](#releasing) that use it.
- Commits count for an app [by the files that they change](#releasing), whatever their scope. So commit a change to a package separately from the change to an app that needs it, with a type that is right for every app that uses the package. Otherwise a `feat(sous-files)` that also changes `packages/config` releases `sous-realtime` with that note.
- A change that only breaks the API of a package is a `refactor` without a `BREAKING CHANGE:` footer. With the footer, every app that uses the package would get a new major version. The same commit adapts the apps, so that every commit builds.

To add one:

```sh
cargo new --lib --name kitchen-<name> packages/<name>
```

Remove `version` from its `Cargo.toml`, add the crate to `[workspace.dependencies]` as `kitchen-<name> = { path = "packages/<name>" }`, and reference it from each app with `kitchen-<name>.workspace = true`. CI, Release and the Docker images find it by themselves. A package that builds from more than `Cargo.toml` and `src` needs an entry for that in each `Dockerfile.dockerignore`.

## Releasing

`develop` is the default integration branch. `master` is the release branch. Releases are automated with [semantic-release](https://semantic-release.gitbook.io/) via [`release.yml`](.github/workflows/release.yml).

1. Merge the release PR **`develop` → `master`** with a **merge commit** (do not squash: semantic-release reads every Conventional Commit since the last tag).
2. On every push to `master`, [`release.yml`](.github/workflows/release.yml) detects which apps changed (`dorny/paths-filter`), themselves or in a [package](#packages) that they use, and runs semantic-release for each changed app independently.
3. A bot PR **`master` → `develop`** back-merges the updated versions and changelogs into `develop`. Merge it with a merge commit too.
4. You can also trigger a release manually under **Actions → Release** on `master` with `app` (`auto`, `all`, or an app folder name such as `sous-files`) and `dry_run` (`true` to preview the next version without publishing).

For each released Rust app (`apps/<app>/Cargo.toml`), semantic-release:

- Computes the next version from commits touching `apps/<app>/` or a package that the app uses, also through another package, and creates the tag `<app>-v<version>`
- Updates `apps/<app>/Cargo.toml`, `Cargo.lock`, any `apps/<app>/skills/*/SKILL.md` (`library_version`), and `apps/<app>/CHANGELOG.md`, committing them with `[skip ci]`
- Creates a GitHub release with generated release notes
- Builds and smoke-tests standalone binaries (`linux_amd64`, `linux_arm64`, `darwin_arm64`, `darwin_amd64`), packages `<app>_<version>_<os>_<arch>.tar.gz`, generates `<app>_<version>_checksums.txt`, attests build provenance, and attaches them to the release
- If `apps/<app>/Dockerfile` exists, builds and publishes the multi-arch Docker image `ghcr.io/cookiemonsterdev/<app>:<version>` (and `:latest`) for `amd64` and `arm64`, and attaches GPL sources when the Dockerfile defines a `gpl-sources` stage
- Rebuilds and deploys the documentation site so it shows the new version

For `sous-docs`, `docs`, `feat`, `fix`, `perf`, and `refactor` commits touching `apps/sous-docs/` cut a `sous-docs-v<version>` release, update `apps/sous-docs/package.json` and `CHANGELOG.md`, and deploy GitHub Pages.

If `master` has a ruleset that blocks direct pushes from `GITHUB_TOKEN`, configure a `RELEASE_TOKEN` repository secret with permission to bypass that ruleset so semantic-release can push release commits and tags.

Fix a bad release with a new version. Release tags cannot be moved or deleted.

### First version

The first release of every app is `1.0.0`. A new app needs no tag or other setup for that: when an app has no `<app>-v<version>` tag yet, semantic-release starts with `1.0.0`, even if the only commit to release is a `fix`.

Until then, the version in `Cargo.toml` (`0.1.0` from `cargo new`) or `package.json` is only a placeholder. The app and the documentation site may show it, but the release ignores and replaces it, so do not change it by hand.

## Glossaries

Each app defines its domain terms in its `GLOSSARY.md`. Leave out implementation details. Entry format:

```md
**Term**:
One or two sentences stating what the term is.
_Avoid_: synonyms not to use
```

## Branch names

Branch from **`develop`**. Use kebab-case, with a Conventional Commit **type** as the prefix:

```
<type>/<short-kebab-description>
```

For example `feat/sous-files-add-config` or `chore/update-dependencies`. One concern per branch.

## Commits

[Conventional Commits](https://www.conventionalcommits.org/):

```
<type>(<optional scope>): <short imperative summary>
```

**Types:** `feat`, `fix`, `docs`, `style`, `refactor`, `perf`, `test`, `build`, `chore`, `ci`, `revert`

**Scope** (optional): the app name, such as `sous-files`, the folder name of a package, such as `config`, or another area of the change.

**Rules:**

- Subject at most 64 characters
- Imperative mood (`add`, not `added` or `adds`)
- No trailing period
- One logical change per commit
- No co-author attribution

```
feat(sous-files): add config file loading
chore: update dependencies
```

## Pull requests

1. Create a branch from up-to-date **`develop`**.
2. Implement the change with tests, and update the docs it affects.
3. Run the format check, Clippy, and tests.
4. Open a PR against **`develop`**.

Releases are not done from topic PRs. Merge `develop` into `master` with a merge commit when you want to publish; see [Releasing](#releasing).

A PR should do **one** thing. Do not mix a feature with a repo-wide reformat. Discuss a large or breaking change in an issue first.

### CI

[`ci.yml`](.github/workflows/ci.yml) uses `dorny/paths-filter` and [`.github/scripts/discover-apps.mjs`](.github/scripts/discover-apps.mjs) on pull requests and pushes to run checks only for the apps, packages and lockfiles that changed:

- **Commit messages** always runs on pull requests, but checks nothing in those into `master`, because the commits of a release cannot be reworded anymore.
- **Lint and unit** and **E2E** run only for the Rust apps whose `apps/<app>/` or whose packages changed, and **Lint and unit** also for the changed packages and those that use them — or for all of them when shared workspace files (`Cargo.toml`, `Cargo.lock`, `rust-toolchain.toml`, `.cargo/`) change.
- **Documentation site** runs when `apps/sous-docs/`, any `apps/*/Cargo.toml`, or any Markdown file changes.
- **Dependency scan (OSV)** runs when any lockfile changes.
- **CI and release scripts** runs when `.github/` scripts, actions, release tooling, or `ci.yml` change.
- Weekly scheduled runs and manual dispatches run every check across all apps and packages.

Its last job, **Verification gate**, passes only if every job succeeded or was cleanly skipped for unchanged paths, and is the only check that a PR needs. A new job must be listed under its `needs`.

A push to `master` that changes the documentation (or a release that updates a crate version) [publishes](.github/workflows/pages.yml) it.

## Code style

rustfmt and Clippy defaults decide formatting and lints. App folders and crate names are kebab-case; Rust source files and modules are `snake_case`.

Unit tests live beside the code in a `#[cfg(test)]` module. Integration tests live in the `tests/` folder of the crate.

Do not commit `target/`, `node_modules/`, `.env`, or secrets.

## Security

Report a vulnerability privately, as described in [SECURITY.md](SECURITY.md).

## License

By contributing, you agree that your contributions are licensed under the [MIT License](LICENSE).
