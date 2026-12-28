use std::{collections::VecDeque, time::Duration};

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::{net::TcpStream, time::timeout};
use tokio_tungstenite::{
    WebSocketStream, client_async,
    tungstenite::{Message, protocol::CloseFrame},
};

use super::{PATIENCE, token};

/// A client that speaks JSON over WebSocket and shows exactly what the server sends.
pub struct Client {
    pub stream: WebSocketStream<TcpStream>,
    /// How long it waits for a message that should come.
    pub patience: Duration,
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
            patience: PATIENCE,
            received: VecDeque::new(),
            last_id: 0,
        }
    }

    /// Opens a connection and sends `connect`.
    pub async fn connect(address: &str) -> Self {
        Self::connect_with(address, json!({})).await.0
    }

    /// Connects as this user, with a token.
    pub async fn connect_as(address: &str, user: &str) -> Self {
        let token = token(&json!({ "sub": user }));
        Self::connect_with(address, json!({ "token": token }))
            .await
            .0
    }

    /// Opens a connection and sends this `connect`. Also returns the result.
    pub async fn connect_with(address: &str, connect: Value) -> (Self, Value) {
        let mut client = Self::open(address).await;
        let mut reply = client.call("connect", connect).await;
        assert!(reply["connect"]["client"].is_string(), "{reply}");
        (client, reply["connect"].take())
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

    /// Sends a command that must work, and returns its result.
    pub async fn result(&mut self, method: &str, request: Value) -> Value {
        let mut reply = self.call(method, request).await;
        assert!(reply[method].is_object(), "{method}: {reply}");
        reply[method].take()
    }

    /// Sends a command, and returns its result or the code of the error.
    pub async fn try_result(&mut self, method: &str, request: Value) -> Result<Value, u64> {
        let mut reply = self.call(method, request).await;
        match reply["error"]["code"].as_u64() {
            Some(code) => Err(code),
            None => Ok(reply[method].take()),
        }
    }

    /// Sends a command that must fail, and returns the code of the error.
    pub async fn error(&mut self, method: &str, request: Value) -> u64 {
        let reply = self.call(method, request).await;
        let code = reply["error"]["code"].as_u64();
        code.unwrap_or_else(|| panic!("{method}: {reply}"))
    }

    /// Calls an RPC method. Returns its data, or the code of the error.
    pub async fn rpc(&mut self, method: &str, data: Value) -> Result<Value, u64> {
        let request = json!({ "method": method, "data": data });
        let mut result = self.try_result("rpc", request).await?;
        Ok(result["data"].take())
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
        let message = self.next_or_closed().await;
        message.unwrap_or_else(|reason| panic!("the server closed the connection: {reason:?}"))
    }

    /// The next message, or the code and the reason with which the server closes the connection.
    pub async fn next_or_closed(&mut self) -> Result<Value, (u16, String)> {
        loop {
            if let Some(message) = self.received.pop_front() {
                return Ok(message);
            }
            match self.next_frame().await {
                Message::Text(text) => {
                    let messages = text.lines().map(|line| serde_json::from_str(line).unwrap());
                    self.received.extend(messages);
                }
                Message::Close(frame) => {
                    let CloseFrame { code, reason } = frame.expect("the server sends a code");
                    return Err((code.into(), reason.to_string()));
                }
                other => panic!("expected a message, got {other:?}"),
            }
        }
    }

    /// The next message, which must be a push.
    pub async fn push(&mut self) -> Value {
        let mut message = self.next().await;
        assert!(message["push"].is_object(), "{message}");
        message["push"].take()
    }

    /// The channel and data of the next publication.
    pub async fn publication(&mut self) -> (String, Value) {
        let push = self.push().await;
        assert!(push["pub"].is_object(), "{push}");
        let channel = push["channel"].as_str().unwrap().to_owned();
        (channel, push["pub"]["data"].clone())
    }

    /// Reads until the server closes the connection, and returns the code and the reason.
    pub async fn closed(&mut self) -> (u16, String) {
        loop {
            if let Err(reason) = self.next_or_closed().await {
                return reason;
            }
        }
    }

    async fn next_frame(&mut self) -> Message {
        let frame = timeout(self.patience, self.stream.next()).await;
        let frame = frame.expect("the server sends something");
        frame.expect("the connection is open").unwrap()
    }
}
