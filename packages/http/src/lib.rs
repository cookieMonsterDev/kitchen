//! What the apps share around HTTP and their process. Their servers, limits and error bodies are in
//! the apps, because they differ on purpose.

mod client;
mod healthcheck;
mod termination;
#[cfg(test)]
mod testing;
mod throttle;

pub use client::{client, describe};
pub use healthcheck::healthcheck;
pub use termination::termination_signal;
pub use throttle::Throttle;
