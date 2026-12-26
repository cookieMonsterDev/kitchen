use std::{num::NonZeroUsize, time::Duration};

use kitchen_config::EnvReader;

use super::{Access, PREFIX, limits::size};

/// The statuses of users.
#[derive(Clone, Debug)]
pub struct StatusSettings {
    /// When the connections of a user differ, the first of these wins. Without any, there are no
    /// statuses.
    pub names: Vec<String>,
    /// How long the status of a connection counts after its end.
    pub offline_delay: Duration,
    /// Who may watch everybody. Others need a token that names whom they may watch.
    pub watch: Access,
    /// Users that one connection may watch.
    pub max_watched: NonZeroUsize,
    /// Users that are remembered while they are offline.
    pub max_remembered: NonZeroUsize,
    /// Whether the backend learns through webhooks who is online.
    pub webhooks: bool,
}

/// What the server calls a user without connections.
pub const OFFLINE: &str = "offline";

const MAX_NAMES: usize = 100;

impl Default for StatusSettings {
    fn default() -> Self {
        Self::read(&mut EnvReader::new(PREFIX, []))
    }
}

impl StatusSettings {
    pub fn read(env: &mut EnvReader) -> Self {
        let names = env.optional("STATUSES").unwrap_or_default();
        let names = names.split(',').map(str::trim);
        let names: Vec<_> = names
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .collect();
        if names.iter().any(|name| name == OFFLINE) {
            env.problem(
                "STATUSES",
                "must not contain offline, which the server finds out by itself",
            );
        }
        let is_repeated = |(index, name)| names[..index].contains(name);
        if names.len() > MAX_NAMES || names.iter().enumerate().any(is_repeated) {
            let problem = format!("must be at most {MAX_NAMES} different names");
            env.problem("STATUSES", problem);
        }
        let watch = env.parsed("WATCH_STATUSES", Access::Nobody);
        if watch == Access::Subscribers {
            env.problem(
                "WATCH_STATUSES",
                "must be nobody, users, everyone or backend",
            );
        }
        if watch != Access::Nobody && names.is_empty() {
            env.problem("WATCH_STATUSES", "needs SOUS_REALTIME_STATUSES");
        }
        let webhooks = env.parsed("STATUS_WEBHOOKS", false);
        if webhooks && names.is_empty() {
            env.problem("STATUS_WEBHOOKS", "needs SOUS_REALTIME_STATUSES");
        }
        let delay = env.parsed("STATUS_OFFLINE_DELAY_SECONDS", 10_u32);
        Self {
            names,
            offline_delay: Duration::from_secs(delay.into()),
            watch,
            max_watched: env.parsed("MAX_WATCHED_STATUSES", size(100)),
            max_remembered: env.parsed("MAX_REMEMBERED_STATUSES", size(250_000)),
            webhooks,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::env_of;

    fn read(variables: &[(&str, &str)]) -> Result<StatusSettings, String> {
        let mut env = env_of(variables);
        let settings = StatusSettings::read(&mut env);
        let (problems, _) = env.finish();
        if problems.is_empty() {
            Ok(settings)
        } else {
            Err(problems.concat())
        }
    }

    #[test]
    fn reads_the_names_in_their_order() {
        assert!(read(&[]).unwrap().names.is_empty());
        let settings = read(&[
            ("STATUSES", "ready, in a meeting,,charging"),
            ("STATUS_OFFLINE_DELAY_SECONDS", "0"),
            ("WATCH_STATUSES", "users"),
        ]);
        let settings = settings.unwrap();
        assert_eq!(settings.names, ["ready", "in a meeting", "charging"]);
        assert_eq!(settings.offline_delay, Duration::ZERO);
        assert_eq!(settings.watch, Access::Users);
    }

    #[test]
    fn refuses_what_cannot_work_without_quoting_it() {
        let many: Vec<_> = (0..101).map(|number| number.to_string()).collect();
        for (variable, value, problem) in [
            ("STATUSES", "online,offline", "must not contain"),
            ("STATUSES", "a,b,a", "different names"),
            ("STATUSES", &many.join(","), "at most 100"),
            ("WATCH_STATUSES", "subscribers", "must be nobody, users"),
            ("WATCH_STATUSES", "hunter2", "expected nobody"),
            ("WATCH_STATUSES", "everyone", "needs SOUS_REALTIME_STATUSES"),
            ("STATUS_WEBHOOKS", "true", "needs SOUS_REALTIME_STATUSES"),
        ] {
            let found = read(&[(variable, value)]).unwrap_err();
            assert!(found.contains(problem), "{found}");
            assert!(!found.contains("hunter2"), "{found}");
        }
    }
}
