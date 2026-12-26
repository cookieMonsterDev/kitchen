use std::collections::HashMap;

use opentelemetry::{Context, propagation::TextMapPropagator};
use opentelemetry_sdk::propagation::TraceContextPropagator;

const HEADER: &str = "traceparent";

/// The current span as a `traceparent`, for work that continues its trace elsewhere. `None`
/// when telemetry is off.
pub fn current_traceparent() -> Option<String> {
    let mut carrier = HashMap::new();
    TraceContextPropagator::new().inject(&mut carrier);
    carrier.remove(HEADER)
}

/// The context of the span with this `traceparent`, to continue its trace.
pub fn context_of(traceparent: Option<String>) -> Context {
    let carrier: HashMap<_, _> = traceparent
        .map(|value| (HEADER.to_owned(), value))
        .into_iter()
        .collect();
    TraceContextPropagator::new().extract(&carrier)
}
