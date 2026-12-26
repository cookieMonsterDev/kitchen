use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    time::Duration,
};

use anyhow::{Context, ensure};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    time::timeout,
};

const PROBE_TIMEOUT: Duration = Duration::from_secs(3);

/// Asks the node that listens on this address of the same machine or container whether it is alive.
/// With it, a Docker image needs no other program for its health check.
///
/// The app must answer `GET /health/live` with the status 200 within three seconds, and anything else
/// is an error.
pub async fn healthcheck(listen_addr: SocketAddr) -> anyhow::Result<()> {
    timeout(PROBE_TIMEOUT, probe(reachable(listen_addr)))
        .await
        .context("the node did not answer in time")?
}

fn reachable(mut address: SocketAddr) -> SocketAddr {
    if address.ip().is_unspecified() {
        address.set_ip(IpAddr::V4(Ipv4Addr::LOCALHOST));
    }
    address
}

async fn probe(address: SocketAddr) -> anyhow::Result<()> {
    let mut stream = TcpStream::connect(address).await?;
    stream
        .write_all(b"GET /health/live HTTP/1.0\r\nHost: localhost\r\n\r\n")
        .await?;
    let mut response = String::new();
    stream.read_to_string(&mut response).await?;
    let status = response.split_whitespace().nth(1);
    ensure!(status == Some("200"), "the node answered {status:?}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use tokio::net::TcpListener;

    use super::*;
    use crate::testing::answer_once;

    #[test]
    fn asks_this_machine_when_the_node_listens_everywhere() {
        for (listen_addr, expected) in [
            ("0.0.0.0:8080", "127.0.0.1:8080"),
            ("[::]:8080", "127.0.0.1:8080"),
            ("192.0.2.7:80", "192.0.2.7:80"),
            ("[::1]:80", "[::1]:80"),
        ] {
            let address = reachable(listen_addr.parse().unwrap());
            assert_eq!(address, expected.parse().unwrap(), "{listen_addr}");
        }
    }

    #[tokio::test]
    async fn only_the_status_200_is_healthy() {
        for (head, problem) in [
            ("200 OK", None),
            (
                "503 Service Unavailable",
                Some("the node answered Some(\"503\")"),
            ),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let (result, ()) = tokio::join!(healthcheck(address), answer_once(listener, head));
            let error = result.err().map(|error| error.to_string());
            assert_eq!(error.as_deref(), problem);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn gives_up_on_a_node_that_does_not_answer() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let error = healthcheck(listener.local_addr().unwrap())
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "the node did not answer in time");
    }
}
