//! Accepts connections, and gives each request to a transport for clients or to the server API.

use std::{
    borrow::Cow,
    cell::{Cell, RefCell},
    collections::BTreeMap,
    pin::pin,
    rc::Rc,
    time::Duration,
};

use axum::{
    body::{Body, to_bytes},
    http::{
        HeaderValue, Method, Response, StatusCode,
        header::{
            ACCESS_CONTROL_ALLOW_CREDENTIALS, ACCESS_CONTROL_ALLOW_HEADERS,
            ACCESS_CONTROL_ALLOW_METHODS, ACCESS_CONTROL_ALLOW_ORIGIN, ACCESS_CONTROL_MAX_AGE,
            ACCESS_CONTROL_REQUEST_HEADERS, ALLOW, CACHE_CONTROL, CONNECTION, CONTENT_TYPE, ORIGIN,
            VARY,
        },
    },
};
use bytes::Bytes;
use futures_util::future::{AbortHandle, Abortable};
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
    select,
    task::spawn_local,
    time::{sleep, timeout},
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use tracing::warn;

use super::{
    Shard,
    connection::Connection,
    stream::{Answer, SessionId, Stream},
};
use crate::{
    api::Api,
    backend::ClientHeaders,
    frame::Wire,
    node::Arrival,
    protocol::{EmulationRequest, Encoding},
    websocket,
};

const WEBSOCKET_PATH: &str = "/connection/websocket";
const HTTP_STREAM_PATH: &str = "/connection/http_stream";
const SSE_PATH: &str = "/connection/sse";
const EMULATION_PATH: &str = "/emulation";

/// Where Server-Sent Events have the first message, because their request has no body.
const CONNECT_PARAMETER: &str = "cf_connect";

const PROTOBUF_TYPE: &str = "application/octet-stream";

/// Strangers that a shard keeps. New clients and the backend need only a moment to stop being one,
/// so when there are more, the one that did nothing useful for longest is dropped.
const MAX_STRANGERS: usize = 1024;

const MAX_HEAD_BYTES: usize = 8 * 1024;

/// Time to send the head of a request. It includes the time a connection is idle, and proxies
/// keep idle connections for 60 seconds.
const HEAD_TIMEOUT: Duration = Duration::from_secs(75);

/// Time for others to free the resource, usually file descriptors, that accepting lacked.
const ACCEPT_RETRY_DELAY: Duration = Duration::from_millis(100);

/// The HTTP connections of strangers.
#[derive(Default)]
struct Strangers {
    /// Ends the tasks that serve them, from the oldest to the newest.
    tasks: RefCell<BTreeMap<u64, AbortHandle>>,
    last_number: Cell<u64>,
}

impl Strangers {
    /// Adds the newest one, and returns its number.
    fn add(&self, task: AbortHandle) -> u64 {
        let number = self.last_number.get() + 1;
        self.last_number.set(number);
        let mut tasks = self.tasks.borrow_mut();
        tasks.insert(number, task);
        if tasks.len() > MAX_STRANGERS
            && let Some((_, oldest)) = tasks.pop_first()
        {
            oldest.abort();
        }
        number
    }

    fn remove(&self, number: u64) {
        self.tasks.borrow_mut().remove(&number);
    }
}

/// Accepts clients until `stop`. The tasks that answer them are in `tasks`.
pub async fn serve(
    shard: &Rc<Shard>,
    listener: TcpListener,
    api: Api,
    stop: CancellationToken,
    tasks: &TaskTracker,
) {
    let strangers = Rc::new(Strangers::default());
    while let Some(accepted) = stop.run_until_cancelled(listener.accept()).await {
        let stream = match accepted {
            Ok((stream, _)) => stream,
            Err(error) => {
                warn!(%error, "cannot accept a connection");
                sleep(ACCEPT_RETRY_DELAY).await;
                continue;
            }
        };
        let (task, registration) = AbortHandle::new_pair();
        let visitor = Visitor {
            number: Cell::new(strangers.add(task.clone())),
            strangers: Rc::clone(&strangers),
            task,
            client: RefCell::default(),
        };
        let connection = serve_http(Rc::clone(shard), stream, api.clone(), visitor, stop.clone());
        tasks.spawn_local(Abortable::new(connection, registration));
    }
}

/// Whoever is on an HTTP connection. It is a stranger until the connection becomes a WebSocket or a
/// stream, or brings a request with an API key.
struct Visitor {
    /// That among the strangers.
    number: Cell<u64>,
    strangers: Rc<Strangers>,
    /// Ends the task that serves it.
    task: AbortHandle,
    /// The client that receives in the body of a response.
    client: RefCell<Option<Rc<Connection>>>,
}

impl Visitor {
    fn becomes_known(&self) {
        self.strangers.remove(self.number.get());
    }

    /// Lets others go before it. A client has a connection for its requests besides the one that
    /// counts as its own, so this must not keep any number of them open.
    fn becomes_the_newest(&self) {
        self.strangers.remove(self.number.get());
        self.number.set(self.strangers.add(self.task.clone()));
    }
}

/// The visitor lives as long as the HTTP connection.
impl Drop for Visitor {
    fn drop(&mut self) {
        self.becomes_known();
        if let Some(client) = self.client.take() {
            client.lose();
        }
    }
}

/// Answers the requests of one connection, until it ends or becomes a WebSocket. A proxy may use
/// a connection for other requests before it asks for a WebSocket.
async fn serve_http(
    shard: Rc<Shard>,
    stream: TcpStream,
    api: Api,
    visitor: Visitor,
    stop: CancellationToken,
) {
    let router = &TowerToHyperService::new(api.router.clone());
    let (shard, api, visitor) = (&shard, &api, &visitor);
    let service = service_fn(async move |mut request: Request<Incoming>| {
        if matches!(
            request.uri().path(),
            WEBSOCKET_PATH | HTTP_STREAM_PATH | SSE_PATH | EMULATION_PATH
        ) {
            return Ok(shard.answer_client(request, visitor).await);
        }
        if api.authorize(&mut request) {
            visitor.becomes_known();
        }
        let response = router.call(request).await;
        response.map(|response| response.map(Answer::from))
    });
    let mut http = http1::Builder::new();
    http.timer(TokioTimer::new())
        .header_read_timeout(HEAD_TIMEOUT)
        .max_buf_size(MAX_HEAD_BYTES);
    let connection = http
        .serve_connection(TokioIo::new(stream), service)
        .with_upgrades();
    let mut connection = pin!(connection);
    // A failure concerns only this client, who may simply have gone away.
    select! {
        _ = connection.as_mut() => {}
        () = stop.cancelled() => {
            connection.as_mut().graceful_shutdown();
            let _ = connection.await;
        }
    }
}

impl Shard {
    async fn answer_client(
        self: &Rc<Self>,
        request: Request<Incoming>,
        visitor: &Visitor,
    ) -> Response<Answer> {
        if !self.node.config.allowed_origins.allow(request.headers()) {
            return status(StatusCode::FORBIDDEN);
        }
        let (path, method) = (request.uri().path(), request.method());
        if path == WEBSOCKET_PATH {
            return self.shake_hands(request);
        }
        let expected = if path == SSE_PATH {
            Method::GET
        } else {
            Method::POST
        };
        let origin = request.headers().get(ORIGIN).cloned();
        let mut response = if method == Method::OPTIONS {
            preflight_answer(&request, &expected)
        } else if *method != expected {
            let mut response = status(StatusCode::METHOD_NOT_ALLOWED);
            let allowed = HeaderValue::from_str(expected.as_str());
            let allowed = allowed.expect("a method is valid in a header");
            response.headers_mut().insert(ALLOW, allowed);
            response
        } else if path == EMULATION_PATH {
            let result = self.pass_on(request).await;
            if result == StatusCode::NO_CONTENT {
                visitor.becomes_the_newest();
            }
            status(result)
        } else {
            let result = self.open_stream(request, visitor).await;
            result.unwrap_or_else(status)
        };
        if let Some(origin) = origin {
            let headers = response.headers_mut();
            headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, origin);
            headers.insert(
                ACCESS_CONTROL_ALLOW_CREDENTIALS,
                HeaderValue::from_static("true"),
            );
            headers.insert(VARY, HeaderValue::from_static("Origin"));
        }
        response
    }

    fn shake_hands(self: &Rc<Self>, mut request: Request<Incoming>) -> Response<Answer> {
        let (response, wire) = websocket::shake_hands(&request);
        let Some(wire) = wire else {
            return response;
        };
        if self.node.is_full() {
            return status(StatusCode::SERVICE_UNAVAILABLE);
        }
        let upgrade = upgrade::on(&mut request);
        let headers = self.node.backend.headers_to_keep(request.headers());
        spawn_local(Rc::clone(self).take_from_http(upgrade, wire, headers));
        response
    }

    /// Takes a connection from the HTTP server, which gives it away after the answer.
    async fn take_from_http(
        self: Rc<Self>,
        upgrade: OnUpgrade,
        wire: Wire,
        headers: ClientHeaders,
    ) {
        let Ok(upgraded) = upgrade.await else {
            return;
        };
        let parts = upgraded
            .downcast::<TokioIo<TcpStream>>()
            .expect("the front door gave a stream of this type to the HTTP server");
        // A client has to wait for the answer before it sends anything else.
        if parts.read_buf.is_empty() {
            self.place(Arrival {
                stream: parts.io.into_inner(),
                wire,
                headers,
            });
        }
    }

    /// Answers a request with a body that stays open for the output of a new connection.
    async fn open_stream(
        self: &Rc<Self>,
        request: Request<Incoming>,
        visitor: &Visitor,
    ) -> Result<Response<Answer>, StatusCode> {
        if self.node.is_full() {
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
        let headers = self.node.backend.headers_to_keep(request.headers());
        let is_protobuf = is_protobuf(&request);
        let (wire, content_type, message) = if request.uri().path() == SSE_PATH {
            let query = request.uri().query().unwrap_or_default();
            let message = parameter(query, CONNECT_PARAMETER).ok_or(StatusCode::BAD_REQUEST)?;
            // The page of somebody else can make a browser open this URL with the cookies of the
            // user. It must not bring other commands than `connect`.
            if message.trim_ascii().contains('\n') {
                return Err(StatusCode::BAD_REQUEST);
            }
            let content_type = "text/event-stream; charset=utf-8";
            (Wire::SseJson, content_type, message.into_owned().into())
        } else {
            let max_bytes = self.node.config.limits.message_bytes.get();
            let message = self.read_body(request, max_bytes).await?;
            if is_protobuf {
                (Wire::HttpStreamProtobuf, PROTOBUF_TYPE, message)
            } else {
                let content_type = "text/plain; charset=utf-8";
                (Wire::HttpStreamJson, content_type, message)
            }
        };
        let stream = Stream::new(message, visitor.task.clone());
        let connection = self.open_with_stream(wire, headers, stream);
        visitor.becomes_known();
        visitor.client.replace(Some(Rc::clone(&connection)));
        let mut response = Response::new(Answer::Output(connection));
        let headers = response.headers_mut();
        // It ends together with the client, who could otherwise come back with it for nothing.
        headers.insert(CONNECTION, HeaderValue::from_static("close"));
        headers.insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
        let no_store = "private, no-cache, no-store, must-revalidate, max-age=0";
        headers.insert(CACHE_CONTROL, HeaderValue::from_static(no_store));
        // Nginx would otherwise collect the output before it passes it on.
        headers.insert("x-accel-buffering", HeaderValue::from_static("no"));
        Ok(response)
    }

    /// Gives the message in a request to the connection that it is for.
    async fn pass_on(&self, request: Request<Incoming>) -> StatusCode {
        let encoding = if is_protobuf(&request) {
            Encoding::Protobuf
        } else {
            Encoding::Json
        };
        let max_bytes = self.node.config.limits.message_bytes.get();
        // The message is a string there, in which most characters may need an escape.
        let body = self.read_body(request, 2 * max_bytes + MAX_HEAD_BYTES);
        let body = match body.await {
            Ok(body) => body,
            Err(status) => return status,
        };
        let Ok(EmulationRequest {
            node,
            session,
            data,
        }) = encoding.read_emulation(&body)
        else {
            return StatusCode::BAD_REQUEST;
        };
        if data.len() > max_bytes {
            return StatusCode::PAYLOAD_TOO_LARGE;
        }
        let Ok(session) = session.parse::<SessionId>() else {
            return StatusCode::NOT_FOUND;
        };
        if node == self.node.id.to_string() && self.node.pass_on(session, data).await {
            StatusCode::NO_CONTENT
        } else {
            StatusCode::NOT_FOUND
        }
    }

    async fn read_body(
        &self,
        request: Request<Incoming>,
        max_bytes: usize,
    ) -> Result<Bytes, StatusCode> {
        let body = to_bytes(Body::new(request.into_body()), max_bytes);
        let body = timeout(self.node.config.timeouts.connect, body).await;
        let body = body.map_err(|_| StatusCode::REQUEST_TIMEOUT)?;
        body.map_err(|_| StatusCode::PAYLOAD_TOO_LARGE)
    }
}

fn is_protobuf<B>(request: &Request<B>) -> bool {
    let content_type = request.headers().get(CONTENT_TYPE);
    content_type.is_some_and(|value| value == PROTOBUF_TYPE)
}

fn status(status: StatusCode) -> Response<Answer> {
    let mut response = Response::<Answer>::default();
    *response.status_mut() = status;
    response
}

/// Allows a page of another origin to send the request that it has asked about.
fn preflight_answer<B>(request: &Request<B>, method: &Method) -> Response<Answer> {
    let mut response = status(StatusCode::NO_CONTENT);
    let headers = response.headers_mut();
    let method = HeaderValue::from_str(method.as_str()).expect("a method is valid in a header");
    headers.insert(ACCESS_CONTROL_ALLOW_METHODS, method);
    headers.insert(ACCESS_CONTROL_MAX_AGE, HeaderValue::from_static("300"));
    if let Some(wanted) = request.headers().get(ACCESS_CONTROL_REQUEST_HEADERS) {
        headers.insert(ACCESS_CONTROL_ALLOW_HEADERS, wanted.clone());
    }
    response
}

/// The value of a parameter in the query of a URL.
fn parameter<'a>(query: &'a str, name: &str) -> Option<Cow<'a, str>> {
    let mut parameters = form_urlencoded::parse(query.as_bytes());
    let (_, value) = parameters.find(|(found, _)| found == name)?;
    Some(value)
}
