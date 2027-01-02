//! End-to-end RFC 8291 (`aes128gcm`) payload envelope for push notifications.
//!
//! Reuses [`super::encryption`] primitives directly without duplicating cryptographic logic.

use base64::{Engine, prelude::BASE64_URL_SAFE_NO_PAD};

use super::encryption::{self, DeviceKeys, OVERHEAD};
use crate::reason::{Reason, Refusal};

/// Maximum plaintext bytes that fit in a single RFC 8291 (`rs = 4096`) record alongside its
/// 103-byte header, delimiter and AES-128-GCM authentication tag.
pub const MAX_PLAIN_BYTES: usize = 4096 - OVERHEAD;

/// Exact base64url (unpadded) character length of [`seal`] for a plaintext of `plain_len` bytes.
pub const fn sealed_len(plain_len: usize) -> usize {
    let cipher_len = plain_len + OVERHEAD;
    (cipher_len / 3) * 4
        + match cipher_len % 3 {
            0 => 0,
            1 => 2,
            _ => 3,
        }
}

/// Seals `plain` for one device using RFC 8291 (`aes128gcm`) with a fresh ephemeral P-256 key and
/// 16-byte salt, encoded as unpadded base64url for transport inside `sous_push.sealed`.
pub fn seal(plain: &[u8], device: &DeviceKeys<'_>) -> Result<String, Refusal> {
    if plain.len() > MAX_PLAIN_BYTES {
        return Err(Refusal {
            reason: Reason::PayloadTooLarge,
            size: Some((plain.len(), MAX_PLAIN_BYTES)),
        });
    }
    let encrypted = encryption::encrypt(plain, device)?;
    Ok(BASE64_URL_SAFE_NO_PAD.encode(&encrypted))
}

#[cfg(test)]
pub mod testing {
    use aws_lc_rs::agreement::PrivateKey;
    use base64::{Engine, prelude::BASE64_URL_SAFE_NO_PAD};

    use crate::crypto::encryption::testing::try_decrypt;

    /// Unseals a base64url RFC 8291 envelope produced by [`super::seal`]. Returns `None` if the
    /// base64url encoding, header, key, tag or delimiter is invalid.
    pub fn unseal(encoded: &str, device_key: &PrivateKey, auth: &[u8; 16]) -> Option<Vec<u8>> {
        let raw = BASE64_URL_SAFE_NO_PAD
            .decode(encoded.trim_end_matches('='))
            .ok()?;
        try_decrypt(&raw, device_key, auth)
    }
}

#[cfg(test)]
mod tests {
    use super::{testing::unseal, *};
    use crate::{
        crypto::encryption::testing::{device_key, private_key},
        message::decode_key,
        testing::WEB_PUSH_KEYS,
    };

    fn keys() -> ([u8; 65], [u8; 16]) {
        (
            decode_key(Some(WEB_PUSH_KEYS.0)).unwrap(),
            decode_key(Some(WEB_PUSH_KEYS.1)).unwrap(),
        )
    }

    #[test]
    fn seals_and_unseals_with_exact_predicted_length() {
        let (p256dh, auth) = keys();
        let device = DeviceKeys {
            p256dh: &p256dh,
            auth: &auth,
        };
        for length in [0, 1, 2, 3, 41, 256, 1024, MAX_PLAIN_BYTES] {
            let plain = vec![b'a'; length];
            let sealed = seal(&plain, &device).unwrap();
            assert_eq!(sealed.len(), sealed_len(length), "length {length}");
            assert!(!sealed.contains('='), "must be unpadded base64url");
            assert_eq!(unseal(&sealed, &device_key(), &auth), Some(plain));
        }
    }

    #[test]
    fn fresh_ephemeral_key_and_salt_per_envelope() {
        let (p256dh, auth) = keys();
        let device = DeviceKeys {
            p256dh: &p256dh,
            auth: &auth,
        };
        let plain = br#"{"title":"Secret","text":"Order #42"}"#;
        let first = seal(plain, &device).unwrap();
        let second = seal(plain, &device).unwrap();
        assert_ne!(first, second);
        assert_eq!(unseal(&first, &device_key(), &auth), Some(plain.to_vec()));
        assert_eq!(unseal(&second, &device_key(), &auth), Some(plain.to_vec()));
    }

    #[test]
    fn refuses_oversized_plaintext_and_invalid_keys() {
        let (p256dh, auth) = keys();
        let device = DeviceKeys {
            p256dh: &p256dh,
            auth: &auth,
        };
        let oversized = vec![b'x'; MAX_PLAIN_BYTES + 1];
        let refusal = seal(&oversized, &device).unwrap_err();
        assert_eq!(refusal.reason, Reason::PayloadTooLarge);
        assert_eq!(refusal.size, Some((MAX_PLAIN_BYTES + 1, MAX_PLAIN_BYTES)));

        let mut bad_point = p256dh;
        bad_point[64] ^= 1;
        let bad_device = DeviceKeys {
            p256dh: &bad_point,
            auth: &auth,
        };
        assert_eq!(
            seal(b"hi", &bad_device).unwrap_err(),
            Reason::AddressInvalid.into()
        );
    }

    #[test]
    fn unseal_rejects_wrong_key_and_tampered_ciphertext() {
        let (p256dh, auth) = keys();
        let device = DeviceKeys {
            p256dh: &p256dh,
            auth: &auth,
        };
        let sealed = seal(b"secret payload", &device).unwrap();

        let other_key = private_key("yfWPiYE-n46HLnH0KqZOF1fJJU3MYrct3AELtAQ-oRw");
        assert_eq!(unseal(&sealed, &other_key, &auth), None);

        let mut wrong_auth = auth;
        wrong_auth[0] ^= 1;
        assert_eq!(unseal(&sealed, &device_key(), &wrong_auth), None);

        let mut tampered = BASE64_URL_SAFE_NO_PAD.decode(&sealed).unwrap();
        let last = tampered.len() - 1;
        tampered[last] ^= 0xff;
        let tampered = BASE64_URL_SAFE_NO_PAD.encode(&tampered);
        assert_eq!(unseal(&tampered, &device_key(), &auth), None);
        assert_eq!(unseal("not-valid-base64!!!", &device_key(), &auth), None);
    }
}
