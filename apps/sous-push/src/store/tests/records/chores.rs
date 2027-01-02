use super::*;
use crate::{
    model::{EventBatchId, millis},
    store::{Chore, nodes::GRACE},
    testing::{APP, message, user},
};

const HOUR: Millis = 3_600_000;
const DAY: Millis = 24 * HOUR;

impl Setup {
    /// Runs a whole pass, and returns the rows that each step deleted.
    async fn prune(&self, before: Millis) -> Vec<u64> {
        let mut steps = Vec::new();
        let mut next = Some(Default::default());
        while let Some(place) = next {
            let step = self.store.prune(before, place).await.unwrap();
            next = step.next;
            if step.rows > 0 {
                steps.push(step.rows);
            }
        }
        steps
    }
}

#[tokio::test]
async fn one_node_at_a_time_does_a_chore() {
    let setup = Setup::new().await;
    let other = setup.database.open().await;
    let first = &setup.store;
    let guard = first.take_chore(Chore::Prune).await.unwrap().unwrap();
    assert!(other.take_chore(Chore::Prune).await.unwrap().is_none());
    // After a step that failed, the node goes on.
    assert!(first.take_chore(Chore::Prune).await.unwrap().is_some());

    let next_at = now() + HOUR;
    first.end_chore(guard, next_at).await.unwrap();
    for store in [first, &other] {
        assert!(store.take_chore(Chore::Prune).await.unwrap().is_none());
    }
    // Only a request makes this one due.
    assert!(first.take_chore(Chore::Erase).await.unwrap().is_none());
}

#[tokio::test]
async fn a_chore_moves_on_when_its_node_is_gone() {
    let mut setup = Setup::new().await;
    let mut held = Vec::new();
    for _ in 0..2 {
        held.push(setup.database.open().await);
    }
    let mut guard = held[0].take_chore(Chore::Prune).await.unwrap().unwrap();
    guard.cursor = Some("here".into());
    assert!(held[0].save_chore(&guard).await.unwrap());

    // The lease of the first one ended long ago.
    let end = "UPDATE nodes SET lease_until = $1 WHERE id = $2";
    let end = sqlx::query(end).bind(now() - millis(GRACE) - 1);
    let end = end.bind(held[0].lease().node());
    end.execute(&mut setup.connection).await.unwrap();
    let taken = held[1].take_chore(Chore::Prune).await.unwrap().unwrap();
    assert_eq!(taken.cursor.as_deref(), Some("here"));

    // It cannot store anything about the chore any more.
    guard.cursor = None;
    assert!(!held[0].save_chore(&guard).await.unwrap());
    held[0].end_chore(guard, now()).await.unwrap();
    assert!(
        setup
            .store
            .take_chore(Chore::Prune)
            .await
            .unwrap()
            .is_none()
    );

    // The row of the second one is already deleted.
    held[1].leave().await.unwrap();
    let taken = setup.store.take_chore(Chore::Prune).await.unwrap().unwrap();
    assert_eq!(taken.cursor.as_deref(), Some("here"));
}

#[tokio::test]
async fn records_go_when_their_message_finished_long_ago() {
    let mut setup = Setup::new().await;
    let before = now() - 30 * DAY;
    let created_at = |at| Message {
        id: MessageId::first_at(at).nth(1),
        ..message([user("ann")])
    };
    let old = created_at(before - DAY);
    let deliveries = [accepted("ann", "a"), accepted("ann", "b")];
    setup.finished(&old, &deliveries, before - 1).await;
    // This one waited for its time, or finished just now.
    let late = created_at(before - DAY + 1);
    let deliveries = [accepted("ann", "a")];
    setup.finished(&late, &deliveries, before).await;
    let open = created_at(before - DAY + 2);
    setup.open_message(&open, None, None).await;
    setup.waiting(open.id, "ann", "a", None).await;
    setup.delivery(open.id, &accepted("ann", "b")).await;
    let new = created_at(before + 1);
    setup.finished(&new, &deliveries, before + 2).await;

    assert_eq!(setup.prune(before).await, [3]);
    let app = APP.into();
    let has = async |setup: &Setup, id| setup.store.why(&app, id, "ann").await.unwrap().is_some();
    assert!(!has(&setup, old.id).await);
    for id in [late.id, open.id, new.id] {
        assert!(has(&setup, id).await);
    }
    assert_eq!(setup.number("SELECT count(*) FROM deliveries").await, 3);
    assert_eq!(setup.prune(before + 1).await, [2]);
}

/// A step holds the only writer of SQLite, so each has a limited number of rows.
#[tokio::test]
async fn many_records_go_in_small_steps() {
    let mut setup = Setup::new().await;
    let at = now() - 40 * DAY;
    for insert in [
        "INSERT INTO messages SELECT id, 'shop', NULL, 1, 1, NULL, 1, 1, 0, 0, $2, NULL FROM n",
        "INSERT INTO deliveries (message_id, user_id, device_id, status, tries, finished_at) \
         SELECT id, 'ann', 'a', 1, 1, $2 FROM n",
        "INSERT INTO deliveries (message_id, user_id, device_id, status, tries, finished_at) \
         SELECT (SELECT id FROM n WHERE i = 700), 'u' || i, 'a', 1, 1, $2 FROM n",
    ] {
        setup.insert_many(1200, at, insert).await;
    }
    let before = now() - 30 * DAY;
    // The second page has 1,700 deliveries, of which 1,000 go first.
    assert_eq!(setup.prune(before).await, [1000, 1000, 1200, 400]);
    for table in [
        "SELECT count(*) FROM messages",
        "SELECT count(*) FROM deliveries",
    ] {
        assert_eq!(setup.number(table).await, 0);
    }

    let devices = "INSERT INTO devices (app, user_id, device_id, platform, provider, created_at, \
                   registered_at, changed_at, removed_at) \
                   SELECT 'shop', 'u' || i, 'a', 1, 1, 1, 1, 1, $2 + i FROM n";
    setup.insert_many(1200, before - 1000, devices).await;
    let keys = "INSERT INTO idempotency_keys SELECT id, id, id, 1 FROM n";
    for at in [now() - DAY - HOUR, now() - DAY + HOUR] {
        setup.insert_many(1200, at, keys).await;
    }
    // Devices that were removed before the time: 999, and all old keys.
    let steps = setup.prune(before).await;
    assert_eq!(steps, [&[200; 4][..], &[199], &[200; 6]].concat());
    assert_eq!(setup.number("SELECT count(*) FROM devices").await, 201);
    let count = "SELECT count(*) FROM idempotency_keys";
    assert_eq!(setup.number(count).await, 1200);
}

#[tokio::test]
async fn devices_and_keys_of_the_same_time_go_together() {
    let mut setup = Setup::new().await;
    let before = now() - 30 * DAY;
    let devices = "INSERT INTO devices (app, user_id, device_id, platform, provider, created_at, \
                   registered_at, changed_at, removed_at) \
                   SELECT 'shop', 'u' || i, 'a', 1, 1, 1, 1, 1, $2 FROM n";
    setup.insert_many(1200, before - 1, devices).await;
    setup
        .execute("UPDATE devices SET removed_at = NULL WHERE user_id = 'u7'")
        .await;
    assert_eq!(setup.prune(before).await, [1199]);
    assert_eq!(setup.number("SELECT count(*) FROM devices").await, 1);
}

#[tokio::test]
async fn event_batches_go_when_nobody_wants_them_any_more() {
    let mut setup = Setup::new().await;
    let before = now() - DAY;
    let batches = [
        // Age in days, due offset in days (None = failed), leased, goes.
        (5, None, false, true),
        (5, Some(-5), false, true),
        (5, Some(1), false, false),
        (5, Some(-5), true, false),
        (2, None, false, true),
        (2, Some(-2), false, false),
        (0, None, false, false),
    ];
    let mut expected = Vec::new();
    for (i, (days, due_offset, is_leased, goes)) in batches.into_iter().enumerate() {
        let mut id = EventBatchId::first_at(now() - days * DAY - HOUR).0;
        id[15] = i as u8;
        let insert = "INSERT INTO event_batches (id, webhook, lane, lease, due_at, event_count, body) \
                      VALUES ($1, 'main', 1, $2, $3, $4, '{}')";
        let insert = sqlx::query(insert).bind(id.to_vec());
        let insert = insert.bind(is_leased.then_some(1_i64));
        let due_at = due_offset.map(|offset| now() + offset * DAY - HOUR);
        let insert = insert.bind(due_at).bind(i as i64);
        insert.execute(&mut setup.connection).await.unwrap();
        if !goes {
            expected.push(i as i64);
        }
    }
    assert_eq!(setup.prune(before).await, [3]);
    let query = "SELECT event_count FROM event_batches ORDER BY event_count";
    let rows = setup.connection.fetch_all(query).await.unwrap();
    let left: Vec<i64> = rows.iter().map(|row| row.get(0)).collect();
    assert_eq!(left, expected);
}

#[tokio::test]
async fn users_keep_only_their_preferences() {
    let mut setup = Setup::new().await;
    let users = "INSERT INTO users (app, user_id, preferences, online, status_at, online_until, clears, \
                 old_at) SELECT 'shop', 'u' || i, CASE WHEN i % 2 = 0 THEN '{}' END, 1, 1, 1, '[]', $2 \
                 FROM n";
    setup.insert_many(500, now() - HOUR, users).await;
    let new = "INSERT INTO users (app, user_id, online, status_at, online_until, old_at) \
               SELECT 'blog', 'u' || i, 1, 1, 1, $2 FROM n";
    setup.insert_many(3, now() + HOUR, new).await;
    // Rows of the same time go together: 250 are deleted, and 250 are changed.
    assert_eq!(setup.prune(now() - 30 * DAY).await, [500]);
    let count = "SELECT count(*) FROM users";
    assert_eq!(setup.number(count).await, 253);
    let left = "SELECT count(*) FROM users WHERE app = 'shop' AND preferences IS NOT NULL \
                AND online IS NULL AND status_at IS NULL AND online_until IS NULL \
                AND clears IS NULL AND old_at IS NULL";
    assert_eq!(setup.number(left).await, 250);
}
