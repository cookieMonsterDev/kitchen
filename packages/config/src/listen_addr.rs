use std::net::{Ipv4Addr, SocketAddr};

use crate::{ConfigError, EnvReader};

/// Where the server of an app listens, which is port 8080 of all addresses by default.
pub fn listen_addr(env: &mut EnvReader) -> SocketAddr {
    env.parsed(
        "LISTEN_ADDR",
        SocketAddr::from((Ipv4Addr::UNSPECIFIED, 8080)),
    )
}

/// Reads only the listen address, for the health probe of a running node.
pub fn listen_addr_from_env(prefix: &'static str) -> Result<SocketAddr, ConfigError> {
    let mut env = EnvReader::new(prefix, std::env::vars_os());
    let address = listen_addr(&mut env);
    match env.finish() {
        (problems, _) if problems.is_empty() => Ok(address),
        (problems, _) => Err(ConfigError(problems)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_address() {
        for (value, expected, is_valid) in [
            ("", "0.0.0.0:8080", true),
            ("127.0.0.1:9000", "127.0.0.1:9000", true),
            ("[::]:80", "[::]:80", true),
            ("hunter2", "0.0.0.0:8080", false),
        ] {
            let mut env = EnvReader::new("APP_", [("APP_LISTEN_ADDR".into(), value.into())]);
            assert_eq!(listen_addr(&mut env).to_string(), expected);
            let (problems, _) = env.finish();
            assert_eq!(problems.is_empty(), is_valid, "{problems:?}");
            assert!(!problems.concat().contains("hunter2"), "{problems:?}");
        }
    }
}
