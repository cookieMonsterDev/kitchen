use sqlx::AssertSqlSafe;

use super::*;
use crate::store::{
    MAX_ROWS, PageRequest, ROUND_INTERVAL, Records, UploadFilter,
    pruning::{PAGE, delete_events_of_detached, delete_requests_of_detached},
};

const DELIVERED: Records = Records::Events(EventStatus::Delivered);
const FAILED: Records = Records::Events(EventStatus::Failed);
const EXPIRED: Records = Records::Uploads(UploadStatus::Expired);
const REJECTED: Records = Records::Uploads(UploadStatus::Rejected);
const COMPLETED: Records = Records::Uploads(UploadStatus::Completed);

const ALL: [Records; 5] = [DELIVERED, FAILED, EXPIRED, REJECTED, COMPLETED];

const HOUR: Duration = Duration::from_hours(1);

/// Everything that the tests create is older than this time.
fn later() -> Timestamp {
    Timestamp::now() + HOUR
}

async fn change(store: &Store, query: &str) {
    let changed = store.reader.execute(AssertSqlSafe(query.to_owned())).await;
    assert!(changed.unwrap().rows_affected() > 0, "{query}");
}

async fn count(store: &Store, table: &str) -> i64 {
    let query = format!("SELECT COUNT(*) FROM {table}");
    let query = sqlx::query_scalar(AssertSqlSafe(query));
    query.fetch_one(&store.reader).await.unwrap()
}

async fn find(store: &Store, records: Records, cutoff: Timestamp) -> Vec<String> {
    let found = store.find_old("web", records, cutoff, "").await;
    let batches = found.unwrap().batches;
    batches.into_iter().flat_map(|batch| batch.ids).collect()
}

fn status_of(records: Records) -> Option<UploadStatus> {
    match records {
        Records::Uploads(status) => Some(status),
        Records::Events(_) => None,
    }
}

async fn prune(store: &Store, records: Records, ids: &[String]) -> u64 {
    let pruned = store.prune(records, later(), ids.to_vec());
    pruned.await.unwrap()
}

/// Deletes everything that ended before the time, and returns the number of events and uploads.
async fn prune_all(store: &Store, cutoff: Timestamp) -> u64 {
    let mut count = 0;
    for records in ALL {
        let ids = find(store, records, cutoff).await;
        if !ids.is_empty() {
            count += store.prune(records, cutoff, ids).await.unwrap();
        }
    }
    count
}

/// Tries to delete a record, whether or not it was found.
async fn is_pruned(store: &Store, records: Records, id: &str, cutoff: Timestamp) -> bool {
    let is_found = find(store, records, cutoff).await.iter().any(|it| it == id);
    if let Some(status) = status_of(records) {
        let detached = store.detach_upload(id, status, cutoff).await.unwrap();
        assert_eq!(is_found, detached, "both look at the same conditions");
    }
    let pruned = store.prune(records, cutoff, vec![id.to_owned()]);
    let is_pruned = pruned.await.unwrap() == 1;
    assert_eq!(is_found, is_pruned, "both look at the same conditions");
    is_pruned
}

async fn deliver_all(store: &Store) {
    while let Some(delivery) = take_delivery(store).await {
        assert!(store.record_delivered(&delivery.lease).await.unwrap());
    }
}

/// An upload with a job, a request to process it, and events, all of which have ended.
async fn completed(store: &Store, key: &str) -> String {
    let id = upload_with_jobs(store, key, &["web"]).await;
    let job = take_job(store).await;
    assert!(finish(store, &job, Ok(vec![output()])).await);
    let request = process_request(&id, &format!("process-{key}"), &["web"]);
    let started = store.process_upload(request).await.unwrap();
    assert_eq!(started, ProcessOutcome::Started);
    let job = take_job(store).await;
    assert!(finish(store, &job, Err(job_error())).await);
    deliver_all(store).await;
    id
}

async fn expired(store: &Store, key: &str) -> String {
    let id = create_expired(store, key).await;
    deliver_all(store).await;
    id
}

/// Its file was deleted, for the last time.
async fn rejected(store: &Store, key: &str) -> String {
    let upload = new_upload(key);
    create_rejected(store, &upload, true).await;
    let deletion = take_one(store, CheckReason::Signal).await;
    let deleted = store.record_file_deleted(&deletion.lease, None);
    assert!(deleted.await.unwrap());
    deliver_all(store).await;
    upload.id
}

async fn event_of(store: &Store, upload_id: &str) -> String {
    read(store, upload_id).await.1[0].id.clone()
}

#[tokio::test]
async fn deletes_old_uploads_with_all_that_belongs_to_them() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let ids = [
        (EXPIRED, expired(&store, "a.png").await),
        (REJECTED, rejected(&store, "b.png").await),
        (COMPLETED, completed(&store, "c.png").await),
    ];
    let other_id = completed(&store, "d.png").await;
    let (other_jobs, other_events) = jobs_and_events(&store, &other_id).await;
    for (records, id) in &ids {
        assert_eq!(prune(&store, *records, std::slice::from_ref(id)).await, 1);
        assert!(store.upload("web", id).await.unwrap().is_none());
    }
    assert_eq!(count(&store, "uploads").await, 1);
    assert_eq!(count(&store, "process_requests").await, 1);
    assert_eq!(count(&store, "jobs").await, other_jobs.len() as i64);
    assert_eq!(count(&store, "events").await, other_events.len() as i64);
}

#[tokio::test]
async fn deletes_old_events_but_not_their_upload() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let upload_id = completed(&store, "a.png").await;
    let (_, events) = read(&store, &upload_id).await;
    let failed_id = &events[0].id;
    let fail = format!("UPDATE events SET status = 'failed' WHERE id = '{failed_id}'");
    change(&store, &fail).await;
    assert_eq!(
        find(&store, FAILED, later()).await,
        std::slice::from_ref(failed_id)
    );
    assert!(is_pruned(&store, FAILED, failed_id, later()).await);
    let delivered = find(&store, DELIVERED, later()).await;
    assert_eq!(delivered.len(), events.len() - 1);
    let deleted = prune(&store, DELIVERED, &delivered).await;
    assert_eq!(deleted, delivered.len() as u64);
    let (jobs, events) = jobs_and_events(&store, &upload_id).await;
    assert_eq!((jobs.len(), events.len()), (1, 0));
}

/// Each case alone keeps a record that could otherwise go.
#[tokio::test]
async fn never_deletes_what_is_not_over() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let upload = |change: &str| format!("UPDATE uploads SET {change} WHERE id = $1");
    let job = |change: &str| format!("UPDATE jobs SET {change} WHERE upload_id = $1");
    let event = |change: &str| format!("UPDATE events SET {change} WHERE upload_id = $1");
    let deletion = "INSERT INTO deletions (id, bucket, due_at, tries, is_reported) \
        VALUES ($1, 'photos', 1, 0, 1)";
    let of_uploads = [
        ("it waits for its file", upload("status = 'pending'")),
        ("it has a newer status", upload("status = 'archived'")),
        ("it is due", upload("due_at = 1")),
        ("it has a lease", upload("lease_token = 'x'")),
        ("its file is to be deleted", upload("deletes_file = 1")),
        ("its file was kept", upload("is_file_kept = 1")),
        ("it has not ended", upload("finished_at = NULL")),
        ("its files are being deleted", deletion.to_owned()),
        ("a job waits", job("status = 'pending'")),
        ("a job has a newer status", job("status = 'paused'")),
        ("a job is due", job("due_at = 1")),
        ("a job has a lease", job("lease_token = 'x'")),
        ("an event waits", event("status = 'pending'")),
        ("an event has a newer status", event("status = 'paused'")),
        ("an event is due", event("due_at = 1")),
        ("an event has a lease", event("lease_token = 'x'")),
    ];
    let mut cases = Vec::new();
    for (number, (reason, query)) in of_uploads.into_iter().enumerate() {
        let id = completed(&store, &format!("{number}.png")).await;
        cases.push((reason, query, COMPLETED, id.clone(), id));
    }
    let of_events = [
        ("the event waits", "status = 'pending'"),
        ("the event has a newer status", "status = 'paused'"),
        ("the event is due", "due_at = 1"),
        ("the event has a lease", "lease_token = 'x'"),
    ];
    for (number, (reason, query)) in of_events.into_iter().enumerate() {
        let upload_id = completed(&store, &format!("event-{number}.png")).await;
        let id = event_of(&store, &upload_id).await;
        cases.push((reason, event(query), DELIVERED, upload_id, id));
    }
    for (reason, query, records, upload_id, id) in cases {
        assert!(find(&store, records, later()).await.contains(&id));
        let changed = sqlx::query(AssertSqlSafe(query)).bind(&upload_id);
        changed.execute(&store.reader).await.unwrap();
        let is_pruned = is_pruned(&store, records, &id, later()).await;
        assert!(!is_pruned, "{reason}");
    }
}

/// The same with what really happens to uploads.
#[tokio::test]
async fn keeps_uploads_until_the_last_work_on_them_has_ended() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let is_pruned = async |records, id: &str| is_pruned(&store, records, id, later()).await;

    let expired_id = expired(&store, "a.png").await;
    store.request_check("web", &expired_id).await.unwrap();
    assert!(!is_pruned(EXPIRED, &expired_id).await, "its file is wanted");
    let check = take_one(&store, CheckReason::Signal).await;
    assert!(!is_pruned(EXPIRED, &expired_id).await, "a check is running");
    let event = event(EventType::UploadExpired);
    assert!(store.expire_upload(&check.lease, event).await.unwrap());
    deliver_all(&store).await;
    assert!(is_pruned(EXPIRED, &expired_id).await);

    let rejected = new_upload("b.png");
    create_rejected(&store, &rejected, true).await;
    deliver_all(&store).await;
    assert!(!is_pruned(REJECTED, &rejected.id).await, "it has a file");
    let first = take_one(&store, CheckReason::Signal).await;
    let next = Some(Timestamp::now());
    let deleted = store.record_file_deleted(&first.lease, next);
    assert!(deleted.await.unwrap());
    assert!(
        !is_pruned(REJECTED, &rejected.id).await,
        "a client may have stored the file again"
    );
    let second = take_one(&store, CheckReason::Schedule).await;
    let deleted = store.record_file_deleted(&second.lease, None);
    assert!(deleted.await.unwrap());
    assert!(is_pruned(REJECTED, &rejected.id).await);

    let kept = new_upload("c.png");
    create_rejected(&store, &kept, false).await;
    deliver_all(&store).await;
    assert!(!is_pruned(REJECTED, &kept.id).await, "the bucket kept it");
    delete(&store, &kept.id).await;
    assert!(!is_pruned(REJECTED, &kept.id).await);
    let deletion = take_one(&store, CheckReason::Signal).await;
    let deleted = store.record_file_deleted(&deletion.lease, None);
    assert!(deleted.await.unwrap());
    assert!(is_pruned(REJECTED, &kept.id).await);

    let completed_id = completed(&store, "d.png").await;
    delete(&store, &completed_id).await;
    let deletion = take_deletion(&store).await.unwrap();
    let ended = store.end_deletion(&deletion.lease, None, Some(Timestamp::now()), LEASE);
    assert_eq!(ended.await.unwrap(), DeletionEnd::Recorded);
    assert!(!is_pruned(COMPLETED, &completed_id).await);
    let last = take_deletion(&store).await.unwrap();
    let ended = store.end_deletion(&last.lease, None, None, LEASE).await;
    assert_eq!(ended.unwrap(), DeletionEnd::Recorded);
    assert!(is_pruned(COMPLETED, &completed_id).await);
}

/// A record goes when the last thing that happened to it is older than the period, not when it is
/// just as old.
#[tokio::test]
async fn counts_a_period_from_the_last_thing_that_happened() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let cutoff = Timestamp::from_millisecond(later().as_millisecond()).unwrap();
    let is_old = async |id: &str| {
        find(&store, COMPLETED, cutoff)
            .await
            .iter()
            .any(|it| it == id)
    };
    let ends = [
        ("uploads", "finished_at", "id"),
        ("uploads", "checks_end_at", "id"),
        ("uploads", "deleted_at", "id"),
        ("jobs", "finished_at", "upload_id"),
        ("events", "created_at", "upload_id"),
    ];
    for (number, (table, column, id_column)) in ends.into_iter().enumerate() {
        let id = completed(&store, &format!("{number}.png")).await;
        let set = async |time: i64| {
            let set = format!("UPDATE {table} SET {column} = {time} WHERE {id_column} = '{id}'");
            change(&store, &set).await;
        };
        set(cutoff.as_millisecond()).await;
        assert!(!is_old(&id).await, "{table}.{column}");
        assert!(!is_pruned(&store, COMPLETED, &id, cutoff).await);
        set(cutoff.as_millisecond() - 1).await;
        assert!(is_old(&id).await, "{table}.{column}");
        assert!(is_pruned(&store, COMPLETED, &id, cutoff).await);
    }

    let upload_id = completed(&store, "event.png").await;
    let id = event_of(&store, &upload_id).await;
    for (time, expected) in [(0, false), (1, true)] {
        let time = cutoff.as_millisecond() - time;
        let set = format!("UPDATE events SET created_at = {time} WHERE id = '{id}'");
        change(&store, &set).await;
        let is_pruned = is_pruned(&store, DELIVERED, &id, cutoff).await;
        assert_eq!(is_pruned, expected);
    }
}

/// What was created after the time cannot have ended before it.
#[tokio::test]
async fn does_not_look_at_newer_records() {
    let database = TestDatabase::new();
    let store = database.open().await;
    completed(&store, "a.png").await;
    let looked_at = async |records, cutoff| {
        let found = store.find_old("web", records, cutoff, "").await.unwrap();
        found.last.is_some()
    };
    let earlier = Timestamp::now() - HOUR;
    for records in [DELIVERED, COMPLETED] {
        assert!(!looked_at(records, earlier).await);
        assert!(looked_at(records, later()).await);
    }
}

#[tokio::test]
async fn goes_on_after_records_that_stay() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let uploads: Vec<_> = (0..=PAGE)
        .map(|number| new_upload(&format!("{number}.png")))
        .collect();
    for upload in &uploads {
        create(&store, upload).await;
    }
    let stay = "UPDATE uploads SET status = 'rejected', due_at = NULL, finished_at = 1, \
        is_file_kept = 1";
    change(&store, stay).await;
    let last = &uploads[PAGE].id;
    let go = format!("UPDATE uploads SET is_file_kept = 0 WHERE id = '{last}'");
    change(&store, &go).await;

    let look = async |after: &str| {
        store
            .find_old("web", REJECTED, later(), after)
            .await
            .unwrap()
    };
    let first = look("").await;
    assert!(first.batches.is_empty());
    assert_eq!(first.last.as_ref(), Some(&uploads[PAGE - 1].id));
    let second = look(&first.last.unwrap()).await;
    assert_eq!(second.batches[0].ids, std::slice::from_ref(last));
    assert_eq!(look(&second.last.unwrap()).await.last, None);
}

/// Adds events that were delivered, and requests to process an upload.
async fn add_rows(store: &Store, id: &str, events: u64, requests: u64) {
    let upload = store.upload("web", id).await.unwrap().unwrap().upload;
    let events: Vec<_> = (0..events)
        .map(|_| upload_event(EventType::FileReady, &upload))
        .collect();
    for event in &events {
        let insert = "INSERT INTO events (id, upload_id, api_key_id, type, payload, status, \
            tries, created_at) VALUES ($1, $2, 'web', 'file.ready', '{}', 'delivered', 1, 1)";
        let insert = sqlx::query(insert).bind(&event.id).bind(id);
        insert.execute(&store.reader).await.unwrap();
    }
    for number in 0..requests {
        let insert = "INSERT INTO process_requests VALUES ('web', $1, 'hash', $2)";
        let insert = sqlx::query(insert).bind(format!("{id}-{number}")).bind(id);
        insert.execute(&store.reader).await.unwrap();
    }
}

/// However many rows the uploads have.
#[tokio::test]
async fn limits_the_rows_of_a_transaction() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let mut ids = Vec::new();
    for (number, rows) in [MAX_ROWS / 2, MAX_ROWS / 3, MAX_ROWS / 3, MAX_ROWS]
        .into_iter()
        .enumerate()
    {
        let id = completed(&store, &format!("{number}.png")).await;
        add_rows(&store, &id, rows, 0).await;
        ids.push(id);
    }
    let found = store.find_old("web", COMPLETED, later(), "").await.unwrap();
    let batches: Vec<_> = found
        .batches
        .iter()
        .map(|batch| batch.ids.as_slice())
        .collect();
    assert_eq!(batches, [&ids[..2], &ids[2..3], &ids[3..]]);
    // Each has eight more: its own, a job, a request and five events.
    let rows = [MAX_ROWS / 2 + MAX_ROWS / 3 + 16, MAX_ROWS / 3 + 8];
    assert_eq!([0, 1].map(|batch| found.batches[batch].rows), rows);
    assert!(found.batches[2].rows > MAX_ROWS);
}

/// Nobody can read an upload of which a part is gone. The lists still have the rest of its jobs and
/// events.
#[tokio::test]
async fn deletes_an_upload_with_many_rows_in_steps() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let id = completed(&store, "a.png").await;
    let event_id = event_of(&store, &id).await;
    add_rows(&store, &id, MAX_ROWS, MAX_ROWS).await;
    let step = async || store.prune_rows_of_detached(&id, later()).await.unwrap();
    assert_eq!(step().await, 0, "it belongs to an API key");

    let detached = store.detach_upload(&id, UploadStatus::Completed, later());
    assert!(detached.await.unwrap());
    assert!(store.upload("web", &id).await.unwrap().is_none());
    let mut other = new_upload("a.png");
    other.idempotency_key = "other".to_owned();
    let created = store.create_upload(other, NO_LIMITS).await.unwrap();
    assert!(matches!(created, CreateOutcome::KeyTaken));

    assert!(store.redeliver("web", &event_id).await.unwrap().is_none());
    // As if something had happened all the same.
    let wait = format!("UPDATE events SET status = 'pending', due_at = 1 WHERE id = '{event_id}'");
    change(&store, &wait).await;
    let rows = async || count(&store, "events").await + count(&store, "process_requests").await;
    let mut before = rows().await;
    loop {
        let pruned = step().await;
        let after = rows().await;
        assert_eq!(pruned, (before - after) as u64);
        assert!(pruned <= MAX_ROWS);
        before = after;
        if pruned < MAX_ROWS {
            break;
        }
    }
    assert_eq!(before, 1, "the event that waits");
    let request = process_request(&id, "process-a.png", &["web"]);
    let processed = store.process_upload(request).await.unwrap();
    assert_eq!(processed, ProcessOutcome::NotFound);
    assert_eq!(prune(&store, COMPLETED, std::slice::from_ref(&id)).await, 0);

    deliver_all(&store).await;
    // Another round finds the rest.
    assert_eq!(store.next_api_key("").await.unwrap().as_ref(), Some(&id));
    let found = store.find_old(&id, COMPLETED, later(), "").await.unwrap();
    assert_eq!(found.batches[0].ids, std::slice::from_ref(&id));
    assert_eq!(prune(&store, COMPLETED, std::slice::from_ref(&id)).await, 1);
    for table in ["uploads", "jobs", "events", "process_requests"] {
        assert_eq!(count(&store, table).await, 0, "{table}");
    }
    assert_eq!(count(&store, "used_keys").await, 1);
}

/// Each case alone keeps an event of a detached upload.
#[tokio::test]
async fn keeps_the_events_of_a_detached_upload_that_are_not_over() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let cutoff = Timestamp::from_millisecond(later().as_millisecond()).unwrap();
    let id = completed(&store, "a.png").await;
    let detached = store.detach_upload(&id, UploadStatus::Completed, cutoff);
    assert!(detached.await.unwrap());
    let events = count(&store, "events").await;
    let pruned = async || {
        let pruned = store.prune_rows_of_detached(&id, cutoff).await.unwrap();
        assert_eq!(count(&store, "process_requests").await, 0);
        pruned
    };
    change(&store, "UPDATE events SET status = 'paused'").await;
    assert_eq!(pruned().await, 1, "only the request");
    let young = format!("created_at = {}", cutoff.as_millisecond());
    for case in [
        "status = 'pending'",
        "status = 'delivered', due_at = 1",
        "due_at = NULL, lease_token = 'x'",
        &format!("lease_token = NULL, {young}"),
    ] {
        change(&store, &format!("UPDATE events SET {case}")).await;
        assert_eq!(pruned().await, 0, "{case}");
    }
    change(&store, "UPDATE events SET created_at = created_at - 1").await;
    assert_eq!(pruned().await, events as u64);
}

/// Also those that were removed from the configuration.
#[tokio::test]
async fn finds_every_api_key_once() {
    let database = TestDatabase::new();
    let store = database.open().await;
    for (key, api_key_id) in [("1", "web"), ("2", "app"), ("3", "web"), ("4", "posts")] {
        event_of_api_key(&store, api_key_id, key).await;
    }
    let mut found = vec![String::new()];
    while let Some(next) = store.next_api_key(found.last().unwrap()).await.unwrap() {
        found.push(next);
    }
    assert_eq!(found, ["", "app", "posts", "web"]);
    assert!(find(&store, COMPLETED, later()).await.is_empty(), "events");
    deliver_all(&store).await;
    assert_eq!(find(&store, COMPLETED, later()).await.len(), 2);
}

/// Its file, or outputs of its jobs, can still be in the bucket. Another upload would overwrite or
/// delete them.
#[tokio::test]
async fn a_completed_upload_keeps_its_key_without_its_record() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let id = completed(&store, "a.png").await;
    let deleted_id = completed(&store, "b.png").await;
    delete(&store, &deleted_id).await;
    let deletion = take_deletion(&store).await.unwrap();
    let ended = store.end_deletion(&deletion.lease, None, None, LEASE).await;
    assert_eq!(ended.unwrap(), DeletionEnd::Recorded);
    assert_eq!(prune(&store, COMPLETED, &[id, deleted_id]).await, 2);

    for key in ["a.png", "b.png"] {
        // The same request as before is a new one.
        let repeated = new_upload(key);
        let outcome = create(&store, &repeated).await;
        assert!(matches!(outcome, CreateOutcome::KeyTaken), "{outcome:?}");
        assert!(is_key_taken(&store, &repeated).await);
        let of_other = NewUpload {
            api_key_id: "other".to_owned(),
            ..second_upload(key)
        };
        assert!(is_key_taken(&store, &of_other).await);
        let elsewhere = NewUpload {
            bucket: "videos".to_owned(),
            idempotency_key: format!("elsewhere-{key}"),
            ..repeated
        };
        let outcome = create(&store, &elsewhere).await;
        assert!(matches!(outcome, CreateOutcome::Created(_)), "{outcome:?}");
    }
    assert_eq!(count(&store, "uploads").await, 2);
    let waiting = "SELECT uploads FROM waiting_uploads WHERE api_key_id = 'web' AND owner = ''";
    let waiting = sqlx::query_scalar::<_, i64>(waiting);
    let waiting = waiting.fetch_one(&store.reader).await.unwrap();
    assert_eq!(waiting, 2, "a refused upload does not wait");
}

/// Also when the key has passed to another upload, which keeps it.
#[tokio::test]
async fn an_upload_without_a_file_frees_its_key_and_its_idempotency_key() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let expired_id = expired(&store, "a.png").await;
    let rejected_id = rejected(&store, "b.png").await;
    let passed_id = expired(&store, "c.png").await;
    let holder = second_upload("c.png");
    assert!(matches!(
        import(&store, &holder).await,
        CreateOutcome::Created(_)
    ));
    assert_eq!(prune(&store, EXPIRED, &[expired_id, passed_id]).await, 2);
    assert_eq!(prune(&store, REJECTED, &[rejected_id]).await, 1);
    for (key, is_free) in [("a.png", true), ("b.png", true), ("c.png", false)] {
        let outcome = create(&store, &new_upload(key)).await;
        let is_created = matches!(outcome, CreateOutcome::Created(_));
        assert_eq!(is_created, is_free, "{key}: {outcome:?}");
    }
}

#[tokio::test]
async fn does_not_change_the_numbers_of_waiting_uploads() {
    let database = TestDatabase::new();
    let store = database.open().await;
    completed(&store, "a.png").await;
    expired(&store, "b.png").await;
    rejected(&store, "c.png").await;
    create(&store, &new_upload("d.png")).await;
    let numbers = async || -> Vec<(String, String, i64)> {
        let query = "SELECT api_key_id, owner, uploads FROM waiting_uploads ORDER BY owner";
        sqlx::query_as(query)
            .fetch_all(&store.reader)
            .await
            .unwrap()
    };
    let web = |owner: &str| ("web".to_owned(), owner.to_owned(), 1);
    assert_eq!(numbers().await, [web(""), web("ann")]);
    assert!(prune_all(&store, later()).await > 3);
    assert_eq!(count(&store, "uploads").await, 1);
    assert_eq!(numbers().await, [web(""), web("ann")]);
}

/// Each change comes after the look at the record, and before its deletion.
#[tokio::test]
async fn keeps_what_a_request_uses_again() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let redelivered = completed(&store, "a.png").await;
    let retried = completed(&store, "b.png").await;
    let processed = completed(&store, "c.png").await;
    let deleted = completed(&store, "d.png").await;
    let late = expired(&store, "e.png").await;
    let events = find(&store, DELIVERED, later()).await;
    let uploads = find(&store, COMPLETED, later()).await;
    assert_eq!(uploads.len(), 4);
    let expired = find(&store, EXPIRED, later()).await;
    assert_eq!(expired, std::slice::from_ref(&late));

    let event_id = event_of(&store, &redelivered).await;
    let redelivery = store.redeliver("web", &event_id).await;
    assert!(redelivery.unwrap().is_some());
    let job_id = jobs_and_events(&store, &retried).await.0[0].id.clone();
    let retry = store.retry_job("web", &job_id).await.unwrap();
    assert!(matches!(retry, RetryOutcome::Retried(_)), "{retry:?}");
    let request = process_request(&processed, "later", &["web"]);
    let started = store.process_upload(request).await.unwrap();
    assert_eq!(started, ProcessOutcome::Started);
    delete(&store, &deleted).await;
    // Its file came after all.
    store.request_check("web", &late).await.unwrap();
    let check = take_one(&store, CheckReason::Signal).await;
    let file = file();
    let completed = store.complete_upload(&check.lease, &file, vec![], vec![]);
    assert!(completed.await.unwrap());

    assert_eq!(prune(&store, COMPLETED, &uploads).await, 0);
    assert_eq!(prune(&store, EXPIRED, &expired).await, 0);
    let pruned = prune(&store, DELIVERED, &events).await;
    assert_eq!(pruned, events.len() as u64 - 1);
    assert_eq!(event_of(&store, &redelivered).await, event_id);
}

/// One of them holds the lease, but it can lose it during a batch.
#[tokio::test]
async fn nodes_that_delete_the_same_records_at_once_count_each_once() {
    let database = TestDatabase::new();
    let nodes = [database.open().await, database.open().await];
    let mut ids = Vec::new();
    for number in 0..10 {
        ids.push(completed(&nodes[0], &format!("{number}.png")).await);
    }
    let pruned = (0..8).map(|number| prune(&nodes[number % 2], COMPLETED, &ids));
    let pruned = futures_util::future::join_all(pruned).await;
    assert_eq!(pruned.iter().sum::<u64>(), 10);
    assert_eq!(count(&nodes[0], "used_keys").await, 10);
    for table in ["uploads", "jobs", "events", "process_requests"] {
        assert_eq!(count(&nodes[0], table).await, 0);
    }
}

/// As when a node crashes during a batch.
#[tokio::test]
async fn deletes_a_batch_as_a_whole_or_not_at_all() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let ids = [
        completed(&store, "a.png").await,
        completed(&store, "b.png").await,
    ];
    let mut connection = database.connect().await;
    // The last step of the batch then fails.
    let holders = "CREATE TABLE holders (id TEXT REFERENCES uploads (id))";
    connection.execute(holders).await.unwrap();
    let hold = sqlx::query("INSERT INTO holders (id) VALUES ($1)").bind(&ids[1]);
    hold.execute(&mut connection).await.unwrap();
    let before = jobs_and_events(&store, &ids[0]).await;
    let failed = store.prune(COMPLETED, later(), ids.to_vec()).await;
    assert!(matches!(failed, Err(StoreError::Database(_))), "{failed:?}");
    assert_eq!(jobs_and_events(&store, &ids[0]).await, before);
    assert_eq!(count(&store, "used_keys").await, 0);

    connection.execute("DROP TABLE holders").await.unwrap();
    assert_eq!(prune(&store, COMPLETED, &ids).await, 2);
}

#[tokio::test]
async fn one_node_at_a_time_looks_for_old_records() {
    let database = TestDatabase::new();
    let nodes = [database.open().await, database.open().await];
    let taken = nodes.each_ref().map(|store| store.take_pruning(LEASE));
    let taken = futures_util::future::join_all(taken).await;
    let mut leases: Vec<_> = taken.into_iter().filter_map(Result::unwrap).collect();
    assert_eq!(leases.len(), 1);
    let lease = leases.pop().unwrap();

    // A shutdown hands it to another node.
    assert!(nodes[0].release_lease(&lease).await.unwrap());
    let lease = nodes[1].take_pruning(LEASE).await.unwrap().unwrap();
    assert!(nodes[0].take_pruning(LEASE).await.unwrap().is_none());
    let next = Timestamp::now() + HOUR;
    assert!(nodes[1].end_pruning(&lease, next).await.unwrap());
    assert!(!nodes[1].end_pruning(&lease, next).await.unwrap());
    drop(nodes);
    let restarted = database.open().await;
    assert!(restarted.take_pruning(LEASE).await.unwrap().is_none());
    change(&restarted, "UPDATE pruning SET due_at = 1").await;

    // Only a clock that was wrong sets such a time.
    for (days, is_due) in [(1, false), (365, true)] {
        let due_at = Timestamp::now() + days * ROUND_INTERVAL;
        let set = format!("UPDATE pruning SET due_at = {}", due_at.as_millisecond());
        change(&restarted, &set).await;
        let taken = restarted.take_pruning(LEASE).await.unwrap();
        assert_eq!(taken.is_some(), is_due, "{days}");
    }
    change(&restarted, "UPDATE pruning SET due_at = 1").await;

    // After a crash, its lease ends.
    let crashed = restarted.take_pruning(Duration::ZERO).await.unwrap();
    let next = restarted.take_pruning(LEASE).await.unwrap();
    assert_ne!(crashed.unwrap().token, next.unwrap().token);
}

/// However many other records there are.
#[tokio::test]
async fn finds_old_records_through_the_indexes() {
    let database = TestDatabase::new();
    let store = database.open().await;
    for (records, index) in [(DELIVERED, "events_list"), (EXPIRED, "uploads_list")] {
        let plan = query_plan(&store, &records.find()).await;
        // The rows that a search has found.
        let plan = plan.replace("SCAN counted", "");
        let expected = match store.engine {
            Engine::Sqlite => {
                format!("COVERING INDEX {index} (api_key_id=? AND status=? AND id>? AND id<?)")
            }
            Engine::Postgres => {
                assert!(plan.contains(index), "{plan}");
                "((api_key_id = $2) AND (status = $3) AND (id > $4) AND (id < $5))".to_owned()
            }
        };
        assert!(plan.contains(&expected), "{plan}");
        let others = ["SCAN", "TEMP", "Seq Scan"];
        assert!(!others.iter().any(|part| plan.contains(part)), "{plan}");
    }
    let references = [
        ("events", "events_upload"),
        ("jobs", "jobs_upload_name"),
        ("process_requests", "process_requests_upload"),
    ];
    let deletions = references.map(|(table, index)| {
        let delete = format!("DELETE FROM {table} WHERE upload_id IN ($1, $2)");
        (delete, index)
    });
    let of_detached = [
        (delete_events_of_detached(), "events_upload"),
        (delete_requests_of_detached(), "process_requests_upload"),
    ];
    for (delete, index) in deletions.into_iter().chain(of_detached) {
        let plan = query_plan(&store, &delete).await;
        assert!(plan.contains(index), "{plan}");
        assert!(!plan.contains("Seq Scan"), "{plan}");
        assert!(!plan.contains("SCAN"), "{plan}");
    }
}

/// The trigger leaves out a new upload whose key is in `used_keys`.
#[tokio::test]
async fn direct_inserts_leave_used_keys_alone() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let mut connection = database.connect().await;
    let id = completed(&store, "a.png").await;
    assert_eq!(prune(&store, COMPLETED, &[id]).await, 1);
    // As an upload is created, or a file imported.
    let insert = "INSERT INTO uploads (id, api_key_id, idempotency_key, request_hash, bucket, key, \
        holds_key, content_type, size, owner, metadata, status, created_at, expires_at, \
        checks_end_at, due_at, check_requested, deletes_file) \
        SELECT $1, 'web', $1, '', 'photos', $2, 1, '', 1, 'ann', '{}', $3, 1, 1, 1, 1, 0, 0 \
        WHERE 1 = 1 ON CONFLICT DO NOTHING";
    for (id, key, status, expected) in [
        ("upl_1", "a.png", "pending", 0),
        ("upl_2", "a.png", "completed", 0),
        ("upl_3", "b.png", "pending", 1),
    ] {
        let inserted = sqlx::query(insert).bind(id).bind(key).bind(status);
        let inserted = inserted.execute(&mut connection).await.unwrap();
        assert_eq!(inserted.rows_affected(), expected, "{id}");
    }
}

/// Each of its reads sees a moment of its own, or all of them the same one. Only PostgreSQL lets the
/// test act between two of them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_read_notices_that_the_upload_was_deleted_between_its_queries() {
    let database = TestDatabase::new();
    let (store, pruner) = (database.open().await, database.open().await);
    if store.engine != Engine::Postgres {
        return;
    }
    let prune_later = |id: &str| {
        let (pruner, ids) = (pruner.clone(), [id.to_owned()]);
        move || {
            let pruned = prune(&pruner, COMPLETED, &ids);
            let pruned = block_in_place(|| Handle::current().block_on(pruned));
            assert_eq!(pruned, 1);
        }
    };

    let id = completed(&store, "a.png").await;
    let read = act_after("FROM uploads", prune_later(&id), store.upload("web", &id));
    assert!(read.await.unwrap().is_none());

    // The same request as before, which now meets only the key.
    let upload = new_upload("b.png");
    let id = completed(&store, "b.png").await;
    let file = (&*upload.bucket, &*upload.key);
    let lookup =
        store.find_import_outcome("web", &upload.idempotency_key, &upload.request_hash, file);
    let outcome = act_after("FROM uploads", prune_later(&id), lookup).await;
    let outcome = outcome.unwrap();
    assert!(
        matches!(outcome, Some(CreateOutcome::KeyTaken)),
        "{outcome:?}"
    );

    let id = completed(&store, "c.png").await;
    let filter = UploadFilter {
        owner: Some(upload.owner.clone()),
        ..UploadFilter::default()
    };
    let page = PageRequest {
        limit: 10,
        before: None,
    };
    let list = store.list_uploads("web", filter, page);
    let list = act_after("FROM uploads", prune_later(&id), list);
    assert_eq!(list.await.unwrap().items[0].id, id);
    assert!(store.upload("web", &id).await.unwrap().is_none());
}
