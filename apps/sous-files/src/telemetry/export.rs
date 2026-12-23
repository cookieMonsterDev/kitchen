//! Sends telemetry to a collector with OTLP over HTTP.

use std::{
    collections::HashMap,
    env,
    ffi::OsStr,
    sync::{Mutex, PoisonError},
    time::{Duration, Instant},
};

use anyhow::{Context, anyhow};
use async_trait::async_trait;
use opentelemetry_http::{Bytes, HttpClient, HttpError, Request, Response};
use opentelemetry_otlp::{LogExporter, MetricExporter, SpanExporter, WithHttpConfig};
use reqwest::redirect::Policy;
use tokio::runtime::Handle;
use tracing::warn;

use crate::config::TelemetryConfig;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// How often a failing collector is reported, for each signal.
const WARNING_INTERVAL: Duration = Duration::from_mins(5);

/// `None` for a signal that is not exported.
pub struct Exporters {
    pub traces: Option<SpanExporter>,
    pub metrics: Option<MetricExporter>,
    pub logs: Option<LogExporter>,
}

impl Exporters {
    /// Reads the signals to export from `OTEL_*_EXPORTER`, and the endpoints and more headers
    /// from `OTEL_EXPORTER_OTLP_*`.
    pub fn from_env(config: &TelemetryConfig) -> anyhow::Result<Self> {
        let connection = Connection::new(config)?;
        // The SDK's own error quotes the endpoint, which can contain a password.
        let hidden = |_| {
            anyhow!(
                "invalid configuration: OTEL_EXPORTER_OTLP_ENDPOINT, or its variant for one \
                 signal, is not a URL"
            )
        };
        Ok(Self {
            traces: is_exported("OTEL_TRACES_EXPORTER")?
                .then(|| {
                    connection
                        .apply("traces", SpanExporter::builder().with_http())
                        .build()
                })
                .transpose()
                .map_err(hidden)?,
            metrics: is_exported("OTEL_METRICS_EXPORTER")?
                .then(|| {
                    connection
                        .apply("metrics", MetricExporter::builder().with_http())
                        .build()
                })
                .transpose()
                .map_err(hidden)?,
            logs: is_exported("OTEL_LOGS_EXPORTER")?
                .then(|| {
                    connection
                        .apply("logs", LogExporter::builder().with_http())
                        .build()
                })
                .transpose()
                .map_err(hidden)?,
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

/// What the exporters of all signals share.
pub struct Connection {
    http: reqwest::Client,
    headers: HashMap<String, String>,
}

impl Connection {
    pub fn new(config: &TelemetryConfig) -> anyhow::Result<Self> {
        let http = reqwest::Client::builder()
            // A redirect would take the configured headers to another host.
            .redirect(Policy::none())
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

    pub fn apply<Builder: WithHttpConfig>(
        &self,
        signal: &'static str,
        exporter: Builder,
    ) -> Builder {
        exporter
            .with_headers(self.headers.clone())
            .with_http_client(self.client(signal))
    }

    fn client(&self, signal: &'static str) -> ExportClient {
        ExportClient {
            signal,
            http: self.http.clone(),
            runtime: Handle::current(),
            warned_at: Mutex::default(),
        }
    }
}

/// Sends the exports of one signal.
///
/// The SDK's batch processors call it from threads of their own, where reqwest has no runtime
/// to work with. It therefore sends on the runtime of the server.
#[derive(Debug)]
struct ExportClient {
    signal: &'static str,
    http: reqwest::Client,
    runtime: Handle,
    warned_at: Mutex<Option<Instant>>,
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
                let reason = without_url(error);
                self.warn(&reason);
                Err(reason.into())
            }
        }
    }
}

impl ExportClient {
    /// The SDK exports again every few seconds, so most failures repeat the last one.
    fn warn(&self, reason: &str) {
        let mut warned_at = self
            .warned_at
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if warned_at.is_none_or(|time| time.elapsed() >= WARNING_INTERVAL) {
            *warned_at = Some(Instant::now());
            warn!(signal = self.signal, reason, "cannot export telemetry");
        }
    }
}

/// The URL can contain a password.
fn without_url(error: HttpError) -> String {
    match error.downcast::<reqwest::Error>() {
        Ok(error) => format!("{:#}", anyhow::Error::new(error.without_url())),
        Err(error) => error.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use std::io;

    use axum::{Router, http::StatusCode};
    use tokio::net::TcpListener;
    use tracing_subscriber::util::SubscriberInitExt;

    use super::*;
    use crate::config::Secret;

    #[derive(Clone, Default)]
    struct Logs(std::sync::Arc<Mutex<Vec<u8>>>);

    impl io::Write for Logs {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().write(bytes)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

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
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let router = Router::new().fallback(async || (StatusCode::UNAUTHORIZED, "hunter2"));
        tokio::spawn(async move { axum::serve(listener, router).await });
        let logs = Logs::default();
        let writer = logs.clone();
        let _guard = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_writer(move || writer.clone())
            .set_default();

        let connection = Connection::new(&TelemetryConfig {
            headers: vec![("x-token".to_owned(), Secret::new("hunter2"))],
        });
        let connection = connection.unwrap();
        for (signal, address) in [
            ("traces", address),
            ("logs", "127.0.0.1:1".parse().unwrap()),
        ] {
            let client = connection.client(signal);
            for _ in 0..3 {
                let request = Request::post(format!("http://user:hunter2@{address}/v1/{signal}"));
                let _ = client.send_bytes(request.body(Bytes::new()).unwrap()).await;
            }
        }

        let logs = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
        assert_eq!(logs.matches("cannot export telemetry").count(), 2, "{logs}");
        assert!(logs.contains("401"), "{logs}");
        assert!(logs.contains("refused"), "{logs}");
        assert!(!logs.contains("hunter2"), "{logs}");
    }
}
