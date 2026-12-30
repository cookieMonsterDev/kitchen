//! JSON Web Tokens, with one algorithm for each key. A token never chooses its algorithm.

use std::fmt::{self, Debug, Formatter};

use aws_lc_rs::{
    agreement::{self, ECDH_P256},
    hmac,
    rand::SystemRandom,
    rsa,
    signature::{
        ECDSA_P256_SHA256_FIXED, ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair,
        ParsedPublicKey, RSA_PKCS1_SHA256, RSA_PSS_SHA256,
    },
};
use base64::{Engine, prelude::BASE64_URL_SAFE_NO_PAD};
use rustls_pki_types::{PrivateKeyDer, SubjectPublicKeyInfoDer, pem::PemObject};
use serde::{
    Deserialize, Serialize,
    de::{DeserializeOwned, IgnoredAny},
};
use serde_json::json;

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
#[error("not a key of the expected kind")]
pub struct InvalidKey;

/// A P-256 key, which signs with ES256.
pub struct EcKey(EcdsaKeyPair);

impl EcKey {
    /// Reads a key in PEM, such as the `.p8` file of Apple.
    pub fn from_pem(pem: &str) -> Result<Self, InvalidKey> {
        let key = PrivateKeyDer::from_pem_slice(pem.as_bytes()).map_err(|_| InvalidKey)?;
        let algorithm = &ECDSA_P256_SHA256_FIXED_SIGNING;
        EcdsaKeyPair::from_private_key_der(algorithm, key.secret_der())
            .map(Self)
            .map_err(|_| InvalidKey)
    }

    /// Reads the 32 bytes of a VAPID key in base64url.
    pub fn from_base64url(text: &str) -> Result<Self, InvalidKey> {
        let text = text.trim_end_matches('=');
        let secret = BASE64_URL_SAFE_NO_PAD
            .decode(text)
            .map_err(|_| InvalidKey)?;
        let public = agreement::PrivateKey::from_private_key(&ECDH_P256, &secret)
            .map_err(|_| InvalidKey)?
            .compute_public_key()
            .map_err(|_| InvalidKey)?;
        let algorithm = &ECDSA_P256_SHA256_FIXED_SIGNING;
        EcdsaKeyPair::from_private_key_and_public_key(algorithm, &secret, public.as_ref())
            .map(Self)
            .map_err(|_| InvalidKey)
    }

    /// The uncompressed point, which browsers get as `applicationServerKey`.
    pub fn public_key(&self) -> [u8; 65] {
        let key = self.0.public_key().as_ref();
        key.try_into().expect("a point of P-256 has 65 bytes")
    }

    /// Signs a token. `key_id` is the `kid` of its header.
    pub fn sign(&self, key_id: Option<&str>, claims: &impl Serialize) -> String {
        let text = signed_part("ES256", key_id, claims);
        let signature = self.0.sign(&SystemRandom::new(), text.as_bytes());
        join(text, signature.expect("a valid key can sign").as_ref())
    }

    #[cfg(test)]
    pub fn generate() -> Self {
        Self(EcdsaKeyPair::generate(&ECDSA_P256_SHA256_FIXED_SIGNING).unwrap())
    }
}

impl Debug for EcKey {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str("EcKey(hidden)")
    }
}

/// An RSA key, which signs with RS256. That takes half a millisecond.
pub struct RsaKey(rsa::KeyPair);

impl RsaKey {
    /// Reads a key in PEM, such as the one in the file of a Google service account.
    pub fn from_pem(pem: &str) -> Result<Self, InvalidKey> {
        let key = PrivateKeyDer::from_pem_slice(pem.as_bytes()).map_err(|_| InvalidKey)?;
        let key = match &key {
            PrivateKeyDer::Pkcs8(key) => rsa::KeyPair::from_pkcs8(key.secret_pkcs8_der()),
            PrivateKeyDer::Pkcs1(key) => rsa::KeyPair::from_der(key.secret_pkcs1_der()),
            _ => return Err(InvalidKey),
        };
        key.map(Self).map_err(|_| InvalidKey)
    }

    pub fn sign(&self, key_id: Option<&str>, claims: &impl Serialize) -> String {
        self.sign_with("RS256", &RSA_PKCS1_SHA256, key_id, claims)
    }

    /// Signs a token with RSASSA-PSS using SHA-256 (PS256), as HarmonyOS Push Kit v3 requires.
    pub fn sign_ps256(&self, key_id: Option<&str>, claims: &impl Serialize) -> String {
        self.sign_with("PS256", &RSA_PSS_SHA256, key_id, claims)
    }

    fn sign_with(
        &self,
        algorithm: &str,
        encoding: &'static dyn aws_lc_rs::signature::RsaEncoding,
        key_id: Option<&str>,
        claims: &impl Serialize,
    ) -> String {
        let text = signed_part(algorithm, key_id, claims);
        let mut signature = vec![0; self.0.public_modulus_len()];
        self.0
            .sign(
                encoding,
                &SystemRandom::new(),
                text.as_bytes(),
                &mut signature,
            )
            .expect("a valid key can sign");
        join(text, &signature)
    }

    #[cfg(test)]
    pub fn generate() -> Self {
        Self(rsa::KeyPair::generate(rsa::KeySize::Rsa2048).unwrap())
    }
}

impl Debug for RsaKey {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str("RsaKey(hidden)")
    }
}

/// A key that checks tokens which others signed.
pub enum VerifyingKey {
    Hs256(hmac::Key),
    Es256(ParsedPublicKey),
}

#[derive(Deserialize)]
struct Header {
    alg: String,
    /// Extensions that a reader must understand. This server knows none.
    crit: Option<IgnoredAny>,
}

impl VerifyingKey {
    /// A secret of the backend of an app. `None` when it has less than 32 bytes.
    pub fn from_secret(secret: &str) -> Option<Self> {
        let is_long = secret.len() >= 32;
        is_long.then(|| Self::Hs256(hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes())))
    }

    /// Reads a P-256 key in PEM.
    pub fn from_pem(pem: &str) -> Result<Self, InvalidKey> {
        let key =
            SubjectPublicKeyInfoDer::from_pem_slice(pem.as_bytes()).map_err(|_| InvalidKey)?;
        ParsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, key)
            .map(Self::Es256)
            .map_err(|_| InvalidKey)
    }

    /// The claims of a token with a valid signature of this key. `None` for every other text. The
    /// claims are not checked.
    pub fn verify<T: DeserializeOwned>(&self, token: &str) -> Option<T> {
        let (signed, signature) = token.rsplit_once('.')?;
        let (header, claims) = signed.split_once('.')?;
        let header: Header = read_json(header)?;
        let signature = BASE64_URL_SAFE_NO_PAD.decode(signature).ok()?;
        let is_genuine = header.crit.is_none()
            && match self {
                Self::Hs256(key) => {
                    header.alg == "HS256"
                        && hmac::verify(key, signed.as_bytes(), &signature).is_ok()
                }
                Self::Es256(key) => {
                    header.alg == "ES256" && key.verify_sig(signed.as_bytes(), &signature).is_ok()
                }
            };
        if !is_genuine {
            return None;
        }
        read_json(claims)
    }
}

/// The claims of a token whose signature is not checked. They may only decide which key checks it.
pub fn unchecked_claims<T: DeserializeOwned>(token: &str) -> Option<T> {
    read_json(token.split('.').nth(1)?)
}

fn read_json<T: DeserializeOwned>(part: &str) -> Option<T> {
    let json = BASE64_URL_SAFE_NO_PAD.decode(part).ok()?;
    serde_json::from_slice(&json).ok()
}

impl Debug for VerifyingKey {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str("VerifyingKey(hidden)")
    }
}

fn signed_part(algorithm: &str, key_id: Option<&str>, claims: &impl Serialize) -> String {
    let mut header = json!({ "alg": algorithm, "typ": "JWT" });
    if let Some(key_id) = key_id {
        header["kid"] = key_id.into();
    }
    let claims = serde_json::to_vec(claims).expect("claims are JSON");
    let mut text = BASE64_URL_SAFE_NO_PAD.encode(header.to_string());
    text.push('.');
    BASE64_URL_SAFE_NO_PAD.encode_string(claims, &mut text);
    text
}

fn join(mut text: String, signature: &[u8]) -> String {
    text.push('.');
    BASE64_URL_SAFE_NO_PAD.encode_string(signature, &mut text);
    text
}

#[cfg(test)]
mod tests {
    use aws_lc_rs::signature::{
        ECDSA_P256_SHA256_FIXED, RSA_PKCS1_2048_8192_SHA256, RSA_PSS_2048_8192_SHA256,
        UnparsedPublicKey,
    };
    use serde_json::Value;

    use super::*;

    fn decode(part: &str) -> Vec<u8> {
        BASE64_URL_SAFE_NO_PAD.decode(part).unwrap()
    }

    fn parts(token: &str) -> (Value, Value, &str, Vec<u8>) {
        let (text, signature) = token.rsplit_once('.').unwrap();
        let (header, claims) = text.split_once('.').unwrap();
        let read = |part| serde_json::from_slice(&decode(part)).unwrap();
        (read(header), read(claims), text, decode(signature))
    }

    #[test]
    fn signs_with_a_p256_key() {
        let key = EcKey::generate();
        let token = key.sign(Some("KEY1234567"), &json!({ "iss": "TEAM123456" }));
        let (header, claims, text, signature) = parts(&token);
        let expected = json!({ "alg": "ES256", "typ": "JWT", "kid": "KEY1234567" });
        assert_eq!(header, expected);
        assert_eq!(claims, json!({ "iss": "TEAM123456" }));
        UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, key.public_key())
            .verify(text.as_bytes(), &signature)
            .unwrap();
    }

    #[test]
    fn signs_with_an_rsa_key() {
        let key = RsaKey::generate();
        let token = key.sign(None, &json!({ "iss": "a@b.example" }));
        let (header, _, text, signature) = parts(&token);
        assert_eq!(header, json!({ "alg": "RS256", "typ": "JWT" }));
        UnparsedPublicKey::new(&RSA_PKCS1_2048_8192_SHA256, key.0.public_key().as_ref())
            .verify(text.as_bytes(), &signature)
            .unwrap();
    }

    #[test]
    fn signs_with_ps256() {
        let key = RsaKey::generate();
        let token = key.sign_ps256(Some("kid-1"), &json!({ "iss": "sub-1" }));
        let (header, claims, text, signature) = parts(&token);
        assert_eq!(
            header,
            json!({ "alg": "PS256", "typ": "JWT", "kid": "kid-1" })
        );
        assert_eq!(claims, json!({ "iss": "sub-1" }));
        UnparsedPublicKey::new(&RSA_PSS_2048_8192_SHA256, key.0.public_key().as_ref())
            .verify(text.as_bytes(), &signature)
            .unwrap();
    }

    /// The key of RFC 7515, appendix A.2.
    const RSA_KEY: &str = "-----BEGIN PRIVATE KEY-----
MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQCh+BYK4uPJtGXO
jS1lYmM2K5J9vinh8CR3/BYlzJChNuOL2TSXxbbqY913EeZ8dCn5VrD7io8ImtxL
aYk8wTM/U+3QGbh3hCUv7JFP5IV3aVlL6kKA0ywPVb9ilE8TA5a8bpvfbr3SvaNn
juygxmj3AbONv/s4yDQs4v5tJ/reSlpIdJed1LnPmt7Ex1sFhSwsD174pcF1A5L5
ROjtZMEQxrZHYJqkeDrrnGya11UxMFBji4NmXG9veoKjlnAqH2QbgtPr8jkiGUkf
toaHLFcW9Qr4NY2ai50Xw0Byj3+H2JoY2PyrZ62EWQwuz3WTOTY8BwNNb2BvniHg
VFbK5emhAgMBAAECggEAEq5xpGnNCivDflJsRQBXHx1hdR1k6Ulwe2JZD50LpXyW
PEAeP88vLNO97IjlA7/GQ5sLKMgvfTeXZx9SE+7YwVol2NXOoAJe46sui395IW/G
O+pWJ1O0BkTGoVEn2bKVRUCgu+GjBVaYLU6f3l9kJfFNS3E0QbVdxzubSu3Mkqzj
kn439X0M/V51gfpRLI9JYanrC4D4qAdGcopV/0ZHHzQlBjudU2QvXt4ehNYTCBr6
XCLQUShb1juUO1ZdiYoFaFQT5Tw8bGUl/x/jTj3ccPDVZFD9pIuhLhBOneufuBiB
4cS98l2SR/RQyGWSeWjnczT0QU91p1DhOVRuOopznQKBgQDgHMQQ60imZV1URk0K
pLttoLhyt3SmqdEf/kgHePDdtzEafpAu+cS191R2JiuoF2yzWXnwFDcqGigp5BNr
0AHQfD8/Lk8l1Mk09jxxCfui5nYooNyac8YFjm3vItzVCVDnEd3BbVWG8qf6deqE
lMGAg+C2V0L4oNXnP7LZcPAZRwKBgQC5A8R+CZW2MvRTLLHzwZkUXV866cff7tx6
kqa0finGG0KgeqlaZPxgCZnFp7AeAcCMtiynVlJ7vMVgePsLq6XtON4tB5kP9jAP
rq3rbAOal78eUH5OcED6eNuCV8ixEu1eWcPNCS/l1OW1EnXUEoEHKl54Xrrz2uNw
kgMTP1FZ1wKBgAcCn1dwJKufzBWQxWQp1vsM5fggqPN1qGb5y0MAk3g7/Ls5bkUp
5u9SN0Ai3Ya6hNnvWJMb7sXQX6U/zyO2M/hTip7tUeh7CXgwo59dkpN75gJLVds2
9+DAncu3KXU4f2Fa+7bLNrur53k8KwPOq2bbuTG69QtV7Jr5MR0AHWKNAoGBAIf/
evpitUf+4JYbLpvNXWcY052Mpz22aR84mY3nh3F2LF2mjMJDpTg7FmuyPcVw6EcG
yoAe9fa65iNqCq+jdw6PVNGo2hxfjSiZ8IIzHdsPXI89//pMjZcQK9r+CCoRjaZj
OYiIDktVWZzmevJuv6WywUqd57LE3Zar3dLSIkx1AoGAIYd7DHOhrWvxkwPQsRM2
tOgrjbcrfvtQJipd+DlcxyVuuM9sQLdgjVk2oy26F0EmpScGLq2MowX7fhd/QJQ3
ydy5cY7YIBi87w93IKLEdfnbJtoOPLUW0ITrJReOgo1cq9SbsxYawBgfp/gh6A56
03k2+ZQwVK0JKSHuLFkuQ3U=
-----END PRIVATE KEY-----";

    /// What the examples of RFC 7515 sign.
    const EXAMPLE_CLAIMS: &str = "eyJpc3MiOiJqb2UiLA0KICJleHAiOjEzMDA4MTkzODAsDQogImh0dHA6Ly9leGFtcGxlLmNvbS9pc19yb290Ijp0cnVlfQ";

    /// The token was made with the `cryptography` package of Python.
    #[test]
    fn signs_like_another_implementation() {
        let expected = "eyJhbGciOiJSUzI1NiIsImtpZCI6InJmYzc1MTUiLCJ0eXAiOiJKV1QifQ.eyJleHAiOjEzMDA4MTkzODAsIml\
                        zcyI6ImpvZSJ9.YvdhnfxNfFJWl2dH49OOkJMisXbjUpM_9jXE9kG83LFMlwuXW3NbKNzfMvrubvfoYpfMYVk-\
                        pDUluzUX17WxNv0LLzkUYazIvcNANP1e2sTyjkWgC-LmuXU4geSw1pAj9BaPgC0zo7yPjH1gd4MVgYXYwTN8N3\
                        XfO2VgANZahfD-Igh2QZok-3FFjkaBG1ZIFKwAIr_1hcoStk8SBMozWbc87vI6Vme3eYllK850_SFtPrq6NHbo\
                        hzrGRRwj4d6_45xY6B8sTjdv8smcmPlk1QiLnTnbNMqs7dbLGl7EcpwfBHojPKFmZv0TlekAf8UKx-TdQd_EF3\
                        icUptuuQeUvQ";
        let claims = json!({ "iss": "joe", "exp": 1_300_819_380 });
        let key = RsaKey::from_pem(RSA_KEY).unwrap();
        assert_eq!(key.sign(Some("rfc7515"), &claims), expected);
    }

    fn is_example(key: &VerifyingKey, header: &str, signature: &str) -> bool {
        let claims = key.verify::<Value>(&format!("{header}.{EXAMPLE_CLAIMS}.{signature}"));
        claims.is_some_and(|claims| claims["iss"] == "joe" && claims["exp"] == 1_300_819_380)
    }

    /// RFC 7515, appendix A.1.
    #[test]
    fn verifies_the_example_of_hs256() {
        let header = "eyJ0eXAiOiJKV1QiLA0KICJhbGciOiJIUzI1NiJ9";
        let signature = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let secret = "AyM1SysPpbyDfgZld3umj1qzKObwVMkoqQ-EstJQLr_T-1qS0gZH75aKtMN3Yj0iPS4hcgUuTwjAzZr1Z9CAow";
        let key = VerifyingKey::Hs256(hmac::Key::new(hmac::HMAC_SHA256, &decode(secret)));
        assert!(is_example(&key, header, signature));
        let other = VerifyingKey::from_secret(secret).unwrap();
        assert!(!is_example(&other, header, signature));
    }

    /// RFC 7515, appendix A.3.
    #[test]
    fn verifies_the_example_of_es256() {
        let header = "eyJhbGciOiJFUzI1NiJ9";
        let signature = "DtEhU3ljbEg8L38VWAfUAqOyKAM6-Xx-F4GawxaepmXFCgfTjDxw5djxLa8ISlSApmWQxfKTUJqPP3-Kg6NU1Q";
        let key = VerifyingKey::from_pem(
            "-----BEGIN PUBLIC KEY-----
MFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAEf83OJ3D2xF1Bg8vub9tLe1gHMzV7
6e8Tus9uPHvRVEXH8UTNG72bfocs3+257rn0s2ldbqkLJK2KRiMohYjlrQ==
-----END PUBLIC KEY-----",
        );
        assert!(is_example(&key.unwrap(), header, signature));
        assert!(!is_example(&public(&EcKey::generate()), header, signature));
    }

    /// The other half of a key pair.
    fn public(key: &EcKey) -> VerifyingKey {
        VerifyingKey::Es256(
            ParsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, key.public_key()).unwrap(),
        )
    }

    /// A token with this header, signed with HMAC-SHA256.
    fn signed_with_secret(secret: &[u8], header: &Value) -> String {
        let text = format!(
            "{}.{}",
            BASE64_URL_SAFE_NO_PAD.encode(header.to_string()),
            BASE64_URL_SAFE_NO_PAD.encode("{}")
        );
        let key = hmac::Key::new(hmac::HMAC_SHA256, secret);
        let signature = hmac::sign(&key, text.as_bytes());
        join(text, signature.as_ref())
    }

    /// Otherwise, the public key, which is no secret, could be used as the secret of HS256.
    #[test]
    fn a_token_does_not_choose_its_algorithm() {
        let secret = "a".repeat(32);
        let key = VerifyingKey::from_secret(&secret).unwrap();
        let verify = |header| {
            let token = signed_with_secret(secret.as_bytes(), &header);
            key.verify::<Value>(&token).is_some()
        };
        assert!(verify(json!({ "alg": "HS256" })));
        for algorithm in ["none", "HS512", "ES256", "hs256", ""] {
            assert!(!verify(json!({ "alg": algorithm })), "{algorithm}");
        }
        assert!(!verify(json!({})));

        let pair = EcKey::generate();
        for algorithm in ["HS256", "ES256"] {
            let token = signed_with_secret(&pair.public_key(), &json!({ "alg": algorithm }));
            assert_eq!(public(&pair).verify::<Value>(&token), None);
        }
    }

    #[test]
    fn refuses_changed_tokens() {
        let pair = EcKey::generate();
        let key = public(&pair);
        let token = pair.sign(None, &json!({ "sub": "ann" }));
        assert_eq!(key.verify(&token), Some(json!({ "sub": "ann" })));

        let [header, claims, signature] = token.split('.').collect::<Vec<_>>()[..] else {
            panic!("a token has three parts");
        };
        let other = BASE64_URL_SAFE_NO_PAD.encode(r#"{"sub":"bob"}"#);
        for changed in [
            String::new(),
            "..".to_owned(),
            format!("{header}.{claims}"),
            format!("{header}.{claims}."),
            format!("{header}.{other}.{signature}"),
            format!("{header}.{claims}.{signature}="),
            format!("{header}.{claims}.{}", &signature[..80]),
            format!("{header}.{claims}.{signature}.{signature}"),
            format!(" {token}"),
        ] {
            assert_eq!(key.verify::<Value>(&changed), None, "{changed}");
        }
    }

    #[test]
    fn refuses_extensions_that_it_does_not_know() {
        let secret = "a".repeat(32);
        let header = json!({ "alg": "HS256", "crit": ["b64"], "b64": false });
        let token = signed_with_secret(secret.as_bytes(), &header);
        let key = VerifyingKey::from_secret(&secret).unwrap();
        assert_eq!(key.verify::<Value>(&token), None);
    }

    #[test]
    fn reads_claims_without_a_check_of_the_signature() {
        let token = EcKey::generate().sign(None, &json!({ "aud": "sous-push/shop" }));
        assert_eq!(
            unchecked_claims(&token),
            Some(json!({ "aud": "sous-push/shop" }))
        );
        for wrong in ["", "hunter2", "a.b.c"] {
            assert_eq!(unchecked_claims::<Value>(wrong), None);
        }
    }

    /// The key pair of the example in RFC 8291.
    #[test]
    fn reads_a_vapid_key() {
        let key = EcKey::from_base64url("yfWPiYE-n46HLnH0KqZOF1fJJU3MYrct3AELtAQ-oRw").unwrap();
        let public = "BP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A8";
        assert_eq!(key.public_key()[..], decode(public));
        for wrong in ["", "hunter2", "yfWPiYE-n46HLnH0KqZOF1fJJU3MYrct3AELtAQ"] {
            assert_eq!(EcKey::from_base64url(wrong).err(), Some(InvalidKey));
        }
    }

    #[test]
    fn refuses_text_that_is_no_key() {
        let empty = "-----BEGIN PRIVATE KEY-----\n-----END PRIVATE KEY-----";
        for wrong in ["", "hunter2", empty] {
            assert_eq!(EcKey::from_pem(wrong).err(), Some(InvalidKey));
            assert_eq!(RsaKey::from_pem(wrong).err(), Some(InvalidKey));
            assert!(VerifyingKey::from_pem(wrong).is_err());
        }
        assert!(EcKey::from_pem(RSA_KEY).is_err());
        assert!(VerifyingKey::from_pem(RSA_KEY).is_err());
        assert!(VerifyingKey::from_secret("short").is_none());
    }

    #[test]
    fn the_log_shows_no_key() {
        let keys = [
            format!("{:?}", EcKey::generate()),
            format!("{:?}", VerifyingKey::from_secret(&"a".repeat(32)).unwrap()),
        ];
        assert_eq!(keys, ["EcKey(hidden)", "VerifyingKey(hidden)"]);
    }
}
