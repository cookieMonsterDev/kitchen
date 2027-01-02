# sous-push agent instructions

These add to the root [AGENTS.md](../../AGENTS.md), which also applies here.

- A change of the schema needs a migration for [SQLite](migrations/sqlite) and one for [PostgreSQL](migrations/postgres). Never edit one that has been released. A new one must leave the schema usable by the previous version, because both run during a rolling update.
- Test a change to a statement on both databases, as the [README](README.md#test-it) says.
- Test the rules of the store in the store. `FakeRecords` does not grow by them: it gets something new only for a test that needs the paused clock or a call that fails.
- Sending has a fixed number of statements for a batch, whatever its size. Never add one for each message or delivery.
- Optional features stay off by default for each app, run no background work and add no database queries when off, and answer `409 feature_off` naming the setting.
- Keep `src/reason.rs` and `apps/sous-docs/src/content/docs/sous-push/reference/reasons.md` in sync, and place multi-node PostgreSQL tests inside a `mod with_postgres` so `scripts/test-e2e.sh` skips them on SQLite.
- Never log the content of messages, addresses of devices, tokens, keys or webhook payloads. An error of a provider can quote them.
- Never send anything to a real provider, also not from a test or a benchmark. Use the [simulated ones](simulator).
- Work from the official documentation of the protocols. Never copy code, names or the design of an API from another push server.
