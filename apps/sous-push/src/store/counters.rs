//! User frequency-limit and grouping counters (Phase 3E).
//!
//! One table (`user_counters`) and one batched upsert statement (`COUNT_USERS`) serve both
//! frequency limits (`limit:<name>`) and grouping windows (`group:<name>`). Previews call
//! [`Store::read_counters`] (`READ_COUNTERS`) and evaluate [`Counter::after`] in Rust so a preview
//! never mutates stored counters.

use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap},
};

use serde::Deserialize;
use sqlx::Row;

use super::{Queue, Store, StoreError, row, rows::Rows, sql::Sql};
use crate::model::{AppName, Hex, Lane, Millis};

/// One counter row in `user_counters`, shared by frequency limits (`limit:<name>`) and grouping
/// windows (`group:<name>`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Counter {
    pub window_start: Millis,
    pub count: u32,
    /// Message or campaign ID that counted last, so a repeat after a crash counts once.
    pub last_source: Option<[u8; 16]>,
}

/// One update (or group-window roll when `add == 0`) of a user counter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CounterAsk {
    pub app: AppName,
    pub user: Box<str>,
    /// Counter key: `"limit:<name>"` or `"group:<name>"`.
    pub name: Box<str>,
    /// Length of the rolling window in milliseconds.
    pub period_ms: Millis,
    /// How many to add (`0` rolls an expired grouping window without changing `count`).
    pub add: u32,
    /// Message or campaign ID so repeats do not count twice.
    pub source: Option<[u8; 16]>,
}

impl Counter {
    /// Applies the counter window rule in pure Rust: starts a fresh window when the previous one
    /// has expired, ignores a repeat of the same `source`, and otherwise adds `add` to `count`.
    /// Preview uses this on read-only rows, and tests verify exact parity with `COUNT_USERS`.
    pub fn after(
        current: Option<Self>,
        period_ms: Millis,
        add: u32,
        source: Option<[u8; 16]>,
        now: Millis,
    ) -> Self {
        match current {
            Some(counter) if now - counter.window_start < period_ms => {
                if source.is_some() && counter.last_source == source {
                    return counter;
                }
                Self {
                    window_start: counter.window_start,
                    count: counter.count.saturating_add(add),
                    last_source: if add > 0 { source } else { counter.last_source },
                }
            }
            _ => Self {
                window_start: now,
                count: add,
                last_source: if add > 0 { source } else { None },
            },
        }
    }

    /// Rolls a grouping counter when a waiting grouped message wakes up: advances `window_start`
    /// to `now` if the previous window has ended while preserving `count` so consecutive active
    /// windows continue accumulating. Idempotent on retries within the rolled window.
    pub fn roll(
        current: Option<Self>,
        period_ms: Millis,
        source: Option<[u8; 16]>,
        now: Millis,
    ) -> Self {
        match current {
            Some(counter) => Self {
                window_start: if now - counter.window_start >= period_ms {
                    now
                } else {
                    counter.window_start
                },
                count: counter.count,
                last_source: source.or(counter.last_source),
            },
            None => Self {
                window_start: now,
                count: 0,
                last_source: source,
            },
        }
    }
}

/// Counters keyed by `(app, user, counter_name)`.
pub type LoadedCounters = HashMap<(AppName, Box<str>, Box<str>), Counter>;

/// Read-only batch lookup for previews (never mutates `user_counters`).
/// `$1`: `[[app, user_id, name], ...]`. Returns one JSON text:
/// `[[position in $1, window_start, count, last_source_hex], ...]`.
pub(super) const READ_COUNTERS: Sql = Sql {
    sqlite: "
        SELECT json_group_array(json_array(r.key, c.window_start, c.count, lower(hex(c.last_source))))
        FROM jsonb_each($1) r
        CROSS JOIN user_counters c
            ON c.app = r.value->>0 AND c.user_id = r.value->>1 AND c.name = r.value->>2",
    postgres: "
        SELECT json_agg(json_build_array(r.i - 1, c.window_start, c.count,
            encode(c.last_source, 'hex')))::text
        FROM jsonb_array_elements($1::jsonb) WITH ORDINALITY r(v, i)
        JOIN user_counters c
            ON c.app = ANY(ARRAY[r.v->>0]) AND c.user_id = r.v->>1 AND c.name = r.v->>2",
};

/// Batched upsert for one window length `period_ms`. Caller groups by `(app, user_id, name)` and
/// sorts in primary-key order first so one statement never touches the same row twice and
/// concurrent PostgreSQL nodes cannot deadlock.
///
/// `$1`: `[[app, user_id, name, delta, source_hex_or_null], ...]`, `$2`: `now`, `$3`: `period_ms`.
/// When `delta == 0` (waking grouped message), advances `window_start` if expired without
/// incrementing `count`. When `delta > 0`, applies the exact [`Counter::after`] window rule.
pub(super) const COUNT_USERS: Sql = Sql {
    sqlite: "
        INSERT INTO user_counters (app, user_id, name, window_start, count, last_source)
        SELECT value->>0, value->>1, value->>2, $2, value->>3, unhex(value->>4)
        FROM jsonb_each($1) WHERE true
        ON CONFLICT (app, user_id, name) DO UPDATE SET
            window_start = CASE
                WHEN $2 - user_counters.window_start >= $3 THEN $2
                ELSE user_counters.window_start
            END,
            count = CASE
                WHEN excluded.count = 0 THEN user_counters.count
                WHEN $2 - user_counters.window_start >= $3 THEN excluded.count
                WHEN excluded.last_source IS NOT NULL
                    AND user_counters.last_source = excluded.last_source THEN user_counters.count
                ELSE user_counters.count + excluded.count
            END,
            last_source = CASE
                WHEN excluded.count = 0 THEN COALESCE(excluded.last_source, user_counters.last_source)
                WHEN $2 - user_counters.window_start >= $3 THEN excluded.last_source
                WHEN excluded.last_source IS NOT NULL
                    AND user_counters.last_source = excluded.last_source THEN user_counters.last_source
                ELSE excluded.last_source
            END
        RETURNING app, user_id, name, window_start, count, lower(hex(last_source))",
    postgres: "
        INSERT INTO user_counters (app, user_id, name, window_start, count, last_source)
        SELECT v->>0, v->>1, v->>2, $2::bigint, (v->>3)::int, decode(v->>4, 'hex')
        FROM jsonb_array_elements($1::jsonb) t(v)
        ON CONFLICT (app, user_id, name) DO UPDATE SET
            window_start = CASE
                WHEN $2::bigint - user_counters.window_start >= $3::bigint THEN $2::bigint
                ELSE user_counters.window_start
            END,
            count = CASE
                WHEN excluded.count = 0 THEN user_counters.count
                WHEN $2::bigint - user_counters.window_start >= $3::bigint THEN excluded.count
                WHEN excluded.last_source IS NOT NULL
                    AND user_counters.last_source = excluded.last_source THEN user_counters.count
                ELSE user_counters.count + excluded.count
            END,
            last_source = CASE
                WHEN excluded.count = 0 THEN COALESCE(excluded.last_source, user_counters.last_source)
                WHEN $2::bigint - user_counters.window_start >= $3::bigint THEN excluded.last_source
                WHEN excluded.last_source IS NOT NULL
                    AND user_counters.last_source = excluded.last_source THEN user_counters.last_source
                ELSE excluded.last_source
            END
        RETURNING app, user_id, name, window_start, count, encode(last_source, 'hex')",
};

#[cfg(test)]
pub(super) const PLANS: &[(super::sql::PlanKind, Sql)] = &[
    (super::sql::PlanKind::Batch, READ_COUNTERS),
    (super::sql::PlanKind::Batch, COUNT_USERS),
];

#[derive(Deserialize)]
struct ReadCounterRow<'a> {
    position: usize,
    window_start: Millis,
    count: u32,
    #[serde(borrow)]
    last_source: Option<Cow<'a, str>>,
}

fn parse_source(digits: Option<&str>) -> Option<[u8; 16]> {
    let digits = digits.filter(|text| !text.is_empty())?;
    let mut bytes = [0_u8; 16];
    hex::decode_to_slice(digits, &mut bytes).ok()?;
    Some(bytes)
}

/// Aggregated update for one `(app, user, name)` key within a single `period_ms` group.
struct GroupedAsk {
    delta: u32,
    last_source: Option<[u8; 16]>,
    seen_sources: Vec<[u8; 16]>,
}

type CounterKey = (AppName, Box<str>, Box<str>);

impl Store {
    /// Reads counters without modifying `user_counters` (used by preview).
    pub async fn read_counters(
        &self,
        lane: Lane,
        keys: &[(&AppName, &str, &str)],
    ) -> Result<LoadedCounters, StoreError> {
        if keys.is_empty() {
            return Ok(HashMap::new());
        }
        let rows = Rows::of(keys.iter().map(|(app, user, name)| (&***app, *user, *name)));
        let query = sqlx::query(self.text(READ_COUNTERS)).bind(rows.text());
        let answer = self
            .read_batch(lane, "counters", keys.len(), async |connection| {
                query.fetch_one(connection).await
            })
            .await?;
        let loaded = row::list::<ReadCounterRow<'_>>(&answer, 0)
            .map_err(|error| self.engine.failure(error))?;
        let mut map = HashMap::with_capacity(loaded.len());
        for item in loaded {
            if let Some(&(app, user, name)) = keys.get(item.position) {
                map.insert(
                    (app.clone(), Box::from(user), Box::from(name)),
                    Counter {
                        window_start: item.window_start,
                        count: item.count,
                        last_source: parse_source(item.last_source.as_deref()),
                    },
                );
            }
        }
        Ok(map)
    }

    /// Updates user counters for a batch of recipients in a single transaction, grouping by
    /// `(period_ms, app, user, name)` and deduplicating identical `source`s so one statement never
    /// touches the same row twice and a multi-device user in a message/campaign counts once.
    pub async fn count_users(
        &self,
        lane: Lane,
        asks: &[CounterAsk],
        now: Millis,
    ) -> Result<LoadedCounters, StoreError> {
        if asks.is_empty() {
            return Ok(HashMap::new());
        }
        // Group by `period_ms`, and inside each period by sorted `(app, user, name)` so each key
        // is updated at most once and concurrent PostgreSQL writers lock in primary-key order.
        let mut by_period: BTreeMap<Millis, BTreeMap<CounterKey, GroupedAsk>> = BTreeMap::new();
        for ask in asks {
            let group = by_period.entry(ask.period_ms).or_default();
            let key = (ask.app.clone(), ask.user.clone(), ask.name.clone());
            let entry = group.entry(key).or_insert_with(|| GroupedAsk {
                delta: 0,
                last_source: None,
                seen_sources: Vec::new(),
            });
            if ask.add > 0 {
                if let Some(source) = ask.source {
                    if entry.seen_sources.contains(&source) {
                        continue;
                    }
                    entry.seen_sources.push(source);
                }
                entry.delta = entry.delta.saturating_add(ask.add);
                entry.last_source = ask.source;
            } else if entry.delta == 0 {
                entry.last_source = ask.source.or(entry.last_source);
            }
        }

        let batches: Vec<(Millis, String)> = by_period
            .into_iter()
            .map(|(period_ms, keys)| {
                let mut rows = Rows::default();
                for ((app, user, name), grouped) in keys {
                    rows.push(&(
                        &*app,
                        &*user,
                        &*name,
                        grouped.delta,
                        grouped.last_source.map(|src| Hex::of(&src)),
                    ));
                }
                (period_ms, rows.text().to_owned())
            })
            .collect();

        let engine = self.engine;
        let queue = Queue::of_take(lane);
        self.writer
            .run(queue, (batches, now), move |(batches, now), connection| {
                Box::pin(async move {
                    let mut out = HashMap::new();
                    for (period_ms, payload) in batches {
                        let rows = sqlx::query(COUNT_USERS.text(engine))
                            .bind(payload)
                            .bind(*now)
                            .bind(*period_ms)
                            .fetch_all(&mut *connection)
                            .await?;
                        for item in &rows {
                            let app = AppName::from(&*row::text(item, 0)?);
                            let user = row::text(item, 1)?;
                            let name = row::text(item, 2)?;
                            let window_start: Millis = item.try_get(3)?;
                            let count: u32 = row::number(item, 4)?;
                            let source_hex = row::optional_text(item, 5)?;
                            out.insert(
                                (app, user, name),
                                Counter {
                                    window_start,
                                    count,
                                    last_source: parse_source(source_hex.as_deref()),
                                },
                            );
                        }
                    }
                    Ok(out)
                })
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{store::testing::TestDatabase, testing::APP};

    const HOUR: Millis = 3_600_000;
    const NOW: Millis = 1_798_538_400_000;

    fn ask(
        user: &str,
        name: &str,
        period_ms: Millis,
        add: u32,
        source: Option<[u8; 16]>,
    ) -> CounterAsk {
        CounterAsk {
            app: AppName::from(APP),
            user: user.into(),
            name: name.into(),
            period_ms,
            add,
            source,
        }
    }

    #[test]
    fn counter_starts_new_window_when_absent_or_expired() {
        let first = Counter::after(None, HOUR, 1, Some([1; 16]), NOW);
        assert_eq!(
            first,
            Counter {
                window_start: NOW,
                count: 1,
                last_source: Some([1; 16]),
            }
        );

        let expired = Counter::after(Some(first), HOUR, 1, Some([2; 16]), NOW + HOUR);
        assert_eq!(
            expired,
            Counter {
                window_start: NOW + HOUR,
                count: 1,
                last_source: Some([2; 16]),
            }
        );
    }

    #[test]
    fn counter_increments_within_window_and_deduplicates_source() {
        let first = Counter::after(None, HOUR, 1, Some([1; 16]), NOW);
        let repeated = Counter::after(Some(first), HOUR, 1, Some([1; 16]), NOW + 500);
        assert_eq!(repeated, first);

        let next = Counter::after(Some(first), HOUR, 2, Some([2; 16]), NOW + HOUR - 1);
        assert_eq!(
            next,
            Counter {
                window_start: NOW,
                count: 3,
                last_source: Some([2; 16]),
            }
        );

        // Preview (add = 0) does not overwrite last_source or count.
        let preview = Counter::after(Some(next), HOUR, 0, Some([3; 16]), NOW + HOUR - 1);
        assert_eq!(preview, next);
    }

    #[tokio::test]
    async fn sql_count_users_matches_counter_after_across_window_transitions_and_repeats() {
        let database = TestDatabase::new();
        let store = database.open().await;
        let app = AppName::from(APP);
        let key = (app.clone(), Box::from("ann"), Box::from("limit:news"));

        // Read-only lookup on empty table returns nothing and writes nothing.
        assert!(
            store
                .read_counters(Lane::Direct, &[(&app, "ann", "limit:news")])
                .await
                .unwrap()
                .is_empty()
        );

        let mut model: Option<Counter> = None;
        for (at, add, source) in [
            (NOW, 1, Some([1; 16])),              // fresh window
            (NOW + 500, 1, Some([1; 16])),        // crash repeat: counts once
            (NOW + 1_000, 1, Some([2; 16])),      // second message in window
            (NOW + HOUR - 1, 2, Some([3; 16])),   // right before window boundary
            (NOW + HOUR, 1, Some([4; 16])),       // exact boundary -> fresh window
            (NOW + HOUR + 100, 1, Some([4; 16])), // repeat in new window
            (NOW + HOUR + 200, 1, None),          // no source always increments
        ] {
            let expected = Counter::after(model, HOUR, add, source, at);
            let actual = store
                .count_users(
                    Lane::Direct,
                    &[ask("ann", "limit:news", HOUR, add, source)],
                    at,
                )
                .await
                .unwrap()[&key];
            assert_eq!(actual, expected, "at={at} add={add} source={source:?}");
            model = Some(expected);

            // read_counters sees the exact stored state without mutating it.
            let read = store
                .read_counters(Lane::Direct, &[(&app, "ann", "limit:news")])
                .await
                .unwrap()[&key];
            assert_eq!(read, expected);
        }
    }

    #[tokio::test]
    async fn counts_1000_distinct_messages_for_one_user_in_one_batch_and_deduplicates_campaign() {
        let database = TestDatabase::new();
        let store = database.open().await;
        let app = AppName::from(APP);

        // 1,000 distinct messages for one user in one batch.
        let asks: Vec<CounterAsk> = (0..1_000_u32)
            .map(|i| {
                let mut src = [0_u8; 16];
                src[12..].copy_from_slice(&i.to_be_bytes());
                ask("ann", "limit:all", HOUR, 1, Some(src))
            })
            .collect();
        let out = store.count_users(Lane::Direct, &asks, NOW).await.unwrap();
        let counter = out[&(app.clone(), Box::from("ann"), Box::from("limit:all"))];
        assert_eq!(counter.count, 1_000);
        assert_eq!(counter.window_start, NOW);

        // 3 devices of one user in the same campaign share one source -> counts ONCE.
        let campaign_src = Some([9; 16]);
        let campaign_asks = vec![
            ask("bob", "limit:all", HOUR, 1, campaign_src),
            ask("bob", "limit:all", HOUR, 1, campaign_src),
            ask("bob", "limit:all", HOUR, 1, campaign_src),
        ];
        let out = store
            .count_users(Lane::Campaign, &campaign_asks, NOW)
            .await
            .unwrap();
        assert_eq!(
            out[&(app, Box::from("bob"), Box::from("limit:all"))].count,
            1
        );
    }

    #[tokio::test]
    async fn two_nodes_and_grouping_window_roll_produce_exact_counts() {
        let database = TestDatabase::new();
        let node1 = database.open().await;
        let node2 = database.open().await;
        let app = AppName::from(APP);
        let key = (app.clone(), Box::from("ann"), Box::from("group:chat"));
        let window = 30_000;

        let c1 = node1
            .count_users(
                Lane::Direct,
                &[ask("ann", "group:chat", window, 1, Some([1; 16]))],
                NOW,
            )
            .await
            .unwrap()[&key];
        assert_eq!(c1.count, 1);

        let c2 = node2
            .count_users(
                Lane::Direct,
                &[ask("ann", "group:chat", window, 1, Some([2; 16]))],
                NOW + 5_000,
            )
            .await
            .unwrap()[&key];
        assert_eq!(c2.count, 2);
        assert_eq!(c2.window_start, NOW);

        // Rolling the window at window end preserves count = 2 and moves window_start.
        let rolled = node1
            .count_users(
                Lane::Direct,
                &[ask("ann", "group:chat", window, 0, Some([2; 16]))],
                NOW + window,
            )
            .await
            .unwrap()[&key];
        assert_eq!(rolled.count, 2);
        assert_eq!(rolled.window_start, NOW + window);

        // A message in the next active window continues the count to 3!
        let continued = node2
            .count_users(
                Lane::Direct,
                &[ask("ann", "group:chat", window, 1, Some([3; 16]))],
                NOW + window + 5_000,
            )
            .await
            .unwrap()[&key];
        assert_eq!(continued.count, 3);
        assert_eq!(continued.window_start, NOW + window);

        // After an idle window (no messages for 30s), count resets to 1.
        let reset = node1
            .count_users(
                Lane::Direct,
                &[ask("ann", "group:chat", window, 1, Some([4; 16]))],
                NOW + 2 * window + 10_000,
            )
            .await
            .unwrap()[&key];
        assert_eq!(reset.count, 1);
        assert_eq!(reset.window_start, NOW + 2 * window + 10_000);
    }
}
