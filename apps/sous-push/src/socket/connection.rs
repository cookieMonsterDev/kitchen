//! Per-connection lifecycle for one direct WebSocket client: sends JSON notification frames,
//! awaits `{"received": "<id>"}` acknowledgements within the ack timeout, runs keepalive pings,
//! and cleanly returns unacked or queued work when the connection closes, is replaced, or the node
//! shuts down.

use std::{
    collections::VecDeque,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
    time::Duration,
};

use axum::extract::ws::{CloseFrame, Message, Utf8Bytes};
use bytes::Bytes;
use futures_util::{Sink, SinkExt, Stream, StreamExt};
use tokio::{
    sync::{Notify, mpsc, oneshot},
    time::{Instant, MissedTickBehavior, interval_at, sleep_until, timeout},
};
use tokio_util::sync::CancellationToken;

use super::protocol::parse_ack;
use crate::model::MessageId;

/// Default time to wait for `{"received": "<id>"}` before closing the socket and requeuing.
pub const DEFAULT_ACK_TIMEOUT: Duration = Duration::from_secs(30);

/// Maximum time a single WebSocket frame write may block when a client stops reading.
pub const DEFAULT_WRITE_TIMEOUT: Duration = Duration::from_secs(10);

/// Short budget for sending a best-effort Close frame during teardown.
const CLOSE_TIMEOUT: Duration = Duration::from_millis(500);

/// Bounded outbound queue per socket so slow or stalled clients cannot accumulate memory.
pub const OUTBOUND_CAPACITY: usize = 32;

/// Maximum unacknowledged deliveries allowed on one socket at a time.
pub const MAX_IN_FLIGHT: usize = 32;

/// Configuration for a single WebSocket connection loop.
#[derive(Clone, Copy, Debug)]
pub struct ConnectionOptions {
    pub ping_interval: Duration,
    pub ack_timeout: Duration,
    pub write_timeout: Duration,
}

impl ConnectionOptions {
    pub fn with_ping(ping_interval: Duration) -> Self {
        Self {
            ping_interval,
            ack_timeout: DEFAULT_ACK_TIMEOUT,
            write_timeout: DEFAULT_WRITE_TIMEOUT,
        }
    }
}

/// One notification frame queued for delivery over an open WebSocket.
pub struct Outbound {
    pub id: MessageId,
    pub frame: Bytes,
    pub reply: oneshot::Sender<DeliveryOutcome>,
}

/// Outcome of a delivery handed to an open WebSocket connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeliveryOutcome {
    /// Client confirmed receipt with `{"received": "<id>"}`.
    Acked,
    /// A newer connection for the same `(app, user, device)` replaced this socket; retry at once
    /// on the new connection.
    Replaced,
    /// This node is shutting down; hand the delivery back to the queue cleanly.
    ShuttingDown,
    /// The socket closed, timed out waiting for an ack/pong, or hit backpressure; park as
    /// `device_offline`.
    Offline,
}

/// Why a WebSocket connection loop exited.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloseOutcome {
    Closed,
    TimedOut,
    Replaced,
    ShuttingDown,
}

struct PendingAck {
    id: MessageId,
    deadline: Instant,
    reply: oneshot::Sender<DeliveryOutcome>,
}

/// Drives one WebSocket connection until it closes, times out, is replaced, or shuts down.
/// Returns all unacked and still-queued deliveries with the appropriate [`DeliveryOutcome`].
pub async fn drive_connection<S, E>(
    mut socket: S,
    mut rx: mpsc::Receiver<Outbound>,
    options: ConnectionOptions,
    cancel: CancellationToken,
    was_replaced: Arc<AtomicBool>,
    shutdown: CancellationToken,
    drained: Option<Arc<Notify>>,
) -> CloseOutcome
where
    S: Stream<Item = Result<Message, E>> + Sink<Message, Error = E> + Unpin,
{
    // Allocated lazily so idle sockets hold zero in-flight vector capacity.
    let mut in_flight: VecDeque<PendingAck> = VecDeque::new();
    let mut ping_tick = interval_at(
        Instant::now() + options.ping_interval,
        options.ping_interval,
    );
    ping_tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut awaiting_pong = false;

    let outcome = loop {
        // Because every frame uses the same `ack_timeout`, `in_flight` is naturally ordered by
        // deadline, so the front element is always the earliest expiry.
        let next_deadline = in_flight.front().map(|pending| pending.deadline);
        let can_send = in_flight.len() < MAX_IN_FLIGHT;

        tokio::select! {
            biased;

            () = shutdown.cancelled() => break CloseOutcome::ShuttingDown,

            () = cancel.cancelled() => {
                if was_replaced.load(Relaxed) {
                    break CloseOutcome::Replaced;
                }
                break CloseOutcome::Closed;
            }

            () = async {
                if let Some(deadline) = next_deadline {
                    sleep_until(deadline).await;
                } else {
                    std::future::pending::<()>().await;
                }
            }, if next_deadline.is_some() => {
                break CloseOutcome::TimedOut;
            }

            _ = ping_tick.tick() => {
                if awaiting_pong {
                    break CloseOutcome::TimedOut;
                }
                if let Err(close) = send_with_timeout(
                    &mut socket,
                    Message::Ping(Bytes::new()),
                    options.write_timeout,
                    &cancel,
                    &was_replaced,
                    &shutdown,
                )
                .await
                {
                    break close;
                }
                awaiting_pong = true;
            }

            maybe_outbound = rx.recv(), if can_send => {
                let Some(outbound) = maybe_outbound else {
                    break CloseOutcome::Closed;
                };
                if rx.len() <= OUTBOUND_CAPACITY / 2
                    && let Some(drained) = &drained
                {
                    drained.notify_one();
                }
                let Ok(text) = Utf8Bytes::try_from(outbound.frame) else {
                    let _ = outbound.reply.send(DeliveryOutcome::Offline);
                    continue;
                };
                if let Err(close) = send_with_timeout(
                    &mut socket,
                    Message::Text(text),
                    options.write_timeout,
                    &cancel,
                    &was_replaced,
                    &shutdown,
                )
                .await
                {
                    let delivery_outcome = match close {
                        CloseOutcome::ShuttingDown => DeliveryOutcome::ShuttingDown,
                        CloseOutcome::Replaced => DeliveryOutcome::Replaced,
                        CloseOutcome::Closed | CloseOutcome::TimedOut => DeliveryOutcome::Offline,
                    };
                    let _ = outbound.reply.send(delivery_outcome);
                    break close;
                }
                in_flight.push_back(PendingAck {
                    id: outbound.id,
                    deadline: Instant::now() + options.ack_timeout,
                    reply: outbound.reply,
                });
            }

            incoming = socket.next() => {
                match incoming {
                    Some(Ok(Message::Text(text))) => {
                        awaiting_pong = false;
                        if let Some(id) = parse_ack(text.as_str())
                            && let Some(pos) = in_flight.iter().position(|pending| pending.id == id)
                            && let Some(pending) = in_flight.remove(pos)
                        {
                            let _ = pending.reply.send(DeliveryOutcome::Acked);
                            if (in_flight.len() <= MAX_IN_FLIGHT / 2 || rx.is_empty())
                                && let Some(drained) = &drained
                            {
                                drained.notify_one();
                            }
                        }
                    }
                    Some(Ok(Message::Pong(_))) => {
                        awaiting_pong = false;
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        awaiting_pong = false;
                        if let Err(close) = send_with_timeout(
                            &mut socket,
                            Message::Pong(payload),
                            options.write_timeout,
                            &cancel,
                            &was_replaced,
                            &shutdown,
                        )
                        .await
                        {
                            break close;
                        }
                    }
                    Some(Ok(Message::Binary(_))) => {
                        // Direct transport uses UTF-8 JSON text frames only.
                        break CloseOutcome::Closed;
                    }
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => {
                        break CloseOutcome::Closed;
                    }
                }
            }
        }
    };

    let delivery_outcome = match outcome {
        CloseOutcome::ShuttingDown => DeliveryOutcome::ShuttingDown,
        CloseOutcome::Replaced => DeliveryOutcome::Replaced,
        CloseOutcome::Closed | CloseOutcome::TimedOut => DeliveryOutcome::Offline,
    };

    for pending in in_flight.drain(..) {
        let _ = pending.reply.send(delivery_outcome);
    }
    rx.close();
    while let Ok(outbound) = rx.try_recv() {
        let _ = outbound.reply.send(delivery_outcome);
    }

    let close_frame = match outcome {
        CloseOutcome::ShuttingDown => Some(CloseFrame {
            code: 1001,
            reason: Utf8Bytes::from_static("server shutting down"),
        }),
        CloseOutcome::Replaced => Some(CloseFrame {
            code: 1000,
            reason: Utf8Bytes::from_static("replaced by newer connection"),
        }),
        CloseOutcome::TimedOut => Some(CloseFrame {
            code: 1008,
            reason: Utf8Bytes::from_static("acknowledgement or ping timed out"),
        }),
        CloseOutcome::Closed => None,
    };
    if let Some(frame) = close_frame {
        let _ = timeout(CLOSE_TIMEOUT, socket.send(Message::Close(Some(frame)))).await;
    }
    let _ = timeout(CLOSE_TIMEOUT, socket.close()).await;

    outcome
}

async fn send_with_timeout<S, E>(
    socket: &mut S,
    message: Message,
    write_timeout: Duration,
    cancel: &CancellationToken,
    was_replaced: &AtomicBool,
    shutdown: &CancellationToken,
) -> Result<(), CloseOutcome>
where
    S: Sink<Message, Error = E> + Unpin,
{
    tokio::select! {
        biased;
        () = shutdown.cancelled() => Err(CloseOutcome::ShuttingDown),
        () = cancel.cancelled() => {
            if was_replaced.load(Relaxed) {
                Err(CloseOutcome::Replaced)
            } else {
                Err(CloseOutcome::Closed)
            }
        }
        result = timeout(write_timeout, socket.send(message)) => match result {
            Ok(Ok(())) => Ok(()),
            Ok(Err(_)) | Err(_) => Err(CloseOutcome::Closed),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        pin::Pin,
        task::{Context, Poll},
    };

    use tokio::time::advance;

    use super::*;

    /// In-memory duplex WebSocket stream backed by bounded tokio channels.
    struct MockSocket {
        incoming: mpsc::Receiver<Result<Message, ()>>,
        outgoing: mpsc::Sender<Message>,
        pending_send: Option<Message>,
    }

    impl MockSocket {
        fn pair(
            outbound_cap: usize,
        ) -> (
            Self,
            mpsc::Sender<Result<Message, ()>>,
            mpsc::Receiver<Message>,
        ) {
            let (in_tx, in_rx) = mpsc::channel(16);
            let (out_tx, out_rx) = mpsc::channel(outbound_cap);
            (
                Self {
                    incoming: in_rx,
                    outgoing: out_tx,
                    pending_send: None,
                },
                in_tx,
                out_rx,
            )
        }
    }

    impl Stream for MockSocket {
        type Item = Result<Message, ()>;

        fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            self.incoming.poll_recv(cx)
        }
    }

    impl Sink<Message> for MockSocket {
        type Error = ();

        fn poll_ready(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), ()>> {
            if self.pending_send.is_some() {
                return self.poll_flush(cx);
            }
            if self.outgoing.capacity() > 0 {
                Poll::Ready(Ok(()))
            } else if self.outgoing.is_closed() {
                Poll::Ready(Err(()))
            } else {
                // Wake on a short timer so virtual time tests advance cleanly when stalled.
                let waker = cx.waker().clone();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    waker.wake();
                });
                Poll::Pending
            }
        }

        fn start_send(mut self: Pin<&mut Self>, item: Message) -> Result<(), ()> {
            self.pending_send = Some(item);
            Ok(())
        }

        fn poll_flush(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), ()>> {
            if let Some(msg) = self.pending_send.take() {
                match self.outgoing.try_send(msg) {
                    Ok(()) => Poll::Ready(Ok(())),
                    Err(mpsc::error::TrySendError::Full(msg)) => {
                        self.pending_send = Some(msg);
                        Poll::Pending
                    }
                    Err(mpsc::error::TrySendError::Closed(_)) => Poll::Ready(Err(())),
                }
            } else {
                Poll::Ready(Ok(()))
            }
        }

        fn poll_close(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), ()>> {
            Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn delivers_frame_and_completes_on_ack() {
        let (socket, in_tx, mut out_rx) = MockSocket::pair(8);
        let (tx, rx) = mpsc::channel(OUTBOUND_CAPACITY);
        let cancel = CancellationToken::new();
        let was_replaced = Arc::new(AtomicBool::new(false));
        let shutdown = CancellationToken::new();

        let task = tokio::spawn(drive_connection(
            socket,
            rx,
            ConnectionOptions::with_ping(Duration::from_secs(60)),
            cancel,
            was_replaced,
            shutdown.clone(),
            None,
        ));

        let id = MessageId::new();
        let (reply_tx, reply_rx) = oneshot::channel();
        tx.send(Outbound {
            id,
            frame: Bytes::from(format!(r#"{{"id":"{id}"}}"#)),
            reply: reply_tx,
        })
        .await
        .unwrap();

        let sent = out_rx.recv().await.unwrap();
        let Message::Text(text) = sent else {
            panic!("expected text frame");
        };
        assert!(text.contains(&id.to_string()));

        in_tx
            .send(Ok(Message::Text(Utf8Bytes::from(format!(
                r#"{{"received":"{id}"}}"#
            )))))
            .await
            .unwrap();

        assert_eq!(reply_rx.await.unwrap(), DeliveryOutcome::Acked);

        shutdown.cancel();
        assert_eq!(task.await.unwrap(), CloseOutcome::ShuttingDown);
    }

    #[tokio::test(start_paused = true)]
    async fn closes_and_requeues_after_30s_ack_timeout() {
        let (socket, _in_tx, mut out_rx) = MockSocket::pair(8);
        let (tx, rx) = mpsc::channel(OUTBOUND_CAPACITY);
        let cancel = CancellationToken::new();
        let was_replaced = Arc::new(AtomicBool::new(false));
        let shutdown = CancellationToken::new();

        let task = tokio::spawn(drive_connection(
            socket,
            rx,
            ConnectionOptions::with_ping(Duration::from_secs(60)),
            cancel,
            was_replaced,
            shutdown,
            None,
        ));

        let id = MessageId::new();
        let (reply_tx, reply_rx) = oneshot::channel();
        tx.send(Outbound {
            id,
            frame: Bytes::from(format!(r#"{{"id":"{id}"}}"#)),
            reply: reply_tx,
        })
        .await
        .unwrap();

        let _ = out_rx.recv().await.unwrap();

        // Still waiting just before 30 s.
        advance(Duration::from_secs(29)).await;
        tokio::task::yield_now().await;
        assert!(!task.is_finished());

        // At 30 s without `{"received": ...}`, socket closes and returns Offline.
        advance(Duration::from_secs(2)).await;
        assert_eq!(reply_rx.await.unwrap(), DeliveryOutcome::Offline);
        assert_eq!(task.await.unwrap(), CloseOutcome::TimedOut);
    }

    #[tokio::test]
    async fn replacement_returns_in_flight_work_as_replaced() {
        let (socket, _in_tx, mut out_rx) = MockSocket::pair(8);
        let (tx, rx) = mpsc::channel(OUTBOUND_CAPACITY);
        let cancel = CancellationToken::new();
        let was_replaced = Arc::new(AtomicBool::new(false));
        let shutdown = CancellationToken::new();

        let task = tokio::spawn(drive_connection(
            socket,
            rx,
            ConnectionOptions::with_ping(Duration::from_secs(60)),
            cancel.clone(),
            Arc::clone(&was_replaced),
            shutdown,
            None,
        ));

        let id = MessageId::new();
        let (reply_tx, reply_rx) = oneshot::channel();
        tx.send(Outbound {
            id,
            frame: Bytes::from(format!(r#"{{"id":"{id}"}}"#)),
            reply: reply_tx,
        })
        .await
        .unwrap();

        let _ = out_rx.recv().await.unwrap();
        was_replaced.store(true, Relaxed);
        cancel.cancel();

        assert_eq!(reply_rx.await.unwrap(), DeliveryOutcome::Replaced);
        assert_eq!(task.await.unwrap(), CloseOutcome::Replaced);
    }

    #[tokio::test]
    async fn shutdown_closes_and_returns_work_as_shutting_down() {
        let (socket, _in_tx, mut out_rx) = MockSocket::pair(8);
        let (tx, rx) = mpsc::channel(OUTBOUND_CAPACITY);
        let cancel = CancellationToken::new();
        let was_replaced = Arc::new(AtomicBool::new(false));
        let shutdown = CancellationToken::new();

        let task = tokio::spawn(drive_connection(
            socket,
            rx,
            ConnectionOptions::with_ping(Duration::from_secs(60)),
            cancel,
            was_replaced,
            shutdown.clone(),
            None,
        ));

        let id = MessageId::new();
        let (reply_tx, reply_rx) = oneshot::channel();
        tx.send(Outbound {
            id,
            frame: Bytes::from(format!(r#"{{"id":"{id}"}}"#)),
            reply: reply_tx,
        })
        .await
        .unwrap();

        let _ = out_rx.recv().await.unwrap();
        shutdown.cancel();

        assert_eq!(reply_rx.await.unwrap(), DeliveryOutcome::ShuttingDown);
        assert_eq!(task.await.unwrap(), CloseOutcome::ShuttingDown);
    }

    #[tokio::test(start_paused = true)]
    async fn unanswered_ping_closes_dead_connection() {
        let (socket, _in_tx, mut out_rx) = MockSocket::pair(8);
        let (_tx, rx) = mpsc::channel(OUTBOUND_CAPACITY);
        let cancel = CancellationToken::new();
        let was_replaced = Arc::new(AtomicBool::new(false));
        let shutdown = CancellationToken::new();

        let task = tokio::spawn(drive_connection(
            socket,
            rx,
            ConnectionOptions::with_ping(Duration::from_secs(10)),
            cancel,
            was_replaced,
            shutdown,
            None,
        ));

        // First ping goes out at 10 s.
        advance(Duration::from_secs(10)).await;
        let ping = out_rx.recv().await.unwrap();
        assert!(matches!(ping, Message::Ping(_)));

        // No pong by 20 s -> connection times out.
        advance(Duration::from_secs(11)).await;
        assert_eq!(task.await.unwrap(), CloseOutcome::TimedOut);
    }
}
