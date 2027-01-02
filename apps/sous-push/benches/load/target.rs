//! The requests that the servers want.

use std::str::FromStr;

use anyhow::bail;
use http::{Method, Request, header};
use serde_json::{Value, json};

use crate::{
    devices::{Provider, apns_token, fcm_token, user},
    options::Options,
    protobuf::Notification,
};

/// The topic and the secret in the configuration that the comparison gives sous-push.
const TOPIC: &str = "com.example.shop";
pub const API_KEY: &str = "bench-key";

const TITLE: &str = "Your order is on its way";

/// The number of characters in the text of each message.
const TEXT_CHARACTERS: usize = 400;

const GRPC_CALL: &str = "/proto.Gorush/Send";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Target {
    SousPush,
    Gorush,
    GorushGrpc,
}

impl FromStr for Target {
    type Err = anyhow::Error;

    fn from_str(name: &str) -> anyhow::Result<Self> {
        Ok(match name {
            "sous-push" => Self::SousPush,
            "gorush" => Self::Gorush,
            "gorush-grpc" => Self::GorushGrpc,
            _ => bail!("the targets are sous-push, gorush and gorush-grpc, not {name:?}"),
        })
    }
}

/// The messages of one request.
pub struct Batch {
    /// Whose latencies are counted together.
    pub group: &'static str,
    /// In microseconds of Unix time.
    pub due_us: i64,
    /// Of the request in its group.
    pub number: u64,
    /// The devices from this one on get a message each.
    pub first_device: u64,
    pub messages: u64,
    pub recipients: u64,
    pub is_urgent: bool,
}

/// Makes the requests of a run.
pub struct Requests {
    target: Target,
    provider: Provider,
    server: String,
    app: String,
    devices: u64,
    has_keys: bool,
    text: String,
}

impl Requests {
    pub fn new(options: &Options) -> Self {
        let words = "The courier will be there between 12:00 and 13:00. ";
        Self {
            target: options.target,
            provider: options.provider,
            server: options.server.clone(),
            app: options.app.clone(),
            devices: options.devices,
            has_keys: options.has_keys,
            text: words.chars().cycle().take(TEXT_CHARACTERS).collect(),
        }
    }

    pub fn of(&self, batch: &Batch) -> Request<Vec<u8>> {
        match self.target {
            Target::SousPush => self.to_sous_push(batch),
            Target::Gorush => self.to_gorush(batch),
            Target::GorushGrpc => self.to_gorush_grpc(batch),
        }
    }

    /// Starts a campaign for all devices. Its latencies count from `due_us`.
    pub fn campaign(&self, group: &str, due_us: i64, speed: Option<u32>) -> Request<Vec<u8>> {
        let mut body = json!({
            "audience": "everyone",
            "title": TITLE,
            "text": self.text,
            "data": { "bench": format!("{group}.{due_us}.0") },
        });
        if let Some(speed) = speed {
            body["speed"] = json!(speed);
        }
        let request = self.request(&format!("/v1/apps/{}/campaigns", self.app));
        finish(with_key(request), body)
    }

    /// Reads a campaign.
    pub fn read_campaign(&self, id: &str) -> Request<Vec<u8>> {
        let request = self.request(&format!("/v1/apps/{}/campaigns/{id}", self.app));
        let request = with_key(request).method(Method::GET);
        request.body(Vec::new()).expect("the parts are valid")
    }

    fn to_sous_push(&self, batch: &Batch) -> Request<Vec<u8>> {
        let message = |number| {
            let mut users = self.devices_of(batch, number).map(user);
            let to = match batch.recipients {
                1 => json!({ "user": users.next() }),
                _ => json!({ "users": users.collect::<Vec<_>>() }),
            };
            json!({
                "to": to,
                "title": TITLE,
                "text": self.text,
                "data": { "bench": probe(batch, number) },
                "urgency": if batch.is_urgent { "urgent" } else { "normal" },
            })
        };
        let (path, body) = if batch.messages == 1 {
            ("messages", message(0))
        } else {
            let messages: Vec<_> = (0..batch.messages).map(message).collect();
            ("messages/batch", json!({ "messages": messages }))
        };
        let request = self.request(&format!("/v1/apps/{}/{path}", self.app));
        let mut request = with_key(request);
        if self.has_keys {
            let key = format!("{}-{}-{}", batch.group, batch.due_us, batch.number);
            request = request.header("idempotency-key", key);
        }
        finish(request, body)
    }

    fn to_gorush(&self, batch: &Batch) -> Request<Vec<u8>> {
        let notifications = (0..batch.messages).map(|number| {
            json!({
                "tokens": self.tokens(batch, number),
                "platform": self.gorush_platform(),
                "title": TITLE,
                "message": self.text,
                "topic": self.gorush_topic(),
                "push_type": self.gorush_push_type(),
                "priority": "high",
                "data": { "bench": probe(batch, number) },
            })
        });
        let body = json!({ "notifications": notifications.collect::<Vec<_>>() });
        finish(self.request("/api/push"), body)
    }

    /// A call has one notification, so the generator never asks for more.
    fn to_gorush_grpc(&self, batch: &Batch) -> Request<Vec<u8>> {
        let notification = Notification {
            tokens: &self.tokens(batch, 0),
            platform: self.gorush_platform(),
            title: TITLE,
            message: &self.text,
            topic: self.gorush_topic(),
            push_type: self.gorush_push_type(),
            data: ("bench", &probe(batch, 0)),
        };
        let request = Request::builder()
            .method(Method::POST)
            .uri(format!("http://{}{GRPC_CALL}", self.server))
            .header(header::CONTENT_TYPE, "application/grpc")
            .header(header::TE, "trailers");
        request
            .body(notification.to_grpc())
            .expect("the parts are valid")
    }

    fn request(&self, path: &str) -> http::request::Builder {
        Request::builder()
            .method(Method::POST)
            .uri(path)
            .header(header::HOST, &self.server)
            .header(header::CONTENT_TYPE, "application/json")
    }

    /// The devices of a message in the request.
    fn devices_of(&self, batch: &Batch, message: u64) -> impl Iterator<Item = u64> {
        let first = batch.first_device + message * batch.recipients;
        let devices = self.devices;
        (first..first + batch.recipients).map(move |number| number % devices)
    }

    fn tokens(&self, batch: &Batch, message: u64) -> Vec<String> {
        let devices = self.devices_of(batch, message);
        match self.provider {
            Provider::Apns => devices.map(apns_token).collect(),
            Provider::Fcm => devices.map(fcm_token).collect(),
            Provider::WebPush => panic!("Gorush has no web push"),
        }
    }

    fn gorush_platform(&self) -> u64 {
        match self.provider {
            Provider::Apns => 1,
            Provider::Fcm | Provider::WebPush => 2,
        }
    }

    fn gorush_topic(&self) -> &'static str {
        match self.provider {
            Provider::Apns => TOPIC,
            Provider::Fcm | Provider::WebPush => "",
        }
    }

    fn gorush_push_type(&self) -> &'static str {
        match self.provider {
            Provider::Apns => "alert",
            Provider::Fcm | Provider::WebPush => "",
        }
    }
}

fn with_key(request: http::request::Builder) -> http::request::Builder {
    request.header(header::AUTHORIZATION, format!("Bearer {API_KEY}"))
}

/// How the simulator finds the latency of a message, and messages that arrived twice.
fn probe(batch: &Batch, message: u64) -> String {
    let number = batch.number * batch.messages + message;
    format!("{}.{}.{number}", batch.group, batch.due_us)
}

fn finish(request: http::request::Builder, body: Value) -> Request<Vec<u8>> {
    let body = body.to_string().into_bytes();
    request
        .header(header::CONTENT_LENGTH, body.len())
        .body(body)
        .expect("the parts are valid")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn requests(arguments: &str) -> Requests {
        let arguments = arguments.split_whitespace().map(str::to_owned);
        Requests::new(&Options::from_arguments(arguments).unwrap())
    }

    fn body(request: &Request<Vec<u8>>) -> Value {
        serde_json::from_slice(request.body()).unwrap()
    }

    const BATCH: Batch = Batch {
        group: "main",
        due_us: 12,
        number: 3,
        first_device: 8,
        messages: 1,
        recipients: 1,
        is_urgent: false,
    };

    #[test]
    fn sends_each_form_to_sous_push() {
        let requests = requests("run --devices 10 --keys");
        let single = requests.of(&BATCH);
        assert_eq!(single.uri(), "/v1/apps/bench/messages");
        assert_eq!(single.headers()["idempotency-key"], "main-12-3");
        assert_eq!(body(&single)["to"], json!({ "user": "user-8" }));
        assert_eq!(body(&single)["data"]["bench"], "main.12.3");

        let many = requests.of(&Batch {
            recipients: 4,
            is_urgent: true,
            ..BATCH
        });
        let users = json!({ "users": ["user-8", "user-9", "user-0", "user-1"] });
        assert_eq!(body(&many)["to"], users);
        assert_eq!(body(&many)["urgency"], "urgent");

        let requests = self::requests("run --devices 10 --app other");
        let batch = requests.of(&Batch {
            messages: 2,
            ..BATCH
        });
        assert_eq!(batch.uri(), "/v1/apps/other/messages/batch");
        let second = &body(&batch)["messages"][1];
        assert_eq!(second["to"], json!({ "user": "user-9" }));
        assert_eq!(second["data"]["bench"], "main.12.7");
    }

    #[test]
    fn sends_the_same_to_gorush() {
        let two = Batch {
            recipients: 2,
            ..BATCH
        };
        let request = requests("run --target gorush").of(&two);
        assert_eq!(request.uri(), "/api/push");
        let notification = &body(&request)["notifications"][0];
        assert_eq!(
            notification["tokens"],
            json!([apns_token(8), apns_token(9)])
        );
        assert_eq!(notification["platform"], 1);
        assert_eq!(notification["topic"], TOPIC);

        let request = requests("run --target gorush-grpc --provider fcm").of(&two);
        assert_eq!(request.uri().path(), GRPC_CALL);
        let text = String::from_utf8_lossy(request.body()).into_owned();
        assert!(text.contains(&fcm_token(8)) && text.contains(&fcm_token(9)));
        assert!(!text.contains(TOPIC));
        assert!(text.contains("main.12.3"));
    }
}
