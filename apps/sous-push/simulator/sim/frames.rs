//! What the `h2` crate cannot send: a new number of streams in the middle of a connection, and a
//! `GOAWAY` with a text or with an earlier last stream. The frames are changed on their way out.

use std::{
    io,
    pin::Pin,
    sync::{Arc, Mutex, PoisonError},
    task::{Context, Poll, ready},
};

use bytes::{Buf, Bytes, BytesMut};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

const HEAD_BYTES: usize = 9;
const SETTINGS: u8 = 4;
const GO_AWAY: u8 = 7;
const ACK: u8 = 1;
const MAX_CONCURRENT_STREAMS: u16 = 3;

/// `h2` has to wait when so much is not written yet.
const MAX_WAITING_BYTES: usize = 64 * 1024;

/// The changes, for whoever holds the connection. They count from the next frame of their kind.
#[derive(Clone, Default)]
pub struct Changes(Arc<Mutex<Wanted>>);

#[derive(Default)]
struct Wanted {
    streams: Option<u32>,
    go_away: Option<(u32, Bytes)>,
}

impl Changes {
    /// The next `SETTINGS` allow this many streams.
    pub fn set_streams(&self, streams: u32) {
        self.with(|wanted| wanted.streams = Some(streams));
    }

    /// Each `GOAWAY` names a stream that is not after this one, and has this text.
    pub fn set_go_away(&self, last_stream: u32, text: impl Into<Bytes>) {
        let text = text.into();
        self.with(|wanted| wanted.go_away = Some((last_stream, text)));
    }

    fn with(&self, change: impl FnOnce(&mut Wanted)) {
        change(&mut self.0.lock().unwrap_or_else(PoisonError::into_inner));
    }

    fn apply(&self, frame: &[u8], out: &mut BytesMut) {
        let (head, payload) = frame.split_at(HEAD_BYTES);
        let (kind, flags) = (head[3], head[4]);
        let mut payload = payload.to_vec();
        self.with(|wanted| match kind {
            SETTINGS if flags & ACK == 0 => {
                if let Some(streams) = wanted.streams {
                    let mut kept = Vec::with_capacity(payload.len() + 6);
                    for setting in payload.as_chunks::<6>().0 {
                        if setting[..2] != MAX_CONCURRENT_STREAMS.to_be_bytes() {
                            kept.extend_from_slice(setting);
                        }
                    }
                    kept.extend(MAX_CONCURRENT_STREAMS.to_be_bytes());
                    kept.extend(streams.to_be_bytes());
                    payload = kept;
                }
            }
            GO_AWAY => {
                if let Some((last_stream, text)) = &wanted.go_away {
                    let named =
                        u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
                    payload[..4].copy_from_slice(&named.min(*last_stream).to_be_bytes());
                    payload.extend_from_slice(text);
                }
            }
            _ => {}
        });
        let length = u32::try_from(payload.len()).expect("a frame is small");
        out.extend_from_slice(&length.to_be_bytes()[1..]);
        out.extend_from_slice(&head[3..]);
        out.extend_from_slice(&payload);
    }
}

pub struct Frames<S> {
    stream: S,
    changes: Changes,
    /// The beginning of a frame, until it is known whether it changes and it is complete.
    begun: Vec<u8>,
    /// Bytes of the current frame that pass as they are.
    passing: usize,
    out: BytesMut,
}

impl<S> Frames<S> {
    pub fn new(stream: S, changes: Changes) -> Self {
        Self {
            stream,
            changes,
            begun: Vec::with_capacity(64),
            passing: 0,
            out: BytesMut::with_capacity(16 * 1024),
        }
    }

    fn write(&mut self, mut bytes: &[u8]) {
        while !bytes.is_empty() {
            if self.passing > 0 {
                let (passing, rest) = bytes.split_at(self.passing.min(bytes.len()));
                self.out.extend_from_slice(passing);
                self.passing -= passing.len();
                bytes = rest;
                continue;
            }
            let length = |head: &[u8]| {
                u32::from_be_bytes([0, head[0], head[1], head[2]]) as usize + HEAD_BYTES
            };
            let end = if self.begun.len() < HEAD_BYTES {
                HEAD_BYTES
            } else {
                length(&self.begun)
            };
            let (part, rest) = bytes.split_at((end - self.begun.len()).min(bytes.len()));
            self.begun.extend_from_slice(part);
            bytes = rest;
            if self.begun.len() < HEAD_BYTES {
                return;
            }
            let end = length(&self.begun);
            if !matches!(self.begun[3], SETTINGS | GO_AWAY) {
                self.out.extend_from_slice(&self.begun);
                self.passing = end - self.begun.len();
                self.begun.clear();
            } else if self.begun.len() == end {
                self.changes.apply(&self.begun, &mut self.out);
                self.begun.clear();
            }
        }
    }
}

impl<S: AsyncWrite + Unpin> Frames<S> {
    fn poll_write_out(&mut self, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        while !self.out.is_empty() {
            let count = ready!(Pin::new(&mut self.stream).poll_write(context, &self.out))?;
            if count == 0 {
                return Poll::Ready(Err(io::ErrorKind::WriteZero.into()));
            }
            self.out.advance(count);
        }
        Poll::Ready(Ok(()))
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Frames<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if this.out.len() >= MAX_WAITING_BYTES {
            ready!(this.poll_write_out(context))?;
        }
        this.write(bytes);
        Poll::Ready(Ok(bytes.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        ready!(this.poll_write_out(context))?;
        Pin::new(&mut this.stream).poll_flush(context)
    }

    fn poll_shutdown(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        ready!(this.poll_write_out(context))?;
        Pin::new(&mut this.stream).poll_shutdown(context)
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Frames<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().stream).poll_read(context, buffer)
    }
}
