//! Signed delivery and open tracking tokens (Phase 4A).
//!
//! Each token is 36 raw bytes encoded as 48 base64url characters (no padding):
//! - byte `0`: kind/version (`1` = message delivery, `2` = campaign delivery)
//! - bytes `1..17`: 16-byte UUIDv7 (`MessageId` or `CampaignId`)
//! - bytes `17..24`: 7-byte target tag:
//!   - for a message: first 7 bytes of length-prefixed SHA-256 of `(user_id, device_id)`
//!   - for a campaign: `part: u16` (2 BE) || `batch: u24` (3 BE) || `position: u16` (2 BE)
//! - bytes `24..36`: first 12 bytes of HMAC-SHA256 over bytes `0..24` with `[<app>.tracking].key`
//!
//! Signing and encoding run entirely on the stack (zero heap allocations) so enabling tracking
//! stays within the per-delivery allocation budget.

use std::{
    fmt::{self, Debug, Formatter},
    str::FromStr,
    time::Duration,
};

use aws_lc_rs::{constant_time::verify_slices_are_equal, hmac};
use base64::{Engine, prelude::BASE64_URL_SAFE_NO_PAD};

use crate::{
    config::{Apps, TrackingConfig},
    message::{Device, Message},
    model::{AppName, CampaignId, MessageId, Millis, Unknown, digest, millis},
};

/// Raw byte length of a signed tracking token (`1 + 16 + 7 + 12`).
const RAW_LEN: usize = 36;

/// Base64url (no padding) length of a 36-byte token.
pub const TOKEN_LEN: usize = 48;

/// Version/kind byte values.
const KIND_MESSAGE: u8 = 1;
const KIND_CAMPAIGN: u8 = 2;

/// Maximum campaign batch number representable in 3 bytes (24 bits = 16,777,215).
const MAX_CAMPAIGN_BATCH: u32 = 0x00ff_ffff;

/// Upper bound on bitset position within one campaign batch (normal batches have <= 1,000).
pub const MAX_CAMPAIGN_POSITION: u16 = 4_096;

/// Stack-allocated 48-character base64url tracking token. Never logged.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct TrackingToken([u8; TOKEN_LEN]);

impl TrackingToken {
    pub fn as_str(&self) -> &str {
        str::from_utf8(&self.0).expect("base64url output is ASCII")
    }
}

impl Debug for TrackingToken {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str("TrackingToken(hidden)")
    }
}

/// Event kind reported by a client app to `POST /v1/client/track`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum TrackingEventKind {
    Delivered,
    Opened,
}

impl TrackingEventKind {
    pub const ALL: &[Self] = &[Self::Delivered, Self::Opened];

    pub const fn name(self) -> &'static str {
        match self {
            Self::Delivered => "delivered",
            Self::Opened => "opened",
        }
    }
}

impl FromStr for TrackingEventKind {
    type Err = Unknown;

    fn from_str(value: &str) -> Result<Self, Unknown> {
        match value {
            "delivered" => Ok(Self::Delivered),
            "opened" => Ok(Self::Opened),
            _ => Err(Unknown("tracking event")),
        }
    }
}

/// Decoded target inside a verified tracking token.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Target {
    Message {
        id: MessageId,
        device_hash: [u8; 7],
    },
    Campaign {
        id: CampaignId,
        part: u16,
        batch: u32,
        position: u16,
    },
}

/// Verified tracking token with the app whose secret signed it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedToken {
    pub app: AppName,
    pub target: Target,
}

/// Internal reason why a token was rejected. Never leaked to unauthenticated callers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenError {
    Malformed,
    Expired,
    Forged,
    UnknownApp,
}

/// First 7 bytes of length-prefixed SHA-256 over `(user, device)`.
pub fn device_hash(user: &str, device: &str) -> [u8; 7] {
    let hash = digest(&[user.as_bytes(), device.as_bytes()]);
    *hash.first_chunk::<7>().expect("digest has 16 bytes")
}

/// Creates the per-device tracking token to include in `Personal` when tracking is enabled.
/// Runs with zero heap allocations on the sending path.
pub fn token_of(
    config: Option<&TrackingConfig>,
    message: &Message,
    device: &Device,
    position: u16,
) -> Option<TrackingToken> {
    let config = config?;
    // Broadcast channels have no user; Live Activities have no `sous_push` wrapper.
    if device.user.is_empty()
        || message
            .content
            .extras
            .as_deref()
            .is_some_and(|extras| extras.activity.is_some())
    {
        return None;
    }
    let target = match message.campaign {
        Some(campaign) => {
            if campaign.batch > MAX_CAMPAIGN_BATCH || position >= MAX_CAMPAIGN_POSITION {
                return None;
            }
            Target::Campaign {
                id: campaign.id,
                part: campaign.part,
                batch: campaign.batch,
                position,
            }
        }
        None => Target::Message {
            id: message.id,
            device_hash: device_hash(&device.user, &device.id),
        },
    };
    Some(sign_target_with(&config.hmac_key, target))
}

/// Signs an explicit target into a 48-character tracking token using raw key bytes.
pub fn sign_target(key: &[u8], target: Target) -> TrackingToken {
    let mac_key = hmac::Key::new(hmac::HMAC_SHA256, key);
    sign_target_with(&mac_key, target)
}

/// Signs an explicit target into a 48-character tracking token using a precomputed HMAC key.
pub fn sign_target_with(mac_key: &hmac::Key, target: Target) -> TrackingToken {
    let mut raw = [0u8; RAW_LEN];
    match target {
        Target::Message { id, device_hash } => {
            raw[0] = KIND_MESSAGE;
            raw[1..17].copy_from_slice(&id.0);
            raw[17..24].copy_from_slice(&device_hash);
        }
        Target::Campaign {
            id,
            part,
            batch,
            position,
        } => {
            raw[0] = KIND_CAMPAIGN;
            raw[1..17].copy_from_slice(&id.0);
            raw[17..19].copy_from_slice(&part.to_be_bytes());
            raw[19..22].copy_from_slice(&batch.to_be_bytes()[1..4]);
            raw[22..24].copy_from_slice(&position.to_be_bytes());
        }
    }
    let tag = hmac::sign(mac_key, &raw[..24]);
    raw[24..36].copy_from_slice(&tag.as_ref()[..12]);

    let mut encoded = [0u8; TOKEN_LEN];
    let written = BASE64_URL_SAFE_NO_PAD
        .encode_slice(raw, &mut encoded)
        .expect("36 bytes encode to exactly 48 base64url bytes");
    debug_assert_eq!(written, TOKEN_LEN);
    TrackingToken(encoded)
}

/// Verifies a client-supplied tracking token against all apps that have tracking enabled,
/// rejecting malformed, expired (older than `max_age`), foreign-app, and forged tokens.
pub fn verify(
    apps: &Apps,
    token: &str,
    now: Millis,
    max_age: Duration,
) -> Result<VerifiedToken, TokenError> {
    if token.len() != TOKEN_LEN {
        return Err(TokenError::Malformed);
    }
    let mut raw = [0u8; RAW_LEN];
    let decoded = BASE64_URL_SAFE_NO_PAD
        .decode_slice(token.as_bytes(), &mut raw)
        .map_err(|_| TokenError::Malformed)?;
    if decoded != RAW_LEN {
        return Err(TokenError::Malformed);
    }

    let id_bytes: [u8; 16] = raw[1..17].try_into().expect("16 bytes");
    let (created_at, target) = match raw[0] {
        KIND_MESSAGE => {
            let id = MessageId(id_bytes);
            let hash: [u8; 7] = raw[17..24].try_into().expect("7 bytes");
            (
                id.created_at(),
                Target::Message {
                    id,
                    device_hash: hash,
                },
            )
        }
        KIND_CAMPAIGN => {
            let id = CampaignId(id_bytes);
            let part = u16::from_be_bytes([raw[17], raw[18]]);
            let batch = u32::from_be_bytes([0, raw[19], raw[20], raw[21]]);
            let position = u16::from_be_bytes([raw[22], raw[23]]);
            if position >= MAX_CAMPAIGN_POSITION {
                return Err(TokenError::Malformed);
            }
            (
                id.created_at(),
                Target::Campaign {
                    id,
                    part,
                    batch,
                    position,
                },
            )
        }
        _ => return Err(TokenError::Malformed),
    };

    let mut had_enabled_app = false;
    let mut matched_app: Option<AppName> = None;
    for (name, app) in apps {
        let Some(tracking) = &app.tracking else {
            continue;
        };
        had_enabled_app = true;
        let tag = hmac::sign(&tracking.hmac_key, &raw[..24]);
        if verify_slices_are_equal(&tag.as_ref()[..12], &raw[24..36]).is_ok() {
            matched_app = Some(name.clone());
            break;
        }
    }

    if !had_enabled_app {
        return Err(TokenError::UnknownApp);
    }
    let app = matched_app.ok_or(TokenError::Forged)?;

    // Check retention age only after authenticating so callers cannot use expiry as an oracle.
    let max_age_ms = millis(max_age);
    if now.saturating_sub(created_at) > max_age_ms {
        return Err(TokenError::Expired);
    }

    Ok(VerifiedToken { app, target })
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, sync::Arc};

    use allocation_counter::measure;

    use super::*;
    use crate::{
        config::App,
        message::InCampaign,
        model::now,
        testing::{APP, apns, device, message, user},
    };

    const KEY_A: &[u8] = b"tracking-secret-key-for-shop-app-0123456789";
    const KEY_B: &[u8] = b"tracking-secret-key-for-other-app-987654321";

    fn apps_with(entries: &[(&str, Option<&[u8]>)]) -> Apps {
        let mut map: BTreeMap<AppName, Arc<App>> = BTreeMap::new();
        for &(name, key) in entries {
            let mut app = App::bare(name);
            app.tracking = key.map(TrackingConfig::new);
            map.insert(AppName::from(name), Arc::new(app));
        }
        map
    }

    #[test]
    fn round_trips_message_and_campaign_tokens() {
        let apps = apps_with(&[(APP, Some(KEY_A))]);
        let config = TrackingConfig::new(KEY_A);
        let dev = device("ann", "phone-1", apns("aa"));
        let msg = message([user("ann")]);
        let at = now();

        let token = token_of(Some(&config), &msg, &dev, 0).expect("message token");
        assert_eq!(token.as_str().len(), TOKEN_LEN);
        let verified = verify(&apps, token.as_str(), at, Duration::from_hours(24 * 30)).unwrap();
        assert_eq!(verified.app, AppName::from(APP));
        assert_eq!(
            verified.target,
            Target::Message {
                id: msg.id,
                device_hash: device_hash("ann", "phone-1"),
            }
        );

        let mut cmp_msg = message([user("ann")]);
        let cid = CampaignId::new();
        cmp_msg.campaign = Some(InCampaign {
            id: cid,
            part: 42,
            batch: 0x00ab_cdef,
            // position passed separately
        });
        let cmp_token = token_of(Some(&config), &cmp_msg, &dev, 999).expect("campaign token");
        assert_eq!(cmp_token.as_str().len(), TOKEN_LEN);
        let verified =
            verify(&apps, cmp_token.as_str(), at, Duration::from_hours(24 * 30)).unwrap();
        assert_eq!(verified.app, AppName::from(APP));
        assert_eq!(
            verified.target,
            Target::Campaign {
                id: cid,
                part: 42,
                batch: 0x00ab_cdef,
                position: 999,
            }
        );
    }

    #[test]
    fn rejects_forged_foreign_malformed_and_old_tokens() {
        let apps_a = apps_with(&[(APP, Some(KEY_A))]);
        let apps_off = apps_with(&[(APP, None)]);
        let config_a = TrackingConfig::new(KEY_A);
        let config_b = TrackingConfig::new(KEY_B);
        let dev = device("ann", "phone-1", apns("aa"));
        let msg = message([user("ann")]);
        let at = now();
        let retention = Duration::from_hours(24 * 30);

        let valid = token_of(Some(&config_a), &msg, &dev, 0).unwrap();

        // Forged: flip a character in the HMAC suffix and in the payload.
        let mut flipped = valid.as_str().as_bytes().to_vec();
        flipped[47] = if flipped[47] == b'A' { b'B' } else { b'A' };
        assert_eq!(
            verify(&apps_a, str::from_utf8(&flipped).unwrap(), at, retention),
            Err(TokenError::Forged)
        );
        let mut flipped_id = valid.as_str().as_bytes().to_vec();
        flipped_id[5] = if flipped_id[5] == b'A' { b'B' } else { b'A' };
        assert_eq!(
            verify(&apps_a, str::from_utf8(&flipped_id).unwrap(), at, retention),
            Err(TokenError::Forged)
        );

        // Foreign app: signed by B, verified against A only.
        let foreign = token_of(Some(&config_b), &msg, &dev, 0).unwrap();
        assert_eq!(
            verify(&apps_a, foreign.as_str(), at, retention),
            Err(TokenError::Forged)
        );

        // Tracking off on all apps.
        assert_eq!(
            verify(&apps_off, valid.as_str(), at, retention),
            Err(TokenError::UnknownApp)
        );

        // Malformed tokens: wrong length, bad base64, unknown kind byte.
        for bad in [
            "",
            "short",
            &"A".repeat(49),
            &format!("{}=", &"A".repeat(47)),
        ] {
            assert_eq!(
                verify(&apps_a, bad, at, retention),
                Err(TokenError::Malformed),
                "{bad}"
            );
        }
        let bad_kind = BASE64_URL_SAFE_NO_PAD.encode([99u8; RAW_LEN]);
        assert_eq!(
            verify(&apps_a, &bad_kind, at, retention),
            Err(TokenError::Malformed)
        );

        // Expired/old token beyond retention.
        let mut old_msg = message([user("ann")]);
        old_msg.id = MessageId::first_at(at - millis(retention) - 1_000);
        let old_token = token_of(Some(&config_a), &old_msg, &dev, 0).unwrap();
        assert_eq!(
            verify(&apps_a, old_token.as_str(), at, retention),
            Err(TokenError::Expired)
        );
    }

    #[test]
    fn returns_none_when_disabled_and_never_leaks_in_debug() {
        let dev = device("ann", "phone-1", apns("aa"));
        let msg = message([user("ann")]);
        assert_eq!(token_of(None, &msg, &dev, 0), None);

        let config = TrackingConfig::new(KEY_A);
        let token = token_of(Some(&config), &msg, &dev, 0).unwrap();
        assert_eq!(format!("{token:?}"), "TrackingToken(hidden)");
        assert!(!format!("{token:?}").contains(token.as_str()));
        assert_ne!(device_hash("ab", "c"), device_hash("a", "bc"));
    }

    #[test]
    fn token_of_performs_zero_heap_allocations() {
        let config = TrackingConfig::new(KEY_A);
        let dev = device("ann", "phone-1", apns("aa"));
        let msg = message([user("ann")]);
        // Warm up any one-time crypto initialization before measuring.
        let _ = token_of(Some(&config), &msg, &dev, 0);
        let info = measure(|| {
            let token = token_of(Some(&config), &msg, &dev, 0);
            std::hint::black_box(token);
        });
        assert_eq!(
            info.count_total, 0,
            "token_of must not allocate on the heap"
        );
    }
}
