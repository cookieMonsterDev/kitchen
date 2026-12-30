//! Simulated Windows Notification Services (WNS) and Entra ID OAuth2 login (stub until Phase 5C).

use super::{Checked, Shared, behaviour::Answer, connection::Arrived};

/// Checks a push request to WNS. Stub until Phase 5C: answers 501.
pub(super) fn check(_shared: &Shared, _request: &Arrived) -> Checked {
    Checked {
        refused: Some(Answer::new(501).body("wns simulator not implemented yet")),
        ..Checked::default()
    }
}

/// Checks an Entra ID OAuth2 token request for WNS. Stub until Phase 5C: answers 501.
pub(super) fn log_in(_shared: &Shared, _request: &Arrived) -> Checked {
    Checked {
        refused: Some(Answer::new(501).body("wns login simulator not implemented yet")),
        ..Checked::default()
    }
}
