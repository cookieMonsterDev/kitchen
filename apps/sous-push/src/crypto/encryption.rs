//! The encryption of Web Push, from RFC 8291 and RFC 8188.

use aws_lc_rs::{
    aead::{AES_128_GCM, Aad, LessSafeKey, Nonce, UnboundKey},
    agreement::{ECDH_P256, ParsedPublicKey, PrivateKey, UnparsedPublicKey, agree},
    hkdf::{HKDF_SHA256, KeyType, Prk, Salt},
    rand,
};

use crate::reason::{Reason, Refusal};

/// Bytes that the encryption adds to a content: the header with salt and key, the end of the record
/// and the tag.
pub const OVERHEAD: usize = 103;

/// Push services take a whole request of this size. The content is a single record of it.
const RECORD_SIZE: u32 = 4096;

const HEADER_LENGTH: usize = 86;

/// Marks the last record.
const END: u8 = 2;

/// What the browser made for a device.
pub struct DeviceKeys<'a> {
    pub p256dh: &'a [u8; 65],
    pub auth: &'a [u8; 16],
}

/// Whether the key of a device is a point on the curve P-256. Checked at the registration, because
/// nothing could be sent to it later.
pub fn is_point(p256dh: &[u8; 65]) -> bool {
    ParsedPublicKey::try_from(UnparsedPublicKey::new(&ECDH_P256, p256dh)).is_ok()
}

/// Encrypts with a new key and salt for each device.
pub fn encrypt(plain: &[u8], device: &DeviceKeys<'_>) -> Result<Vec<u8>, Refusal> {
    let key = PrivateKey::generate(&ECDH_P256).expect("the system makes random keys");
    let mut salt = [0; 16];
    rand::fill(&mut salt).expect("the system has random numbers");
    encrypt_with(plain, device, &key, &salt)
}

/// The same with a given key and salt, so that the examples of the standard are tests.
fn encrypt_with(
    plain: &[u8],
    device: &DeviceKeys<'_>,
    key: &PrivateKey,
    salt: &[u8; 16],
) -> Result<Vec<u8>, Refusal> {
    let public = key.compute_public_key().expect("a valid key has a point");
    let device_key = UnparsedPublicKey::new(&ECDH_P256, device.p256dh);
    let refusal = Refusal::from(Reason::AddressInvalid);
    let shared: [u8; 32] = agree(key, device_key, refusal, |secret| {
        let secret = Salt::new(HKDF_SHA256, device.auth).extract(secret);
        let info: [&[u8]; 3] = [b"WebPush: info\0", device.p256dh, public.as_ref()];
        Ok(expand(&secret, &info))
    })?;
    let secret = Salt::new(HKDF_SHA256, salt).extract(&shared);
    let content_key: [u8; 16] = expand(&secret, &[b"Content-Encoding: aes128gcm\0"]);
    let nonce = expand(&secret, &[b"Content-Encoding: nonce\0"]);

    let mut body = Vec::with_capacity(plain.len() + OVERHEAD);
    body.extend_from_slice(salt);
    body.extend_from_slice(&RECORD_SIZE.to_be_bytes());
    body.push(public.as_ref().len() as u8);
    body.extend_from_slice(public.as_ref());
    body.extend_from_slice(plain);
    body.push(END);
    let content_key = UnboundKey::new(&AES_128_GCM, &content_key).expect("a key has 16 bytes");
    let tag = LessSafeKey::new(content_key)
        .seal_in_place_separate_tag(
            Nonce::assume_unique_for_key(nonce),
            Aad::empty(),
            &mut body[HEADER_LENGTH..],
        )
        .expect("the content is not too long");
    body.extend_from_slice(tag.as_ref());
    Ok(body)
}

fn expand<const LENGTH: usize>(secret: &Prk, info: &[&[u8]]) -> [u8; LENGTH] {
    struct Length(usize);

    impl KeyType for Length {
        fn len(&self) -> usize {
            self.0
        }
    }

    let mut key = [0; LENGTH];
    let expanded = secret.expand(info, Length(LENGTH));
    expanded
        .and_then(|expanded| expanded.fill(&mut key))
        .expect("the length is allowed");
    key
}

#[cfg(test)]
pub mod testing {
    use super::*;

    /// Reads what [`encrypt`] made, as a browser does.
    pub fn decrypt(body: &[u8], device_key: &PrivateKey, auth: &[u8; 16]) -> Vec<u8> {
        let (salt, rest) = body.split_at(16);
        assert_eq!(rest[..5], [0, 0, 16, 0, 65], "record size and key length");
        let (server_key, sealed) = rest[5..].split_at(65);
        let device_public = device_key.compute_public_key().unwrap();
        let shared: [u8; 32] = agree(
            device_key,
            UnparsedPublicKey::new(&ECDH_P256, server_key),
            (),
            |secret| {
                let secret = Salt::new(HKDF_SHA256, auth).extract(secret);
                let info: [&[u8]; 3] = [b"WebPush: info\0", device_public.as_ref(), server_key];
                Ok(expand(&secret, &info))
            },
        )
        .unwrap();
        let secret = Salt::new(HKDF_SHA256, salt).extract(&shared);
        let content_key: [u8; 16] = expand(&secret, &[b"Content-Encoding: aes128gcm\0"]);
        let nonce = expand(&secret, &[b"Content-Encoding: nonce\0"]);
        let content_key = LessSafeKey::new(UnboundKey::new(&AES_128_GCM, &content_key).unwrap());
        let mut sealed = sealed.to_vec();
        let nonce = Nonce::assume_unique_for_key(nonce);
        let plain = content_key
            .open_in_place(nonce, Aad::empty(), &mut sealed)
            .unwrap();
        let (end, plain) = plain.split_last().unwrap();
        assert_eq!(*end, END);
        plain.to_vec()
    }

    /// The private key of the device of [`crate::testing::WEB_PUSH_KEYS`].
    pub fn device_key() -> PrivateKey {
        private_key("q1dXpw3UpT5VOmu_cf_v6ih07Aems3njxI-JWgLcM94")
    }

    pub fn private_key(text: &str) -> PrivateKey {
        let key: [u8; 32] = crate::message::decode_key(Some(text)).unwrap();
        PrivateKey::from_private_key(&ECDH_P256, &key).unwrap()
    }
}

#[cfg(test)]
mod tests {
    use base64::{Engine, prelude::BASE64_URL_SAFE_NO_PAD};

    use super::{
        testing::{decrypt, device_key, private_key},
        *,
    };
    use crate::{message::decode_key, testing::WEB_PUSH_KEYS};

    const PLAIN: &[u8] = b"When I grow up, I want to be a watermelon";

    fn keys() -> ([u8; 65], [u8; 16]) {
        let p256dh = decode_key(Some(WEB_PUSH_KEYS.0)).unwrap();
        (p256dh, decode_key(Some(WEB_PUSH_KEYS.1)).unwrap())
    }

    /// <https://www.rfc-editor.org/rfc/rfc8291#section-5>. It says 145 bytes, which erratum 5230
    /// corrects.
    #[test]
    fn makes_the_example_of_the_standard() {
        let (p256dh, auth) = keys();
        let device = DeviceKeys {
            p256dh: &p256dh,
            auth: &auth,
        };
        let key = private_key("yfWPiYE-n46HLnH0KqZOF1fJJU3MYrct3AELtAQ-oRw");
        let salt = decode_key(Some("DGv6ra1nlYgDCS1FRnbzlw")).unwrap();
        let body = encrypt_with(PLAIN, &device, &key, &salt).unwrap();
        let expected = concat!(
            "DGv6ra1nlYgDCS1FRnbzlwAAEABBBP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27ml",
            "mlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A_yl95bQpu6cVPT",
            "pK4Mqgkf1CXztLVBSt2Ks3oZwbuwXPXLWyouBWLVWGNWQexSgSxsj_Qulcy4a-fN",
        );
        assert_eq!(BASE64_URL_SAFE_NO_PAD.encode(&body), expected);
        assert_eq!(body.len(), 144);
        assert_eq!(body.len(), PLAIN.len() + OVERHEAD);
        assert_eq!(decrypt(&body, &device_key(), &auth), PLAIN);
    }

    #[test]
    fn each_body_has_a_key_and_a_salt_of_its_own() {
        let (p256dh, auth) = keys();
        let device = DeviceKeys {
            p256dh: &p256dh,
            auth: &auth,
        };
        let [first, second] = [(); 2].map(|()| encrypt(PLAIN, &device).unwrap());
        assert_ne!(first[..16], second[..16], "the salt");
        assert_ne!(first[21..86], second[21..86], "the key");
        for body in [first, second] {
            assert_eq!(decrypt(&body, &device_key(), &auth), PLAIN);
        }
    }

    #[test]
    fn the_largest_content_fills_a_request() {
        let (p256dh, auth) = keys();
        let device = DeviceKeys {
            p256dh: &p256dh,
            auth: &auth,
        };
        let plain = vec![b'x'; 4096 - OVERHEAD];
        let body = encrypt(&plain, &device).unwrap();
        assert_eq!(body.len(), 4096);
        assert_eq!(decrypt(&body, &device_key(), &auth), plain);
    }

    #[test]
    fn refuses_a_key_that_is_not_on_the_curve() {
        let (p256dh, auth) = keys();
        assert!(is_point(&p256dh));
        let mut off_curve = p256dh;
        off_curve[64] ^= 1;
        let mut wrong_kind = p256dh;
        wrong_kind[0] = 2;
        for wrong in [off_curve, wrong_kind, [0; 65]] {
            assert!(!is_point(&wrong));
            let device = DeviceKeys {
                p256dh: &wrong,
                auth: &auth,
            };
            let refusal = encrypt(PLAIN, &device).unwrap_err();
            assert_eq!(refusal, Reason::AddressInvalid.into());
        }
    }
}
