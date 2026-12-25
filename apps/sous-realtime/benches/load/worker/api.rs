//! The connections to the server API. Each has one request at a time.

use std::io;

use mio::{Interest, Token, event::Event, net::TcpStream};

use super::{
    FIRST_API_TOKEN, Worker,
    socket::{Input, fill, flush, send},
};
use crate::{http, payload::Stamp, protocol::channel_name};

pub struct ApiConnection {
    stream: TcpStream,
    input: Vec<u8>,
    output: Vec<u8>,
    /// When the request without an answer was sent, and whether its message is measured.
    request: Option<(u64, bool)>,
}

impl Worker {
    pub fn publish_through_api(
        &mut self,
        key: usize,
        stamp: Stamp,
        now: u64,
        is_measured: bool,
    ) -> bool {
        let channel = channel_name(stamp.number % self.options.plan.channels);
        let mut request = Vec::with_capacity(self.options.payload_len + 256);
        self.publish_requests.write(&channel, stamp, &mut request);
        let connection = &mut self.api_connections[key];
        connection.request = Some((now, is_measured));
        // An error of the socket also makes an event, which opens the connection again.
        send(&mut connection.stream, &mut connection.output, &request).is_ok()
    }

    pub fn open_api_connection(&self, key: usize) -> io::Result<ApiConnection> {
        let stream = std::net::TcpStream::connect(self.options.address)?;
        stream.set_nodelay(true)?;
        stream.set_nonblocking(true)?;
        let mut stream = TcpStream::from_std(stream);
        let token = Token(FIRST_API_TOKEN + key);
        let registry = self.poll.registry();
        registry.register(&mut stream, token, Interest::READABLE | Interest::WRITABLE)?;
        Ok(ApiConnection {
            stream,
            input: Vec::new(),
            output: Vec::new(),
            request: None,
        })
    }

    pub fn on_api_event(&mut self, key: usize, event: &Event) -> io::Result<()> {
        if let Err(problem) = self.exchange_with_api(key, event) {
            self.statistics.note_problem(format!("API: {problem}"));
            let has_request = self.api_connections[key].request.is_some();
            self.api_connections[key] = self.open_api_connection(key)?;
            if has_request {
                self.statistics.refused += 1;
                self.free_api_connections.push(key);
            }
        }
        Ok(())
    }

    fn exchange_with_api(&mut self, key: usize, event: &Event) -> Result<(), String> {
        let connection = &mut self.api_connections[key];
        if event.is_writable() {
            let flushed = flush(&mut connection.stream, &mut connection.output);
            flushed.map_err(|error| error.to_string())?;
        }
        if !event.is_readable() {
            return Ok(());
        }
        loop {
            let input = &mut connection.input;
            let filled = match fill(&mut connection.stream, &mut self.buffer, input)? {
                Input::Bytes(filled) => filled,
                Input::Nothing => return Ok(()),
                Input::End => return Err("the server closed the connection".to_owned()),
            };
            let bytes = &self.buffer[..filled];
            match http::read_response(bytes)? {
                None => connection.input = bytes.to_vec(),
                Some(response) => {
                    let (sent_at, is_measured) = connection
                        .request
                        .take()
                        .ok_or("an answer without a request")?;
                    if response.status != 200 || !response.body.starts_with(br#"{"result""#) {
                        let body = String::from_utf8_lossy(response.body);
                        let problem = format!("API: {} {body}", response.status);
                        self.statistics.note_problem(problem);
                        self.statistics.refused += 1;
                    } else if is_measured {
                        let latency = self.shared.now() - sent_at;
                        self.statistics.publish_latency.record(latency);
                    }
                    self.free_api_connections.push(key);
                }
            }
            if filled < self.buffer.len() && !event.is_read_closed() {
                return Ok(());
            }
        }
    }
}
