use std::{
    convert::Infallible,
    fmt::Write,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::{net::TcpStream, select, sync::Notify, task::JoinHandle, time::sleep};
use tokio_tungstenite::{WebSocketStream, client_async, tungstenite};

use super::{PATIENCE, Server, token};

/// A publication whose data is a number.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Message {
    /// Empty without a history, and the offset is zero then.
    pub epoch: String,
    pub offset: u64,
    pub number: u64,
}

/// What a client learns about a channel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    Subscribed,
    Message(Message),
    /// The server says that messages may be missing here.
    Gap,
}

/// A client that comes back after every interruption, like the SDKs, and then goes on after the last
/// message that it got. It fails when a message is missing and the server has not said so.
pub struct Reader {
    events: Arc<Mutex<Vec<Event>>>,
    cut: Arc<Notify>,
    task: JoinHandle<Infallible>,
}

impl Reader {
    /// Uses the servers in turns, from the first one, and waits for the subscription.
    pub async fn start(servers: &[&Server], channel: &str) -> Self {
        let events = Arc::default();
        let cut = Arc::new(Notify::new());
        let state = State {
            addresses: servers
                .iter()
                .map(|server| server.address().to_owned())
                .collect(),
            channel: channel.to_owned(),
            position: None,
            events: Arc::clone(&events),
        };
        let task = tokio::spawn(state.run(Arc::clone(&cut)));
        let mut reader = Self { events, cut, task };
        let is_subscribed = |events: &[Event]| events.contains(&Event::Subscribed);
        reader.wait_for("a subscription", is_subscribed).await;
        reader
    }

    /// Cuts the connection without a word, wherever the client is.
    pub fn cut(&self) {
        self.cut.notify_one();
    }

    pub fn events(&self) -> Vec<Event> {
        self.events.lock().unwrap().clone()
    }

    pub fn messages(&self) -> Vec<Message> {
        let messages = self.events().into_iter().filter_map(|event| match event {
            Event::Message(message) => Some(message),
            _ => None,
        });
        messages.collect()
    }

    pub fn numbers(&self) -> Vec<u64> {
        let messages = self.messages().into_iter();
        messages.map(|message| message.number).collect()
    }

    pub fn count(&self, event: &Event) -> usize {
        let events = self.events.lock().unwrap();
        events.iter().filter(|other| *other == event).count()
    }

    /// Checks that the client got every message of a channel with a history, without being told
    /// anything.
    pub fn assert_has_everything(&self, published: &[Message]) {
        assert_eq!(self.messages(), published);
        assert_eq!(self.count(&Event::Gap), 0);
    }

    /// Waits until the client has learned that it may have missed something.
    pub async fn learns_of_gap(&mut self) {
        let is_told = |events: &[Event]| events.contains(&Event::Gap);
        self.wait_for("a word about the gap", is_told).await;
    }

    /// Waits until the client has this number.
    pub async fn read_until(&mut self, number: u64) {
        let what = format!("the message {number}");
        let is_last = |events: &[Event]| {
            let mut latest = events.iter().rev();
            latest.any(|event| matches!(event, Event::Message(message) if message.number == number))
        };
        self.wait_for(&what, is_last).await;
    }

    pub async fn wait_for(&mut self, what: &str, is_true: impl Fn(&[Event]) -> bool) {
        let deadline = Instant::now() + PATIENCE;
        while !is_true(&self.events.lock().unwrap()) {
            if self.task.is_finished() {
                match (&mut self.task).await {
                    Err(error) => std::panic::resume_unwind(error.into_panic()),
                    Ok(never) => match never {},
                }
            }
            assert!(
                Instant::now() < deadline,
                "still not: {what}, after {}",
                summary(&self.events())
            );
            sleep(Duration::from_millis(10)).await;
        }
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// The last events, because there can be thousands.
fn summary(events: &[Event]) -> String {
    let mut text = format!("{} events, at last", events.len());
    for event in &events[events.len().saturating_sub(5)..] {
        write!(text, " {event:?}").unwrap();
    }
    text
}

struct State {
    addresses: Vec<String>,
    channel: String,
    position: Option<(u64, String)>,
    events: Arc<Mutex<Vec<Event>>>,
}

type Socket = WebSocketStream<TcpStream>;

/// The connection is gone, and the client has to open another one.
struct Lost;

impl From<tungstenite::Error> for Lost {
    fn from(_: tungstenite::Error) -> Self {
        Self
    }
}

impl State {
    async fn run(mut self, cut: Arc<Notify>) -> Infallible {
        loop {
            for address in self.addresses.clone() {
                select! {
                    Err(Lost) = self.connect(&address) => {}
                    () = cut.notified() => {}
                }
                sleep(Duration::from_millis(20)).await;
            }
        }
    }

    /// Follows the channel over one connection until that ends.
    async fn connect(&mut self, address: &str) -> Result<Infallible, Lost> {
        let stream = TcpStream::connect(address).await.map_err(|_| Lost)?;
        let url = format!("ws://{address}/connection/websocket");
        let (mut socket, _) = client_async(url, stream).await?;
        let token = token(&json!({ "sub": "reader" }));
        let connect = json!({ "id": 1, "connect": { "token": token } });
        send(&mut socket, &connect).await?;
        let mut id = 1;
        loop {
            for message in receive(&mut socket).await? {
                let must_subscribe = if message == json!({}) {
                    send(&mut socket, &message).await?;
                    false
                } else if message["id"] == id {
                    self.handle_reply(&message).await
                } else {
                    self.handle_push(&message["push"])
                };
                if must_subscribe {
                    id += 1;
                    send(&mut socket, &self.subscribe(id)).await?;
                }
            }
        }
    }

    fn subscribe(&self, id: u64) -> Value {
        let mut request = json!({ "channel": self.channel });
        if let Some((offset, epoch)) = &self.position {
            request["recover"] = json!(true);
            request["offset"] = json!(offset);
            request["epoch"] = json!(epoch);
        }
        json!({ "id": id, "subscribe": request })
    }

    /// Returns whether the client has to subscribe now.
    async fn handle_reply(&mut self, reply: &Value) -> bool {
        if reply["connect"].is_object() {
            return true;
        }
        if reply["error"].is_object() {
            assert_eq!(reply["error"]["temporary"], true, "{reply}");
            sleep(Duration::from_millis(100)).await;
            return true;
        }
        let result = &reply["subscribe"];
        assert!(result.is_object(), "{reply}");
        if self.position.is_some() && result["recovered"] != true {
            self.add(Event::Gap);
        }
        if let Some(epoch) = result["epoch"].as_str() {
            let offset = result["offset"].as_u64().unwrap_or_default();
            if let Some((last, last_epoch)) = &self.position
                && result["recovered"] == true
            {
                assert_eq!((offset, epoch), (*last, &**last_epoch), "{result}");
            }
            self.position = Some((offset, epoch.to_owned()));
        }
        self.add(Event::Subscribed);
        for publication in result["publications"].as_array().into_iter().flatten() {
            self.take(publication);
        }
        false
    }

    /// Returns whether the client has to subscribe again.
    fn handle_push(&mut self, push: &Value) -> bool {
        assert_eq!(push["channel"], *self.channel, "{push}");
        if push["pub"].is_object() {
            self.take(&push["pub"]);
            return false;
        }
        assert_eq!(push["unsubscribe"]["code"], 2500, "{push}");
        // With a position, the answer to the next subscription tells whether something is missing.
        if self.position.is_none() {
            self.add(Event::Gap);
        }
        true
    }

    fn take(&mut self, publication: &Value) {
        let number = publication["data"].as_u64().unwrap();
        let offset = publication["offset"].as_u64().unwrap_or_default();
        let mut epoch = String::new();
        if let Some((last, last_epoch)) = &mut self.position {
            assert_eq!(offset, *last + 1, "a silent gap before {publication}");
            *last = offset;
            epoch.clone_from(last_epoch);
        }
        self.add(Event::Message(Message {
            epoch,
            offset,
            number,
        }));
    }

    fn add(&self, event: Event) {
        self.events.lock().unwrap().push(event);
    }
}

async fn send(socket: &mut Socket, command: &Value) -> Result<(), Lost> {
    let message = tungstenite::Message::text(command.to_string());
    Ok(socket.send(message).await?)
}

async fn receive(socket: &mut Socket) -> Result<Vec<Value>, Lost> {
    match socket.next().await.ok_or(Lost)?? {
        tungstenite::Message::Text(text) => {
            let messages = text.lines().map(|line| serde_json::from_str(line).unwrap());
            Ok(messages.collect())
        }
        tungstenite::Message::Close(Some(frame)) => {
            let code = u16::from(frame.code);
            let comes_back = code < 3500 || (4000..4500).contains(&code);
            assert!(comes_back, "clients do not come back after {frame:?}");
            Err(Lost)
        }
        _ => Err(Lost),
    }
}

/// Publishes these numbers one after the other, each until a server has accepted it, and returns
/// where they are.
pub async fn publish_numbers(
    servers: &[&Server],
    channel: &str,
    numbers: impl IntoIterator<Item = u64>,
) -> Vec<Message> {
    let mut published = Vec::new();
    let mut servers = servers.iter().cycle();
    for number in numbers {
        let deadline = Instant::now() + PATIENCE;
        let request = json!({
            "channel": channel, "data": number, "idempotency_key": number.to_string(),
        });
        let result = loop {
            let server = servers.next().unwrap();
            let answer = server.try_call("publish", request.clone()).await;
            let answer = answer.unwrap_or_default();
            if answer["result"].is_object() {
                break answer["result"].clone();
            }
            let code = &answer["error"]["code"];
            assert!(code.is_null() || *code == 100, "{answer}");
            assert!(Instant::now() < deadline, "cannot publish {number}");
            sleep(Duration::from_millis(20)).await;
        };
        published.push(Message {
            epoch: result["epoch"].as_str().unwrap_or_default().to_owned(),
            offset: result["offset"].as_u64().unwrap_or_default(),
            number,
        });
    }
    published
}
