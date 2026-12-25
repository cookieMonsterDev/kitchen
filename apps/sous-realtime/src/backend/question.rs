use base64::{Engine, prelude::BASE64_STANDARD};
use serde::Serialize;
use serde_json::value::RawValue;

use super::Caller;
use crate::{codes::ClientError, config::EndpointSettings, protocol::Encoding};

/// What the backend is asked, with the fields of Centrifugo's proxy requests. Those that are empty
/// or `None` are left out.
#[derive(Default, Serialize)]
pub struct Question<'a> {
    pub client: String,
    pub transport: &'a str,
    pub protocol: &'a str,
    pub encoding: &'a str,
    /// `None` while the backend has not said who it is.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user: Option<&'a str>,
    #[serde(skip_serializing_if = "str::is_empty")]
    pub channel: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    pub method: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    pub name: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    pub version: &'a str,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub channels: Vec<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<&'a RawValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub b64data: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub meta: Option<&'a RawValue>,
}

impl<'a> Question<'a> {
    /// Fails when the payload is not JSON and the endpoint takes nothing else.
    pub fn new(
        caller: &'a Caller<'a>,
        payload: &'a [u8],
        settings: &EndpointSettings,
    ) -> Result<Self, ClientError> {
        let is_binary = settings.binary_encoding;
        Ok(Self {
            client: caller.client.to_string(),
            transport: caller.transport,
            protocol: match caller.encoding {
                Encoding::Json => "json",
                Encoding::Protobuf => "protobuf",
            },
            encoding: if is_binary { "binary" } else { "json" },
            user: Some(caller.user),
            data: if is_binary { None } else { json(payload)? },
            b64data: (is_binary && !payload.is_empty()).then(|| BASE64_STANDARD.encode(payload)),
            meta: if settings.include_connection_meta {
                json(&caller.meta)?
            } else {
                None
            },
            ..Self::default()
        })
    }
}

/// Checks that a payload is JSON, so that a client cannot add fields to the question with it.
fn json(payload: &[u8]) -> Result<Option<&RawValue>, ClientError> {
    if payload.is_empty() {
        return Ok(None);
    }
    serde_json::from_slice(payload).map_err(|_| ClientError::BAD_REQUEST)
}
