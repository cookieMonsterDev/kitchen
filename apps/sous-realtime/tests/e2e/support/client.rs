use std::collections::VecDeque;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::{net::TcpStream, time::timeout};
use tokio_tungstenite::{
    WebSocketStream, client_async,
    tungstenite::{Message, protocol::CloseFrame},
};

use super::PATIENCE;

/// A client that speaks JSON over WebSocket and shows exactly what the server sends.
pub struct Client {
    pub stream: WebSocketStream<TcpStream>,
    received: VecDeque<Value>,
    last_id: u32,
}

impl Client {
    /// Opens a connection without sending anything.
    pub async fn open(address: &str) -> Self {
        let stream = TcpStream::connect(address).await.unwrap();
        Self::open_on(stream, address).await
    }

    pub async fn open_on(stream: TcpStream, address: &str) -> Self {
        let url = format!("ws://{address}/connection/websocket");
        let (stream, _) = client_async(url, stream).await.unwrap();
        Self {
            stream,
            received: VecDeque::new(),
            last_id: 0,
        }
    }

    /// Opens a connection and sends `connect`.
    pub async fn connect(address: &str) -> Self {
        let mut client = Self::open(address).await;
        let reply = client.call("connect", json!({})).await;
        assert!(reply["connect"]["client"].is_string(), "{reply}");
        client
    }

    pub async fn subscribe(&mut self, channel: &str) {
        let reply = self.call("subscribe", json!({ "channel": channel })).await;
        assert!(reply["subscribe"].is_object(), "{reply}");
    }

    /// Sends a command and returns its reply. Pushes that arrive before it are kept.
    pub async fn call(&mut self, method: &str, request: Value) -> Value {
        self.last_id += 1;
        let id = self.last_id;
        self.send(json!({ "id": id, method: request })).await;
        let mut pushes = VecDeque::new();
        loop {
            let message = self.next().await;
            if message["id"] == id {
                pushes.append(&mut self.received);
                self.received = pushes;
                return message;
            }
            pushes.push_back(message);
        }
    }

    pub async fn send(&mut self, command: Value) {
        self.send_text(command.to_string()).await;
    }

    pub async fn send_text(&mut self, text: impl Into<String>) {
        let message = Message::text(text.into());
        self.stream.send(message).await.unwrap();
    }

    /// The next message of the server, whatever it is.
    pub async fn next(&mut self) -> Value {
        loop {
            if let Some(message) = self.received.pop_front() {
                return message;
            }
            match self.next_frame().await {
                Message::Text(text) => {
                    let messages = text.lines().map(|line| serde_json::from_str(line).unwrap());
                    self.received.extend(messages);
                }
                other => panic!("expected a message, got {other:?}"),
            }
        }
    }

    /// The channel and data of the next publication.
    pub async fn publication(&mut self) -> (String, Value) {
        let message = self.next().await;
        let push = &message["push"];
        assert!(push["pub"].is_object(), "{message}");
        let channel = push["channel"].as_str().unwrap().to_owned();
        (channel, push["pub"]["data"].clone())
    }

    /// Reads until the server closes the connection, and returns the code and the reason.
    pub async fn closed(&mut self) -> (u16, String) {
        loop {
            if let Message::Close(frame) = self.next_frame().await {
                let CloseFrame { code, reason } = frame.expect("the server sends a code");
                return (code.into(), reason.to_string());
            }
        }
    }

    async fn next_frame(&mut self) -> Message {
        let frame = timeout(PATIENCE, self.stream.next()).await;
        let frame = frame.expect("the server sends something");
        frame.expect("the connection is open").unwrap()
    }
}
