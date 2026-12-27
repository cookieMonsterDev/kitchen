use opentelemetry::{
    Context,
    propagation::{Extractor, Injector, TextMapPropagator},
};
use opentelemetry_sdk::propagation::TraceContextPropagator;

const HEADER: &str = "traceparent";

/// The current span as a `traceparent`, for work that continues its trace elsewhere. `None`
/// when telemetry is off.
pub fn current_traceparent() -> Option<String> {
    let mut carrier = Carrier(None);
    TraceContextPropagator::new().inject(&mut carrier);
    carrier.0
}

/// The context of the span with this `traceparent`, to continue its trace.
pub fn context_of(traceparent: Option<String>) -> Context {
    TraceContextPropagator::new().extract(&Carrier(traceparent))
}

/// Holds only a `traceparent`, which needs no map.
struct Carrier(Option<String>);

impl Injector for Carrier {
    fn set(&mut self, key: &str, value: String) {
        if key == HEADER {
            self.0 = Some(value);
        }
    }
}

impl Extractor for Carrier {
    fn get(&self, key: &str) -> Option<&str> {
        self.0.as_deref().filter(|_| key == HEADER)
    }

    fn keys(&self) -> Vec<&str> {
        self.0.iter().map(|_| HEADER).collect()
    }
}
