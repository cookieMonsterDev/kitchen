//! Reads the JSON bodies of requests.
//!
//! No error quotes a body, because it has the content of messages and the addresses of devices.

use std::{borrow::Cow, fmt, marker::PhantomData, ops::Deref, sync::Arc};

use axum::{
    body::{Body, HttpBody},
    extract::{FromRequest, Request},
    http::{HeaderMap, header},
};
use bytes::{Bytes, BytesMut};
use http_body_util::BodyExt;
use kitchen_config::safe_hint;
use serde::{
    Deserialize, Deserializer,
    de::{IgnoredAny, MapAccess, SeqAccess, Visitor},
};

use super::{error::ApiError, room::Permit};

/// The memory that the admission took for the body of a request, before anything was read.
#[derive(Clone)]
pub struct BodyMemory(pub Arc<Permit>);

/// A request whose body is still with the client, so that refusing it costs nothing.
pub struct UnreadRequest {
    pub headers: HeaderMap,
    body: Body,
    memory: BodyMemory,
}

impl<S: Send + Sync> FromRequest<S> for UnreadRequest {
    type Rejection = ApiError;

    async fn from_request(request: Request, _: &S) -> Result<Self, ApiError> {
        let (mut parts, body) = request.into_parts();
        let memory = parts.extensions.remove();
        Ok(Self {
            headers: parts.headers,
            body,
            memory: memory.expect("the admission takes memory for each request"),
        })
    }
}

impl UnreadRequest {
    /// Call this only when the caller may do what the request asks for.
    pub async fn read(mut self, max_bytes: usize) -> Result<ReadBody, ApiError> {
        if !is_json(&self.headers) {
            return Err(ApiError::unsupported_media_type());
        }
        let too_large = || ApiError::body_too_large(max_bytes);
        let known_size = self.body.size_hint().exact();
        if known_size.is_some_and(|size| size > max_bytes as u64) {
            return Err(too_large());
        }
        let mut size = 0;
        // Most bodies come in one piece, which needs no copy.
        let mut first = Bytes::new();
        let mut joined = BytesMut::new();
        while let Some(frame) = self.body.frame().await {
            let frame = frame.map_err(|_| ApiError::malformed_json("the body ended early"))?;
            let Ok(piece) = frame.into_data() else {
                continue;
            };
            size += piece.len();
            if size > max_bytes {
                return Err(too_large());
            }
            if known_size.is_none() && !self.memory.0.grow(piece.len(), false) {
                return Err(ApiError::out_of_memory());
            }
            if size == piece.len() {
                first = piece;
                continue;
            }
            if joined.is_empty() {
                joined.reserve(known_size.map_or(size, |size| size as usize));
                joined.extend_from_slice(&first);
            }
            joined.extend_from_slice(&piece);
        }
        Ok(ReadBody {
            bytes: if joined.is_empty() {
                first
            } else {
                joined.freeze()
            },
            _memory: self.memory,
        })
    }
}

fn is_json(headers: &HeaderMap) -> bool {
    let content_type = headers.get(header::CONTENT_TYPE);
    let content_type = content_type.and_then(|value| value.to_str().ok());
    content_type.is_some_and(|value| {
        let kind = value.split(';').next().unwrap_or_default();
        kind.trim().eq_ignore_ascii_case("application/json")
    })
}

/// The bytes of a body. Drop it as soon as it is parsed, because its memory is counted until then.
pub struct ReadBody {
    bytes: Bytes,
    _memory: BodyMemory,
}

impl Deref for ReadBody {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.bytes
    }
}

impl ReadBody {
    pub fn parse<'a, T: Deserialize<'a>>(&'a self) -> Result<T, ApiError> {
        let text = str::from_utf8(&self.bytes);
        let text = text.map_err(|_| ApiError::malformed_json("the body is not UTF-8"))?;
        serde_json::from_str(text).map_err(|error| {
            let position = format!("line {} column {}", error.line(), error.column());
            if error.is_data() {
                ApiError::invalid_request(format!("{position}: {}", hint(&error)))
            } else {
                // These errors have fixed texts.
                ApiError::malformed_json(error.to_string())
            }
        })
    }
}

#[cfg(test)]
impl ReadBody {
    pub fn for_tests(text: String) -> Self {
        let memory = super::room::Room::for_bodies().take(0, true);
        Self {
            bytes: text.into(),
            _memory: BodyMemory(Arc::new(memory.unwrap())),
        }
    }
}

/// What a value should have been, without the value.
pub fn hint(error: &serde_json::Error) -> Cow<'static, str> {
    let text = error.to_string();
    let position = format!(" at line {} column {}", error.line(), error.column());
    let problem = text.strip_suffix(&position).unwrap_or(&text);
    if problem.starts_with("duplicate field ") {
        return problem.to_owned().into();
    }
    safe_hint(problem, "an object").map_or("this value is not allowed here".into(), Cow::Owned)
}

/// Text of a body, which is copied only when it has escapes.
#[derive(Deserialize)]
#[serde(transparent)]
pub struct Text<'a>(#[serde(borrow)] Cow<'a, str>);

impl Text<'_> {
    pub fn into_owned(self) -> Text<'static> {
        Text(Cow::Owned(self.0.into_owned()))
    }
}

impl Deref for Text<'_> {
    type Target = str;

    fn deref(&self) -> &str {
        &self.0
    }
}

impl From<Text<'_>> for Box<str> {
    fn from(text: Text<'_>) -> Self {
        text.0.into()
    }
}

/// Text that the database can store. PostgreSQL refuses U+0000, and with it the whole batch.
pub fn check_text(field: &str, text: &str) -> Result<(), ApiError> {
    if text.as_bytes().contains(&0) {
        return Err(ApiError::invalid_request(format!(
            "{field} must not have U+0000"
        )));
    }
    Ok(())
}

/// Names of users and devices, and other short text.
pub fn check_name(field: &str, name: &str, max_bytes: usize) -> Result<(), ApiError> {
    if name.is_empty() || name.len() > max_bytes {
        return Err(ApiError::invalid_request(format!(
            "{field} must have 1 to {max_bytes} bytes"
        )));
    }
    check_text(field, name)
}

/// A list of a body. Of one that is longer than `MAX`, only the first `MAX + 1` elements are kept, so
/// that a small body cannot fill the memory.
pub struct List<T, const MAX: usize>(pub Vec<T>);

/// The same for the entries of an object, in their order. A name can be there twice.
pub struct Entries<'a, T, const MAX: usize>(pub Vec<(Text<'a>, T)>);

impl<T, const MAX: usize> List<T, MAX> {
    pub fn is_too_long(&self) -> bool {
        self.0.len() > MAX
    }
}

impl<'de, T: Deserialize<'de>, const MAX: usize> Deserialize<'de> for List<T, MAX> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ListVisitor<T, const MAX: usize>(PhantomData<T>);

        impl<'de, T: Deserialize<'de>, const MAX: usize> Visitor<'de> for ListVisitor<T, MAX> {
            type Value = List<T, MAX>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a list")
            }

            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut elements: A,
            ) -> Result<Self::Value, A::Error> {
                let mut list = Vec::new();
                while list.len() <= MAX {
                    let Some(element) = elements.next_element()? else {
                        return Ok(List(list));
                    };
                    list.push(element);
                }
                while elements.next_element::<IgnoredAny>()?.is_some() {}
                Ok(List(list))
            }
        }

        deserializer.deserialize_seq(ListVisitor(PhantomData))
    }
}

impl<'de: 'a, 'a, T: Deserialize<'de>, const MAX: usize> Deserialize<'de> for Entries<'a, T, MAX> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct EntriesVisitor<T, const MAX: usize>(PhantomData<T>);

        impl<'de, T: Deserialize<'de>, const MAX: usize> Visitor<'de> for EntriesVisitor<T, MAX> {
            type Value = Entries<'de, T, MAX>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a map")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut entries = Vec::new();
                while entries.len() <= MAX {
                    let Some(entry) = map.next_entry()? else {
                        return Ok(Entries(entries));
                    };
                    entries.push(entry);
                }
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(Entries(entries))
            }
        }

        deserializer.deserialize_map(EntriesVisitor(PhantomData))
    }
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;
    use futures_util::stream;
    use kitchen_telemetry::testing::Logs;
    use serde_json::json;

    use super::*;
    use crate::api::testing::{TestApi, json_request};

    const PATH: &str = "/v1/apps/shop/messages";
    const DEVICE: &str = "/v1/apps/shop/users/ann/devices/phone";

    #[tokio::test]
    async fn needs_the_content_type_of_json() {
        let api = TestApi::new().await;
        for (content_type, is_json) in [
            (Some("application/json"), true),
            (Some("Application/JSON; charset=utf-8"), true),
            (Some("text/plain"), false),
            (Some("application/json-patch"), false),
            (None, false),
        ] {
            let body = json!({ "to": { "user": "ann" }, "title": "Hello" });
            let mut request = json_request("POST", PATH, body);
            let headers = request.headers_mut();
            headers.remove(header::CONTENT_TYPE);
            if let Some(content_type) = content_type {
                headers.insert(header::CONTENT_TYPE, content_type.parse().unwrap());
            }
            let answer = api.send(request).await;
            let expected = if is_json {
                ""
            } else {
                "unsupported_media_type"
            };
            assert_eq!(answer.code(), expected, "{content_type:?}");
        }
    }

    #[tokio::test]
    async fn a_body_has_a_limit() {
        const LIMIT: usize = 128 * 1024;
        let api = TestApi::new().await;
        for (size, status) in [
            (LIMIT, StatusCode::BAD_REQUEST),
            (LIMIT + 1, StatusCode::PAYLOAD_TOO_LARGE),
        ] {
            let text = "x".repeat(size);
            let answer = api.send_json("PUT", DEVICE, &text).await;
            assert_eq!(answer.status, status);
            // The same without a `Content-Length`, and in pieces.
            let pieces = text.as_bytes().chunks(1000).map(Bytes::copy_from_slice);
            let pieces = pieces.map(Ok::<_, std::io::Error>).collect::<Vec<_>>();
            let mut request = json_request("PUT", DEVICE, "");
            *request.body_mut() = Body::from_stream(stream::iter(pieces));
            assert_eq!(api.send(request).await.status, status);
        }
        let answer = api.send_json("PUT", DEVICE, "x".repeat(LIMIT + 1)).await;
        assert_eq!(answer.code(), "body_too_large");
        assert_eq!(
            answer.message(),
            "this request can have at most 131072 bytes"
        );
    }

    #[tokio::test]
    async fn joins_the_pieces_of_a_body() {
        let api = TestApi::new().await;
        let text = json!({
            "platform": "android",
            "address": { "fcm": { "token": "a" } },
            "attributes": { "city": "Zürich" },
        });
        let text = text.to_string();
        let pieces = text.as_bytes().chunks(3).map(Bytes::copy_from_slice);
        let pieces: Vec<_> = pieces.map(Ok::<_, std::io::Error>).collect();
        let mut request = json_request("PUT", DEVICE, "");
        *request.body_mut() = Body::from_stream(stream::iter(pieces));
        let answer = api.send(request).await;
        assert_eq!(answer.status, StatusCode::CREATED, "{}", answer.body);
        let device = api.call("GET", DEVICE).await.body;
        assert_eq!(device["attributes"], json!({ "city": "Zürich" }));
    }

    #[tokio::test]
    async fn a_body_that_is_no_json_is_not_shown() {
        let api = TestApi::new().await;
        let (logs, _guards) = Logs::collect();
        for (body, message) in [
            ("", "EOF while parsing a value at line 1 column 0"),
            ("hunter2", "expected value at line 1 column 1"),
            (
                r#"{"title": "hunter2""#,
                "EOF while parsing an object at line 1 column 19",
            ),
            (
                r#"{"to": 1} hunter2"#,
                "trailing characters at line 1 column 11",
            ),
        ] {
            let answer = api.send_json("POST", PATH, body).await;
            assert_eq!(answer.status, StatusCode::BAD_REQUEST);
            assert_eq!(answer.code(), "malformed_json");
            assert_eq!(answer.message(), message);
        }
        let mut request = json_request("POST", PATH, "");
        *request.body_mut() = Body::from(b"\"\xff\"".to_vec());
        let answer = api.send(request).await;
        assert_eq!(answer.message(), "the body is not UTF-8");

        let broken = stream::iter([Err::<Bytes, _>(std::io::Error::other("hunter2"))]);
        let mut request = json_request("POST", PATH, "");
        *request.body_mut() = Body::from_stream(broken);
        let answer = api.send(request).await;
        assert_eq!(answer.message(), "the body ended early");
        assert!(logs.lines().is_empty());
    }

    #[test]
    fn a_long_list_is_not_kept() {
        let List(list): List<u32, 2> = serde_json::from_str("[1, 2, 3, 4, 5]").unwrap();
        assert_eq!(list, [1, 2, 3]);
        let entries: Entries<u32, 2> = serde_json::from_str(r#"{"a": 1, "a": 2}"#).unwrap();
        let entries = entries.0.iter().map(|(name, value)| (&**name, *value));
        assert_eq!(entries.collect::<Vec<_>>(), [("a", 1), ("a", 2)]);
        let list = serde_json::from_str::<List<u32, 2>>("[1, 2, 3, 4").map(|list| list.0);
        assert!(list.is_err());
    }
}
