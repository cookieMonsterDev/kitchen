use std::{
    collections::{BTreeMap, VecDeque},
    ops::Range,
    time::Duration,
};

use base64::{Engine, prelude::BASE64_URL_SAFE_NO_PAD};
use bytes::Bytes;
use uuid::Uuid;

use super::{Millis, keys::Keys};
use crate::{
    codes::ClientError,
    config::Namespace,
    node::{PublishOptions, Recovery},
    protocol::{ClientInfo, HistoryRequest, HistoryResult, Publication, StreamPosition},
};

/// The history of one channel, and what is still known when its publications are gone.
pub struct Stream {
    epoch: Epoch,
    /// That of the last publication, or zero before the first one.
    offset: u64,
    /// Their offsets follow each other and end with `offset`. Some may have expired.
    publications: VecDeque<Stored>,
    version: Option<Box<Version>>,
    keys: Option<Box<Keys>>,
    /// When nobody needs the position any more.
    forget_at: Millis,
}

/// A publication without its offset. It takes 48 bytes besides the data.
pub struct Stored {
    data: Bytes,
    expires_at: Millis,
    /// What most publications do not have.
    extras: Option<Box<Extras>>,
}

struct Extras {
    info: Option<ClientInfo>,
    tags: BTreeMap<String, String>,
}

/// The version of the last message that had one.
struct Version {
    number: u64,
    epoch: String,
}

/// Eight random letters.
struct Epoch([u8; 8]);

impl Epoch {
    fn new() -> Self {
        let mut letters = [0; 8];
        let random = &Uuid::new_v4().into_bytes()[..6];
        BASE64_URL_SAFE_NO_PAD
            .encode_slice(random, &mut letters)
            .expect("six bytes are eight letters in base64");
        Self(letters)
    }

    fn as_str(&self) -> &str {
        str::from_utf8(&self.0).expect("base64 is ASCII")
    }
}

impl Stream {
    pub fn new() -> Self {
        Self {
            epoch: Epoch::new(),
            offset: 0,
            publications: VecDeque::new(),
            version: None,
            keys: None,
            forget_at: 0,
        }
    }

    pub fn position(&self) -> StreamPosition {
        StreamPosition {
            offset: self.offset,
            epoch: self.epoch.as_str().to_owned(),
        }
    }

    /// Adds the publication, and tells it its offset.
    pub fn append(&mut self, publication: &mut Publication, namespace: &Namespace, now: Millis) {
        self.offset += 1;
        publication.offset = self.offset;
        let has_extras = publication.info.is_some() || !publication.tags.is_empty();
        let extras = has_extras.then(|| {
            Box::new(Extras {
                info: publication.info.clone(),
                tags: publication.tags.clone(),
            })
        });
        if self.publications.len() >= namespace.history_size {
            self.publications.pop_front();
        }
        self.publications.push_back(Stored {
            data: publication.data.clone(),
            expires_at: after(now, namespace.history_ttl),
            extras,
        });
        self.keep_position(namespace, now);
    }

    /// Remembers the position for some time from now. Until the first publication that is only
    /// `history_ttl`, because clients can ask for channels with any name.
    pub fn keep_position(&mut self, namespace: &Namespace, now: Millis) {
        let ttl = match self.offset {
            0 => namespace.history_ttl,
            _ => namespace.history_meta_ttl,
        };
        self.forget_at = self.forget_at.max(after(now, ttl));
    }

    /// Whether the message, or a newer one of the same epoch, was already published.
    pub fn has_version(&self, options: &PublishOptions) -> bool {
        self.version.as_ref().is_some_and(|last| {
            let is_comparable =
                options.version_epoch.is_empty() || options.version_epoch == last.epoch;
            options.version > 0 && options.version <= last.number && is_comparable
        })
    }

    pub fn set_version(&mut self, options: &PublishOptions) {
        if options.version > 0 {
            self.version = Some(Box::new(Version {
                number: options.version,
                epoch: options.version_epoch.clone(),
            }));
        }
    }

    /// Returns the position of the message that was published with the key, if there is one. It is
    /// zero when that message is not in the history.
    pub fn position_of(&self, key: &str, now: Millis) -> Option<StreamPosition> {
        let offset = self.keys.as_ref()?.offset(key, now)?;
        if offset == 0 {
            return Some(StreamPosition::default());
        }
        Some(StreamPosition {
            offset,
            ..self.position()
        })
    }

    pub fn add_key(&mut self, key: &str, offset: u64, now: Millis) {
        self.keys.get_or_insert_default().insert(key, offset, now);
    }

    /// Leaves out what does not fit into `max_bytes`, but not the first publication.
    pub fn history(
        &self,
        request: &HistoryRequest,
        max_bytes: usize,
        now: Millis,
    ) -> Result<HistoryResult, ClientError> {
        let mut offsets = self.offsets(now);
        if let Some(since) = &request.since {
            if request.reverse && since.offset == 0 {
                return Err(ClientError::BAD_REQUEST);
            }
            if !self.has_epoch(&since.epoch) {
                return Err(ClientError::UNRECOVERABLE_POSITION);
            }
            if request.reverse {
                offsets.end = since.offset.clamp(offsets.start, offsets.end);
            } else {
                let next = since.offset.saturating_add(1);
                offsets.start = next.clamp(offsets.start, offsets.end);
            }
        }
        // There is no limit below zero.
        let limit = usize::try_from(request.limit).unwrap_or(usize::MAX);
        let mut bytes = 0;
        let fits = |publication: &Publication| {
            let is_first = bytes == 0;
            bytes += publication.size();
            is_first || bytes <= max_bytes
        };
        let publications = self.publications(offsets);
        let position = self.position();
        Ok(HistoryResult {
            publications: if request.reverse {
                publications.rev().take(limit).take_while(fits).collect()
            } else {
                publications.take(limit).take_while(fits).collect()
            },
            epoch: position.epoch,
            offset: position.offset,
        })
    }

    /// Returns everything that was published after `since`, or nothing if that is not possible, for
    /// example because it takes more than `max_bytes`.
    pub fn recover(
        &self,
        since: Option<&StreamPosition>,
        namespace: &Namespace,
        max_bytes: usize,
        now: Millis,
    ) -> Recovery {
        let offsets = self.offsets(now);
        let missed = since
            .filter(|since| self.has_epoch(&since.epoch))
            .map(|since| since.offset.saturating_add(1)..offsets.end)
            .filter(|missed| (offsets.start..=offsets.end).contains(&missed.start))
            .filter(|missed| {
                let limit = namespace.recovery_max_publication_limit as u64;
                missed.end - missed.start <= limit
            });
        let publications = missed.and_then(|missed| self.up_to(max_bytes, missed));
        Recovery {
            position: self.position(),
            is_complete: publications.is_some(),
            publications: publications.unwrap_or_default(),
        }
    }

    /// Takes the publications away. The position stays, so that subscribers can go on.
    pub fn take_publications(&mut self) -> VecDeque<Stored> {
        std::mem::take(&mut self.publications)
    }

    /// When [`Self::remove_expired`] has something to do, or when an idle stream is over.
    pub fn next_expiry(&self) -> Millis {
        let publication = self.publications.front().map(|first| first.expires_at);
        let key = self.keys.as_ref().and_then(|keys| keys.next_expiry());
        let content = publication.into_iter().chain(key).min();
        content.unwrap_or(self.forget_at)
    }

    /// Removes up to `limit` publications and keys. Returns how many there were.
    pub fn remove_expired(&mut self, now: Millis, limit: usize) -> usize {
        let first = self.publications.iter().take(limit);
        let mut removed = first.take_while(|first| first.expires_at <= now).count();
        self.publications.drain(..removed);
        if self.publications.len() < self.publications.capacity() / 4 {
            self.publications.shrink_to(self.publications.len() * 2);
        }
        if let Some(keys) = &mut self.keys {
            removed += keys.remove_expired(now, limit - removed);
            if keys.is_empty() {
                self.keys = None;
            }
        }
        removed
    }

    /// Whether nothing but the position is left.
    pub fn is_idle(&self) -> bool {
        self.publications.is_empty() && self.keys.is_none()
    }

    /// The number of publications and keys, whether they have expired or not.
    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.publications.len() + self.keys.as_ref().map_or(0, |keys| keys.len())
    }

    /// A client that does not know the epoch trusts that it is still the same.
    fn has_epoch(&self, epoch: &str) -> bool {
        epoch.is_empty() || epoch == self.epoch.as_str()
    }

    /// The offsets of the publications that have not expired.
    fn offsets(&self, now: Millis) -> Range<u64> {
        let expired = self
            .publications
            .partition_point(|publication| publication.expires_at <= now);
        let end = self.offset + 1;
        end - (self.publications.len() - expired) as u64..end
    }

    /// All publications with these offsets, unless they take more than `max_bytes` together.
    fn up_to(&self, max_bytes: usize, offsets: Range<u64>) -> Option<Vec<Publication>> {
        let mut room = max_bytes;
        let mut publications = Vec::new();
        for publication in self.publications(offsets) {
            room = room.checked_sub(publication.size())?;
            publications.push(publication);
        }
        Some(publications)
    }

    /// The publications with these offsets, which must be there.
    fn publications(&self, offsets: Range<u64>) -> impl DoubleEndedIterator<Item = Publication> {
        let oldest = self.offset + 1 - self.publications.len() as u64;
        let index = |offset| (offset - oldest) as usize;
        let stored = self
            .publications
            .range(index(offsets.start)..index(offsets.end));
        stored.enumerate().map(move |(index, stored)| {
            let extras = stored.extras.as_deref();
            Publication {
                data: stored.data.clone(),
                info: extras.and_then(|extras| extras.info.clone()),
                offset: offsets.start + index as u64,
                tags: extras.map_or_else(BTreeMap::new, |extras| extras.tags.clone()),
            }
        })
    }
}

pub fn after(now: Millis, time: Duration) -> Millis {
    now.saturating_add(time.as_millis() as Millis)
}
