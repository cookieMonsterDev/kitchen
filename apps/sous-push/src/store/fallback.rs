//! Fallback event scheduling and cancellation (S2, Phase 4B).

use super::{Store, StoreError};
use crate::model::MessageId;

/// Cancels any scheduled `message.fallback` event for `(message, user)` once the user opened or
/// read the message. Stub until Phase 4B.
pub async fn answered(_store: &Store, _message: MessageId, _user: &str) -> Result<(), StoreError> {
    Ok(())
}

#[cfg(test)]
pub(super) const PLANS: &[(super::sql::PlanKind, super::sql::Sql)] = &[];
