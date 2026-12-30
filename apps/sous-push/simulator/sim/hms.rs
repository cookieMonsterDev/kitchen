//! Simulated Huawei HMS Push Kit and OAuth2 login service (stub until Phase 5A).

use super::{Checked, Shared, behaviour::Answer, connection::Arrived};

/// Checks a push request to Huawei HMS. Stub until Phase 5A: answers 501.
pub(super) fn check(_shared: &Shared, _request: &Arrived) -> Checked {
    Checked {
        refused: Some(Answer::new(501).body("hms simulator not implemented yet")),
        ..Checked::default()
    }
}

/// Checks an OAuth2 client-credentials login request for HMS. Stub until Phase 5A: answers 501.
pub(super) fn log_in(_shared: &Shared, _request: &Arrived) -> Checked {
    Checked {
        refused: Some(Answer::new(501).body("hms login simulator not implemented yet")),
        ..Checked::default()
    }
}
