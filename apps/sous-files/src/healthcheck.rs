//! Container health probe, so the image needs no HTTP client.

use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    time::Duration,
};

use anyhow::{Context, ensure};
use kitchen_config::listen_addr_from_env;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    time::timeout,
};

use crate::config::PREFIX;

const PROBE_TIMEOUT: Duration = Duration::from_secs(3);

pub async fn run() -> anyhow::Result<()> {
    let address = reachable(listen_addr_from_env(PREFIX)?);
    timeout(PROBE_TIMEOUT, probe(address))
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
