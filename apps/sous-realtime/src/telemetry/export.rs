//! Sends telemetry to a collector with OTLP over HTTP.

use std::{collections::HashMap, env, ffi::OsStr, time::Duration};

use anyhow::{Context, anyhow};
use async_trait::async_trait;
use opentelemetry_http::{Bytes, HttpClient, HttpError, Request, Response};
use opentelemetry_otlp::{
    ExporterBuildError, LogExporter, MetricExporter, SpanExporter, WithHttpConfig,
};
use tokio::runtime::Handle;
use tracing::warn;

use crate::{
    config::TelemetryConfig,
    outgoing::{self, Throttle},
};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// How often a failing collector is reported, for each kind of telemetry.
const WARNING_INTERVAL: Duration = Duration::from_mins(5);

/// `None` for a kind of telemetry that is not exported.
pub struct Exporters {
    pub traces: Option<SpanExporter>,
    pub metrics: Option<MetricExporter>,
    pub logs: Option<LogExporter>,
}

impl Exporters {
    /// Reads what to export from `OTEL_*_EXPORTER`, and the endpoints and more headers from
    /// `OTEL_EXPORTER_OTLP_*`.
    pub fn from_env(config: &TelemetryConfig) -> anyhow::Result<Self> {
        let connection = Connection::new(config)?;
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
}

impl Connection {
    pub fn new(config: &TelemetryConfig) -> anyhow::Result<Self> {
        let http = outgoing::client()
            .timeout(REQUEST_TIMEOUT)
            .build()
            .context("cannot create the HTTP client for telemetry")?;
        let headers = config
            .headers
            .iter()
            .map(|(name, value)| (name.clone(), value.expose().to_owned()))
            .collect();
        Ok(Self { http, headers })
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
        }
    }
}

/// Sends one kind of telemetry.
///
/// The SDK's batch processors call it from threads of their own, where reqwest has no runtime
/// to work with. It therefore sends on the main runtime, which has nothing to do with clients.
#[derive(Debug)]
struct ExportClient {
    kind: &'static str,
    http: reqwest::Client,
    runtime: Handle,
    warnings: Throttle,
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
                    self.warn(&format!("it answered {}", response.status()));
                }
                Ok(response)
            }
            Err(error) => {
                let reason = match error.downcast() {
                    Ok(error) => outgoing::describe(*error),
                    Err(error) => error.to_string(),
                };
                self.warn(&reason);
                Err(reason.into())
            }
        }
    }
}

impl ExportClient {
    /// The SDK exports again every few seconds, so most failures repeat the last one.
    fn warn(&self, reason: &str) {
        if let Some(not_logged) = self.warnings.pass() {
            let kind = self.kind;
            warn!(kind, reason, not_logged, "cannot export telemetry");
        }
    }
}

#[cfg(test)]
mod tests {
    use axum::{Router, http::StatusCode};

    use super::*;
    use crate::{
        config::Secret,
        telemetry::testing::{Logs, serve},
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
    async fn reports_a_failing_collector_once_and_without_secrets() {
        let router = Router::new().fallback(async || (StatusCode::UNAUTHORIZED, "hunter2"));
        let url = serve(router).await;
        let (logs, _guards) = Logs::collect();

        let connection = Connection::new(&TelemetryConfig {
            headers: vec![("x-token".to_owned(), Secret::new("hunter2"))],
        });
        let connection = connection.unwrap();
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
