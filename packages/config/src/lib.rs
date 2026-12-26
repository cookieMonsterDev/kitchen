//! How the apps read their configuration from environment variables. The settings themselves are in
//! the apps.
//!
//! Any value may be a misplaced secret, so problems name the variable and quote nothing that it
//! holds, except names that an app shows on purpose, such as those of its API keys.

mod env;
mod hash;
mod hint;
mod listen_addr;
mod secret;

pub use env::EnvReader;
pub use hash::{SecretHash, parse_hash};
pub use hint::{expected, safe_hint};
pub use listen_addr::{listen_addr, listen_addr_from_env};
pub use secret::Secret;

/// The problems that [`EnvReader::finish`] returned.
#[derive(Debug, thiserror::Error)]
#[error("invalid configuration:\n  - {}", .0.join("\n  - "))]
pub struct ConfigError(pub Vec<String>);
