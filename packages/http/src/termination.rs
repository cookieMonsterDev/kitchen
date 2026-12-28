use anyhow::Context;
use tokio::signal::unix::{SignalKind, signal};

/// Installs the handlers for `SIGTERM` and `SIGINT`, and returns a future that waits for the first of
/// these signals.
///
/// Call it before anything slow: until then, the first process of a container ignores them.
pub fn termination_signal() -> anyhow::Result<impl Future<Output = ()>> {
    let mut terminate = signal(SignalKind::terminate()).context("cannot handle SIGTERM")?;
    let mut interrupt = signal(SignalKind::interrupt()).context("cannot handle SIGINT")?;
    Ok(async move {
        tokio::select! {
            _ = terminate.recv() => {}
            _ = interrupt.recv() => {}
        }
    })
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use rustix::process::{Signal, getpid, kill_process};
    use tokio::time::timeout;

    use super::*;

    #[tokio::test]
    async fn waits_for_either_signal() {
        for signal in [Signal::TERM, Signal::INT] {
            let mut termination = Box::pin(termination_signal().unwrap());
            let early = timeout(Duration::from_millis(20), &mut termination).await;
            assert!(early.is_err(), "ended before {signal:?}");
            kill_process(getpid(), signal).unwrap();
            let ended = timeout(Duration::from_secs(10), termination).await;
            assert!(ended.is_ok(), "ignored {signal:?}");
        }
    }
}
