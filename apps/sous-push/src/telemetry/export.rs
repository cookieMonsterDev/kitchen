//! What the export of telemetry needs to know about sous-push.

use kitchen_telemetry::{App, ExportFailure};
use tracing::warn;

pub const APP: App = App {
    name: "sous-push",
    version: env!("CARGO_PKG_VERSION"),
    crate_name: env!("CARGO_CRATE_NAME"),
    request_description: "Duration of API requests",
    log_failure,
};

fn log_failure(ExportFailure { kind, reason, .. }: ExportFailure) {
    warn!(kind, reason, "cannot export telemetry");
}
