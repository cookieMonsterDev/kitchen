use std::time::{Duration, Instant};

use reqwest::{
    Method, RequestBuilder, StatusCode,
    header::{HeaderMap, RETRY_AFTER},
};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    time::sleep,
};
use uuid::Uuid;

use super::{COMPLETION_EVENTS, PATIENCE, eventually, text};

/// Calls the API with one API key.
#[derive(Clone)]
pub struct Client {
    http: reqwest::Client,
    url: String,
    api_key: String,
}

pub struct Answer {
    status: u16,
    headers: HeaderMap,
    body: Value,
}

impl Client {
    pub fn new(url: &str, api_key: &str) -> Self {
        Self {
            http: reqwest::Client::new(),
            url: url.to_owned(),
            api_key: api_key.to_owned(),
        }
    }

    /// Starts a request with the API key, for what the methods below do not cover.
    pub fn request(&self, method: Method, path: &str) -> RequestBuilder {
        self.http
            .request(method, format!("{}{path}", self.url))
            .bearer_auth(&self.api_key)
    }

    /// Starts to create an upload, and leaves the server waiting for the body.
    pub async fn open_request(&self) -> TcpStream {
        let address = self.url.trim_start_matches("http://");
        let mut connection = TcpStream::connect(address).await.unwrap();
        let head = format!(
            "POST /v1/uploads HTTP/1.1\r\nhost: {address}\r\nauthorization: Bearer {}\r\n\
             idempotency-key: open\r\ncontent-type: application/json\r\n\
             content-length: 100\r\nexpect: 100-continue\r\n\r\n",
            self.api_key
        );
        connection.write_all(head.as_bytes()).await.unwrap();
        // The server asks for the body only when it handles the request.
        let mut answer = [0; "HTTP/1.1 100 ".len()];
        connection.read_exact(&mut answer).await.unwrap();
        assert_eq!(str::from_utf8(&answer), Ok("HTTP/1.1 100 "));
        connection
    }

    async fn post(&self, path: &str, idempotency_key: &str, body: &Value) -> Answer {
        let request = self.request(Method::POST, path);
        Answer::to(
            request
                .header("idempotency-key", idempotency_key)
                .json(body),
        )
        .await
    }

    pub async fn create(&self, idempotency_key: &str, upload: &Value) -> Answer {
        self.post("/v1/uploads", idempotency_key, upload).await
    }

    /// Imports a file that is in the bucket already.
    pub async fn import(&self, idempotency_key: &str, import: &Value) -> Answer {
        self.post("/v1/uploads/import", idempotency_key, import)
            .await
    }

    /// Runs a recipe on the file of a completed upload.
    pub async fn process(&self, idempotency_key: &str, upload_id: &str, recipe: &str) -> Answer {
        let path = format!("/v1/uploads/{upload_id}/process");
        self.post(&path, idempotency_key, &json!({ "recipe": recipe }))
            .await
    }

    pub async fn read(&self, upload_id: &str) -> Answer {
        Answer::to(self.request(Method::GET, &format!("/v1/uploads/{upload_id}"))).await
    }

    /// The completion call.
    pub async fn check(&self, upload_id: &str) -> Answer {
        let path = format!("/v1/uploads/{upload_id}/check");
        Answer::to(self.request(Method::POST, &path)).await
    }

    /// Asks for a URL to download the file or an output.
    pub async fn download(&self, upload_id: &str, body: &Value) -> Answer {
        let path = format!("/v1/uploads/{upload_id}/download");
        Answer::to(self.request(Method::POST, &path).json(body)).await
    }

    pub async fn delete(&self, upload_id: &str) -> Answer {
        let path = format!("/v1/uploads/{upload_id}");
        Answer::to(self.request(Method::DELETE, &path)).await
    }

    /// Repeats the request to delete an upload until nothing is left to do.
    pub async fn wait_until_deleted(&self, upload_id: &str) -> Value {
        let is_done = async || {
            let answer = self.delete(upload_id).await;
            (answer.status() != 202).then_some(answer)
        };
        eventually("the end of the deletion", is_done)
            .await
            .expect(200)
    }

    pub async fn retry_job(&self, job_id: &str) -> Answer {
        let path = format!("/v1/jobs/{job_id}/retry");
        Answer::to(self.request(Method::POST, &path)).await
    }

    pub async fn redeliver(&self, event_id: &str) -> Answer {
        let path = format!("/v1/events/{event_id}/redeliver");
        Answer::to(self.request(Method::POST, &path)).await
    }

    /// Creates an upload under a new idempotency key.
    pub async fn create_new(&self, upload: &Value) -> Value {
        self.create(&new_idempotency_key(), upload)
            .await
            .expect(201)
    }

    /// Creates an upload, sends its file and reports that. Returns the ID.
    pub async fn upload(&self, upload: &Value, file: &[u8]) -> String {
        let id = self.upload_unreported(upload, file).await;
        self.check(&id).await.expect(202);
        id
    }

    /// Creates an upload and sends its file, but does not report that. Returns the ID.
    pub async fn upload_unreported(&self, upload: &Value, file: &[u8]) -> String {
        let created = self.create_new(upload).await;
        let status = send_file(&created["request"], file).await;
        assert!(status.is_success(), "the bucket answered {status}");
        text(&created["id"]).to_owned()
    }

    /// Reads the upload until a delivery of each event of a completion has failed.
    pub async fn wait_until_refused(&self, upload_id: &str) -> Value {
        self.wait_until(upload_id, |upload| {
            let events = upload["events"].as_array().unwrap();
            events.len() == COMPLETION_EVENTS.len()
                && events.iter().all(|event| !event["last_error"].is_null())
        })
        .await
    }

    /// Reads the upload until its events are exactly these and all are delivered.
    pub async fn wait_until_delivered(&self, upload_id: &str, types: &[&str]) -> Value {
        self.wait_until(upload_id, |upload| {
            let events = upload["events"].as_array().unwrap();
            events.iter().map(|event| &event["type"]).eq(types)
                && events.iter().all(|event| event["status"] == "delivered")
        })
        .await
    }

    pub async fn wait_until(&self, upload_id: &str, is_done: impl Fn(&Value) -> bool) -> Value {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let upload = self.read(upload_id).await.expect(200);
            if is_done(&upload) {
                return upload;
            }
            assert!(Instant::now() < deadline, "waited too long: {upload:#}");
            sleep(Duration::from_millis(50)).await;
        }
    }
}

impl Answer {
    pub async fn to(request: RequestBuilder) -> Self {
        let response = request.send().await.unwrap();
        Self {
            status: response.status().as_u16(),
            headers: response.headers().clone(),
            body: response.json().await.unwrap(),
        }
    }

    pub fn status(&self) -> u16 {
        self.status
    }

    /// The status, and the code of an error, such as `409 key_taken`.
    pub fn outcome(&self) -> String {
        let code = self.body["error"]["code"].as_str().unwrap_or_default();
        format!("{} {code}", self.status).trim_end().to_owned()
    }

    /// Returns the body of an answer with this status.
    #[track_caller]
    pub fn expect(self, status: u16) -> Value {
        assert_eq!(self.status, status, "{:#}", self.body);
        self.body
    }

    /// Checks the documented form of an error and returns its message.
    #[track_caller]
    pub fn expect_error(self, status: u16, code: &str) -> String {
        let message = self.body["error"]["message"].clone();
        let expected = json!({ "error": { "code": code, "message": message } });
        assert_eq!((self.status, &self.body), (status, &expected));
        assert!(!text(&message).is_empty());
        let has_retry_after = self.headers.contains_key(RETRY_AFTER);
        assert_eq!(has_retry_after, matches!(status, 429 | 503));
        text(&message).to_owned()
    }

    #[track_caller]
    pub fn retry_after(&self) -> Duration {
        let seconds = self.headers[RETRY_AFTER].to_str().unwrap();
        Duration::from_secs(seconds.parse().unwrap())
    }
}

/// Sends a file with exactly the method, URL and headers of the `request` of an upload.
pub async fn send_file(request: &Value, file: &[u8]) -> StatusCode {
    let method: Method = text(&request["method"]).parse().unwrap();
    let mut upload = reqwest::Client::new().request(method, text(&request["url"]));
    for (name, value) in request["headers"].as_object().unwrap() {
        // As bytes, because a client may send more than ASCII.
        upload = upload.header(name, text(value).as_bytes());
    }
    let response = upload.body(file.to_vec()).send().await.unwrap();
    response.status()
}

pub fn new_idempotency_key() -> String {
    Uuid::now_v7().to_string()
}
