//! Rich notification validation and payload helpers (Phase 3B).

use crate::api::error::ApiError;

/// Stub until Phase 3B checks image, actions, sound, badge and silent fields.
pub fn check() -> Result<(), ApiError> {
    Err(ApiError::invalid_request(
        "rich notification fields are not available yet",
    ))
}
