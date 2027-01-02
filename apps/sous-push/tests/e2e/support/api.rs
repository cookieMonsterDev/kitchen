use std::{fmt::Display, time::Duration};

use jiff::SignedDuration;
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use reqwest::{Method, header::HeaderMap};
use serde_json::Value;

use super::{PATIENCE, list, text, time, within};

/// A client of the API with one key, for the app `shop`.
#[derive(Clone)]
pub struct Api {
    http: reqwest::Client,
    url: String,
    secret: String,
}

#[derive(Debug)]
pub struct Answer {
    pub status: u16,
    pub headers: HeaderMap,
    /// `null` when there is none.
    pub body: Value,
}

impl Answer {
    #[track_caller]
    pub fn expect(self, status: u16) -> Value {
        assert_eq!(self.status, status, "{}", self.body);
        self.body
    }

    /// Expects an error with this code, and returns its message.
    #[track_caller]
    pub fn refused(self, status: u16, code: &str) -> String {
        assert_eq!(self.status, status, "{}", self.body);
        let error = &self.body["error"];
        assert_eq!(error["code"], code, "{}", self.body);
        text(&error["message"]).to_owned()
    }

    #[track_caller]
    pub fn header(&self, name: &str) -> &str {
        let value = self.headers.get(name);
        let value = value.unwrap_or_else(|| panic!("no header {name}"));
        value.to_str().unwrap()
    }
}

impl Api {
    pub fn new(url: &str, secret: &str) -> Self {
        Self {
            http: reqwest::Client::new(),
            url: url.to_owned(),
            secret: secret.to_owned(),
        }
    }

    pub fn base_url(&self) -> &str {
        &self.url
    }

    pub fn with_token(&self, token: &str) -> Self {
        Self::new(&self.url, token)
    }

    pub async fn call(
        &self,
        method: Method,
        path: &str,
        headers: &[(&str, &str)],
        body: Option<String>,
    ) -> Answer {
        self.try_call(method, path, headers, body).await.unwrap()
    }

    /// Fails when the server ends the connection without an answer.
    pub async fn try_call(
        &self,
        method: Method,
        path: &str,
        headers: &[(&str, &str)],
        body: Option<String>,
    ) -> reqwest::Result<Answer> {
        let mut request = self
            .http
            .request(method, format!("{}{path}", self.url))
            .timeout(PATIENCE);
        if !self.secret.is_empty() {
            request = request.bearer_auth(&self.secret);
        }
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        if let Some(body) = body {
            request = request
                .header("content-type", "application/json")
                .body(body);
        }
        let response = request.send().await?;
        let (status, headers) = (response.status().as_u16(), response.headers().clone());
        let body = response.text().await?;
        let body = match body.as_str() {
            "" => Value::Null,
            body => serde_json::from_str(body).unwrap_or_else(|_| panic!("not JSON: {body}")),
        };
        Ok(Answer {
            status,
            headers,
            body,
        })
    }

    pub async fn get(&self, path: &str) -> Answer {
        self.call(Method::GET, path, &[], None).await
    }

    pub async fn post(&self, path: &str, body: &Value) -> Answer {
        self.call(Method::POST, path, &[], Some(body.to_string()))
            .await
    }

    pub async fn put(&self, path: &str, body: &Value) -> Answer {
        self.call(Method::PUT, path, &[], Some(body.to_string()))
            .await
    }

    pub async fn delete(&self, path: &str) -> Answer {
        self.call(Method::DELETE, path, &[], None).await
    }

    /// Registers a new device.
    pub async fn register(&self, user: &str, device: &str, registration: &Value) -> Value {
        let path = device_path(user, device);
        self.put(&path, registration).await.expect(201)
    }

    pub async fn user(&self, user: &str) -> Value {
        self.get(&user_path(user)).await.expect(200)
    }

    pub async fn device(&self, user: &str, device: &str) -> Answer {
        self.get(&device_path(user, device)).await
    }

    /// Sends a message and returns its ID.
    pub async fn send(&self, message: &Value) -> String {
        let accepted = self.post("/v1/apps/shop/messages", message).await;
        text(&accepted.expect(202)["id"]).to_owned()
    }

    pub async fn send_with_key(&self, key: &str, message: &Value) -> Answer {
        let headers = [("idempotency-key", key)];
        let path = "/v1/apps/shop/messages";
        self.call(Method::POST, path, &headers, Some(message.to_string()))
            .await
    }

    pub async fn preview(&self, message: &Value) -> Value {
        let path = "/v1/apps/shop/messages/preview";
        self.post(path, message).await.expect(200)
    }

    pub async fn message(&self, id: &str) -> Value {
        self.get(&message_path(id)).await.expect(200)
    }

    /// Waits until a message is finished.
    pub async fn finished(&self, id: &str) -> Value {
        self.finished_within(PATIENCE, id).await
    }

    pub async fn finished_within(&self, patience: Duration, id: &str) -> Value {
        within(patience, &format!("the end of {id}"), async || {
            Some(self.message(id).await).filter(|message| !message["finished_at"].is_null())
        })
        .await
    }

    /// Waits until all deliveries of a message have this status.
    pub async fn has_status(&self, id: &str, status: &str) -> Value {
        within(PATIENCE, &format!("{id} {status}"), async || {
            let message = self.message(id).await;
            Some(message).filter(|message| message["status"] == status)
        })
        .await
    }

    /// Sends a message, waits for its end and returns its only delivery.
    pub async fn deliver(&self, message: &Value) -> Value {
        let id = self.send(message).await;
        only_delivery(&self.finished(&id).await)
    }

    pub async fn why(&self, id: &str, user: &str) -> Answer {
        let path = format!("{}/users/{}", message_path(id), encoded(user));
        self.get(&path).await
    }

    pub async fn cancel(&self, id: &str) -> Answer {
        let path = format!("{}/cancel", message_path(id));
        self.call(Method::POST, &path, &[], None).await
    }

    /// The target of a provider of the app on this node.
    pub async fn providers(&self) -> Value {
        self.get("/v1/apps/shop/providers").await.expect(200)
    }
}

#[track_caller]
pub fn only_delivery(message: &Value) -> Value {
    match list(&message["deliveries"]) {
        [delivery] => delivery.clone(),
        _ => panic!("not one delivery: {message}"),
    }
}

/// The steps of a story, with the reasons of those that have one: `waiting provider_unavailable`.
#[track_caller]
pub fn all_steps(delivery: &Value) -> Vec<String> {
    list(&delivery["story"]).iter().map(name_of_step).collect()
}

/// The same for the entries of [`story`].
#[track_caller]
pub fn steps(delivery: &Value) -> Vec<String> {
    story(delivery).into_iter().map(name_of_step).collect()
}

/// The entries of a story without the delays that a server on a busy machine has. Only true ones are
/// left out: the next step came more than a second later.
#[track_caller]
pub fn story(delivery: &Value) -> Vec<&Value> {
    const DELAYS: [&str; 3] = [
        "waiting server_busy",
        "waiting provider_busy",
        "waiting provider_unreachable",
    ];
    let entries = list(&delivery["story"]);
    let is_delay = |index: usize, entry: &Value| {
        let next = entries.get(index + 1);
        let took = next.map(|next| time(&next["at"]).duration_since(time(&entry["at"])));
        took.is_some_and(|took| took > SignedDuration::from_secs(1))
            && entry["until"].is_null()
            && DELAYS.contains(&&*name_of_step(entry))
    };
    let entries = entries.iter().enumerate();
    let entries = entries.filter(|(index, entry)| !is_delay(*index, entry));
    entries.map(|(_, entry)| entry).collect()
}

fn name_of_step(entry: &Value) -> String {
    let step = text(&entry["step"]);
    match entry["reason"]["code"].as_str() {
        Some(reason) => format!("{step} {reason}"),
        None => step.to_owned(),
    }
}

pub fn user_path(user: &str) -> String {
    format!("/v1/apps/shop/users/{}", encoded(user))
}

pub fn device_path(user: &str, device: &str) -> String {
    format!("{}/devices/{}", user_path(user), encoded(device))
}

pub fn message_path(id: impl Display) -> String {
    format!("/v1/apps/shop/messages/{id}")
}

fn encoded(part: &str) -> impl Display + '_ {
    utf8_percent_encode(part, NON_ALPHANUMERIC)
}
