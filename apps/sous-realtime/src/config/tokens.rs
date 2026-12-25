use reqwest::Url;

use super::env::{EnvReader, PREFIX};
use crate::{auth::Key, outgoing};

/// The shortest secret for HMAC. Everybody who has a token can try secrets on it as fast as their
/// computer allows, and finds a short one. RFC 7518 asks for this length too (section 3.2).
const MIN_SECRET_BYTES: usize = 32;

/// How tokens are checked.
#[derive(Clone, Debug, Default)]
pub struct TokenSettings {
    pub connections: TokenRules,
    /// `None` when they are those of connections.
    pub subscriptions: Option<TokenRules>,
}

#[derive(Clone, Debug, Default)]
pub struct TokenRules {
    pub keys: KeySource,
    /// What the claim `aud` must hold.
    pub audience: Option<String>,
    /// What the claim `iss` must be.
    pub issuer: Option<String>,
}

#[derive(Clone, Debug)]
pub enum KeySource {
    /// Without a key no token is valid.
    Fixed(Vec<Key>),
    /// The address of a JSON Web Key Set.
    Jwks(Url),
}

impl Default for KeySource {
    fn default() -> Self {
        Self::Fixed(Vec::new())
    }
}

pub fn read(env: &mut EnvReader) -> TokenSettings {
    TokenSettings {
        connections: rules(env, "TOKEN").unwrap_or_default(),
        subscriptions: rules(env, "SUBSCRIPTION_TOKEN"),
    }
}

/// Reads the variables that start with the prefix. Returns `None` when there are none.
fn rules(env: &mut EnvReader, prefix: &str) -> Option<TokenRules> {
    let name = |suffix| format!("{prefix}_{suffix}");
    let full_name = |suffix| format!("{PREFIX}{prefix}_{suffix}");
    let secret = env.optional(&name("HMAC_SECRET"));
    let previous_secret = env.optional(&name("HMAC_PREVIOUS_SECRET"));
    let public_key = env.optional(&name("PUBLIC_KEY"));
    let jwks_url = env.optional(&name("JWKS_URL"));
    let audience = env.optional(&name("AUDIENCE"));
    let issuer = env.optional(&name("ISSUER"));

    let has_fixed_key = secret.is_some() || public_key.is_some();
    let has_key = has_fixed_key || jwks_url.is_some();
    if !has_key && previous_secret.is_none() && audience.is_none() && issuer.is_none() {
        return None;
    }
    if previous_secret.is_some() && secret.is_none() {
        let problem = format!("needs {}", full_name("HMAC_SECRET"));
        env.problem(&name("HMAC_PREVIOUS_SECRET"), problem);
    }
    if jwks_url.is_some() && has_fixed_key {
        let (secret, public_key) = (full_name("HMAC_SECRET"), full_name("PUBLIC_KEY"));
        let problem = format!("cannot be used together with {secret} or {public_key}");
        env.problem(&name("JWKS_URL"), problem);
    }
    for (suffix, value) in [("AUDIENCE", &audience), ("ISSUER", &issuer)] {
        if value.is_some() && !has_key {
            let [secret, public_key, url] =
                ["HMAC_SECRET", "PUBLIC_KEY", "JWKS_URL"].map(full_name);
            let problem = format!("needs a key: {secret}, {public_key} or {url}");
            env.problem(&name(suffix), problem);
        }
    }

    let mut keys = Vec::new();
    for (suffix, secret) in [
        ("HMAC_SECRET", secret),
        ("HMAC_PREVIOUS_SECRET", previous_secret),
    ] {
        let Some(secret) = secret else { continue };
        if secret.len() < MIN_SECRET_BYTES {
            let problem = format!("must have at least {MIN_SECRET_BYTES} bytes");
            env.problem(&name(suffix), problem);
        }
        keys.extend(Key::from_secret(secret.as_bytes()));
    }
    if let Some(pem) = public_key {
        match Key::from_pem(&pem) {
            Ok(public_keys) => keys.extend(public_keys),
            Err(problem) => env.problem(&name("PUBLIC_KEY"), problem),
        }
    }
    let mut keys = KeySource::Fixed(keys);
    if let Some(url) = jwks_url {
        match http_url(&url) {
            Some(url) => keys = KeySource::Jwks(url),
            None => {
                let problem = "must be an http or https URL without placeholders";
                env.problem(&name("JWKS_URL"), problem);
            }
        }
    }
    Some(TokenRules {
        keys,
        audience,
        issuer,
    })
}

/// Refuses a template such as `{{name}}`, which other servers fill with a part of a claim.
fn http_url(text: &str) -> Option<Url> {
    let url = Url::parse(text).ok()?;
    let is_supported = outgoing::is_http(&url) && !text.contains("{{");
    is_supported.then_some(url)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::testing::{FIXTURES, SECRET};

    fn load(variables: &[(&str, &str)]) -> (TokenSettings, Vec<String>) {
        let mut env = EnvReader::of(variables);
        let settings = read(&mut env);
        let (problems, unknown) = env.finish();
        assert!(unknown.is_empty(), "{unknown:?}");
        (settings, problems)
    }

    fn keys(rules: &TokenRules) -> usize {
        match &rules.keys {
            KeySource::Fixed(keys) => keys.len(),
            KeySource::Jwks(_) => panic!("these are keys at an endpoint"),
        }
    }

    #[test]
    fn reads_both_kinds_of_settings() {
        let public_key = FIXTURES["public_keys"]["p256"].as_str().unwrap();
        let (settings, problems) = load(&[
            ("TOKEN_HMAC_SECRET", SECRET),
            ("TOKEN_HMAC_PREVIOUS_SECRET", SECRET),
            ("TOKEN_PUBLIC_KEY", public_key),
            ("TOKEN_AUDIENCE", "realtime"),
            ("TOKEN_ISSUER", "shop"),
            ("SUBSCRIPTION_TOKEN_JWKS_URL", "https://id.example/keys"),
        ]);
        assert_eq!(problems, [""; 0]);
        assert_eq!(keys(&settings.connections), 3 + 3 + 1);
        assert_eq!(settings.connections.audience.as_deref(), Some("realtime"));
        assert_eq!(settings.connections.issuer.as_deref(), Some("shop"));
        let subscriptions = settings.subscriptions.unwrap();
        assert!(subscriptions.audience.is_none());
        assert!(
            matches!(&subscriptions.keys, KeySource::Jwks(url) if url.as_str() == "https://id.example/keys")
        );
    }

    #[test]
    fn has_no_keys_by_default() {
        let (settings, problems) = load(&[]);
        assert_eq!(problems, [""; 0]);
        assert_eq!(keys(&settings.connections), 0);
        assert!(settings.subscriptions.is_none());
    }

    #[test]
    fn explains_problems_without_values() {
        let short = "hunter2-hunter2-hunter2-hunter2";
        assert_eq!(short.len(), MIN_SECRET_BYTES - 1);
        for (variables, problem) in [
            (
                vec![("TOKEN_HMAC_SECRET", short)],
                "TOKEN_HMAC_SECRET must have at least 32 bytes",
            ),
            (
                vec![
                    ("TOKEN_HMAC_SECRET", SECRET),
                    ("TOKEN_HMAC_PREVIOUS_SECRET", short),
                ],
                "TOKEN_HMAC_PREVIOUS_SECRET must have at least 32 bytes",
            ),
            (
                vec![("TOKEN_HMAC_PREVIOUS_SECRET", SECRET)],
                "TOKEN_HMAC_PREVIOUS_SECRET needs SOUS_REALTIME_TOKEN_HMAC_SECRET",
            ),
            (
                vec![("TOKEN_PUBLIC_KEY", "hunter2")],
                "TOKEN_PUBLIC_KEY has no PUBLIC KEY block",
            ),
            (
                vec![("TOKEN_JWKS_URL", "hunter2")],
                "TOKEN_JWKS_URL must be an http or https URL",
            ),
            (
                vec![("TOKEN_JWKS_URL", "ftp://hunter2/keys")],
                "TOKEN_JWKS_URL must be an http or https URL",
            ),
            (
                vec![("TOKEN_JWKS_URL", "https://hunter2/{{realm}}/keys")],
                "TOKEN_JWKS_URL must be an http or https URL without placeholders",
            ),
            (
                vec![
                    ("TOKEN_JWKS_URL", "https://hunter2/keys"),
                    ("TOKEN_HMAC_SECRET", SECRET),
                ],
                "TOKEN_JWKS_URL cannot be used together with SOUS_REALTIME_TOKEN_HMAC_SECRET",
            ),
            (
                vec![("SUBSCRIPTION_TOKEN_AUDIENCE", "hunter2")],
                "SUBSCRIPTION_TOKEN_AUDIENCE needs a key: SOUS_REALTIME_SUBSCRIPTION_TOKEN_HMAC_SECRET",
            ),
            (
                vec![("TOKEN_ISSUER", "hunter2")],
                "TOKEN_ISSUER needs a key",
            ),
        ] {
            let (_, problems) = load(&variables);
            assert_eq!(problems.len(), 1, "{problems:?}");
            assert!(
                problems[0].starts_with(&format!("{PREFIX}{problem}")),
                "{problems:?}"
            );
            assert!(!problems[0].contains("hunter2"), "{problems:?}");
            assert!(!problems[0].contains(SECRET), "{problems:?}");
        }
    }
}
