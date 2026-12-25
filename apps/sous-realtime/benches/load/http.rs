//! Requests to the server API over connections that stay open.

use std::{
    io::{Read, Write},
    net::{SocketAddr, TcpStream},
    time::Duration,
};

use crate::payload::{self, Stamp};

const TIMEOUT: Duration = Duration::from_secs(5);

pub struct Response<'a> {
    pub status: u16,
    pub body: &'a [u8],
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
    let mut headers = head.headers.iter();
    let body_len = headers
        .find(|header| header.name.eq_ignore_ascii_case("content-length"))
        .and_then(|header| str::from_utf8(header.value).ok()?.parse::<usize>().ok())
        .ok_or("a response has no length")?;
    let body = buffer.get(head_len..head_len + body_len);
    Ok(body.map(|body| Response {
        status: head.code.unwrap_or_default(),
        body,
    }))
}

/// Builds requests that publish, which differ only in the channel and the payload.
pub struct PublishRequests {
    head: String,
    payload_len: usize,
}

impl PublishRequests {
    pub fn new(address: SocketAddr, api_key: &str, payload_len: usize) -> Self {
        let head = format!(
            "POST /api/publish HTTP/1.1\r\nHost: {address}\r\nX-API-Key: {api_key}\r\n\
             Content-Type: application/json\r\nContent-Length: "
        );
        Self { head, payload_len }
    }

    pub fn write(&self, channel: &str, stamp: Stamp, out: &mut Vec<u8>) {
        let body_start = format!(r#"{{"channel":"{channel}","data":"#);
        let body_len = body_start.len() + self.payload_len + 1;
        out.extend(self.head.bytes());
        out.extend(format!("{body_len}\r\n\r\n{body_start}").bytes());
        payload::write(stamp, self.payload_len, out);
        out.push(b'}');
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
        assert_eq!(response.body, br#"{"result":{}}"#);
        let without_length = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n";
        assert!(read_response(without_length).is_err());
    }

    #[test]
    fn writes_a_request_with_the_length_of_its_body() {
        let address = "127.0.0.1:8000".parse().unwrap();
        let requests = PublishRequests::new(address, "key", 200);
        let stamp = Stamp {
            due_at: 5,
            number: 6,
        };
        let mut request = Vec::new();
        requests.write("load-1", stamp, &mut request);
        let request = String::from_utf8(request).unwrap();
        let (head, body) = request.split_once("\r\n\r\n").unwrap();
        assert!(head.starts_with("POST /api/publish HTTP/1.1\r\n"));
        assert!(head.ends_with(&format!("Content-Length: {}", body.len())));
        let body: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(body["channel"], "load-1");
    }
}
