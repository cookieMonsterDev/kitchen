//! End-to-end sealed payload checks (Phase 5F).

use crate::api::error::ApiError;

/// Stub until Phase 5F checks backend-sealed content.
pub fn check() -> Result<(), ApiError> {
    Err(ApiError::invalid_request("sealed is not available yet"))
}
