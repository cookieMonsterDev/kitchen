//! Events in which a provider says that it stored files. The provider pages in sous-docs describe
//! the setup of each sender.
//!
//! An event is only a signal: it leads to a check, and nothing in it is believed. Forged,
//! repeated, late and reordered events therefore prove nothing.

mod message;
#[cfg(test)]
mod tests;

use std::{collections::BTreeSet, sync::Arc, time::Duration};

use axum::{
    Json,
    extract::{State, rejection::BytesRejection},
};
use bytes::Bytes;
use serde_json::{Value, json};
use tracing::{info, warn};
use url::Url;

use super::{Api, error::ApiError, id::Id};
use crate::http_client;
use message::{Message, possible_keys};

/// Room for hundreds of events. While JSON is read, it can take a hundred times as much memory.
pub const MAX_BODY_BYTES: usize = 256 * 1024;

const MAX_FILES: usize = 1000;

/// SNS waits 15 seconds for the answer.
const CONFIRMATION_TIMEOUT: Duration = Duration::from_secs(10);

pub async fn receive(
    State(api): State<Arc<Api>>,
    Id(alias): Id,
    body: Result<Bytes, BytesRejection>,
) -> Result<Json<Value>, ApiError> {
    // The other reason is a client that has gone away, who gets no answer.
    let body = body.map_err(|_| ApiError::body_too_large("the body exceeds 256 KiB"))?;
    let message = message::read(&body).ok_or_else(ApiError::unknown_event)?;
    match message {
        Message::Stored(files) if files.len() > MAX_FILES => {
            Err(ApiError::body_too_large("the body names over 1000 files"))
        }
        Message::Stored(files) => {
            let keys: BTreeSet<_> = files.iter().flat_map(|file| possible_keys(file)).collect();
            let keys = keys.into_iter().collect();
            api.store.request_checks(&alias, keys).await?;
            Ok(Json(json!({})))
        }
        Message::Validation(code) => Ok(Json(json!({ "validationResponse": code }))),
        Message::Subscription(url) => {
            confirm(&api.client, url).await?;
            info!(bucket = alias, "confirmed a subscription of SNS");
            Ok(Json(json!({})))
        }
    }
}

/// Opens the URL that starts a subscription.
async fn confirm(client: &reqwest::Client, url: Url) -> Result<(), ApiError> {
    let request = client.get(url).timeout(CONFIRMATION_TIMEOUT);
    let reason = match request.send().await {
        Ok(response) if response.status().is_success() => return Ok(()),
        Ok(response) => format!("status {}", response.status().as_u16()),
        Err(error) => http_client::describe(error),
    };
    warn!(reason, "cannot confirm a subscription of SNS");
    Err(ApiError::unavailable("cannot confirm the subscription"))
}
