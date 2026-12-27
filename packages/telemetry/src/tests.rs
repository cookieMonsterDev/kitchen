//! What the collector gets does not depend on the app, except for what is in [`App`].

use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

use axum::{
    Router,
    http::{Method, StatusCode},
    routing::{any, get},
};
use opentelemetry::trace::SpanBuilder;
use opentelemetry_proto::tonic::{
    collector::{
        logs::v1::ExportLogsServiceRequest, metrics::v1::ExportMetricsServiceRequest,
        trace::v1::ExportTraceServiceRequest,
    },
    common::v1::KeyValue,
    resource::v1::Resource,
    trace::v1::{span::SpanKind, status},
};
use tokio::net::TcpListener;
use tracing::{info, warn};

use crate::{
    App, ExportFailure, Telemetry, context_of, current_traceparent,
    testing::{Collector, export_logs, serve, telemetry_to, text, traceparent_of, url_of},
};

const TRACEPARENT: &str = "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01";

pub const APP: App = App {
    name: "test-app",
    version: "4.7.11",
    crate_name: "test_app",
    request_description: "Duration of test requests",
    log_failure: |ExportFailure { kind, reason, .. }| {
        warn!(kind, reason, "cannot export telemetry");
    },
};

#[tokio::test]
async fn exports_in_the_name_of_the_app() {
    let collector = Collector::start().await;
    let telemetry = collector.telemetry(&APP);
    let _logs = export_logs(&telemetry);
    call(&telemetry).await;
    info!(target: "test_app::module", "a message of the app");
    info!(target: "library", "a message of a library");
    info!("a message of this package");
    assert!(telemetry.shutdown().await);

    let mut traces = collector.exported::<ExportTraceServiceRequest>("traces");
    let traces = traces.remove(0).resource_spans.remove(0);
    let mut metrics = collector.exported::<ExportMetricsServiceRequest>("metrics");
    let metrics = metrics.remove(0).resource_metrics.remove(0);
    let mut logs = collector.exported::<ExportLogsServiceRequest>("logs");
    let logs = logs.remove(0).resource_logs.remove(0);
    for resource in [traces.resource, metrics.resource, logs.resource] {
        let attributes = attributes_of(resource.unwrap());
        assert_eq!(attributes["service.name"], "test-app");
        assert_eq!(attributes["service.version"], "4.7.11");
    }
    let tracer = traces.scope_spans[0].scope.as_ref().unwrap();
    let meter = metrics.scope_metrics[0].scope.as_ref().unwrap();
    assert_eq!([&*tracer.name, &*meter.name], ["test_app"; 2]);
    let metric = &metrics.scope_metrics[0].metrics[0];
    assert_eq!(metric.description, "Duration of test requests");

    let messages: Vec<_> = collector.logs().into_keys().collect();
    assert_eq!(messages, ["a message of the app"]);
}

#[tokio::test]
async fn continues_a_trace_only_when_traces_are_exported() {
    let collector = Collector::start().await;
    let telemetry = collector.telemetry(&APP);
    let start = |telemetry: &Telemetry| {
        let parent = context_of(Some(TRACEPARENT.to_owned()));
        telemetry.start_span(SpanBuilder::from_name("work"), &parent)
    };
    let continued = {
        let _context = start(&telemetry).attach();
        current_traceparent()
    };
    assert!(telemetry.shutdown().await);
    let span = &collector.spans()["work"][0];
    assert_eq!(continued, Some(traceparent_of(span)));
    assert_eq!(
        &traceparent_of(span)[..36],
        &TRACEPARENT[..36],
        "another trace"
    );

    for telemetry in [
        Telemetry::default(),
        collector.telemetry_without_traces(&APP),
    ] {
        let _context = start(&telemetry).attach();
        assert_eq!(current_traceparent().as_deref(), Some(TRACEPARENT));
    }
    let _context = context_of(None).attach();
    assert_eq!(current_traceparent(), None);
}

#[tokio::test]
async fn describes_a_request_without_its_path_or_an_unknown_method() {
    let collector = Collector::start().await;
    let telemetry = collector.telemetry(&APP);
    let failing = any(async || StatusCode::INTERNAL_SERVER_ERROR);
    let router = telemetry.record_requests(Router::new().route("/items/{id}", failing));
    let url = serve(router).await;
    for method in [Method::GET, Method::from_bytes(b"BREW").unwrap()] {
        let request = reqwest::Client::new().request(method, format!("{url}/items/7"));
        request.send().await.unwrap();
    }
    assert!(telemetry.shutdown().await);

    let spans = collector.spans();
    for (name, method) in [("GET /items/{id}", "GET"), ("HTTP /items/{id}", "_OTHER")] {
        let span = &spans[name][0];
        assert_eq!(span.kind(), SpanKind::Server);
        assert_eq!(
            span.status.as_ref().unwrap().code(),
            status::StatusCode::Error
        );
        let attributes: Vec<_> = span.attributes.iter().cloned().map(name_and_text).collect();
        let expected = [
            ("http.request.method", method),
            ("http.route", "/items/{id}"),
            ("url.scheme", "http"),
            ("http.response.status_code", "500"),
        ];
        assert_eq!(
            attributes,
            expected.map(|(name, value)| (name.to_owned(), value.to_owned()))
        );
    }
}

#[tokio::test]
async fn hands_on_the_trace_of_the_caller_when_traces_are_not_exported() {
    let collector = Collector::start().await;
    let telemetry = collector.telemetry_without_traces(&APP);
    let routes = Router::new().route("/", get(async || current_traceparent().unwrap_or_default()));
    let url = serve(telemetry.record_requests(routes)).await;
    let request = reqwest::Client::new()
        .get(url)
        .header("traceparent", TRACEPARENT);
    let response = request.send().await.unwrap();
    assert_eq!(response.text().await.unwrap(), TRACEPARENT);
}

#[tokio::test]
async fn knows_whether_metrics_are_exported() {
    let collector = Collector::start().await;
    assert!(collector.telemetry(&APP).exports_metrics());
    let without_metrics = collector.telemetry_without_metrics(&APP);
    assert!(without_metrics.meter().is_some());
    assert!(!without_metrics.exports_metrics());
}

#[tokio::test]
async fn does_nothing_when_it_is_off() {
    let telemetry = Telemetry::default();
    call(&telemetry).await;
    assert!(telemetry.meter().is_none());
    assert!(!telemetry.exports_metrics());
    let layer = telemetry.log_layer::<tracing_subscriber::Registry>();
    assert!(layer.is_none());
    assert!(telemetry.shutdown().await);
}

#[tokio::test]
async fn stops_in_time_without_a_working_collector() {
    let silent = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let silent_url = url_of(&silent);
    let stop = async |url: &str| {
        let telemetry = telemetry_to(&APP, url);
        call(&telemetry).await;
        let started_at = Instant::now();
        assert!(!telemetry.shutdown().await);
        started_at.elapsed()
    };
    let (refused, unanswered) = tokio::join!(stop("http://127.0.0.1:1"), stop(&silent_url));
    assert!(refused < Duration::from_secs(4), "{refused:?}");
    assert!(unanswered < Duration::from_secs(7), "{unanswered:?}");
}

/// Sends one request to a router that records it.
async fn call(telemetry: &Telemetry) {
    let router = telemetry.record_requests(Router::new().route("/", get(async || ())));
    let response = reqwest::get(serve(router).await).await.unwrap();
    assert_eq!(response.status(), 200);
}

fn attributes_of(resource: Resource) -> BTreeMap<String, String> {
    let attributes = resource.attributes.into_iter();
    attributes.map(name_and_text).collect()
}

fn name_and_text(attribute: KeyValue) -> (String, String) {
    (attribute.key, text(attribute.value.unwrap().value))
}
