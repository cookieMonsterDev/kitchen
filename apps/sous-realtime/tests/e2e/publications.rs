//! Subscriptions, and how publications reach them.

use futures_util::{
    SinkExt, StreamExt,
    future::{join, join_all},
};
use serde_json::json;
use tokio_tungstenite::{
    connect_async,
    tungstenite::{Message, client::IntoClientRequest},
};

use crate::support::{API_KEY, CONTENT_MARKER, Client, ServerConfig};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscribers_get_every_publication_in_order() {
    const COUNT: usize = 500;
    let server = ServerConfig::new().start().await;
    let mut subscribers = Vec::new();
    for _ in 0..12 {
        let mut client = Client::connect(server.address()).await;
        client.subscribe("news").await;
        subscribers.push(client);
    }
    let mut other = Client::connect(server.address()).await;
    other.subscribe("weather").await;

    for number in 0..COUNT {
        let data = json!({ "number": number, "text": CONTENT_MARKER });
        let answer = server
            .call("publish", json!({ "channel": "news", "data": data }))
            .await;
        assert_eq!(answer, json!({ "result": {} }));
    }
    for client in &mut subscribers {
        for number in 0..COUNT {
            let (channel, data) = client.publication().await;
            assert_eq!(
                (channel.as_str(), &data["number"]),
                ("news", &json!(number))
            );
        }
    }

    // It got none of them.
    let publication = json!({ "channel": "weather", "data": "sunny" });
    server.call("publish", publication).await;
    let expected = ("weather".to_owned(), json!("sunny"));
    assert_eq!(other.publication().await, expected);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_publishes_to_others_and_itself() {
    let server = ServerConfig::new().start().await;
    let mut sender = Client::open(server.address()).await;
    let reply = sender.call("connect", json!({})).await;
    let mut receiver = Client::connect(server.address()).await;
    sender.subscribe("chat").await;
    receiver.subscribe("chat").await;

    let publication = json!({ "channel": "chat", "data": { "text": "hi\nthere" } });
    let answer = sender.call("publish", publication).await;
    assert_eq!(answer, json!({ "id": 3, "publish": {} }));
    for client in [&mut sender, &mut receiver] {
        let push = client.next().await["push"].take();
        assert_eq!(push["pub"]["data"], json!({ "text": "hi\nthere" }));
        assert_eq!(push["pub"]["info"]["client"], reply["connect"]["client"]);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_broadcast_reaches_every_channel_that_can_exist() {
    let server = ServerConfig::new().start().await;
    let mut clients = Vec::new();
    for channel in ["news", "weather"] {
        let mut client = Client::connect(server.address()).await;
        client.subscribe(channel).await;
        clients.push((channel, client));
    }
    let data = json!({ "text": CONTENT_MARKER });
    let broadcast = json!({ "channels": ["news", "unknown:1", "weather"], "data": data });
    let result = server.result("broadcast", broadcast).await;
    let responses = result["responses"].as_array().unwrap();
    assert_eq!(responses.len(), 3);
    assert_eq!(responses[0], json!({ "result": {} }));
    assert_eq!(responses[1]["error"]["code"], 102, "{result}");
    assert_eq!(responses[2], json!({ "result": {} }));
    for (channel, client) in &mut clients {
        let expected = ((*channel).to_owned(), data.clone());
        assert_eq!(client.publication().await, expected);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_arrives_after_unsubscribing() {
    let server = ServerConfig::new().start().await;
    let mut client = Client::connect(server.address()).await;
    client.subscribe("news").await;
    let reply = client.call("subscribe", json!({ "channel": "news" })).await;
    assert_eq!(reply["error"]["code"], 105, "{reply}");

    let reply = client
        .call("unsubscribe", json!({ "channel": "news" }))
        .await;
    assert!(reply["unsubscribe"].is_object(), "{reply}");
    client.subscribe("weather").await;
    for channel in ["news", "weather"] {
        let publication = json!({ "channel": channel, "data": channel });
        server.call("publish", publication).await;
    }
    assert_eq!(client.publication().await.0, "weather");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_namespace_decides_who_may_do_what() {
    let server = ServerConfig::new().start().await;
    let mut client = Client::connect(server.address()).await;
    for (method, channel, code) in [
        ("subscribe", "closed:1", 103),
        ("publish", "closed:1", 103),
        ("subscribe", "unknown:1", 102),
        ("subscribe", &"a".repeat(256), 107),
    ] {
        let request = json!({ "channel": channel, "data": 1 });
        let reply = client.call(method, request).await;
        assert_eq!(reply["error"]["code"], code, "{method} {channel}: {reply}");
    }
    for (channel, code) in [("unknown:1", 102), ("", 107)] {
        let publication = json!({ "channel": channel, "data": 1 });
        let answer = server.call("publish", publication).await;
        assert_eq!(answer["error"]["code"], code, "{answer}");
    }
    client.send(json!({ "id": 9, "subscribe": {} })).await;
    assert_eq!(client.closed().await, (3501, "bad request".to_owned()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_gets_a_limited_number_of_ordinary_subscriptions() {
    let server = ServerConfig::new().start().await;
    let mut client = Client::connect(server.address()).await;
    // The protocol has other types, for features that do not exist here.
    let other_type = json!({ "channel": "news", "type": 1, "data": 1 });
    for method in ["subscribe", "publish"] {
        let reply = client.call(method, other_type.clone()).await;
        assert_eq!(reply["error"]["code"], 103, "{reply}");
    }

    for number in 0..128 {
        client.subscribe(&format!("news-{number}")).await;
    }
    let one_more = json!({ "channel": "news" });
    let reply = client.call("subscribe", one_more).await;
    assert_eq!(reply["error"]["code"], 106, "{reply}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_api_needs_a_key() {
    let server = ServerConfig::new().start().await;
    let publication = json!({ "channel": "news", "data": 1 });
    for key in [None, Some("hunter2")] {
        let mut request = server.request("publish", publication.clone());
        if let Some(key) = key {
            request = request.header("X-API-Key", key);
        }
        assert_eq!(request.send().await.unwrap().status(), 401);
    }

    let authorization = format!("apikey {API_KEY}");
    for (request, status) in [(publication, 200), (json!({ "channel": 1 }), 400)] {
        let request = server.request("publish", request);
        let request = request.header("Authorization", &authorization);
        assert_eq!(request.send().await.unwrap().status(), status);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn protobuf_and_json_clients_share_a_channel() {
    let server = ServerConfig::new().start().await;
    let url = format!("ws://{}/connection/websocket", server.address());
    let mut request = url.into_client_request().unwrap();
    let protocol = "centrifuge-protobuf".parse().unwrap();
    request
        .headers_mut()
        .insert("sec-websocket-protocol", protocol);
    let (mut binary, response) = connect_async(request).await.unwrap();
    assert_eq!(
        response.headers()["sec-websocket-protocol"],
        "centrifuge-protobuf"
    );
    // The commands `{ id: 1, connect: {} }` and `{ id: 2, subscribe: { channel: "news" } }`,
    // each with its length in front of it, in one frame.
    let commands = b"\x04\x08\x01\x22\x00\x0a\x08\x02\x2a\x06\x0a\x04news";
    let commands = Message::binary(commands.to_vec());
    binary.send(commands).await.unwrap();

    let mut text = Client::connect(server.address()).await;
    text.subscribe("news").await;
    // `{ id: 2, subscribe: {} }` arrives before a publication.
    let mut received = Vec::new();
    while !received.ends_with(b"\x04\x08\x02\x32\x00") {
        let frame = binary.next().await.unwrap().unwrap();
        received.extend_from_slice(&frame.into_data());
    }
    server
        .call("publish", json!({ "channel": "news", "data": [1] }))
        .await;
    // `{ push: { channel: "news", pub: { data: "[1]" } } }`
    let frame = binary.next().await.unwrap().unwrap();
    assert_eq!(
        &frame.into_data()[..],
        b"\x0f\x22\x0d\x12\x04news\x22\x05\x22\x03[1]"
    );
    assert_eq!(text.publication().await.1, json!([1]));

    // `{ id: 3, publish: { channel: "news", data: "\xff" } }` cannot be sent to the other client.
    let command = b"\x0d\x08\x03\x3a\x09\x0a\x04news\x12\x01\xff";
    binary
        .send(Message::binary(command.to_vec()))
        .await
        .unwrap();
    let frame = binary.next().await.unwrap().unwrap();
    // `{ id: 3, error: { code: 107, message: "bad request" } }`
    let refusal = b"\x13\x08\x03\x12\x0f\x08\x6b\x12\x0bbad request";
    assert_eq!(&frame.into_data()[..], refusal);
    text.subscribe("weather").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_client_is_told_to_reconnect_and_delays_nobody() {
    let server = ServerConfig::new().start().await;
    let mut slow = Client::connect(server.address()).await;
    slow.subscribe("news").await;
    let mut quick = Client::connect(server.address()).await;
    quick.subscribe("news").await;

    let text = "x".repeat(50_000);
    let mut number = 0;
    // The server does not wait long until a client that it gave up reads the reason.
    while server.count_subscribers("news").await == 2 {
        assert!(number < 1000, "nobody was too slow");
        let data = json!({ "number": number, "text": text });
        let publication = json!({ "channel": "news", "data": data });
        server.call("publish", publication).await;
        assert_eq!(quick.publication().await.1["number"], number);
        number += 1;
    }
    // It reads now, because the server does not wait for long until it has read the reason.
    assert_eq!(slow.closed().await, (3008, "slow".to_owned()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clients_that_read_get_more_at_once_than_may_wait_for_them() {
    /// A little more than 1 MiB together with their size.
    const COUNT: usize = 18;
    let server = ServerConfig::new().start().await;
    let mut reader = Client::connect(server.address()).await;
    reader.subscribe("news").await;
    let mut senders = Vec::new();
    for _ in 0..COUNT {
        senders.push(Client::connect(server.address()).await);
    }
    let text = "x".repeat(60_000);
    let publication = json!({ "channel": "news", "data": text });
    let sent = senders
        .iter_mut()
        .map(|sender| sender.call("publish", publication.clone()));
    let (_, ()) = join(join_all(sent), async {
        for _ in 0..COUNT {
            assert_eq!(reader.publication().await.1, text);
        }
    })
    .await;

    // The limit is about what waits already, so one large message arrives too.
    let large = "x".repeat(1_500_000);
    let publication = json!({ "channel": "news", "data": large });
    server.call("publish", publication).await;
    assert_eq!(reader.publication().await.1, large);
}
