use std::collections::VecDeque;

use reqwest::{Response, Url, header::CONTENT_TYPE};
use serde_json::{Value, json};
use tokio::time::timeout;

use super::PATIENCE;

/// A client that gets everything in one long response, and sends each command in a request of its
/// own.
pub struct StreamClient {
    http: reqwest::Client,
    address: String,
    response: Response,
    is_sse: bool,
    received: String,
    messages: VecDeque<Value>,
    /// What tells the server which connection a command is for.
    node: String,
    session: String,
}

impl StreamClient {
    /// Connects with HTTP streaming, or with Server-Sent Events.
    pub async fn open(address: &str, is_sse: bool, connect: Value) -> Self {
        let http = reqwest::Client::new();
        let command = json!({ "id": 1, "connect": connect }).to_string();
        let request = if is_sse {
            let url = format!("http://{address}/connection/sse");
            http.get(Url::parse_with_params(&url, [("cf_connect", command)]).unwrap())
        } else {
            let url = format!("http://{address}/connection/http_stream");
            http.post(url).body(command)
        };
        let response = request.send().await.unwrap();
        assert_eq!(response.status(), 200);
        let content_type = if is_sse {
            "text/event-stream"
        } else {
            "text/plain"
        };
        let actual = response.headers()[CONTENT_TYPE].to_str().unwrap();
        assert!(actual.starts_with(content_type), "{actual}");
        Self {
            http,
            address: address.to_owned(),
            response,
            is_sse,
            received: String::new(),
            messages: VecDeque::new(),
            node: String::new(),
            session: String::new(),
        }
    }

    pub async fn connect(address: &str, is_sse: bool) -> Self {
        let mut client = Self::open(address, is_sse, json!({})).await;
        let reply = client.next().await;
        let text = |name: &str| reply["connect"][name].as_str().unwrap().to_owned();
        (client.node, client.session) = (text("node"), text("session"));
        client
    }

    /// Sends a command and returns the next message, which is its reply if nothing else is on its
    /// way.
    pub async fn call(&mut self, id: u32, method: &str, request: Value) -> Value {
        let status = self.send(&json!({ "id": id, method: request })).await;
        assert_eq!(status, 204);
        self.next().await
    }

    /// Sends a command, and returns the status of the answer.
    pub async fn send(&self, command: &Value) -> u16 {
        let request = self.http.post(self.url("/emulation"));
        let response = request.body(self.message(command)).send().await.unwrap();
        response.status().as_u16()
    }

    pub fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.address)
    }

    /// The body of a request with this command.
    pub fn message(&self, command: &Value) -> String {
        let message = json!({
            "node": self.node, "session": self.session, "data": command.to_string(),
        });
        message.to_string()
    }

    /// Sends the next commands to another node.
    pub fn send_to(&mut self, address: &str) {
        address.clone_into(&mut self.address);
    }

    /// Uses the session of another client, but with another secret.
    pub fn pretend_to_be(&mut self, other: &Self) {
        let (place, _) = other.session.rsplit_once('-').unwrap();
        let (_, secret) = self.session.rsplit_once('-').unwrap();
        self.session = format!("{place}-{secret}");
    }

    pub async fn next(&mut self) -> Value {
        let message = self.next_or_end().await;
        message.expect("the response goes on")
    }

    /// The next message, or `None` when the response has ended.
    pub async fn next_or_end(&mut self) -> Option<Value> {
        let end = if self.is_sse { "\n\n" } else { "\n" };
        loop {
            if let Some(message) = self.messages.pop_front() {
                return Some(message);
            }
            while let Some((message, rest)) = self.received.split_once(end) {
                let message = if self.is_sse {
                    message.trim_start().strip_prefix("data: ").unwrap()
                } else {
                    message
                };
                let messages = message
                    .lines()
                    .map(|line| serde_json::from_str(line).unwrap());
                self.messages.extend(messages);
                self.received = rest.to_owned();
            }
            if self.messages.is_empty() {
                let chunk = timeout(PATIENCE, self.response.chunk()).await;
                let chunk = chunk.expect("the server sends something").unwrap()?;
                self.received.push_str(std::str::from_utf8(&chunk).unwrap());
            }
        }
    }
}
