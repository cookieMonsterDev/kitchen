//! Simulated Apple APNs Broadcast Channel management service (stub until Phase 3C).

use super::{Checked, Shared, behaviour::Answer, connection::Arrived};

/// Checks a channel management request to APNs. Stub until Phase 3C: answers 501.
pub(super) fn check(_shared: &Shared, _request: &Arrived) -> Checked {
    Checked {
        refused: Some(Answer::new(501).body("apns_channels simulator not implemented yet")),
        ..Checked::default()
    }
}
