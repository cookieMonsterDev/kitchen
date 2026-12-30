use std::{
    net::{Ipv4Addr, SocketAddr},
    sync::Arc,
    time::{Duration, Instant},
};

use bytes::Bytes;
use h2::{Error, Reason};
use http::{Request, Response};
use jiff::Timestamp;
use serde_json::{Value, json};
use tokio::{join, time::timeout};

use super::{
    CREDENTIALS,
    client::{Client, es256, json as body_of, request},
    notes, outcomes, simulator,
};
use crate::sim::{
    Place, Simulator,
    behaviour::{Answer, Behaviour, Ending, Matching, Rule, Service},
    credentials::{PRODUCTION_KEY_ID, TEAM_ID, TOPICS},
    record::{Keep, Outcome},
};

/// Tokens that only differ in their signature would count as new ones.
struct Sender {
    client: Client,
    url: String,
    authorization: String,
}

impl Sender {
    async fn new(url: &str) -> Self {
        Self::with(Client::connect(url).await, url)
    }

    fn with(client: Client, url: &str) -> Self {
        let claims = json!({ "iss": TEAM_ID, "iat": Timestamp::now().as_second() });
        let header = json!({ "alg": "ES256", "kid": PRODUCTION_KEY_ID });
        let token = es256(&CREDENTIALS.production_key, &header, &claims);
        Self {
            client,
            url: url.to_owned(),
            authorization: format!("bearer {token}"),
        }
    }

    fn push(&self, device: &str, payload: &Value) -> Request<Bytes> {
        request(&self.url, &format!("/3/device/{device}"))
            .header("authorization", &self.authorization)
            .header("apns-topic", TOPICS[0])
            .header("apns-push-type", "alert")
            .body(payload.to_string().into())
            .unwrap()
    }

    async fn send(&self, device: &str) -> Result<Response<Bytes>, Error> {
        let payload = json!({ "aps": { "alert": "a" } });
        self.client.send(self.push(device, &payload)).await
    }

    async fn status(&self, device: &str) -> u16 {
        self.send(device).await.unwrap().status().as_u16()
    }
}

fn with(rules: Vec<Rule>) -> Behaviour {
    Behaviour {
        rules,
        ..Behaviour::default()
    }
}

fn unavailable() -> Answer {
    Answer::new(503).json(&json!({ "reason": "ServiceUnavailable" }))
}

#[tokio::test]
async fn rules_answer_as_often_as_they_say() {
    let rules = vec![
        Rule::answer(Service::Fcm, Answer::new(500)),
        Rule::answer(Service::Apns, unavailable())
            .device("aa")
            .times(2),
        Rule::answer(Service::Apns, Answer::new(500)).device("bb"),
    ];
    let (simulator, local) = simulator(with(rules)).await;
    let sender = Sender::new(&local.apns).await;

    let mut statuses = Vec::new();
    for device in ["aa", "bb", "aa", "aa", "bb", "cc"] {
        statuses.push(sender.status(device).await);
    }

    assert_eq!(statuses, [503, 500, 503, 200, 500, 200]);
    let counts = simulator.records().counts();
    assert_eq!(counts.requests, 6);
    assert_eq!(counts.accepted, 2);
    assert_eq!(counts.answers, [(200, 2), (500, 2), (503, 2)].into());
    assert_eq!(
        notes(&simulator),
        [""; 0],
        "a rule is no mistake of the client"
    );
}

#[tokio::test]
async fn shares_of_requests_and_devices_are_the_same_in_each_run() {
    let share = |matching| Rule {
        matching,
        ..Rule::answer(Service::Apns, unavailable())
    };
    let (_simulator, local) = simulator(with(vec![share(Matching::ShareOfRequests(0.25))])).await;
    let sender = Sender::new(&local.apns).await;
    let mut statuses = Vec::new();
    for _ in 0..8 {
        statuses.push(sender.status("aa").await);
    }
    assert_eq!(statuses, [200, 200, 200, 503, 200, 200, 200, 503]);

    let mut runs = Vec::new();
    for _ in 0..2 {
        let rules = with(vec![share(Matching::ShareOfDevices(0.5))]);
        let (_simulator, local) = super::simulator(rules).await;
        let sender = Sender::new(&local.apns).await;
        let mut refused = Vec::new();
        for device in 10..50 {
            if sender.status(&device.to_string()).await == 503 {
                refused.push(device);
            }
        }
        runs.push(refused);
    }
    assert_eq!(runs[0], runs[1]);
    assert!((10..30).contains(&runs[0].len()), "{:?}", runs[0]);
}

#[tokio::test]
async fn devices_that_are_gone_have_the_time_of_apple() {
    let behaviour = Behaviour {
        gone_share: 1.0,
        ..Behaviour::default()
    };
    let (_simulator, local) = simulator(behaviour).await;
    let answer = Sender::new(&local.apns).await.send("aa").await.unwrap();

    assert_eq!(answer.status(), 410);
    let body = body_of(&answer);
    assert_eq!(body["reason"], "Unregistered");
    let age = Timestamp::now().as_millisecond() - body["timestamp"].as_i64().unwrap();
    assert!((0..60_000).contains(&age), "{age}");
}

#[tokio::test]
async fn goodbye_names_the_last_stream_and_the_reason() {
    let goodbye = Ending::GoAway {
        text: r#"{"reason":"Shutdown"}"#.into(),
        answer: None,
    };
    let rule = Rule::new(Service::Apns, goodbye).device("bb");
    let (simulator, local) = simulator(with(vec![rule])).await;
    let sender = Sender::new(&local.apns).await;

    assert_eq!(sender.status("aa").await, 200);
    let error = sender.send("bb").await.unwrap_err();

    assert!(error.is_remote(), "{error}");
    assert!(error.is_go_away() || error.reason() == Some(Reason::REFUSED_STREAM));
    assert_eq!(
        outcomes(&simulator),
        [Outcome::Answered(200), Outcome::NotProcessed]
    );
    let closed = timeout(Duration::from_secs(10), sender.client.closed());
    let _ = closed.await.expect("the server ends the connection");
}

#[tokio::test]
async fn goodbye_can_come_with_an_answer() {
    let goodbye = Ending::GoAway {
        text: r#"{"reason":"Shutdown"}"#.into(),
        answer: Some(Answer::new(503).json(&json!({ "reason": "Shutdown" }))),
    };
    let (simulator, local) = simulator(with(vec![Rule::new(Service::Apns, goodbye)])).await;
    let sender = Sender::new(&local.apns).await;

    let answer = sender.send("aa").await.unwrap();

    assert_eq!(answer.status(), 503);
    assert_eq!(outcomes(&simulator), [Outcome::Answered(503)]);
    let closed = timeout(Duration::from_secs(10), sender.client.closed());
    let _ = closed.await.expect("the server ends the connection");
}

#[tokio::test]
async fn requests_can_stay_without_an_answer() {
    let rule = |device: &str, ending| Rule::new(Service::Apns, ending).device(device);
    let rules = vec![
        rule("aa", Ending::Refuse),
        rule("bb", Ending::Reset),
        rule("cc", Ending::Silence),
        rule("dd", Ending::Close),
    ];
    let (simulator, local) = simulator(with(rules)).await;
    let sender = Sender::new(&local.apns).await;

    let refused = sender.send("aa").await.unwrap_err();
    assert_eq!(refused.reason(), Some(Reason::REFUSED_STREAM));
    let reset = sender.send("bb").await.unwrap_err();
    assert_eq!(reset.reason(), Some(Reason::INTERNAL_ERROR));
    let silence = timeout(Duration::from_millis(50), sender.send("cc")).await;
    assert!(silence.is_err());
    let closed = sender.send("dd").await.unwrap_err();
    assert!(closed.is_io(), "{closed}");

    let expected = [
        Outcome::NotProcessed,
        Outcome::NoAnswer,
        Outcome::NoAnswer,
        Outcome::NoAnswer,
    ];
    assert_eq!(outcomes(&simulator), expected);
}

#[tokio::test]
async fn bad_tokens_end_a_connection() {
    let bad = Answer::new(400).json(&json!({ "reason": "BadDeviceToken" }));
    let behaviour = Behaviour {
        bad_tokens_per_connection: Some(2),
        ..with(vec![Rule::answer(Service::Apns, bad)])
    };
    let (_simulator, local) = simulator(behaviour).await;
    let sender = Sender::new(&local.apns).await;

    assert_eq!(sender.status("aa").await, 400);
    assert_eq!(sender.status("bb").await, 400);
    let closed = timeout(Duration::from_secs(10), sender.client.closed());
    let _ = closed.await.expect("the server ends the connection");
}

#[tokio::test]
async fn answers_can_take_time() {
    let behaviour = Behaviour {
        delay_ms: 60..=80,
        ..Behaviour::default()
    };
    let (_simulator, local) = simulator(behaviour).await;
    let sender = Sender::new(&local.apns).await;
    sender.status("aa").await;

    let start = Instant::now();
    join!(sender.status("bb"), sender.status("cc"));

    let elapsed = start.elapsed();
    assert!(elapsed >= Duration::from_millis(60), "{elapsed:?}");
}

#[tokio::test]
async fn messages_are_counted_by_their_id_and_device() {
    let (simulator, local) = simulator(Behaviour::default()).await;
    let sender = Sender::new(&local.apns).await;
    let due_us = Timestamp::now().as_microsecond() - 5_000;
    let payload = |id: &str| {
        json!({
            "aps": { "alert": "a" },
            "sous_push": { "id": id },
            "bench": format!("steady.{due_us}.1"),
        })
    };
    for (device, id) in [
        ("aa", "msg_1"),
        ("aa", "msg_1"),
        ("bb", "msg_1"),
        ("aa", "msg_2"),
    ] {
        let push = sender.push(device, &payload(id));
        assert_eq!(sender.client.send(push).await.unwrap().status(), 200);
    }

    let counts = simulator.records().counts();
    assert_eq!((counts.accepted, counts.different), (4, 3));
    let latency = &counts.latencies["steady"];
    assert_eq!(latency.count, 4);
    assert!(latency.p50_us >= 4_990, "{latency:?}");

    let [first, ..] = &simulator.records().requests()[..] else {
        panic!("four requests were sent");
    };
    assert_eq!(first.message_id.as_deref(), Some("msg_1"));
    simulator.records().clear();
    assert_eq!(simulator.records().counts().requests, 0);
}

#[tokio::test]
async fn names_of_the_real_services_lead_to_the_simulated_ones() {
    let credentials = Arc::clone(&CREDENTIALS);
    let mut simulator = Simulator::new(credentials, Behaviour::default(), Keep::First(1));
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
    let address = simulator.listen(address, Place::All).await.unwrap();
    let address = address.to_string();

    let apns = Client::connect_to(&address, "api.push.apple.com").await;
    let apns = Sender::with(apns, "https://api.push.apple.com");
    assert_eq!(apns.status("aa").await, 200);
    assert_eq!(apns.status("bb").await, 200);
    let fcm = Client::connect_to(&address, "fcm.googleapis.com").await;
    let sent = request("https://fcm.googleapis.com", "/v1/projects/a/messages:send");
    let answer = fcm.send(sent.body(Bytes::new()).unwrap()).await.unwrap();
    assert_eq!(answer.status(), 401);
    let mozilla = "updates.push.services.mozilla.com";
    let web_push = Client::connect_to(&address, mozilla).await;
    let sent = request(&format!("https://{mozilla}"), "/wpush/v2/unknown");
    let answer = web_push.send(sent.body(Bytes::new()).unwrap()).await;
    assert_eq!(body_of(&answer.unwrap())["errno"], 102);

    let [kept] = &simulator.records().requests()[..] else {
        panic!("only the first request is kept");
    };
    assert!(kept.is_accepted());
    assert_eq!(kept.authority, "api.push.apple.com");
    let counts = simulator.records().counts();
    assert_eq!((counts.requests, counts.connections), (4, 3));
}
