//! One connection of a client, over HTTP/2 or HTTP/1.1.

use std::{
    future::{Future, pending},
    io,
    pin::pin,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use bytes::Bytes;
use h2::{Reason, RecvStream, server::SendResponse};
use http::{HeaderMap, Method, Request, Response, header, request::Parts};
use http_body_util::{BodyExt, Full, Limited};
use hyper::{body::Incoming, server::conn::http1, service::service_fn};
use hyper_util::rt::TokioIo;
use tokio::{net::TcpStream, sync::mpsc, time::sleep};
use tokio_rustls::server::TlsStream;

use super::{
    Shared,
    apns::Session,
    behaviour::{Answer, Ending, Service},
    frames::{Changes, Frames},
};

const WINDOW_BYTES: u32 = 1 << 20;
const MAX_BODY_BYTES: usize = 1 << 20;

/// `h2` refuses new settings until the client confirmed the last ones.
const SETTINGS_RETRY: Duration = Duration::from_millis(5);

pub(super) struct Arrived {
    pub service: Service,
    pub method: Method,
    /// With the query.
    pub path: String,
    pub authority: String,
    pub headers: HeaderMap,
    pub body: Bytes,
}

/// What the requests of a connection share.
pub(super) struct Connection {
    pub number: u64,
    commands: mpsc::UnboundedSender<Command>,
    state: Mutex<State>,
}

struct State {
    open_streams: u32,
    allowed_streams: u32,
    /// The highest stream that was processed.
    processed: u32,
    /// Streams after this one are not processed any more.
    last: Option<u32>,
    session: Session,
}

enum Command {
    AllowStreams(u32),
    /// Says goodbye with this text and ends when the open streams have ended.
    GoAway(u32, Bytes),
    Close,
}

impl Connection {
    fn new(number: u64, streams: u32) -> (Self, mpsc::UnboundedReceiver<Command>) {
        let (commands, received) = mpsc::unbounded_channel();
        let state = Mutex::new(State {
            open_streams: 0,
            allowed_streams: streams,
            processed: 0,
            last: None,
            session: Session::default(),
        });
        let connection = Self {
            number,
            commands,
            state,
        };
        (connection, received)
    }

    /// Gives APNs what it remembers about the connection.
    pub fn with_session<T>(&self, use_it: impl FnOnce(&mut Session) -> T) -> T {
        use_it(&mut self.state().session)
    }

    pub fn allow_streams(&self, streams: u32) {
        let mut state = self.state();
        if state.allowed_streams < streams {
            state.allowed_streams = streams;
            drop(state);
            self.command(Command::AllowStreams(streams));
        }
    }

    pub fn go_away(&self, text: Bytes) {
        let mut state = self.state();
        if state.last.is_none() {
            let last = state.processed;
            state.last = Some(last);
            drop(state);
            self.command(Command::GoAway(last, text));
        }
    }

    pub fn close(&self) {
        self.command(Command::Close);
    }

    /// Whether the stream may still be processed. The goodbye of the server then covers it.
    pub fn process(&self, stream: u32) -> bool {
        let mut state = self.state();
        if state.last.is_some_and(|last| stream > last) {
            return false;
        }
        state.processed = state.processed.max(stream);
        true
    }

    fn open(self: &Arc<Self>) -> Option<OpenStream> {
        let mut state = self.state();
        if state.open_streams >= state.allowed_streams {
            return None;
        }
        state.open_streams += 1;
        Some(OpenStream(Arc::clone(self)))
    }

    fn command(&self, command: Command) {
        // The connection has ended when nobody receives it.
        let _ = self.commands.send(command);
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

struct OpenStream(Arc<Connection>);

impl Drop for OpenStream {
    fn drop(&mut self) {
        self.0.state().open_streams -= 1;
    }
}

pub(super) async fn serve(shared: Arc<Shared>, stream: TlsStream<TcpStream>, service: Service) {
    let is_http2 = stream.get_ref().1.alpn_protocol() == Some(b"h2");
    let is_apns = matches!(service, Service::Apns | Service::ApnsSandbox);
    if is_http2 {
        let first_streams = is_apns.then(|| shared.current().behaviour.first_streams);
        // A client that ends its connection is no problem of the simulator.
        let _ = serve_http2(shared, stream, service, first_streams).await;
    } else if is_apns {
        shared
            .records
            .note(service, "a connection without HTTP/2".to_owned());
    } else {
        let _ = serve_http1(shared, stream, service).await;
    }
}

async fn serve_http2(
    shared: Arc<Shared>,
    stream: TlsStream<TcpStream>,
    service: Service,
    first_streams: Option<u32>,
) -> Result<(), h2::Error> {
    let streams = shared.current().behaviour.streams;
    let first_streams = first_streams.map_or(streams, |first| first.min(streams));
    let number = shared.records.opened_connection();
    let (connection, mut commands) = Connection::new(number, first_streams);
    let connection = Arc::new(connection);

    let changes = Changes::default();
    changes.set_streams(first_streams);
    let mut http = h2::server::Builder::new()
        .max_concurrent_streams(streams)
        .initial_window_size(WINDOW_BYTES)
        .initial_connection_window_size(16 * WINDOW_BYTES)
        .max_local_error_reset_streams(None)
        .handshake::<_, Bytes>(Frames::new(stream, changes.clone()))
        .await?;
    loop {
        tokio::select! {
            accepted = http.accept() => {
                let Some(accepted) = accepted else {
                    return Ok(());
                };
                let (request, mut response) = accepted?;
                let Some(open) = connection.open() else {
                    response.send_reset(Reason::REFUSED_STREAM);
                    continue;
                };
                let shared = Arc::clone(&shared);
                tokio::spawn(async move {
                    answer_http2(&shared, &open.0, service, request, response).await;
                });
            }
            Some(command) = commands.recv() => match command {
                Command::AllowStreams(streams) => {
                    changes.set_streams(streams);
                    if http.set_initial_window_size(WINDOW_BYTES).is_err() {
                        let connection = Arc::clone(&connection);
                        tokio::spawn(async move {
                            sleep(SETTINGS_RETRY).await;
                            connection.command(Command::AllowStreams(streams));
                        });
                    }
                }
                Command::GoAway(last, text) => {
                    changes.set_go_away(last, text);
                    http.graceful_shutdown();
                }
                Command::Close => return Ok(()),
            }
        }
    }
}

async fn answer_http2(
    shared: &Shared,
    connection: &Connection,
    service: Service,
    request: Request<RecvStream>,
    mut response: SendResponse<Bytes>,
) {
    let stream = response.stream_id().as_u32();
    let (parts, mut body) = request.into_parts();
    let mut bytes = Vec::new();
    while let Some(chunk) = body.data().await {
        let Ok(chunk) = chunk else {
            return;
        };
        let _ = body.flow_control().release_capacity(chunk.len());
        bytes.extend_from_slice(&chunk);
        if bytes.len() > MAX_BODY_BYTES {
            response.send_reset(Reason::ENHANCE_YOUR_CALM);
            return;
        }
    }
    let arrived = arrived(service, parts, bytes.into());
    let answer = match shared.end(connection, stream, arrived).await {
        Ending::Answer(answer) => answer,
        Ending::GoAway { text, answer } => {
            connection.go_away(Bytes::from(text.into_owned()));
            match answer {
                Some(answer) => answer,
                None => return response.send_reset(Reason::REFUSED_STREAM),
            }
        }
        Ending::Refuse => return response.send_reset(Reason::REFUSED_STREAM),
        Ending::Reset => return response.send_reset(Reason::INTERNAL_ERROR),
        Ending::Silence => return until_reset(&mut response).await,
        Ending::Close => {
            connection.close();
            // `h2` would reset the stream first if this dropped it before the connection ends.
            return until_reset(&mut response).await;
        }
    };
    let body = Bytes::from(answer.body.clone().into_owned());
    // The client may be gone, which is its right.
    if let Ok(mut stream) = response.send_response(head_of(&answer), body.is_empty())
        && !body.is_empty()
    {
        let _ = stream.send_data(body, true);
    }
}

async fn until_reset(response: &mut SendResponse<Bytes>) {
    let _ = std::future::poll_fn(|context| response.poll_reset(context)).await;
}

async fn serve_http1(
    shared: Arc<Shared>,
    stream: TlsStream<TcpStream>,
    service: Service,
) -> Result<(), hyper::Error> {
    let number = shared.records.opened_connection();
    let (connection, mut commands) = Connection::new(number, 1);
    let connection = &connection;
    let shared = &shared;
    let service = service_fn(move |request: Request<Incoming>| async move {
        let (parts, body) = request.into_parts();
        let body = Limited::new(body, MAX_BODY_BYTES).collect().await;
        let body = body.map_err(io::Error::other)?.to_bytes();
        let arrived = arrived(service, parts, body);
        answer_http1(shared.end(connection, 0, arrived)).await
    });
    let mut http = pin!(http1::Builder::new().serve_connection(TokioIo::new(stream), service));
    tokio::select! {
        result = http.as_mut() => result,
        _ = commands.recv() => Ok(()),
    }
}

/// HTTP/1.1 has no way to refuse a request, so everything but an answer ends the connection.
async fn answer_http1(
    ending: impl Future<Output = Ending>,
) -> Result<Response<Full<Bytes>>, io::Error> {
    let answer = match ending.await {
        Ending::Answer(answer)
        | Ending::GoAway {
            answer: Some(answer),
            ..
        } => answer,
        Ending::Silence => pending().await,
        _ => return Err(io::ErrorKind::ConnectionAborted.into()),
    };
    let body = Full::new(Bytes::from(answer.body.clone().into_owned()));
    Ok(head_of(&answer).map(|()| body))
}

fn arrived(service: Service, parts: Parts, body: Bytes) -> Arrived {
    let host = parts.headers.get(header::HOST);
    let host = host.and_then(|host| host.to_str().ok()).unwrap_or_default();
    let authority = parts
        .uri
        .authority()
        .map_or(host, |authority| authority.as_str());
    let path = parts.uri.path_and_query();
    let path = path.map_or("/", |path| path.as_str()).to_owned();
    Arrived {
        service: service.of_path(&path),
        method: parts.method,
        path,
        authority: authority.to_owned(),
        headers: parts.headers,
        body,
    }
}

fn head_of(answer: &Answer) -> Response<()> {
    let mut head = Response::builder().status(answer.status);
    for (name, value) in &answer.headers {
        head = head.header(name.as_ref(), value.as_ref());
    }
    head.body(()).expect("the answers have valid headers")
}
