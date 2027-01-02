//! Contents and addresses stay where they are needed. The output of the servers is searched at the end
//! of each test.

use serde_json::json;

use crate::support::{ANN, BOB, CONTENT_MARKER, android, ipad, message_to, start_server, with};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn finished_messages_leave_no_content_in_the_database() {
    let (database, providers, receiver, server) = start_server().await;
    let api = server.api();
    api.register(ANN, "phone", &ipad(1)).await;
    api.register(ANN, "tablet", &android(1)).await;
    api.register(ANN, "browser", &providers.browser(1)).await;
    let data = json!({ "note": CONTENT_MARKER });
    let message = with(
        message_to(ANN),
        json!({ "data": data, "replace_key": CONTENT_MARKER, "to": { "users": [ANN, BOB] } }),
    );

    let id = api.send(&message).await;
    api.finished(&id).await;
    let failed = api.send(&message_to(BOB)).await;
    receiver.event_of(&failed, "message.failed").await;

    let Some(rows) = database.rows().await else {
        eprintln!("skipped, because the file of a container is out of reach");
        return;
    };
    let forbidden = [
        CONTENT_MARKER.to_owned(),
        "facade".to_owned(),
        "/device-".to_owned(),
    ];
    let hexadecimal = forbidden.each_ref().map(hex::encode);
    for (table, row) in rows.iter().filter(|(table, _)| *table != "devices") {
        let texts = forbidden.iter().chain(&hexadecimal);
        let leak = texts.into_iter().find(|text| row.contains(text.as_str()));
        assert_eq!(leak, None, "{table}: {row}");
    }
    assert!(rows.iter().any(|(table, _)| *table == "deliveries"));
}
