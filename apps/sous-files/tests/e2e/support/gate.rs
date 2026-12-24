use std::net::Ipv4Addr;

use reqwest::Url;
use tokio::{io::copy_bidirectional, net::TcpStream, sync::watch};

use super::webhook_receiver::listen;

/// Passes connections on to a service, until a test closes it.
pub struct Gate {
    /// Where the server under test reaches the service.
    pub url: String,
    is_open: watch::Sender<bool>,
}

impl Gate {
    /// Starts an open gate to the port of this URL on this machine.
    pub async fn to(service_url: &str) -> Self {
        let port = Url::parse(service_url).unwrap().port().unwrap();
        let (listener, url) = listen().await;
        let (is_open, state) = watch::channel(true);
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(pass_on(stream, port, state.clone()));
            }
        });
        Self { url, is_open }
    }

    /// Ends all connections, and every new one as soon as it is made.
    pub fn close(&self) {
        self.is_open.send_replace(false);
    }

    pub fn open(&self) {
        self.is_open.send_replace(true);
    }
}

async fn pass_on(mut stream: TcpStream, port: u16, mut is_open: watch::Receiver<bool>) {
    let exchange = async {
        let mut service = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await?;
        copy_bidirectional(&mut stream, &mut service).await
    };
    // How a connection ends is the concern of its two sides.
    tokio::select! {
        biased;
        _ = is_open.wait_for(|is_open| !is_open) => {}
        _ = exchange => {}
    }
}
