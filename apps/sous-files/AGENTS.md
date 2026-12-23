# sous-files agent instructions

These add to the root [AGENTS.md](../../AGENTS.md), which also applies here.

- Read [docs/decisions.md](docs/decisions.md) before changing a design it records, and update it in the same change.
- SQL must run unchanged on SQLite and PostgreSQL. Add each store test through `store_tests!`, which runs it on both.
- Never edit a migration that has been released. A new one must leave the schema usable by the previous version, because both run during a rolling update.
- Never log secrets, presigned URLs or webhook payloads.
- Tests that need Docker are `#[ignore]`d. Run them with [scripts/test-e2e.sh](scripts/test-e2e.sh); add `--image` for changes to the Dockerfile or to processing.
