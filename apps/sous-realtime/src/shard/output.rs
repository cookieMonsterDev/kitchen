use std::{cell::RefCell, collections::VecDeque, io, rc::Rc, sync::Arc};

use bytes::Bytes;
use tokio::net::tcp::OwnedWriteHalf;

use crate::frame::Frame;

/// The most that small messages are combined to.
const WRITE_BYTES: usize = 64 * 1024;

/// About what a frame takes besides its bytes. Without it, a client could have many times the
/// limit in tiny frames.
const FRAME_OVERHEAD: usize = 64;

/// The replies that may wait before the client has to read some of them.
const MAX_REPLY_BYTES: usize = 64 * 1024;

/// The frames for which an output keeps room while nothing waits.
const IDLE_CAPACITY: usize = 4;

thread_local! {
    /// Where small frames are combined, for one connection of the shard after the other.
    static COMBINED: RefCell<Box<[u8]>> = RefCell::new(vec![0; WRITE_BYTES].into());
}

/// The frames that wait to be sent to one client.
#[derive(Default)]
pub struct Output {
    frames: VecDeque<Rc<Frame>>,
    /// How much of the first frame has been sent.
    sent: usize,
    /// What the frames take together that are not replies.
    pushed_bytes: usize,
    reply_bytes: usize,
}

impl Output {
    pub fn push(&mut self, frame: Rc<Frame>) {
        *self.bytes_like(&frame) += size_of_frame(&frame);
        self.frames.push_back(frame);
    }

    /// About how much memory the frames take that the client has not asked for, if no other
    /// connection shares them.
    pub fn pushed_bytes(&self) -> usize {
        self.pushed_bytes
    }

    /// Whether the client has to read before it can ask for more.
    pub fn has_many_replies(&self) -> bool {
        self.reply_bytes > MAX_REPLY_BYTES
    }

    fn bytes_like(&mut self, frame: &Frame) -> &mut usize {
        if frame.is_reply() {
            &mut self.reply_bytes
        } else {
            &mut self.pushed_bytes
        }
    }

    /// Drops every frame of which the client has seen nothing.
    pub fn drop_unsent(&mut self) {
        while self.frames.len() > usize::from(self.sent > 0)
            && let Some(frame) = self.frames.pop_back()
        {
            *self.bytes_like(&frame) -= size_of_frame(&frame);
        }
    }

    /// Gives back the memory that many waiting frames have needed.
    pub fn shrink(&mut self) {
        self.frames.shrink_to(IDLE_CAPACITY);
    }

    /// Sends as much as possible. Several small frames go into one write, because a write costs
    /// far more than a copy. The error is `WouldBlock` when the client has to read before more fits
    /// into its connection.
    pub fn flush(&mut self, stream: &OwnedWriteHalf) -> io::Result<()> {
        while let Some(first) = self.frames.front() {
            let rest = &first.as_bytes()[self.sent..];
            let sent = if self.frames.len() == 1 {
                stream.try_write(rest)
            } else {
                COMBINED.with_borrow_mut(|buffer| match self.combine(buffer) {
                    len if len > rest.len() => stream.try_write(&buffer[..len]),
                    _ => stream.try_write(rest),
                })
            };
            self.advance(sent?);
        }
        Ok(())
    }

    /// Takes frames from the front, for a transport that writes by itself.
    pub fn take(&mut self) -> Option<Bytes> {
        let first = self.frames.front()?.as_bytes();
        let bytes = if self.frames.len() == 1 || first.len() > WRITE_BYTES {
            Bytes::from_owner(Arc::clone(first))
        } else {
            COMBINED.with_borrow_mut(|buffer| {
                let len = self.combine(buffer);
                Bytes::copy_from_slice(&buffer[..len])
            })
        };
        self.advance(bytes.len());
        Some(bytes)
    }

    /// Copies the frames from the front that fit as a whole, and returns their length.
    fn combine(&self, buffer: &mut [u8]) -> usize {
        let mut len = 0;
        let mut skipped = self.sent;
        for frame in &self.frames {
            let bytes = &frame.as_bytes()[skipped..];
            let Some(target) = buffer.get_mut(len..len + bytes.len()) else {
                break;
            };
            target.copy_from_slice(bytes);
            len += bytes.len();
            skipped = 0;
        }
        len
    }

    fn advance(&mut self, sent: usize) {
        self.sent += sent;
        while let Some(first) = self.frames.front()
            && self.sent >= first.as_bytes().len()
            && let Some(first) = self.frames.pop_front()
        {
            self.sent -= first.as_bytes().len();
            *self.bytes_like(&first) -= size_of_frame(&first);
        }
    }
}

fn size_of_frame(frame: &Frame) -> usize {
    frame.as_bytes().len() + FRAME_OVERHEAD
}
