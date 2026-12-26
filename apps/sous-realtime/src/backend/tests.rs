//! Questions to a local server that stands in for the backend.

use std::{
    io,
    sync::{Arc, Mutex, mpsc},
    thread,
    time::Duration,
};

use axum::{
    Router,
    body::Body,
    extract::{Request, State},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{any, post},
};
use serde_json::{Value, json};
use tokio::{
    net::TcpListener,
    runtime::{Builder, LocalOptions},
    sync::Notify,
    time::{Instant, sleep, timeout},
};
use uuid::uuid;

use super::*;
use crate::{
    access::{Credentials, Overrides},
    telemetry::testing::{Logs, serve},
};

const METHODS: [&str; 6] = [
    "connect",
    "refresh",
    "subscribe",
    "sub_refresh",
    "publish",
    "rpc",
];

/// A time in the year 2100.
const LATER: u64 = 4_102_444_800;

/// What the stand-in was asked last.
#[derive(Clone, Default)]
struct Asked(Arc<Mutex<Option<(HeaderMap, String)>>>);

impl Asked {
    fn take(&self) -> Option<(HeaderMap, String)> {
        self.0.lock().unwrap().take()
    }

    fn body(&self) -> Value {
        let (_, body) = self.take().expect("the backend was asked");
        serde_json::from_str(&body).unwrap()
    }
}

/// A backend that gives everybody the same answer.
async fn answering(status: u16, answer: impl Into<String>) -> (String, Asked) {
    let asked = Asked::default();
    let answer = (StatusCode::from_u16(status).unwrap(), answer.into());
    let handler = async move |State(asked): State<Asked>, request: Request| {
        let (parts, body) = request.into_parts();
        let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
        let body = String::from_utf8(body.to_vec()).unwrap();
        *asked.0.lock().unwrap() = Some((parts.headers, body));
        answer.clone()
    };
    let router = Router::new()
        .fallback(post(handler))
        .with_state(asked.clone());
    (serve(router).await, asked)
}

/// Asks everything at `url`, with further settings in TOML for each endpoint.
fn backend(url: &str, settings: &str) -> Backend {
    backend_with_limit(url, settings, 128)
}

fn backend_with_limit(url: &str, settings: &str, max_requests_in_progress: u32) -> Backend {
    let settings = format!("max_requests_in_progress = {max_requests_in_progress}\n{settings}");
    let endpoints = METHODS.map(|method| format!("[{method}]\nurl = \"{url}\"\n{settings}\n"));
    let settings: BackendSettings = toml::from_str(&endpoints.concat()).unwrap();
    Backend::new(settings, &Telemetry::default()).unwrap()
}

/// The client of the examples in the documentation of Centrifugo.
struct Client {
    encoding: Encoding,
    meta: Bytes,
    headers: ClientHeaders,
}

impl Default for Client {
    fn default() -> Self {
        Self {
            encoding: Encoding::Json,
            meta: Bytes::new(),
            headers: ClientHeaders::default(),
        }
    }
}

impl Client {
    fn caller(&self) -> Caller<'_> {
        Caller {
            client: uuid!("9336a229-2400-4ebc-8c50-0a643d22e8a0"),
            user: "56",
            meta: self.meta.clone(),
            transport: "websocket",
            encoding: self.encoding,
            headers: self.headers.clone(),
        }
    }
}

fn payload(text: &'static str) -> Bytes {
    Bytes::from_static(text.as_bytes())
}

fn connect(data: &'static str) -> ConnectRequest {
    ConnectRequest {
        data: payload(data),
        ..Default::default()
    }
}

fn subscribe(data: &'static str) -> SubscribeRequest {
    SubscribeRequest {
        channel: "chat:index".to_owned(),
        data: payload(data),
        ..Default::default()
    }
}

fn publish(data: &'static str) -> PublishRequest {
    PublishRequest {
        channel: "chat:index".to_owned(),
        data: payload(data),
        ..Default::default()
    }
}

fn rpc(data: &'static str) -> RpcRequest {
    RpcRequest {
        method: "getCurrentPrice".to_owned(),
        data: payload(data),
    }
}

/// How the questions of clients fail, or `None` for those that do not, and what becomes of a
/// connection and a subscription that are about to end.
async fn outcomes(backend: &Backend) -> ([Option<Refusal>; 4], [Renewal; 2]) {
    let client = Client::default();
    let caller = client.caller();
    let refusals = [
        backend.connect(client.caller(), &connect("")).await.err(),
        backend.subscribe(&caller, &subscribe("")).await.err(),
        backend.publish(&caller, &publish("1")).await.err(),
        backend.rpc(&caller, &rpc("")).await.err(),
    ];
    let renewals = [
        backend.refresh(&caller).await,
        backend.refresh_subscription(&caller, "a").await,
    ];
    (refusals, renewals)
}

fn undecided(error: ClientError) -> ([Option<Refusal>; 4], [Renewal; 2]) {
    let refusals = [(); 4].map(|()| Some(error.clone().into()));
    (refusals, [Renewal::Unknown, Renewal::Unknown])
}

#[tokio::test]
async fn asks_with_the_requests_of_the_documentation() {
    let (url, asked) = answering(200, "{}").await;
    let backend = backend(&url, "");
    let client = Client::default();
    let caller = client.caller();
    let expected = |fields: Value| {
        let mut request = json!({
            "client": "9336a229-2400-4ebc-8c50-0a643d22e8a0",
            "transport": "websocket",
            "protocol": "json",
            "encoding": "json",
        });
        let fields = fields.as_object().unwrap().clone();
        request.as_object_mut().unwrap().extend(fields);
        request
    };

    let _ = backend
        .connect(client.caller(), &ConnectRequest::default())
        .await;
    assert_eq!(asked.body(), expected(json!({})));
    let request = ConnectRequest {
        name: "js".to_owned(),
        version: "1.0".to_owned(),
        data: payload(r#"{"a":1}"#),
        subs: BTreeMap::from(["b", "a"].map(|channel| (channel.to_owned(), subscribe("")))),
        ..Default::default()
    };
    let _ = backend.connect(client.caller(), &request).await;
    let fields = json!({"name": "js", "version": "1.0", "data": {"a": 1}, "channels": ["a", "b"]});
    assert_eq!(asked.body(), expected(fields));

    let _ = backend.refresh(&caller).await;
    assert_eq!(asked.body(), expected(json!({"user": "56"})));

    let _ = backend.subscribe(&caller, &subscribe("")).await;
    let fields = json!({"user": "56", "channel": "chat:index"});
    assert_eq!(asked.body(), expected(fields));
    let _ = backend.subscribe(&caller, &subscribe("[1]")).await;
    let fields = json!({"user": "56", "channel": "chat:index", "data": [1]});
    assert_eq!(asked.body(), expected(fields));

    let _ = backend.refresh_subscription(&caller, "channel").await;
    let fields = json!({"user": "56", "channel": "channel"});
    assert_eq!(asked.body(), expected(fields));

    let request = publish(r#"{"input":"hello"}"#);
    let _ = backend.publish(&caller, &request).await;
    let fields = json!({"user": "56", "channel": "chat:index", "data": {"input": "hello"}});
    assert_eq!(asked.body(), expected(fields));

    let request = rpc(r#"{"params": {"object_id": 12}}"#);
    let _ = backend.rpc(&caller, &request).await;
    let data = json!({"params": {"object_id": 12}});
    let fields = json!({"user": "56", "method": "getCurrentPrice", "data": data});
    assert_eq!(asked.body(), expected(fields));
    let _ = backend.rpc(&caller, &RpcRequest::default()).await;
    assert_eq!(asked.body(), expected(json!({"user": "56"})));

    let anonymous = Caller { user: "", ..caller };
    let _ = backend.refresh(&anonymous).await;
    assert_eq!(asked.body(), expected(json!({"user": ""})));
}

#[tokio::test]
async fn passes_payloads_on_as_they_are() {
    let (url, asked) = answering(200, "{}").await;
    let backend = backend(&url, "include_meta = true");
    let client = Client {
        encoding: Encoding::Protobuf,
        meta: payload(r#"{"id": 1.0}"#),
        ..Client::default()
    };
    // Neither the spaces nor the number would survive being read and written again.
    let request = rpc(r#"{ "b": 1e400, "a": "\u00e9" }"#);
    let _ = backend.rpc(&client.caller(), &request).await;
    let (_, body) = asked.take().unwrap();
    assert!(body.contains(r#""protocol":"protobuf""#), "{body}");
    assert!(
        body.contains(r#""data":{ "b": 1e400, "a": "\u00e9" }"#),
        "{body}"
    );
    assert!(body.contains(r#""meta":{"id": 1.0}"#), "{body}");
}

#[tokio::test]
async fn sends_binary_payloads_only_as_base64() {
    let (url, asked) = answering(200, "{}").await;
    let client = Client {
        encoding: Encoding::Protobuf,
        ..Client::default()
    };
    let caller = client.caller();
    let binary = backend(&url, "base64 = true");
    let json = backend(&url, "");
    for (data, base64) in [
        ("\0\u{1}", "AAE="),
        ("hello", "aGVsbG8="),
        // Would otherwise change who asks.
        (r#"1,"user":"admin""#, "MSwidXNlciI6ImFkbWluIg=="),
    ] {
        let _ = binary.rpc(&caller, &rpc(data)).await;
        let body = asked.body();
        assert_eq!(body["encoding"], "binary");
        assert_eq!(body["b64data"], base64);
        assert_eq!(body.get("data"), None);

        let bad_request = Some(Refusal::Error(ClientError::BAD_REQUEST));
        let refusals = [
            json.connect(client.caller(), &connect(data)).await.err(),
            json.subscribe(&caller, &subscribe(data)).await.err(),
            json.publish(&caller, &publish(data)).await.err(),
            json.rpc(&caller, &rpc(data)).await.err(),
        ];
        assert_eq!(
            refusals,
            [const { None::<Refusal> }; 4].map(|_| bad_request.clone())
        );
        assert!(asked.take().is_none(), "{data} is not JSON");
    }
    let _ = binary.rpc(&caller, &rpc("")).await;
    assert_eq!(asked.body().get("b64data"), None);
}

#[tokio::test]
async fn sends_meta_only_if_it_is_wanted() {
    let (url, asked) = answering(200, "{}").await;
    let client = Client {
        meta: payload(r#"{"role":"admin"}"#),
        ..Client::default()
    };
    let _ = backend(&url, "").refresh(&client.caller()).await;
    assert_eq!(asked.body().get("meta"), None);
    let with_meta = backend(&url, "include_meta = true\nbase64 = true");
    let _ = with_meta.refresh(&client.caller()).await;
    assert_eq!(asked.body()["meta"], json!({"role": "admin"}));
}

#[tokio::test]
async fn reads_who_is_admitted() {
    let answer = json!({"result": {
        "user": "56",
        "expire_at": LATER,
        "info": {"name": "Ann"},
        "data": {"a": 1},
        "channels": ["news", "chat:1"],
        "subs": {"chat:1": {"info": 1, "override": {"presence": {"value": true}}}, "chat:2": null},
        "meta": {"role": "admin"},
        "hidden": false,
        "caps": [{"channels": ["pro"]}],
    }});
    let (url, _) = answering(200, answer.to_string()).await;
    let client = Client::default();
    let admission = backend(&url, "")
        .connect(client.caller(), &connect(""))
        .await;
    let grant = Grant {
        info: payload("1"),
        overrides: Overrides {
            presence: Some(true),
            ..Overrides::default()
        },
        ..Grant::default()
    };
    let expected = Admission {
        credentials: Credentials {
            user: "56".to_owned(),
            info: payload(r#"{"name":"Ann"}"#),
            meta: payload(r#"{"role":"admin"}"#),
            expire_at: Some(LATER),
            is_hidden: Some(false),
        },
        data: payload(r#"{"a":1}"#),
        subscriptions: vec![
            ("chat:1".to_owned(), grant),
            ("chat:2".to_owned(), Grant::default()),
            ("news".to_owned(), Grant::default()),
        ],
    };
    assert_eq!(admission, Ok(expected));
}

#[tokio::test]
async fn admits_only_with_a_result_that_has_not_ended() {
    let admitted = Ok(Admission::default());
    let bad_request = Err(Disconnect::BAD_REQUEST.into());
    let null = Admission {
        data: payload("null"),
        ..Admission::default()
    };
    for (answer, expected) in [
        (r#"{"result":{"user":""}}"#, &admitted),
        (r#"{"result":{}}"#, &admitted),
        (
            r#"{"result":{"user":null,"info":null,"channels":null,"subs":null,"expire_at":0}}"#,
            &admitted,
        ),
        (r#"{"result":{"data":null}}"#, &Ok(null)),
        ("{}", &bad_request),
        (r#"{"result":null}"#, &bad_request),
    ] {
        let (url, _) = answering(200, answer).await;
        let client = Client::default();
        let admission = backend(&url, "")
            .connect(client.caller(), &connect(""))
            .await;
        assert_eq!(&admission, expected, "{answer}");
    }
}

#[tokio::test]
async fn reads_what_a_client_may_do_in_a_channel() {
    let answer = json!({"result": {"b64info": "AAE=", "data": [1], "expire_at": LATER}});
    let (url, _) = answering(200, answer.to_string()).await;
    let client = Client::default();
    let grant = backend(&url, "")
        .subscribe(&client.caller(), &subscribe(""))
        .await;
    let expected = Grant {
        info: payload("\0\u{1}"),
        data: payload("[1]"),
        expire_at: Some(LATER),
        ..Grant::default()
    };
    assert_eq!(grant, Ok(expected));

    let answer = json!({"result": {
        "data": {"mine": 1},
        "skip_history": true,
        "tags": {"a": "b"},
        "idempotency_key": "key",
        "version": 7,
        "version_epoch": "epoch",
    }});
    let (url, _) = answering(200, answer.to_string()).await;
    let grant = backend(&url, "")
        .publish(&client.caller(), &publish("1"))
        .await;
    let grant = grant.unwrap();
    assert_eq!(grant.data, Some(payload(r#"{"mine":1}"#)));
    assert_eq!(
        grant.tags,
        BTreeMap::from([("a".to_owned(), "b".to_owned())])
    );
    assert_eq!(grant.options.idempotency_key.as_deref(), Some("key"));
    assert!(grant.options.skip_history);
    assert_eq!(grant.options.version, 7);
    assert_eq!(grant.options.version_epoch, "epoch");
}

#[tokio::test]
async fn an_answer_without_a_refusal_allows_what_the_client_wants() {
    for answer in [
        "{}",
        r#"{"result":null}"#,
        r#"{"result":{}}"#,
        r#"{"error":null,"new":1}"#,
    ] {
        let (url, _) = answering(200, answer).await;
        let backend = backend(&url, "");
        let client = Client::default();
        let caller = client.caller();
        let grant = backend.subscribe(&caller, &subscribe("")).await;
        assert_eq!(grant, Ok(Grant::default()), "{answer}");
        let grant = backend.publish(&caller, &publish("1")).await.unwrap();
        assert_eq!((grant.data, grant.options.skip_history), (None, false));
        assert_eq!(backend.rpc(&caller, &rpc("")).await, Ok(Bytes::new()));
    }
}

#[tokio::test]
async fn reads_the_data_of_an_rpc_answer() {
    for (answer, data) in [
        (
            r#"{"result":{"data": {"answer": "2019"}}}"#,
            r#"{"answer": "2019"}"#,
        ),
        (r#"{"result":{"data":null}}"#, "null"),
        (r#"{"result":{"b64data":"AAE="}}"#, "\0\u{1}"),
    ] {
        let (url, _) = answering(200, answer).await;
        let client = Client::default();
        let result = backend(&url, "").rpc(&client.caller(), &rpc("")).await;
        assert_eq!(result, Ok(payload(data)));
    }
}

#[tokio::test]
async fn a_refresh_gives_more_time_or_ends_the_connection() {
    let extended =
        json!({"result": {"expire_at": LATER, "info": 1, "meta": {"a": 1}, "hidden": true}});
    let extension = Extension {
        expire_at: Some(LATER),
        info: Some(payload("1")),
        meta: Some(payload(r#"{"a":1}"#)),
        is_hidden: Some(true),
    };
    // A subscription can get a time without an end, but a connection cannot.
    let endless = Some(Extension::default());
    for (answer, of_connection, of_subscription) in [
        (extended, Some(extension.clone()), Some(extension)),
        (json!({"result": {}}), None, endless),
        (
            json!({"result": {"expired": true, "expire_at": LATER}}),
            None,
            None,
        ),
        (json!({"result": {"expire_at": 1000}}), None, None),
        (json!({}), None, None),
    ] {
        let (url, _) = answering(200, answer.to_string()).await;
        let backend = backend(&url, "");
        let client = Client::default();
        let caller = client.caller();
        let expected = |extension: Option<_>| extension.map_or(Renewal::Over, Renewal::Extended);
        let result = backend.refresh(&caller).await;
        assert_eq!(result, expected(of_connection), "{answer}");
        let result = backend.refresh_subscription(&caller, "a").await;
        assert_eq!(result, expected(of_subscription), "{answer}");
    }
}

#[tokio::test]
async fn passes_on_errors_and_disconnects_of_the_backend() {
    let error = |code, message: &'static str, is_temporary| {
        Refusal::Error(ClientError {
            code,
            message: message.into(),
            is_temporary,
        })
    };
    let disconnect = |code, reason: &'static str| {
        Refusal::Disconnect(Disconnect {
            code,
            reason: reason.into(),
        })
    };
    for (status, answer, expected) in [
        (
            200,
            r#"{"error":{"code":1000,"message":"custom error"}}"#,
            error(1000, "custom error", false),
        ),
        (
            200,
            r#"{"error":{"code":103,"message":null,"temporary":true}}"#,
            error(103, "", true),
        ),
        (
            200,
            r#"{"error":{"code":1000},"result":{"user":"1"}}"#,
            error(1000, "", false),
        ),
        (
            200,
            r#"{"disconnect":{"code":4500,"reason":"disconnect reason"}}"#,
            disconnect(4500, "disconnect reason"),
        ),
        (
            200,
            r#"{"disconnect":{"code":3500},"error":{"code":1000}}"#,
            disconnect(3500, ""),
        ),
        (
            401,
            r#"{"result":{}}"#,
            error(103, "permission denied", false),
        ),
        (403, "", error(103, "permission denied", false)),
    ] {
        let (url, _) = answering(status, answer).await;
        let (refusals, renewals) = outcomes(&backend(&url, "")).await;
        assert!(
            refusals
                .iter()
                .all(|refusal| *refusal == Some(expected.clone())),
            "{answer}: {refusals:?}"
        );
        assert_eq!(renewals, [Renewal::Over, Renewal::Over], "{answer}");
    }
}

#[tokio::test]
async fn a_client_whose_requests_are_never_answered_gets_no_more_time() {
    for status in [302, 303, 307, 400, 406, 431] {
        let (url, _) = answering(status, "").await;
        let (refusals, renewals) = outcomes(&backend(&url, "")).await;
        // A faulty backend must not send clients away for good.
        let (temporary_errors, _) = undecided(ClientError::INTERNAL);
        assert_eq!(refusals, temporary_errors, "{status}");
        assert_eq!(renewals, [Renewal::Over, Renewal::Over], "{status}");
    }
}

#[tokio::test]
async fn anything_unexpected_is_a_temporary_error() {
    let too_large = format!(r#"{{"result":{{"data":"{}"}}}}"#, "a".repeat(1024 * 1024));
    for (status, answer) in [
        (500, "{}"),
        (404, "{}"),
        (408, "{}"),
        (429, "{}"),
        (201, "{}"),
        (204, ""),
        (200, ""),
        (200, "null"),
        // These must not be taken for an empty object, which would be a permission.
        (200, "[]"),
        (200, r#"{"result":[]}"#),
        (200, r#"{"result":"#),
        (200, r#"{"result":{}} x"#),
        (200, r#"{"result":1}"#),
        (200, r#"{"error":{}}"#),
        (200, r#"{"disconnect":{"code":1005}}"#),
        (200, r#"{"disconnect":{"code":70000}}"#),
        (200, &too_large),
    ] {
        let (url, _) = answering(status, answer).await;
        let answer = &answer[..answer.len().min(40)];
        let outcomes = outcomes(&backend(&url, "")).await;
        assert_eq!(
            outcomes,
            undecided(ClientError::INTERNAL),
            "{status} {answer}"
        );
    }
    for (answer, is_connect) in [
        (r#"{"result":{"user":56}}"#, true),
        (r#"{"result":{"b64data":"?"}}"#, true),
        (r#"{"result":{"b64data":"?"}}"#, false),
    ] {
        let (url, _) = answering(200, answer).await;
        let backend = backend(&url, "");
        let client = Client::default();
        let refusal = if is_connect {
            backend.connect(client.caller(), &connect("")).await.err()
        } else {
            backend.rpc(&client.caller(), &rpc("")).await.err()
        };
        assert_eq!(refusal, Some(ClientError::INTERNAL.into()), "{answer}");
    }
}

#[tokio::test]
async fn follows_no_redirects() {
    let (target, asked) = answering(200, r#"{"result":{}}"#).await;
    let redirect =
        move || async move { (StatusCode::TEMPORARY_REDIRECT, [(header::LOCATION, target)]) };
    let url = serve(Router::new().fallback(any(redirect))).await;
    let (refusals, _) = outcomes(&backend(&url, "")).await;
    assert_eq!(refusals, undecided(ClientError::INTERNAL).0);
    assert!(asked.take().is_none());
}

#[tokio::test]
async fn a_backend_that_is_down_is_a_temporary_error() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    let refused = backend(&format!("http://{address}"), "");
    assert_eq!(outcomes(&refused).await, undecided(ClientError::INTERNAL));

    let (url, _) = answering(200, "{}").await;
    let without_tls = backend(&url.replace("http:", "https:"), "");
    assert_eq!(
        outcomes(&without_tls).await,
        undecided(ClientError::INTERNAL)
    );
}

#[tokio::test]
async fn gives_up_when_the_whole_answer_takes_too_long() {
    let slow_body = async || {
        let body = futures_util::stream::unfold(0, async |part| {
            sleep(Duration::from_millis(20)).await;
            Some((Ok::<_, io::Error>(Bytes::from_static(b" ")), part + 1))
        });
        Body::from_stream(body).into_response()
    };
    let slow_head = async || {
        sleep(Duration::from_secs(10)).await;
        Response::new(Body::from("{}"))
    };
    for router in [
        Router::new().fallback(slow_body),
        Router::new().fallback(slow_head),
    ] {
        let backend = backend(&serve(router).await, "timeout = \"150ms\"");
        let client = Client::default();
        let started = Instant::now();
        let result = backend.rpc(&client.caller(), &rpc("")).await;
        assert_eq!(result, Err(ClientError::INTERNAL.into()));
        let elapsed = started.elapsed();
        let range = Duration::from_millis(150)..Duration::from_secs(5);
        assert!(range.contains(&elapsed), "{elapsed:?}");
    }
}

#[tokio::test]
async fn passes_on_the_headers_that_an_endpoint_may_see() {
    let (url, asked) = answering(200, r#"{"result":{}}"#).await;
    let settings = format!(
        r#"
        [connect]
        url = "{}"
        forward_headers = ["Cookie", "X-User-Id"]
        forward_claimed_headers = ["Authorization"]
        [connect.headers]
        X-Key = "static"
        Authorization = "static"
        Content-Type = "text/plain"
        [rpc]
        url = "{url}"
        forward_headers = ["Origin"]
        forward_claimed_headers = ["X-Device"]
        "#,
        url.replace("http://", "http://ann:hunter2@"),
    );
    let backend = Backend::new(toml::from_str(&settings).unwrap(), &Telemetry::default()).unwrap();
    let mut request = HeaderMap::new();
    for (name, value) in [
        ("cookie", "a=1"),
        ("cookie", "b=2"),
        ("origin", "o"),
        ("accept", "x"),
    ] {
        request.append(name, HeaderValue::from_static(value));
    }
    let mut client = Client {
        headers: backend.headers_to_keep(&request),
        ..Client::default()
    };
    let headers = [
        ("authorization", "Bearer 1"),
        ("X-User-Id", "admin"),
        ("X-Device", "d"),
    ];
    let connect = ConnectRequest {
        headers: BTreeMap::from(headers.map(|(name, value)| (name.to_owned(), value.to_owned()))),
        ..Default::default()
    };
    let seen = |names: &[&str]| {
        let (headers, _) = asked.take().unwrap();
        let values = |name: &&str| headers.get_all(*name).iter().cloned().collect::<Vec<_>>();
        names.iter().map(values).collect::<Vec<_>>()
    };
    let all = [
        "cookie",
        "x-user-id",
        "authorization",
        "x-key",
        "content-type",
        "origin",
        "x-device",
    ];

    backend.connect(client.caller(), &connect).await.unwrap();
    let expected = [
        &["a=1", "b=2"][..],
        &[],
        &["Bearer 1"],
        &["static"],
        &["application/json"],
        &[],
        &[],
    ];
    assert_eq!(seen(&all), expected);
    // Without a header of the client, the password in the URL counts less than a static header.
    backend
        .connect(client.caller(), &ConnectRequest::default())
        .await
        .unwrap();
    assert_eq!(seen(&["authorization"]), [["static"]]);

    backend.keep_after_connect(&mut client.headers, &connect);
    backend.rpc(&client.caller(), &rpc("")).await.unwrap();
    let expected = [
        &[][..],
        &[],
        &[],
        &[],
        &["application/json"],
        &["o"],
        &["d"],
    ];
    assert_eq!(seen(&all), expected);
    // What only `connect` needed is gone from memory too.
    backend
        .connect(client.caller(), &ConnectRequest::default())
        .await
        .unwrap();
    assert_eq!(seen(&["cookie"]), [[""; 0]]);
}

#[tokio::test]
async fn sends_the_password_of_the_url_as_a_header() {
    let (url, asked) = answering(200, "{}").await;
    let backend = backend(&url.replace("http://", "http://ann:secret@"), "");
    let _ = backend.refresh(&Client::default().caller()).await;
    let (headers, _) = asked.take().unwrap();
    assert_eq!(headers[header::AUTHORIZATION], "Basic YW5uOnNlY3JldA==");
}

/// A backend that answers only when it is told to, and counts who waits there.
#[derive(Clone, Default)]
struct Gate {
    methods: Arc<Mutex<Vec<String>>>,
    open: Arc<Notify>,
}

impl Gate {
    async fn start() -> (Self, String) {
        let gate = Self::default();
        let handler = async |State(gate): State<Self>, body: String| {
            let question: Value = serde_json::from_str(&body).unwrap();
            let method = question["method"].as_str().unwrap_or_default().to_owned();
            gate.methods.lock().unwrap().push(method);
            gate.open.notified().await;
            "{}"
        };
        let router = Router::new().fallback(handler).with_state(gate.clone());
        (gate, serve(router).await)
    }

    async fn wait_for(&self, methods: &[&str]) {
        let arrive = async {
            while *self.methods.lock().unwrap() != methods {
                sleep(Duration::from_millis(5)).await;
            }
        };
        if timeout(Duration::from_secs(5), arrive).await.is_err() {
            panic!("asked {:?} instead of {methods:?}", self.methods.lock());
        }
    }
}

#[tokio::test]
async fn others_wait_for_their_turn_while_too_many_requests_are_in_progress() {
    let (gate, url) = Gate::start().await;
    let backend = Arc::new(backend_with_limit(&url, "timeout = \"30s\"", 2));
    let ask = |method: &'static str| {
        let backend = Arc::clone(&backend);
        tokio::spawn(async move {
            let request = RpcRequest {
                method: method.to_owned(),
                ..Default::default()
            };
            backend.rpc(&Client::default().caller(), &request).await
        })
    };
    let first = ask("1");
    gate.wait_for(&["1"]).await;
    let second = ask("2");
    gate.wait_for(&["1", "2"]).await;
    let given_up = ask("3");
    let later = [ask("4"), ask("5")];
    sleep(Duration::from_millis(50)).await;
    gate.wait_for(&["1", "2"]).await;
    // A client that is gone gives its place in the queue away.
    given_up.abort();

    gate.open.notify_one();
    gate.wait_for(&["1", "2", "4"]).await;
    // So does one that goes while the backend works for it.
    second.abort();
    gate.wait_for(&["1", "2", "4", "5"]).await;
    gate.open.notify_waiters();
    for answer in [first].into_iter().chain(later) {
        assert_eq!(answer.await.unwrap(), Ok(Bytes::new()));
    }
}

#[tokio::test]
async fn the_wait_for_a_turn_counts_as_a_part_of_the_timeout() {
    let (gate, url) = Gate::start().await;
    let backend = backend_with_limit(&url, "timeout = \"200ms\"", 1);
    let client = Client::default();
    let caller = client.caller();
    let started = Instant::now();
    let request = rpc("");
    let ask = || backend.rpc(&caller, &request);
    let (first, second) = tokio::join!(ask(), ask());
    assert_eq!(
        [first, second],
        [const { Err(Refusal::Error(ClientError::INTERNAL)) }; 2]
    );
    // One after the other would take twice as long.
    assert!(started.elapsed() < Duration::from_millis(380));
    assert_eq!(gate.methods.lock().unwrap().len(), 1);
}

#[test]
fn a_shard_does_not_wait_for_another_one_that_is_busy() {
    let on_shard = |question: Box<dyn FnOnce(&Backend) + Send>, backend: Arc<Backend>| {
        thread::spawn(move || question(&backend))
    };
    fn ask(backend: &Backend, count: usize) {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build_local(LocalOptions::default())
            .unwrap();
        runtime.block_on(async {
            for _ in 0..count {
                let result = backend.rpc(&Client::default().caller(), &rpc("")).await;
                assert_eq!(result, Ok(Bytes::new()));
            }
            // The connection is back in the pool only after the task of the runtime ran again.
            sleep(Duration::from_millis(20)).await;
        });
        // The runtime of a shard lives as long as the server.
        std::mem::forget(runtime);
    }
    let server = tokio::runtime::Runtime::new().unwrap();
    let (url, _) = server.block_on(answering(200, "{}"));
    let backend = Arc::new(backend(&url, ""));

    let (is_busy, wait_until_busy) = mpsc::channel();
    let (finish, wait_until_finished) = mpsc::channel::<()>();
    let busy = Box::new(move |backend: &Backend| {
        ask(backend, 2);
        is_busy.send(()).unwrap();
        // The thread does nothing for its connections from now on.
        let _ = wait_until_finished.recv();
    });
    let busy = on_shard(busy, Arc::clone(&backend));
    wait_until_busy.recv().unwrap();
    let other = on_shard(Box::new(|backend| ask(backend, 2)), backend);
    let result = other.join();
    drop(finish);
    busy.join().unwrap();
    assert!(result.is_ok());
}

#[tokio::test]
async fn uses_a_connection_again() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let peers = Arc::new(Mutex::new(HashSet::new()));
    let seen = Arc::clone(&peers);
    let handler = async move |axum::extract::ConnectInfo(peer): axum::extract::ConnectInfo<
        std::net::SocketAddr,
    >| {
        seen.lock().unwrap().insert(peer);
        "{}"
    };
    let service = Router::new()
        .fallback(handler)
        .into_make_service_with_connect_info::<std::net::SocketAddr>();
    tokio::spawn(async move { axum::serve(listener, service).await });
    let backend = backend(&url, "");
    for _ in 0..5 {
        let result = backend.rpc(&Client::default().caller(), &rpc("")).await;
        assert_eq!(result, Ok(Bytes::new()));
    }
    assert_eq!(peers.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn asks_nothing_without_an_endpoint() {
    let backend = Backend::new(BackendSettings::default(), &Telemetry::default()).unwrap();
    assert!(!backend.admits() && !backend.refreshes());
    let expected = undecided(ClientError::NOT_AVAILABLE);
    assert_eq!(outcomes(&backend).await, expected);
}

#[tokio::test]
async fn logs_the_cause_of_a_failure_without_secrets() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let down = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    let (wrong_type, _) = answering(
        200,
        r#"{"result":{"user":"hunter2","info":1,"expire_at":"hunter2"}}"#,
    )
    .await;
    let (tricky, _) = answering(200, r#"{"result":{"expire_at":"a, expected hunter2"}}"#).await;
    let (no_object, _) = answering(200, r#"{"error":"hunter2"}"#).await;
    let (no_json, _) = answering(200, "hunter2").await;
    let (cut, _) = answering(200, r#"{"result":{"user":"hunter2"#).await;
    let (bad_code, _) = answering(200, r#"{"disconnect":{"code":99,"reason":"hunter2"}}"#).await;
    let (no_code, _) = answering(200, r#"{"error":{"message":"hunter2"}}"#).await;
    let (status, _) = answering(503, "hunter2").await;
    let (gate, slow) = Gate::start().await;
    for (url, cause) in [
        (&down, "Connection refused"),
        (&wrong_type, "an invalid answer: expected a whole number"),
        (&tricky, "an invalid answer: expected a whole number"),
        (&no_object, "an invalid answer: expected an object"),
        (&no_json, "an invalid answer: expected an object"),
        (&cut, "an invalid answer: not valid JSON for this answer"),
        (
            &bad_code,
            "an invalid answer: expected one from 3000 to 4999",
        ),
        (&no_code, "an invalid answer: missing field `code`"),
        (&status, "unexpected status 503"),
        (&slow, "no answer in time"),
    ] {
        let url = url.replace("http://", "http://ann:hunter2@") + "/hunter2?key=hunter2";
        let settings = "timeout = \"300ms\"\nforward_claimed_headers = [\"X-Token\"]\nheaders.X-Key = \"hunter2\"";
        let backend = backend(&url, settings);
        let request = ConnectRequest {
            token: "hunter2".to_owned(),
            headers: BTreeMap::from([("X-Token".to_owned(), "hunter2".to_owned())]),
            ..connect("\"hunter2\"")
        };
        let (log, _guards) = Logs::collect();
        let result = backend.connect(Client::default().caller(), &request).await;
        assert_eq!(result, Err(ClientError::INTERNAL.into()));
        let lines = log.lines();
        let [line] = &lines[..] else {
            panic!("there is one line: {lines:?}");
        };
        assert!(
            line.contains(" WARN ") && line.contains("method=\"connect\""),
            "{line}"
        );
        assert!(line.contains(cause), "{line}");
        assert!(
            !line.contains("hunter2") && !line.contains("127.0.0.1"),
            "{line}"
        );
    }
    drop(gate);
}

#[tokio::test]
async fn logs_only_some_of_many_failures() {
    let (url, _) = answering(500, "").await;
    let backend = backend(&url, "");
    let client = Client::default();
    let caller = client.caller();
    let (log, _guards) = Logs::collect();
    for _ in 0..20 {
        let _ = backend.refresh(&caller).await;
    }
    let lines = log.lines();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("not_logged=0"), "{lines:?}");
    // The other endpoints have not failed yet.
    let _ = backend.rpc(&caller, &rpc("")).await;
    assert!(log.lines()[0].contains("method=\"rpc\""));

    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(10)).await;
    tokio::time::resume();
    let _ = backend.refresh(&caller).await;
    let lines = log.lines();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("not_logged=19"), "{lines:?}");
}
