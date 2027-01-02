//! Browsers that subscribed. A number gives the keys and the endpoint, so there is nothing to keep.

use std::sync::LazyLock;

use aws_lc_rs::{
    agreement::{ECDH_P256, PrivateKey},
    digest::{SHA256, digest},
};
use base64::{Engine, prelude::BASE64_URL_SAFE_NO_PAD};
use serde_json::{Value, json};

const AUTH_BYTES: usize = 16;

/// Making a key takes long, so subscriptions share them. The authentication secrets differ.
const KEY_PAIRS: u64 = 256;

/// Set in the numbers of the browsers that subscribed before the site changed its VAPID key.
const OLD_VAPID_KEY: u64 = 1 << 63;

static KEYS: LazyLock<Vec<Keys>> = LazyLock::new(|| {
    let secrets = (0..KEY_PAIRS).map(|number| format!("device key {number}"));
    let keys = secrets.map(|secret| Keys::new(digest(&SHA256, secret.as_bytes()).as_ref()));
    keys.collect()
});

pub struct Keys {
    pub private: PrivateKey,
    pub public: Vec<u8>,
}

impl Keys {
    /// Of the 32 bytes of a private key.
    pub fn new(secret: &[u8]) -> Self {
        let private = PrivateKey::from_private_key(&ECDH_P256, secret)
            .expect("nearly all numbers of 32 bytes are private keys");
        let public = private.compute_public_key().expect("the key is valid");
        Self {
            public: public.as_ref().to_vec(),
            private,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Subscription(pub u64);

impl Subscription {
    /// One that takes only pushes with [`Credentials::old_vapid_key`].
    ///
    /// [`Credentials::old_vapid_key`]: super::credentials::Credentials::old_vapid_key
    pub fn with_old_vapid_key(number: u64) -> Self {
        Self(number | OLD_VAPID_KEY)
    }

    pub(super) fn has_old_vapid_key(self) -> bool {
        self.0 & OLD_VAPID_KEY != 0
    }

    /// The subscription of an endpoint or its path.
    pub(super) fn of(path: &str) -> Option<Self> {
        let (_, id) = path.rsplit_once(['/', '='])?;
        let number = id.strip_prefix("device-")?;
        u64::from_str_radix(number, 16).ok().map(Self)
    }

    /// The name of the subscription in records and rules.
    pub fn device(self) -> String {
        format!("device-{:016x}", self.0)
    }

    /// In the form of the service with this origin, such as `https://web.push.apple.com`.
    pub fn endpoint(self, origin: &str) -> String {
        let path = match origin.trim_start_matches("https://") {
            host if host.starts_with("updates.push.services.mozilla.com") => "/wpush/v2/",
            host if host.starts_with("push.kaiostech.com") => "/wpush/v2/",
            host if host.starts_with("fcm.googleapis.com") => "/wp/",
            host if host.contains(".notify.windows.com") => "/w/?token=",
            _ => "/",
        };
        format!("{origin}{path}{}", self.device())
    }

    pub fn keys(self) -> &'static Keys {
        &KEYS[(self.0 % KEY_PAIRS) as usize]
    }

    pub fn auth(self) -> [u8; AUTH_BYTES] {
        let secret = digest(&SHA256, format!("secret {}", self.0).as_bytes());
        let (auth, _) = secret.as_ref().split_first_chunk().expect("it is longer");
        *auth
    }

    /// What `PushSubscription.toJSON()` gives in the browser.
    pub fn to_json(self, origin: &str) -> Value {
        json!({
            "endpoint": self.endpoint(origin),
            "expirationTime": null,
            "keys": self.encryption_json(),
        })
    }

    /// The `encryption` object (`p256dh` and `auth`) registered for any non-Web Push device.
    pub fn encryption_json(self) -> Value {
        json!({
            "p256dh": BASE64_URL_SAFE_NO_PAD.encode(&self.keys().public),
            "auth": BASE64_URL_SAFE_NO_PAD.encode(self.auth()),
        })
    }

    /// Decrypts a base64url RFC 8291 (`aes128gcm`) `sous_push.sealed` envelope for this device.
    pub fn unseal(self, encoded: &str) -> Option<Vec<u8>> {
        super::web_push::decrypt_envelope(self.keys(), &self.auth(), encoded)
    }
}
