# Contributing

This repo is a Cargo workspace. Every folder under `apps/` is a separate binary crate with its own docs:

- `README.md`: what the app is, and how to work on it
- `AGENTS.md`: agent instructions specific to the app
- `GLOSSARY.md`: the app's domain terms

The exception is [`apps/sous-docs`](apps/sous-docs), the [documentation site](https://cookiemonsterdev.github.io/kitchen/). It is not a crate and has no glossary. The documentation for the users of every app is there, not in the folder of the app.

Rules shared by all apps stay in the root files.

Coding agents use [AGENTS.md](AGENTS.md) as their operating contract. That file requires them to follow this document.

## Prerequisites

- [rustup](https://rustup.rs). [`rust-toolchain.toml`](rust-toolchain.toml) selects the toolchain and components.
- Docker, for the end-to-end tests of `sous-files` and the benchmark of `sous-realtime`.
- Node.js 24 or later and pnpm 12, only for the [documentation site](apps/sous-docs/README.md) and the [SDK tests of `sous-realtime`](apps/sous-realtime/tests/sdk/README.md), which also need Python 3.11 or later.

## Local development

From the repo root:

```sh
cargo build                                    # all apps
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

All apps share one `Cargo.lock` and one `target/` at the root. Commit `Cargo.lock`.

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

When two apps need the same dependency, declare it once under `[workspace.dependencies]` in the root `Cargo.toml` and reference it from each app with `<crate>.workspace = true`.

## Releasing

1. Merge a PR that sets the new version in the `Cargo.toml` of the app, and as `library_version` in its `skills/*/SKILL.md`.
2. Run the release workflow of the app on `master`, under **Actions**. It refuses a version that already has a release.

| App | Workflow | What it publishes |
| --- | --- | --- |
| `sous-files` | [`release-sous-files.yml`](.github/workflows/release-sous-files.yml) | The Docker image `ghcr.io/cookiemonsterdev/sous-files` for `amd64` and `arm64`, and a GitHub release with the tag `sous-files-v<version>` and the [sources that the GPL asks for](apps/sous-files/README.md#licenses) |

Fix a bad release with a new version. Release tags cannot be moved or deleted.

## Glossaries

Each app defines its domain terms in its `GLOSSARY.md`. Leave out implementation details. Entry format:

```md
**Term**:
One or two sentences stating what the term is.
_Avoid_: synonyms not to use
```

## Branch names

Branch from **`master`**. Use kebab-case, with a Conventional Commit **type** as the prefix:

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

**Scope** (optional): the app name, such as `sous-files`, or another area of the change.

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

1. Create a branch from up-to-date **`master`**.
2. Implement the change with tests, and update the docs it affects.
3. Run the format check, Clippy, and tests.
4. Open a PR against **`master`**.

A PR should do **one** thing. Do not mix a feature with a repo-wide reformat. Discuss a large or breaking change in an issue first.

### CI

[`ci.yml`](.github/workflows/ci.yml) runs the checks above on Linux, the end-to-end tests, the checks of the documentation site, and a scan of the dependencies for known vulnerabilities. Its last job, **Verification gate**, passes only if all others did, and is the only check that a PR needs. A new job must be listed under its `needs`.

A push to `master` that changes the documentation [publishes](.github/workflows/pages.yml) it.

## Code style

rustfmt and Clippy defaults decide formatting and lints. App folders and crate names are kebab-case; Rust source files and modules are `snake_case`.

Unit tests live beside the code in a `#[cfg(test)]` module. Integration tests live in `apps/<name>/tests/`.

Do not commit `target/`, `node_modules/`, `.env`, or secrets.

## Security

Report a vulnerability privately, as described in [SECURITY.md](SECURITY.md).

## License

By contributing, you agree that your contributions are licensed under the [MIT License](LICENSE).
