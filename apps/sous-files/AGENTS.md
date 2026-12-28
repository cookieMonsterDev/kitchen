# sous-files agent instructions

These add to the root [AGENTS.md](../../AGENTS.md), which also applies here.

- The documentation is in [sous-docs](../sous-docs/src/content/docs/sous-files). Update it in the same change.
- Read the [design decisions](../sous-docs/src/content/docs/sous-files/internals/design-decisions.md) before changing a design it records, and update it in the same change.
- A change of the schema needs a migration for [SQLite](migrations/sqlite) and one for [PostgreSQL](migrations/postgres). Never edit one that has been released. A new one must leave the schema usable by the previous version, because both run during a rolling update. For PostgreSQL, it may lock at most one table against reads, such as with `ALTER TABLE`, or it can end in a deadlock with a reader.
- Never log secrets, presigned URLs, webhook payloads or what ffmpeg prints, which can quote a file.
- When a change affects how others use sous-files, update the [skills](skills) that mention it too.
- After a change to the database or the API, compare [the benchmark](../sous-docs/src/content/docs/sous-files/reference/performance.md#how-it-was-measured) before and after it.
- Tests that need Docker are `#[ignore]`d. Run them with [scripts/test-e2e.sh](scripts/test-e2e.sh); add `--image` for changes to the Dockerfile or to processing, and `--postgres` for a second run after changes to the database.
