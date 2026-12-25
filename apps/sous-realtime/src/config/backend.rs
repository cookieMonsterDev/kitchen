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

use super::{Namespaces, duration};
use crate::{
    codes::{ClientError, Disconnect, Refusal},
    outgoing,
};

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

/// Where the backend answers one kind of question, and what it learns with it. The fields have the
/// names of those of a proxy in Centrifugo.
///
/// It cannot be printed, because the URL and the static headers can hold secrets.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EndpointSettings {
    #[serde(deserialize_with = "url")]
    pub endpoint: Url,
    /// For the whole request, including the wait for its turn.
    #[serde(default = "default_timeout", deserialize_with = "timeout")]
    pub timeout: Duration,
    /// Of the whole node. Others wait for their turn. Each endpoint has its own, so that a slow
    /// method of the app does not keep clients from connecting.
    #[serde(default = "default_requests_in_progress")]
    pub max_requests_in_progress: NonZeroU32,
    /// Headers that are passed on from the HTTP request with which the client came.
    #[serde(default, deserialize_with = "header_names")]
    pub http_headers: HashSet<HeaderName>,
    /// Headers that are passed on from `connect`, where the client can claim anything.
    #[serde(default, deserialize_with = "header_names")]
    pub emulated_headers: HashSet<HeaderName>,
    #[serde(default)]
    pub include_connection_meta: bool,
    /// Whether payloads are sent as base64, so that they need not be JSON.
    #[serde(default)]
    pub binary_encoding: bool,
    #[serde(default)]
    pub http: HttpSettings,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HttpSettings {
    #[serde(deserialize_with = "static_headers")]
    pub static_headers: HeaderMap,
    /// What an HTTP status means for the client.
    #[serde(deserialize_with = "transforms")]
    pub status_to_code_transforms: BTreeMap<u16, Refusal>,
}

impl BackendSettings {
    /// Finds a namespace that leaves to the backend what no endpoint answers.
    pub fn check(&self, namespaces: &Namespaces) -> Result<(), String> {
        for (name, namespace) in namespaces.iter() {
            for (question, is_asked, endpoint) in [
                (
                    "subscribe",
                    namespace.subscribe_proxy_enabled,
                    &self.subscribe,
                ),
                ("publish", namespace.publish_proxy_enabled, &self.publish),
                (
                    "sub_refresh",
                    namespace.sub_refresh_proxy_enabled,
                    &self.sub_refresh,
                ),
            ] {
                if is_asked && endpoint.is_none() {
                    return Err(format!(
                        "has no endpoint for {question}, but namespace {name} sets \
                         {question}_proxy_enabled"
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

fn static_headers<'de, D: Deserializer<'de>>(deserializer: D) -> Result<HeaderMap, D::Error> {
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Transform {
    status_code: u16,
    to_error: Option<ClientError>,
    to_disconnect: Option<Disconnect>,
}

fn transforms<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<u16, Refusal>, D::Error> {
    let transforms = Vec::<Transform>::deserialize(deserializer)?;
    let refusals = transforms.into_iter().map(|transform| {
        let refusal = match (transform.to_error, transform.to_disconnect) {
            (Some(error), None) => error.into(),
            (None, Some(disconnect)) => disconnect.into(),
            _ => {
                return Err(D::Error::custom(
                    "invalid, expected either to_error or to_disconnect",
                ));
            }
        };
        Ok((transform.status_code, refusal))
    });
    refusals.collect()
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
            endpoint = "https://user:hunter2@app.example/connect?key=hunter2"
            timeout = "500ms"
            max_requests_in_progress = 5
            http_headers = ["Cookie", "Origin"]
            emulated_headers = ["Authorization"]
            include_connection_meta = true
            binary_encoding = true

            [connect.http]
            static_headers = { X-Key = "hunter2" }
            status_to_code_transforms = [
                { status_code = 404, to_error = { code = 404, message = "not found", temporary = true } },
                { status_code = 403, to_disconnect = { code = 4903, reason = "permission denied" } },
            ]

            [rpc]
            endpoint = "http://app.example/rpc"
            "#,
        );
        let settings = settings.unwrap_or_else(|problem| panic!("{problem}"));
        assert!(settings.refresh.is_none());

        let connect = settings.connect.unwrap();
        assert_eq!(connect.timeout, Duration::from_millis(500));
        assert_eq!(connect.max_requests_in_progress.get(), 5);
        let names = ["cookie", "origin"].map(HeaderName::from_static);
        assert_eq!(connect.http_headers, HashSet::from(names));
        let names = [HeaderName::from_static("authorization")];
        assert_eq!(connect.emulated_headers, HashSet::from(names));
        assert!(connect.include_connection_meta && connect.binary_encoding);
        assert_eq!(connect.http.static_headers["x-key"], "hunter2");
        let not_found = ClientError {
            code: 404,
            message: "not found".into(),
            is_temporary: true,
        };
        let denied = Disconnect {
            code: 4903,
            reason: "permission denied".into(),
        };
        let expected = BTreeMap::from([(404, not_found.into()), (403, denied.into())]);
        assert_eq!(connect.http.status_to_code_transforms, expected);

        let rpc = settings.rpc.unwrap();
        assert_eq!(rpc.timeout, Duration::from_secs(1));
        assert!(rpc.http_headers.is_empty() && rpc.emulated_headers.is_empty());
        assert!(!rpc.include_connection_meta && !rpc.binary_encoding);
    }

    #[test]
    fn explains_what_is_wrong_without_the_value() {
        let endpoint = "[rpc]\nendpoint = \"http://a\"";
        for (toml, hint) in [
            ("[hunter2]", "line 1: expected one of"),
            ("[rpc]", "line 1: missing field `endpoint`"),
            ("[rpc]\nendpoint = \"hunter2\"", "line 2: expected a URL"),
            (
                "[rpc]\nendpoint = \"ftp://hunter2\"",
                "line 2: expected a URL",
            ),
            (
                "[rpc]\nendpoint = \"grpc://hunter2\"",
                "line 2: expected a URL",
            ),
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
                "line 3: expected a nonzero",
            ),
            (
                &format!("{endpoint}\ntimeout = \"hunter2\""),
                "line 3: expected a duration",
            ),
            (
                &format!("{endpoint}\nhttp_headers = [\"hunter 2\"]"),
                "line 3: expected headers",
            ),
            (
                &format!("{endpoint}\nhttp_headers = [\"Host\"]"),
                "line 3: expected headers",
            ),
            (
                &format!("{endpoint}\nemulated_headers = [\"Content-Length\"]"),
                "line 3: expected headers",
            ),
            (
                &format!("{endpoint}\nhttp.static_headers.X-Key = \"hunter2\\n\""),
                "line 3: expected headers",
            ),
            (
                &format!("{endpoint}\nhttp.static_headers.Upgrade = \"hunter2\""),
                "line 3: expected headers",
            ),
            (
                &format!("{endpoint}\nhttp.static_headers.X-Key = 2"),
                "line 3: expected a string",
            ),
            (
                &format!("{endpoint}\nhttp.status_to_code_transforms = [{{ status_code = 404 }}]"),
                "line 3: expected either",
            ),
            (
                &format!(
                    "{endpoint}\nhttp.status_to_code_transforms = [{{ status_code = 404, to_error = {{ code = 404 }}, to_disconnect = {{ code = 4404 }} }}]"
                ),
                "line 3: expected either",
            ),
            (
                &format!(
                    "{endpoint}\nhttp.status_to_code_transforms = [{{ status_code = 404, to_disconnect = {{ code = 404 }} }}]"
                ),
                "line 3: expected one from 3000 to 4999",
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
        let everything = "[subscribe]\nendpoint = \"http://a\"\n[publish]\nendpoint = \"http://a\"\n[sub_refresh]\nendpoint = \"http://a\"";
        let everything = read(everything).ok().unwrap();
        let nothing = BackendSettings::default();
        for question in ["subscribe", "publish", "sub_refresh"] {
            let namespaces = namespaces(&format!("[a]\n[chat]\n{question}_proxy_enabled = true"));
            let problem = nothing.check(&namespaces).unwrap_err();
            let expected = format!(
                "has no endpoint for {question}, but namespace chat sets {question}_proxy_enabled"
            );
            assert_eq!(problem, expected);
            assert_eq!(everything.check(&namespaces), Ok(()));
        }
        assert_eq!(nothing.check(&namespaces("[default]")), Ok(()));
    }
}
