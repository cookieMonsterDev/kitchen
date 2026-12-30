//! Postponed campaign batches for users whose quiet hours end later (S2, Phase 3D).

use crate::{message::InCampaign, model::Millis, reason::Reason};

/// Collects a whole-user wait from a campaign batch into a delayed batch due at `until`.
/// Stub until Phase 3D.
pub fn postpone(_campaign: InCampaign, _user: &str, _until: Millis, _reason: Reason) {}
