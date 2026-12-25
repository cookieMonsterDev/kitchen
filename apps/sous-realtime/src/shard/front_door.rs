//! Accepts connections, and gives each request to WebSocket or to the server API.

use std::{cell::RefCell, collections::BTreeMap, rc::Rc, time::Duration};

use axum::{body::Body, http::Response};
use hyper::{
    Request,
    body::Incoming,
    server::conn::http1,
    service::{Service, service_fn},
    upgrade::{self, OnUpgrade},
};
use hyper_util::{
    rt::{TokioIo, TokioTimer},
    service::TowerToHyperService,
};
use tokio::{
    net::{TcpListener, TcpStream},
    task::{AbortHandle, spawn_local},
    time::sleep,
};
use tokio_util::sync::CancellationToken;
use tracing::warn;

use super::Shard;
use crate::{api::Api, protocol::Encoding, websocket};

const WEBSOCKET_PATH: &str = "/connection/websocket";

/// Strangers that a shard keeps. Clients and the backend need only a moment to stop being one, so
/// when there are more, the one that has taken longest is dropped.
const MAX_STRANGERS: usize = 1024;

const MAX_HEAD_BYTES: usize = 8 * 1024;

/// Time to send the head of a request. It includes the time a connection is idle, and proxies
/// keep idle connections for 60 seconds.
const HEAD_TIMEOUT: Duration = Duration::from_secs(75);

/// Time for others to free the resource, usually file descriptors, that accepting lacked.
const ACCEPT_RETRY_DELAY: Duration = Duration::from_millis(100);

/// The tasks of the strangers, from the oldest to the newest.
type Strangers = RefCell<BTreeMap<u64, AbortHandle>>;

/// Accepts clients until `stop`.
pub async fn serve(shard: &Rc<Shard>, listener: TcpListener, api: Api, stop: CancellationToken) {
    let strangers = Rc::new(Strangers::default());
    let mut number = 0;
    while let Some(accepted) = stop.run_until_cancelled(listener.accept()).await {
        let stream = match accepted {
            Ok((stream, _)) => stream,
            Err(error) => {
                warn!(%error, "cannot accept a connection");
                sleep(ACCEPT_RETRY_DELAY).await;
                continue;
            }
        };
        number += 1;
        let stranger = Stranger {
            number,
            all: Rc::clone(&strangers),
        };
        let connection = serve_http(Rc::clone(shard), stream, api.clone(), stranger);
        let task = spawn_local(connection).abort_handle();
        let mut strangers = strangers.borrow_mut();
        strangers.insert(number, task);
        if strangers.len() > MAX_STRANGERS
            && let Some((_, oldest)) = strangers.pop_first()
        {
            oldest.abort();
        }
    }
}

/// A connection that has neither become a WebSocket nor brought a request with an API key.
struct Stranger {
    number: u64,
    all: Rc<Strangers>,
}

impl Stranger {
    fn becomes_known(&self) {
        self.all.borrow_mut().remove(&self.number);
    }
}

impl Drop for Stranger {
    fn drop(&mut self) {
        self.becomes_known();
    }
}

/// Answers the requests of one connection, until it ends or becomes a WebSocket. A proxy may use
/// a connection for other requests before it asks for a WebSocket.
async fn serve_http(shard: Rc<Shard>, stream: TcpStream, api: Api, stranger: Stranger) {
    let router = &TowerToHyperService::new(api.router.clone());
    let (shard, api, stranger) = (&shard, &api, &stranger);
    let service = service_fn(async move |mut request: Request<Incoming>| {
        if request.uri().path() == WEBSOCKET_PATH {
            return Ok(Rc::clone(shard).shake_hands(request));
        }
        if api.authorize(&mut request) {
            stranger.becomes_known();
        }
        router.call(request).await
    });
    let mut http = http1::Builder::new();
    http.timer(TokioTimer::new())
        .header_read_timeout(HEAD_TIMEOUT)
        .max_buf_size(MAX_HEAD_BYTES);
    // A failure concerns only this client, who may simply have gone away.
    let _ = http
        .serve_connection(TokioIo::new(stream), service)
        .with_upgrades()
        .await;
}

impl Shard {
    fn shake_hands(self: Rc<Self>, mut request: Request<Incoming>) -> Response<Body> {
        let (response, encoding) = websocket::shake_hands(&request);
        if let Some(encoding) = encoding {
            let upgrade = upgrade::on(&mut request);
            spawn_local(self.take_from_http(upgrade, encoding));
        }
        response
    }

    /// Takes a connection from the HTTP server, which gives it away after the answer.
    async fn take_from_http(self: Rc<Self>, upgrade: OnUpgrade, encoding: Encoding) {
        let Ok(upgraded) = upgrade.await else {
            return;
        };
        let parts = upgraded
            .downcast::<TokioIo<TcpStream>>()
            .expect("the front door gave a stream of this type to the HTTP server");
        // A client has to wait for the answer before it sends anything else.
        if parts.read_buf.is_empty() {
            self.place(encoding, parts.io.into_inner());
        }
    }
}
