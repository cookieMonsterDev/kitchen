use kitchen_config::{EnvReader, Secret};
use percent_encoding::percent_decode_str;
use reqwest::header::{HeaderName, HeaderValue};

/// What the `OTEL_*` variables, which the SDK reads itself, do not cover.
pub struct TelemetryConfig {
    /// Headers for the collector.
    pub headers: Vec<(String, Secret)>,
}

/// Returns `None` when telemetry is off.
pub fn read(env: &mut EnvReader) -> Option<TelemetryConfig> {
    let is_enabled = env.parsed("OTEL_ENABLED", false);
    let list = env.optional("OTEL_HEADERS").unwrap_or_default();
    let headers: Option<Vec<_>> = list
        .split(',')
        .map(str::trim)
        .filter(|header| !header.is_empty())
        .map(parse_header)
        .collect();
    if headers.is_none() {
        env.problem(
            "OTEL_HEADERS",
            "must look like name=value,name=value, with special characters percent-encoded",
        );
    }
    let headers = headers?;
    is_enabled.then_some(TelemetryConfig { headers })
}

fn parse_header(header: &str) -> Option<(String, Secret)> {
    let (name, value) = header.split_once('=')?;
    let name = HeaderName::from_bytes(name.trim().as_bytes()).ok()?;
    let value = percent_decode_str(value.trim()).decode_utf8().ok()?;
    let is_valid = !value.is_empty() && HeaderValue::from_str(&value).is_ok();
    is_valid.then(|| (name.to_string(), Secret::new(value)))
}
