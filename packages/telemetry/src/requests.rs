use std::{sync::Arc, time::Instant};

use axum::{
    extract::{MatchedPath, Request, State},
    http::Method,
    middleware::Next,
    response::Response,
};
use opentelemetry::{
    KeyValue,
    context::FutureExt,
    propagation::TextMapPropagator,
    trace::{SpanBuilder, SpanKind, Status, TraceContextExt},
};
use opentelemetry_http::HeaderExtractor;
use opentelemetry_sdk::propagation::TraceContextPropagator;

use crate::pipeline::Pipeline;

/// Middleware that continues the trace of the caller. It names the route and never the path,
/// which can hold anything.
pub async fn record_request(
    State(pipeline): State<Arc<Pipeline>>,
    route: MatchedPath,
    request: Request,
    next: Next,
) -> Response {
    let method = known_method(request.method());
    let route: Arc<str> = route.as_str().into();
    let attributes = [
        KeyValue::new("http.request.method", method.unwrap_or("_OTHER")),
        KeyValue::new("http.route", Arc::clone(&route)),
        KeyValue::new("url.scheme", "http"),
    ];
    let parent = TraceContextPropagator::new().extract(&HeaderExtractor(request.headers()));
    let span = || {
        SpanBuilder::from_name(format!("{} {route}", method.unwrap_or("HTTP")))
            .with_kind(SpanKind::Server)
            .with_attributes(attributes.clone())
    };
    let context = pipeline.start_span(span, &parent);

    let started_at = Instant::now();
    let response = next.run(request).with_context(context.clone()).await;
    let status = response.status();
    let status_code = KeyValue::new("http.response.status_code", i64::from(status.as_u16()));
    context.span().set_attribute(status_code.clone());
    if status.is_server_error() {
        context.span().set_status(Status::error(""));
    }
    let [method, route, scheme] = attributes;
    pipeline.request_duration.record(
        started_at.elapsed().as_secs_f64(),
        &[method, route, scheme, status_code],
    );
    response
}

/// Strangers can send any word as the method, and each would be a series of its own.
fn known_method(method: &Method) -> Option<&'static str> {
    [
        "GET", "HEAD", "POST", "PUT", "DELETE", "CONNECT", "OPTIONS", "TRACE", "PATCH",
    ]
    .into_iter()
    .find(|known| method == known)
}
