# Contributing

This repo is a Cargo workspace. Every folder under `apps/` is a separate binary crate with its own docs:

- `README.md`: what the app is and how to run it
- `AGENTS.md`: agent instructions specific to the app
- `GLOSSARY.md`: the app's domain terms

Rules shared by all apps stay in the root files.

Coding agents use [AGENTS.md](AGENTS.md) as their operating contract. That file requires them to follow this document.

## Prerequisites

[rustup](https://rustup.rs). [`rust-toolchain.toml`](rust-toolchain.toml) selects the toolchain and components.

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

## Adding an app

```sh
cargo new apps/<name>
cp apps/<existing-app>/*.md apps/<name>/
```

The `apps/*` glob in the root `Cargo.toml` picks it up, and the new crate inherits the fields in `[workspace.package]`. Use a kebab-case name, replace the old app's name and content in the copied docs, then add the app to the table in [README.md](README.md).

When two apps need the same dependency, declare it once under `[workspace.dependencies]` in the root `Cargo.toml` and reference it from each app with `<crate>.workspace = true`.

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

A PR should do **one** thing. Do not mix a feature with a repo-wide reformat.

## Code style

rustfmt and Clippy defaults decide formatting and lints. App folders and crate names are kebab-case; Rust source files and modules are `snake_case`.

Unit tests live beside the code in a `#[cfg(test)]` module. Integration tests live in `apps/<name>/tests/`.

Do not commit `target/`, `.env`, or secrets.

## License

By contributing, you agree that your contributions are licensed under the [MIT License](LICENSE).
