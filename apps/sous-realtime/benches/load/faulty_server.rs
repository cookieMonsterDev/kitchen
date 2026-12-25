//! A slow and simple server for tests, which makes the faults that it is asked for. It speaks
//! only the JSON protocol.

use std::{
    collections::HashMap,
    io::{BufRead, BufReader, Read, Write},
    net::{Shutdown, SocketAddr, TcpListener, TcpStream},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use serde_json::{Map, Value, json};

use crate::{frame, payload};

pub const API_KEY: &str = "test-key";

const PING_INTERVAL: Duration = Duration::from_millis(200);

#[derive(Clone, Copy)]
pub struct Faults {
    pub is_lost: fn(u64) -> bool,
    pub is_duplicated: fn(u64) -> bool,
    pub delay: Duration,
    /// Closes the connections of all subscribers after the message with this number.
    pub closes_after: Option<u64>,
    /// Sends clients that come back nothing of what they missed.
    pub forgets_history: bool,
    /// So many clients that come back are told to try again later.
    pub refused_returns: u64,
    /// Counts clients that have unsubscribed as present.
    pub has_stale_presence: bool,
}

impl Default for Faults {
    fn default() -> Self {
        Self {
            is_lost: |_| false,
            is_duplicated: |_| false,
            delay: Duration::ZERO,
            closes_after: None,
            forgets_history: false,
            refused_returns: 0,
            has_stale_presence: false,
        }
    }
}

pub struct FaultyServer {
    pub address: SocketAddr,
}

struct State {
    faults: Faults,
    channels: Mutex<HashMap<String, Channel>>,
    returns: AtomicU64,
}

#[derive(Default)]
struct Channel {
    subscribers: Vec<TcpStream>,
    /// Those who have unsubscribed.
    gone: usize,
    /// The data of all messages. The first one has the offset 1.
    history: Vec<String>,
}

impl FaultyServer {
    /// It runs until the process ends.
    pub fn start(faults: Faults) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let state = Arc::new(State {
            faults,
            channels: Mutex::default(),
            returns: AtomicU64::new(0),
        });
        thread::spawn(move || {
            for stream in listener.incoming() {
                let state = Arc::clone(&state);
                // An error is the end of the connection.
                thread::spawn(move || state.serve(stream?));
            }
        });
        Self { address }
    }
}

impl State {
    fn serve(&self, stream: TcpStream) -> std::io::Result<()> {
        stream.set_nodelay(true)?;
        let mut reader = BufReader::new(stream.try_clone()?);
        loop {
            let head = read_head(&mut reader)?;
            if head.starts_with("GET /connection/websocket ") {
                return self.serve_subscriber(reader, stream);
            }
            assert!(head.contains(&format!("X-API-Key: {API_KEY}\r\n")));
            let (_, len) = head.split_once("Content-Length: ").unwrap();
            let mut body = vec![0; len.trim().parse().unwrap()];
            reader.read_exact(&mut body)?;
            let request: Value = serde_json::from_slice(&body).unwrap();
            let result = if head.starts_with("POST /api/publish ") {
                self.publish(&request);
                json!({})
            } else {
                let clients = self.count_present(&request);
                let names = (0..clients).map(|client| (client.to_string(), json!({})));
                let presence: Map<_, _> = names.collect();
                // The other of the two methods ignores what it does not know.
                json!({ "presence": presence, "num_clients": clients })
            };
            let body = json!({ "result": result }).to_string();
            let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len());
            (&stream).write_all((head + &body).as_bytes())?;
        }
    }

    fn count_present(&self, request: &Value) -> usize {
        let channels = self.channels.lock().unwrap();
        let channel = &channels[request["channel"].as_str().unwrap()];
        let stale = if self.faults.has_stale_presence {
            channel.gone
        } else {
            0
        };
        channel.subscribers.len() + stale
    }

    fn serve_subscriber(
        &self,
        mut reader: BufReader<TcpStream>,
        stream: TcpStream,
    ) -> std::io::Result<()> {
        let answer = "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\
                      Connection: Upgrade\r\nSec-WebSocket-Accept: \
                      s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n\r\n";
        (&stream).write_all(answer.as_bytes())?;
        stream.set_read_timeout(Some(PING_INTERVAL))?;
        let mut pinged_at: Option<Instant> = None;
        let mut is_subscribed = false;
        loop {
            let has_input = match reader.fill_buf() {
                Ok([]) => return Ok(()),
                Ok(_) => true,
                Err(_) => false,
            };
            if !has_input {
                // The last ping was not answered either.
                assert!(pinged_at.is_none(), "there is no pong");
                if is_subscribed {
                    pinged_at = Some(Instant::now());
                    write_frame(&stream, frame::TEXT, b"{}")?;
                }
                continue;
            }
            let (op_code, message) = read_frame(&mut reader)?;
            if op_code == frame::CLOSE {
                write_frame(&stream, frame::CLOSE, &message)?;
                // The list of subscribers still has the stream, so dropping it is not enough.
                return stream.shutdown(Shutdown::Both);
            }
            let command: Value = serde_json::from_slice(&message).unwrap();
            if command == json!({}) {
                pinged_at = None;
                continue;
            }
            if let Some(request) = command.get("publish") {
                self.publish(request);
            }
            let mut channels = self.channels.lock().unwrap();
            let mut result = json!({});
            if let Some(request) = command.get("subscribe") {
                let is_return = request["recover"] == true;
                if is_return
                    && self.returns.fetch_add(1, Ordering::Relaxed) < self.faults.refused_returns
                {
                    write_frame(&stream, frame::CLOSE, b"\x0b\xc5too many requests")?;
                    return stream.shutdown(Shutdown::Both);
                }
                let name = request["channel"].as_str().unwrap().to_owned();
                let channel = channels.entry(name).or_default();
                channel.subscribers.push(stream.try_clone()?);
                is_subscribed = true;
                result = json!({ "epoch": "e", "offset": channel.history.len() });
                if is_return && !self.faults.forgets_history {
                    assert_eq!(request["epoch"], "e");
                    let offset = request["offset"].as_u64().unwrap() as usize;
                    let missed = channel.history[offset..].iter();
                    let missed = missed.map(|data| {
                        let data: Value = serde_json::from_str(data).unwrap();
                        json!({ "data": data })
                    });
                    result["publications"] = missed.collect();
                    result["recovered"] = true.into();
                }
            } else if let Some(request) = command.get("unsubscribe") {
                let name = request["channel"].as_str().unwrap();
                let channel = channels.get_mut(name).unwrap();
                let client = stream.peer_addr()?;
                channel
                    .subscribers
                    .retain(|one| one.peer_addr().is_ok_and(|one| one != client));
                channel.gone += 1;
            }
            // The type of the result is only of interest for a subscription.
            let reply = format!(r#"{{"id":{},"subscribe":{result}}}"#, command["id"]);
            write_frame(&stream, frame::TEXT, reply.as_bytes())?;
        }
    }

    fn publish(&self, request: &Value) {
        thread::sleep(self.faults.delay);
        let data = request["data"].to_string();
        // The end of an activity has none.
        let stamp = payload::find_all(data.as_bytes()).next();
        let number = stamp.map(|stamp| stamp.number);
        let name = &request["channel"];
        let push = format!(r#"{{"push":{{"channel":{name},"pub":{{"data":{data}}}}}}}"#);
        let copies = match number {
            Some(number) if (self.faults.is_lost)(number) => 0,
            Some(number) if (self.faults.is_duplicated)(number) => 2,
            _ => 1,
        };
        let mut channels = self.channels.lock().unwrap();
        let channel = channels
            .entry(name.as_str().unwrap().to_owned())
            .or_default();
        channel.history.push(data);
        for subscriber in &channel.subscribers {
            // The subscriber may be gone.
            for _ in 0..copies {
                let _ = write_frame(subscriber, frame::TEXT, push.as_bytes());
            }
            if number.is_some() && self.faults.closes_after == number {
                let _ = write_frame(subscriber, frame::CLOSE, b"\x0b\xc0slow");
            }
        }
    }
}

fn read_head(reader: &mut impl BufRead) -> std::io::Result<String> {
    let mut head = String::new();
    while !head.ends_with("\r\n\r\n") {
        if reader.read_line(&mut head)? == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
    }
    Ok(head)
}

/// Reads a masked frame. The commands of the generator have at most 64 KiB.
fn read_frame(reader: &mut impl Read) -> std::io::Result<(u8, Vec<u8>)> {
    let mut header = [0; 2];
    reader.read_exact(&mut header)?;
    assert_eq!(header[1] & 0x80, 0x80, "a client must mask its frames");
    let mut len = usize::from(header[1] & 0x7F);
    if len == 126 {
        let mut long_len = [0; 2];
        reader.read_exact(&mut long_len)?;
        len = usize::from(u16::from_be_bytes(long_len));
    }
    let mut mask = [0; 4];
    reader.read_exact(&mut mask)?;
    let mut payload = vec![0; len];
    reader.read_exact(&mut payload)?;
    for (byte, mask) in payload.iter_mut().zip(mask.iter().cycle()) {
        *byte ^= mask;
    }
    Ok((header[0] & 0x0F, payload))
}

fn write_frame(mut stream: &TcpStream, op_code: u8, payload: &[u8]) -> std::io::Result<()> {
    let mut bytes = vec![0x80 | op_code];
    if payload.len() < 126 {
        bytes.push(payload.len() as u8);
    } else {
        bytes.push(126);
        bytes.extend((payload.len() as u16).to_be_bytes());
    }
    bytes.extend(payload);
    stream.write_all(&bytes)
}
