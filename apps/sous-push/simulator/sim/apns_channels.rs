//! Simulated Apple APNs Broadcast Channel management service (Phase 3C).
//!
//! Implements Apple's channel management API per `NOTES/research/apns.md` §6.5 & §7.6:
//! - `POST /1/apps/<bundle>/channels` -> `201` with `apns-channel-id`
//! - `GET /1/apps/<bundle>/channels` (with `apns-channel-id`) -> `200`
//! - `DELETE /1/apps/<bundle>/channels` (with `apns-channel-id`) -> `204`
//! - `GET /1/apps/<bundle>/all-channels` -> `200` `{"channels": [...]}`

use std::{
    collections::HashMap,
    sync::{PoisonError, RwLock},
};

use base64::{Engine, prelude::BASE64_STANDARD};
use http::{HeaderMap, Method};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{
    Checked, Shared,
    apns::{self, is_canonical_uuid},
    behaviour::Answer,
    connection::Arrived,
    credentials::TOPICS,
};

const MAX_CHANNELS_PER_APP: usize = 10_000;

/// Stored metadata for one broadcast channel in the simulator.
#[derive(Clone, Debug)]
pub(super) struct StoredChannel {
    pub bundle_id: String,
    pub environment: &'static str,
    pub stores: u8,
}

#[derive(Default)]
pub(super) struct Channels {
    by_id: RwLock<HashMap<String, StoredChannel>>,
}

impl Channels {
    pub(super) fn get(&self, channel_id: &str) -> Option<StoredChannel> {
        let guard = self.by_id.read().unwrap_or_else(PoisonError::into_inner);
        guard.get(channel_id).cloned()
    }

    fn count_for(&self, bundle_id: &str, environment: &str) -> usize {
        let guard = self.by_id.read().unwrap_or_else(PoisonError::into_inner);
        guard
            .values()
            .filter(|ch| ch.bundle_id == bundle_id && ch.environment == environment)
            .count()
    }

    fn create(&self, bundle_id: String, environment: &'static str, stores: u8) -> String {
        let mut raw = [0u8; 16];
        fastrand::fill(&mut raw);
        let id = BASE64_STANDARD.encode(raw);
        let mut guard = self.by_id.write().unwrap_or_else(PoisonError::into_inner);
        guard.insert(
            id.clone(),
            StoredChannel {
                bundle_id,
                environment,
                stores,
            },
        );
        id
    }

    fn delete(&self, channel_id: &str) -> bool {
        let mut guard = self.by_id.write().unwrap_or_else(PoisonError::into_inner);
        guard.remove(channel_id).is_some()
    }

    fn list(&self, bundle_id: &str, environment: &str) -> Vec<String> {
        let guard = self.by_id.read().unwrap_or_else(PoisonError::into_inner);
        let mut ids: Vec<String> = guard
            .iter()
            .filter(|(_, ch)| ch.bundle_id == bundle_id && ch.environment == environment)
            .map(|(id, _)| id.clone())
            .collect();
        ids.sort();
        ids
    }
}

struct Refused(u16, &'static str);

fn request_id(headers: &HeaderMap) -> Result<String, Refused> {
    match headers.get("apns-request-id") {
        Some(value) => {
            let id = value.to_str().unwrap_or_default();
            if !is_canonical_uuid(id) {
                return Err(Refused(400, "BadMessageId"));
            }
            Ok(id.to_owned())
        }
        None => Ok(Uuid::now_v7().to_string()),
    }
}

enum Action<'a> {
    Channels(&'a str),
    AllChannels(&'a str),
}

fn parse_path(path: &str) -> Result<Action<'_>, Refused> {
    let rest = path
        .strip_prefix("/1/apps/")
        .ok_or(Refused(404, "BadPath"))?;
    if let Some(bundle) = rest.strip_suffix("/channels")
        && !bundle.is_empty()
        && !bundle.contains('/')
    {
        return Ok(Action::Channels(bundle));
    }
    if let Some(bundle) = rest.strip_suffix("/all-channels")
        && !bundle.is_empty()
        && !bundle.contains('/')
    {
        return Ok(Action::AllChannels(bundle));
    }
    Err(Refused(404, "BadPath"))
}

fn channel_id_header(headers: &HeaderMap) -> Result<&str, Refused> {
    let mut all = headers.get_all("apns-channel-id").iter();
    let value = all.next().ok_or(Refused(400, "MissingChannelId"))?;
    if all.next().is_some() {
        return Err(Refused(400, "DuplicateHeaders"));
    }
    let text = value.to_str().unwrap_or_default();
    if text.is_empty() {
        return Err(Refused(400, "BadChannelId"));
    }
    Ok(text)
}

/// Checks a channel management request to APNs.
pub(super) fn check(shared: &Shared, request: &Arrived) -> Checked {
    let mut checked = Checked::default();
    let result = validate(shared, request, &mut checked);
    if let Err(Refused(status, reason)) = result {
        checked.notes.push(format!("answered {status} {reason}"));
        let req_id = request
            .headers
            .get("apns-request-id")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
            .unwrap_or_else(|| Uuid::now_v7().to_string());
        checked.refused = Some(apns::refused(status, reason).header("apns-request-id", req_id));
    }
    checked
}

fn validate(shared: &Shared, request: &Arrived, checked: &mut Checked) -> Result<(), Refused> {
    let env = apns::authorize_channel_request(shared, &request.headers)
        .map_err(|(status, reason)| Refused(status, reason))?;
    let _ = request_id(&request.headers)?;
    let action = parse_path(&request.path)?;
    match (action, &request.method) {
        (Action::Channels(bundle), &Method::POST) => {
            if !TOPICS.contains(&bundle) {
                return Err(Refused(400, "TopicDisallowed"));
            }
            let body: Value = serde_json::from_slice(&request.body)
                .map_err(|_| Refused(400, "BadRequestPayload"))?;
            let Some(obj) = body.as_object() else {
                return Err(Refused(400, "BadRequestPayload"));
            };
            let policy = obj
                .get("message-storage-policy")
                .and_then(Value::as_u64)
                .filter(|&p| p <= 1)
                .ok_or(Refused(400, "BadRequestPayload"))?;
            if obj.get("push-type").and_then(Value::as_str) != Some("LiveActivity") {
                return Err(Refused(400, "BadRequestPayload"));
            }
            let _ = policy;
            if shared.apns_channels.count_for(bundle, env) >= MAX_CHANNELS_PER_APP {
                return Err(Refused(400, "CannotCreateChannelConfig"));
            }
            checked.device = bundle.to_owned();
            checked.content = body;
            Ok(())
        }
        (Action::Channels(bundle), &Method::GET | &Method::DELETE) => {
            if !TOPICS.contains(&bundle) {
                return Err(Refused(400, "TopicDisallowed"));
            }
            let channel_id = channel_id_header(&request.headers)?;
            let Some(channel) = shared.apns_channels.get(channel_id) else {
                return Err(Refused(400, "ChannelNotRegistered"));
            };
            if channel.bundle_id != bundle {
                return Err(Refused(403, "TopicMismatch"));
            }
            checked.device = channel_id.to_owned();
            Ok(())
        }
        (Action::AllChannels(bundle), &Method::GET) => {
            if !TOPICS.contains(&bundle) {
                return Err(Refused(400, "TopicDisallowed"));
            }
            checked.device = bundle.to_owned();
            Ok(())
        }
        _ => Err(Refused(405, "MethodNotAllowed")),
    }
}

/// Executes a validated channel management request and builds the APNs response.
pub(super) fn respond(shared: &Shared, request: &Arrived) -> Answer {
    let env = apns::authorize_channel_request(shared, &request.headers).unwrap_or("production");
    let req_id = request_id(&request.headers).unwrap_or_else(|_| Uuid::now_v7().to_string());
    let Ok(action) = parse_path(&request.path) else {
        return apns::refused(404, "BadPath").header("apns-request-id", req_id);
    };
    match (action, &request.method) {
        (Action::Channels(bundle), &Method::POST) => {
            let body: Value = serde_json::from_slice(&request.body).unwrap_or_default();
            let stores = body["message-storage-policy"].as_u64().unwrap_or(0) as u8;
            let channel_id = shared.apns_channels.create(bundle.to_owned(), env, stores);
            Answer::new(201)
                .header("apns-channel-id", channel_id)
                .header("apns-request-id", req_id)
        }
        (Action::Channels(_), &Method::GET) => {
            let channel_id = channel_id_header(&request.headers).unwrap_or_default();
            let Some(channel) = shared.apns_channels.get(channel_id) else {
                return apns::refused(400, "ChannelNotRegistered")
                    .header("apns-request-id", req_id);
            };
            Answer::new(200)
                .header("apns-request-id", req_id)
                .json(&json!({
                    "message-storage-policy": channel.stores,
                    "push-type": "LiveActivity",
                }))
        }
        (Action::Channels(_), &Method::DELETE) => {
            let channel_id = channel_id_header(&request.headers).unwrap_or_default();
            let _ = shared.apns_channels.delete(channel_id);
            Answer::new(204).header("apns-request-id", req_id)
        }
        (Action::AllChannels(bundle), &Method::GET) => {
            let channels = shared.apns_channels.list(bundle, env);
            Answer::new(200)
                .header("apns-request-id", req_id)
                .json(&json!({ "channels": channels }))
        }
        _ => apns::refused(405, "MethodNotAllowed").header("apns-request-id", req_id),
    }
}
