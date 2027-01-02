//! HTTP/1.1, for push servers without HTTP/2: one request at a time on a connection.

use std::{
    pin::Pin,
    task::{Context, Poll, ready},
};

use bytes::Bytes;
use futures_util::{FutureExt, future::BoxFuture};
use http::{HeaderValue, Method, Request, Response, Uri, header::HOST};
use http_body_util::Full;
use hyper::{
    body::{Body, Incoming},
    client::conn::http1::{Builder, SendRequest},
};
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_util::task::AbortOnDropHandle;

use super::{
    ConnectionState, PushRequest, SendError, Work,
    connection::{AnswerBody, Connection, Ending, Protocol},
};

/// Connections of one target. Each has one request, so there are more than with HTTP/2.
pub(super) const MAX_CONNECTIONS: usize = 8;

const MAX_HEADER_BYTES: usize = 16 * 1024;

/// Works until the connection ends or has to be replaced. Every job that it took is done then.
pub(super) async fn run<S, W>(
    stream: S,
    connection: Connection<W>,
    max_connections: usize,
) -> Ending
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    W: Work,
{
    let Ok(host) = HeaderValue::from_str(connection.target.authority.as_str()) else {
        return Ending::new("failed", "the host is not valid");
    };
    let handshake = Builder::new()
        .max_buf_size(MAX_HEADER_BYTES)
        .handshake(TokioIo::new(stream))
        .await;
    let Ok((sender, driven)) = handshake else {
        return Ending::BROKEN;
    };
    let driver = tokio::spawn(async {
        match driven.await {
            Ok(()) => Ending::CLOSED,
            Err(_) => Ending::BROKEN,
        }
    });
    let protocol = Http1 {
        sender,
        host,
        max_connections,
    };
    connection
        .run(protocol, AbortOnDropHandle::new(driver))
        .await
}

struct Http1 {
    sender: SendRequest<Full<Bytes>>,
    host: HeaderValue,
    max_connections: usize,
}

impl Protocol for Http1 {
    type Head = BoxFuture<'static, Result<Response<Incoming>, SendError>>;
    type Body = Incoming;

    fn poll_ready(&mut self, context: &mut Context<'_>) -> Poll<Result<(), Ending>> {
        let ready = self.sender.poll_ready(context);
        ready.map_err(|_| Ending::CLOSED)
    }

    fn limit(&self) -> usize {
        1
    }

    /// The last place of the whole target is only for urgent jobs (when more than one connection
    /// is allowed).
    fn reserve(&self, _: usize, target: ConnectionState) -> usize {
        usize::from(self.max_connections > 1 && target.in_flight + 1 >= self.max_connections)
    }

    fn send(&mut self, request: PushRequest) -> Result<Self::Head, SendError> {
        let mut head = Request::new(Full::new(request.body));
        *head.method_mut() = Method::POST;
        *head.uri_mut() = Uri::from(request.path);
        *head.headers_mut() = request.headers;
        head.headers_mut().insert(HOST, self.host.clone());
        let answer = self.sender.try_send_request(head);
        let head = answer.map(|result| {
            // The error has the request when nothing of it was written.
            result.map_err(|error| match error.message() {
                Some(_) => SendError::NotProcessed,
                None => SendError::NoAnswer,
            })
        });
        Ok(head.boxed())
    }

    fn ping(&mut self) -> bool {
        false
    }

    fn poll_pong(&mut self, _: &mut Context<'_>) -> Poll<()> {
        Poll::Ready(())
    }
}

impl AnswerBody for Incoming {
    fn poll_chunk(&mut self, context: &mut Context<'_>) -> Poll<Option<Result<Bytes, ()>>> {
        let frame = ready!(Pin::new(self).poll_frame(context));
        // Trailers have no data.
        let chunk = frame.map(|frame| frame.map(|frame| frame.into_data().unwrap_or_default()));
        Poll::Ready(chunk.map(|chunk| chunk.map_err(drop)))
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use http::HeaderMap;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt, DuplexStream},
        time::sleep,
    };

    use super::*;
    use crate::{
        model::ProviderKind,
        transport::{
            MAX_ANSWER_BYTES,
            connector::Http,
            testing::{MOMENT, Setup, TestWork, target},
        },
    };

    const OK: &str = "HTTP/1.1 201 Created\r\ncontent-length: 2\r\n\r\nok";

    fn setup(work: &Arc<TestWork>) -> Setup {
        let mut target = target(ProviderKind::WebPush, "push.example:8443");
        target.is_known_server = true;
        Setup::new(work, target, Http::One)
    }

    /// The text of the next request, whose body is as long as its first line says.
    async fn request(server: &mut DuplexStream) -> String {
        let mut text = Vec::new();
        while server.read_buf(&mut text).await.unwrap() > 0 {
            let so_far = str::from_utf8(&text).unwrap();
            let Some((head, body)) = so_far.split_once("\r\n\r\n") else {
                continue;
            };
            let length = head.split_once("content-length: ").unwrap().1;
            let length: usize = length.lines().next().unwrap().parse().unwrap();
            if body.len() == length {
                return so_far.to_owned();
            }
        }
        String::new()
    }

    async fn answer(server: &mut DuplexStream, text: &str) {
        server.write_all(text.as_bytes()).await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn sends_exactly_what_the_provider_made_and_uses_the_connection_again() {
        let work = TestWork::new([7]);
        let mut headers = HeaderMap::new();
        headers.insert("ttl", "60".parse().unwrap());
        work.set_headers(headers);
        let mut setup = setup(&work);
        let mut server = setup.accept().await;
        assert_eq!(
            request(&mut server).await,
            "POST /7 HTTP/1.1\r\nttl: 60\r\nhost: push.example:8443\r\ncontent-length: 1\r\n\r\n7"
        );
        answer(&mut server, OK).await;
        work.add([8]);
        assert!(request(&mut server).await.starts_with("POST /8 "));
        answer(&mut server, "HTTP/1.1 307 Temporary Redirect\r\nlocation: https://a.example/\r\ncontent-length: 0\r\n\r\n").await;
        let results = work.wait_for(2).await;
        assert_eq!(results[&7], Ok((201, "ok".into())));
        assert_eq!(results[&8], Ok((307, Bytes::new())));
        assert!(!setup.has_opened().await);
    }

    /// Opens all connections. All but the last one have a request without an answer then.
    async fn open_all(setup: &mut Setup) -> Vec<DuplexStream> {
        let mut servers = Vec::new();
        for _ in 0..MAX_CONNECTIONS {
            let mut server = setup.accept().await;
            if servers.len() < MAX_CONNECTIONS - 1 {
                request(&mut server).await;
                answer(&mut server, OK).await;
                request(&mut server).await;
            }
            servers.push(server);
        }
        servers
    }

    async fn answer_all(mut server: DuplexStream) {
        while !request(&mut server).await.is_empty() {
            answer(&mut server, OK).await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn opens_up_to_eight_connections_and_keeps_the_last_place_for_urgent_jobs() {
        let work = TestWork::new(0..20);
        let mut setup = setup(&work);
        let mut servers = open_all(&mut setup).await;
        sleep(Duration::from_secs(1)).await;
        assert!(!setup.has_opened().await);
        assert_eq!(setup.handle.state().in_flight, MAX_CONNECTIONS - 1);
        work.add_urgent([100]);
        assert!(
            request(&mut servers[MAX_CONNECTIONS - 1])
                .await
                .starts_with("POST /100 ")
        );
    }

    /// Many servers close a connection after a number of requests, or when it was idle for a while.
    #[tokio::test(start_paused = true)]
    async fn goes_on_when_the_server_closes_all_connections_except_the_last_one() {
        let work = TestWork::new(0..20);
        let mut setup = setup(&work);
        let mut servers = open_all(&mut setup).await;
        tokio::spawn(answer_all(servers.pop().unwrap()));
        for mut server in servers {
            let last = "HTTP/1.1 201 Created\r\nconnection: close\r\ncontent-length: 0\r\n\r\n";
            answer(&mut server, last).await;
        }
        let new_connections = async {
            loop {
                tokio::spawn(answer_all(setup.accept().await));
            }
        };
        let finished = tokio::select! {
            () = new_connections => false,
            () = sleep(Duration::from_secs(10)) => false,
            _ = work.wait_for(20) => true,
        };
        assert!(finished, "{} jobs still wait", work.waiting());
    }

    #[tokio::test(start_paused = true)]
    async fn goes_on_when_all_connections_are_replaced_while_they_are_in_use() {
        let work = TestWork::new(0..20);
        let mut setup = setup(&work);
        let servers = open_all(&mut setup).await;
        setup.handle.reopen();
        let new = setup.accept().await;
        tokio::spawn(answer_all(new));
        sleep(Duration::from_secs(1)).await;
        assert_eq!(work.waiting(), 6, "seven requests are still in flight");
        for mut server in servers.into_iter().take(MAX_CONNECTIONS - 1) {
            answer(&mut server, OK).await;
        }
        let finished = tokio::time::timeout(Duration::from_secs(10), work.wait_for(20)).await;
        assert!(finished.is_ok(), "{} jobs still wait", work.waiting());
    }

    #[tokio::test(start_paused = true)]
    async fn a_connection_that_closes_gives_its_job_back() {
        let work = TestWork::new([0]);
        let mut setup = setup(&work);
        let mut server = setup.accept().await;
        request(&mut server).await;
        answer(
            &mut server,
            "HTTP/1.1 201 Created\r\nconnection: close\r\ncontent-length: 0\r\n\r\n",
        )
        .await;
        work.wait_for(1).await;
        work.add([1]);
        let mut server = setup.accept().await;
        request(&mut server).await;
        drop(server);
        assert_eq!(work.wait_for(2).await[&1], Err(SendError::NoAnswer));
        // The next connection opens after a wait, because this one had no answer.
        work.add([2]);
        let mut server = setup.accept().await;
        assert_eq!(work.unreachable().len(), 1);
        request(&mut server).await;
        answer(&mut server, OK).await;
        work.wait_for(3).await;
        // A server may close an idle connection at any time.
        drop(server);
        sleep(MOMENT).await;
        work.add([3]);
        assert!(
            request(&mut setup.accept().await)
                .await
                .starts_with("POST /3 ")
        );
        assert_eq!(work.results().len(), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn a_request_that_was_not_written_goes_to_the_next_connection() {
        let work = TestWork::new([0]);
        work.send_again();
        let mut setup = setup(&work);
        let mut server = setup.accept().await;
        request(&mut server).await;
        answer(&mut server, OK).await;
        work.wait_for(1).await;
        // The connection takes the job before it notices that the server is gone.
        drop(server);
        work.add([1]);
        let mut server = setup.accept().await;
        assert!(request(&mut server).await.starts_with("POST /1 "));
        answer(&mut server, OK).await;
        assert_eq!(work.wait_for(2).await[&1], Ok((201, "ok".into())));
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_answer_ends_the_connection() {
        let work = TestWork::new([0, 1]);
        let mut setup = setup(&work);
        let mut server = setup.accept().await;
        request(&mut server).await;
        assert_eq!(work.wait_for(1).await[&0], Err(SendError::NoAnswer));
        assert_eq!(request(&mut server).await, "", "it is closed");
        assert!(
            request(&mut setup.accept().await)
                .await
                .starts_with("POST /1 ")
        );
    }

    #[tokio::test(start_paused = true)]
    async fn reads_no_more_of_an_answer_than_its_beginning() {
        let work = TestWork::new([0, 1]);
        let mut setup = setup(&work);
        let mut server = setup.accept().await;
        request(&mut server).await;
        let long = "x".repeat(100_000);
        let head = format!(
            "HTTP/1.1 500 Error\r\ncontent-length: {}\r\n\r\n",
            long.len()
        );
        answer(&mut server, &(head + &long)).await;
        let body = long[..MAX_ANSWER_BYTES].to_owned().into();
        assert_eq!(work.wait_for(1).await[&0], Ok((500, body)));

        // Headers without an end.
        let mut server = setup.accept().await;
        request(&mut server).await;
        answer(&mut server, &format!("HTTP/1.1 200 OK\r\nx: {long}")).await;
        assert_eq!(work.wait_for(2).await[&1], Err(SendError::NoAnswer));
    }

    #[tokio::test(start_paused = true)]
    async fn gives_the_job_back_when_the_time_to_stop_is_over() {
        let work = TestWork::new([0, 1]);
        let mut setup = setup(&work);
        let mut server = setup.accept().await;
        request(&mut server).await;
        setup.shutdown.stop.cancel();
        sleep(MOMENT).await;
        assert!(work.results().is_empty());
        setup.shutdown.abort.cancel();
        assert_eq!(work.wait_for(1).await[&0], Err(SendError::NoAnswer));
        assert_eq!(work.waiting(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn preserves_stranger_and_configured_http1_connection_limits() {
        // A stranger WebPush target with max_connections = 2 must not expand to 8 on HTTP/1.1,
        // and must reserve its 2nd connection for urgent jobs.
        let work = TestWork::new(0..10);
        let mut stranger = target(ProviderKind::WebPush, "stranger.example:8443");
        stranger.limits.max_connections = 2;
        let mut setup = Setup::new(&work, stranger, Http::One);
        let mut first = setup.accept().await;
        request(&mut first).await;
        answer(&mut first, OK).await;
        request(&mut first).await;
        let mut second = setup.accept().await;
        sleep(Duration::from_secs(1)).await;
        assert!(!setup.has_opened().await, "stranger must cap at 2");
        assert_eq!(setup.handle.state().in_flight, 1);
        work.add_urgent([99]);
        assert!(request(&mut second).await.starts_with("POST /99 "));

        // An Alpn::Http1 target with max_connections = 1 must still send non-urgent jobs.
        let work = TestWork::new([0]);
        let mut single = target(ProviderKind::UbuntuTouch, "push.ubports.com");
        single.alpn = crate::transport::Alpn::Http1;
        single.limits.max_connections = 1;
        let mut setup = Setup::new(&work, single, Http::One);
        let mut server = setup.accept().await;
        assert!(request(&mut server).await.starts_with("POST /0 "));
        answer(&mut server, OK).await;
        work.wait_for(1).await;
    }
}
