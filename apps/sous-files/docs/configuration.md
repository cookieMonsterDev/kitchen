# Configuration

Every setting is an environment variable. Each also has a `_FILE` form that names a file holding the value, for example `SOUS_FILES_DATABASE_URL_FILE=/run/secrets/database-url`. Setting both forms is an error.

An invalid configuration stops startup with a list of every problem. Unknown `SOUS_FILES_` variables are logged and ignored, so an older version still starts during a rollback.

| Variable | Default | Meaning |
| --- | --- | --- |
| `SOUS_FILES_DATABASE_URL` | required | `sqlite:///path/file.db` for one node, or `postgres://user:password@host/db` for many |
| `SOUS_FILES_DATABASE_MAX_CONNECTIONS` | `16` | Connections per node. SQLite adds one for writing |
| `SOUS_FILES_LISTEN_ADDR` | `0.0.0.0:8080` | Address of the HTTP server |
| `SOUS_FILES_LOG` | `info` | [Log filter](https://docs.rs/tracing-subscriber/latest/tracing_subscriber/filter/struct.EnvFilter.html), such as `info,sous_files=debug` |
| `SOUS_FILES_SHUTDOWN_TIMEOUT_SECONDS` | `30` | How long to finish open work after `SIGTERM` |

## Database

SQLite must be on a local disk, never on a network file system, because its locking is unreliable there. It runs with WAL and `synchronous=FULL`, so an acknowledged write survives a power loss. Only one node may use it.

PostgreSQL is required as soon as there is more than one node. Add `?sslmode=verify-full` when it is reached over a network: the default, `prefer`, falls back to an unencrypted connection when the server offers no TLS. `sslrootcert` names a private certificate authority. The other supported parameters are `sslcert`, `sslkey`, `application_name`, `options`, and `host` for a socket directory. Migrations run at startup under a database lock, so nodes may start together.
