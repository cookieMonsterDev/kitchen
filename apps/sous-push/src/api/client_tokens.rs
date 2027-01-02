//! The tokens with which an app talks to `/v1/client`. The backend of the app signs them, and needs no
//! request to this server for that.

use std::{collections::BTreeSet, str::FromStr};

use serde::Deserialize;
use serde_json::value::RawValue;

use crate::{
    config::Apps,
    crypto::jwt,
    model::{AppName, Millis, Unknown},
};

/// What `aud` has before the name of the app.
const AUDIENCE_PREFIX: &str = "sous-push/";

const MAX_LIFETIME_SECONDS: f64 = 24.0 * 60.0 * 60.0;

/// How much the clocks of the backend and this server may differ.
const CLOCK_TOLERANCE_SECONDS: f64 = 30.0;

/// Scopes that a client token can grant in its `can` claim.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ClientScope {
    Devices,
    Topics,
    Preferences,
    Read,
    Socket,
}

impl ClientScope {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Devices => "devices",
            Self::Topics => "topics",
            Self::Preferences => "preferences",
            Self::Read => "read",
            Self::Socket => "socket",
        }
    }
}

impl FromStr for ClientScope {
    type Err = Unknown;

    fn from_str(name: &str) -> Result<Self, Unknown> {
        match name {
            "devices" => Ok(Self::Devices),
            "topics" => Ok(Self::Topics),
            "preferences" => Ok(Self::Preferences),
            "read" => Ok(Self::Read),
            "socket" => Ok(Self::Socket),
            _ => Err(Unknown("client_scope")),
        }
    }
}

/// Who an app speaks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Client {
    pub app: AppName,
    pub user: Box<str>,
    /// Set when the token is only for this device.
    pub device: Option<Box<str>>,
    pub can_register: bool,
    pub scopes: BTreeSet<ClientScope>,
}

impl Client {
    pub fn can(&self, scope: ClientScope) -> bool {
        match scope {
            ClientScope::Devices => self.can_register || self.scopes.contains(&scope),
            _ => self.scopes.contains(&scope),
        }
    }
}

/// Why a token is refused. The text is for the developer of the app, and has nothing of the token.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct InvalidToken(pub &'static str);

/// Checks tokens with the keys of the apps.
pub struct ClientTokens {
    apps: Apps,
}

#[derive(Deserialize)]
struct AudienceClaim {
    aud: Audience,
}

/// Many libraries write a list, also for one audience.
#[derive(Deserialize)]
#[serde(untagged)]
enum Audience {
    One(String),
    Several(Vec<String>),
}

#[derive(Deserialize)]
struct Claims {
    sub: Box<str>,
    /// Some libraries write times with a fraction.
    exp: f64,
    iat: f64,
    nbf: Option<f64>,
    device: Option<Box<str>>,
    /// What the token allows. It can name what only a newer version knows.
    can: Option<Vec<String>>,
}

impl ClientTokens {
    pub fn new(apps: &Apps) -> Self {
        Self { apps: apps.clone() }
    }

    /// Checks the signature and all claims.
    pub fn check(&self, token: &str, now: Millis) -> Result<Client, InvalidToken> {
        let AudienceClaim { aud } = jwt::unchecked_claims(token).ok_or(InvalidToken(
            "expected a JSON Web Token with the claim aud, which is sous-push/<app>",
        ))?;
        let app = aud.app().and_then(|name| self.apps.get(name));
        let signed = app.and_then(|app| {
            let mut keys = app.client_keys.iter();
            let claims: Box<RawValue> = keys.find_map(|key| key.verify(token))?;
            Some((app, claims))
        });
        // One answer for all three, so that nobody can find out which apps there are.
        let (app, claims) = signed.ok_or(InvalidToken(
            "aud must be sous-push/<app>, and the token signed with HS256 and one of the \
             client_secrets of this app, or with ES256 and one of its client_public_keys",
        ))?;
        let claims: Claims = serde_json::from_str(claims.get()).map_err(|_| {
            InvalidToken(
                "the claims must have sub as text, and exp and iat as numbers; device is text \
                 and can is a list",
            )
        })?;
        claims.check_times(now)?;
        if claims.sub.is_empty() {
            return Err(InvalidToken("sub must be the ID of the user"));
        }
        let scopes: BTreeSet<ClientScope> = match claims.can.as_deref() {
            Some(names) => names.iter().filter_map(|name| name.parse().ok()).collect(),
            None => [ClientScope::Devices].into(),
        };
        let can_register = scopes.contains(&ClientScope::Devices);
        Ok(Client {
            app: app.name.clone(),
            user: claims.sub,
            device: claims.device,
            can_register,
            scopes,
        })
    }
}

impl Audience {
    fn app(&self) -> Option<&str> {
        let audiences = match self {
            Self::One(audience) => std::slice::from_ref(audience),
            Self::Several(audiences) => audiences,
        };
        let mut audiences = audiences.iter();
        audiences.find_map(|audience| audience.strip_prefix(AUDIENCE_PREFIX))
    }
}

impl Claims {
    fn check_times(&self, now: Millis) -> Result<(), InvalidToken> {
        let now = now as f64 / 1000.0;
        let starts_at = self.nbf.map_or(self.iat, |nbf| nbf.max(self.iat));
        if self.exp - self.iat > MAX_LIFETIME_SECONDS {
            return Err(InvalidToken("exp must be at most 24 hours after iat"));
        }
        if now >= self.exp + CLOCK_TOLERANCE_SECONDS {
            return Err(InvalidToken("the token has expired; get a new one"));
        }
        if now < starts_at - CLOCK_TOLERANCE_SECONDS {
            return Err(InvalidToken(
                "the token is not valid yet; check the clock of the backend",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{path::Path, sync::Arc};

    use base64::{Engine, prelude::BASE64_URL_SAFE_NO_PAD};
    use rcgen::{KeyPair, PKCS_ECDSA_P256_SHA256};
    use serde_json::{Value, json};

    use super::*;
    use crate::{
        config::{App, Config, testing::CLIENT_SECRET},
        crypto::jwt::{EcKey, VerifyingKey},
        testing::APP,
    };

    const NOW: Millis = 1_800_000_000_000;

    fn tokens() -> ClientTokens {
        ClientTokens::new(&Config::for_tests(Path::new("unused.db")).apps)
    }

    /// Signs with HS256, as the backend does.
    fn sign(secret: &str, claims: &Value) -> String {
        use aws_lc_rs::hmac;
        let part = |json: &Value| BASE64_URL_SAFE_NO_PAD.encode(json.to_string());
        let text = format!("{}.{}", part(&json!({ "alg": "HS256" })), part(claims));
        let key = hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes());
        let signature = hmac::sign(&key, text.as_bytes());
        format!("{text}.{}", BASE64_URL_SAFE_NO_PAD.encode(signature))
    }

    /// The claims of a token of an hour. A change of `null` removes one.
    fn claims(changes: Value) -> Value {
        let now = NOW / 1000;
        let mut claims = json!({
            "aud": "sous-push/shop", "sub": "ann", "iat": now, "exp": now + 3600,
        });
        for (name, value) in changes.as_object().unwrap() {
            claims[name] = value.clone();
        }
        let claims = claims.as_object_mut().unwrap();
        claims.retain(|_, value| !value.is_null());
        json!(claims)
    }

    fn check(changes: Value) -> Result<Client, InvalidToken> {
        tokens().check(&sign(CLIENT_SECRET, &claims(changes)), NOW)
    }

    #[test]
    fn a_token_speaks_for_one_user_of_one_app() {
        let expected = Client {
            app: APP.into(),
            user: "ann".into(),
            device: None,
            can_register: true,
            scopes: [ClientScope::Devices].into(),
        };
        assert_eq!(check(json!({})), Ok(expected.clone()));
        let audiences = json!(["https://other.example", "sous-push/shop"]);
        assert_eq!(check(json!({ "aud": audiences })), Ok(expected.clone()));
        let own = Client {
            device: Some("phone-1".into()),
            ..expected
        };
        assert_eq!(check(json!({ "device": "phone-1" })), Ok(own));
    }

    #[test]
    fn a_token_can_allow_less_than_registration() {
        for (can, can_register) in [
            (json!(["devices"]), true),
            (json!(["topics", "devices"]), true),
            (json!(["topics"]), false),
            (json!([]), false),
        ] {
            let client = check(json!({ "can": can })).unwrap();
            assert_eq!(client.can_register, can_register, "{can}");
        }
    }

    #[test]
    fn nobody_learns_which_apps_there_are() {
        let tokens = tokens();
        let check = |secret: &str, audience: &str| {
            let token = sign(secret, &claims(json!({ "aud": audience })));
            tokens.check(&token, NOW).unwrap_err()
        };
        let wrong_key = check("another secret of 32 bytes or more", "sous-push/shop");
        for audience in [
            "sous-push/bare",
            "sous-push/unknown",
            "sous-push/",
            "shop",
            "",
        ] {
            assert_eq!(check(CLIENT_SECRET, audience), wrong_key, "{audience}");
        }
    }

    #[test]
    fn refuses_a_token_outside_its_time() {
        let now = NOW / 1000;
        for (iat, exp, problem) in [
            (now - 60, now, None),
            (now - 60, now - 29, None),
            (now - 60, now - 30, Some("the token has expired")),
            (now + 30, now + 60, None),
            (now + 31, now + 60, Some("not valid yet")),
            (now, now + 86_400, None),
            (now, now + 86_401, Some("at most 24 hours")),
        ] {
            let result = check(json!({ "iat": iat, "exp": exp }));
            let message = result.err().map(|error| error.0).unwrap_or_default();
            assert_eq!(message.is_empty(), problem.is_none(), "{message}");
            assert!(message.contains(problem.unwrap_or_default()), "{message}");
        }
        assert!(check(json!({ "nbf": now + 30 })).is_ok());
        assert!(check(json!({ "nbf": now + 31 })).is_err());
        assert!(check(json!({ "exp": now as f64 + 0.5 })).is_ok());
    }

    #[test]
    fn refuses_wrong_claims_without_quoting_them() {
        for (changes, problem) in [
            (json!({ "aud": null }), "with the claim aud"),
            (json!({ "aud": 7 }), "with the claim aud"),
            (json!({ "sub": null }), "sub as text"),
            (json!({ "sub": "" }), "sub must be"),
            (json!({ "sub": 7 }), "sub as text"),
            (json!({ "exp": null }), "exp and iat as numbers"),
            (json!({ "iat": null }), "exp and iat as numbers"),
            (json!({ "exp": "hunter2" }), "exp and iat as numbers"),
            (json!({ "device": ["hunter2"] }), "device is text"),
            (json!({ "can": "hunter2" }), "can is a list"),
        ] {
            let message = check(changes.clone()).unwrap_err().0;
            assert!(message.contains(problem), "{changes}: {message}");
            assert!(!message.contains("hunter2"), "{message}");
        }
        for token in ["", "hunter2", "a.b.c"] {
            assert!(tokens().check(token, NOW).is_err());
        }
    }

    /// While a backend changes its key, or moves from a secret to a key pair.
    #[test]
    fn every_key_of_an_app_is_valid_for_it() {
        let pair = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
        let old = "the old secret for the tokens of apps";
        let app = App {
            client_keys: vec![
                VerifyingKey::from_secret(CLIENT_SECRET).unwrap(),
                VerifyingKey::from_secret(old).unwrap(),
                VerifyingKey::from_pem(&pair.public_key_pem()).unwrap(),
            ],
            ..App::bare(APP)
        };
        let tokens = ClientTokens::new(&[(APP.into(), Arc::new(app))].into());
        let claims = claims(json!({}));
        let private = EcKey::from_pem(&pair.serialize_pem()).unwrap();
        for token in [
            sign(CLIENT_SECRET, &claims),
            sign(old, &claims),
            private.sign(None, &claims),
        ] {
            assert!(tokens.check(&token, NOW).is_ok());
        }
        let stranger = EcKey::generate().sign(None, &claims);
        assert!(tokens.check(&stranger, NOW).is_err());
    }
}
