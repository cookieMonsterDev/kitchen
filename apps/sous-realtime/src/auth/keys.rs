//! The keys with which tokens are checked, from secrets, PEM and JSON Web Key Sets.

use std::{collections::HashMap, fmt, sync::Arc};

use aws_lc_rs::{
    encoding::AsDer,
    hmac,
    rsa::PublicEncryptingKey,
    signature::{
        ECDSA_P256_SHA256_FIXED, ECDSA_P384_SHA384_FIXED, ECDSA_P521_SHA512_FIXED, ED25519,
        ParsedPublicKey, RSA_PKCS1_2048_8192_SHA256, RSA_PKCS1_2048_8192_SHA384,
        RSA_PKCS1_2048_8192_SHA512, RSA_PSS_2048_8192_SHA256, RSA_PSS_2048_8192_SHA384,
        RSA_PSS_2048_8192_SHA512, RsaPublicKeyComponents, VerificationAlgorithm,
    },
};
use rustls_pki_types::pem::{PemObject, SectionKind};
use serde::Deserialize;
use serde_json::value::RawValue;

use super::decode;

const SECRET_ALGORITHMS: [(&str, hmac::Algorithm); 3] = [
    ("HS256", hmac::HMAC_SHA256),
    ("HS384", hmac::HMAC_SHA384),
    ("HS512", hmac::HMAC_SHA512),
];

const RSA_ALGORITHMS: [(&str, &dyn VerificationAlgorithm); 6] = [
    ("RS256", &RSA_PKCS1_2048_8192_SHA256),
    ("RS384", &RSA_PKCS1_2048_8192_SHA384),
    ("RS512", &RSA_PKCS1_2048_8192_SHA512),
    ("PS256", &RSA_PSS_2048_8192_SHA256),
    ("PS384", &RSA_PSS_2048_8192_SHA384),
    ("PS512", &RSA_PSS_2048_8192_SHA512),
];

const CURVE_ALGORITHMS: [(&str, &dyn VerificationAlgorithm); 4] = [
    ("ES256", &ECDSA_P256_SHA256_FIXED),
    ("ES384", &ECDSA_P384_SHA384_FIXED),
    ("ES512", &ECDSA_P521_SHA512_FIXED),
    ("EdDSA", &ED25519),
];

/// A key for one algorithm. A key that fits several algorithms becomes one `Key` for each, so the
/// algorithm that a token names can never be used with a key of another kind.
#[derive(Clone)]
pub struct Key {
    algorithm: &'static str,
    verifier: Verifier,
}

#[derive(Clone)]
enum Verifier {
    Secret(hmac::Key),
    Public(ParsedPublicKey),
}

/// The keys of a JSON Web Key Set by their ID (`kid`).
pub type KeySet = HashMap<String, Arc<[Key]>>;

impl Key {
    pub fn from_secret(secret: &[u8]) -> Vec<Self> {
        let keys = SECRET_ALGORITHMS.map(|(algorithm, kind)| Self {
            algorithm,
            verifier: Verifier::Secret(hmac::Key::new(kind, secret)),
        });
        keys.into()
    }

    /// Reads `PUBLIC KEY` blocks. The error says what is wrong without quoting the text.
    pub fn from_pem(pem: &str) -> Result<Vec<Self>, String> {
        let mut keys = Vec::new();
        for (number, block) in (1..).zip(<(SectionKind, Vec<u8>)>::pem_slice_iter(pem.as_bytes())) {
            let block = block.map_err(|_| format!("block {number} is not valid PEM"))?;
            let found = match block {
                (SectionKind::PublicKey, der) => Self::from_der(&der),
                _ => Vec::new(),
            };
            if found.is_empty() {
                return Err(format!(
                    "block {number} is not a public key for tokens, expected RSA with 2048 to \
                     8192 bits, ECDSA with P-256, P-384 or P-521, or Ed25519"
                ));
            }
            keys.extend(found);
        }
        if keys.is_empty() {
            return Err("has no PUBLIC KEY block in PEM format".to_owned());
        }
        Ok(keys)
    }

    /// Reads a `SubjectPublicKeyInfo`. Returns nothing when no algorithm can use the key.
    fn from_der(der: &[u8]) -> Vec<Self> {
        // `ParsedPublicKey` would only refuse an RSA key with a wrong length later, for each token.
        if PublicEncryptingKey::from_der(der).is_ok() {
            return Self::parse(&RSA_ALGORITHMS, der);
        }
        Self::parse(&CURVE_ALGORITHMS, der)
    }

    /// Makes a key for each of the algorithms that accept it.
    fn parse(
        algorithms: &[(&'static str, &'static dyn VerificationAlgorithm)],
        key: &[u8],
    ) -> Vec<Self> {
        let parse = |&(algorithm, kind)| {
            let key = ParsedPublicKey::new(kind, key).ok()?;
            Some(Self {
                algorithm,
                verifier: Verifier::Public(key),
            })
        };
        algorithms.iter().filter_map(parse).collect()
    }

    /// Whether the signature was made by the owner of the key with this algorithm.
    pub fn verifies(&self, algorithm: &str, message: &[u8], signature: &[u8]) -> bool {
        self.algorithm == algorithm
            && match &self.verifier {
                Verifier::Secret(key) => hmac::verify(key, message, signature).is_ok(),
                Verifier::Public(key) => key.verify_sig(message, signature).is_ok(),
            }
    }
}

impl fmt::Debug for Key {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "[key for {}]", self.algorithm)
    }
}

/// Reads a JSON Web Key Set. It may hold keys that are not for tokens, or of a kind that this
/// server does not know. These are left out.
pub fn from_jwks(json: &[u8]) -> serde_json::Result<KeySet> {
    #[derive(Deserialize)]
    struct Answer<'a> {
        #[serde(borrow)]
        keys: Vec<&'a RawValue>,
    }
    let answer: Answer = serde_json::from_slice(json)?;
    let mut set = HashMap::<String, Vec<Key>>::new();
    for key in answer.keys {
        if let Ok(key) = serde_json::from_str::<Jwk>(key.get()) {
            let keys = key.keys().unwrap_or_default();
            set.entry(key.kid).or_default().extend(keys);
        }
    }
    let usable = set.into_iter().filter(|(_, keys)| !keys.is_empty());
    Ok(usable.map(|(id, keys)| (id, keys.into())).collect())
}

/// A public key of a set. One without an ID could not be found.
#[derive(Deserialize)]
struct Jwk {
    kid: String,
    r#use: Option<String>,
    alg: Option<String>,
    #[serde(flatten)]
    material: Material,
}

/// There is no `oct`, a secret: everybody who can read the set could make tokens with it.
#[derive(Deserialize)]
#[serde(tag = "kty")]
enum Material {
    #[serde(rename = "RSA")]
    Rsa { n: String, e: String },
    #[serde(rename = "EC")]
    Ec { x: String, y: String },
    #[serde(rename = "OKP")]
    Okp { crv: String, x: String },
}

impl Jwk {
    fn keys(&self) -> Option<Vec<Key>> {
        if self.r#use.as_deref().is_some_and(|usage| usage != "sig") {
            return None;
        }
        let mut keys = match &self.material {
            Material::Rsa { n, e } => {
                let (n, e) = (decode(n)?, decode(e)?);
                let key: PublicEncryptingKey = RsaPublicKeyComponents { n, e }.try_into().ok()?;
                Key::from_der(key.as_der().ok()?.as_ref())
            }
            Material::Ec { x, y } => {
                // The uncompressed form of a point (SEC 1). Its length tells the curve.
                let point = [vec![4], decode(x)?, decode(y)?].concat();
                Key::parse(&CURVE_ALGORITHMS, &point)
            }
            Material::Okp { crv, x } if crv == "Ed25519" => {
                Key::parse(&CURVE_ALGORITHMS, &decode(x)?)
            }
            Material::Okp { .. } => return None,
        };
        if let Some(algorithm) = &self.alg {
            keys.retain(|key| key.algorithm == algorithm);
        }
        Some(keys)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::auth::testing::FIXTURES;

    fn algorithms(keys: &[Key]) -> Vec<&str> {
        keys.iter().map(|key| key.algorithm).collect()
    }

    /// Reads a set with one key of the fixtures, after a change.
    fn change_key(name: &str, change: impl Fn(&mut Value)) -> KeySet {
        let keys = FIXTURES["jwks"]["keys"].as_array().unwrap();
        let mut key = keys.iter().find(|key| key["kid"] == name).unwrap().clone();
        change(&mut key);
        from_jwks(json!({"keys": [key]}).to_string().as_bytes()).unwrap()
    }

    #[test]
    fn gives_a_key_only_the_algorithms_of_its_kind() {
        let rsa = ["RS256", "RS384", "RS512", "PS256", "PS384", "PS512"];
        let jwks = from_jwks(FIXTURES["jwks"].to_string().as_bytes()).unwrap();
        for (name, expected) in [
            ("rsa", rsa.as_slice()),
            ("p256", &["ES256"]),
            ("p384", &["ES384"]),
            ("p521", &["ES512"]),
            ("ed25519", &["EdDSA"]),
        ] {
            let pem = FIXTURES["public_keys"][name].as_str().unwrap();
            assert_eq!(algorithms(&Key::from_pem(pem).unwrap()), expected);
            assert_eq!(algorithms(&jwks[name]), expected);
        }
        let secret = Key::from_secret(b"hunter2");
        assert_eq!(algorithms(&secret), ["HS256", "HS384", "HS512"]);
    }

    #[test]
    fn refuses_pem_without_a_usable_key() {
        let valid = FIXTURES["public_keys"]["p256"].as_str().unwrap();
        for (name, pem) in FIXTURES["unusable_public_keys"].as_object().unwrap() {
            let pem = format!("{valid}{}", pem.as_str().unwrap());
            let problem = Key::from_pem(&pem).unwrap_err();
            assert!(problem.starts_with("block 2 is not a public"), "{name}");
        }
        let private = valid.replace("PUBLIC", "PRIVATE");
        let problem = Key::from_pem(&private).unwrap_err();
        assert!(problem.starts_with("block 1 is not a public"), "{problem}");
        for (pem, expected) in [
            ("hunter2", "has no PUBLIC KEY block"),
            (
                "-----BEGIN PUBLIC KEY-----\nhunter2",
                "block 1 is not valid",
            ),
            (
                "-----BEGIN PUBLIC KEY-----\nhunter2!\n-----END PUBLIC KEY-----",
                "block 1 is not valid",
            ),
        ] {
            let problem = Key::from_pem(pem).unwrap_err();
            assert!(problem.starts_with(expected), "{problem}");
            assert!(!problem.contains("hunter2"), "{problem}");
        }
    }

    #[test]
    fn respects_what_a_set_says_about_a_key() {
        let only = change_key("rsa", |key| key["alg"] = json!("RS512"));
        assert_eq!(algorithms(&only["rsa"]), ["RS512"]);
        let for_signatures = change_key("rsa", |key| key["use"] = json!("sig"));
        assert_eq!(for_signatures["rsa"].len(), 6);

        let is_left_out = |name: &str, field: &str, value: Value| {
            let set = change_key(name, |key| key[field] = value.clone());
            assert!(set.is_empty(), "{field}: {value}");
        };
        is_left_out("rsa", "use", json!("enc"));
        is_left_out("rsa", "alg", json!("RSA-OAEP"));
        is_left_out("p256", "alg", json!("HS256"));
        is_left_out("ed25519", "crv", json!("X25519"));
        is_left_out("p256", "x", json!("AAAA"));
        is_left_out("p256", "kty", json!("unknown"));
        is_left_out("p256", "kid", Value::Null);
    }

    #[test]
    fn keeps_the_good_keys_of_a_set() {
        let mut set = FIXTURES["jwks"].clone();
        let keys = set["keys"].as_array_mut().unwrap();
        // A secret in a public place could not prove anything.
        keys.push(json!({"kid": "secret", "kty": "oct", "k": "aHVudGVyMg"}));
        keys.push(json!({"kid": "new", "kty": "AKP", "pub": "AAAA"}));
        keys.push(json!("nonsense"));
        let set = from_jwks(set.to_string().as_bytes()).unwrap();
        assert_eq!(set.len(), 6);
        assert!(!set.contains_key("secret"));

        for json in ["", "[]", "{}", r#"{"keys": {}}"#, "<html>"] {
            assert!(from_jwks(json.as_bytes()).is_err(), "{json}");
        }
    }

    #[test]
    fn does_not_show_a_secret() {
        let shown = format!("{:?}", Key::from_secret(b"hunter2"));
        assert_eq!(shown, "[[key for HS256], [key for HS384], [key for HS512]]");
    }
}
