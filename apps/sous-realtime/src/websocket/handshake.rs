use axum::http::{
    HeaderMap, HeaderName, HeaderValue, Method, Request, Response, StatusCode, Version,
    header::{
        CONNECTION, SEC_WEBSOCKET_ACCEPT, SEC_WEBSOCKET_KEY, SEC_WEBSOCKET_PROTOCOL,
        SEC_WEBSOCKET_VERSION, UPGRADE,
    },
};
use base64::{Engine, prelude::BASE64_STANDARD};
use sha1::{Digest, Sha1};

use crate::protocol::Encoding;

/// What a server appends to the key of a client before it hashes it.
const KEY_SUFFIX: &[u8] = b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const KEY_LEN: usize = 16;

const PROTOBUF_SUBPROTOCOL: &str = "centrifuge-protobuf";

/// Checks the request of a client. The answer agrees to the change of the protocol, or explains
/// why not and comes without an encoding.
///
/// The encoding is Protobuf when the client offers the subprotocol `centrifuge-protobuf`, and
/// otherwise JSON. The answer names the subprotocol that was chosen, if any.
pub fn shake_hands<B, C: Default>(request: &Request<B>) -> (Response<C>, Option<Encoding>) {
    let headers = request.headers();
    let has_token = |name, token: &str| {
        values(headers, name).any(|value| value.eq_ignore_ascii_case(token.as_bytes()))
    };
    let mut response = Response::<C>::default();
    let is_upgrade = request.method() == Method::GET
        && request.version() == Version::HTTP_11
        && has_token(UPGRADE, "websocket")
        && has_token(CONNECTION, "Upgrade");
    if !is_upgrade {
        *response.status_mut() = StatusCode::BAD_REQUEST;
        return (response, None);
    }
    // Another version may have other rules for the key, so this comes first.
    if only_value(headers, SEC_WEBSOCKET_VERSION) != Some(b"13") {
        *response.status_mut() = StatusCode::UPGRADE_REQUIRED;
        let version = HeaderValue::from_static("13");
        response
            .headers_mut()
            .insert(SEC_WEBSOCKET_VERSION, version);
        return (response, None);
    }
    let Some(key) = only_value(headers, SEC_WEBSOCKET_KEY).filter(|key| is_key(key)) else {
        *response.status_mut() = StatusCode::BAD_REQUEST;
        return (response, None);
    };
    // Unlike the tokens above, the names of subprotocols are case-sensitive.
    let offers_protobuf = values(headers, SEC_WEBSOCKET_PROTOCOL)
        .any(|subprotocol| subprotocol == PROTOBUF_SUBPROTOCOL.as_bytes());

    *response.status_mut() = StatusCode::SWITCHING_PROTOCOLS;
    let headers = response.headers_mut();
    headers.insert(UPGRADE, HeaderValue::from_static("websocket"));
    headers.insert(CONNECTION, HeaderValue::from_static("Upgrade"));
    headers.insert(SEC_WEBSOCKET_ACCEPT, accept_key(key));
    if !offers_protobuf {
        return (response, Some(Encoding::Json));
    }
    let subprotocol = HeaderValue::from_static(PROTOBUF_SUBPROTOCOL);
    headers.insert(SEC_WEBSOCKET_PROTOCOL, subprotocol);
    (response, Some(Encoding::Protobuf))
}

fn is_key(key: &[u8]) -> bool {
    BASE64_STANDARD
        .decode(key)
        .is_ok_and(|key| key.len() == KEY_LEN)
}

fn accept_key(key: &[u8]) -> HeaderValue {
    let hash = Sha1::new()
        .chain_update(key)
        .chain_update(KEY_SUFFIX)
        .finalize();
    let accept_key = BASE64_STANDARD.encode(hash);
    HeaderValue::from_str(&accept_key).expect("Base64 is valid in a header")
}

/// The items of a comma-separated list, which several headers may share.
fn values(headers: &HeaderMap, name: HeaderName) -> impl Iterator<Item = &[u8]> {
    headers
        .get_all(name)
        .iter()
        .flat_map(|value| value.as_bytes().split(|byte| *byte == b','))
        .map(<[u8]>::trim_ascii)
}

/// The value of a header that must not repeat.
fn only_value(headers: &HeaderMap, name: HeaderName) -> Option<&[u8]> {
    let mut values = values(headers, name);
    let value = values.next()?;
    values.next().is_none().then_some(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEADERS: [(&str, &str); 4] = [
        ("upgrade", "websocket"),
        ("connection", "Upgrade"),
        ("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ=="),
        ("sec-websocket-version", "13"),
    ];

    /// The answer to a valid handshake in which `values` replace those of the header `name`.
    fn answer_to(name: &str, values: &[&str]) -> (Response<()>, Option<Encoding>) {
        let kept = HEADERS.iter().filter(|(kept, _)| *kept != name).copied();
        let changed = values.iter().map(|value| (name, *value));
        let mut request = Request::builder();
        for (name, value) in kept.chain(changed) {
            request = request.header(name, value);
        }
        shake_hands(&request.body(()).unwrap())
    }

    fn status_with(name: &str, values: &[&str]) -> u16 {
        let (response, encoding) = answer_to(name, values);
        assert_eq!(encoding.is_some(), response.status() == 101);
        response.status().as_u16()
    }

    /// RFC 6455, section 1.3.
    #[test]
    fn accepts_the_example_of_the_standard() {
        let (response, encoding) = answer_to("host", &["server.example.com"]);
        assert_eq!(encoding, Some(Encoding::Json));
        assert_eq!(response.status(), 101);
        let headers = [
            ("upgrade", "websocket"),
            ("connection", "Upgrade"),
            ("sec-websocket-accept", "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="),
        ];
        assert_eq!(response.headers().len(), headers.len());
        for (name, value) in headers {
            assert_eq!(response.headers()[name], value);
        }
    }

    #[test]
    fn chooses_only_a_known_subprotocol() {
        let chosen = |offers: &[&str]| {
            let (response, encoding) = answer_to("sec-websocket-protocol", offers);
            let chosen = response.headers().get("sec-websocket-protocol").cloned();
            (encoding.unwrap(), chosen)
        };
        let protobuf = HeaderValue::from_static("centrifuge-protobuf");
        for offers in [
            &["centrifuge-protobuf"][..],
            &["chat,\tcentrifuge-protobuf , superchat"],
            &["chat", "centrifuge-protobuf"],
        ] {
            let expected = (Encoding::Protobuf, Some(protobuf.clone()));
            assert_eq!(chosen(offers), expected, "{offers:?}");
        }
        for offer in [
            "chat, superchat",
            "Centrifuge-Protobuf",
            "centrifuge-protobuf2",
            "",
        ] {
            assert_eq!(chosen(&[offer]), (Encoding::Json, None), "{offer}");
        }
    }

    #[test]
    fn accepts_lists_and_any_case() {
        for (name, values) in [
            ("upgrade", &["WebSocket"][..]),
            ("upgrade", &["h2c, websocket"]),
            ("connection", &["keep-alive, upgrade"]),
            ("connection", &["keep-alive", "Upgrade"]),
        ] {
            assert_eq!(status_with(name, values), 101, "{name}: {values:?}");
        }
    }

    #[test]
    fn refuses_other_requests() {
        let key = "dGhlIHNhbXBsZSBub25jZQ==";
        for (name, values) in [
            ("upgrade", &[][..]),
            ("upgrade", &["h2c"]),
            ("upgrade", &["websocket2"]),
            ("connection", &[]),
            ("connection", &["keep-alive"]),
            ("connection", &["not-upgrade"]),
            ("sec-websocket-key", &[]),
            ("sec-websocket-key", &[""]),
            // Not base64, 15 bytes, 17 bytes, and without the padding.
            ("sec-websocket-key", &["dGhlIHNhbXBsZSBub25j!Q=="]),
            ("sec-websocket-key", &["dGhlIHNhbXBsZSBub25j"]),
            ("sec-websocket-key", &["dGhlIHNhbXBsZSBub25jZTE="]),
            ("sec-websocket-key", &["dGhlIHNhbXBsZSBub25jZQ"]),
            ("sec-websocket-key", &[key, key]),
        ] {
            assert_eq!(status_with(name, values), 400, "{name}: {values:?}");
        }

        for (method, version) in [
            (Method::POST, Version::HTTP_11),
            (Method::HEAD, Version::HTTP_11),
            (Method::GET, Version::HTTP_10),
        ] {
            let mut request = Request::builder().method(method).version(version);
            for (name, value) in HEADERS {
                request = request.header(name, value);
            }
            let (response, encoding) = shake_hands::<_, ()>(&request.body(()).unwrap());
            assert_eq!((response.status().as_u16(), encoding), (400, None));
        }
    }

    #[test]
    fn names_the_version_that_it_supports() {
        for values in [&[][..], &["8"], &["013"], &["13, 8"], &["13", "13"]] {
            let (response, encoding) = answer_to("sec-websocket-version", values);
            assert_eq!(
                (response.status().as_u16(), encoding),
                (426, None),
                "{values:?}"
            );
            assert_eq!(response.headers()["sec-websocket-version"], "13");
        }
    }
}
