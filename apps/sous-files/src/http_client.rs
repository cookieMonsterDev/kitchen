//! Requests to buckets, the webhook endpoint and SNS.

use std::time::Duration;

use anyhow::Context;
use reqwest::redirect::Policy;

/// Each sender limits the time of its requests itself: a `read_timeout` would also cover all
/// the time it takes to send a large file. The client follows no redirects: a request is only
/// meant for the configured or checked host.
pub fn new() -> anyhow::Result<reqwest::Client> {
    reqwest::Client::builder()
        .redirect(Policy::none())
        .connect_timeout(Duration::from_secs(5))
        .build()
        .context("cannot create the HTTP client")
}

/// Names all causes of an error, but not the URL, which can contain a secret.
pub fn describe(error: reqwest::Error) -> String {
    format!("{:#}", anyhow::Error::new(error.without_url()))
}
