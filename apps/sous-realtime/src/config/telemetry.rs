use axum::http::{HeaderName, HeaderValue};
use percent_encoding::percent_decode_str;

use super::{Secret, env::EnvReader};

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

#[cfg(test)]
mod tests {
    use super::*;

    /// Returns the headers when telemetry is on, and the problems.
    fn load(variables: &[(&str, &str)]) -> (Option<Vec<(String, String)>>, String) {
        let mut env = EnvReader::of(variables);
        let headers = read(&mut env).map(|config| {
            let headers = config.headers.into_iter();
            headers
                .map(|(name, value)| (name, value.expose().to_owned()))
                .collect()
        });
        let (problems, unknown_variables) = env.finish();
        assert!(unknown_variables.is_empty(), "{unknown_variables:?}");
        (headers, problems.concat())
    }

    #[test]
    fn reads_headers_only_for_enabled_telemetry() {
        let headers = "Authorization=Basic%20aHVudGVyMg==, x-team = a%2Cb ,";
        assert_eq!(load(&[]), (None, String::new()));
        assert_eq!(load(&[("OTEL_HEADERS", headers)]), (None, String::new()));

        let (headers, _) = load(&[("OTEL_ENABLED", "true"), ("OTEL_HEADERS", headers)]);
        let expected = [("authorization", "Basic aHVudGVyMg=="), ("x-team", "a,b")];
        let expected = expected.map(|(name, value)| (name.to_owned(), value.to_owned()));
        assert_eq!(headers.unwrap(), expected);
    }

    #[test]
    fn rejects_invalid_settings_without_quoting_them() {
        for headers in [
            "hunter2",
            "=hunter2",
            "x-token=",
            "x token=hunter2",
            "x-token=hunter2%0A",
            "x-token=hunter2%FF",
        ] {
            let (_, problem) = load(&[("OTEL_ENABLED", "true"), ("OTEL_HEADERS", headers)]);
            assert!(problem.contains("OTEL_HEADERS must"), "{problem}");
            assert!(!problem.contains("hunter2"), "{problem}");
        }
        let (_, problem) = load(&[("OTEL_ENABLED", "hunter2")]);
        assert!(problem.contains("OTEL_ENABLED is invalid"), "{problem}");
        assert!(!problem.contains("hunter2"), "{problem}");
    }
}
