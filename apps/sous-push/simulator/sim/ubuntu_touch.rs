//! Simulated Ubuntu Touch UBports push service (stub until Phase 5C).

use super::{Checked, Shared, behaviour::Answer, connection::Arrived};

/// Checks a push request to Ubuntu Touch. Stub until Phase 5C: answers 501.
pub(super) fn check(_shared: &Shared, _request: &Arrived) -> Checked {
    Checked {
        refused: Some(Answer::new(501).body("ubuntu_touch simulator not implemented yet")),
        ..Checked::default()
    }
}
