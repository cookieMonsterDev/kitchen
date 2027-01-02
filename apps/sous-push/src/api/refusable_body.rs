//! The body of a request that may be refused before all of it is read.
//!
//! If the server closed the connection then, a client that still sends would see only that. It would
//! miss the reason and `Retry-After`, and try again at once. So the rest of the body is read and thrown
//! away while the answer is on its way.

use std::{
    mem,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll, ready},
    time::Duration,
};

use axum::{
    body::{Body, HttpBody},
    extract::Request,
    http::header,
};
use bytes::Bytes;
use http_body_util::BodyExt;
use hyper::body::{Frame, SizeHint};
use tokio::{runtime::Handle, time::timeout};

use super::{
    message_request::MAX_BODY_BYTES,
    room::{Permit, Room},
};

/// The bodies that are thrown away at the same time. The connections of others are closed.
const MAX_BODIES: usize = 64;

const MAX_TIME: Duration = Duration::from_secs(5);

/// Who may use the places for these bodies. A quarter of them is only for backends.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Sender {
    Backend,
    App,
}

pub struct RefusedBodies(Arc<Room>);

impl RefusedBodies {
    pub fn new() -> Self {
        Self(Room::new(MAX_BODIES))
    }

    /// Call this when it is known who sends the request, because an unknown sender may miss the answer.
    pub fn expect(&self, request: &mut Request, sender: Sender) {
        if request.body().is_end_stream() {
            return;
        }
        let expect = request.headers().get(header::EXPECT);
        let waits =
            expect.is_some_and(|value| value.as_bytes().eq_ignore_ascii_case(b"100-continue"));
        let body = RefusableBody {
            body: mem::take(request.body_mut()),
            is_coming: !waits,
            is_over: false,
            sender,
            room: Arc::clone(&self.0),
        };
        *request.body_mut() = Body::new(body);
    }
}

struct RefusableBody {
    body: Body,
    /// A client that waits for `100 Continue` sends nothing until somebody asks for the body.
    is_coming: bool,
    is_over: bool,
    sender: Sender,
    room: Arc<Room>,
}

impl HttpBody for RefusableBody {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        self.is_coming = true;
        let frame = ready!(Pin::new(&mut self.body).poll_frame(context));
        self.is_over = !matches!(frame, Some(Ok(_)));
        Poll::Ready(frame)
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

impl Drop for RefusableBody {
    fn drop(&mut self) {
        if !self.is_coming || self.is_over || self.body.is_end_stream() {
            return;
        }
        // Without a runtime, the server has stopped.
        if let Ok(runtime) = Handle::try_current()
            && let Some(place) = self.room.take(1, self.sender == Sender::Backend)
        {
            let body = mem::take(&mut self.body);
            runtime.spawn(timeout(MAX_TIME, throw_away(body, place)));
        }
    }
}

async fn throw_away(mut body: Body, _place: Permit) {
    let size = body.size_hint().exact();
    let mut left = size
        .unwrap_or(MAX_BODY_BYTES as u64)
        .min(MAX_BODY_BYTES as u64);
    while left > 0
        && let Some(Ok(frame)) = body.frame().await
    {
        let size = frame.data_ref().map_or(0, Bytes::len);
        left = left.saturating_sub(size as u64);
    }
}

#[cfg(test)]
mod tests {
    use std::{
        convert::Infallible,
        sync::atomic::{AtomicUsize, Ordering::Relaxed},
    };

    use futures_util::stream;
    use tokio::time::sleep;

    use super::*;

    const PIECE: usize = 64 * 1024;

    /// Drops the request after `reads` pieces of an endless body, and returns the pieces that were taken
    /// until all was over.
    async fn refuse(request: axum::http::request::Builder, reads: usize) -> usize {
        let count = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&count);
        let pieces = stream::repeat_with(move || {
            counter.fetch_add(1, Relaxed);
            Ok::<_, Infallible>(Bytes::from_static(&[0; PIECE]))
        });
        let mut request = request.body(Body::from_stream(pieces)).unwrap();
        let bodies = RefusedBodies::new();
        bodies.expect(&mut request, Sender::Backend);
        for _ in 0..reads {
            request.body_mut().frame().await.unwrap().unwrap();
        }
        drop(request);
        sleep(Duration::from_secs(10)).await;
        assert_eq!(bodies.0.used(), 0);
        count.load(Relaxed)
    }

    #[tokio::test(start_paused = true)]
    async fn an_endless_body_is_not_read_for_ever() {
        let most = MAX_BODY_BYTES / PIECE;
        assert_eq!(refuse(Request::post("/"), 0).await, most);
        assert_eq!(refuse(Request::post("/"), 3).await, 3 + most);
    }

    #[tokio::test(start_paused = true)]
    async fn a_client_that_waits_for_a_go_does_not_get_it() {
        let request = || Request::post("/").header(header::EXPECT, "100-Continue");
        assert_eq!(refuse(request(), 0).await, 0);
        // It got the go before, so it sends.
        let most = MAX_BODY_BYTES / PIECE;
        assert_eq!(refuse(request(), 1).await, 1 + most);
    }

    #[tokio::test(start_paused = true)]
    async fn a_body_that_was_read_needs_no_place() {
        let bodies = RefusedBodies::new();
        for body in ["", "all of it"] {
            let mut request = Request::new(Body::from(body));
            bodies.expect(&mut request, Sender::Backend);
            let bytes = request.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(bytes, body);
            assert_eq!(bodies.0.used(), 0);
        }
    }
}
