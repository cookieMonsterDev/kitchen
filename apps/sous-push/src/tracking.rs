//! Signed delivery and open tracking tokens (S2, Phase 4A).

use crate::{
    config::TrackingConfig,
    message::{Device, Message},
};

/// Creates the per-device tracking token to include in `Personal` when tracking is enabled.
/// Stub until Phase 4A: always returns `None`.
pub fn token_of(
    _config: Option<&TrackingConfig>,
    _message: &Message,
    _device: &Device,
) -> Option<String> {
    None
}
