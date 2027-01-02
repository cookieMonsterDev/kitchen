//! UnifiedPush endpoint confirmation persistence.

use aws_lc_rs::{
    constant_time::verify_slices_are_equal,
    digest::{SHA256, digest},
    rand,
};
use base64::{Engine, prelude::BASE64_URL_SAFE_NO_PAD};
use sqlx::Row;

use super::{Queue, Store, StoreError, sql::Sql};
use crate::model::{AppName, Millis, now};

/// How long a generated confirmation code stays valid after the device registered (1 hour,
/// matching the confirmation push lifetime).
pub const CONFIRM_TTL_MS: Millis = 3_600_000;

/// Outcome of attempting to confirm a UnifiedPush device endpoint with a code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfirmOutcome {
    /// The code matched and the device is now confirmed.
    Confirmed,
    /// The code was wrong, expired, already used, or superseded by a newer registration.
    Invalid,
    /// The user has no active (non-removed) device with this ID.
    NotFound,
}

const READ_CONFIRM: Sql = Sql {
    sqlite: "
        SELECT nullif(lower(hex(confirm_hash)), ''), registered_at, removed_at
        FROM devices WHERE app = $1 AND user_id = $2 AND device_id = $3",
    postgres: "
        SELECT encode(confirm_hash, 'hex'), registered_at, removed_at
        FROM devices WHERE app = $1 AND user_id = $2 AND device_id = $3",
};

const MARK_CONFIRMED: Sql = Sql {
    sqlite: "
        UPDATE devices SET confirm_hash = NULL, changed_at = $4
        WHERE app = $1 AND user_id = $2 AND device_id = $3
            AND confirm_hash = unhex($5) AND removed_at IS NULL",
    postgres: "
        UPDATE devices SET confirm_hash = NULL, changed_at = $4
        WHERE app = $1 AND user_id = $2 AND device_id = $3
            AND confirm_hash = decode($5, 'hex') AND removed_at IS NULL",
};

#[cfg(test)]
pub(super) const PLANS: &[(super::sql::PlanKind, Sql)] = &[
    (super::sql::PlanKind::Reader, READ_CONFIRM),
    (super::sql::PlanKind::Batch, MARK_CONFIRMED),
];

/// Generates a random 256-bit confirmation code (43 base64url chars) and its SHA-256 digest.
pub fn generate_code() -> (Box<str>, [u8; 32]) {
    let mut raw = [0_u8; 32];
    rand::fill(&mut raw).expect("the system has random numbers");
    let code = BASE64_URL_SAFE_NO_PAD.encode(raw);
    let hash = hash_code(&code);
    (code.into(), hash)
}

/// SHA-256 hash stored in `devices.confirm_hash` so confirmation codes are never persisted in
/// plain text.
pub fn hash_code(code: &str) -> [u8; 32] {
    let digest = digest(&SHA256, code.as_bytes());
    *digest
        .as_ref()
        .first_chunk::<32>()
        .expect("SHA-256 has 32 bytes")
}

impl Store {
    /// Verifies `code` against the device's pending `confirm_hash` in constant time and clears
    /// `confirm_hash` when valid and unexpired.
    pub async fn confirm_device(
        &self,
        app: &AppName,
        user: &str,
        device: &str,
        code: &str,
    ) -> Result<ConfirmOutcome, StoreError> {
        self.confirm_device_at(app, user, device, code, now()).await
    }

    async fn confirm_device_at(
        &self,
        app: &AppName,
        user: &str,
        device: &str,
        code: &str,
        at: Millis,
    ) -> Result<ConfirmOutcome, StoreError> {
        let submitted = hash_code(code);
        let query = sqlx::query(self.text(READ_CONFIRM))
            .bind(&**app)
            .bind(user)
            .bind(device);
        let row = self
            .read(async |connection| query.fetch_optional(connection).await)
            .await?;
        let Some(row) = row else {
            return Ok(ConfirmOutcome::NotFound);
        };
        let removed_at: Option<Millis> =
            row.try_get(2).map_err(|error| self.engine.failure(error))?;
        if removed_at.is_some() {
            return Ok(ConfirmOutcome::NotFound);
        }
        let stored_hex: Option<String> =
            row.try_get(0).map_err(|error| self.engine.failure(error))?;
        let registered_at: Millis = row.try_get(1).map_err(|error| self.engine.failure(error))?;
        let Some(stored_hex) = stored_hex.filter(|text| !text.is_empty()) else {
            return Ok(ConfirmOutcome::Invalid);
        };
        let Ok(stored_bytes) = hex::decode(&stored_hex) else {
            return Ok(ConfirmOutcome::Invalid);
        };
        let matches = verify_slices_are_equal(&stored_bytes, &submitted).is_ok();
        let expired = at - registered_at > CONFIRM_TTL_MS;
        if !matches || expired {
            return Ok(ConfirmOutcome::Invalid);
        }

        let engine = self.engine;
        let input: (AppName, Box<str>, Box<str>, String) = (
            app.clone(),
            user.into(),
            device.into(),
            hex::encode(submitted),
        );
        let changed = self
            .writer
            .run(
                Queue::Other,
                input,
                move |(app, user, device, hash), connection| {
                    Box::pin(async move {
                        let result = sqlx::query(MARK_CONFIRMED.text(engine))
                            .bind(&**app)
                            .bind(&**user)
                            .bind(&**device)
                            .bind(at)
                            .bind(hash)
                            .execute(connection)
                            .await?;
                        Ok(result.rows_affected())
                    })
                },
            )
            .await?;
        Ok(if changed == 1 {
            ConfirmOutcome::Confirmed
        } else {
            ConfirmOutcome::Invalid
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        model::{Lane, Platform},
        store::{Asked, Registration, testing::TestDatabase},
        testing::{APP, web_push},
    };

    fn up_registration(
        user: &str,
        device: &str,
        endpoint: &str,
        confirm_hash: Option<[u8; 32]>,
    ) -> Registration {
        Registration {
            app: APP.into(),
            user: user.into(),
            device: device.into(),
            platform: Platform::Android,
            address: web_push(endpoint),
            language: None,
            time_zone: None,
            app_version: None,
            version_number: None,
            attributes: None,
            encryption: None,
            replaces: None,
            confirm_hash,
        }
    }

    async fn is_confirmed(store: &Store, user: &str, device: &str) -> bool {
        let app = APP.into();
        let asked = [Asked {
            app: &app,
            user,
            device: Some(device),
        }];
        let loaded = store.load(Lane::Direct, &asked, false).await.unwrap();
        assert_eq!(loaded.len(), 1);
        loaded[0].1.is_confirmed
    }

    #[tokio::test]
    async fn confirms_valid_code_and_rejects_wrong_expired_and_foreign() {
        let database = TestDatabase::new();
        let store = database.open().await;
        let app = APP.into();

        let (code, hash) = generate_code();
        let reg = up_registration("ann", "phone", "https://ntfy.example/up1", Some(hash));
        let registered = store.register(vec![reg]).await.unwrap();
        assert!(registered[0].needs_confirm);
        assert!(!is_confirmed(&store, "ann", "phone").await);

        // Wrong code fails and keeps the device unconfirmed.
        assert_eq!(
            store
                .confirm_device(&app, "ann", "phone", "wrong-code")
                .await
                .unwrap(),
            ConfirmOutcome::Invalid
        );
        assert!(!is_confirmed(&store, "ann", "phone").await);

        // Foreign user cannot confirm ann's device.
        assert_eq!(
            store
                .confirm_device(&app, "bob", "phone", &code)
                .await
                .unwrap(),
            ConfirmOutcome::NotFound
        );

        // Expired code is rejected.
        let after_expiry = registered[0].registered_at + CONFIRM_TTL_MS + 1;
        assert_eq!(
            store
                .confirm_device_at(&app, "ann", "phone", &code, after_expiry)
                .await
                .unwrap(),
            ConfirmOutcome::Invalid
        );

        // Valid code within TTL confirms the device.
        assert_eq!(
            store
                .confirm_device(&app, "ann", "phone", &code)
                .await
                .unwrap(),
            ConfirmOutcome::Confirmed
        );
        assert!(is_confirmed(&store, "ann", "phone").await);

        // Reusing the code once confirmed returns Invalid.
        assert_eq!(
            store
                .confirm_device(&app, "ann", "phone", &code)
                .await
                .unwrap(),
            ConfirmOutcome::Invalid
        );
    }

    #[tokio::test]
    async fn reregistering_same_endpoint_stays_confirmed_while_new_endpoint_requires_confirm() {
        let database = TestDatabase::new();
        let store = database.open().await;
        let app = APP.into();

        let (code1, hash1) = generate_code();
        let reg1 = up_registration("ann", "phone", "https://ntfy.example/up1", Some(hash1));
        assert!(store.register(vec![reg1]).await.unwrap()[0].needs_confirm);
        assert_eq!(
            store
                .confirm_device(&app, "ann", "phone", &code1)
                .await
                .unwrap(),
            ConfirmOutcome::Confirmed
        );

        // Re-registering with the SAME endpoint keeps the confirmed state without re-confirming.
        let (_, hash2) = generate_code();
        let same = up_registration("ann", "phone", "https://ntfy.example/up1", Some(hash2));
        let registered = store.register(vec![same]).await.unwrap();
        assert!(!registered[0].needs_confirm);
        assert!(is_confirmed(&store, "ann", "phone").await);

        // Re-registering with a NEW endpoint resets confirmation.
        let (code3, hash3) = generate_code();
        let changed = up_registration("ann", "phone", "https://ntfy.example/up2", Some(hash3));
        let registered = store.register(vec![changed]).await.unwrap();
        assert!(registered[0].needs_confirm);
        assert!(!is_confirmed(&store, "ann", "phone").await);

        assert_eq!(
            store
                .confirm_device(&app, "ann", "phone", &code3)
                .await
                .unwrap(),
            ConfirmOutcome::Confirmed
        );
        assert!(is_confirmed(&store, "ann", "phone").await);
    }
}
