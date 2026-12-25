use std::{
    collections::{BTreeMap, HashSet},
    num::NonZeroU32,
    time::Duration,
};

use axum::http::{
    HeaderMap, HeaderName, HeaderValue,
    header::{
        ACCEPT_ENCODING, CONNECTION, CONTENT_LENGTH, HOST, TE, TRAILER, TRANSFER_ENCODING, UPGRADE,
    },
};
use reqwest::Url;
use serde::{Deserialize, Deserializer, de::Error};

use super::{Access, Namespaces, StatusSettings, duration};
use crate::outgoing;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(1);

/// With a backend that answers in 10 ms, this is enough for more than 10,000 requests per second.
const DEFAULT_REQUESTS_IN_PROGRESS: NonZeroU32 = NonZeroU32::new(128).unwrap();

/// Which questions the backend answers, and where.
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BackendSettings {
    pub connect: Option<EndpointSettings>,
    pub refresh: Option<EndpointSettings>,
    pub subscribe: Option<EndpointSettings>,
    pub sub_refresh: Option<EndpointSettings>,
    pub publish: Option<EndpointSettings>,
    pub rpc: Option<EndpointSettings>,
}

/// Where the backend answers one kind of question, and what it learns with it.
///
/// It cannot be printed, because the URL and the headers can hold secrets.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EndpointSettings {
    #[serde(deserialize_with = "url")]
    pub url: Url,
    /// For the whole request, including the wait for its turn.
    #[serde(default = "default_timeout", deserialize_with = "timeout")]
    pub timeout: Duration,
    /// Of the whole node. Others wait for their turn. Each endpoint has its own, so that a slow
    /// method of the app does not keep clients from connecting.
    #[serde(default = "default_requests_in_progress")]
    pub max_requests_in_progress: NonZeroU32,
    /// Sent with every request.
    #[serde(default, deserialize_with = "headers")]
    pub headers: HeaderMap,
    /// Headers that are passed on from the HTTP request with which the client came.
    #[serde(default, deserialize_with = "header_names")]
    pub forward_headers: HashSet<HeaderName>,
    /// Headers that are passed on from `connect`, where the client can claim anything.
    #[serde(default, deserialize_with = "header_names")]
    pub forward_claimed_headers: HashSet<HeaderName>,
    #[serde(default)]
    pub include_meta: bool,
    /// Whether payloads are sent as base64, so that they need not be JSON.
    #[serde(default)]
    pub base64: bool,
}

impl BackendSettings {
    /// Finds something that is left to the backend, but that no endpoint answers.
    pub fn check(&self, namespaces: &Namespaces, statuses: &StatusSettings) -> Result<(), String> {
        if statuses.watch == Access::Backend && self.subscribe.is_none() {
            return Err(
                "has no endpoint for subscribe, which SOUS_REALTIME_WATCH_STATUSES needs"
                    .to_owned(),
            );
        }
        for (name, namespace) in namespaces.iter() {
            for (question, is_asked, endpoint) in [
                (
                    "subscribe",
                    namespace.subscribe == Access::Backend,
                    &self.subscribe,
                ),
                (
                    "publish",
                    namespace.publish == Access::Backend,
                    &self.publish,
                ),
                (
                    "sub_refresh",
                    namespace.backend_renews_subscriptions,
                    &self.sub_refresh,
                ),
            ] {
                if is_asked && endpoint.is_none() {
                    return Err(format!(
                        "has no endpoint for {question}, which namespace {name} needs"
                    ));
                }
            }
        }
        Ok(())
    }
}

// The part before the comma of these errors is not shown, because it could quote the value.

fn url<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Url, D::Error> {
    Url::parse(&String::deserialize(deserializer)?)
        .ok()
        .filter(outgoing::is_http)
        .ok_or_else(|| D::Error::custom("invalid, expected a URL with http or https"))
}

fn default_timeout() -> Duration {
    DEFAULT_TIMEOUT
}

fn default_requests_in_progress() -> NonZeroU32 {
    DEFAULT_REQUESTS_IN_PROGRESS
}

fn timeout<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Duration, D::Error> {
    let timeout = duration::deserialize(deserializer)?;
    if timeout.is_zero() {
        return Err(D::Error::custom("zero, expected a longer duration"));
    }
    Ok(timeout)
}

/// Refuses headers that say how a message is sent. A client could otherwise make the backend take
/// one request for two, or answer in a way that cannot be read.
fn header_name(text: &str) -> Option<HeaderName> {
    let name = HeaderName::from_bytes(text.as_bytes()).ok()?;
    let belongs_to_connection = [
        ACCEPT_ENCODING,
        CONNECTION,
        CONTENT_LENGTH,
        HOST,
        TE,
        TRAILER,
        TRANSFER_ENCODING,
        UPGRADE,
    ]
    .contains(&name);
    (!belongs_to_connection).then_some(name)
}

fn header_names<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<HashSet<HeaderName>, D::Error> {
    let names = Vec::<String>::deserialize(deserializer)?;
    let names: Option<_> = names.iter().map(|name| header_name(name)).collect();
    names.ok_or_else(|| {
        D::Error::custom("invalid, expected headers that do not belong to the connection")
    })
}

fn headers<'de, D: Deserializer<'de>>(deserializer: D) -> Result<HeaderMap, D::Error> {
    let headers = BTreeMap::<String, String>::deserialize(deserializer)?;
    let headers: Option<_> = headers
        .into_iter()
        .map(|(name, value)| Some((header_name(&name)?, HeaderValue::from_str(&value).ok()?)))
        .collect();
    headers.ok_or_else(|| {
        D::Error::custom(
            "invalid, expected headers that do not belong to the connection, with ASCII values",
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{env::EnvReader, namespaces};

    fn read(toml: &str) -> Result<BackendSettings, String> {
        let mut env = EnvReader::of(&[("BACKEND", toml)]);
        let settings = env.optional_toml("BACKEND");
        settings.ok_or_else(|| env.finish().0.concat())
    }

    #[test]
    fn reads_an_endpoint() {
        let settings = read(
            r#"
            [connect]
            url = "https://user:hunter2@app.example/connect?key=hunter2"
            timeout = "500ms"
            max_requests_in_progress = 5
            headers = { X-Key = "hunter2" }
            forward_headers = ["Cookie", "Origin"]
            forward_claimed_headers = ["Authorization"]
            include_meta = true
            base64 = true

            [rpc]
            url = "http://app.example/rpc"
            "#,
        );
        let settings = settings.unwrap_or_else(|problem| panic!("{problem}"));
        assert!(settings.refresh.is_none());

        let connect = settings.connect.unwrap();
        assert_eq!(connect.timeout, Duration::from_millis(500));
        assert_eq!(connect.max_requests_in_progress.get(), 5);
        let names = ["cookie", "origin"].map(HeaderName::from_static);
        assert_eq!(connect.forward_headers, HashSet::from(names));
        let names = [HeaderName::from_static("authorization")];
        assert_eq!(connect.forward_claimed_headers, HashSet::from(names));
        assert!(connect.include_meta && connect.base64);
        assert_eq!(connect.headers["x-key"], "hunter2");

        let rpc = settings.rpc.unwrap();
        assert_eq!(rpc.timeout, Duration::from_secs(1));
        assert!(rpc.forward_headers.is_empty() && rpc.forward_claimed_headers.is_empty());
        assert!(!rpc.include_meta && !rpc.base64);
    }

    #[test]
    fn explains_what_is_wrong_without_the_value() {
        let endpoint = "[rpc]\nurl = \"http://a\"";
        for (toml, hint) in [
            ("[hunter2]", "line 1: expected one of"),
            ("[rpc]", "line 1: missing field `url`"),
            ("[rpc]\nurl = \"hunter2\"", "line 2: expected a URL"),
            ("[rpc]\nurl = \"ftp://hunter2\"", "line 2: expected a URL"),
            ("[rpc]\nurl = \"grpc://hunter2\"", "line 2: expected a URL"),
            (
                &format!("{endpoint}\nhunter2 = 1"),
                "line 3: expected one of",
            ),
            (
                &format!("{endpoint}\ntimeout = \"0s\""),
                "line 3: expected a longer",
            ),
            (
                &format!("{endpoint}\nmax_requests_in_progress = 0"),
                "line 3: expected a whole number above zero",
            ),
            (
                &format!("{endpoint}\ntimeout = \"hunter2\""),
                "line 3: expected a duration",
            ),
            (
                &format!("{endpoint}\nforward_headers = [\"hunter 2\"]"),
                "line 3: expected headers",
            ),
            (
                &format!("{endpoint}\nforward_headers = [\"Host\"]"),
                "line 3: expected headers",
            ),
            (
                &format!("{endpoint}\nforward_claimed_headers = [\"Content-Length\"]"),
                "line 3: expected headers",
            ),
            (
                &format!("{endpoint}\nheaders.X-Key = \"hunter2\\n\""),
                "line 3: expected headers",
            ),
            (
                &format!("{endpoint}\nheaders.Upgrade = \"hunter2\""),
                "line 3: expected headers",
            ),
            (
                &format!("{endpoint}\nheaders.X-Key = 2"),
                "line 3: expected a string",
            ),
        ] {
            let problem = read(toml)
                .err()
                .unwrap_or_else(|| panic!("{toml} is invalid"));
            let expected = format!("SOUS_REALTIME_BACKEND {hint}");
            assert!(problem.starts_with(&expected), "{toml}: {problem}");
            assert!(!problem.contains("hunter"), "{toml}: {problem}");
        }
    }

    #[test]
    fn a_namespace_needs_the_endpoints_that_it_asks() {
        let everything = ["subscribe", "publish", "sub_refresh"]
            .map(|question| format!("[{question}]\nurl = \"http://a\"\n"));
        let everything = read(&everything.concat()).ok().unwrap();
        let nothing = BackendSettings::default();
        let nobody = StatusSettings::default();
        for (question, setting) in [
            ("subscribe", "subscribe = \"backend\""),
            ("publish", "publish = \"backend\""),
            ("sub_refresh", "backend_renews_subscriptions = true"),
        ] {
            let namespaces = namespaces(&format!("[a]\n[chat]\n{setting}"));
            let problem = nothing.check(&namespaces, &nobody).unwrap_err();
            let expected = format!("has no endpoint for {question}, which namespace chat needs");
            assert_eq!(problem, expected);
            assert_eq!(everything.check(&namespaces, &nobody), Ok(()));
        }
        let namespaces = namespaces("[default]");
        assert_eq!(nothing.check(&namespaces, &nobody), Ok(()));

        let watched = StatusSettings {
            watch: Access::Backend,
            ..StatusSettings::default()
        };
        let problem = nothing.check(&namespaces, &watched).unwrap_err();
        assert!(problem.contains("WATCH_STATUSES"), "{problem}");
        assert_eq!(everything.check(&namespaces, &watched), Ok(()));
    }
}
