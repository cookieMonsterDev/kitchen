//! Requests to buckets, the webhook endpoint and SNS.

use std::time::Duration;

use anyhow::Context;
use reqwest::redirect::Policy;

use crate::checks;

/// A silent connection is probed this often. Without that, a network could drop it unnoticed while
/// a provider takes minutes to join the parts of a file.
const KEEPALIVE: Duration = Duration::from_secs(15);

/// Each sender limits the time of its requests itself: a `read_timeout` would also cover all
/// the time it takes to send a large file. The client follows no redirects: a request is only
/// meant for the configured or checked host.
///
/// With HTTP/2, all requests to a host would share one connection and its limit of requests.
pub fn new() -> anyhow::Result<reqwest::Client> {
    reqwest::Client::builder()
        .redirect(Policy::none())
        .connect_timeout(Duration::from_secs(5))
        .http1_only()
        // A burst can otherwise leave several times as many connections as it had requests.
        .pool_max_idle_per_host(checks::CONCURRENCY)
        .tcp_keepalive(KEEPALIVE)
        .tcp_keepalive_interval(KEEPALIVE)
        .tcp_keepalive_retries(3)
        .build()
        .context("cannot create the HTTP client")
}

/// Names all causes of an error, but not the URL, which can contain a secret.
pub fn describe(error: reqwest::Error) -> String {
    format!("{:#}", anyhow::Error::new(error.without_url()))
}
