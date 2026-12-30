use std::net::Ipv4Addr;

use tokio::{io::copy_bidirectional, net::TcpStream, sync::watch};

use super::{host, listen};

/// Passes connections on to a service of this machine, until a test closes it.
pub struct Gate {
    port: u16,
    is_open: watch::Sender<bool>,
}

impl Gate {
    pub async fn to(service_port: u16) -> Self {
        let (listener, port) = listen().await;
        let (is_open, state) = watch::channel(true);
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(pass_on(stream, service_port, state.clone()));
            }
        });
        Self { port, is_open }
    }

    /// Where the server under test finds it.
    pub fn address(&self) -> String {
        format!("{}:{}", host(), self.port)
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// Ends all connections, and each new one as soon as it is made.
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
