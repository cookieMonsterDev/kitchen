use super::{Accepted, Store, StoreError, row, rows::Rows, sql::FIND_KEYS};
use crate::model::{AppName, Digest, Hex, MessageId, digest};

/// The `Idempotency-Key` of a request. It is kept for 24 hours.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IdempotencyKey {
    pub key_hash: Digest,
    /// Of the whole request, so that the same key with another body is noticed.
    pub request_hash: Digest,
}

impl IdempotencyKey {
    pub fn new(app: &AppName, key: &str, path: &str, body: &[u8]) -> Self {
        Self {
            key_hash: digest(&[app.as_bytes(), key.as_bytes()]),
            request_hash: digest(&[path.as_bytes(), body]),
        }
    }
}

impl Store {
    /// What [`Self::accept`] would answer to a request whose key is known, without a transaction that
    /// writes. `None` when the key is new.
    pub async fn repeated(&self, key: &IdempotencyKey) -> Result<Option<Accepted>, StoreError> {
        let hashes = Rows::of([Hex::of(&key.key_hash)]);
        let query = sqlx::query(self.text(FIND_KEYS)).bind(hashes.text());
        self.read(async |connection| {
            let answer = query.fetch_one(connection).await?;
            let found = row::list::<(&str, &str, &str, u32)>(&answer, 0)?;
            let Some((_, request_hash, first, count)) = found.first() else {
                return Ok(None);
            };
            let read = |digits| MessageId::from_hex(digits).map_err(row::wrong(0));
            Ok(Some(if read(request_hash)?.0 == key.request_hash {
                Accepted::Repeated {
                    first: read(first)?,
                    count: *count,
                }
            } else {
                Accepted::Conflict
            }))
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::{
        reason::Reason,
        store::{NewMessage, testing::TestDatabase},
        testing::{message, user},
    };

    #[tokio::test]
    async fn finds_out_what_a_request_repeats() {
        let database = TestDatabase::new();
        let store = database.open().await;
        let key = |app: &str, body: &str| {
            IdempotencyKey::new(&app.into(), "a", "/messages", body.as_bytes())
        };
        assert_eq!(store.repeated(&key("shop", "1")).await.unwrap(), None);

        let message = Arc::new(message([user("ann")]));
        let first = message.id;
        let new = NewMessage {
            message,
            waits_for: Some((crate::model::now(), Reason::ServerBusy)),
        };
        let accepted = store.accept_now(vec![new], Some(key("shop", "1"))).await;
        assert_eq!(accepted.unwrap(), Accepted::Stored);
        let repeated = Accepted::Repeated { first, count: 1 };
        for (key, expected) in [
            (key("shop", "1"), Some(repeated)),
            (key("shop", "2"), Some(Accepted::Conflict)),
            (key("blog", "1"), None),
        ] {
            assert_eq!(store.repeated(&key).await.unwrap(), expected);
        }
    }

    #[test]
    fn a_key_belongs_to_one_app_and_one_request() {
        let key = |app: &str, key, path, body: &str| {
            IdempotencyKey::new(&app.into(), key, path, body.as_bytes())
        };
        let first = key("shop", "a", "/messages", "{}");
        assert_eq!(first, key("shop", "a", "/messages", "{}"));
        assert_ne!(first.key_hash, key("blog", "a", "/messages", "{}").key_hash);
        for other in [
            key("shop", "a", "/messages", "{ }"),
            key("shop", "a", "/messages/batch", "{}"),
        ] {
            assert_eq!(first.key_hash, other.key_hash);
            assert_ne!(first.request_hash, other.request_hash);
        }
    }
}
