//! Tokens for unit tests, and an identity provider with their keys.

use std::{
    sync::{
        Arc, LazyLock, Mutex,
        atomic::{AtomicUsize, Ordering::SeqCst},
    },
    time::Duration,
};

use aws_lc_rs::hmac;
use base64::{Engine, prelude::BASE64_URL_SAFE_NO_PAD};
use reqwest::Url;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    time::sleep,
};

pub const SECRET: &str = "a secret with more than 32 bytes in it";

/// Public keys, and a token for the user `42` with each algorithm. Those with an HMAC are signed
/// with [`SECRET`]. The ID of a key in the JWKS is its name. All were made with OpenSSL, and nobody
/// has the private keys.
pub static FIXTURES: LazyLock<Value> =
    LazyLock::new(|| serde_json::from_str(include_str!("fixtures.json")).unwrap());

/// A token that is signed with [`SECRET`].
pub fn token(claims: &Value) -> String {
    sign(&json!({"alg": "HS256"}), claims, SECRET)
}

/// A token with an HMAC of SHA-256, whatever the header says.
pub fn sign(header: &Value, claims: &Value, secret: &str) -> String {
    let part = |json: &Value| BASE64_URL_SAFE_NO_PAD.encode(json.to_string());
    let signed = format!("{}.{}", part(header), part(claims));
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes());
    let signature = hmac::sign(&key, signed.as_bytes());
    format!("{signed}.{}", BASE64_URL_SAFE_NO_PAD.encode(signature))
}

/// An endpoint with a JSON Web Key Set.
pub struct Provider {
    pub url: Url,
    answer: Arc<Mutex<Answer>>,
    requests: Arc<AtomicUsize>,
}

#[derive(Clone)]
struct Answer {
    status: &'static str,
    body: String,
    delay: Duration,
}

impl Provider {
    pub async fn start(body: impl ToString) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let answer = Arc::new(Mutex::new(Answer {
            status: "200 OK",
            body: body.to_string(),
            delay: Duration::ZERO,
        }));
        let requests = Arc::new(AtomicUsize::new(0));
        let provider = Self {
            url: format!("http://{address}/keys?secret=hunter2")
                .parse()
                .unwrap(),
            answer: Arc::clone(&answer),
            requests: Arc::clone(&requests),
        };
        tokio::spawn(async move {
            loop {
                let (mut client, _) = listener.accept().await.unwrap();
                let (answer, requests) = (Arc::clone(&answer), Arc::clone(&requests));
                tokio::spawn(async move {
                    _ = client.read(&mut [0; 4096]).await;
                    requests.fetch_add(1, SeqCst);
                    let Answer {
                        status,
                        body,
                        delay,
                    } = answer.lock().unwrap().clone();
                    sleep(delay).await;
                    let length = body.len();
                    let answer = format!(
                        "HTTP/1.1 {status}\r\nlocation: /\r\ncontent-length: {length}\r\n\
                         connection: close\r\n\r\n{body}"
                    );
                    _ = client.write_all(answer.as_bytes()).await;
                });
            }
        });
        provider
    }

    pub fn answer(&self, status: &'static str, body: impl ToString) {
        let mut answer = self.answer.lock().unwrap();
        answer.status = status;
        answer.body = body.to_string();
    }

    pub fn delay(&self, delay: Duration) {
        self.answer.lock().unwrap().delay = delay;
    }

    pub fn requests(&self) -> usize {
        self.requests.load(SeqCst)
    }
}
