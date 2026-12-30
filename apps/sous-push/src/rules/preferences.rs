//! Category preferences rule (S2, Phase 3D).

use std::collections::BTreeMap;

use crate::{config::CategoryConfig, message::Message, store::UserRow};

/// Returns `true` when the user turned off the message's category (and it is not required).
/// Stub until Phase 3D.
pub fn is_off(
    _message: &Message,
    _categories: &BTreeMap<Box<str>, CategoryConfig>,
    _row: Option<&UserRow>,
) -> bool {
    false
}
