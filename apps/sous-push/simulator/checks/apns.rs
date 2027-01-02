use std::{sync::LazyLock, time::Duration};

use bytes::Bytes;
use http::Request;
use jiff::Timestamp;
use serde_json::{Value, json};
use tokio::time::{sleep, timeout};

use super::{
    CREDENTIALS,
    client::{Client, es256, header, json as body_of, request},
    notes, simulator,
};
use crate::sim::{
    behaviour::Behaviour,
    credentials::{PRODUCTION_KEY_ID, SANDBOX_KEY_ID, TEAM_ID, TOPICS},
};

const DEVICE: &str = "/3/device/0a1b2c3d";

type Headers<'a> = &'a [(&'a str, &'a str)];

/// A path, changed headers and a body, and the status and the reason of the answer.
type Case<'a> = (&'a str, Headers<'a>, &'a str, u16, &'a str);

fn token_of(key_id: &str, team_id: &str, age_seconds: i64) -> String {
    let key = match key_id {
        SANDBOX_KEY_ID => &CREDENTIALS.sandbox_key,
        _ => &CREDENTIALS.production_key,
    };
    let issued_at = Timestamp::now().as_second() - age_seconds;
    es256(
        key,
        &json!({ "alg": "ES256", "kid": key_id }),
        &json!({ "iss": team_id, "iat": issued_at }),
    )
}

/// The same one each time, because a connection may not get many new ones.
static AUTHORIZATION: LazyLock<String> =
    LazyLock::new(|| format!("bearer {}", token_of(PRODUCTION_KEY_ID, TEAM_ID, 60)));

/// A correct push, except for these headers. An empty value takes a header away.
fn push(url: &str, path: &str, changes: &[(&str, &str)], body: &str) -> Request<Bytes> {
    let mut headers = vec![
        ("authorization", AUTHORIZATION.as_str()),
        ("apns-topic", TOPICS[0]),
        ("apns-push-type", "alert"),
        ("apns-priority", "10"),
        ("apns-expiration", "1900000000"),
    ];
    headers.retain(|(name, _)| changes.iter().all(|(changed, _)| name != changed));
    headers.extend(changes.iter().filter(|(_, value)| !value.is_empty()));
    let mut builder = request(url, path);
    for (name, value) in headers {
        builder = builder.header(name, value);
    }
    builder.body(Bytes::from(body.to_owned())).unwrap()
}

fn alert() -> String {
    json!({ "aps": { "alert": { "title": "Hello" } } }).to_string()
}

#[tokio::test]
async fn accepts_a_correct_push_with_its_id() {
    let (simulator, local) = simulator(Behaviour::default()).await;
    let client = Client::connect(&local.apns).await;
    let id = "123e4567-e89b-12d3-a456-42661440000a";

    let sent = push(&local.apns, DEVICE, &[("apns-id", id)], &alert());
    let answer = client.send(sent).await.unwrap();

    assert_eq!(answer.status(), 200);
    assert_eq!(header(&answer, "apns-id"), id);
    assert!(!answer.headers().contains_key("apns-unique-id"));
    assert!(answer.body().is_empty());
    let [recorded] = &simulator.records().requests()[..] else {
        panic!("one request was sent");
    };
    assert_eq!(recorded.device, "0a1b2c3d");
    assert_eq!(recorded.content["aps"]["alert"]["title"], "Hello");
    assert_eq!(recorded.header("apns-priority"), Some("10"));
    assert_eq!(notes(&simulator), [""; 0]);
}

#[tokio::test]
async fn answers_wrong_requests_as_apple_documents_it() {
    let (simulator, local) = simulator(Behaviour::default()).await;
    let client = Client::connect(&local.apns).await;
    let long = format!("{{\"aps\":{{\"alert\":\"{}\"}}}}", "a".repeat(4096));
    let long_id = "a".repeat(65);
    let alert = alert();
    let silent = json!({ "aps": { "content-available": 1 } }).to_string();
    let activity = format!("{}.push-type.liveactivity", TOPICS[0]);

    #[rustfmt::skip]
    let cases: [Case; 22] = [
        ("/3/other", &[], &alert, 404, "BadPath"),
        ("/3/device/", &[], &alert, 400, "MissingDeviceToken"),
        ("/3/device/no-hex", &[], &alert, 400, "BadDeviceToken"),
        ("/3/device/abc", &[], &alert, 400, "BadDeviceToken"),
        (DEVICE, &[("apns-topic", "")], &alert, 400, "MissingTopic"),
        (DEVICE, &[("apns-topic", "com.example.other")], &alert, 400, "TopicDisallowed"),
        (DEVICE, &[("apns-topic", &activity)], &alert, 400, "TopicDisallowed"),
        (DEVICE, &[("apns-push-type", "liveactivity")], &alert, 400, "BadTopic"),
        (DEVICE, &[("apns-push-type", "news")], &alert, 400, "InvalidPushType"),
        (DEVICE, &[("apns-id", "123E4567-E89B-12D3-A456-42661440000A")], &alert, 400, "BadMessageId"),
        (DEVICE, &[("apns-expiration", "soon")], &alert, 400, "BadExpirationDate"),
        (DEVICE, &[("apns-expiration", "1900000000000")], &alert, 400, "BadExpirationDate"),
        (DEVICE, &[("apns-priority", "7")], &alert, 400, "BadPriority"),
        (DEVICE, &[("apns-push-type", "background")], &silent, 400, "BadPriority"),
        (DEVICE, &[("apns-collapse-id", &long_id)], &alert, 400, "BadCollapseId"),
        (DEVICE, &[("apns-collapse-id", "a"), ("apns-collapse-id", "b")], &alert, 400, "DuplicateHeaders"),
        (DEVICE, &[], "", 400, "PayloadEmpty"),
        (DEVICE, &[], &long, 413, "PayloadTooLarge"),
        (DEVICE, &[("authorization", "")], &alert, 403, "MissingProviderToken"),
        (DEVICE, &[("authorization", "bearer a.b.c")], &alert, 403, "InvalidProviderToken"),
        (DEVICE, &[("authorization", &format!("bearer {}", token_of(PRODUCTION_KEY_ID, "TEAM000000", 0)))], &alert, 403, "InvalidProviderToken"),
        (DEVICE, &[("authorization", &format!("bearer {}", token_of(SANDBOX_KEY_ID, TEAM_ID, 0)))], &alert, 403, "BadEnvironmentKeyIdInToken"),
    ];
    for (path, headers, body, status, reason) in cases {
        let answer = client.send(push(&local.apns, path, headers, body)).await;
        let answer = answer.unwrap();
        assert_eq!(
            body_of(&answer),
            json!({ "reason": reason }),
            "{path} {headers:?}"
        );
        assert_eq!(answer.status(), status, "{reason}");
        assert!(answer.headers().contains_key("apns-id"), "{reason}");
        assert_eq!(notes(&simulator), [format!("answered {status} {reason}")]);
    }
    let answer = client.send(
        Request::get(format!("{}{DEVICE}", local.apns))
            .header("authorization", AUTHORIZATION.as_str())
            .body(Bytes::new())
            .unwrap(),
    );
    assert_eq!(answer.await.unwrap().status(), 405);
}

#[tokio::test]
async fn refuses_tokens_that_are_too_old() {
    let (_simulator, local) = simulator(Behaviour::default()).await;
    let client = Client::connect(&local.apns).await;
    let authorization = format!("bearer {}", token_of(PRODUCTION_KEY_ID, TEAM_ID, 3700));

    let sent = push(
        &local.apns,
        DEVICE,
        &[("authorization", &authorization)],
        &alert(),
    );
    let answer = client.send(sent).await.unwrap();

    assert_eq!(answer.status(), 403);
    assert_eq!(body_of(&answer)["reason"], "ExpiredProviderToken");
}

#[tokio::test]
async fn allows_one_new_token_in_twenty_minutes() {
    let (_simulator, local) = simulator(Behaviour::default()).await;
    let client = Client::connect(&local.apns).await;
    let tokens = [10, 20, 30].map(|age| {
        let token = token_of(PRODUCTION_KEY_ID, TEAM_ID, age);
        format!("bearer {token}")
    });

    let mut statuses = Vec::new();
    for index in [0, 1, 0, 2, 1] {
        let headers = [("authorization", tokens[index].as_str())];
        let sent = push(&local.apns, DEVICE, &headers, &alert());
        statuses.push(client.send(sent).await.unwrap().status().as_u16());
    }

    assert_eq!(statuses, [200, 200, 200, 429, 200]);
}

#[tokio::test]
async fn sandbox_has_its_own_key_and_names_each_notification() {
    let (_simulator, local) = simulator(Behaviour::default()).await;
    let client = Client::connect(&local.apns_sandbox).await;
    let url = &local.apns_sandbox;
    let authorization = format!("bearer {}", token_of(SANDBOX_KEY_ID, TEAM_ID, 0));

    let wrong = client.send(push(url, DEVICE, &[], &alert())).await.unwrap();
    let headers = [("authorization", authorization.as_str())];
    let right = client.send(push(url, DEVICE, &headers, &alert())).await;

    assert_eq!(body_of(&wrong)["reason"], "BadEnvironmentKeyIdInToken");
    let right = right.unwrap();
    assert_eq!(right.status(), 200);
    assert!(right.headers().contains_key("apns-unique-id"));
}

#[tokio::test]
async fn allows_more_streams_after_the_first_valid_token() {
    let behaviour = Behaviour {
        streams: 50,
        ..Behaviour::default()
    };
    let (_simulator, local) = simulator(behaviour).await;
    let client = Client::connect(&local.apns).await;
    let unauthorized = push(&local.apns, DEVICE, &[("authorization", "")], &alert());
    client.send(unauthorized).await.unwrap();
    sleep(Duration::from_millis(20)).await;
    assert_eq!(client.streams(), 1);

    let sent = push(&local.apns, DEVICE, &[], &alert());
    assert_eq!(client.send(sent).await.unwrap().status(), 200);

    let has_grown = async {
        while client.streams() != 50 {
            sleep(Duration::from_millis(1)).await;
        }
    };
    timeout(Duration::from_secs(10), has_grown).await.unwrap();
    let sent = push(&local.apns, DEVICE, &[], &alert());
    assert_eq!(client.send(sent).await.unwrap().status(), 200);
}

#[tokio::test]
async fn notes_what_apple_does_not_refuse() {
    let (simulator, local) = simulator(Behaviour::default()).await;
    let client = Client::connect(&local.apns).await;
    let cases: [(Headers, Value, &str); 5] = [
        (
            &[("apns-push-type", "")],
            json!({ "alert": "a" }),
            "no apns-push-type",
        ),
        (&[], json!({ "badge": "1" }), "a wrong value of aps.badge"),
        (
            &[],
            json!({ "alert": "a", "id": 1 }),
            "the unknown key aps.id",
        ),
        (
            &[],
            json!({ "content-available": 1 }),
            "a push of the type alert that shows nothing",
        ),
        (
            &[("apns-badge", "1")],
            json!({ "alert": "a" }),
            "the unknown header apns-badge",
        ),
    ];
    for (headers, aps, note) in cases {
        let body = json!({ "aps": aps }).to_string();
        let answer = client.send(push(&local.apns, DEVICE, headers, &body)).await;
        assert_eq!(answer.unwrap().status(), 200, "{note}");
        assert_eq!(notes(&simulator), [note]);
    }
}

#[tokio::test]
async fn records_raw_bytes_and_checks_sealed_envelope_helpers() {
    use crate::sim::subscription::Subscription;

    let (simulator, local) = simulator(Behaviour::default()).await;
    let client = Client::connect(&local.apns).await;

    // Missing mutable-content on a sealed alert push is noted by the simulator.
    let without_mutable = json!({
        "aps": { "alert": { "body": "New message" } },
        "sous_push": { "id": "msg_01", "sealed": "opaque-envelope" },
    })
    .to_string();
    let answer = client
        .send(push(&local.apns, DEVICE, &[], &without_mutable))
        .await;
    assert_eq!(answer.unwrap().status(), 200);
    assert_eq!(
        notes(&simulator),
        ["sealed without aps.mutable-content = 1"]
    );

    // Valid sealed payload with mutable-content = 1 records raw bytes and extracts sealed blob.
    let with_mutable = json!({
        "aps": { "alert": { "body": "New message" }, "mutable-content": 1 },
        "sous_push": { "id": "msg_02", "sealed": "opaque-envelope-v2" },
    })
    .to_string();
    let answer = client
        .send(push(&local.apns, DEVICE, &[], &with_mutable))
        .await;
    assert_eq!(answer.unwrap().status(), 200);
    assert!(notes(&simulator).is_empty());

    let recorded = simulator.records().requests().pop().unwrap();
    assert_eq!(
        recorded.sealed_envelope().as_deref(),
        Some("opaque-envelope-v2")
    );
    assert!(recorded.contains_raw_bytes(b"opaque-envelope-v2"));
    assert!(!recorded.contains_raw_bytes(b"plaintext-not-present"));
    assert!(recorded.decrypt_envelope(Subscription(1)).is_none());
}
