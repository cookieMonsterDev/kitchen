//! Simulated Huawei HarmonyOS 5+ Push Kit v3 service (stub until Phase 5B).

use super::{Checked, Shared, behaviour::Answer, connection::Arrived};

/// Checks a push request to HarmonyOS Push Kit v3. Stub until Phase 5B: answers 501.
pub(super) fn check(_shared: &Shared, _request: &Arrived) -> Checked {
    Checked {
        refused: Some(Answer::new(501).body("harmonyos simulator not implemented yet")),
        ..Checked::default()
    }
}
