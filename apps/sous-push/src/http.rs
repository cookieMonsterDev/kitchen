//! Serves HTTP/1.1. Unlike `axum::serve`, it limits what clients can hold before they have
//! sent a request.

use std::{io, net::SocketAddr, sync::Arc, time::Duration};

use axum::Router;
use hyper::server::conn::http1;
use hyper_util::{
    rt::{TokioIo, TokioTimer},
    service::TowerToHyperService,
};
use tokio::{
    net::{TcpListener, TcpSocket},
    sync::Semaphore,
    time::sleep,
};
use tokio_io_timeout::TimeoutStream;
use tokio_util::task::TaskTracker;
use tracing::warn;

use crate::shutdown::Shutdown;

/// Time to send the headers of a request. It includes the time a connection is idle, and
/// proxies keep idle connections for 60 seconds. A proxy that reuses one just as it is
/// closed reports an error to its client.
const HEADER_TIMEOUT: Duration = Duration::from_secs(75);

/// Together these three bound the memory that connections use. Further clients wait.
pub const MAX_CONNECTIONS: usize = 4096;
const MAX_BUFFER_BYTES: usize = 32 * 1024;

/// The operating system would otherwise take megabytes for a client that reads slowly.
const SEND_BUFFER_BYTES: u32 = 64 * 1024;

/// Connections that wait until the node accepts them.
const BACKLOG: u32 = 1024;

/// Time for a client to read some more of its answer.
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);

/// Time for others to free the resource, usually file descriptors, that accepting lacked.
const ACCEPT_RETRY_DELAY: Duration = Duration::from_millis(100);

/// Listens with options that connections inherit, also those that arrive before [`serve`] runs.
pub fn listen(address: SocketAddr) -> io::Result<TcpListener> {
    let socket = match address {
        SocketAddr::V4(_) => TcpSocket::new_v4()?,
        SocketAddr::V6(_) => TcpSocket::new_v6()?,
    };
    // Otherwise a node that restarts could not use the address of connections that just ended.
    socket.set_reuseaddr(true)?;
    socket.set_send_buffer_size(SEND_BUFFER_BYTES)?;
    // The system could otherwise hold the end of an answer back until the client has confirmed what
    // came before, which many do only after 40 ms.
    socket.set_nodelay(true)?;
    socket.bind(address)?;
    socket.listen(BACKLOG)
}

/// Serves until `shutdown.stop`, and then finishes open requests until `shutdown.abort`.
pub async fn serve(listener: TcpListener, router: Router, shutdown: Shutdown) {
    let mut http = http1::Builder::new();
    http.timer(TokioTimer::new())
        .header_read_timeout(HEADER_TIMEOUT)
        .max_buf_size(MAX_BUFFER_BYTES);
    let slots = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    let tasks = TaskTracker::new();

    loop {
        let accept = async {
            let slot = Arc::clone(&slots).acquire_owned().await;
            let slot = slot.expect("the semaphore is never closed");
            Ok::<_, std::io::Error>((listener.accept().await?, slot))
        };
        let Some(accepted) = shutdown.stop.run_until_cancelled(accept).await else {
            break;
        };
        let ((stream, _), slot) = match accepted {
            Ok(accepted) => accepted,
            Err(error) => {
                warn!(%error, "cannot accept a connection");
                sleep(ACCEPT_RETRY_DELAY).await;
                continue;
            }
        };
        let service = TowerToHyperService::new(router.clone());
        let mut stream = TimeoutStream::new(stream);
        stream.set_write_timeout(Some(WRITE_TIMEOUT));
        let connection = http
            .serve_connection(TokioIo::new(Box::pin(stream)), service)
            .with_upgrades();
        let stop = shutdown.stop.clone();
        let abort = shutdown.abort.clone();
        tasks.spawn(async move {
            let _slot = slot;
            tokio::pin!(connection);
            let serve = async {
                tokio::select! {
                    _ = &mut connection => {}
                    () = stop.cancelled() => {
                        connection.as_mut().graceful_shutdown();
                        let _ = connection.await;
                    }
                }
            };
            // A failure concerns only this client, who may simply have gone away.
            let _ = abort.run_until_cancelled(serve).await;
        });
    }
    drop(listener);
    tasks.close();
    tasks.wait().await;
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use axum::routing::get;
    use rustix::net::sockopt::socket_send_buffer_size;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpStream,
        task::JoinHandle,
        time::{Instant, timeout},
    };

    use super::*;

    const SOON: Duration = Duration::from_secs(5);

    /// More than the buffers of a connection hold.
    const LARGE: usize = 64 * 1024 * 1024;

    async fn start(shutdown: &Shutdown) -> (SocketAddr, JoinHandle<()>) {
        let listener = listen("127.0.0.1:0".parse().unwrap()).unwrap();
        let address = listener.local_addr().unwrap();
        let slow = get(async || {
            sleep(Duration::from_millis(200)).await;
            "done"
        });
        let router = Router::new()
            .route("/slow", slow)
            .route("/large", get(async || vec![0; LARGE]));
        (
            address,
            tokio::spawn(serve(listener, router, shutdown.clone())),
        )
    }

    async fn send(address: SocketAddr, text: &str) -> TcpStream {
        let mut stream = TcpStream::connect(address).await.unwrap();
        stream.write_all(text.as_bytes()).await.unwrap();
        stream
    }

    #[tokio::test]
    async fn finishes_an_open_request_after_the_stop() {
        let shutdown = Shutdown::default();
        let (address, server) = start(&shutdown).await;
        let mut stream = send(address, "GET /slow HTTP/1.1\r\nhost: a\r\n\r\n").await;
        sleep(Duration::from_millis(50)).await;
        shutdown.stop.cancel();

        let mut answer = String::new();
        stream.read_to_string(&mut answer).await.unwrap();
        assert!(answer.ends_with("done"), "{answer}");
        timeout(SOON, server).await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn an_unfinished_request_cannot_outlast_the_abort() {
        let shutdown = Shutdown::default();
        let (address, server) = start(&shutdown).await;
        let mut stream = send(address, "GET /slow HTTP/1.1\r\n").await;
        sleep(Duration::from_millis(50)).await;
        shutdown.stop.cancel();
        sleep(Duration::from_millis(50)).await;
        assert!(!server.is_finished());

        shutdown.abort.cancel();
        timeout(SOON, server).await.unwrap().unwrap();
        assert_eq!(stream.read(&mut [0; 1]).await.unwrap_or(0), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn closes_a_connection_without_a_complete_request() {
        let (address, _server) = start(&Shutdown::default()).await;
        let started_at = Instant::now();
        let mut stream = send(address, "GET /slow HTTP/1.1\r\n").await;
        assert_eq!(stream.read(&mut [0; 1]).await.unwrap_or(0), 0);
        assert_eq!(started_at.elapsed().as_secs(), HEADER_TIMEOUT.as_secs());
    }

    #[tokio::test]
    async fn closes_a_connection_whose_client_stops_reading() {
        let (address, _server) = start(&Shutdown::default()).await;
        let mut stream = send(address, "GET /large HTTP/1.1\r\nhost: a\r\n\r\n").await;
        stream.read_exact(&mut [0; 1]).await.unwrap();
        tokio::time::pause();
        // The buffers of the system can take some more in between.
        sleep(WRITE_TIMEOUT * 20).await;

        let mut answer = Vec::new();
        let _ = stream.read_to_end(&mut answer).await;
        assert!(answer.len() < LARGE);
    }

    #[tokio::test]
    async fn connections_have_the_options_of_the_listener() {
        let listener = listen("127.0.0.1:0".parse().unwrap()).unwrap();
        let address = listener.local_addr().unwrap();
        let (_client, accepted) = tokio::join!(TcpStream::connect(address), listener.accept());
        let (stream, _) = accepted.unwrap();
        // Systems round it up, and Linux doubles it to make room for its own data.
        let size = socket_send_buffer_size(&stream).unwrap();
        let limit = SEND_BUFFER_BYTES as usize;
        let expected = limit..=2 * limit;
        assert!(expected.contains(&size), "{size}");
        assert!(stream.nodelay().unwrap());
    }
}
