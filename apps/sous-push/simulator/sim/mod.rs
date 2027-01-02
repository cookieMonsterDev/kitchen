//! Simulated providers: Apple, Firebase and push services for the web. They check requests like the
//! real ones, note what is wrong, and answer as they are told.
//!
//! The end-to-end tests include this module by its path.

pub mod apns;
mod apns_channels;
pub mod behaviour;
mod connection;
pub mod credentials;
mod fcm;
mod frames;
pub mod harmonyos;
mod hms;
mod jwt;
pub mod local;
pub mod record;
pub mod subscription;
mod ubuntu_touch;
pub mod web_push;
mod wns;

use std::{
    io,
    net::SocketAddr,
    sync::{Arc, PoisonError, RwLock},
};

use jiff::Timestamp;
use serde_json::Value;
use tokio::{
    net::{TcpListener, TcpStream},
    task::JoinSet,
    time::sleep,
};
use tokio_rustls::TlsAcceptor;

use self::{
    behaviour::{Answer, Behaviour, Current, Ending, Service},
    connection::{Arrived, Connection},
    credentials::{Credentials, application_server_key},
    jwt::Checked as CheckedTokens,
    record::{Keep, Outcome, Pushed, Recorded, Records},
};

/// What answers at an address.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Place {
    /// All services, by the name that the client asks for.
    All,
    One(Service),
    /// A small push server that has only HTTP/1.1.
    Http1(Service),
}

/// Stops when it is dropped.
pub struct Simulator {
    shared: Arc<Shared>,
    tasks: JoinSet<()>,
}

struct Shared {
    credentials: Arc<Credentials>,
    vapid_public_keys: [String; 2],
    current: RwLock<Arc<Current>>,
    records: Records,
    apns_tokens: CheckedTokens<Option<apns::Signed>>,
    apns_channels: apns_channels::Channels,
    vapid_tokens: CheckedTokens<Option<web_push::Signed>>,
    web_push_keys: web_push::Seen,
    google: fcm::Google,
    hms: hms::Hms,
    harmonyos_tokens: CheckedTokens<Option<harmonyos::Signed>>,
    wns: wns::Wns,
}

/// What a service thinks about a request.
#[derive(Default)]
struct Checked {
    /// The answer, when the request is wrong or over a limit.
    refused: Option<Answer>,
    device: String,
    content: Value,
    notes: Vec<String>,
}

impl Simulator {
    pub fn new(credentials: Arc<Credentials>, behaviour: Behaviour, keep: Keep) -> Self {
        let shared = Shared {
            vapid_public_keys: [&credentials.vapid_key, &credentials.old_vapid_key]
                .map(application_server_key),
            credentials,
            current: RwLock::new(Arc::new(Current::new(behaviour))),
            records: Records::new(keep),
            apns_tokens: CheckedTokens::default(),
            apns_channels: apns_channels::Channels::default(),
            vapid_tokens: CheckedTokens::default(),
            web_push_keys: web_push::Seen::default(),
            google: fcm::Google::default(),
            hms: hms::Hms::default(),
            harmonyos_tokens: CheckedTokens::default(),
            wns: wns::Wns::default(),
        };
        Self {
            shared: Arc::new(shared),
            tasks: JoinSet::new(),
        }
    }

    pub async fn listen(&mut self, address: SocketAddr, place: Place) -> io::Result<SocketAddr> {
        let protocols: &[&[u8]] = match place {
            Place::One(Service::Apns | Service::ApnsSandbox | Service::ApnsChannels) => &[b"h2"],
            Place::All | Place::One(_) => &[b"h2", b"http/1.1"],
            Place::Http1(_) => &[b"http/1.1"],
        };
        let acceptor = self.shared.credentials.acceptor(protocols);
        let listener = TcpListener::bind(address).await?;
        let address = listener.local_addr()?;
        let shared = Arc::clone(&self.shared);
        self.tasks.spawn(accept(shared, listener, acceptor, place));
        Ok(address)
    }

    pub fn records(&self) -> &Records {
        &self.shared.records
    }

    /// Applies to the next requests. Limits of streams apply to the next connections.
    pub fn set_behaviour(&self, behaviour: Behaviour) {
        let current = Arc::new(Current::new(behaviour));
        let mut place = self
            .shared
            .current
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        *place = current;
    }

    /// Google, Huawei HMS and WNS do not know the access tokens any more that they gave out.
    pub fn forget_access_tokens(&self) {
        self.shared.google.forget_tokens();
        self.shared.hms.forget_tokens();
        self.shared.wns.forget_tokens();
    }
}

async fn accept(shared: Arc<Shared>, listener: TcpListener, acceptor: TlsAcceptor, place: Place) {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                // Accepting fails when the client is gone already.
                if let Ok((stream, _)) = accepted {
                    connections.spawn(secure(Arc::clone(&shared), stream, acceptor.clone(), place));
                }
            }
            Some(_) = connections.join_next() => {}
        }
    }
}

async fn secure(shared: Arc<Shared>, stream: TcpStream, acceptor: TlsAcceptor, place: Place) {
    let _ = stream.set_nodelay(true);
    // Tests connect without a valid CA on purpose.
    let Ok(stream) = acceptor.accept(stream).await else {
        return;
    };
    let service = match place {
        Place::All => Service::of_host(stream.get_ref().1.server_name()),
        Place::One(service) | Place::Http1(service) => service,
    };
    connection::serve(shared, stream, service).await;
}

impl Shared {
    fn current(&self) -> Arc<Current> {
        let current = self.current.read().unwrap_or_else(PoisonError::into_inner);
        Arc::clone(&current)
    }

    /// Checks and records a request, and says how it ends.
    async fn end(&self, connection: &Connection, stream: u32, request: Arrived) -> Ending {
        let arrived_at = Timestamp::now();
        let current = self.current();
        let behaviour = &current.behaviour;
        let mut checked = match request.service {
            Service::Apns | Service::ApnsSandbox => {
                apns::check(self, behaviour, connection, &request)
            }
            Service::ApnsChannels => apns_channels::check(self, &request),
            Service::Fcm => fcm::check(self, behaviour, &request),
            Service::FcmTopics => fcm::check_topics(self, &request),
            Service::GoogleLogin => fcm::log_in(self, &request),
            Service::WebPush => web_push::check(self, &request),
            Service::Hms => hms::check(self, &request),
            Service::HmsLogin => hms::log_in(self, &request),
            Service::Harmonyos => harmonyos::check(self, &request),
            Service::UbuntuTouch => ubuntu_touch::check(self, &request),
            Service::Wns => wns::check(self, &request),
            Service::WnsLogin => wns::log_in(self, &request),
        };
        for note in std::mem::take(&mut checked.notes) {
            self.records.note(request.service, note);
        }
        let ending = match checked.refused.take() {
            Some(answer) => Ending::Answer(answer),
            None => self.end_correct(&current, &request, &checked.device),
        };
        let delay = behaviour.delay();
        if !delay.is_zero() {
            sleep(delay).await;
        }
        let ending = finish(behaviour, connection, stream, &request, ending);
        self.record(connection, request, checked, arrived_at, &ending);
        ending
    }

    fn end_correct(&self, current: &Current, request: &Arrived, device: &str) -> Ending {
        if let Some(ending) = current.ending(request.service, device) {
            return ending;
        }
        let is_gone = current.behaviour.is_gone(device);
        Ending::Answer(match request.service {
            Service::Apns | Service::ApnsSandbox if is_gone => apns::gone(),
            Service::Apns | Service::ApnsSandbox => Answer::new(200),
            Service::Fcm | Service::FcmTopics if is_gone => fcm::gone(),
            Service::Fcm => fcm::accepted(device),
            Service::FcmTopics => fcm::topics(&current.behaviour, request, device),
            Service::GoogleLogin => fcm::logged_in(self, &current.behaviour),
            Service::WebPush if is_gone => web_push::gone(request),
            Service::WebPush => web_push::accepted(request),
            Service::ApnsChannels => apns_channels::respond(self, request),
            Service::Hms if is_gone => hms::gone(device),
            Service::Hms => hms::accepted(device),
            Service::HmsLogin => hms::logged_in(self, &current.behaviour),
            Service::Harmonyos if is_gone => harmonyos::gone(device),
            Service::Harmonyos => harmonyos::accepted(device),
            Service::UbuntuTouch if is_gone => ubuntu_touch::gone(),
            Service::UbuntuTouch => ubuntu_touch::accepted(),
            Service::Wns if is_gone => wns::gone(),
            Service::Wns => wns::accepted(device),
            Service::WnsLogin => wns::logged_in(self, &current.behaviour),
        })
    }

    fn record(
        &self,
        connection: &Connection,
        request: Arrived,
        checked: Checked,
        arrived_at: Timestamp,
        ending: &Ending,
    ) {
        let outcome = match ending {
            Ending::Answer(answer)
            | Ending::GoAway {
                answer: Some(answer),
                ..
            } => Outcome::Answered(answer.status),
            Ending::GoAway { answer: None, .. } | Ending::Refuse => Outcome::NotProcessed,
            Ending::Reset | Ending::Silence | Ending::Close => Outcome::NoAnswer,
        };
        let keeps = self.records.keeps();
        let Checked {
            device, content, ..
        } = checked;
        let ours = ours(request.service, &content);
        let probe = probe(ours.data);
        self.records.add(
            Pushed {
                service: request.service,
                device: &device,
                identity: ours.id.as_deref().or(probe.map(|(text, ..)| text)),
                probe: probe.map(|(_, group, due_us)| (group, due_us)),
                arrived_us: arrived_at.as_microsecond(),
                outcome,
            },
            keeps.then(|| Recorded {
                service: request.service,
                connection: connection.number,
                at: arrived_at,
                method: request.method.to_string(),
                authority: request.authority,
                path: request.path,
                headers: texts(&request.headers),
                body: request.body.to_vec(),
                message_id: ours.id.clone(),
                device: device.clone(),
                content: content.clone(),
                outcome,
            }),
        );
    }
}

fn finish(
    behaviour: &Behaviour,
    connection: &Connection,
    stream: u32,
    request: &Arrived,
    ending: Ending,
) -> Ending {
    if matches!(ending, Ending::Refuse | Ending::GoAway { answer: None, .. }) {
        return ending;
    }
    if !connection.process(stream) {
        return Ending::Refuse;
    }
    if !matches!(request.service, Service::Apns | Service::ApnsSandbox) {
        return ending;
    }
    match ending {
        Ending::Answer(answer) => {
            Ending::Answer(apns::finish(behaviour, connection, request, answer))
        }
        Ending::GoAway {
            text,
            answer: Some(answer),
        } => Ending::GoAway {
            text,
            answer: Some(apns::finish(behaviour, connection, request, answer)),
        },
        other => other,
    }
}

/// What sous-push added to a notification for the app, and the data of the message.
struct Ours<'a> {
    id: Option<String>,
    data: &'a Value,
}

fn ours(service: Service, content: &Value) -> Ours<'_> {
    let message = &content["message"];
    let apple = &message["apns"]["payload"];
    if service == Service::Hms {
        let id = message["data"]
            .as_str()
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
            .and_then(|data| data["sous_push"]["id"].as_str().map(str::to_owned));
        return Ours { id, data: content };
    }
    if service == Service::Harmonyos {
        let payload = &content["payload"];
        let id = payload["notification"]["clickAction"]["data"]["sous_push"]["id"]
            .as_str()
            .map(str::to_owned)
            .or_else(|| {
                payload["extraData"]
                    .as_str()
                    .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                    .and_then(|data| data["sous_push"]["id"].as_str().map(str::to_owned))
            });
        return Ours { id, data: content };
    }
    if service == Service::UbuntuTouch {
        let id = content["data"]["message"]["sous_push"]["id"]
            .as_str()
            .map(str::to_owned);
        return Ours { id, data: content };
    }
    let data = match service {
        Service::WebPush => &content["notification"]["data"],
        // Apple devices get the common data too, so it may be in either.
        Service::Fcm if apple["sous_push"].is_object() || apple["bench"].is_string() => apple,
        Service::Fcm => &message["data"],
        Service::Apns
        | Service::ApnsSandbox
        | Service::ApnsChannels
        | Service::FcmTopics
        | Service::GoogleLogin
        | Service::Hms
        | Service::HmsLogin
        | Service::Harmonyos
        | Service::UbuntuTouch
        | Service::Wns
        | Service::WnsLogin => content,
    };
    let id = match &data["sous_push"] {
        // The data of FCM has only texts.
        Value::String(text) => {
            let value: Value = serde_json::from_str(text).unwrap_or_default();
            value["id"].as_str().map(str::to_owned)
        }
        value => value["id"].as_str().map(str::to_owned),
    };
    Ours { id, data }
}

/// Benchmarks send `bench: "<group>.<time in microseconds>.<number>"` in the data of a message.
fn probe(data: &Value) -> Option<(&str, &str, i64)> {
    let text = data["bench"].as_str()?;
    let (group, rest) = text.split_once('.')?;
    let (due_us, _) = rest.split_once('.')?;
    Some((text, group, due_us.parse().ok()?))
}

fn texts(headers: &http::HeaderMap) -> Vec<(String, String)> {
    let texts = headers.iter().map(|(name, value)| {
        let value = String::from_utf8_lossy(value.as_bytes());
        (name.to_string(), value.into_owned())
    });
    texts.collect()
}
