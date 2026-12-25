//! A slow and simple server for tests, which makes the faults that it is asked for. It speaks
//! only the JSON protocol.

use std::{
    collections::HashMap,
    io::{BufRead, BufReader, Read, Write},
    net::{Shutdown, SocketAddr, TcpListener, TcpStream},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

use serde_json::Value;

use crate::{
    frame,
    payload::{self, Stamp},
};

pub const API_KEY: &str = "test-key";

const PING_INTERVAL: Duration = Duration::from_millis(200);

#[derive(Clone, Copy)]
pub struct Faults {
    pub is_lost: fn(u64) -> bool,
    pub is_duplicated: fn(u64) -> bool,
    pub delay: Duration,
    /// Closes the connections of all subscribers after the message with this number.
    pub closes_after: Option<u64>,
}

impl Default for Faults {
    fn default() -> Self {
        Self {
            is_lost: |_| false,
            is_duplicated: |_| false,
            delay: Duration::ZERO,
            closes_after: None,
        }
    }
}

pub struct FaultyServer {
    pub address: SocketAddr,
}

struct State {
    faults: Faults,
    subscribers: Mutex<HashMap<String, Vec<TcpStream>>>,
}

impl FaultyServer {
    /// It runs until the process ends.
    pub fn start(faults: Faults) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let state = Arc::new(State {
            faults,
            subscribers: Mutex::default(),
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
            assert!(head.starts_with("POST /api/publish "), "{head}");
            assert!(head.contains(&format!("X-API-Key: {API_KEY}\r\n")));
            let (_, len) = head.split_once("Content-Length: ").unwrap();
            let mut body = vec![0; len.trim().parse().unwrap()];
            reader.read_exact(&mut body)?;
            let request: Value = serde_json::from_slice(&body).unwrap();
            self.publish(&request);
            let answer = "HTTP/1.1 200 OK\r\nContent-Length: 13\r\n\r\n{\"result\":{}}";
            (&stream).write_all(answer.as_bytes())?;
        }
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
            let id = &command["id"];
            let reply = if command.get("connect").is_some() {
                format!(r#"{{"id":{id},"connect":{{"client":"c","ping":1,"pong":true}}}}"#)
            } else if let Some(request) = command.get("subscribe") {
                let channel = request["channel"].as_str().unwrap().to_owned();
                let mut subscribers = self.subscribers.lock().unwrap();
                subscribers
                    .entry(channel)
                    .or_default()
                    .push(stream.try_clone()?);
                is_subscribed = true;
                format!(r#"{{"id":{id},"subscribe":{{}}}}"#)
            } else if let Some(request) = command.get("publish") {
                self.publish(request);
                format!(r#"{{"id":{id},"publish":{{}}}}"#)
            } else {
                pinged_at = None;
                continue;
            };
            let _writes = self.subscribers.lock().unwrap();
            write_frame(&stream, frame::TEXT, reply.as_bytes())?;
        }
    }

    fn publish(&self, request: &Value) {
        thread::sleep(self.faults.delay);
        let data = request["data"].to_string();
        let start = payload::find(data.as_bytes()).unwrap();
        let Stamp { number, .. } = payload::read_at(data.as_bytes(), start).unwrap();
        let channel = &request["channel"];
        let push = format!(r#"{{"push":{{"channel":{channel},"pub":{{"data":{data}}}}}}}"#);
        let copies = match number {
            number if (self.faults.is_lost)(number) => 0,
            number if (self.faults.is_duplicated)(number) => 2,
            _ => 1,
        };
        let subscribers = self.subscribers.lock().unwrap();
        for subscriber in &subscribers[channel.as_str().unwrap()] {
            // The subscriber may be gone.
            for _ in 0..copies {
                let _ = write_frame(subscriber, frame::TEXT, push.as_bytes());
            }
            if self.faults.closes_after == Some(number) {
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
