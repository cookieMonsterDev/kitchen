//! Work, connections without a network, and a server that speaks HTTP/2 frame by frame, for the tests
//! of the transport. They run with a paused clock.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use bytes::{Buf, Bytes, BytesMut};
use http::{HeaderMap, HeaderValue};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, DuplexStream, duplex},
    sync::{Notify, mpsc},
    time::{Instant, sleep, timeout},
};

use super::{
    Alpn, Answer, ConnectionLimits, PushRequest, SendError, Target, TargetHandle, Work,
    connector::{Dial, Http, Opened},
    pool,
};
use crate::{
    model::ProviderKind,
    providers::TargetKey,
    reason::{Reason, Refusal},
    shutdown::Shutdown,
    testing::APP,
};

/// Longer than anything takes without a wait, and shorter than all waits of the transport.
pub const MOMENT: Duration = Duration::from_millis(1);

pub fn target(provider: ProviderKind, authority: &str) -> Target {
    let is_from_device = provider == ProviderKind::WebPush;
    Target {
        key: TargetKey {
            app: APP.into(),
            provider,
            scope: "".into(),
        },
        authority: authority.parse().unwrap(),
        alpn: if is_from_device {
            Alpn::H2OrHttp1
        } else {
            Alpn::H2
        },
        is_from_device,
        is_known_server: false,
        limits: ConnectionLimits {
            max_connections: 3,
            starts_with_one: provider == ProviderKind::Apns,
        },
    }
}

/// A job is a number, and also the body of its request.
pub struct Job(pub u32);

pub type JobResult = Result<(u16, Bytes), SendError>;

/// Work that checks that each job that was taken comes back exactly once.
#[derive(Default)]
pub struct TestWork {
    state: Mutex<State>,
    added: Notify,
    returned: Notify,
}

#[derive(Default)]
struct State {
    urgent: VecDeque<u32>,
    others: VecDeque<u32>,
    taken: BTreeSet<u32>,
    results: Vec<(u32, JobResult)>,
    unreachable: Vec<(SendError, Instant)>,
    closed: Vec<&'static str>,
    refused: BTreeSet<u32>,
    broken: BTreeSet<u32>,
    sends_again: bool,
    headers: HeaderMap,
    padding: usize,
}

impl TestWork {
    pub fn new(jobs: impl IntoIterator<Item = u32>) -> Arc<Self> {
        let work = Self::default();
        work.add(jobs);
        Arc::new(work)
    }

    pub fn add(&self, jobs: impl IntoIterator<Item = u32>) {
        self.lock().others.extend(jobs);
        self.added.notify_waiters();
    }

    pub fn add_urgent(&self, jobs: impl IntoIterator<Item = u32>) {
        self.lock().urgent.extend(jobs);
        self.added.notify_waiters();
    }

    /// The request of this job is refused.
    pub fn refuse(&self, job: u32) {
        self.lock().refused.insert(job);
    }

    /// The request of this job panics.
    pub fn panic_at(&self, job: u32) {
        self.lock().broken.insert(job);
    }

    /// What the provider did not process goes out again, as in the dispatcher.
    pub fn send_again(&self) {
        self.lock().sends_again = true;
    }

    /// Those of all requests.
    pub fn set_headers(&self, headers: HeaderMap) {
        self.lock().headers = headers;
    }

    /// Makes the bodies longer.
    pub fn pad(&self, bytes: usize) {
        self.lock().padding = bytes;
    }

    pub fn waiting(&self) -> usize {
        let state = self.lock();
        state.urgent.len() + state.others.len()
    }

    pub fn unreachable(&self) -> Vec<(SendError, Instant)> {
        self.lock().unreachable.clone()
    }

    /// Why connections ended.
    pub fn closed(&self) -> Vec<&'static str> {
        self.lock().closed.clone()
    }

    /// The results so far.
    pub fn results(&self) -> BTreeMap<u32, JobResult> {
        self.lock().results.iter().cloned().collect()
    }

    /// Waits until this many jobs have come back.
    pub async fn wait_for(&self, count: usize) -> BTreeMap<u32, JobResult> {
        let has_all = async {
            loop {
                let returned = self.returned.notified();
                tokio::pin!(returned);
                returned.as_mut().enable();
                if self.lock().results.len() >= count {
                    return;
                }
                returned.await;
            }
        };
        timeout(Duration::from_hours(1), has_all).await.unwrap();
        assert_eq!(self.lock().results.len(), count);
        self.results()
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }
}

impl Work for TestWork {
    type Job = Job;

    fn take(&self, free: usize, reserve: usize, jobs: &mut Vec<Job>) {
        assert!(free > 0 && reserve <= free && jobs.is_empty());
        let mut state = self.lock();
        while jobs.len() < free {
            let next = match state.urgent.pop_front() {
                Some(job) => Some(job),
                None if jobs.len() < free - reserve => state.others.pop_front(),
                None => None,
            };
            let Some(job) = next else { break };
            assert!(state.taken.insert(job), "{job} is already out");
            jobs.push(Job(job));
        }
    }

    async fn wanted(&self, only_urgent: bool) {
        loop {
            let added = self.added.notified();
            tokio::pin!(added);
            added.as_mut().enable();
            let has_urgent = !self.lock().urgent.is_empty();
            if has_urgent || !only_urgent && self.waiting() > 0 {
                return;
            }
            added.await;
        }
    }

    fn request(&self, Job(job): &mut Job) -> Result<PushRequest, Refusal> {
        let state = self.lock();
        let (is_refused, is_broken) = (state.refused.contains(job), state.broken.contains(job));
        let (headers, padding) = (state.headers.clone(), state.padding);
        drop(state);
        assert!(!is_broken, "the request of {job}");
        if is_refused {
            return Err(Reason::DeviceRemoved.into());
        }
        Ok(PushRequest {
            path: format!("/{job}").parse().unwrap(),
            headers,
            body: format!("{job}{}", " ".repeat(padding)).into(),
        })
    }

    fn done(&self, jobs: &mut Vec<(Job, Result<Answer, SendError>)>) {
        let mut state = self.lock();
        for (Job(job), result) in jobs.drain(..) {
            assert!(state.taken.remove(&job), "{job} is not out");
            if state.sends_again && result.as_ref().is_err_and(is_not_processed) {
                state.others.push_front(job);
                self.added.notify_waiters();
                continue;
            }
            let result = result.map(|answer| (answer.status.as_u16(), answer.body));
            state.results.push((job, result));
        }
        self.returned.notify_waiters();
    }

    fn unreachable(&self, error: SendError, retry_at: Instant) {
        self.lock().unreachable.push((error, retry_at));
    }

    fn closed(&self, reason: &'static str) {
        self.lock().closed.push(reason);
    }
}

fn is_not_processed(error: &SendError) -> bool {
    *error == SendError::NotProcessed
}

/// Opens connections in memory.
pub struct TestDial {
    servers: mpsc::UnboundedSender<DuplexStream>,
    http: Http,
    is_down: Arc<Mutex<bool>>,
}

impl Dial for TestDial {
    type Stream = DuplexStream;

    async fn open(&self, _: &Target) -> Opened<DuplexStream> {
        if *self.is_down.lock().unwrap() {
            return Err(SendError::Unreachable("down"));
        }
        let (client, server) = duplex(1 << 20);
        let _ = self.servers.send(server);
        Ok((client, self.http))
    }
}

/// A running pool, and the other ends of its connections.
pub struct Setup {
    pub handle: TargetHandle,
    pub shutdown: Shutdown,
    servers: mpsc::UnboundedReceiver<DuplexStream>,
    is_down: Arc<Mutex<bool>>,
}

impl Setup {
    pub fn new(work: &Arc<TestWork>, target: Target, http: Http) -> Self {
        let (sender, servers) = mpsc::unbounded_channel();
        let is_down = Arc::<Mutex<bool>>::default();
        let dial = TestDial {
            servers: sender,
            http,
            is_down: Arc::clone(&is_down),
        };
        let shutdown = Shutdown::default();
        Self {
            handle: pool::start(Arc::clone(work), target, dial, shutdown.clone()),
            shutdown,
            servers,
            is_down,
        }
    }

    /// Connections to FCM, which may use all streams at once.
    pub fn h2(work: &Arc<TestWork>) -> Self {
        Self::new(work, target(ProviderKind::Fcm, "fcm.example"), Http::Two)
    }

    pub fn set_down(&self, is_down: bool) {
        *self.is_down.lock().unwrap() = is_down;
    }

    /// The other end of the next connection.
    pub async fn accept(&mut self) -> DuplexStream {
        let server = timeout(Duration::from_hours(25), self.servers.recv());
        server.await.expect("a connection").unwrap()
    }

    /// Whether another connection opened by now.
    pub async fn has_opened(&mut self) -> bool {
        sleep(MOMENT).await;
        !self.servers.is_empty()
    }
}

#[derive(Debug)]
pub struct Frame {
    kind: u8,
    flags: u8,
    pub stream: u32,
    pub payload: Bytes,
}

const DATA: u8 = 0;
const HEADERS: u8 = 1;
const RESET: u8 = 3;
const SETTINGS: u8 = 4;
const PING: u8 = 6;
const GO_AWAY: u8 = 7;

const END_STREAM: u8 = 1;
const ACK: u8 = 1;
const END_HEADERS: u8 = 4;

pub const NO_ERROR: u32 = 0;
pub const INTERNAL_ERROR: u32 = 2;
pub const REFUSED_STREAM: u32 = 7;
pub const CANCEL: u32 = 8;

/// The other end of an HTTP/2 connection. It does only what a test tells it, so it can also do what no
/// library lets a server do.
pub struct H2Server {
    stream: DuplexStream,
    received: BytesMut,
    /// The bodies that are not complete.
    bodies: BTreeMap<u32, String>,
    /// The bytes of the headers of each request.
    pub header_sizes: Vec<usize>,
    /// The streams that the client reset, with the code.
    pub resets: Vec<(u32, u32)>,
    pub pings: usize,
    pub answers_pings: bool,
}

impl H2Server {
    /// `None` leaves the number of streams open.
    pub async fn start(mut stream: DuplexStream, max_streams: Option<u32>) -> Self {
        let mut preface = [0; 24];
        stream.read_exact(&mut preface).await.unwrap();
        assert_eq!(&preface, b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n");
        let mut server = Self {
            stream,
            received: BytesMut::new(),
            bodies: BTreeMap::new(),
            header_sizes: Vec::new(),
            resets: Vec::new(),
            pings: 0,
            answers_pings: true,
        };
        match max_streams {
            Some(count) => server.allow(count).await,
            None => server.send(SETTINGS, 0, 0, &[]).await,
        }
        server
    }

    /// Changes how many streams the client may open.
    pub async fn allow(&mut self, max_streams: u32) {
        let mut setting = vec![0, 3];
        setting.extend(max_streams.to_be_bytes());
        self.send(SETTINGS, 0, 0, &setting).await;
    }

    async fn send(&mut self, kind: u8, flags: u8, stream: u32, payload: &[u8]) {
        let length = u32::try_from(payload.len()).unwrap().to_be_bytes();
        let mut frame = vec![length[1], length[2], length[3], kind, flags];
        frame.extend(stream.to_be_bytes());
        frame.extend(payload);
        // The client may be gone.
        let _ = self.stream.write_all(&frame).await;
    }

    /// `None` when the client has closed the connection. Nothing is lost when it is dropped early.
    async fn frame(&mut self) -> Option<Frame> {
        loop {
            if let Some(head) = self.received.first_chunk::<9>() {
                let length = usize::from(head[0]) << 16 | usize::from(head[1]) << 8;
                let length = length | usize::from(head[2]);
                let (kind, flags) = (head[3], head[4]);
                let stream = u32::from_be_bytes([head[5], head[6], head[7], head[8]]);
                if self.received.len() >= 9 + length {
                    self.received.advance(9);
                    let payload = self.received.split_to(length).freeze();
                    return Some(Frame {
                        kind,
                        flags,
                        stream,
                        payload,
                    });
                }
            }
            if self.stream.read_buf(&mut self.received).await.ok()? == 0 {
                return None;
            }
        }
    }

    /// The stream and the job of the next request.
    pub async fn request(&mut self) -> Option<(u32, u32)> {
        loop {
            let frame = self.frame().await?;
            let body = match frame.kind {
                HEADERS => {
                    self.header_sizes.push(frame.payload.len());
                    self.bodies.entry(frame.stream).or_default()
                }
                DATA => {
                    let body = self.bodies.get_mut(&frame.stream).unwrap();
                    body.push_str(str::from_utf8(&frame.payload).unwrap());
                    body
                }
                RESET => {
                    let code = u32::from_be_bytes(frame.payload.as_ref().try_into().unwrap());
                    self.resets.push((frame.stream, code));
                    continue;
                }
                SETTINGS if frame.flags & ACK == 0 => {
                    self.send(SETTINGS, ACK, 0, &[]).await;
                    continue;
                }
                PING if frame.flags & ACK == 0 => {
                    self.pings += 1;
                    if self.answers_pings {
                        self.send(PING, ACK, 0, &frame.payload).await;
                    }
                    continue;
                }
                _ => continue,
            };
            if frame.flags & END_STREAM != 0 {
                return Some((frame.stream, body.trim_end().parse().unwrap()));
            }
        }
    }

    /// The requests that arrive until nothing comes any more.
    pub async fn requests(&mut self) -> Vec<(u32, u32)> {
        let mut requests = Vec::new();
        while let Ok(Some(request)) = timeout(MOMENT, self.request()).await {
            requests.push(request);
        }
        requests
    }

    pub async fn answer(&mut self, stream: u32, status: u16, body: &str) {
        self.answer_head(stream, status, body.is_empty()).await;
        if !body.is_empty() {
            self.send(DATA, END_STREAM, stream, body.as_bytes()).await;
        }
    }

    pub async fn answer_head(&mut self, stream: u32, status: u16, is_end: bool) {
        // A literal without indexing, whose name is number 8 of the static table.
        let head = format!("\x08\x03{status}");
        let flags = END_HEADERS | if is_end { END_STREAM } else { 0 };
        self.send(HEADERS, flags, stream, head.as_bytes()).await;
    }

    /// A part of a body.
    pub async fn answer_data(&mut self, stream: u32, data: &str) {
        self.send(DATA, 0, stream, data.as_bytes()).await;
    }

    pub async fn reset(&mut self, stream: u32, code: u32) {
        self.send(RESET, 0, stream, &code.to_be_bytes()).await;
    }

    pub async fn go_away(&mut self, last_stream: u32, code: u32, data: &str) {
        let mut payload = last_stream.to_be_bytes().to_vec();
        payload.extend(code.to_be_bytes());
        payload.extend(data.as_bytes());
        self.send(GO_AWAY, 0, 0, &payload).await;
    }

    /// Answers all requests with 200 until the client closes the connection. Returns their jobs.
    pub async fn serve(mut self) -> Vec<u32> {
        let mut jobs = Vec::new();
        while let Some((stream, job)) = self.request().await {
            self.answer(stream, 200, "").await;
            jobs.push(job);
        }
        jobs
    }
}

/// A header with a value that changes, as providers mark it.
pub fn sensitive(value: &str) -> HeaderValue {
    let mut value: HeaderValue = value.parse().unwrap();
    value.set_sensitive(true);
    value
}
