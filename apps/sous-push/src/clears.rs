//! Clear-everywhere notification dismissal list (S2, Phase 4C).

use crate::{model::ReplaceId, store::UserRow};

/// Returns the pending `ReplaceId`s to attach to outgoing notifications for this user.
/// Stub until Phase 4C: always returns an empty slice.
pub fn of(_row: Option<&UserRow>) -> &[ReplaceId] {
    &[]
}
