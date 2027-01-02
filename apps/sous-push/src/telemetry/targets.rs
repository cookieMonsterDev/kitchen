//! The connections and pauses of all targets, added up for each app and provider. A target can be a
//! push service that a device named, and attributes must not name those.

use std::{
    collections::HashMap,
    mem,
    sync::{Arc, Mutex, MutexGuard},
};

use opentelemetry::{KeyValue, metrics::Meter};

use crate::{
    locks,
    model::{AppName, ProviderKind},
    providers::TargetKey,
    reason::Reason,
    transport::ConnectionState,
};

/// The export reads the sums, so that a change only costs the numbers.
#[derive(Clone, Default)]
pub struct Targets(Arc<Mutex<State>>);

#[derive(Default)]
struct State {
    /// Only targets that have connections, because devices can name any number of them.
    connected: HashMap<TargetKey, ConnectionState>,
    paused: HashMap<TargetKey, Reason>,
    /// Those that are zero again stay, so that the gauges say so.
    connections: HashMap<(AppName, ProviderKind), ConnectionState>,
    pauses: HashMap<(AppName, ProviderKind, Reason), usize>,
}

impl Targets {
    pub fn observed_by(meter: &Meter) -> Self {
        let targets = Self::default();
        let connection_gauge = |name, unit, description, value: fn(&ConnectionState) -> usize| {
            let targets = targets.clone();
            meter
                .u64_observable_gauge(name)
                .with_unit(unit)
                .with_description(description)
                .with_callback(move |gauge| {
                    for ((app, provider), state) in &targets.lock().connections {
                        gauge.observe(value(state) as u64, &[of_app(app), of_provider(*provider)]);
                    }
                })
                .build();
        };
        connection_gauge(
            "sous_push.provider.connections",
            "{connection}",
            "Open connections to a provider",
            |state| state.connections,
        );
        connection_gauge(
            "sous_push.provider.in_flight",
            "{request}",
            "Requests to a provider that have no answer yet",
            |state| state.in_flight,
        );
        let paused = targets.clone();
        meter
            .u64_observable_gauge("sous_push.provider.paused")
            .with_unit("1")
            .with_description("1 while nothing is sent to a provider or one of its hosts, else 0")
            .with_callback(move |gauge| {
                for ((app, provider, reason), count) in &paused.lock().pauses {
                    let reason = KeyValue::new("reason", reason.code());
                    let attributes = [of_app(app), of_provider(*provider), reason];
                    gauge.observe((*count > 0).into(), &attributes);
                }
            })
            .build();
        targets
    }

    pub fn set_connections(&self, target: &TargetKey, state: ConnectionState) {
        let mut all = self.lock();
        let before = if state == ConnectionState::default() {
            all.connected.remove(target)
        } else if let Some(known) = all.connected.get_mut(target) {
            Some(mem::replace(known, state))
        } else {
            all.connected.insert(target.clone(), state)
        };
        let before = before.unwrap_or_default();
        let key = (target.app.clone(), target.provider);
        let sum = all.connections.entry(key).or_default();
        sum.connections = sum.connections + state.connections - before.connections;
        sum.in_flight = sum.in_flight + state.in_flight - before.in_flight;
    }

    pub fn set_pause(&self, target: &TargetKey, reason: Option<Reason>) {
        let mut all = self.lock();
        let before = match reason {
            Some(reason) => all.paused.insert(target.clone(), reason),
            None => all.paused.remove(target),
        };
        let key = |reason| (target.app.clone(), target.provider, reason);
        if let Some(reason) = reason {
            *all.pauses.entry(key(reason)).or_default() += 1;
        }
        if let Some(before) = before {
            *all.pauses.entry(key(before)).or_default() -= 1;
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        locks::lock(&self.0)
    }
}

fn of_app(app: &AppName) -> KeyValue {
    KeyValue::new("app", app.to_string())
}

pub fn of_provider(provider: ProviderKind) -> KeyValue {
    KeyValue::new("provider", provider.name())
}
