//! Audience filter and local-time zone sets (S2, Phase 2A).

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// A segment or campaign audience filter evaluated in Rust (Phase 2A).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Filter(pub Value);

/// Time zones belonging to one local-time moment of a campaign.
/// `None` inside `names` matches devices that registered no time zone.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Zones {
    pub names: Vec<Option<Box<str>>>,
}

impl Zones {
    /// Whether this zone set includes a device with this time zone.
    pub fn matches(&self, time_zone: Option<&str>) -> bool {
        self.names.iter().any(|name| name.as_deref() == time_zone)
    }
}
