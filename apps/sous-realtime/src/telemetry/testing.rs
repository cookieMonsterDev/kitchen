//! What tests of other modules need too: the logs of a thread, and a server for requests.

use std::{
    io,
    sync::{Arc, Mutex},
};

use axum::Router;
use tokio::net::TcpListener;
use tracing::{
    Dispatch,
    subscriber::{DefaultGuard, NoSubscriber},
};
use tracing_subscriber::util::SubscriberInitExt;

/// Hands `subscriber` what this thread logs, until the result is dropped.
///
/// The second subscriber wants nothing, but must exist. If there is only one, `tracing` asks the
/// first thread that reaches a log statement whether somebody wants the message. In another test
/// nobody does, and `tracing` then skips the statement everywhere.
pub fn collect_logs(subscriber: impl SubscriberInitExt) -> (DefaultGuard, Dispatch) {
    let second = Dispatch::new(NoSubscriber::default());
    (subscriber.set_default(), second)
}

/// What this thread logs, as text.
#[derive(Clone, Default)]
pub struct Logs(Arc<Mutex<Vec<u8>>>);

impl io::Write for Logs {
    fn write(&mut self, text: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().write(text)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Logs {
    /// Collects it until the guards are dropped.
    pub fn collect() -> (Self, (DefaultGuard, Dispatch)) {
        let logs = Self::default();
        let writer = logs.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || writer.clone());
        (logs, collect_logs(subscriber))
    }

    /// Takes the lines so far.
    pub fn lines(&self) -> Vec<String> {
        let text = std::mem::take(&mut *self.0.lock().unwrap());
        let text = String::from_utf8(text).unwrap();
        text.lines().map(str::to_owned).collect()
    }
}

/// Serves `router` on this machine, and returns its URL.
pub async fn serve(router: Router) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = url_of(&listener);
    tokio::spawn(async move { axum::serve(listener, router).await });
    url
}

pub fn url_of(listener: &TcpListener) -> String {
    format!("http://{}", listener.local_addr().unwrap())
}
