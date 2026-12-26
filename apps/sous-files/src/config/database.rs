use std::path::PathBuf;

use kitchen_config::{EnvReader, Secret};
use url::Url;

/// Where the nodes keep their state.
#[derive(Clone, Debug)]
pub enum DatabaseConfig {
    /// The file, for the nodes of one machine.
    Sqlite(PathBuf),
    /// The URL of the database, which can hold a password.
    Postgres(Secret),
}

/// `sqlx` logs any other one with its value, which can be a part of a password, and goes on without
/// it.
const URL_PARAMETERS: [&str; 4] = ["sslmode", "sslrootcert", "sslcert", "sslkey"];

/// A URL comes before a path, because the Docker image always sets a path.
pub fn read(env: &mut EnvReader) -> DatabaseConfig {
    if let Some(url) = env.optional("DATABASE_URL") {
        env.optional("DATABASE_PATH");
        if !Url::parse(&url).is_ok_and(|url| is_supported(&url)) {
            let problem = format!(
                "must be a URL such as postgres://user:password@host/database, in which special \
                 characters of the password are encoded. It can have the parameters {}",
                URL_PARAMETERS.join(", ")
            );
            env.problem("DATABASE_URL", &problem);
        }
        return DatabaseConfig::Postgres(Secret::new(url));
    }
    let path = PathBuf::from(env.required("DATABASE_PATH"));
    // SQLite gives names such as `:memory:` a meaning of their own. A database in memory would
    // lose every acknowledged upload. A missing value is already reported.
    if path.is_relative() && !path.as_os_str().is_empty() {
        env.problem("DATABASE_PATH", "must be an absolute path");
    }
    DatabaseConfig::Sqlite(path)
}

fn is_supported(url: &Url) -> bool {
    ["postgres", "postgresql"].contains(&url.scheme())
        && url.fragment().is_none()
        && url
            .query_pairs()
            .all(|(name, _)| URL_PARAMETERS.contains(&&*name))
}
