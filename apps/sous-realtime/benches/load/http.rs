//! Requests to the server API over connections that stay open.

use std::{
    borrow::Cow,
    io::{Read, Write},
    net::{SocketAddr, TcpStream},
    time::Duration,
};

use anyhow::bail;
use serde_json::Value;

use crate::payload::{self, Stamp};

const TIMEOUT: Duration = Duration::from_secs(5);

pub struct Response<'a> {
    pub status: u16,
    pub body: Cow<'a, [u8]>,
}

/// Reads the response at the start of the buffer. Returns `None` while it is not complete.
pub fn read_response(buffer: &[u8]) -> Result<Option<Response<'_>>, String> {
    let mut headers = [httparse::EMPTY_HEADER; 32];
    let mut head = httparse::Response::new(&mut headers);
    let head_len = match head.parse(buffer) {
        Ok(httparse::Status::Complete(len)) => len,
        Ok(httparse::Status::Partial) => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    let header = |name: &str| {
        let mut headers = head.headers.iter();
        let header = headers.find(|header| header.name.eq_ignore_ascii_case(name))?;
        str::from_utf8(header.value).ok()
    };
    let rest = &buffer[head_len..];
    let body = if header("transfer-encoding") == Some("chunked") {
        read_chunks(rest)?.map(Cow::Owned)
    } else {
        let len = header("content-length").and_then(|len| len.parse::<usize>().ok());
        rest.get(..len.ok_or("a response has no length")?)
            .map(Cow::Borrowed)
    };
    Ok(body.map(|body| Response {
        status: head.code.unwrap_or_default(),
        body,
    }))
}

/// Joins the chunks of a body, once the last one is there.
fn read_chunks(mut buffer: &[u8]) -> Result<Option<Vec<u8>>, String> {
    let mut body = Vec::new();
    loop {
        let size = httparse::parse_chunk_size(buffer).map_err(|_| "a chunk has no size")?;
        let httparse::Status::Complete((start, len)) = size else {
            return Ok(None);
        };
        let end = start + len as usize;
        // A line break follows each chunk.
        let Some(rest) = buffer.get(end + 2..) else {
            return Ok(None);
        };
        if len == 0 {
            return Ok(Some(body));
        }
        body.extend(&buffer[start..end]);
        buffer = rest;
    }
}

/// Builds requests to the server API.
pub struct ApiRequests {
    /// What comes between the method and the length of the body.
    head: String,
    payload_len: usize,
}

impl ApiRequests {
    pub fn new(address: SocketAddr, api_key: &str, payload_len: usize) -> Self {
        let head = format!(
            " HTTP/1.1\r\nHost: {address}\r\nX-API-Key: {api_key}\r\n\
             Content-Type: application/json\r\nContent-Length: "
        );
        Self { head, payload_len }
    }

    pub fn publish(&self, channel: &str, stamp: Stamp, out: &mut Vec<u8>) {
        let body_start = format!(r#"{{"channel":"{channel}","data":"#);
        self.start("publish", body_start.len() + self.payload_len + 1, out);
        out.extend(body_start.bytes());
        payload::write(stamp, self.payload_len, out);
        out.push(b'}');
    }

    /// Asks something about a channel.
    pub fn ask(&self, method: &str, channel: &str, out: &mut Vec<u8>) {
        let body = format!(r#"{{"channel":"{channel}"}}"#);
        self.start(method, body.len(), out);
        out.extend(body.bytes());
    }

    fn start(&self, method: &str, body_len: usize, out: &mut Vec<u8>) {
        out.extend(b"POST /api/");
        out.extend(method.bytes());
        out.extend(self.head.bytes());
        out.extend(format!("{body_len}\r\n\r\n").bytes());
    }
}

/// Sends one request and returns the status of the answer.
pub fn get(address: SocketAddr, path: &str) -> std::io::Result<u16> {
    let mut stream = TcpStream::connect_timeout(&address, TIMEOUT)?;
    stream.set_read_timeout(Some(TIMEOUT))?;
    let request = format!("GET {path} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes())?;
    let mut answer = Vec::new();
    stream.read_to_end(&mut answer)?;
    let status = answer
        .get(9..12)
        .and_then(|status| str::from_utf8(status).ok());
    let status = status.and_then(|status| status.parse().ok());
    status.ok_or_else(|| std::io::Error::other("the answer is not HTTP"))
}

/// A connection to the server API that waits for each answer.
pub struct ApiClient {
    stream: TcpStream,
    requests: ApiRequests,
}

impl ApiClient {
    pub fn connect(address: SocketAddr, api_key: &str) -> std::io::Result<Self> {
        let stream = TcpStream::connect_timeout(&address, TIMEOUT)?;
        stream.set_read_timeout(Some(TIMEOUT))?;
        stream.set_nodelay(true)?;
        Ok(Self {
            stream,
            requests: ApiRequests::new(address, api_key, 0),
        })
    }

    /// Returns the result of a method that asks something about a channel.
    pub fn ask(&mut self, method: &str, channel: &str) -> anyhow::Result<Value> {
        let mut request = Vec::new();
        self.requests.ask(method, channel, &mut request);
        self.stream.write_all(&request)?;
        let (mut answer, mut chunk) = (Vec::new(), [0; 16 * 1024]);
        loop {
            let len = self.stream.read(&mut chunk)?;
            if len == 0 {
                bail!("the server API closed the connection");
            }
            answer.extend(&chunk[..len]);
            if let Some(response) = read_response(&answer).map_err(anyhow::Error::msg)? {
                let mut body: Value = serde_json::from_slice(&response.body)?;
                return Ok(body["result"].take());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_response_once_it_is_complete() {
        let answer = b"HTTP/1.1 200 OK\r\ncontent-length: 13\r\n\r\n{\"result\":{}}";
        for len in 0..answer.len() {
            assert!(read_response(&answer[..len]).unwrap().is_none());
        }
        let response = read_response(answer).unwrap().unwrap();
        assert_eq!(response.status, 200);
        assert_eq!(*response.body, *br#"{"result":{}}"#);
        assert!(read_response(b"HTTP/1.1 200 OK\r\n\r\n").is_err());
    }

    #[test]
    fn joins_the_chunks_of_a_response() {
        let answer = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n\
                       c\r\n{\"result\":{}\r\n1\r\n}\r\n0\r\n\r\n";
        for len in 0..answer.len() {
            assert!(read_response(&answer[..len]).unwrap().is_none());
        }
        let response = read_response(answer).unwrap().unwrap();
        assert_eq!(*response.body, *br#"{"result":{}}"#);
        let invalid = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nx\r\n";
        assert!(read_response(invalid).is_err());
    }

    #[test]
    fn writes_a_request_with_the_length_of_its_body() {
        let address = "127.0.0.1:8000".parse().unwrap();
        let requests = ApiRequests::new(address, "key", 200);
        let stamp = Stamp {
            due_at: 5,
            number: 6,
        };
        for method in ["publish", "presence"] {
            let mut request = Vec::new();
            match method {
                "publish" => requests.publish("load-1", stamp, &mut request),
                _ => requests.ask(method, "load-1", &mut request),
            }
            let request = String::from_utf8(request).unwrap();
            let (head, body) = request.split_once("\r\n\r\n").unwrap();
            assert!(head.starts_with(&format!("POST /api/{method} HTTP/1.1\r\n")));
            assert!(head.ends_with(&format!("Content-Length: {}", body.len())));
            let body: Value = serde_json::from_str(body).unwrap();
            assert_eq!(body["channel"], "load-1");
        }
    }
}
