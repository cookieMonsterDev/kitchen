//! Opens a connection: DNS, the check of the address, TCP and TLS.

use std::{
    io,
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use bytes::Bytes;
use futures_util::{StreamExt, future::BoxFuture, stream::FuturesUnordered};
use http::{
    Request, Uri, Version,
    header::CONTENT_LENGTH,
    uri::{Authority, Scheme},
};
use rustls::AlertDescription;
use rustls_pki_types::ServerName;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::{TcpStream, lookup_host},
    sync::Semaphore,
    time::{sleep, timeout},
};
use tokio_rustls::{TlsConnector, client::TlsStream};
use tokio_util::task::AbortOnDropHandle;

use super::{
    AddressPolicy, Alpn, Answer, Blocked, ConnectionLimits, MAX_ANSWER_BYTES, SendError, Target,
    TlsConfig, addresses::literal_address, tls,
};
use crate::{model::ProviderKind, providers::TargetKey};

/// The time for everything together.
const OPEN_TIMEOUT: Duration = Duration::from_secs(10);
/// The time for one address.
const TCP_TIMEOUT: Duration = Duration::from_secs(5);
/// How long one address is alone before the next one is tried too, from
/// [RFC 8305](https://www.rfc-editor.org/rfc/rfc8305.html#section-5).
const NEXT_ADDRESS: Duration = Duration::from_millis(250);
const HTTPS_PORT: u16 = 443;

/// How many push servers that nobody knows are looked up at the same time. A question without an answer
/// keeps its thread for up to a minute, and everything that needs DNS shares the threads.
const MAX_LOOKUPS_OF_STRANGERS: usize = 64;

const NO_H2: &str = "the server does not speak HTTP/2";

/// Finds the addresses of a host. Tests replace it.
pub trait Resolve: Send + Sync + 'static {
    fn resolve<'a>(&'a self, host: &'a str) -> BoxFuture<'a, io::Result<Vec<IpAddr>>>;
}

/// The DNS of the system, asked again for each connection.
pub struct SystemDns;

impl Resolve for SystemDns {
    fn resolve<'a>(&'a self, host: &'a str) -> BoxFuture<'a, io::Result<Vec<IpAddr>>> {
        Box::pin(async move {
            let addresses = lookup_host((host, HTTPS_PORT)).await?;
            Ok(addresses.map(|address| address.ip()).collect())
        })
    }
}

/// What the server chose to speak.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Http {
    Two,
    One,
}

pub(super) type Opened<S> = Result<(S, Http), SendError>;

/// Opens the connections of a pool. Its tests have no network.
pub(super) trait Dial: Send + Sync + 'static {
    type Stream: AsyncRead + AsyncWrite + Unpin + Send + 'static;

    fn open(&self, target: &Target) -> impl Future<Output = Opened<Self::Stream>> + Send;
}

#[derive(Clone)]
pub struct Connector {
    tls: TlsConfig,
    policy: Arc<AddressPolicy>,
    dns: Arc<dyn Resolve>,
    strangers: Arc<Semaphore>,
}

impl Connector {
    pub fn new(tls: TlsConfig, policy: AddressPolicy, dns: Arc<dyn Resolve>) -> Self {
        Self {
            tls,
            policy: Arc::new(policy),
            dns,
            strangers: Arc::new(Semaphore::new(MAX_LOOKUPS_OF_STRANGERS)),
        }
    }

    /// Sends a single HTTP/2 request over a dedicated TLS connection (used for Apple's broadcast
    /// channel management host).
    pub async fn send_h2(
        &self,
        authority: Authority,
        request: Request<Bytes>,
        request_timeout: Duration,
    ) -> Result<Answer, SendError> {
        let target = Target {
            key: TargetKey {
                app: "".into(),
                provider: ProviderKind::Apns,
                scope: authority.as_str().into(),
            },
            authority: authority.clone(),
            alpn: Alpn::H2,
            is_from_device: false,
            is_known_server: false,
            limits: ConnectionLimits {
                max_connections: 1,
                starts_with_one: true,
            },
        };
        let work = async {
            let (stream, _) = self.open(&target).await?;
            let (sender, connection) = h2::client::Builder::new()
                .enable_push(false)
                .initial_max_send_streams(1)
                .initial_window_size(MAX_ANSWER_BYTES as u32)
                .handshake::<_, Bytes>(stream)
                .await
                .map_err(|_| SendError::Unreachable("HTTP/2 handshake failed"))?;
            let _driver = AbortOnDropHandle::new(tokio::spawn(async move {
                let _ = connection.await;
            }));
            let mut sender = sender
                .ready()
                .await
                .map_err(|_| SendError::Unreachable("HTTP/2 connection closed"))?;
            let (mut parts, body) = request.into_parts();
            let path = parts
                .uri
                .path_and_query()
                .cloned()
                .unwrap_or_else(|| http::uri::PathAndQuery::from_static("/"));
            parts.uri = Uri::builder()
                .scheme(Scheme::HTTPS)
                .authority(authority)
                .path_and_query(path)
                .build()
                .map_err(|_| SendError::Unreachable("invalid HTTP/2 URI"))?;
            parts.version = Version::HTTP_2;
            parts.headers.insert(
                CONTENT_LENGTH,
                body.len().to_string().parse().expect("digits"),
            );
            let head = Request::from_parts(parts, ());
            let (response_future, mut send_stream) = sender
                .send_request(head, body.is_empty())
                .map_err(|_| SendError::NotProcessed)?;
            if !body.is_empty() {
                send_stream
                    .send_data(body, true)
                    .map_err(|_| SendError::NoAnswer)?;
            }
            let response = response_future.await.map_err(|_| SendError::NoAnswer)?;
            let status = response.status();
            let headers = response.headers().clone();
            let mut body_stream = response.into_body();
            let mut bytes = Vec::new();
            while let Some(chunk) = body_stream.data().await {
                let chunk = chunk.map_err(|_| SendError::NoAnswer)?;
                let remaining = MAX_ANSWER_BYTES.saturating_sub(bytes.len());
                if remaining > 0 {
                    bytes.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
                }
                let _ = body_stream.flow_control().release_capacity(chunk.len());
                if bytes.len() >= MAX_ANSWER_BYTES {
                    break;
                }
            }
            Ok(Answer {
                status,
                headers,
                body: bytes.into(),
            })
        };
        timeout(request_timeout, work)
            .await
            .unwrap_or(Err(SendError::NoAnswer))
    }

    /// The addresses of a target. When a device named the host, one blocked address refuses all.
    async fn addresses(&self, target: &Target) -> Result<Vec<IpAddr>, SendError> {
        let host = target.authority.host();
        let addresses = match literal_address(host) {
            Some(address) => vec![address],
            None => self
                .look_up(target)
                .await
                .map_err(|_| SendError::Unreachable("DNS did not find the host"))?,
        };
        if target.is_from_device {
            for address in &addresses {
                self.policy
                    .check(host, *address)
                    .map_err(|Blocked| SendError::Blocked)?;
            }
        }
        Ok(addresses)
    }

    async fn look_up(&self, target: &Target) -> io::Result<Vec<IpAddr>> {
        let mut place = None;
        if target.is_stranger() {
            let strangers = Arc::clone(&self.strangers);
            place = strangers.acquire_owned().await.ok();
        }
        let (dns, host) = (Arc::clone(&self.dns), target.authority.host().to_owned());
        // It goes on when nobody waits for it any more, as its thread does, and keeps its place.
        let lookup = tokio::spawn(async move {
            let _place = place;
            dns.resolve(&host).await
        });
        lookup.await?
    }

    async fn start_tls(&self, target: &Target, tcp: TcpStream) -> Opened<TlsStream<TcpStream>> {
        let host = target.authority.host();
        let name = match literal_address(host) {
            Some(address) => ServerName::from(address),
            None => ServerName::try_from(host.to_owned())
                .map_err(|_| SendError::Unreachable("the host has no valid name"))?,
        };
        let connector = TlsConnector::from(self.tls.client(target.alpn));
        let stream = connector
            .connect(name, tcp)
            .await
            .map_err(|error| SendError::Unreachable(tls_problem(&error)))?;
        let is_h2 = stream.get_ref().1.alpn_protocol() == Some(tls::H2);
        match target.alpn {
            Alpn::Http1 => Ok((stream, Http::One)),
            _ if is_h2 => Ok((stream, Http::Two)),
            Alpn::H2OrHttp1 => Ok((stream, Http::One)),
            Alpn::H2 => Err(SendError::Unreachable(NO_H2)),
        }
    }
}

impl Dial for Connector {
    type Stream = TlsStream<TcpStream>;

    /// Connects to exactly the addresses that were checked. The certificate must have the name of the
    /// host.
    async fn open(&self, target: &Target) -> Opened<Self::Stream> {
        let open = async {
            let addresses = self.addresses(target).await?;
            let port = target.authority.port_u16().unwrap_or(HTTPS_PORT);
            let tcp = connect_to_any(&addresses, port).await?;
            self.start_tls(target, tcp).await
        };
        let too_slow = SendError::Unreachable("the connection took too long to open");
        timeout(OPEN_TIMEOUT, open).await.unwrap_or(Err(too_slow))
    }
}

/// The first address that answers is used. One that does not, such as those of a broken IPv6 network,
/// only delays the next one.
async fn connect_to_any(addresses: &[IpAddr], port: u16) -> Result<TcpStream, SendError> {
    let mut problem = "the host has no address";
    let mut waiting = addresses.iter();
    let mut connecting = FuturesUnordered::new();
    loop {
        if let Some(address) = waiting.next() {
            let connect = TcpStream::connect(SocketAddr::new(*address, port));
            connecting.push(timeout(TCP_TIMEOUT, connect));
        }
        let ended = tokio::select! {
            ended = connecting.next() => ended,
            () = sleep(NEXT_ADDRESS), if waiting.len() > 0 => continue,
        };
        problem = match ended {
            Some(Ok(Ok(stream))) if stream.set_nodelay(true).is_ok() => return Ok(stream),
            Some(Ok(_)) => "the server refused the connection",
            Some(Err(_)) => "the server did not answer",
            None => return Err(SendError::Unreachable(problem)),
        };
    }
}

fn tls_problem(error: &io::Error) -> &'static str {
    let error = error.get_ref().and_then(|error| error.downcast_ref());
    match error {
        Some(rustls::Error::InvalidCertificate(_)) => "the certificate of the server is not valid",
        Some(rustls::Error::AlertReceived(AlertDescription::NoApplicationProtocol)) => NO_H2,
        _ => "TLS with the server failed",
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::VecDeque,
        future::pending,
        net::{Ipv4Addr, Ipv6Addr},
        sync::{
            Mutex,
            atomic::{AtomicUsize, Ordering::Relaxed},
        },
        time::SystemTime,
    };

    use futures_util::future::join_all;
    use rcgen::{CertificateParams, CertifiedIssuer, ExtendedKeyUsagePurpose, IsCa, KeyPair};
    use rustls::{ServerConfig, crypto::aws_lc_rs};
    use rustls_pki_types::CertificateDer;
    use tokio::{
        net::{TcpListener, TcpSocket},
        time::Instant,
    };
    use tokio_rustls::TlsAcceptor;

    use super::*;
    use crate::{
        model::ProviderKind,
        providers::TargetKey,
        shutdown::Shutdown,
        transport::{
            connect,
            testing::{MOMENT, TestWork, target},
            tls::{H2, HTTP1},
        },
    };

    const HOST: &str = "push.example";
    const LOOPBACK: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
    const PRIVATE: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));
    const DAY: Duration = Duration::from_hours(24);
    const NOT_VALID: SendError =
        SendError::Unreachable("the certificate of the server is not valid");

    /// Answers each question with the next entry.
    struct TestDns(Mutex<VecDeque<Vec<IpAddr>>>);

    impl TestDns {
        fn new(answers: impl IntoIterator<Item = Vec<IpAddr>>) -> Arc<Self> {
            Arc::new(Self(Mutex::new(answers.into_iter().collect())))
        }
    }

    impl Resolve for TestDns {
        fn resolve<'a>(&'a self, host: &'a str) -> BoxFuture<'a, io::Result<Vec<IpAddr>>> {
            assert_eq!(host, HOST);
            let answer = self.0.lock().unwrap().pop_front();
            Box::pin(async { answer.ok_or_else(|| io::ErrorKind::NotFound.into()) })
        }
    }

    /// A TLS server on the loopback address.
    struct Server {
        root: CertificateDer<'static>,
        port: u16,
        accepted: Arc<AtomicUsize>,
    }

    impl Server {
        /// With a certificate for [`HOST`] that is valid now.
        async fn start(alpn: &[&[u8]]) -> Self {
            Self::with_certificate(alpn, HOST, SystemTime::now()).await
        }

        async fn with_certificate(alpn: &[&[u8]], name: &str, valid_at: SystemTime) -> Self {
            let mut params = CertificateParams::default();
            params.is_ca = IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
            let root = CertifiedIssuer::self_signed(params, KeyPair::generate().unwrap()).unwrap();
            // Apple systems accept no certificate for more than 825 days, nor one without a purpose.
            let mut params = CertificateParams::new([name.to_owned()]).unwrap();
            params.not_before = (valid_at - DAY).into();
            params.not_after = (valid_at + DAY).into();
            params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
            let key = KeyPair::generate().unwrap();
            let certificate = params.signed_by(&key, &root).unwrap();
            let mut config =
                ServerConfig::builder_with_provider(aws_lc_rs::default_provider().into())
                    .with_safe_default_protocol_versions()
                    .unwrap()
                    .with_no_client_auth()
                    .with_single_cert(vec![certificate.der().clone()], key.into())
                    .unwrap();
            config.alpn_protocols = alpn.iter().map(|protocol| protocol.to_vec()).collect();

            let listener = TcpListener::bind((LOOPBACK, 0)).await.unwrap();
            let server = Self {
                root: root.der().clone(),
                port: listener.local_addr().unwrap().port(),
                accepted: Arc::default(),
            };
            let accepted = Arc::clone(&server.accepted);
            let acceptor = TlsAcceptor::from(Arc::new(config));
            tokio::spawn(async move {
                while let Ok((tcp, _)) = listener.accept().await {
                    accepted.fetch_add(1, Relaxed);
                    let accepting = acceptor.accept(tcp);
                    tokio::spawn(async { serve(accepting.await?).await });
                }
            });
            server
        }

        /// A target that a device named.
        fn target(&self, host: &str) -> Target {
            target(
                ProviderKind::WebPush,
                &format!("{host}:{port}", port = self.port),
            )
        }

        fn connector(&self, policy: &str, dns: Arc<dyn Resolve>) -> Connector {
            let tls = TlsConfig::new(std::slice::from_ref(&self.root)).unwrap();
            Connector::new(tls, AddressPolicy::parse(policy).unwrap(), dns)
        }

        fn accepted(&self) -> usize {
            self.accepted.load(Relaxed)
        }
    }

    /// Answers all HTTP/2 requests with 201.
    async fn serve(
        stream: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
    ) -> Result<(), io::Error> {
        let handshake = h2::server::handshake(stream).await;
        let mut connection = handshake.map_err(io::Error::other)?;
        while let Some(Ok((_, mut answer))) = connection.accept().await {
            let mut head = http::Response::new(());
            *head.status_mut() = http::StatusCode::CREATED;
            answer.send_response(head, true).map_err(io::Error::other)?;
        }
        Ok(())
    }

    /// An address where nothing answers, like all of a broken IPv6 network. It works as long as the
    /// other values live: they fill the queue of a listener that never accepts.
    async fn silent_address(port: u16) -> (IpAddr, TcpListener, Vec<TcpStream>) {
        let address = IpAddr::V6(Ipv6Addr::LOCALHOST);
        let socket = TcpSocket::new_v6().unwrap();
        socket.bind((address, port).into()).unwrap();
        let listener = socket.listen(1).unwrap();
        let mut waiting = Vec::new();
        let connect = || {
            timeout(
                Duration::from_millis(300),
                TcpStream::connect((address, port)),
            )
        };
        while let Ok(stream) = connect().await {
            waiting.push(stream.unwrap());
        }
        (address, listener, waiting)
    }

    async fn open(connector: &Connector, target: &Target) -> Result<Http, SendError> {
        connector.open(target).await.map(|(_, http)| http)
    }

    #[tokio::test]
    async fn speaks_what_the_server_chooses() {
        const NONE: SendError = SendError::Unreachable(NO_H2);
        let cases: [(&[&[u8]], _, _); 6] = [
            (&[H2, HTTP1], Alpn::H2OrHttp1, Ok(Http::Two)),
            (&[HTTP1], Alpn::H2OrHttp1, Ok(Http::One)),
            (&[], Alpn::H2OrHttp1, Ok(Http::One)),
            (&[H2], Alpn::H2, Ok(Http::Two)),
            (&[HTTP1], Alpn::H2, Err(NONE)),
            (&[], Alpn::H2, Err(NONE)),
        ];
        for (offered, alpn, expected) in cases {
            let server = Server::start(offered).await;
            let connector = server.connector("127.0.0.1", TestDns::new([vec![LOOPBACK]]));
            let target = Target {
                alpn,
                ..server.target(HOST)
            };
            assert_eq!(open(&connector, &target).await, expected, "{offered:?}");
        }
    }

    #[tokio::test]
    async fn trusts_only_a_valid_certificate_for_the_host() {
        let now = SystemTime::now();
        for (name, valid_at, expected) in [
            ("other.example", now, Err(NOT_VALID)),
            (HOST, now - DAY * 3, Err(NOT_VALID)),
            (HOST, now + DAY * 3, Err(NOT_VALID)),
            (HOST, now, Ok(Http::Two)),
        ] {
            let server = Server::with_certificate(&[H2], name, valid_at).await;
            let connector = server.connector("127.0.0.1", TestDns::new([vec![LOOPBACK]]));
            assert_eq!(open(&connector, &server.target(HOST)).await, expected);
        }

        let (server, other) = (Server::start(&[H2]).await, Server::start(&[H2]).await);
        let connector = other.connector("127.0.0.1", TestDns::new([vec![LOOPBACK]]));
        assert_eq!(
            open(&connector, &server.target(HOST)).await,
            Err(NOT_VALID),
            "its root is unknown"
        );
    }

    #[tokio::test]
    async fn an_address_can_have_a_certificate_too() {
        let server = Server::with_certificate(&[H2], "127.0.0.1", SystemTime::now()).await;
        let connector = server.connector("127.0.0.0/8", TestDns::new([]));
        assert_eq!(
            open(&connector, &server.target("127.0.0.1")).await,
            Ok(Http::Two)
        );
    }

    #[tokio::test]
    async fn connects_to_no_blocked_address() {
        let server = Server::start(&[H2]).await;
        for (policy, host, addresses) in [
            ("", HOST, vec![LOOPBACK]),
            ("", "127.0.0.1", vec![]),
            ("", "[::1]", vec![]),
            // One of them is enough, wherever it is.
            ("127.0.0.0/8", HOST, vec![LOOPBACK, PRIVATE]),
            ("127.0.0.0/8", HOST, vec![PRIVATE, LOOPBACK]),
            ("other.example", HOST, vec![LOOPBACK]),
        ] {
            let connector = server.connector(policy, TestDns::new([addresses]));
            assert_eq!(
                open(&connector, &server.target(host)).await,
                Err(SendError::Blocked),
                "{policy} {host}"
            );
        }
        assert_eq!(server.accepted(), 0);

        // The configuration may name the host. The hosts of Apple and Google are not checked.
        let connector = server.connector(HOST, TestDns::new([vec![LOOPBACK]]));
        assert_eq!(open(&connector, &server.target(HOST)).await, Ok(Http::Two));
        let connector = server.connector("", TestDns::new([vec![LOOPBACK]]));
        let fixed = Target {
            is_from_device: false,
            ..server.target(HOST)
        };
        assert_eq!(open(&connector, &fixed).await, Ok(Http::Two));
    }

    #[tokio::test]
    async fn asks_dns_once_for_each_connection_and_checks_each_answer() {
        let server = Server::start(&[H2]).await;
        // A second question for the same connection would get an address that is not checked.
        let dns = TestDns::new([vec![LOOPBACK], vec![PRIVATE], vec![LOOPBACK]]);
        let connector = server.connector("127.0.0.0/8", dns);
        let target = server.target(HOST);
        assert_eq!(open(&connector, &target).await, Ok(Http::Two));
        assert_eq!(open(&connector, &target).await, Err(SendError::Blocked));
        assert_eq!(open(&connector, &target).await, Ok(Http::Two));
        assert_eq!(server.accepted(), 2);
    }

    #[tokio::test]
    async fn tries_all_addresses_and_tells_what_is_wrong() {
        let server = Server::start(&[H2]).await;
        let nothing_there = "::1".parse().unwrap();
        for (addresses, expected) in [
            (Some(vec![nothing_there, LOOPBACK]), Ok(Http::Two)),
            (
                Some(vec![nothing_there]),
                Err("the server refused the connection"),
            ),
            (Some(vec![]), Err("the host has no address")),
            (None, Err("DNS did not find the host")),
        ] {
            let connector = server.connector("127.0.0.1 ::1", TestDns::new(addresses));
            let opened = open(&connector, &server.target(HOST)).await;
            assert_eq!(opened, expected.map_err(SendError::Unreachable));
        }
    }

    #[tokio::test]
    async fn an_address_that_does_not_answer_only_delays_the_next_one() {
        let server = Server::start(&[H2]).await;
        let (silent, _listener, _waiting) = silent_address(server.port).await;
        let dns = TestDns::new([vec![silent, silent, LOOPBACK, LOOPBACK]]);
        let connector = server.connector("127.0.0.1 ::1", dns);
        let start = Instant::now();
        assert_eq!(open(&connector, &server.target(HOST)).await, Ok(Http::Two));
        assert!((NEXT_ADDRESS * 2..TCP_TIMEOUT).contains(&start.elapsed()));
        assert_eq!(server.accepted(), 1, "the first that answers is enough");
    }

    #[tokio::test(start_paused = true)]
    async fn gives_up_when_dns_does_not_answer() {
        struct Silent;
        impl Resolve for Silent {
            fn resolve<'a>(&'a self, _: &'a str) -> BoxFuture<'a, io::Result<Vec<IpAddr>>> {
                Box::pin(pending())
            }
        }
        let tls = TlsConfig::new(&[]).unwrap();
        let connector = Connector::new(tls, AddressPolicy::default(), Arc::new(Silent));
        let start = Instant::now();
        let opened = open(&connector, &target(ProviderKind::Fcm, HOST)).await;
        let error = SendError::Unreachable("the connection took too long to open");
        assert_eq!(opened, Err(error));
        assert_eq!(start.elapsed(), OPEN_TIMEOUT);
    }

    #[tokio::test]
    async fn the_dns_of_the_system_knows_this_machine() {
        let addresses = SystemDns.resolve("localhost").await.unwrap();
        assert!(!addresses.is_empty() && addresses.iter().all(IpAddr::is_loopback));
    }

    #[tokio::test]
    async fn sends_requests_over_tls() {
        let server = Server::start(&[H2]).await;
        let work = TestWork::new(0..500);
        let connector = server.connector("127.0.0.1", TestDns::new([vec![LOOPBACK]]));
        let shutdown = Shutdown::default();
        let handle = connect(
            Arc::clone(&work),
            server.target(HOST),
            connector,
            shutdown.clone(),
        );
        let results = work.wait_for(500).await;
        assert!(
            results
                .values()
                .all(|result| matches!(result, Ok((201, _))))
        );
        assert_eq!((handle.state().connections, server.accepted()), (1, 1));
    }

    /// DNS that needs a minute for each host. Its threads work on, also when nobody waits any more.
    #[derive(Clone, Default)]
    struct SlowDns(Arc<AtomicUsize>);

    impl Resolve for SlowDns {
        fn resolve<'a>(&'a self, _: &'a str) -> BoxFuture<'a, io::Result<Vec<IpAddr>>> {
            let busy = Arc::clone(&self.0);
            busy.fetch_add(1, Relaxed);
            let thread = tokio::spawn(async move {
                sleep(Duration::from_mins(1)).await;
                busy.fetch_sub(1, Relaxed);
            });
            Box::pin(async {
                thread.await?;
                Ok(vec![LOOPBACK])
            })
        }
    }

    #[tokio::test(start_paused = true)]
    async fn names_of_strangers_leave_threads_for_other_lookups() {
        let dns = SlowDns::default();
        let tls = TlsConfig::new(&[]).unwrap();
        let connector = Connector::new(tls, AddressPolicy::default(), Arc::new(dns.clone()));
        for _ in 0..3 {
            let strangers = (0..100).map(|number| {
                let target = target(ProviderKind::WebPush, &format!("push-{number}.example"));
                let connector = connector.clone();
                async move { open(&connector, &target).await }
            });
            join_all(strangers).await;
            assert_eq!(dns.0.load(Relaxed), MAX_LOOKUPS_OF_STRANGERS);
        }
        let known = Target {
            key: TargetKey {
                scope: "https://fcm.googleapis.com".into(),
                ..target(ProviderKind::WebPush, HOST).key
            },
            ..target(ProviderKind::WebPush, HOST)
        };
        for other in [known, target(ProviderKind::Fcm, HOST)] {
            let before = dns.0.load(Relaxed);
            let _ = timeout(MOMENT, open(&connector, &other)).await;
            assert_eq!(dns.0.load(Relaxed), before + 1);
        }
    }
}
