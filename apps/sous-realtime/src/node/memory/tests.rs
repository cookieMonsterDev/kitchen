use std::{
    num::NonZeroUsize,
    pin::pin,
    sync::{Mutex, PoisonError},
    task::{Context, Poll, Waker},
    thread,
    time::Duration,
};

use bytes::Bytes;

use super::*;
use crate::config;

const CHANNEL: &str = "news";
const MINUTE: Duration = Duration::from_mins(1);
const HOUR: Duration = Duration::from_hours(1);

/// Five publications for an hour, and the position for ten.
fn namespace() -> Namespace {
    let toml = r#"
        [default]
        history_size = 5
        history_ttl = "1h"
        history_meta_ttl = "10h"
        recovery_max_publication_limit = 4
    "#;
    config::namespaces(toml).of(CHANNEL).unwrap().clone()
}

fn memory() -> Memory {
    Memory::new(NonZeroUsize::MAX)
}

fn publication(data: &'static str) -> Publication {
    Publication {
        data: data.into(),
        ..Publication::default()
    }
}

fn with_key(key: &str) -> PublishOptions {
    PublishOptions {
        idempotency_key: Some(key.to_owned()),
        ..PublishOptions::default()
    }
}

fn with_version(version: u64, epoch: &str) -> PublishOptions {
    PublishOptions {
        version,
        version_epoch: epoch.to_owned(),
        ..PublishOptions::default()
    }
}

impl Memory {
    /// Publishes to the history. Returns the position, and whether the message was sent.
    fn try_publish(&self, options: &PublishOptions) -> (StreamPosition, bool) {
        let mut sent = None;
        let namespace = namespace();
        let position = self.publish(
            CHANNEL,
            Some(&namespace),
            publication("1"),
            options,
            |publication, position| sent = Some((publication.offset, position)),
        );
        if let Some(sent) = &sent {
            assert_eq!(*sent, (position.offset, position.clone()));
        }
        (position, sent.is_some())
    }

    /// Publishes ordinary messages. Returns the last position.
    fn publish_many(&self, count: usize) -> StreamPosition {
        let mut position = StreamPosition::default();
        for _ in 0..count {
            position = self.try_publish(&PublishOptions::default()).0;
        }
        position
    }

    fn read(
        &self,
        limit: i32,
        since: Option<&StreamPosition>,
        reverse: bool,
    ) -> Result<Vec<u64>, ClientError> {
        let request = HistoryRequest {
            channel: CHANNEL.to_owned(),
            limit,
            since: since.cloned(),
            reverse,
        };
        let result = self.history(&namespace(), &request, usize::MAX)?;
        assert_eq!((result.offset, result.epoch), self.position());
        Ok(offsets(&result.publications))
    }

    fn position(&self) -> (u64, String) {
        let position = self
            .recover(CHANNEL, &namespace(), None, usize::MAX)
            .position;
        (position.offset, position.epoch)
    }

    /// Returns what was recovered, if that was possible.
    fn recovered(&self, epoch: &str, offset: u64) -> Option<Vec<u64>> {
        let since = StreamPosition {
            offset,
            epoch: epoch.to_owned(),
        };
        let recovery = self.recover(CHANNEL, &namespace(), Some(&since), usize::MAX);
        let position = recovery.position;
        assert_eq!((position.offset, position.epoch), self.position());
        let offsets = offsets(&recovery.publications);
        assert!(recovery.is_complete || offsets.is_empty());
        recovery.is_complete.then_some(offsets)
    }

    /// Cleans up everything. Returns how often it let others take their turn.
    fn clean_up_now(&self, has_subscribers: impl Fn(&str) -> bool) -> usize {
        let mut cleanup = pin!(self.clean_up(has_subscribers));
        let mut context = Context::from_waker(Waker::noop());
        let polls = (0..).take_while(|_| cleanup.as_mut().poll(&mut context) == Poll::Pending);
        polls.count()
    }

    /// The numbers of streams, and of the publications and keys in them.
    fn size(&self) -> (usize, usize) {
        let stripes = (0..Stripes::<Streams>::COUNT).map(|index| self.streams.at(index).size());
        stripes.fold((0, 0), |sum, size| (sum.0 + size.0, sum.1 + size.1))
    }
}

fn offsets(publications: &[Publication]) -> Vec<u64> {
    let offsets = publications.iter().map(|publication| publication.offset);
    offsets.collect()
}

fn never(_channel: &str) -> bool {
    false
}

#[test]
fn concurrent_publications_are_sent_in_the_order_of_their_offsets() {
    let memory = memory();
    let sent = Mutex::new(Vec::new());
    let namespace = namespace();
    thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                for _ in 0..500 {
                    let options = PublishOptions::default();
                    memory.publish(
                        CHANNEL,
                        Some(&namespace),
                        publication("1"),
                        &options,
                        |publication, _| {
                            thread::yield_now();
                            let mut sent = sent.lock().unwrap_or_else(PoisonError::into_inner);
                            sent.push(publication.offset);
                        },
                    );
                }
            });
        }
    });
    assert_eq!(sent.into_inner().unwrap(), Vec::from_iter(1..=2000));
}

#[test]
fn the_history_has_the_whole_publication_and_shares_its_data() {
    let memory = memory();
    let sent = Publication {
        data: Bytes::from(vec![b'1'; 100]),
        info: Some(ClientInfo {
            user: "42".to_owned(),
            ..ClientInfo::default()
        }),
        offset: 0,
        tags: [("a".to_owned(), "b".to_owned())].into(),
    };
    let options = PublishOptions::default();
    memory.publish(
        CHANNEL,
        Some(&namespace()),
        sent.clone(),
        &options,
        |_, _| {},
    );
    let request = HistoryRequest {
        channel: CHANNEL.to_owned(),
        limit: -1,
        ..HistoryRequest::default()
    };
    let stored = memory
        .history(&namespace(), &request, usize::MAX)
        .unwrap()
        .publications;
    assert_eq!(stored[0].data.as_ptr(), sent.data.as_ptr());
    assert_eq!(stored, [Publication { offset: 1, ..sent }]);
}

#[test]
fn reads_the_history_in_both_directions() {
    let memory = memory();
    let epoch = memory.publish_many(8).epoch;
    let known = |offset| {
        Some(StreamPosition {
            offset,
            epoch: epoch.clone(),
        })
    };
    for (limit, since, reverse, expected) in [
        (0, None, false, &[][..]),
        (-1, None, false, &[4, 5, 6, 7, 8]),
        (i32::MIN, None, false, &[4, 5, 6, 7, 8]),
        (i32::MAX, None, false, &[4, 5, 6, 7, 8]),
        (2, None, false, &[4, 5]),
        (2, None, true, &[8, 7]),
        (-1, None, true, &[8, 7, 6, 5, 4]),
        (-1, known(0), false, &[4, 5, 6, 7, 8]),
        (-1, known(3), false, &[4, 5, 6, 7, 8]),
        (2, known(5), false, &[6, 7]),
        (-1, known(8), false, &[]),
        (-1, known(9), false, &[]),
        (-1, known(u64::MAX), false, &[]),
        (-1, known(1), true, &[]),
        (-1, known(4), true, &[]),
        (-1, known(6), true, &[5, 4]),
        (1, known(6), true, &[5]),
        (-1, known(9), true, &[8, 7, 6, 5, 4]),
        (-1, known(u64::MAX), true, &[8, 7, 6, 5, 4]),
    ] {
        let offsets = memory.read(limit, since.as_ref(), reverse);
        assert_eq!(offsets.unwrap(), expected, "{limit} {since:?} {reverse}");
    }
}

#[test]
fn a_history_request_needs_a_position_that_exists() {
    let memory = memory();
    let epoch = memory.publish_many(3).epoch;
    let since = |offset, epoch: &str| StreamPosition {
        offset,
        epoch: epoch.to_owned(),
    };
    for limit in [0, -1] {
        let other = memory.read(limit, Some(&since(1, "other")), false);
        assert_eq!(other, Err(ClientError::UNRECOVERABLE_POSITION));
        let before_the_start = memory.read(limit, Some(&since(0, &epoch)), true);
        assert_eq!(before_the_start, Err(ClientError::BAD_REQUEST));
    }
    let without_epoch = memory.read(-1, Some(&since(1, "")), false);
    assert_eq!(without_epoch.unwrap(), [2, 3]);
}

#[test]
fn recovers_everything_or_nothing() {
    let memory = memory();
    let epoch = memory.publish_many(23).epoch;
    for (since, expected) in [
        (23, Some(&[][..])),
        (22, Some(&[23])),
        (19, Some(&[20, 21, 22, 23])),
        // They are all there, but more than the limit.
        (18, None),
        (17, None),
        (0, None),
        (24, None),
        (u64::MAX, None),
    ] {
        let recovered = memory.recovered(&epoch, since);
        assert_eq!(recovered.as_deref(), expected, "{since}");
        assert_eq!(memory.recovered("", since), recovered, "{since}");
        assert_eq!(memory.recovered("other", since), None, "{since}");
    }
    let first = memory.recover(CHANNEL, &namespace(), None, usize::MAX);
    assert!(!first.is_complete && first.publications.is_empty());
}

#[test]
fn does_not_recover_what_history_size_has_displaced() {
    let memory = memory();
    let epoch = memory.publish_many(8).epoch;
    let mut namespace = namespace();
    namespace.recovery_max_publication_limit = 100;
    for (offset, is_complete) in [(3, true), (2, false)] {
        let epoch = epoch.clone();
        let since = StreamPosition { offset, epoch };
        let recovery = memory.recover(CHANNEL, &namespace, Some(&since), usize::MAX);
        assert_eq!(recovery.is_complete, is_complete, "{offset}");
    }
}

/// A client can know the position of a channel to which nobody has published yet.
#[test]
fn recovers_from_the_start() {
    let memory = memory();
    let (offset, epoch) = memory.position();
    assert_eq!((offset, epoch.len()), (0, 8));
    assert_eq!(memory.recovered(&epoch, 0), Some(vec![]));
    assert_eq!(memory.publish_many(2).epoch, epoch);
    assert_eq!(memory.recovered(&epoch, 0), Some(vec![1, 2]));
}

#[test]
fn every_stream_has_an_epoch_of_its_own() {
    let (first, second) = (memory(), memory());
    assert_ne!(first.position().1, second.position().1);
}

#[test]
fn a_repeated_key_gives_the_earlier_position_and_sends_nothing() {
    let mut memory = memory();
    let (first, is_sent) = memory.try_publish(&with_key("a"));
    assert!(is_sent && first.offset == 1);
    memory.publish_many(1);
    memory.advance(4 * MINUTE);
    assert_eq!(memory.try_publish(&with_key("a")), (first.clone(), false));
    assert_eq!(memory.try_publish(&with_key("b")).0.offset, 3);

    // Five minutes are counted from the publication, not from the last attempt.
    memory.advance(MINUTE);
    let (second, is_sent) = memory.try_publish(&with_key("a"));
    assert!(is_sent && second.offset == 4);

    // The cleanup removes the old entry, not the new one.
    memory.advance(2 * MINUTE);
    memory.clean_up_now(never);
    assert_eq!(memory.try_publish(&with_key("a")), (second, false));
}

#[test]
fn a_key_works_without_a_history() {
    let mut memory = memory();
    let publish = |memory: &Memory, channel, key| {
        let mut is_sent = false;
        let options = with_key(key);
        let position = memory.publish(
            channel,
            None,
            publication("1"),
            &options,
            |publication, position| {
                assert_eq!((publication.offset, position), Default::default());
                is_sent = true;
            },
        );
        assert_eq!(position, StreamPosition::default());
        is_sent
    };
    assert!(publish(&memory, CHANNEL, "a"));
    assert!(!publish(&memory, CHANNEL, "a"));
    assert!(publish(&memory, "other", "a"));
    // The message with the key is not in the history, whatever this request asks for.
    let repeated = memory.try_publish(&with_key("a"));
    assert_eq!(repeated, (StreamPosition::default(), false));

    memory.advance(6 * MINUTE);
    memory.clean_up_now(never);
    assert_eq!(memory.size(), (0, 0));
    assert!(publish(&memory, CHANNEL, "a"));
}

#[test]
fn an_old_version_is_not_published() {
    let memory = memory();
    for (version, epoch, offset, is_sent) in [
        (5, "", 1, true),
        (5, "", 1, false),
        (4, "", 1, false),
        (6, "", 2, true),
        // It has no version, and does not change what is known.
        (0, "", 3, true),
        (6, "", 3, false),
        (3, "x", 4, true),
        (3, "x", 4, false),
        (4, "x", 5, true),
        (4, "", 5, false),
        (1, "y", 6, true),
        (u64::MAX, "y", 7, true),
        (u64::MAX, "y", 7, false),
    ] {
        let result = memory.try_publish(&with_version(version, epoch));
        let result = (result.0.offset, result.1);
        assert_eq!(result, (offset, is_sent), "{version} {epoch}");
    }
}

#[test]
fn a_message_that_is_not_published_does_not_use_up_its_key() {
    let memory = memory();
    memory.try_publish(&with_version(5, ""));
    let mut options = with_version(4, "");
    options.idempotency_key = Some("a".to_owned());
    assert!(!memory.try_publish(&options).1);
    options.version = 6;
    assert!(memory.try_publish(&options).1);
}

#[test]
fn removing_the_history_keeps_the_position() {
    let memory = memory();
    let mut options = with_version(5, "");
    options.idempotency_key = Some("a".to_owned());
    let position = memory.try_publish(&options).0;
    memory.remove_history(CHANNEL);
    memory.remove_history("unknown");
    assert!(memory.read(-1, None, false).unwrap().is_empty());
    assert_eq!(memory.recovered(&position.epoch, 1), Some(vec![]));
    assert_eq!(memory.recovered(&position.epoch, 0), None);
    assert_eq!(memory.try_publish(&with_key("a")), (position, false));
    assert!(!memory.try_publish(&with_version(5, "")).1);
    assert_eq!(memory.publish_many(1).offset, 2);
    assert_eq!(memory.read(-1, None, false).unwrap(), [2]);
    assert_eq!(memory.size().0, 1);
}

#[test]
fn publications_expire_without_a_cleanup() {
    let mut memory = memory();
    let epoch = memory.publish_many(2).epoch;
    memory.advance(40 * MINUTE);
    memory.publish_many(1);
    assert_eq!(memory.read(-1, None, false).unwrap(), [1, 2, 3]);
    memory.advance(30 * MINUTE);
    assert_eq!(memory.read(-1, None, false).unwrap(), [3]);
    assert_eq!(memory.read(-1, None, true).unwrap(), [3]);
    assert_eq!(memory.recovered(&epoch, 2), Some(vec![3]));
    assert_eq!(memory.recovered(&epoch, 1), None);
    memory.advance(HOUR);
    assert!(memory.read(-1, None, false).unwrap().is_empty());
    assert_eq!(memory.recovered(&epoch, 3), Some(vec![]));
    assert_eq!(memory.recovered(&epoch, 2), None);
    let next = memory.publish_many(1);
    assert_eq!((next.offset, next.epoch), (4, epoch));
}

#[test]
fn the_cleanup_removes_only_what_has_expired() {
    let mut memory = memory();
    memory.publish_many(2);
    memory.try_publish(&with_key("a"));
    memory.clean_up_now(never);
    assert_eq!(memory.size(), (1, 4));
    memory.advance(6 * MINUTE);
    memory.clean_up_now(never);
    assert_eq!(memory.size(), (1, 3), "the key");
    memory.advance(50 * MINUTE);
    memory.publish_many(1);
    memory.advance(5 * MINUTE);
    memory.clean_up_now(never);
    assert_eq!(memory.size(), (1, 1), "the older publications");
    memory.advance(HOUR);
    memory.clean_up_now(never);
    assert_eq!(memory.size(), (1, 0), "all publications");
}

/// The next visit to an idle stream is far away. It must then come earlier.
#[test]
fn the_cleanup_finds_publications_in_a_stream_that_was_idle() {
    let mut memory = memory();
    for _ in 0..3 {
        memory.publish_many(1);
        memory.advance(2 * HOUR);
        memory.clean_up_now(never);
        assert_eq!(memory.size(), (1, 0));
    }
}

#[test]
fn the_position_is_remembered_after_the_last_use() {
    let mut memory = memory();
    let epoch = memory.publish_many(1).epoch;
    for _ in 0..2 {
        memory.advance(9 * HOUR);
        memory.clean_up_now(never);
        assert_eq!(memory.position(), (1, epoch.clone()));
    }
    memory.advance(11 * HOUR);
    memory.clean_up_now(never);
    assert_eq!(memory.size(), (0, 0));
    let (offset, new_epoch) = memory.position();
    assert_eq!(offset, 0);
    assert_ne!(new_epoch, epoch);
    assert_eq!(memory.recovered(&epoch, 1), None);
}

/// Clients could otherwise fill the memory with positions of channels that nobody uses.
#[test]
fn the_position_before_the_first_publication_is_soon_forgotten() {
    let mut memory = memory();
    let epoch = memory.position().1;
    memory.advance(50 * MINUTE);
    memory.clean_up_now(never);
    assert_eq!(memory.position().1, epoch);
    memory.advance(70 * MINUTE);
    memory.clean_up_now(never);
    assert_eq!(memory.size(), (0, 0));
}

#[test]
fn a_channel_with_subscribers_keeps_its_position() {
    let mut memory = memory();
    let epoch = memory.publish_many(1).epoch;
    for _ in 0..3 {
        memory.advance(100 * HOUR);
        memory.clean_up_now(|channel| channel == CHANNEL);
        assert_eq!(memory.size(), (1, 0));
    }

    // The last one leaves, and may come back.
    memory.keep_position(CHANNEL, &namespace());
    memory.advance(9 * HOUR);
    memory.clean_up_now(never);
    assert_eq!(memory.recovered(&epoch, 1), Some(vec![]));
    memory.advance(11 * HOUR);
    memory.clean_up_now(never);
    assert_eq!(memory.size(), (0, 0));
}

/// Clients that may publish to any channel could otherwise fill the memory with positions.
#[test]
fn forgets_the_positions_of_the_channels_that_were_idle_longest() {
    const LIMIT: usize = 10 * Stripes::<Streams>::COUNT;
    let mut memory = Memory::new(NonZeroUsize::new(LIMIT).unwrap());
    let namespace = namespace();
    let publish = |memory: &Memory, group: &str| {
        let channels = (0..LIMIT).map(|number| format!("{group}{number}"));
        for channel in channels {
            let options = PublishOptions::default();
            let publication = publication("1");
            memory.publish(&channel, Some(&namespace), publication, &options, |_, _| {});
        }
    };
    let known = |memory: &Memory, group: &str| {
        let channels = (0..LIMIT).map(|number| format!("{group}{number}"));
        let is_known = |channel: &String| memory.streams.of(channel).contains(channel);
        channels.filter(is_known).count()
    };
    publish(&memory, "old");
    memory.advance(MINUTE);
    publish(&memory, "new");
    memory.clean_up_now(never);
    assert_eq!(memory.size(), (2 * LIMIT, 2 * LIMIT), "nothing has expired");

    // One of the oldest was used again, and another one has a subscriber.
    memory.advance(2 * HOUR);
    memory.keep_position("old1", &namespace);
    memory.clean_up_now(|channel| channel == "old2");
    let (channels, publications) = memory.size();
    assert!(
        (LIMIT * 9 / 10..=LIMIT + 1).contains(&channels),
        "{channels}"
    );
    assert_eq!(publications, 0);
    assert!(memory.streams.of("old1").contains("old1"));
    assert!(memory.streams.of("old2").contains("old2"));
    let (old, new) = (known(&memory, "old"), known(&memory, "new"));
    assert!(
        old < LIMIT / 4 && new > LIMIT * 3 / 4,
        "{old} old, {new} new"
    );

    let steps = memory.clean_up_now(|channel| channel == "old2");
    assert_eq!(
        steps,
        Stripes::<Streams>::COUNT,
        "it has nothing left to do"
    );
}

/// Before the first publication, a position is soon forgotten. Until then it counts too.
#[test]
fn channels_that_clients_invent_have_the_same_limit() {
    const LIMIT: usize = 10 * Stripes::<Streams>::COUNT;
    let memory = Memory::new(NonZeroUsize::new(LIMIT).unwrap());
    let namespace = namespace();
    for number in 0..10 * LIMIT {
        let channel = format!("invented{number}");
        memory.recover(&channel, &namespace, None, usize::MAX);
        memory.keep_position(&channel, &namespace);
    }
    memory.clean_up_now(never);
    assert!(memory.size().0 <= LIMIT, "{}", memory.size().0);
}

/// After a visit that finds subscribers, the next one is minutes away.
#[test]
fn a_channel_counts_as_idle_again_when_its_subscribers_have_left() {
    const LIMIT: usize = 10 * Stripes::<Streams>::COUNT;
    let memory = Memory::new(NonZeroUsize::new(LIMIT).unwrap());
    let namespace = namespace();
    let channels = || (0..10 * LIMIT).map(|number| number.to_string());
    for channel in channels() {
        memory.recover(&channel, &namespace, None, usize::MAX);
    }
    memory.clean_up_now(|_| true);
    assert_eq!(memory.size().0, 10 * LIMIT);
    for channel in channels() {
        memory.keep_position(&channel, &namespace);
        memory.rest(&channel);
    }
    memory.clean_up_now(never);
    assert!(memory.size().0 <= LIMIT, "{}", memory.size().0);
}

#[test]
fn a_result_has_a_limited_size() {
    let memory = memory();
    let start = memory.position().1;
    memory.publish_many(4);
    let read = |max_bytes, reverse| {
        let request = HistoryRequest {
            channel: CHANNEL.to_owned(),
            limit: -1,
            since: None,
            reverse,
        };
        let result = memory.history(&namespace(), &request, max_bytes).unwrap();
        assert_eq!(result.offset, 4);
        offsets(&result.publications)
    };
    let size = Publication {
        offset: 1,
        ..publication("1")
    }
    .size();
    assert_eq!(read(4 * size, false), [1, 2, 3, 4]);
    assert_eq!(read(3 * size, false), [1, 2, 3]);
    assert_eq!(read(3 * size, true), [4, 3, 2]);
    assert_eq!(read(1, false), [1]);

    let since = StreamPosition {
        offset: 1,
        epoch: start,
    };
    for (max_bytes, count) in [(3 * size, Some(3)), (3 * size - 1, None)] {
        let recovery = memory.recover(CHANNEL, &namespace(), Some(&since), max_bytes);
        assert_eq!(recovery.position.offset, 4);
        let recovered = recovery.is_complete.then_some(recovery.publications.len());
        assert_eq!(recovered, count);
    }
}

#[test]
fn a_position_that_nobody_has_is_not_created_for_leaving() {
    let memory = memory();
    memory.keep_position(CHANNEL, &namespace());
    memory.remove_history(CHANNEL);
    assert_eq!(memory.size(), (0, 0));
}

#[test]
fn cleans_up_a_large_history_in_small_steps() {
    let mut memory = memory();
    let mut namespace = namespace();
    namespace.history_size = 10_000;
    for _ in 0..10_000 {
        let options = PublishOptions::default();
        memory.publish(
            CHANNEL,
            Some(&namespace),
            publication("1"),
            &options,
            |_, _| {},
        );
    }
    let idle_steps = memory.clean_up_now(never);
    assert_eq!(memory.size(), (1, 10_000));
    memory.advance(2 * HOUR);
    let steps = memory.clean_up_now(never) - idle_steps;
    assert_eq!(memory.size(), (1, 0));
    assert!(steps >= 10_000 / 256, "{steps}");
}

#[test]
fn cleans_up_many_channels() {
    let mut memory = memory();
    let namespace = namespace();
    let publish = |memory: &Memory, channels: std::ops::Range<u32>| {
        for channel in channels {
            let options = with_key("a");
            let channel = channel.to_string();
            memory.publish(
                &channel,
                Some(&namespace),
                publication("1"),
                &options,
                |_, _| {},
            );
        }
    };
    publish(&memory, 0..20_000);
    memory.advance(6 * HOUR);
    publish(&memory, 20_000..20_100);
    memory.clean_up_now(never);
    assert_eq!(memory.size(), (20_100, 200));
    memory.advance(5 * HOUR);
    memory.clean_up_now(never);
    assert_eq!(memory.size(), (100, 0));
    memory.advance(6 * HOUR);
    memory.clean_up_now(never);
    assert_eq!(memory.size(), (0, 0));
}

fn client(user: &str, client: &str, info: &'static str) -> ClientInfo {
    ClientInfo {
        user: user.to_owned(),
        client: client.to_owned(),
        conn_info: info.into(),
        chan_info: Bytes::new(),
    }
}

fn stats(memory: &Memory) -> (u32, u32) {
    let stats = memory.presence_stats(CHANNEL);
    (stats.num_clients, stats.num_users)
}

#[test]
fn presence_counts_clients_and_users() {
    let memory = memory();
    let clients = [
        client("ann", "a1", "1"),
        client("ann", "a2", "2"),
        client("bob", "b1", ""),
        client("", "c1", ""),
        client("", "c2", ""),
    ];
    for client in &clients {
        memory.enter(CHANNEL, client);
    }
    memory.enter("other", &clients[0]);
    let all = clients
        .clone()
        .map(|client| (client.client.clone(), client));
    assert_eq!(memory.presence(CHANNEL).presence, all.into());
    assert_eq!(stats(&memory), (5, 3));

    memory.exit(CHANNEL, "a1");
    assert_eq!(stats(&memory), (4, 3));
    memory.exit(CHANNEL, "a2");
    assert_eq!(stats(&memory), (3, 2));
    memory.exit(CHANNEL, "a2");
    memory.exit("unknown", "a2");
    assert_eq!(stats(&memory), (3, 2));
    assert_eq!(memory.presence("other").presence.len(), 1);
}

#[test]
fn entering_again_replaces_the_client() {
    let memory = memory();
    memory.enter(CHANNEL, &client("ann", "a1", "1"));
    memory.enter(CHANNEL, &client("ann", "a1", "2"));
    assert_eq!(stats(&memory), (1, 1));
    let presence = memory.presence(CHANNEL).presence;
    assert_eq!(presence["a1"], client("ann", "a1", "2"));
    memory.enter(CHANNEL, &client("bob", "a1", ""));
    assert_eq!(stats(&memory), (1, 1));
}

#[test]
fn an_empty_channel_takes_no_memory_for_presence() {
    let memory = memory();
    memory.enter(CHANNEL, &client("ann", "a1", ""));
    memory.exit(CHANNEL, "a1");
    assert_eq!(stats(&memory), (0, 0));
    assert!(memory.presence(CHANNEL).presence.is_empty());
    let channels = (0..Stripes::<()>::COUNT).map(|index| memory.presence.at(index).len());
    assert_eq!(channels.sum::<usize>(), 0);
}
