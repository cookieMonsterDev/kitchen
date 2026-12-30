//! Telemetry of other modules, exported to the collector of a test.

use kitchen_telemetry::testing::{Collector, export_logs};

use super::Telemetry;

pub use super::export::APP;

impl Telemetry {
    pub fn exported_to(collector: &Collector) -> Self {
        Self::new(collector.telemetry(&APP))
    }

    /// Exports what this thread logs, until the result is dropped.
    pub fn export_logs(&self) -> impl Sized + use<> {
        export_logs(&self.shared)
    }
}
