use tracing_subscriber::EnvFilter;

/// sqlx logs connection settings it cannot parse together with their values.
const SECRET_LOGGING_TARGET_OFF: &str = "sqlx_postgres::options=off";

/// Writes JSON log lines to standard output.
pub fn init(log_filter: EnvFilter) {
    let directive = SECRET_LOGGING_TARGET_OFF
        .parse()
        .expect("the directive is valid");
    tracing_subscriber::fmt()
        .json()
        .flatten_event(true)
        .with_env_filter(log_filter.add_directive(directive))
        .init();
}
