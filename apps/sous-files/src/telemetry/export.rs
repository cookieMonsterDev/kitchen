//! What the export of telemetry needs to know about sous-files.

use kitchen_telemetry::{App, ExportFailure};
use tracing::warn;

pub const APP: App = App {
    name: "sous-files",
    version: env!("CARGO_PKG_VERSION"),
    crate_name: env!("CARGO_CRATE_NAME"),
    request_description: "Duration of API requests",
    log_failure,
};

fn log_failure(ExportFailure { kind, reason, .. }: ExportFailure) {
    warn!(kind, reason, "cannot export telemetry");
}

#[cfg(test)]
mod tests {
    use kitchen_telemetry::testing::Logs;

    use super::*;

    #[test]
    fn logs_a_failure_as_sous_files_itself() {
        let (logs, _guards) = Logs::collect();
        log_failure(ExportFailure {
            kind: "traces",
            reason: "it answered 401",
            not_logged: 3,
        });
        let expected = "WARN sous_files::telemetry::export: cannot export telemetry \
                        kind=\"traces\" reason=\"it answered 401\"";
        let lines = logs.lines();
        assert!(lines[0].ends_with(expected), "{lines:?}");
    }
}
