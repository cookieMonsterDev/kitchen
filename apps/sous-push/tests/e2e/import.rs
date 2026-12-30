//! The import of devices from Firebase, by the API and by the command.

use std::process::Output;

use serde_json::{Value, json};

use crate::{
    sim::behaviour::{Answer, Behaviour, Rule, Service},
    support::{
        ANN, Api, BOB, apns_token, device_path, fcm_token, ipad, list, message_to, start_server,
        text, user_path, with,
    },
};

const PATH: &str = "/v1/apps/shop/devices/import";

fn row(number: u32, user: &str, platform: &str) -> Value {
    json!({ "token": fcm_token(number), "user": user, "platform": platform })
}

async fn import(api: &Api, body: Value) -> Value {
    api.post(PATH, &body).await.expect(200)
}

async fn topics(api: &Api, user: &str) -> Vec<String> {
    let path = format!("{}/topics", user_path(user));
    let topics = api.get(&path).await.expect(200);
    let topics = list(&topics["topics"]).iter();
    let names = topics.map(|topic| {
        assert!(topic["device"].is_null(), "of the user: {topic}");
        text(&topic["topic"]).to_owned()
    });
    names.collect()
}

fn denied() -> Answer {
    let message = "Permission 'cloudmessaging.topicSubscriptions.list' denied on resource.";
    let error = json!({ "code": 403, "message": message, "status": "PERMISSION_DENIED" });
    Answer::new(403).json(&json!({ "error": error }))
}

fn printed(output: &Output) -> (String, String) {
    let text = |bytes: &[u8]| String::from_utf8(bytes.to_vec()).unwrap();
    (text(&output.stdout), text(&output.stderr))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_repeat_sends_nothing_twice() {
    let (_database, providers, _receiver, server) = start_server().await;
    let api = server.api();
    let rows = json!([
        row(1, ANN, "android"),
        row(2, BOB, "ios"),
        row(3, BOB, "pager")
    ]);

    let first = import(&api, json!({ "rows": rows })).await;
    assert_eq!(
        (&first["imported"], &first["known"]),
        (&json!(2), &json!(0))
    );
    let invalid = list(&first["invalid"]);
    assert_eq!(invalid.len(), 1);
    assert_eq!(invalid[0]["row"], 2);
    assert_eq!(invalid[0]["code"], "invalid_request");
    let second = import(&api, json!({ "rows": rows })).await;
    assert_eq!(
        (&second["imported"], &second["known"]),
        (&json!(0), &json!(2))
    );

    for (user, token) in [(ANN, fcm_token(1)), (BOB, fcm_token(2))] {
        let id = api.send(&message_to(user)).await;
        assert_eq!(api.finished(&id).await["status"], "accepted");
        let pushes = providers.accepted_of(&id);
        assert_eq!(pushes.len(), 1);
        assert_eq!(pushes[0].device, token);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_old_file_does_not_replace_a_newer_registration() {
    let (_database, _providers, _receiver, server) = start_server().await;
    let api = server.api();
    let own = json!({
        "platform": "android",
        "address": { "fcm": { "token": fcm_token(1) } },
        "app_version": "4.0.0",
    });
    api.register(ANN, "phone", &own).await;

    // The phone belonged to somebody else when the file was made.
    let old = with(row(1, BOB, "android"), json!({ "app_version": "3.0.0" }));
    let answer = import(&api, json!({ "rows": [old] })).await;

    assert_eq!(answer["known"], 1);
    let device = api.device(ANN, "phone").await.expect(200);
    assert_eq!(device["app_version"], "4.0.0");
    assert!(device["removed"].is_null(), "{device}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_iphone_gets_one_message_before_and_after_its_app_registers() {
    let (_database, providers, _receiver, server) = start_server().await;
    let api = server.api();
    import(&api, json!({ "rows": [row(1, ANN, "ios")] })).await;

    let id = api.send(&message_to(ANN)).await;
    api.finished(&id).await;
    let pushes = providers.accepted_of(&id);
    assert_eq!(pushes.len(), 1);
    assert_eq!(pushes[0].service, Service::Fcm);

    let device = with(ipad(1), json!({ "replaces": fcm_token(1) }));
    api.register(ANN, "own-id", &device).await;
    let id = api.send(&message_to(ANN)).await;
    api.finished(&id).await;
    let pushes = providers.accepted_of(&id);
    assert_eq!(pushes.len(), 1);
    assert_eq!(pushes[0].service, Service::Apns);
    assert_eq!(pushes[0].device, apns_token(1));

    // Not even a repeat of the file brings the old address back.
    let answer = import(&api, json!({ "rows": [row(1, ANN, "ios")] })).await;
    assert_eq!(answer["known"], 1);
    let id = api.send(&message_to(ANN)).await;
    api.finished(&id).await;
    assert_eq!(providers.accepted_of(&id).len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reads_all_pages_of_topics() {
    let (_database, providers, _receiver, server) = start_server().await;
    let api = server.api();
    let topics_of = |names: &[&str]| names.iter().map(|name| (*name).to_owned()).collect();
    providers.behave(Behaviour {
        topics: [
            (fcm_token(1), topics_of(&["alerts", "news", "sport"])),
            (fcm_token(2), topics_of(&[&"x".repeat(65)])),
        ]
        .into(),
        topics_per_page: 2,
        rules: vec![
            Rule::answer(Service::FcmTopics, Answer::new(503)).times(1),
            Rule::answer(Service::FcmTopics, Answer::new(404)).device(fcm_token(3)),
        ],
        ..Behaviour::default()
    });
    let own = with(row(1, ANN, "android"), json!({ "topics": ["own"] }));
    let rows = json!([own, row(2, BOB, "android"), row(3, BOB, "android")]);

    let answer = import(&api, json!({ "rows": rows, "read_topics": true })).await;

    assert_eq!(answer["imported"], 1);
    let invalid = list(&answer["invalid"]).iter();
    let codes: Vec<_> = invalid
        .map(|row| (&row["row"], text(&row["code"])))
        .collect();
    let expected = [(&json!(1), "invalid_request"), (&json!(2), "device_gone")];
    assert_eq!(codes, expected);
    assert_eq!(topics(&api, ANN).await, ["alerts", "news", "own", "sport"]);
    let asked = providers.requests(Service::FcmTopics).len();
    assert_eq!(asked, 5, "one of them twice, and two pages");

    // Google is not asked about a device that is here.
    import(
        &api,
        json!({ "rows": [row(1, ANN, "android")], "read_topics": true }),
    )
    .await;
    assert_eq!(providers.requests(Service::FcmTopics).len(), asked);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn says_which_role_the_service_account_needs() {
    let (_database, providers, _receiver, server) = start_server().await;
    let api = server.api();
    providers.follow([Rule::answer(Service::FcmTopics, denied())]);
    let rows = json!([row(1, ANN, "android")]);

    let body = json!({ "rows": rows, "read_topics": true });
    let message = api
        .post(PATH, &body)
        .await
        .refused(409, "credentials_refused");
    assert!(message.contains("Firebase Cloud Messaging API Admin"));
    assert!(list(&api.user(ANN).await["devices"]).is_empty());

    // Without the topics, no other role is needed.
    let answer = import(&api, json!({ "rows": rows })).await;
    assert_eq!(answer["imported"], 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_command_stops_in_the_middle_and_goes_on() {
    let (_database, providers, _receiver, server) = start_server().await;
    let api = server.api();
    let mut file = String::from("user,token,platform\n");
    for number in 1..=250 {
        let token = fcm_token(number);
        file.push_str(&format!("{ANN}-{number},{token},android\n"));
    }
    file.push_str(&format!("{BOB},{},pager\n", fcm_token(251)));
    providers.follow([Rule::answer(Service::FcmTopics, denied()).device(fcm_token(230))]);

    let stopped = server.import(&["--read-topics"], &file);

    let (output, errors) = printed(&stopped);
    assert!(!stopped.status.success());
    let progress = "200 imported, 0 known, 0 invalid; the next line is 202\n";
    assert_eq!(output, progress);
    assert!(errors.contains("go on with --from-line 202: "), "{errors}");
    assert!(errors.contains("credentials_refused"), "{errors}");

    providers.behave(Behaviour::default());
    let rest = server.import(&["--read-topics", "--from-line", "202"], &file);
    let (output, errors) = printed(&rest);
    assert!(rest.status.success(), "{errors}");
    assert_eq!(output, "done: 50 imported, 0 known, 1 invalid\n");
    assert!(errors.starts_with("line 252: invalid_request: platform must be"));

    // The whole file again changes nothing.
    let again = server.import(&[], &file);
    let (output, _) = printed(&again);
    assert_eq!(output, "done: 0 imported, 250 known, 1 invalid\n");
    let last = format!("{ANN}-250");
    let devices = &api.user(&last).await["devices"];
    let id = text(&list(devices)[0]["id"]);
    api.get(&device_path(&last, id)).await.expect(200);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_command_reads_json_lines() {
    let (_database, _providers, _receiver, server) = start_server().await;
    let row = with(row(1, ANN, "android"), json!({ "topics": ["news"] }));
    let output = server.import(&[], &format!("{row}\nnot-json\n"));
    let (output, errors) = printed(&output);
    assert_eq!(output, "done: 1 imported, 0 known, 1 invalid\n");
    assert_eq!(errors, "line 2: malformed_row: the line is not JSON\n");
    assert_eq!(topics(&server.api(), ANN).await, ["news"]);
}
