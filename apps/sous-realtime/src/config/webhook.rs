use std::ops::RangeInclusive;

use base64::{Engine, prelude::BASE64_STANDARD};
use reqwest::Url;

use super::{Namespaces, StatusSettings, env::EnvReader};
use crate::outgoing;

/// The lengths of a key in Standard Webhooks.
const KEY_BYTES: RangeInclusive<usize> = 24..=64;

/// Where the backend learns what has happened.
///
/// It cannot be printed, because the URL can hold a secret.
pub struct WebhookSettings {
    pub url: Url,
    /// Every request has a signature with each of them, so that a secret can be replaced.
    pub keys: Vec<Vec<u8>>,
}

/// Returns `None` when the backend learns nothing.
pub fn read(
    env: &mut EnvReader,
    namespaces: &Namespaces,
    statuses: &StatusSettings,
) -> Option<WebhookSettings> {
    let url = env.optional("WEBHOOK_URL");
    let secrets = env.optional("WEBHOOK_SECRETS");
    if url.is_none() {
        if secrets.is_some() {
            env.problem("WEBHOOK_SECRETS", "needs SOUS_REALTIME_WEBHOOK_URL");
        }
        if statuses.webhooks {
            env.problem("STATUS_WEBHOOKS", "needs SOUS_REALTIME_WEBHOOK_URL");
        }
        if let Some((name, _)) = namespaces.iter().find(|(_, namespace)| namespace.webhooks) {
            let problem = format!("has webhooks in {name}, which need SOUS_REALTIME_WEBHOOK_URL");
            env.problem("NAMESPACES", problem);
        }
        return None;
    }
    let url = url.and_then(|url| Url::parse(&url).ok());
    let url = url.filter(outgoing::is_http);
    if url.is_none() {
        env.problem("WEBHOOK_URL", "must be a URL with http or https");
    }
    let secrets = secrets.unwrap_or_default();
    let keys: Option<Vec<_>> = secrets.split_whitespace().map(key).collect();
    let keys = keys.filter(|keys| !keys.is_empty());
    if keys.is_none() {
        env.problem(
            "WEBHOOK_SECRETS",
            "must be secrets such as whsec_<base64>, each of 24 to 64 bytes, with spaces in \
             between",
        );
    }
    Some(WebhookSettings {
        url: url?,
        keys: keys?,
    })
}

fn key(secret: &str) -> Option<Vec<u8>> {
    let key = BASE64_STANDARD.decode(secret.strip_prefix("whsec_")?);
    key.ok().filter(|key| KEY_BYTES.contains(&key.len()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::namespaces;

    const URL: (&str, &str) = ("WEBHOOK_URL", "https://app.example/events");
    const SECRET: &str = "whsec_MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw";

    fn load(variables: &[(&str, &str)], toml: &str) -> (Option<WebhookSettings>, String) {
        let mut env = EnvReader::of(variables);
        let statuses = StatusSettings::read(&mut env);
        let settings = read(&mut env, &namespaces(toml), &statuses);
        (settings, env.finish().0.concat())
    }

    #[test]
    fn reads_the_secrets_in_their_order() {
        assert!(load(&[], "[default]").0.is_none());
        let new = format!("whsec_{}", BASE64_STANDARD.encode([7; 32]));
        let secrets = format!("{new} {SECRET}");
        let variables = [URL, ("WEBHOOK_SECRETS", secrets.as_str())];
        let (settings, problems) = load(&variables, "[default]\nwebhooks = true");
        assert_eq!(problems, "");
        let keys = settings.unwrap().keys;
        assert_eq!(keys[0], [7; 32]);
        assert_eq!(keys[1].len(), 24);
    }

    #[test]
    fn refuses_what_cannot_work_without_quoting_it() {
        let secret = ("WEBHOOK_SECRETS", SECRET);
        let long = format!("whsec_{}", BASE64_STANDARD.encode([7; 65]));
        let status = [("STATUSES", "ready"), ("STATUS_WEBHOOKS", "true")];
        for (variables, toml, problem) in [
            (&[URL][..], "", "WEBHOOK_SECRETS must be secrets"),
            (&[URL, ("WEBHOOK_SECRETS", "hunter2")], "", "24 to 64 bytes"),
            (&[URL, ("WEBHOOK_SECRETS", "whsec_aHVudGVyMg==")], "", "24"),
            (&[URL, ("WEBHOOK_SECRETS", &long)], "", "24"),
            (&[("WEBHOOK_URL", "ftp://hunter2"), secret], "", "a URL"),
            (&[secret], "", "WEBHOOK_SECRETS needs"),
            (&status, "", "STATUS_WEBHOOKS needs"),
            (&[], "[chat]\nwebhooks = true", "has webhooks in chat"),
        ] {
            let (settings, problems) = load(variables, toml);
            assert!(settings.is_none());
            assert!(problems.contains(problem), "{problems}");
            assert!(!problems.contains("hunter2"), "{problems}");
        }
    }
}
