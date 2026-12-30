//! HTTP/2: many requests at once on one connection.

use std::{
    io, mem,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll, ready},
};

use bytes::Bytes;
use futures_util::{FutureExt, future::poll_fn};
use h2::{Ping, PingPong, Reason, RecvStream, client};
use http::{
    HeaderValue, Method, Request, Response, Uri, Version,
    header::CONTENT_LENGTH,
    uri::{self, Authority, Scheme},
};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_util::task::AbortOnDropHandle;

use super::{
    ConnectionState, MAX_ANSWER_BYTES, PushRequest, SendError, Work,
    connection::{AnswerBody, Connection, Ending, Link, Protocol},
};
use crate::providers::word_of_apple;

/// More are not in flight on one connection, whatever the server allows.
const MAX_STREAMS: usize = 1000;
/// Streams for urgent jobs only: this many, or a tenth if that is more, and never more than half.
const MIN_RESERVE: usize = 8;

const MAX_HEADER_BYTES: u32 = 16 * 1024;
/// The bytes of all answers together that the server may send before they are read.
const CONNECTION_WINDOW: u32 = 1024 * 1024;
/// `h2` copies pieces below 1,024 bytes into its buffer, so that many requests share one write.
const PIECE_BYTES: usize = 1000;

/// Works until the connection ends or has to be replaced. Every job that it took is done then.
pub(super) async fn run<S, W>(stream: S, connection: Connection<W>) -> Ending
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    W: Work,
{
    let handshake = client::Builder::new()
        .enable_push(false)
        // Until the server has told its limit. Only one request can never be too many.
        .initial_max_send_streams(1)
        .initial_window_size(MAX_ANSWER_BYTES as u32)
        .initial_connection_window_size(CONNECTION_WINDOW)
        .max_header_list_size(MAX_HEADER_BYTES)
        .handshake::<_, Bytes>(OneBuffer(stream))
        .await;
    let (sender, mut driven) = match handshake {
        Ok(ready) => ready,
        Err(error) => return describe(&error),
    };
    let protocol = Http2 {
        sender,
        ping_pong: driven.ping_pong(),
        authority: connection.target.authority.clone(),
        is_first: true,
        content_length: (0, HeaderValue::from_static("0")),
    };
    let driver = tokio::spawn(drive(driven, Arc::clone(&connection.link)));
    connection
        .run(protocol, AbortOnDropHandle::new(driver))
        .await
}

/// Reads and writes, and wakes the connection when the server changes the number of streams.
async fn drive<S>(mut driven: client::Connection<S, Bytes>, link: Arc<Link>) -> Ending
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut limit = driven.max_concurrent_send_streams();
    let result = poll_fn(|context| {
        let result = driven.poll_unpin(context);
        let new_limit = driven.max_concurrent_send_streams();
        if mem::replace(&mut limit, new_limit) != new_limit {
            link.wake();
        }
        result
    })
    .await;
    match result {
        Ok(()) => Ending::CLOSED,
        Err(error) => describe(&error),
    }
}

struct Http2 {
    sender: client::SendRequest<Bytes>,
    ping_pong: Option<PingPong>,
    authority: Authority,
    is_first: bool,
    /// The one of the last request. All devices of a message often have the same.
    content_length: (usize, HeaderValue),
}

impl Http2 {
    fn content_length(&mut self, length: usize) -> HeaderValue {
        if self.content_length.0 != length {
            self.content_length = (length, length.into());
        }
        self.content_length.1.clone()
    }
}

impl Protocol for Http2 {
    type Head = Head;
    type Body = RecvStream;

    fn poll_ready(&mut self, context: &mut Context<'_>) -> Poll<Result<(), Ending>> {
        let ready = self.sender.poll_ready(context);
        ready.map_err(|error| describe(&error))
    }

    fn limit(&self) -> usize {
        self.sender.current_max_send_streams().min(MAX_STREAMS)
    }

    fn reserve(&self, limit: usize, _: ConnectionState) -> usize {
        MIN_RESERVE.max(limit / 10).min(limit / 2)
    }

    fn send(&mut self, request: PushRequest) -> Result<Head, SendError> {
        let PushRequest {
            path,
            mut headers,
            mut body,
        } = request;
        // Providers mark values that change as sensitive, which keeps them out of the table of header
        // compression. The first request puts at least their names there.
        if mem::take(&mut self.is_first) {
            for value in headers.values_mut() {
                value.set_sensitive(false);
            }
        }
        // WNS requires it.
        headers.insert(CONTENT_LENGTH, self.content_length(body.len()));

        let mut uri = uri::Parts::default();
        uri.scheme = Some(Scheme::HTTPS);
        uri.authority = Some(self.authority.clone());
        uri.path_and_query = Some(path);
        let mut request = Request::new(());
        *request.method_mut() = Method::POST;
        *request.version_mut() = Version::HTTP_2;
        *request.uri_mut() = Uri::from_parts(uri).expect("it has all parts");
        *request.headers_mut() = headers;

        let (head, mut stream) = self
            .sender
            .send_request(request, body.is_empty())
            .map_err(|_| SendError::NotProcessed)?;
        while !body.is_empty() {
            let piece = body.split_to(body.len().min(PIECE_BYTES));
            // It fails only when the stream has ended, and then the head tells why.
            let _ = stream.send_data(piece, body.is_empty());
        }
        Ok(Head(head))
    }

    fn ping(&mut self) -> bool {
        let ping_pong = self.ping_pong.as_mut();
        ping_pong.is_some_and(|ping_pong| ping_pong.send_ping(Ping::opaque()).is_ok())
    }

    fn poll_pong(&mut self, context: &mut Context<'_>) -> Poll<()> {
        match &mut self.ping_pong {
            Some(ping_pong) => ping_pong.poll_pong(context).map(drop),
            None => Poll::Ready(()),
        }
    }
}

struct Head(client::ResponseFuture);

impl Future for Head {
    type Output = Result<Response<RecvStream>, SendError>;

    fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let result = ready!(self.0.poll_unpin(context));
        Poll::Ready(result.map_err(|error| what_happened(&error)))
    }
}

/// `h2` ends a stream with the GOAWAY of the server only when its number is above the last one that
/// the server looked at.
fn what_happened(error: &h2::Error) -> SendError {
    let is_refused = error.is_go_away() || error.reason() == Some(Reason::REFUSED_STREAM);
    if error.is_remote() && is_refused {
        SendError::NotProcessed
    } else {
        SendError::NoAnswer
    }
}

/// Without the free text of the server, which can quote a request.
fn describe(error: &h2::Error) -> Ending {
    let Some(code) = error.reason() else {
        return Ending::BROKEN;
    };
    let sender = if error.is_remote() {
        "server"
    } else {
        "client"
    };
    let (reason, kind) = if error.is_go_away() {
        ("goaway", "GOAWAY")
    } else {
        ("error", "error")
    };
    let word = find_word(&error.to_string()).map(|word| format!(", {word}"));
    let word = word.unwrap_or_default();
    Ending {
        reason,
        text: format!("{kind} of the {sender}: {code:?}{word}").into(),
    }
}

/// Apple sends `{"reason":"BadDeviceToken"}` with a GOAWAY. `h2` has it only in the text of the error,
/// as a quoted string of bytes.
fn find_word(text: &str) -> Option<&'static str> {
    let (_, value) = text.split_once(r#"\"reason\":\""#)?;
    let (word, _) = value.split_once(r#"\""#)?;
    word_of_apple(word)
}

impl AnswerBody for RecvStream {
    fn poll_chunk(&mut self, context: &mut Context<'_>) -> Poll<Option<Result<Bytes, ()>>> {
        // The window is not opened again: a stream may not send more than what is read, and the one
        // of the connection opens when the stream is dropped.
        self.poll_data(context).map_err(drop)
    }
}

/// Hides that TLS takes several buffers at once. `h2` then copies small bodies into its own buffer, and
/// the requests of a batch share one TLS record and one system call.
struct OneBuffer<S>(S);

impl<S: AsyncRead + Unpin> AsyncRead for OneBuffer<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_read(context, buffer)
    }
}

/// `is_write_vectored` stays at its default, `false`.
impl<S: AsyncWrite + Unpin> AsyncWrite for OneBuffer<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.0).poll_write(context, bytes)
    }

    fn poll_flush(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(context)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(context)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use http::{HeaderMap, StatusCode};
    use tokio::time::{Instant, sleep};

    use super::*;
    use crate::{
        model::ProviderKind,
        reason::Reason as StopReason,
        transport::{
            connection::{PONG_TIMEOUT, REQUEST_TIMEOUT},
            connector::Http,
            testing::{
                CANCEL, H2Server, INTERNAL_ERROR, NO_ERROR, REFUSED_STREAM, Setup, TestWork,
                sensitive, target,
            },
        },
    };

    fn jobs(requests: &[(u32, u32)]) -> Vec<u32> {
        requests.iter().map(|(_, job)| *job).collect()
    }

    #[tokio::test(start_paused = true)]
    async fn sends_exactly_what_the_provider_made() {
        let work = TestWork::new([7]);
        work.pad(3499);
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "bearer token".parse().unwrap());
        headers.insert("apns-id", sensitive("one"));
        work.set_headers(headers);
        let mut setup = Setup::h2(&work);
        let mut server = h2::server::handshake(setup.accept().await).await.unwrap();

        let (request, mut answer) = server.accept().await.unwrap().unwrap();
        let (head, mut body) = request.into_parts();
        assert_eq!(head.method, Method::POST);
        assert_eq!(head.uri, "https://fcm.example/7");
        let expected = [
            ("authorization", "bearer token"),
            ("apns-id", "one"),
            ("content-length", "3500"),
        ];
        let expected =
            expected.map(|(name, value)| (name.parse().unwrap(), value.parse().unwrap()));
        assert_eq!(head.headers, HeaderMap::from_iter(expected));

        let answered = async {
            let mut length = 0;
            while let Some(piece) = body.data().await {
                let piece = piece.unwrap();
                assert!(piece.len() <= PIECE_BYTES);
                length += piece.len();
                body.flow_control().release_capacity(piece.len()).unwrap();
            }
            assert_eq!(length, 3500);
            let head = Response::builder()
                .status(StatusCode::GONE)
                .body(())
                .unwrap();
            let mut stream = answer.send_response(head, false).unwrap();
            stream
                .send_data(Bytes::from("{\"reason\":"), false)
                .unwrap();
            stream
                .send_data(Bytes::from("\"Unregistered\"}"), true)
                .unwrap();
            work.wait_for(1).await
        };
        let results = tokio::select! {
            results = answered => results,
            _ = server.accept() => panic!("there is one request"),
        };
        let body = Bytes::from("{\"reason\":\"Unregistered\"}");
        assert_eq!(results[&7], Ok((410, body)));
    }

    #[tokio::test(start_paused = true)]
    async fn uses_the_streams_that_the_server_allows_and_keeps_some_for_urgent_jobs() {
        for (allowed, for_all, limit) in [
            (Some(0), 0, 0),
            (Some(1), 1, 1),
            (Some(2), 1, 2),
            (Some(10), 5, 10),
            (Some(100), 90, 100),
            (Some(1000), 900, 1000),
            (Some(5000), 900, 1000),
            (None, 900, 1000),
        ] {
            let work = TestWork::new(0..2000);
            let mut setup = Setup::h2(&work);
            let mut server = H2Server::start(setup.accept().await, allowed).await;
            let sent = server.requests().await;
            // One goes out before the limit is known.
            assert_eq!(sent.len(), for_all.max(1), "{allowed:?}");
            work.add_urgent(5000..7000);
            let urgent = jobs(&server.requests().await);
            assert_eq!(urgent.len(), limit - for_all, "{allowed:?}");
            assert!(urgent.iter().all(|job| *job >= 5000), "{allowed:?}");
            let state = setup.handle.state();
            assert_eq!((state.connections, state.in_flight), (1, limit.max(1)));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn follows_a_limit_that_the_server_changes() {
        let work = TestWork::new(0..100);
        let mut setup = Setup::h2(&work);
        let mut server = H2Server::start(setup.accept().await, Some(1)).await;
        assert_eq!(server.requests().await.len(), 1);
        server.allow(50).await;
        assert_eq!(server.requests().await.len(), 41);
        server.allow(1).await;
        for stream in 0..41 {
            server.answer(stream * 2 + 1, 200, "").await;
        }
        assert!(server.requests().await.is_empty());
        server.answer(83, 200, "").await;
        assert_eq!(server.requests().await.len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn apple_gets_one_request_until_it_has_answered_one() {
        let work = TestWork::new(0..5000);
        let mut setup = Setup::new(&work, target(ProviderKind::Apns, "apns.example"), Http::Two);
        let mut server = H2Server::start(setup.accept().await, Some(1000)).await;
        assert_eq!(server.requests().await, [(1, 0)]);
        sleep(Duration::from_secs(5)).await;
        assert!(server.requests().await.is_empty());
        assert!(!setup.has_opened().await, "before the token was accepted");
        server.answer(1, 200, "").await;
        assert_eq!(server.requests().await.len(), 900);
    }

    #[tokio::test(start_paused = true)]
    async fn a_goaway_loses_and_repeats_nothing() {
        let work = TestWork::new(0..30);
        work.send_again();
        let mut setup = Setup::h2(&work);
        let mut server = H2Server::start(setup.accept().await, Some(200)).await;
        let requests = server.requests().await;
        assert_eq!(jobs(&requests), Vec::from_iter(0..30));

        let (seen, unseen) = requests.split_at(12);
        server
            .go_away(seen[11].0, NO_ERROR, "{\"reason\":\"Shutdown\"}")
            .await;
        // It opens at once, although the old connection still waits for answers.
        let mut second = H2Server::start(setup.accept().await, Some(200)).await;
        let mut again = jobs(&second.requests().await);
        again.sort_unstable();
        assert_eq!(again, jobs(unseen));
        work.add(100..110);
        assert_eq!(jobs(&second.requests().await), Vec::from_iter(100..110));
        assert_eq!(setup.handle.state().connections, 2);

        for (stream, _) in seen {
            server.answer(*stream, 200, "").await;
        }
        let results = work.wait_for(12).await;
        assert_eq!(Vec::from_iter(results.into_keys()), jobs(seen));
        assert!(
            server.request().await.is_none(),
            "the old connection closes"
        );
        assert_eq!(setup.handle.state().connections, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_goaway_in_two_steps_loses_and_repeats_nothing() {
        let work = TestWork::new(0..4);
        work.send_again();
        let mut setup = Setup::h2(&work);
        let mut server = H2Server::start(setup.accept().await, None).await;
        assert_eq!(server.requests().await.len(), 4);
        server.go_away(u32::MAX >> 1, NO_ERROR, "").await;
        assert!(server.requests().await.is_empty());
        work.add([4]);
        let mut second = H2Server::start(setup.accept().await, None).await;
        assert_eq!(second.requests().await, [(1, 4)]);

        server.go_away(5, NO_ERROR, "").await;
        assert_eq!(second.requests().await, [(3, 3)]);
        for stream in [1, 3, 5] {
            server.answer(stream, 200, "").await;
        }
        work.wait_for(3).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_refused_stream_was_not_processed_and_a_reset_one_may_have_been() {
        let work = TestWork::new(0..3);
        let mut setup = Setup::h2(&work);
        let mut server = H2Server::start(setup.accept().await, None).await;
        assert_eq!(server.requests().await.len(), 3);
        server.reset(1, REFUSED_STREAM).await;
        server.reset(3, INTERNAL_ERROR).await;
        server.answer(5, 200, "").await;
        let results = work.wait_for(3).await;
        assert_eq!(results[&0], Err(SendError::NotProcessed));
        assert_eq!(results[&1], Err(SendError::NoAnswer));
        assert_eq!(results[&2], Ok((200, Bytes::new())));
        assert_eq!(setup.handle.state().connections, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_connection_that_breaks_gives_all_jobs_back() {
        for has_error in [false, true] {
            let work = TestWork::new(0..500);
            let mut setup = Setup::h2(&work);
            let mut server = H2Server::start(setup.accept().await, Some(100)).await;
            assert_eq!(server.requests().await.len(), 90);
            server.answer(1, 200, "").await;
            assert_eq!(server.requests().await.len(), 1);
            if has_error {
                server.go_away(179, INTERNAL_ERROR, "").await;
            }
            drop(server);
            let results = work.wait_for(91).await;
            let unknown = results
                .values()
                .filter(|result| **result == Err(SendError::NoAnswer));
            // The last stream was above the number in the GOAWAY.
            assert_eq!(unknown.count(), if has_error { 89 } else { 90 });
            let mut next = H2Server::start(setup.accept().await, Some(100)).await;
            assert_eq!(next.requests().await.len(), 90);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_request_without_an_answer_ends_after_a_time() {
        let work = TestWork::new([0]);
        let mut setup = Setup::h2(&work);
        let mut server = H2Server::start(setup.accept().await, None).await;
        let start = Instant::now();
        assert_eq!(server.request().await, Some((1, 0)));
        sleep(REQUEST_TIMEOUT / 2).await;
        work.add([1]);
        assert_eq!(server.request().await, Some((3, 1)));

        let served = tokio::spawn(server.serve());
        assert_eq!(work.wait_for(1).await[&0], Err(SendError::NoAnswer));
        assert_eq!(start.elapsed().as_secs(), REQUEST_TIMEOUT.as_secs());
        assert_eq!(work.wait_for(2).await[&1], Err(SendError::NoAnswer));
        // The server answered the PING, so it goes on.
        sleep(PONG_TIMEOUT * 2).await;
        work.add([2]);
        assert_eq!(work.wait_for(3).await[&2], Ok((200, Bytes::new())));
        setup.handle.close();
        assert_eq!(served.await.unwrap(), [2]);
    }

    #[tokio::test(start_paused = true)]
    async fn cancels_a_request_that_it_gave_up() {
        let work = TestWork::new([0]);
        let mut setup = Setup::h2(&work);
        let mut server = H2Server::start(setup.accept().await, None).await;
        assert_eq!(server.request().await, Some((1, 0)));
        work.wait_for(1).await;
        assert!(server.requests().await.is_empty());
        assert_eq!(
            (server.resets.as_slice(), server.pings),
            (&[(1, CANCEL)][..], 1)
        );
        // An answer that comes too late changes nothing.
        server.answer(1, 200, "").await;
        work.add([1]);
        assert_eq!(server.requests().await, [(3, 1)]);
        assert_eq!(work.results().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_server_that_is_gone_gets_no_more_jobs() {
        let work = TestWork::new([0]);
        let mut setup = Setup::h2(&work);
        let mut server = H2Server::start(setup.accept().await, None).await;
        server.answers_pings = false;
        assert_eq!(server.request().await, Some((1, 0)));
        server.answer(1, 200, "").await;
        work.wait_for(1).await;
        let start = Instant::now();
        work.add([1]);
        work.wait_for(2).await;
        assert_eq!(start.elapsed().as_secs(), REQUEST_TIMEOUT.as_secs());

        // The connection may be dead, so the next job gets a new one, and does not wait for the PONG.
        work.add([2]);
        let mut second = H2Server::start(setup.accept().await, None).await;
        assert!(start.elapsed() < REQUEST_TIMEOUT + Duration::from_secs(1));
        assert_eq!(second.request().await, Some((1, 2)));
        while server.request().await.is_some() {}
        assert_eq!(
            start.elapsed().as_secs(),
            (REQUEST_TIMEOUT + PONG_TIMEOUT).as_secs()
        );
        assert_eq!((server.pings, setup.handle.state().connections), (1, 1));
    }

    #[tokio::test(start_paused = true)]
    async fn the_head_of_an_answer_counts_even_without_its_body() {
        let work = TestWork::new(0..3);
        let mut setup = Setup::h2(&work);
        let mut server = H2Server::start(setup.accept().await, None).await;
        assert_eq!(server.requests().await.len(), 3);
        for stream in [1, 3, 5] {
            server.answer_head(stream, 200, false).await;
        }
        server.answer_data(1, "a part").await;
        server.reset(1, INTERNAL_ERROR).await;
        server.answer_data(3, "another part").await;
        let results = work.wait_for(3).await;
        assert_eq!(results[&0], Ok((200, "a part".into())));
        // After the time for a request.
        assert_eq!(results[&1], Ok((200, "another part".into())));
        assert_eq!(results[&2], Ok((200, Bytes::new())));
    }

    #[tokio::test(start_paused = true)]
    async fn reads_no_more_of_an_answer_than_its_beginning() {
        let work = TestWork::new([0]);
        let mut setup = Setup::h2(&work);
        let mut server = H2Server::start(setup.accept().await, None).await;
        assert_eq!(server.requests().await.len(), 1);
        server.answer_head(1, 500, false).await;
        for _ in 0..4 {
            server
                .answer_data(1, &"x".repeat(MAX_ANSWER_BYTES / 4))
                .await;
        }
        let body = "x".repeat(MAX_ANSWER_BYTES).into();
        assert_eq!(work.wait_for(1).await[&0], Ok((500, body)));
        assert!(server.requests().await.is_empty());
        assert_eq!(server.resets, [(1, CANCEL)]);
    }

    #[tokio::test(start_paused = true)]
    async fn does_not_follow_a_redirect() {
        let work = TestWork::new([0]);
        let mut setup = Setup::h2(&work);
        let mut server = H2Server::start(setup.accept().await, None).await;
        assert_eq!(server.requests().await.len(), 1);
        server.answer(1, 307, "").await;
        assert_eq!(work.wait_for(1).await[&0], Ok((307, Bytes::new())));
        assert!(server.requests().await.is_empty() && !setup.has_opened().await);
    }

    #[tokio::test(start_paused = true)]
    async fn a_refused_request_is_not_sent_and_uses_no_stream() {
        let work = TestWork::new(0..3);
        work.refuse(0);
        work.refuse(1);
        let mut setup = Setup::h2(&work);
        let mut server = H2Server::start(setup.accept().await, Some(1)).await;
        assert_eq!(server.requests().await, [(1, 2)]);
        let refusal = SendError::Refused(StopReason::DeviceRemoved.into());
        let results = work.wait_for(2).await;
        assert_eq!(
            results.into_values().collect::<Vec<_>>(),
            [Err(refusal.clone()), Err(refusal)]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_panic_gives_all_jobs_back() {
        let work = TestWork::new(0..20);
        work.panic_at(10);
        let mut setup = Setup::h2(&work);
        let mut server = H2Server::start(setup.accept().await, Some(100)).await;
        server.requests().await;
        let results = work.wait_for(20).await;
        for (job, result) in results {
            let expected = if job < 10 {
                SendError::NoAnswer
            } else {
                SendError::NotProcessed
            };
            assert_eq!(result, Err(expected), "{job}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn compresses_headers_that_stay_and_not_those_that_change() {
        let work = TestWork::new([]);
        let mut setup = Setup::h2(&work);
        let mut sizes = Vec::new();
        let mut server = None;
        for job in 1000..1300 {
            let mut headers = HeaderMap::new();
            headers.insert("apns-topic", "com.example.application".parse().unwrap());
            headers.insert("apns-id", sensitive(&job.to_string()));
            work.set_headers(headers);
            work.add([job]);
            if server.is_none() {
                server = Some(H2Server::start(setup.accept().await, None).await);
            }
            let server = server.as_mut().unwrap();
            let (stream, _) = server.request().await.unwrap();
            server.answer(stream, 200, "").await;
            sizes.clone_from(&server.header_sizes);
        }
        // Scheme, method, authority and topic are one byte each. The path, the ID and the length are
        // text, and the names of the last two come from the tables.
        let largest = sizes[1..].iter().max().unwrap();
        assert!(
            sizes[0] > 40 && *largest <= 20,
            "{} and {largest}",
            sizes[0]
        );
    }

    /// Not even the first one, whose values are not marked. A token in the table could be guessed.
    #[tokio::test(start_paused = true)]
    async fn no_request_puts_its_token_into_the_table() {
        let work = TestWork::new([]);
        let mut setup = Setup::h2(&work);
        let mut headers = HeaderMap::new();
        headers.insert("authorization", sensitive(&"0123456789".repeat(100)));
        work.set_headers(headers);
        work.add([0]);
        let mut server = H2Server::start(setup.accept().await, None).await;
        server.request().await.unwrap();
        work.add([1]);
        server.request().await.unwrap();
        // Digits have 5 or 6 bits there.
        assert!(
            server.header_sizes.iter().all(|size| *size > 600),
            "{:?}",
            server.header_sizes
        );
    }

    #[test]
    fn the_log_has_the_word_of_apple_but_no_other_text_of_a_server() {
        let text = |data: &'static str| {
            let error = format!(
                "connection error received: not a result of an error ({:?})",
                Bytes::from(data)
            );
            find_word(&error)
        };
        assert_eq!(
            text("{\"reason\":\"BadDeviceToken\"}"),
            Some("BadDeviceToken")
        );
        for other in [
            "",
            "hunter2",
            "{\"reason\":\"token 80d3\"}",
            "{\"reason\":\"hunter\"}",
            "{\"reason\":\"cut",
        ] {
            assert_eq!(text(other), None);
        }
    }
}
