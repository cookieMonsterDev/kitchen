use bytes::Bytes;
use http::{Request, Response};
use jiff::Timestamp;
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde_json::{Value, json};

use super::{
    CREDENTIALS,
    client::{Client, header, json as body_of, request, rs256},
    notes, simulator,
};
use crate::sim::{
    behaviour::{Behaviour, Limits},
    credentials::{CLIENT_EMAIL, PROJECT_ID, SERVICE_ACCOUNT_KEY_ID, TOKEN_URL},
};

const SCOPE: &str = "https://www.googleapis.com/auth/firebase.messaging";

fn login(url: &str, changes: Value) -> Request<Bytes> {
    let now = Timestamp::now().as_second();
    let mut claims = json!({
        "iss": CLIENT_EMAIL,
        "scope": SCOPE,
        "aud": TOKEN_URL,
        "iat": now,
        "exp": now + 3600,
    });
    let changes = changes.as_object().unwrap().clone();
    claims.as_object_mut().unwrap().extend(changes);
    let header = json!({ "alg": "RS256", "typ": "JWT", "kid": SERVICE_ACCOUNT_KEY_ID });
    let assertion = rs256(&CREDENTIALS.service_account_key, &header, &claims);
    let grant = "urn:ietf:params:oauth:grant-type:jwt-bearer";
    let grant = utf8_percent_encode(grant, NON_ALPHANUMERIC);
    request(url, "/token")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(format!("grant_type={grant}&assertion={assertion}").into())
        .unwrap()
}

#[test]
fn service_account_file_has_what_a_login_needs() {
    let file: Value = serde_json::from_str(&CREDENTIALS.service_account_file()).unwrap();
    assert_eq!(file["client_email"], CLIENT_EMAIL);
    assert_eq!(file["project_id"], PROJECT_ID);
    assert_eq!(file["token_uri"], TOKEN_URL);
    let key = file["private_key"].as_str().unwrap();
    assert!(key.starts_with("-----BEGIN PRIVATE KEY-----"));
}

struct Sender {
    client: Client,
    url: String,
    access_token: String,
}

impl Sender {
    async fn new(url: &str) -> Self {
        let client = Client::connect(url).await;
        let answer = client.send(login(url, json!({}))).await.unwrap();
        let access_token = body_of(&answer)["access_token"]
            .as_str()
            .unwrap()
            .to_owned();
        Self {
            client,
            url: url.to_owned(),
            access_token,
        }
    }

    async fn send_to(&self, project: &str, body: &Value) -> Response<Bytes> {
        let request = request(&self.url, &format!("/v1/projects/{project}/messages:send"))
            .header("authorization", format!("Bearer {}", self.access_token))
            .header("content-type", "application/json")
            .body(body.to_string().into())
            .unwrap();
        self.client.send(request).await.unwrap()
    }

    async fn send(&self, body: &Value) -> Response<Bytes> {
        self.send_to(PROJECT_ID, body).await
    }
}

fn message(changes: Value) -> Value {
    let mut message = json!({
        "token": "device:1",
        "notification": { "title": "Hello" },
        "data": { "order": "1042" },
        "android": { "priority": "HIGH", "ttl": "3600s", "notification": { "tag": "a" } },
    });
    let fields = message.as_object_mut().unwrap();
    for (name, value) in changes.as_object().unwrap() {
        fields.insert(name.clone(), value.clone());
    }
    fields.retain(|_, value| !value.is_null());
    json!({ "message": message })
}

#[tokio::test]
async fn logs_in_with_an_assertion_of_the_service_account() {
    let (simulator, local) = simulator(Behaviour::default()).await;
    let client = Client::connect(&local.fcm).await;

    let several = format!("https://www.googleapis.com/auth/datastore {SCOPE}");
    for claims in [json!({}), json!({ "scope": several })] {
        let answer = client.send(login(&local.fcm, claims)).await.unwrap();
        assert_eq!(answer.status(), 200);
        let answer = body_of(&answer);
        assert_eq!(answer["access_token"].as_str().unwrap().len(), 1024);
        assert_eq!(answer["expires_in"], 3599);
        assert_eq!(answer["token_type"], "Bearer");
    }
    assert_eq!(notes(&simulator), [""; 0]);
}

#[tokio::test]
async fn refuses_wrong_assertions() {
    let (_simulator, local) = simulator(Behaviour::default()).await;
    let client = Client::connect(&local.fcm).await;
    let now = Timestamp::now().as_second();
    let cases = [
        (json!({ "iss": "other@example.com" }), "invalid_grant"),
        (
            json!({ "scope": "https://www.googleapis.com/auth/drive" }),
            "invalid_scope",
        ),
        (json!({ "aud": "https://127.0.0.1/token" }), "invalid_grant"),
        (json!({ "exp": now + 7200 }), "invalid_grant"),
        (
            json!({ "iat": now - 7200, "exp": now - 3600 }),
            "invalid_grant",
        ),
        (json!({ "exp": null }), "invalid_grant"),
    ];
    for (claims, error) in cases {
        let answer = client.send(login(&local.fcm, claims.clone())).await;
        let answer = answer.unwrap();
        assert_eq!(answer.status(), 400, "{claims}");
        assert_eq!(body_of(&answer)["error"], error, "{claims}");
    }
    let other_key = login(&local.fcm, json!({})).map(|body| {
        let mut body = body.to_vec();
        let last = body.len() - 10;
        body[last] = if body[last] == b'A' { b'B' } else { b'A' };
        body.into()
    });
    let answer = client.send(other_key).await.unwrap();
    assert_eq!(
        body_of(&answer)["error_description"],
        "Invalid JWT Signature."
    );
}

#[tokio::test]
async fn accepts_a_correct_message() {
    let (simulator, local) = simulator(Behaviour::default()).await;
    let sender = Sender::new(&local.fcm).await;

    let answer = sender.send(&message(json!({}))).await;

    assert_eq!(answer.status(), 200);
    let name = body_of(&answer)["name"].as_str().unwrap().to_owned();
    assert!(
        name.starts_with("projects/shop-example/messages/0:"),
        "{name}"
    );
    let requests = simulator.records().requests();
    assert_eq!(requests.last().unwrap().device, "device:1");
    assert_eq!(notes(&simulator), [""; 0]);
}

#[tokio::test]
async fn refuses_wrong_messages_with_the_right_kind_of_detail() {
    let (simulator, local) = simulator(Behaviour::default()).await;
    let sender = Sender::new(&local.fcm).await;
    let long = "a".repeat(4096);

    let fcm = "type.googleapis.com/google.firebase.fcm.v1.FcmError";
    let bad_request = "type.googleapis.com/google.rpc.BadRequest";
    let android = |field: &str, value: Value| {
        let mut android = json!({ "priority": "HIGH" });
        android[field] = value;
        json!({ "android": android })
    };
    let cases = [
        (json!({ "token": null }), fcm),
        (json!({ "fid": "cA1b2C3d4E5f6G7h8I9j0K" }), bad_request),
        (json!({ "token": null, "fid": "old:token" }), fcm),
        (json!({ "data": { "count": 1 } }), bad_request),
        (json!({ "data": { "from": "a" } }), fcm),
        (json!({ "data": { "google_id": "a" } }), fcm),
        (json!({ "data": { "gcm.id": "a" } }), fcm),
        (json!({ "data": { "text": long } }), fcm),
        (json!({ "sound": "a" }), bad_request),
        (json!({ "notification": { "subtitle": "a" } }), bad_request),
        (json!({ "android_v2": {} }), fcm),
        (android("ttl", json!("3600")), bad_request),
        (android("ttl", json!("2419201s")), bad_request),
        (android("ttl", json!(3600)), bad_request),
        (android("priority", json!("URGENT")), bad_request),
        (
            android("notification", json!({ "category": "a" })),
            bad_request,
        ),
    ];
    for (changes, kind) in cases {
        let answer = sender.send(&message(changes.clone())).await;
        assert_eq!(answer.status(), 400, "{changes}");
        let error = &body_of(&answer)["error"];
        assert_eq!(error["status"], "INVALID_ARGUMENT", "{changes}");
        assert_eq!(error["details"][0]["@type"], kind, "{changes}");
        assert_eq!(notes(&simulator).len(), 1, "{changes}");
    }
}

#[tokio::test]
async fn errors_before_fcm_have_no_detail_of_fcm() {
    let (simulator, local) = simulator(Behaviour::default()).await;
    let mut sender = Sender::new(&local.fcm).await;

    let other_project = sender.send_to("other", &message(json!({}))).await;
    assert_eq!(other_project.status(), 403);
    assert_eq!(body_of(&other_project)["error"]["details"], Value::Null);

    simulator.forget_access_tokens();
    let forgotten = sender.send(&message(json!({}))).await;
    assert_eq!(forgotten.status(), 401);
    assert_eq!(body_of(&forgotten)["error"]["status"], "UNAUTHENTICATED");
    assert_eq!(body_of(&forgotten)["error"]["details"], Value::Null);

    sender.access_token.clear();
    assert_eq!(sender.send(&message(json!({}))).await.status(), 401);
}

#[tokio::test]
async fn access_tokens_end() {
    let behaviour = Behaviour {
        access_token_seconds: 0,
        ..Behaviour::default()
    };
    let (_simulator, local) = simulator(behaviour).await;
    let sender = Sender::new(&local.fcm).await;

    assert_eq!(sender.send(&message(json!({}))).await.status(), 401);
}

#[tokio::test]
async fn quotas_of_a_device_and_of_the_project_differ() {
    let behaviour = Behaviour {
        limits: Limits {
            project_per_minute: Some(4),
            device_per_minute: Some(2),
            retry_after_seconds: Some(30),
        },
        ..Behaviour::default()
    };
    let (simulator, local) = simulator(behaviour).await;
    let sender = Sender::new(&local.fcm).await;

    let first = message(json!({}));
    assert_eq!(sender.send(&first).await.status(), 200);
    assert_eq!(sender.send(&first).await.status(), 200);
    let device = sender.send(&first).await;
    let other_device = sender.send(&message(json!({ "token": "device:2" }))).await;
    let project = sender.send(&message(json!({ "token": "device:3" }))).await;

    assert_eq!(device.status(), 429);
    let error = &body_of(&device)["error"];
    assert_eq!(error["message"], "Device quota exceeded.");
    assert_eq!(error["details"][0]["errorCode"], "QUOTA_EXCEEDED");
    assert_eq!(other_device.status(), 200);
    assert_eq!(project.status(), 429);
    assert_eq!(header(&project, "retry-after"), "30");
    assert_eq!(body_of(&project)["error"]["details"], Value::Null);
    assert_eq!(notes(&simulator), [""; 0], "a quota is no mistake");
}

#[tokio::test]
async fn devices_that_are_gone_are_unregistered() {
    let behaviour = Behaviour {
        gone_share: 1.0,
        ..Behaviour::default()
    };
    let (_simulator, local) = simulator(behaviour).await;
    let answer = Sender::new(&local.fcm)
        .await
        .send(&message(json!({})))
        .await;

    assert_eq!(answer.status(), 404);
    let detail = &body_of(&answer)["error"]["details"][0];
    assert_eq!(detail["errorCode"], "UNREGISTERED");
}

#[tokio::test]
async fn reads_messages_for_apple_devices() {
    let (simulator, local) = simulator(Behaviour::default()).await;
    let sender = Sender::new(&local.fcm).await;
    let apns = json!({
        "headers": { "apns-priority": "10" },
        "payload": { "aps": { "alert": "a" }, "sous_push": { "id": "msg_1" } },
    });

    let changes = json!({ "android": null, "notification": null, "data": null, "apns": apns });
    assert_eq!(sender.send(&message(changes)).await.status(), 200);
    let common = json!({
        "notification": { "title": "a" },
        "data": { "sous_push": "{\"id\":\"msg_2\"}" },
        "apns": { "payload": { "aps": {} } },
    });
    assert_eq!(sender.send(&message(common)).await.status(), 200);

    let requests = simulator.records().requests();
    let ids: Vec<_> = requests
        .iter()
        .filter_map(|request| request.message_id.as_deref())
        .collect();
    assert_eq!(ids, ["msg_1", "msg_2"]);
    assert_eq!(notes(&simulator), [""; 0]);

    let nothing = json!({ "notification": null, "apns": { "payload": { "aps": {} } } });
    assert_eq!(sender.send(&message(nothing)).await.status(), 200);
    assert_eq!(
        notes(&simulator),
        ["a push of the type alert that shows nothing"]
    );
}

#[tokio::test]
async fn lists_the_topics_of_a_device_in_pages() {
    let topics = ["news", "sport", "weather"].map(str::to_owned);
    let behaviour = Behaviour {
        topics: [("device:1".to_owned(), topics.to_vec())].into(),
        topics_per_page: 2,
        ..Behaviour::default()
    };
    let (simulator, local) = simulator(behaviour).await;
    let sender = Sender::new(&local.fcm).await;
    let ask = async |project: &str, device: &str, query: &str| {
        let path = format!("/v1/projects/{project}/registrations/{device}/topicSubscriptions");
        let request = request(&local.fcm, &format!("{path}{query}"))
            .method("GET")
            .header("authorization", format!("Bearer {}", sender.access_token))
            .body(Bytes::new())
            .unwrap();
        sender.client.send(request).await.unwrap()
    };
    let names = |page: &Value| {
        let topics = page["topicSubscriptions"].as_array().unwrap();
        let names = topics.iter().map(|topic| topic["topicName"].clone());
        names.collect::<Vec<_>>()
    };

    let first = body_of(&ask(PROJECT_ID, "device%3A1", "?pageSize=2000").await);
    assert_eq!(names(&first), ["news", "sport"]);
    let second = ask(PROJECT_ID, "device%3A1", "?pageToken=2").await;
    assert_eq!(names(&body_of(&second)), ["weather"]);
    assert_eq!(body_of(&second)["nextPageToken"], Value::Null);
    let nothing = ask(PROJECT_ID, "device%3A2", "").await;
    assert_eq!(body_of(&nothing), json!({}));
    assert_eq!(notes(&simulator), [""; 0]);
    assert_eq!(simulator.records().counts().accepted, 0, "it is no push");

    for (project, query, status) in [
        ("other", "", 403),
        (PROJECT_ID, "?pageSize=2001", 400),
        (PROJECT_ID, "?pageSize=many", 400),
    ] {
        let answer = ask(project, "device%3A1", query).await;
        assert_eq!(answer.status(), status, "{project} {query}");
        assert_eq!(notes(&simulator).len(), 1, "{project} {query}");
    }
}
