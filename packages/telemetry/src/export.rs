//! Sends telemetry to a collector with OTLP over HTTP.

use std::{collections::HashMap, env, ffi::OsStr, time::Duration};

use anyhow::{Context, anyhow};
use async_trait::async_trait;
use kitchen_http::Throttle;
use opentelemetry_http::{Bytes, HttpClient, HttpError, Request, Response};
use opentelemetry_otlp::{
    ExporterBuildError, LogExporter, MetricExporter, SpanExporter, WithHttpConfig,
};
use tokio::runtime::Handle;

use crate::{App, TelemetryConfig};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// How often a failing collector is reported, for each kind of telemetry.
const WARNING_INTERVAL: Duration = Duration::from_mins(5);

/// Why telemetry did not reach the collector. It can be logged, because it contains neither the
/// endpoint nor the headers.
pub struct ExportFailure<'a> {
    /// `traces`, `metrics` or `logs`.
    pub kind: &'static str,
    pub reason: &'a str,
    /// Failures of this kind since the last one that was reported.
    pub not_logged: u64,
}

/// `None` for a kind of telemetry that is not exported.
pub struct Exporters {
    pub traces: Option<SpanExporter>,
    pub metrics: Option<MetricExporter>,
    pub logs: Option<LogExporter>,
}

impl Exporters {
    /// Reads what to export from `OTEL_*_EXPORTER`, and the endpoints and more headers from
    /// `OTEL_EXPORTER_OTLP_*`.
    pub fn from_env(app: &App, config: &TelemetryConfig) -> anyhow::Result<Self> {
        let connection = Connection::new(app, config)?;
        Ok(Self {
            traces: connection.exporter(
                "OTEL_TRACES_EXPORTER",
                "traces",
                SpanExporter::builder().with_http(),
                |builder| builder.build(),
            )?,
            metrics: connection.exporter(
                "OTEL_METRICS_EXPORTER",
                "metrics",
                MetricExporter::builder().with_http(),
                |builder| builder.build(),
            )?,
            logs: connection.exporter(
                "OTEL_LOGS_EXPORTER",
                "logs",
                LogExporter::builder().with_http(),
                |builder| builder.build(),
            )?,
        })
    }
}

/// Reads a standard variable that the SDK leaves to the application.
fn is_exported(variable: &str) -> anyhow::Result<bool> {
    parse_exporter(env::var_os(variable).as_deref())
        .with_context(|| format!("invalid configuration: {variable} must be otlp or none"))
}

/// Returns whether the named exporter is the one for OTLP, or `None` for an unknown one.
fn parse_exporter(name: Option<&OsStr>) -> Option<bool> {
    match name.map(OsStr::to_str) {
        None | Some(Some("" | "otlp")) => Some(true),
        Some(Some("none")) => Some(false),
        Some(_) => None,
    }
}

/// What all exporters share.
pub struct Connection {
    http: reqwest::Client,
    headers: HashMap<String, String>,
    log_failure: fn(ExportFailure),
}

impl Connection {
    pub fn new(app: &App, config: &TelemetryConfig) -> anyhow::Result<Self> {
        let http = kitchen_http::client()
            .timeout(REQUEST_TIMEOUT)
            .build()
            .context("cannot create the HTTP client for telemetry")?;
        // The SDK percent-decodes these values, although they are decoded already. Encoding `%`
        // undoes that, and can go once the SDK sends them as they are.
        let headers = config
            .headers
            .iter()
            .map(|(name, value)| (name.clone(), value.expose().replace('%', "%25")))
            .collect();
        Ok(Self {
            http,
            headers,
            log_failure: app.log_failure,
        })
    }

    /// Builds the exporter for one kind of telemetry, unless `variable` turns it off.
    fn exporter<Builder: WithHttpConfig, Exporter>(
        &self,
        variable: &str,
        kind: &'static str,
        builder: Builder,
        build: fn(Builder) -> Result<Exporter, ExporterBuildError>,
    ) -> anyhow::Result<Option<Exporter>> {
        if !is_exported(variable)? {
            return Ok(None);
        }
        // The SDK's own error quotes the endpoint, which can contain a password.
        let exporter = build(self.apply(kind, builder)).map_err(|_| {
            anyhow!(
                "invalid configuration: OTEL_EXPORTER_OTLP_ENDPOINT, or its variant for one \
                 kind of telemetry, is not a URL"
            )
        })?;
        Ok(Some(exporter))
    }

    pub fn apply<Builder: WithHttpConfig>(&self, kind: &'static str, exporter: Builder) -> Builder {
        exporter
            .with_headers(self.headers.clone())
            .with_http_client(self.client(kind))
    }

    fn client(&self, kind: &'static str) -> ExportClient {
        ExportClient {
            kind,
            http: self.http.clone(),
            runtime: Handle::current(),
            warnings: Throttle::new(WARNING_INTERVAL),
            log_failure: self.log_failure,
        }
    }
}

/// Sends one kind of telemetry.
///
/// The SDK's batch processors call it from threads of their own, where reqwest has no runtime
/// to work with. It therefore sends on the runtime in which it was created.
#[derive(Debug)]
struct ExportClient {
    kind: &'static str,
    http: reqwest::Client,
    runtime: Handle,
    warnings: Throttle,
    log_failure: fn(ExportFailure),
}

#[async_trait]
impl HttpClient for ExportClient {
    async fn send_bytes(&self, request: Request<Bytes>) -> Result<Response<Bytes>, HttpError> {
        let http = self.http.clone();
        let sending = self
            .runtime
            .spawn(async move { http.send_bytes(request).await });
        match sending.await? {
            Ok(response) => {
                if !response.status().is_success() {
                    self.report(&format!("it answered {}", response.status()));
                }
                Ok(response)
            }
            Err(error) => {
                let reason = match error.downcast() {
                    Ok(error) => kitchen_http::describe(*error),
                    Err(error) => error.to_string(),
                };
                self.report(&reason);
                Err(reason.into())
            }
        }
    }
}

impl ExportClient {
    /// The SDK exports again every few seconds, so most failures repeat the last one.
    fn report(&self, reason: &str) {
        if let Some(not_logged) = self.warnings.pass() {
            (self.log_failure)(ExportFailure {
                kind: self.kind,
                reason,
                not_logged,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use axum::{Router, http::StatusCode};
    use kitchen_config::{EnvReader, Secret};
    use opentelemetry::trace::SpanBuilder;

    use super::*;
    use crate::{
        Telemetry, context_of,
        testing::{Collector, Logs, exporters_to, serve},
        tests::APP,
    };

    #[test]
    fn knows_the_exporters_otlp_and_none() {
        let parse = |name: &str| parse_exporter(Some(OsStr::new(name)));
        assert_eq!(parse_exporter(None), Some(true));
        assert_eq!(parse(""), Some(true));
        assert_eq!(parse("otlp"), Some(true));
        assert_eq!(parse("none"), Some(false));
        assert_eq!(parse("console"), None);
    }

    #[tokio::test]
    async fn sends_header_values_decoded_once() {
        let headers = "x-token=a%2541b, x-text=100%25+%20b";
        let variables = [("APP_OTEL_ENABLED", "true"), ("APP_OTEL_HEADERS", headers)];
        let variables = variables.map(|(name, value)| (name.into(), value.into()));
        let config = TelemetryConfig::read(&mut EnvReader::new("APP_", variables)).unwrap();

        let collector = Collector::start().await;
        let telemetry = Telemetry::new(&APP, exporters_to(&APP, &collector.url, &config));
        drop(telemetry.start_span(SpanBuilder::from_name("work"), &context_of(None)));
        assert!(telemetry.shutdown().await);

        let requests = collector.requests.lock().unwrap();
        let (_, headers, _) = &requests[0];
        assert_eq!(headers["x-token"], "a%41b");
        assert_eq!(headers["x-text"], "100%+ b");
    }

    #[tokio::test]
    async fn reports_a_failing_collector_once_and_without_secrets() {
        let router = Router::new().fallback(async || (StatusCode::UNAUTHORIZED, "hunter2"));
        let url = serve(router).await;
        let (logs, _guards) = Logs::collect();

        let config = TelemetryConfig {
            headers: vec![("x-token".to_owned(), Secret::new("hunter2"))],
        };
        let connection = Connection::new(&APP, &config).unwrap();
        for (kind, url) in [("traces", &*url), ("logs", "http://127.0.0.1:1")] {
            let url = url.replace("//", "//user:hunter2@");
            let client = connection.client(kind);
            for _ in 0..3 {
                let request = Request::post(format!("{url}/v1/{kind}"));
                let _ = client.send_bytes(request.body(Bytes::new()).unwrap()).await;
            }
        }

        let logs = logs.lines().join("\n");
        assert_eq!(logs.matches("cannot export telemetry").count(), 2, "{logs}");
        assert!(logs.contains("401"), "{logs}");
        assert!(logs.contains("refused"), "{logs}");
        assert!(!logs.contains("hunter2"), "{logs}");
    }
}
