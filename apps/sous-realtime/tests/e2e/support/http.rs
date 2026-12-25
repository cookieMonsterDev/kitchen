use std::net::Ipv4Addr;

use axum::Router;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    time::timeout,
};

use super::{PATIENCE, server::image};

/// Sends all requests over one connection, which stays open after the server stops to accept.
pub struct HttpConnection(BufReader<TcpStream>);

impl HttpConnection {
    pub async fn open(address: &str) -> Self {
        Self(BufReader::new(TcpStream::connect(address).await.unwrap()))
    }

    /// The status of a `GET` that is answered without a body.
    pub async fn status(&mut self, path: &str) -> u16 {
        let request = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n");
        self.0.write_all(request.as_bytes()).await.unwrap();
        let answer = timeout(PATIENCE, self.read_head()).await;
        let head = answer.expect("the server answers");
        assert!(head.contains("content-length: 0"), "{head}");
        head.split(' ').nth(1).unwrap().parse().unwrap()
    }

    async fn read_head(&mut self) -> String {
        let mut head = String::new();
        while !head.ends_with("\r\n\r\n") {
            let read = self.0.read_line(&mut head).await.unwrap();
            assert_ne!(read, 0, "the server closed the connection: {head}");
        }
        head
    }
}

/// Serves `router` where the server under test can reach it, and returns the URL.
pub async fn serve(router: Router) -> String {
    // A container cannot reach the loopback interface of a Linux host.
    let (address, host) = if image().is_some() {
        (Ipv4Addr::UNSPECIFIED, "host.docker.internal")
    } else {
        (Ipv4Addr::LOCALHOST, "127.0.0.1")
    };
    let listener = TcpListener::bind((address, 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async { axum::serve(listener, router).await });
    format!("http://{host}:{port}")
}
