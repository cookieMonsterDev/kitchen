use kitchen_config::EnvReader;
use redis::Client;

/// How a node reaches what it shares with others.
#[derive(Clone, Debug)]
pub struct RedisSettings {
    pub client: Client,
    /// What the names of all keys and topics begin with.
    pub prefix: String,
}

const DEFAULT_PREFIX: &str = "sous-realtime";

/// Returns `None` when the node shares nothing.
pub fn read(env: &mut EnvReader) -> Option<RedisSettings> {
    let prefix = env.optional("REDIS_PREFIX");
    let Some(url) = env.optional("REDIS_URL") else {
        if prefix.is_some() {
            env.problem("REDIS_PREFIX", "needs SOUS_REALTIME_REDIS_URL");
        }
        return None;
    };
    let Ok(client) = Client::open(url) else {
        // The reason could quote the address.
        env.problem(
            "REDIS_URL",
            "is not an address such as redis://user:password@host:6379/0, or rediss:// with TLS",
        );
        return None;
    };
    Some(RedisSettings {
        client,
        prefix: prefix.unwrap_or_else(|| DEFAULT_PREFIX.to_owned()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::env_of;

    #[test]
    fn reads_the_address_without_telling_it() {
        let read = |variables: &[(&str, &str)]| {
            let mut env = env_of(variables);
            let settings = read(&mut env);
            (settings, env.finish().0.concat())
        };
        assert!(read(&[]).0.is_none());
        let (settings, problems) = read(&[("REDIS_URL", "rediss://:hunter2@redis:6380/1")]);
        assert_eq!(problems, "");
        assert_eq!(settings.as_ref().unwrap().prefix, "sous-realtime");
        assert!(!format!("{settings:?}").contains("hunter2"));
        for url in ["hunter2", "http://hunter2", "redis://hunter2:x"] {
            let (_, problems) = read(&[("REDIS_URL", url)]);
            assert!(
                problems.starts_with("SOUS_REALTIME_REDIS_URL is not an address"),
                "{url}"
            );
            assert!(!problems.contains("hunter2"), "{problems}");
        }
        assert!(
            read(&[("REDIS_PREFIX", "app")])
                .1
                .contains("needs SOUS_REALTIME_REDIS_URL")
        );
    }
}
