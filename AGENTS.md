# Agent operating contract

Instructions for AI coding agents working in this repository. This file is the
single source of truth for Cursor, Claude Code, Copilot, and similar tools.

Read [CONTRIBUTING.md](CONTRIBUTING.md) before changing code: it owns commands,
code style, tests, branches, commits, and PRs, and wins if the two files
conflict. This file adds agent-specific constraints on top.

## What this is

A Cargo workspace of independent Rust apps, one binary crate per folder under
`apps/`. The exception is `apps/sous-docs`, an Astro site with the documentation
of all apps. Before working on an app, read its `AGENTS.md`, which adds
app-specific instructions to this file. `packages/` has library crates with code
that apps share.

## Domain language

Each Rust app's `GLOSSARY.md` is the vocabulary for its domain. Read it before naming
types, functions, or errors, and update it in the same change when you add,
rename, or redefine a domain term. The entry format is under **Glossaries** in
[CONTRIBUTING.md](CONTRIBUTING.md).

## Constraints

- Keep a change inside the app or package it concerns, and the documentation of
  an app in `apps/sous-docs`. A change to the API of a package includes the apps
  that use it. Only a test may read the documentation of its app, to check the
  examples.
- Apps may depend on packages. Packages never depend on apps, and apps never on
  each other. Before moving code to a package or changing one, read **Packages**
  in [CONTRIBUTING.md](CONTRIBUTING.md).
- Create new apps with `cargo new`, following **Adding an app** in
  [CONTRIBUTING.md](CONTRIBUTING.md), so they inherit the workspace settings.
- Commit or push only when asked.

## Change checklist

After every completed change, walk this list. Mark each item **done** or
**N/A** with a one-line reason.

1. **Scope** — One concern, with no unrelated files or drive-by refactors.
2. **Tests** — New or changed behavior is covered.
3. **Docs** — The app's docs, its pages in `apps/sous-docs`, and the root docs
   if shared rules or the app list changed, match the change.
4. **Verification** — The format check, Clippy, and all tests pass, using the
   commands under **Local development** in [CONTRIBUTING.md](CONTRIBUTING.md).
   For `apps/sous-docs`, its own checks pass.
5. **Commit** — Suggest a Conventional Commit message.
