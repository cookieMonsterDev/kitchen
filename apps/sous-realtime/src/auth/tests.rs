use serde_json::{Value, json};

use super::{
    testing::{FIXTURES, Provider, SECRET, sign, token},
    *,
};
use crate::access::{Credentials, Overrides};

fn rules(keys: Vec<Key>) -> TokenRules {
    TokenRules {
        keys: KeySource::Fixed(keys),
        ..TokenRules::default()
    }
}

fn auth(connections: TokenRules) -> Auth {
    let settings = TokenSettings {
        connections,
        subscriptions: None,
    };
    Auth::new(settings).unwrap()
}

/// Checks tokens with [`SECRET`].
fn with_secret() -> Auth {
    auth(rules(Key::from_secret(SECRET.as_bytes())))
}

fn now() -> u64 {
    let time = std::time::UNIX_EPOCH.elapsed();
    time.unwrap().as_secs()
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap()
}

/// The keys that the PEM of a fixture holds.
fn public_key(name: &str) -> Vec<Key> {
    Key::from_pem(text(&FIXTURES["public_keys"][name])).unwrap()
}

fn replace_part(token: &str, index: usize, part: &str) -> String {
    let mut parts: Vec<_> = token.split('.').collect();
    parts[index] = part;
    parts.join(".")
}

async fn admission(claims: Value) -> Result<Admission, TokenError> {
    with_secret().admission(&token(&claims)).await
}

async fn subscription(claims: Value) -> Result<SubscriptionToken, TokenError> {
    with_secret().subscription(&token(&claims)).await
}

#[tokio::test]
async fn checks_every_algorithm_with_keys_from_pem() {
    let all_keys: String = FIXTURES["public_keys"]
        .as_object()
        .unwrap()
        .values()
        .map(text)
        .collect();
    let auth = auth(rules(Key::from_pem(&all_keys).unwrap()));
    let tokens = FIXTURES["tokens"].as_object().unwrap();
    assert_eq!(tokens.len(), 10);
    let other_claims = token(&json!({"sub": "43"}));
    let other_claims = other_claims.split('.').nth(1).unwrap();
    for (algorithm, token) in tokens {
        let token = text(token);
        let admission = auth.admission(token).await;
        assert_eq!(admission.unwrap().credentials.user, "42", "{algorithm}");

        let tampered = replace_part(token, 1, other_claims);
        let result = auth.admission(&tampered).await;
        assert_eq!(result, Err(TokenError::Invalid), "{algorithm}");
    }
}

#[tokio::test]
async fn checks_hmac_with_every_hash() {
    for token in FIXTURES["hmac_tokens"].as_object().unwrap().values() {
        let admission = with_secret().admission(text(token)).await.unwrap();
        assert_eq!(admission.credentials.user, "42");
    }
}

#[tokio::test]
async fn refuses_a_token_from_somebody_else() {
    let other_secret = sign(
        &json!({"alg": "HS256"}),
        &json!({"sub": "42", "exp": 1}),
        "another secret with more than 32 bytes",
    );
    let result = with_secret().admission(&other_secret).await;
    // Not `Expired`: that is only said of a token with a valid signature.
    assert_eq!(result, Err(TokenError::Invalid));

    let auth = auth(rules(public_key("other-rsa")));
    for algorithm in ["RS256", "PS256"] {
        let result = auth.admission(text(&FIXTURES["tokens"][algorithm])).await;
        assert_eq!(result, Err(TokenError::Invalid), "{algorithm}");
    }
}

#[tokio::test]
async fn uses_a_key_only_with_its_own_algorithms() {
    let claims = json!({"sub": "42"});
    let pem = text(&FIXTURES["public_keys"]["rsa"]);
    let with_public_key = auth(rules(public_key("rsa")));
    // Everybody knows the public key, so it must never be the secret of an HMAC.
    let confused = sign(&json!({"alg": "HS256"}), &claims, pem);
    assert_eq!(
        with_public_key.admission(&confused).await,
        Err(TokenError::Invalid)
    );

    for algorithm in ["none", "None", "hs256", "HS384", "RS256", "ES256", ""] {
        let token = sign(&json!({"alg": algorithm}), &claims, SECRET);
        let result = with_secret().admission(&token).await;
        assert_eq!(result, Err(TokenError::Invalid), "{algorithm}");
        let result = with_secret().admission(&replace_part(&token, 2, "")).await;
        assert_eq!(result, Err(TokenError::Invalid), "{algorithm} unsigned");
    }
}

#[tokio::test]
async fn refuses_what_is_not_a_token() {
    let valid = token(&json!({"sub": "42"}));
    let critical = sign(
        &json!({"alg": "HS256", "crit": ["b64"], "b64": false}),
        &json!({"sub": "42"}),
        SECRET,
    );
    let extra_part = format!("{valid}.{}", valid.split('.').nth(2).unwrap());
    for text in ["", ".", "..", "a.b", "a.b.c", "{}", "é.é.é"] {
        let result = with_secret().admission(text).await;
        assert_eq!(result, Err(TokenError::Invalid), "{text}");
    }
    for token in [critical, extra_part, format!("{valid}=")] {
        let result = with_secret().admission(&token).await;
        assert_eq!(result, Err(TokenError::Invalid), "{token}");
    }
    for claims in [json!(["42"]), json!("42"), json!({"sub": 42})] {
        let result = admission(claims.clone()).await;
        assert_eq!(result, Err(TokenError::Invalid), "{claims}");
    }
}

#[tokio::test]
async fn refuses_claims_in_an_array() {
    // Serde also reads an array into a struct, by the position of the fields.
    for length in 0..=16 {
        for place in 0..=length {
            let mut claims = vec![Value::Null; length];
            if let Some(claim) = claims.get_mut(place) {
                *claim = json!("news");
            }
            let claims = Value::from(claims);
            let result = admission(claims.clone()).await;
            assert_eq!(result, Err(TokenError::Invalid), "{claims}");
            let result = subscription(claims.clone()).await;
            assert_eq!(result, Err(TokenError::Invalid), "{claims}");
        }
    }
}

#[tokio::test]
async fn without_a_key_no_token_is_valid() {
    let auth = Auth::new(TokenSettings::default()).unwrap();
    let token = token(&json!({"sub": "42", "channel": "news"}));
    assert_eq!(auth.admission(&token).await, Err(TokenError::Invalid));
    assert_eq!(auth.subscription(&token).await, Err(TokenError::Invalid));
}

#[tokio::test]
async fn accepts_the_previous_secret() {
    let previous_secret = "the secret from before, with 32 bytes";
    let keys = [SECRET, previous_secret].map(|secret| Key::from_secret(secret.as_bytes()));
    let auth = auth(rules(keys.concat()));
    for secret in [SECRET, previous_secret] {
        let token = sign(&json!({"alg": "HS256"}), &json!({"sub": "42"}), secret);
        assert!(auth.admission(&token).await.is_ok());
    }
}

#[tokio::test]
async fn reads_the_end_of_a_connection() {
    let (past, future) = (now() - 5, now() + 1000);
    for (claims, expire_at) in [
        (json!({}), None),
        (json!({"exp": null}), None),
        (json!({"exp": future}), Some(future)),
        (json!({"exp": future as f64 + 0.5}), Some(future)),
        (json!({"exp": future, "nbf": past}), Some(future)),
        (json!({"exp": future, "expire_at": null}), Some(future)),
        (json!({"exp": future, "expire_at": 0}), None),
        (
            json!({"exp": future, "expire_at": future + 1}),
            Some(future + 1),
        ),
        // The caller decides what to do with it.
        (json!({"expire_at": past}), Some(past)),
    ] {
        let admission = admission(claims.clone()).await.unwrap();
        assert_eq!(admission.credentials.expire_at, expire_at, "{claims}");
    }
    for claims in [json!({"exp": "soon"}), json!({"expire_at": -1})] {
        let result = admission(claims.clone()).await;
        assert_eq!(result, Err(TokenError::Invalid), "{claims}");
    }
}

#[tokio::test]
async fn tells_that_a_token_is_not_valid_now() {
    for claims in [
        json!({"exp": now()}),
        json!({"exp": now() - 5}),
        json!({"exp": 0}),
        json!({"exp": -1}),
        json!({"exp": now() - 5, "expire_at": now() + 1000}),
        // Not valid yet. The client can come back.
        json!({"nbf": now() + 60}),
        // Also wrong in another way.
        json!({"exp": 1, "sub": 42}),
    ] {
        let result = admission(claims.clone()).await;
        assert_eq!(result, Err(TokenError::Expired), "{claims}");
    }
    for claims in [
        json!({"channel": "news", "exp": now() - 5}),
        json!({"channel": "news", "nbf": now() + 60}),
        json!({"exp": now() - 5}),
    ] {
        let result = subscription(claims.clone()).await;
        assert_eq!(result, Err(TokenError::Expired), "{claims}");
    }
}

#[tokio::test]
async fn checks_the_audience_and_the_issuer() {
    let auth = auth(TokenRules {
        audience: Some("realtime".to_owned()),
        issuer: Some("shop".to_owned()),
        ..rules(Key::from_secret(SECRET.as_bytes()))
    });
    for (claims, is_valid) in [
        (json!({"aud": "realtime", "iss": "shop"}), true),
        (json!({"aud": ["api", "realtime"], "iss": "shop"}), true),
        (json!({"aud": "api", "iss": "shop"}), false),
        (json!({"aud": ["api"], "iss": "shop"}), false),
        (json!({"aud": [], "iss": "shop"}), false),
        (json!({"iss": "shop"}), false),
        (json!({"aud": "realtime", "iss": "blog"}), false),
        (json!({"aud": "realtime"}), false),
        // It would not become valid with a new time.
        (json!({"aud": "api", "iss": "shop", "exp": 1}), false),
    ] {
        let expected = (!is_valid).then_some(TokenError::Invalid);
        let result = auth.admission(&token(&claims)).await;
        assert_eq!(result.err(), expected, "{claims}");
        let mut claims = claims;
        claims["channel"] = json!("news");
        let result = auth.subscription(&token(&claims)).await;
        assert_eq!(result.err(), expected, "{claims}");
    }
    let unchecked = json!({"aud": "api", "iss": "blog"});
    assert!(admission(unchecked).await.is_ok());
}

#[tokio::test]
async fn reads_what_a_connection_gets() {
    let claims = json!({
        "sub": "42",
        "info": {"name": "Ann"},
        "meta": {"plan": "free"},
        "hidden": true,
        "channels": ["news", "chat:1", "news"],
        "unknown": [1],
    });
    let expected = Admission {
        credentials: Credentials {
            user: "42".to_owned(),
            info: r#"{"name":"Ann"}"#.into(),
            meta: r#"{"plan":"free"}"#.into(),
            expire_at: None,
            is_hidden: Some(true),
        },
        data: Default::default(),
        subscriptions: vec![
            ("chat:1".to_owned(), Grant::default()),
            ("news".to_owned(), Grant::default()),
        ],
    };
    assert_eq!(admission(claims).await, Ok(expected));

    let nothing = json!({"sub": null, "info": null, "channels": null, "subs": null});
    assert_eq!(admission(nothing).await, Ok(Admission::default()));
    let binary = admission(json!({"info": {}, "b64info": "AAE="})).await;
    assert_eq!(binary.unwrap().credentials.info.as_ref(), [0, 1]);
    let broken = admission(json!({"b64info": "?"})).await;
    assert_eq!(broken, Err(TokenError::Invalid));
}

#[tokio::test]
async fn reads_the_options_of_subscriptions_by_the_server() {
    let admission = admission(json!({
        "channels": ["b", "c"],
        "subs": {
            "a": {"data": {"x": 1}, "b64info": "AAE=", "override": {"presence": {"value": true}}},
            "b": null,
        },
    }));
    let options = Grant {
        info: vec![0, 1].into(),
        data: r#"{"x":1}"#.into(),
        overrides: Overrides {
            presence: Some(true),
            ..Overrides::default()
        },
        ..Grant::default()
    };
    let expected = [
        ("a".to_owned(), options),
        ("b".to_owned(), Grant::default()),
        ("c".to_owned(), Grant::default()),
    ];
    assert_eq!(admission.await.unwrap().subscriptions, expected);
}

#[tokio::test]
async fn reads_what_a_subscription_gets() {
    let expire_at = now() + 1000;
    let claims = json!({
        "sub": "42",
        "channel": "news",
        "exp": expire_at,
        "info": {"name": "Ann"},
        "b64data": "AAE=",
        "ids": ["7", "8"],
        "override": {"join_leave": {"value": true}},
    });
    let expected = SubscriptionToken {
        user: "42".to_owned(),
        channel: "news".to_owned(),
        grant: Grant {
            info: r#"{"name":"Ann"}"#.into(),
            data: vec![0, 1].into(),
            expire_at: Some(expire_at),
            ids: Some(vec!["7".to_owned(), "8".to_owned()]),
            overrides: Overrides {
                join_leave: Some(true),
                ..Overrides::default()
            },
        },
    };
    assert_eq!(subscription(claims.clone()).await, Ok(expected));

    let mut endless = claims;
    endless["expire_at"] = json!(0);
    let token = subscription(endless).await.unwrap();
    assert_eq!(token.grant.expire_at, None);

    let binary = json!({"channel": "news", "b64info": "AAE="});
    let token = subscription(binary).await.unwrap();
    assert_eq!(token.grant.info, vec![0, 1]);

    let token = subscription(json!({"channel": "news"})).await.unwrap();
    assert_eq!((token.user.as_str(), token.grant), ("", Grant::default()));
}

#[tokio::test]
async fn keeps_the_two_kinds_of_tokens_apart() {
    let for_subscription = json!({"sub": "42", "channel": "news"});
    assert_eq!(admission(for_subscription).await, Err(TokenError::Invalid));
    let for_connection = json!({"sub": "42"});
    assert_eq!(subscription(for_connection).await, Err(TokenError::Invalid));
}

#[tokio::test]
async fn checks_subscriptions_only_with_their_own_settings() {
    let own_secret = "only for subscriptions, with 32 bytes";
    let settings = TokenSettings {
        connections: rules(Key::from_secret(SECRET.as_bytes())),
        subscriptions: Some(rules(Key::from_secret(own_secret.as_bytes()))),
    };
    let auth = Auth::new(settings).unwrap();
    let header = json!({"alg": "HS256"});
    for (secret, is_own) in [(SECRET, false), (own_secret, true)] {
        let for_subscription = sign(&header, &json!({"channel": "news"}), secret);
        let result = auth.subscription(&for_subscription).await;
        assert_eq!(result.is_ok(), is_own);
        let for_connection = sign(&header, &json!({}), secret);
        let result = auth.admission(&for_connection).await;
        assert_eq!(result.is_ok(), !is_own);
    }
}

#[tokio::test]
async fn checks_tokens_with_the_keys_of_an_identity_provider() {
    let provider = Provider::start(&FIXTURES["jwks"]).await;
    let auth = auth(TokenRules {
        keys: KeySource::Jwks(provider.url.clone()),
        ..TokenRules::default()
    });
    for (algorithm, token) in FIXTURES["tokens"].as_object().unwrap() {
        let admission = auth.admission(text(token)).await;
        assert_eq!(admission.unwrap().credentials.user, "42", "{algorithm}");
    }
    assert_eq!(provider.requests(), 1);

    let claims = json!({"sub": "42"});
    let without_id = token(&claims);
    let wrong_kind = sign(&json!({"alg": "HS256", "kid": "rsa"}), &claims, SECRET);
    for token in [without_id, wrong_kind] {
        assert_eq!(auth.admission(&token).await, Err(TokenError::Invalid));
    }
    assert_eq!(provider.requests(), 1);
}
