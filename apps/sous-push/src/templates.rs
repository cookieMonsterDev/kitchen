//! Message templates and variable substitution (Phase 3A).

use crate::{api::error::ApiError, config::App};

/// Stub until Phase 3A renders a template into content translations.
pub fn render(_app: &App, _name: &str) -> Result<(), ApiError> {
    Err(ApiError::invalid_request("template is not available yet"))
}
