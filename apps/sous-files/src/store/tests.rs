mod pruning;

use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use futures_util::{FutureExt, StreamExt, stream::FuturesUnordered};
use jiff::Timestamp;
use sqlx::{Connection, Executor};
use tokio::{runtime::Handle, task::block_in_place};

use super::{
    ANSWER_TIMEOUT, CreateOutcome, DeletedUpload, Deletion, DeletionEnd, Engine, JobWork, Leased,
    NewImport, NewProcessRequest, ProcessOutcome, RetryOutcome, Store, StoreError, WaitingLimits,
    Worker,
    deletions::TAKE_DELETIONS,
    engine::UNTESTED_IDLE_TIME,
    events::take_deliveries,
    jobs::TAKE_JOBS,
    queues::PENDING_EVENTS,
    run_on,
    testing::{CheckReason, TestDatabase, act_after, new_job, query_plan},
    uploads::{DUE_CHECKS, MAX_KEYS_OF_FILE, REQUEST_CHECK, of_keys},
};
use crate::{
    checks::next_deletion_at,
    model::{
        Delivery, DeliveryScope, Event, EventStatus, EventType, Job, JobClass, JobError, JobStatus,
        Media, Metadata, Multipart, NewEvent, NewUpload, Output, Rejection, Upload, UploadStatus,
        new_id,
    },
    testing::{self, LEASE, NO_LIMITS, file},
    webhooks::{job_events, upload_event},
};

fn new_upload(key: &str) -> NewUpload {
    NewUpload {
        external_id: Some("7".to_owned()),
        metadata: Metadata::from_iter([("album".to_owned(), "été".into())]),
        multipart: Some(Multipart {
            id: "2~id".to_owned(),
            part_size: 16,
        }),
        traceparent: Some("00-trace-span-01".to_owned()),
        ..testing::new_upload(key)
    }
}

async fn create(store: &Store, upload: &NewUpload) -> CreateOutcome {
    store
        .create_upload(upload.clone(), NO_LIMITS)
        .await
        .unwrap()
}

async fn read(store: &Store, id: &str) -> (Upload, Vec<Event>) {
    let details = store.upload("web", id).await.unwrap().unwrap();
    (details.upload, details.events)
}

async fn take(store: &Store, reason: CheckReason) -> Vec<Leased<Upload>> {
    store
        .take_checks_for(reason, "photos", 10, LEASE)
        .await
        .unwrap()
}

async fn take_one(store: &Store, reason: CheckReason) -> Leased<Upload> {
    let mut taken = take(store, reason).await;
    assert_eq!(taken.len(), 1);
    taken.pop().unwrap()
}

async fn take_delivery(store: &Store) -> Option<Leased<Delivery>> {
    store
        .take_deliveries(&DeliveryScope::All, 1, LEASE)
        .await
        .unwrap()
        .pop()
}

fn event(kind: EventType) -> NewEvent {
    NewEvent {
        id: new_id("evt"),
        kind,
        payload: "{}".to_owned(),
    }
}

async fn wait_until(mut is_met: impl AsyncFnMut() -> bool) {
    let wait = async {
        while !is_met().await {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    let waited = tokio::time::timeout(Duration::from_secs(20), wait).await;
    waited.expect("it happens in time");
}

/// Cargo reads these options only in this workspace, and without them SQLite is much slower.
#[tokio::test]
async fn is_built_with_its_options() {
    let store = TestDatabase::new().open().await;
    if store.engine != Engine::Sqlite {
        return;
    }
    let options: Vec<String> = sqlx::query_scalar("PRAGMA compile_options")
        .fetch_all(&store.reader)
        .await
        .unwrap();
    for option in ["DEFAULT_MEMSTATUS=0", "ENABLE_QPSG"] {
        let is_set = options.iter().any(|found| found == option);
        assert!(is_set, "{option} of .cargo/config.toml is missing");
    }
}

#[tokio::test]
async fn answers_a_ping() {
    let database = TestDatabase::new();
    database.open().await.ping().await.unwrap();
}

#[tokio::test]
async fn gives_up_a_connection_that_gets_no_answer() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let mut connection = store.reader.acquire().await.unwrap();
    let result: sqlx::Result<()> = run_on(&mut connection, async |_| {
        tokio::time::pause();
        std::future::pending().await
    })
    .await;
    tokio::time::resume();
    drop(connection);
    assert!(matches!(result, Err(sqlx::Error::Io(_))), "{result:?}");
    // Its closing runs in the background.
    while store.reader.size() > 0 {
        tokio::task::yield_now().await;
    }
    store.ping().await.unwrap();
}

#[tokio::test]
async fn postgres_ends_a_read_when_the_node_gives_up() {
    let database = TestDatabase::new();
    let store = database.open().await;
    if store.engine != Engine::Postgres {
        return;
    }
    let query = "SELECT setting FROM pg_settings WHERE name = 'statement_timeout'";
    let query = sqlx::query_scalar::<_, String>(query);
    let limit = query.fetch_one(&store.reader).await.unwrap();
    assert_eq!(limit, ANSWER_TIMEOUT.as_millis().to_string());
}

/// Ends all connections of the nodes, like a server that restarts.
async fn end_connections(database: &TestDatabase) {
    let query = "SELECT pg_terminate_backend(pid) FROM pg_stat_activity \
        WHERE datname = current_database() AND pid <> pg_backend_pid()";
    database.connect().await.execute(query).await.unwrap();
}

#[tokio::test]
async fn replaces_idle_connections_that_the_server_ended() {
    let database = TestDatabase::new();
    let store = database.open().await;
    if store.engine != Engine::Postgres {
        return;
    }
    let first = new_upload("a.png");
    create(&store, &first).await;
    read(&store, &first.id).await;
    end_connections(&database).await;
    tokio::time::sleep(UNTESTED_IDLE_TIME + Duration::from_millis(100)).await;

    read(&store, &first.id).await;
    create(&store, &new_upload("b.png")).await;
}

#[tokio::test]
async fn replaces_the_connection_of_a_write_that_failed() {
    let database = TestDatabase::new();
    let store = database.open().await;
    if store.engine != Engine::Postgres {
        return;
    }
    create(&store, &new_upload("a.png")).await;
    end_connections(&database).await;

    let lost = store.create_upload(new_upload("b.png"), NO_LIMITS).await;
    assert!(matches!(lost, Err(StoreError::Database(_))), "{lost:?}");
    create(&store, &new_upload("b.png")).await;
}

#[tokio::test]
async fn does_not_know_what_a_writer_stored_that_went_away() {
    let store = TestDatabase::new().open().await;
    let write = store.writer.run((), |(), _| Box::pin(async { panic!() }));
    let lost: Result<(), _> = write.await;
    assert!(matches!(lost, Err(StoreError::Unconfirmed(_))), "{lost:?}");
}

/// The commit waits for a lock until the node has given up.
#[tokio::test]
async fn a_commit_can_arrive_after_the_node_gave_up() {
    let database = TestDatabase::new();
    let store = database.open().await;
    if store.engine != Engine::Postgres {
        return;
    }
    let mut other = database.connect().await;
    let slow_commits = "CREATE FUNCTION wait() RETURNS trigger LANGUAGE plpgsql \
            SET lock_timeout = 0 \
            AS 'BEGIN PERFORM pg_advisory_xact_lock(1); RETURN NULL; END'; \
        CREATE CONSTRAINT TRIGGER wait AFTER INSERT ON uploads \
            DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION wait()";
    other.execute(slow_commits).await.unwrap();
    other.execute("SELECT pg_advisory_lock(1)").await.unwrap();

    let upload = new_upload("a.png");
    let give_up = async {
        let waits = "SELECT COUNT(*) FROM pg_locks JOIN pg_database d ON d.oid = database \
            WHERE datname = current_database() AND locktype = 'advisory' AND NOT granted";
        let waits = || sqlx::query_scalar::<_, i64>(waits);
        wait_until(async || waits().fetch_one(&mut other).await.unwrap() > 0).await;
        // Nothing else is left to do, so the clock moves on to the time limit.
        tokio::time::pause();
    };
    let created = store.create_upload(upload.clone(), NO_LIMITS);
    let (lost, ()) = tokio::join!(created, give_up);
    tokio::time::resume();
    assert!(matches!(lost, Err(StoreError::Unconfirmed(_))), "{lost:?}");
    assert!(store.upload("web", &upload.id).await.unwrap().is_none());

    other.execute("SELECT pg_advisory_unlock(1)").await.unwrap();
    wait_until(async || store.upload("web", &upload.id).await.unwrap().is_some()).await;
}

#[tokio::test]
async fn closes_right_after_a_write() {
    let database = TestDatabase::new();
    let store = database.open().await;
    create(&store, &new_upload("a.png")).await;
    let closed = tokio::time::timeout(Duration::from_secs(5), store.close());
    closed.await.expect("the writer gives its connection back");
}

#[tokio::test]
async fn refuses_writes_once_it_closes() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let write = || store.writer.run((), |(), _| Box::pin(async { Ok(()) }));
    write().await.unwrap();
    let writes = async { while write().await.is_ok() {} };
    let closed = async { tokio::join!(writes, store.close()) };
    let closed = tokio::time::timeout(Duration::from_secs(5), closed);
    closed.await.expect("the writes end");
}

#[tokio::test]
async fn commits_slow_writes_in_parts() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let started = Arc::new(AtomicUsize::new(0));
    let mut writes: FuturesUnordered<_> = (0..12)
        .map(|_| {
            store.writer.run(Arc::clone(&started), |started, _| {
                Box::pin(async {
                    started.fetch_add(1, Ordering::Relaxed);
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    Ok(())
                })
            })
        })
        .collect();
    writes.next().await.unwrap().unwrap();
    assert!(started.load(Ordering::Relaxed) < 12);
    while let Some(result) = writes.next().await {
        result.unwrap();
    }
    assert_eq!(started.load(Ordering::Relaxed), 12);
}

#[tokio::test]
async fn takes_no_other_error_for_a_lock() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let refused = match store.engine {
        Engine::Sqlite => "SELECT * FROM missing",
        // The lowest byte of its code, 42501, is that of SQLite for a lock.
        Engine::Postgres => "SET ROLE pg_monitor; SELECT * FROM uploads",
    };
    let mut connection = database.connect().await;
    let error = connection.execute(refused).await.unwrap_err();
    assert!(!store.engine.is_locked(&error), "{error}");
}

#[tokio::test]
async fn reopens_a_migrated_database() {
    let database = TestDatabase::new();
    database.open().await.close().await;
    database.open().await.ping().await.unwrap();
}

#[tokio::test]
async fn opens_a_new_database_from_several_nodes_at_once() {
    for _ in 0..10 {
        let database = TestDatabase::new();
        futures_util::future::join_all((0..4).map(|_| database.open())).await;
    }
}

/// Each migration is committed on its own, so the next start goes on where this one failed.
#[tokio::test]
async fn keeps_the_migrations_before_one_that_fails() {
    let database = TestDatabase::new();
    database.migrate_to(1).await;
    let mut connection = database.connect().await;
    // The third migration creates it.
    let index = "CREATE INDEX events_api_key_queue ON events (id)";
    connection.execute(index).await.unwrap();
    let failed = database.try_open().await.err().unwrap();
    assert!(matches!(failed, StoreError::Migration(_)), "{failed}");
    let applied = "SELECT version FROM _sqlx_migrations ORDER BY version";
    let applied = sqlx::query_scalar::<_, i64>(applied);
    assert_eq!(applied.fetch_all(&mut connection).await.unwrap(), [1, 2]);

    let index = "DROP INDEX events_api_key_queue";
    connection.execute(index).await.unwrap();
    let store = database.open().await;
    create(&store, &new_upload("a.png")).await;
}

/// It holds `jobs`, which 0004 changes, and then needs `events`, which 0003 changes. In a common
/// transaction, that is a deadlock.
#[tokio::test]
async fn migrates_next_to_a_request_that_reads_an_upload() {
    let database = TestDatabase::new();
    database.migrate_to(2).await;
    let mut reader = database.connect().await;
    if reader.backend_name() != "PostgreSQL" {
        return;
    }
    let begin = Engine::Postgres.begin_read();
    let mut snapshot = reader.begin_with(begin).await.unwrap();
    snapshot.execute("SELECT id FROM jobs").await.unwrap();
    let mut observer = database.connect().await;
    let read = async {
        let waits = "SELECT COUNT(*) FROM pg_locks \
            WHERE relation = 'jobs'::regclass AND NOT granted";
        let waits = || sqlx::query_scalar::<_, i64>(waits);
        wait_until(async || waits().fetch_one(&mut observer).await.unwrap() > 0).await;
        let events = snapshot.execute("SELECT id FROM events").await;
        snapshot.rollback().await.unwrap();
        events
    };
    let (events, store) = tokio::join!(read, database.try_open());
    events.unwrap();
    store.unwrap();
}

#[tokio::test]
async fn opens_after_a_newer_version_migrated() {
    let database = TestDatabase::new();
    let store = database.open().await;
    store
        .reader
        .execute(
            "INSERT INTO _sqlx_migrations \
             (version, description, success, checksum, execution_time) \
             VALUES (9999, 'from a newer version', TRUE, '', 0)",
        )
        .await
        .unwrap();
    store.close().await;

    database.open().await.ping().await.unwrap();
}

#[tokio::test]
async fn returns_a_created_upload() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let new = new_upload("a.png");
    let CreateOutcome::Created(created) = create(&store, &new).await else {
        panic!("the key is free");
    };

    let (upload, events) = read(&store, &new.id).await;
    assert_eq!(format!("{created:?}"), format!("{upload:?}"));
    assert_eq!(upload.key, "a.png");
    assert_eq!(upload.external_id, new.external_id);
    assert_eq!(upload.metadata, new.metadata);
    assert_eq!(upload.multipart, new.multipart);
    assert_eq!(upload.status, UploadStatus::Pending);
    assert_eq!(
        upload.expires_at.as_millisecond(),
        new.expires_at.as_millisecond()
    );
    assert!(events.is_empty());
    assert!(store.upload("other", &new.id).await.unwrap().is_none());
}

#[tokio::test]
async fn repeats_a_request_and_detects_a_different_one() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let first = new_upload("a.png");
    create(&store, &first).await;

    let repeated = NewUpload {
        id: new_id("upl"),
        ..first.clone()
    };
    let CreateOutcome::Repeated(upload) = create(&store, &repeated).await else {
        panic!("the request was repeated");
    };
    assert_eq!(upload.id, first.id);

    let different = NewUpload {
        request_hash: "other".to_owned(),
        ..repeated.clone()
    };
    assert!(matches!(
        create(&store, &different).await,
        CreateOutcome::IdempotencyConflict
    ));
    let of_other_key = NewUpload {
        api_key_id: "mobile".to_owned(),
        key: "b.png".to_owned(),
        ..different
    };
    assert!(matches!(
        create(&store, &of_other_key).await,
        CreateOutcome::Created(_)
    ));
    let same_bucket_key = NewUpload {
        idempotency_key: "second".to_owned(),
        ..repeated
    };
    assert!(matches!(
        create(&store, &same_bucket_key).await,
        CreateOutcome::KeyTaken
    ));
    let lookup = store
        .find_repeated_request("web", "unused", "hash")
        .await
        .unwrap();
    assert!(lookup.is_none());
}

#[tokio::test]
async fn limits_waiting_uploads_per_key_and_owner() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let limits = WaitingLimits {
        per_api_key: 2,
        per_owner: 1,
    };
    let of = |key: &str, owner: &str| NewUpload {
        owner: owner.to_owned(),
        ..new_upload(key)
    };
    let create = async |upload| store.create_upload(upload, limits).await.unwrap();

    assert!(matches!(
        create(of("1", "ann")).await,
        CreateOutcome::Created(_)
    ));
    assert!(matches!(
        create(of("2", "ann")).await,
        CreateOutcome::TooManyWaiting
    ));
    assert!(matches!(
        create(of("3", "ben")).await,
        CreateOutcome::Created(_)
    ));
    assert!(matches!(
        create(of("4", "cem")).await,
        CreateOutcome::TooManyWaiting
    ));
    assert!(matches!(
        create(of("1", "ann")).await,
        CreateOutcome::Repeated(_)
    ));

    // The end of an upload makes room for one, and its late completion for no other.
    let checks = take(&store, CheckReason::Schedule).await;
    let check = checks.iter().find(|check| check.item.key == "1").unwrap();
    let expired = event(EventType::UploadExpired);
    assert!(store.expire_upload(&check.lease, expired).await.unwrap());
    assert!(matches!(
        create(of("5", "ben")).await,
        CreateOutcome::TooManyWaiting
    ));
    assert!(matches!(
        create(of("5", "ann")).await,
        CreateOutcome::Created(_)
    ));
    store.request_check("web", &check.item.id).await.unwrap();
    let check = take_one(&store, CheckReason::Signal).await;
    store
        .complete_upload(&check.lease, &file(), vec![], vec![])
        .await
        .unwrap();
    assert!(matches!(
        create(of("6", "cem")).await,
        CreateOutcome::TooManyWaiting
    ));
}

/// Returns the ID of the upload.
async fn create_expired(store: &Store, key: &str) -> String {
    let upload = new_upload(key);
    create(store, &upload).await;
    let check = take_one(store, CheckReason::Schedule).await;
    let event = event(EventType::UploadExpired);
    assert!(store.expire_upload(&check.lease, event).await.unwrap());
    upload.id
}

fn rejection() -> Rejection {
    Rejection {
        code: "size_mismatch".to_owned(),
        message: "too small".to_owned(),
    }
}

/// Another request for the same bucket key.
fn second_upload(key: &str) -> NewUpload {
    second_upload_of(key, "second")
}

fn second_upload_of(key: &str, idempotency_key: &str) -> NewUpload {
    NewUpload {
        idempotency_key: idempotency_key.to_owned(),
        ..new_upload(key)
    }
}

#[tokio::test]
async fn hands_an_expired_key_to_one_of_several_simultaneous_requests() {
    let database = TestDatabase::new();
    let nodes = [database.open().await, database.open().await];
    for round in 0..20 {
        let key = format!("{round}.png");
        create_expired(&nodes[0], &key).await;
        let requests = (0..8).map(|number| {
            let store = &nodes[number % 2];
            let mut request = second_upload(&key);
            request.idempotency_key = format!("second-{round}");
            async move { create(store, &request).await }
        });
        let outcomes = futures_util::future::join_all(requests).await;
        let is_repeated = |outcome: &&_| matches!(outcome, CreateOutcome::Repeated(_));
        let is_created = |outcome: &&_| matches!(outcome, CreateOutcome::Created(_));
        assert_eq!(outcomes.iter().filter(is_created).count(), 1);
        assert_eq!(
            outcomes.iter().filter(is_repeated).count(),
            7,
            "{outcomes:?}"
        );
        // Leaves nothing due for the next round.
        take_one(&nodes[0], CheckReason::Schedule).await;
    }
}

#[tokio::test]
async fn leaves_an_expired_key_alone_when_it_refuses_an_upload() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let expired_id = create_expired(&store, "a.png").await;
    let limits = WaitingLimits {
        per_api_key: 0,
        per_owner: 0,
    };
    let refused = store.create_upload(second_upload("a.png"), limits).await;
    assert!(matches!(refused, Ok(CreateOutcome::TooManyWaiting)));

    // The file can still be found later.
    store.request_check("web", &expired_id).await.unwrap();
    let check = take_one(&store, CheckReason::Signal).await;
    assert_eq!(check.item.id, expired_id);
}

#[tokio::test]
async fn reads_events_of_a_newer_version() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let upload_id = create_expired(&store, "a.png").await;
    store
        .reader
        .execute("UPDATE events SET type = 'upload.archived'")
        .await
        .unwrap();
    assert_eq!(read(&store, &upload_id).await.1[0].kind, "upload.archived");
}

#[tokio::test]
async fn hands_an_expired_key_to_a_new_upload() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let old_id = create_expired(&store, "a.png").await;
    assert_eq!(read(&store, &old_id).await.0.status, UploadStatus::Expired);

    let new = second_upload("a.png");
    assert!(matches!(
        create(&store, &new).await,
        CreateOutcome::Created(_)
    ));

    // The old upload must not claim the file of the new one.
    store.request_check("web", &old_id).await.unwrap();
    assert!(take(&store, CheckReason::Signal).await.is_empty());
}

#[tokio::test]
async fn keeps_a_rejected_key_until_its_file_is_deleted() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let old = new_upload("a.png");
    create(&store, &old).await;
    let check = take_one(&store, CheckReason::Schedule).await;
    let rejection = rejection();
    store
        .reject_upload(
            &check.lease,
            &rejection,
            true,
            event(EventType::UploadRejected),
        )
        .await
        .unwrap();
    let new = second_upload("a.png");
    assert!(matches!(
        create(&store, &new).await,
        CreateOutcome::KeyTaken
    ));

    // It does not wait behind scheduled checks, because it blocks the key.
    let deletion = take_one(&store, CheckReason::Signal).await;
    let next_deletion_at = Some(Timestamp::now());
    assert!(
        store
            .record_file_deleted(&deletion.lease, next_deletion_at)
            .await
            .unwrap()
    );
    let (upload, events) = read(&store, &old.id).await;
    assert_eq!(upload.rejection, Some(rejection));
    assert_eq!(events.len(), 1);
    let second_deletion = take_one(&store, CheckReason::Schedule).await;
    assert_eq!(second_deletion.item.id, old.id);
    assert!(
        matches!(create(&store, &new).await, CreateOutcome::KeyTaken),
        "a running deletion could remove the new file"
    );
    store
        .record_file_deleted(&second_deletion.lease, None)
        .await
        .unwrap();
    assert!(matches!(
        create(&store, &new).await,
        CreateOutcome::Created(_)
    ));
}

#[tokio::test]
async fn takes_only_due_checks_and_leases_them() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let due = new_upload("due.png");
    let later = NewUpload {
        first_check_at: Timestamp::now() + Duration::from_secs(60),
        ..new_upload("later.png")
    };
    create(&store, &due).await;
    create(&store, &later).await;

    let check = take_one(&store, CheckReason::Schedule).await;
    assert_eq!(check.item.id, due.id);
    assert!(take(&store, CheckReason::Schedule).await.is_empty());

    store.request_check("web", &later.id).await.unwrap();
    let taken = store.take_checks("photos", 10, 10, LEASE).await.unwrap();
    assert_eq!(taken.signalled.len(), 1);
    assert_eq!(taken.signalled[0].item.id, later.id);
    assert!(taken.scheduled.is_empty());
}

#[tokio::test]
async fn takes_signalled_checks_first_and_of_each_kind_the_longest_waiting() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let now = Timestamp::now();
    for (key, waits_seconds) in [("b.png", 20), ("c.png", 10), ("a.png", 30)] {
        let first_check_at = now - Duration::from_secs(waits_seconds);
        let upload = NewUpload {
            first_check_at,
            ..new_upload(key)
        };
        create(&store, &upload).await;
    }
    for key in ["d.png", "e.png"] {
        create(&store, &new_upload(key)).await;
        let request = store.request_checks("photos", vec![key.to_owned()]);
        request.await.unwrap();
        tokio::time::sleep(Duration::from_millis(2)).await;
    }

    for (limits, signalled, scheduled) in [
        ((1, 5), vec!["d.png"], vec![]),
        ((3, 1), vec!["e.png"], vec!["a.png"]),
        ((3, 0), vec![], vec![]),
        ((1, 5), vec![], vec!["b.png"]),
        ((5, 5), vec![], vec!["c.png"]),
    ] {
        let taken = store.take_checks("photos", limits.0, limits.1, LEASE);
        let taken = taken.await.unwrap();
        let keys_of = |checks: &[Leased<Upload>]| -> Vec<String> {
            checks.iter().map(|check| check.item.key.clone()).collect()
        };
        assert_eq!(keys_of(&taken.signalled), signalled, "{limits:?}");
        assert_eq!(keys_of(&taken.scheduled), scheduled, "{limits:?}");
    }
}

#[tokio::test]
async fn takes_a_check_over_when_its_lease_ends() {
    let database = TestDatabase::new();
    let store = database.open().await;
    create(&store, &new_upload("a.png")).await;
    let crashed = store
        .take_checks_for(CheckReason::Schedule, "photos", 1, Duration::ZERO)
        .await
        .unwrap()
        .pop()
        .unwrap();

    let second = take_one(&store, CheckReason::Schedule).await;
    assert_eq!(second.item.id, crashed.item.id);
    assert!(!store.renew_lease(&crashed.lease, LEASE).await.unwrap());
    assert!(
        !store
            .complete_upload(
                &crashed.lease,
                &file(),
                vec![],
                vec![event(EventType::UploadCompleted)]
            )
            .await
            .unwrap()
    );
    let (upload, events) = read(&store, &second.item.id).await;
    assert_eq!(upload.status, UploadStatus::Pending);
    assert!(events.is_empty(), "no event without its state change");

    assert!(store.renew_lease(&second.lease, LEASE).await.unwrap());
    assert!(store.release_lease(&second.lease).await.unwrap());
    take_one(&store, CheckReason::Schedule).await;
}

#[tokio::test]
async fn remembers_a_signal_during_a_check() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let upload = new_upload("a.png");
    create(&store, &upload).await;
    let check = take_one(&store, CheckReason::Schedule).await;
    store.request_check("web", &upload.id).await.unwrap();
    assert!(
        take(&store, CheckReason::Signal).await.is_empty(),
        "the running check keeps its lease"
    );

    let in_an_hour = Some(Timestamp::now() + Duration::from_secs(3600));
    let postponed = store.postpone_check(&check.lease, in_an_hour);
    assert_eq!(woken_by(&store, postponed).await.1, [checks_of("photos")]);
    let check = take_one(&store, CheckReason::Signal).await;
    let postponed = store.postpone_check(&check.lease, in_an_hour);
    assert_eq!(woken_by(&store, postponed).await.1, []);
}

#[tokio::test]
async fn requests_checks_of_all_uploads_that_need_a_file() {
    let database = TestDatabase::new();
    let store = database.open().await;
    create_expired(&store, "expired.png").await;
    let in_an_hour = Timestamp::now() + Duration::from_secs(3600);
    let elsewhere = NewUpload {
        bucket: "videos".to_owned(),
        ..new_upload("elsewhere.png")
    };
    for upload in [new_upload("red flower.png"), new_upload("a.png"), elsewhere] {
        let upload = NewUpload {
            first_check_at: in_an_hour,
            ..upload
        };
        create(&store, &upload).await;
    }

    let keys = ["red flower.png", "expired.png", "elsewhere.png", "unknown"];
    let keys = || keys.map(str::to_owned).to_vec();
    store.request_checks("photos", keys()).await.unwrap();
    let checks = take(&store, CheckReason::Signal).await;
    let mut taken: Vec<_> = checks.iter().map(|check| &*check.item.key).collect();
    taken.sort_unstable();
    assert_eq!(taken, ["expired.png", "red flower.png"]);

    for check in &checks {
        let is_recorded = store
            .complete_upload(&check.lease, &file(), vec![], vec![])
            .await
            .unwrap();
        assert!(is_recorded);
    }
    store.request_checks("photos", keys()).await.unwrap();
    assert!(take(&store, CheckReason::Signal).await.is_empty());
}

/// SQLite does not say which statements a connection keeps.
#[tokio::test]
async fn keeps_the_prepared_statements_only_for_the_keys_of_one_file() {
    let database = TestDatabase::new();
    let store = database.open().await;
    if store.engine != Engine::Postgres {
        return;
    }
    for count in [
        1,
        MAX_KEYS_OF_FILE,
        MAX_KEYS_OF_FILE + 1,
        MAX_KEYS_OF_FILE + 2,
        1,
    ] {
        let keys = (0..count).map(|number| format!("{number}.png")).collect();
        store.request_checks("photos", keys).await.unwrap();
    }
    let kept = store.writer.run((), |(), connection| {
        let query = "SELECT COUNT(*) FROM pg_prepared_statements \
            WHERE statement LIKE 'UPDATE uploads SET check_requested%'";
        Box::pin(sqlx::query_scalar::<_, i64>(query).fetch_one(connection))
    });
    assert_eq!(kept.await.unwrap(), 2);
}

fn checks_of(bucket: &str) -> Worker {
    Worker::Checks {
        bucket: bucket.to_owned(),
    }
}

fn deletions_of(bucket: &str) -> Worker {
    Worker::Deletions {
        bucket: bucket.to_owned(),
    }
}

fn jobs_of(bucket: &str, class: JobClass) -> Worker {
    Worker::Jobs {
        bucket: bucket.to_owned(),
        class,
    }
}

fn all_deliveries() -> Worker {
    Worker::Deliveries(DeliveryScope::All)
}

fn deliveries_of(api_keys: &[&str]) -> DeliveryScope {
    DeliveryScope::ApiKeys(api_keys.iter().map(|&id| id.to_owned()).collect())
}

fn workers() -> [Worker; 8] {
    [
        checks_of("photos"),
        checks_of("videos"),
        jobs_of("photos", JobClass::Image),
        jobs_of("photos", JobClass::Video),
        jobs_of("videos", JobClass::Image),
        all_deliveries(),
        // Most tests use another API key.
        Worker::Deliveries(deliveries_of(&["posts"])),
        deletions_of("photos"),
    ]
}

/// Runs `change`, and returns its result with the workers that it wakes.
async fn woken_by<T>(store: &Store, change: impl Future<Output = T>) -> (T, Vec<Worker>) {
    let waiting = workers().map(|worker| {
        let wanted = store.wanted(worker.clone()).notified_owned();
        (worker, wanted)
    });
    let result = change.await;
    let woken = waiting
        .into_iter()
        .filter_map(|(worker, wanted)| wanted.now_or_never().map(|()| worker));
    (result, woken.collect())
}

#[tokio::test]
async fn wakes_the_checks_only_of_the_bucket_that_needs_one() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let upload = new_upload("a.png");
    create(&store, &upload).await;
    for (keys, woken) in [
        (vec![], vec![]),
        (vec!["unknown".to_owned()], vec![]),
        (vec!["a.png".to_owned()], vec![checks_of("photos")]),
    ] {
        let request = store.request_checks("photos", keys);
        assert_eq!(woken_by(&store, request).await.1, woken);
    }

    let request = || store.request_check("web", &upload.id);
    let (found, woken) = woken_by(&store, request()).await;
    assert!(found.unwrap().is_some());
    assert_eq!(woken, [checks_of("photos")]);

    let check = take_one(&store, CheckReason::Signal).await;
    let file = file();
    let completed = store.complete_upload(&check.lease, &file, vec![], vec![]);
    assert!(completed.await.unwrap());
    let (found, woken) = woken_by(&store, request()).await;
    assert!(found.unwrap().is_some());
    assert!(woken.is_empty(), "a completed upload needs no check");
}

#[tokio::test]
async fn wakes_the_checks_after_a_rejection_only_to_delete_the_file() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let rejection = rejection();
    for (key, deletes_file, expected) in [
        ("kept.png", false, vec![all_deliveries()]),
        (
            "deleted.png",
            true,
            vec![checks_of("photos"), all_deliveries()],
        ),
    ] {
        create(&store, &new_upload(key)).await;
        let lease = take_one(&store, CheckReason::Schedule).await.lease;
        let reject = || {
            let event = event(EventType::UploadRejected);
            store.reject_upload(&lease, &rejection, deletes_file, event)
        };
        let (is_recorded, woken) = woken_by(&store, reject()).await;
        assert!(is_recorded.unwrap());
        assert_eq!(woken, expected, "{key}");

        let (is_recorded, woken) = woken_by(&store, reject()).await;
        assert!(!is_recorded.unwrap(), "the lease has ended");
        assert!(woken.is_empty(), "{key}");
    }
}

#[tokio::test]
async fn wakes_only_the_workers_that_a_job_and_its_events_need() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let image_jobs = || jobs_of("photos", JobClass::Image);
    let (_, woken) = woken_by(&store, upload_with_jobs(&store, "a.png", &["web", "a"])).await;
    assert_eq!(woken, [image_jobs(), all_deliveries()]);

    let job = take_jobs(&store, LEASE).await.pop().unwrap();
    for (is_recorded, expected) in [(true, vec![all_deliveries()]), (false, vec![])] {
        let finished = finish(&store, &job, Err(job_error()));
        assert_eq!(woken_by(&store, finished).await, (is_recorded, expected));
    }
    for expected in [vec![image_jobs()], vec![]] {
        let retried = store.retry_job("web", &job.item.id);
        let (outcome, woken) = woken_by(&store, retried).await;
        let is_retried = matches!(outcome.unwrap(), RetryOutcome::Retried(_));
        assert_eq!((is_retried, woken), (!expected.is_empty(), expected));
    }

    let event_id = take_delivery(&store).await.unwrap().item.event_id;
    for (api_key_id, expected) in [("web", vec![all_deliveries()]), ("other", vec![])] {
        let redelivered = store.redeliver(api_key_id, &event_id);
        assert_eq!(woken_by(&store, redelivered).await.1, expected);
    }
}

#[tokio::test]
async fn takes_and_measures_only_the_events_of_the_wanted_api_keys() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let posts = Worker::Deliveries(deliveries_of(&["posts"]));
    for (api_key_id, key, expected) in [
        ("web", "a.png", vec![all_deliveries()]),
        ("posts", "b.png", vec![all_deliveries(), posts.clone()]),
        ("web", "c.png", vec![all_deliveries()]),
        ("removed", "d.png", vec![all_deliveries()]),
    ] {
        let recorded = event_of_api_key(&store, api_key_id, key);
        assert_eq!(woken_by(&store, recorded).await.1, expected, "{key}");
    }
    let pending = store.pending_events_of_api_keys().await.unwrap();
    let expected = [("posts", 1), ("removed", 1), ("web", 2)];
    let expected = expected.map(|(id, count)| (id.to_owned(), count));
    assert_eq!(pending, expected);
    let size = async |scope| {
        store
            .queue_state(&Worker::Deliveries(scope))
            .await
            .unwrap()
            .size
    };
    assert_eq!(size(deliveries_of(&["posts", "web"])).await, 3);
    assert_eq!(size(DeliveryScope::All).await, 4);

    // The third event is the oldest one.
    let mut connection = database.connect().await;
    let ages = "UPDATE events SET due_at = 7 - \
        (SELECT COUNT(*) FROM events AS older WHERE older.id <= events.id)";
    connection.execute(ages).await.unwrap();
    let take = async |scope, limit| {
        let taken = store.take_deliveries(&scope, limit, LEASE).await.unwrap();
        let mut keys = Vec::new();
        for delivery in taken {
            let key = "SELECT key FROM uploads WHERE id = \
                (SELECT upload_id FROM events WHERE id = $1)";
            let key = sqlx::query_scalar::<_, String>(key).bind(delivery.item.event_id);
            keys.push(key.fetch_one(&store.reader).await.unwrap());
        }
        keys.sort();
        keys
    };
    let both = deliveries_of(&["posts", "web"]);
    assert_eq!(take(both.clone(), 1).await, ["c.png"]);
    assert_eq!(take(deliveries_of(&["posts"]), 10).await, ["b.png"]);
    assert_eq!(take(both, 10).await, ["a.png"]);
    assert_eq!(take(DeliveryScope::All, 10).await, ["d.png"]);
}

#[tokio::test]
async fn wakes_the_webhook_of_the_api_key_for_every_event() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let deliveries = || {
        let posts = Worker::Deliveries(deliveries_of(&["posts"]));
        [all_deliveries(), posts]
    };
    let delete = async |id: &str| {
        let deleted = store.delete_upload("posts", id, LEASE, upload_event).await;
        assert!(deleted.unwrap().is_some());
    };
    let upload = |key| NewUpload {
        api_key_id: "posts".to_owned(),
        ..new_upload(key)
    };
    let completed = upload("a.png");
    create(&store, &completed).await;
    let lease = take_one(&store, CheckReason::Schedule).await.lease;
    let (file, jobs) = (file(), vec![new_job("web")]);
    let recorded = store.complete_upload(&lease, &file, jobs, vec![]);
    assert!(recorded.await.unwrap());
    let job = take_job(&store).await;
    let (_, woken) = woken_by(&store, finish(&store, &job, Ok(vec![]))).await;
    assert_eq!(woken, deliveries());

    delete(&completed.id).await;
    let lease = take_deletion(&store).await.unwrap().lease;
    let event = Some(event(EventType::UploadDeleted));
    let (_, woken) = woken_by(&store, store.end_deletion(&lease, event, None, LEASE)).await;
    assert_eq!(woken, deliveries());

    let last_try = take_delivery(&store).await.unwrap();
    let redelivered = store.redeliver("posts", &last_try.item.event_id);
    assert_eq!(woken_by(&store, redelivered).await.1, deliveries());
    let undelivered = store.record_undelivered(&last_try.lease, "status 500".to_owned(), None);
    assert_eq!(woken_by(&store, undelivered).await.1, deliveries());

    let cancelled = upload("b.png");
    create(&store, &cancelled).await;
    let (_, woken) = woken_by(&store, delete(&cancelled.id)).await;
    assert_eq!(woken[1..], deliveries());
}

/// Creates an upload of the API key that completes with an event.
async fn event_of_api_key(store: &Store, api_key_id: &str, key: &str) -> String {
    let upload = NewUpload {
        api_key_id: api_key_id.to_owned(),
        ..new_upload(key)
    };
    create(store, &upload).await;
    let lease = take_one(store, CheckReason::Schedule).await.lease;
    let events = vec![event(EventType::UploadCompleted)];
    let file = file();
    let completed = store.complete_upload(&lease, &file, vec![], events);
    assert!(completed.await.unwrap());
    upload.id
}

#[tokio::test]
async fn finds_the_api_keys_of_events_from_an_older_version() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let delivered_id = event_of_api_key(&store, "web", "a.png").await;
    let delivered = take_delivery(&store).await.unwrap();
    assert!(store.record_delivered(&delivered.lease).await.unwrap());
    event_of_api_key(&store, "web", "b.png").await;
    let restore_schema = match store.engine {
        Engine::Sqlite => {
            "DROP TRIGGER event_is_recorded; DROP TRIGGER event_is_due; \
             DROP INDEX events_api_key_queue; DROP INDEX events_list"
        }
        Engine::Postgres => "DROP FUNCTION set_event_api_key CASCADE",
    };
    store.close().await;
    let mut connection = database.connect().await;
    for change in [
        restore_schema,
        "ALTER TABLE events DROP COLUMN api_key_id",
        "DELETE FROM _sqlx_migrations WHERE version = 3",
    ] {
        connection.execute(change).await.unwrap();
    }

    let store = database.open().await;
    let [web, other] = [deliveries_of(&["web"]), deliveries_of(&["other"])];
    let take = async |scope| store.take_deliveries(scope, 10, LEASE).await.unwrap().len();
    assert_eq!((take(&other).await, take(&web).await), (0, 1));
    let redelivered = store.redeliver("web", &delivered.item.event_id).await;
    assert!(redelivered.unwrap().is_some());
    assert_eq!((take(&other).await, take(&web).await), (0, 1));

    // As an older node records it.
    let insert = "INSERT INTO events (id, upload_id, type, payload, status, tries, due_at, \
        created_at) VALUES ('evt_old', $1, 'upload.deleted', '{}', 'pending', 0, 1, 1)";
    let inserted = sqlx::query(insert).bind(delivered_id);
    inserted.execute(&mut connection).await.unwrap();
    assert_eq!((take(&other).await, take(&web).await), (0, 1));
}

/// However many events wait for other webhooks.
#[tokio::test]
async fn finds_the_events_of_an_api_key_through_the_index() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let take = take_deliveries(store.engine, &deliveries_of(&["web", "posts"]));
    let plan = query_plan(&store, &take).await;
    let expected: &[_] = match store.engine {
        Engine::Sqlite => &["INDEX events_api_key_queue (api_key_id=? AND <expr><?)"],
        Engine::Postgres => &[
            "Index Scan using events_api_key_queue",
            "((api_key_id = \"*VALUES*\".column1) AND ((due_at + 0) <= $1))",
        ],
    };
    assert!(expected.iter().all(|part| plan.contains(part)), "{plan}");
    let others = ["SCAN events", "events_queue", "Seq Scan", "Filter"];
    assert!(!others.iter().any(|part| plan.contains(part)), "{plan}");
}

#[tokio::test]
async fn finds_the_uploads_of_keys_through_the_index() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let plan = query_plan(&store, &format!("{REQUEST_CHECK} {}", of_keys(2))).await;
    let expected: &[_] = match store.engine {
        Engine::Sqlite => &["INDEX uploads_held_key (bucket=? AND key=?)"],
        Engine::Postgres => &["uploads_held_key", "((bucket = $2) AND (key = ANY ("],
    };
    assert!(expected.iter().all(|part| plan.contains(part)), "{plan}");
    assert!(!plan.contains("SCAN uploads"), "{plan}");
}

#[tokio::test]
async fn completes_an_expired_upload_after_a_late_signal() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let upload = new_upload("a.png");
    create(&store, &upload).await;
    let check = take_one(&store, CheckReason::Schedule).await;
    store
        .expire_upload(&check.lease, event(EventType::UploadExpired))
        .await
        .unwrap();
    assert!(take(&store, CheckReason::Schedule).await.is_empty());

    store.request_check("web", &upload.id).await.unwrap();
    let check = take_one(&store, CheckReason::Signal).await;
    store
        .complete_upload(
            &check.lease,
            &file(),
            vec![],
            vec![
                event(EventType::UploadCompleted),
                event(EventType::FileReady),
            ],
        )
        .await
        .unwrap();

    let (completed, events) = read(&store, &upload.id).await;
    assert_eq!(completed.status, UploadStatus::Completed);
    assert_eq!(completed.file, Some(file()));
    let kinds: Vec<_> = events.iter().map(|event| event.kind.as_str()).collect();
    assert_eq!(kinds, ["upload.expired", "upload.completed", "file.ready"]);
    store.request_check("web", &upload.id).await.unwrap();
    assert!(take(&store, CheckReason::Signal).await.is_empty());
}

#[tokio::test]
async fn counts_the_checks_that_got_no_answer() {
    let database = TestDatabase::new();
    let store = database.open().await;
    create(&store, &new_upload("a.png")).await;
    let now = Some(Timestamp::now());
    for tries in 1..=3 {
        let check = take_one(&store, CheckReason::Schedule).await;
        assert_eq!(check.item.tries, tries);
        store.retry_check(&check.lease, now).await.unwrap();
    }
    let check = take_one(&store, CheckReason::Schedule).await;
    store.postpone_check(&check.lease, now).await.unwrap();
    let check = take_one(&store, CheckReason::Schedule).await;
    assert_eq!(check.item.tries, 1);
}

#[tokio::test]
async fn counts_the_unfinished_uploads_of_each_bucket() {
    let database = TestDatabase::new();
    let store = database.open().await;
    create_expired(&store, "expired.png").await;
    for (bucket, key) in [
        ("photos", "a.png"),
        ("photos", "b.png"),
        ("videos", "c.png"),
    ] {
        let upload = NewUpload {
            bucket: bucket.to_owned(),
            ..new_upload(key)
        };
        create(&store, &upload).await;
    }
    let unfinished = store.unfinished_uploads().await.unwrap();
    assert_eq!(
        unfinished,
        [("photos".to_owned(), 2), ("videos".to_owned(), 1)]
    );
}

#[tokio::test]
async fn a_busy_node_leaves_turns_to_another() {
    const QUIET_WRITES: usize = 50;
    let database = TestDatabase::new();
    let [busy, quiet] = [database.open().await, database.open().await];
    let busy_writes = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&busy_writes);
    let load = tokio::spawn(async move {
        let writers = (0..64).map(|number| {
            let (busy, count) = (&busy, &count);
            async move {
                let upload = new_upload(&format!("{number}.png"));
                create(busy, &upload).await;
                loop {
                    busy.request_check("web", &upload.id).await.unwrap();
                    count.fetch_add(1, Ordering::Relaxed);
                }
            }
        });
        futures_util::future::join_all(writers).await;
    });
    for number in 0..QUIET_WRITES {
        create(&quiet, &new_upload(&format!("quiet-{number}.png"))).await;
    }
    load.abort();
    // About 200 with a pause between turns, and thousands without. A limit for the time would
    // depend on what else the machine does.
    let ratio = busy_writes.load(Ordering::Relaxed) / QUIET_WRITES;
    assert!(ratio < 1000, "{ratio} busy writes for each quiet one");
}

async fn upload_with_event(store: &Store) -> String {
    let upload = new_upload("a.png");
    create(store, &upload).await;
    let check = take_one(store, CheckReason::Schedule).await;
    store
        .complete_upload(
            &check.lease,
            &file(),
            vec![],
            vec![event(EventType::UploadCompleted)],
        )
        .await
        .unwrap();
    upload.id
}

#[tokio::test]
async fn delivers_an_event_until_it_is_accepted() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let upload_id = upload_with_event(&store).await;

    let first = take_delivery(&store).await.unwrap();
    assert_eq!(first.item.tries, 1);
    assert_eq!(first.item.traceparent.as_deref(), Some("00-trace-span-01"));
    assert!(take_delivery(&store).await.is_none());
    store
        .record_undelivered(
            &first.lease,
            "status 500".to_owned(),
            Some(Timestamp::now()),
        )
        .await
        .unwrap();

    let second = take_delivery(&store).await.unwrap();
    assert_eq!(second.item.tries, 2);
    store
        .record_undelivered(&second.lease, "status 500".to_owned(), None)
        .await
        .unwrap();
    let failed = &read(&store, &upload_id).await.1[0];
    assert_eq!(failed.status, EventStatus::Failed);
    assert_eq!(failed.last_error.as_deref(), Some("status 500"));
    assert!(take_delivery(&store).await.is_none());

    store.redeliver("web", &failed.id).await.unwrap().unwrap();
    let third = take_delivery(&store).await.unwrap();
    assert_eq!(third.item.tries, 1);
    store.record_delivered(&third.lease).await.unwrap();
    let delivered = &read(&store, &upload_id).await.1[0];
    assert_eq!(delivered.status, EventStatus::Delivered);
    assert_eq!(delivered.last_error, None);
    assert!(take_delivery(&store).await.is_none());
}

#[tokio::test]
async fn redelivers_only_events_of_the_same_api_key() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let upload_id = upload_with_event(&store).await;
    let event_id = &read(&store, &upload_id).await.1[0].id;
    assert!(store.redeliver("other", event_id).await.unwrap().is_none());
}

#[tokio::test]
async fn survives_a_write_the_database_refuses() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let refused = store.writer.run((), |(), connection| {
        Box::pin(async move {
            sqlx::query("INSERT INTO uploads (id) VALUES ('incomplete')")
                .execute(connection)
                .await
        })
    });
    let writes: Vec<_> = (0..20)
        .map(|number| new_upload(&format!("{number}.png")))
        .collect();
    let accepted =
        futures_util::future::join_all(writes.iter().map(|upload| create(&store, upload)));

    let (refused, accepted) = tokio::join!(refused, accepted);
    assert!(refused.is_err());
    assert!(
        accepted
            .iter()
            .all(|outcome| matches!(outcome, CreateOutcome::Created(_)))
    );
}

#[tokio::test]
async fn splits_checks_between_concurrent_takers() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let uploads: Vec<_> = (0..40)
        .map(|number| new_upload(&format!("{number}.png")))
        .collect();
    futures_util::future::join_all(uploads.iter().map(|upload| create(&store, upload))).await;

    let other_node = database.open().await;
    let takers = [&store, &other_node, &store, &other_node]
        .map(|node| async move { take(node, CheckReason::Schedule).await });
    let taken = futures_util::future::join_all(takers).await;
    let mut ids: Vec<_> = taken
        .iter()
        .flatten()
        .map(|check| check.item.id.clone())
        .collect();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids.len(), 40);

    let count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM uploads WHERE lease_token IS NOT NULL")
            .fetch_one(&store.reader)
            .await
            .unwrap();
    assert_eq!(count, 40);
}

#[tokio::test]
async fn keeps_a_redelivery_requested_during_the_last_try() {
    let database = TestDatabase::new();
    let store = database.open().await;
    upload_with_event(&store).await;
    let last_try = take_delivery(&store).await.unwrap();
    store
        .redeliver("web", &last_try.item.event_id)
        .await
        .unwrap();
    let undelivered = store.record_undelivered(&last_try.lease, "status 500".to_owned(), None);
    let (is_recorded, woken) = woken_by(&store, undelivered).await;
    assert!(is_recorded.unwrap());
    assert_eq!(woken, [all_deliveries()]);

    let next_try = take_delivery(&store).await.unwrap();
    assert_eq!(next_try.item.tries, 1);
    let undelivered = store.record_undelivered(&next_try.lease, "status 500".to_owned(), None);
    let (is_recorded, woken) = woken_by(&store, undelivered).await;
    assert!(is_recorded.unwrap());
    assert_eq!(woken, []);
}

#[tokio::test]
async fn a_try_that_succeeds_fulfils_a_redelivery() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let upload_id = upload_with_event(&store).await;
    let delivery = take_delivery(&store).await.unwrap();
    let event_id = &delivery.item.event_id;
    store.redeliver("web", event_id).await.unwrap();
    store.record_delivered(&delivery.lease).await.unwrap();

    assert!(take_delivery(&store).await.is_none());
    let event = &read(&store, &upload_id).await.1[0];
    assert_eq!((event.status, event.tries), (EventStatus::Delivered, 1));
}

#[tokio::test]
async fn ignores_a_signal_during_the_final_check() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let upload = new_upload("a.png");
    create(&store, &upload).await;
    let check = take_one(&store, CheckReason::Schedule).await;
    store.request_check("web", &upload.id).await.unwrap();
    store
        .complete_upload(&check.lease, &file(), vec![], vec![])
        .await
        .unwrap();
    assert!(take(&store, CheckReason::Signal).await.is_empty());
    assert!(take(&store, CheckReason::Schedule).await.is_empty());
}

/// Completes a new upload with jobs of these names, and returns its ID.
async fn upload_with_jobs(store: &Store, key: &str, names: &[&str]) -> String {
    let upload = new_upload(key);
    create(store, &upload).await;
    let check = take_one(store, CheckReason::Schedule).await;
    let jobs = names.iter().map(|name| new_job(name)).collect();
    let events = vec![event(EventType::UploadCompleted)];
    let is_completed = store
        .complete_upload(&check.lease, &file(), jobs, events)
        .await
        .unwrap();
    assert!(is_completed);
    upload.id
}

async fn take_jobs(store: &Store, lease_duration: Duration) -> Vec<Leased<JobWork>> {
    store
        .take_jobs("photos", JobClass::Image, 10, lease_duration)
        .await
        .unwrap()
}

async fn take_job(store: &Store) -> Leased<JobWork> {
    let mut taken = take_jobs(store, LEASE).await;
    assert_eq!(taken.len(), 1);
    taken.pop().unwrap()
}

fn output() -> Output {
    Output {
        key: "a.png.outputs/web/file.webp".to_owned(),
        content_type: "image/webp".to_owned(),
        size: 7,
        width: Some(4),
        height: Some(3),
        duration_seconds: None,
    }
}

fn job_error() -> JobError {
    JobError {
        code: "invalid_file".to_owned(),
        message: "not an image".to_owned(),
    }
}

async fn finish(
    store: &Store,
    job: &Leased<JobWork>,
    result: Result<Vec<Output>, JobError>,
) -> bool {
    store
        .finish_job(&job.lease, result, None, job_events)
        .await
        .unwrap()
}

async fn jobs_and_events(store: &Store, upload_id: &str) -> (Vec<Job>, Vec<String>) {
    let details = store.upload("web", upload_id).await.unwrap().unwrap();
    let kinds = details.events.into_iter().map(|event| event.kind);
    (details.jobs, kinds.collect())
}

#[tokio::test]
async fn creates_the_jobs_with_the_completed_upload() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let upload_id = upload_with_jobs(&store, "a.png", &["web", "original", "a"]).await;

    let (jobs, _) = jobs_and_events(&store, &upload_id).await;
    let names: Vec<_> = jobs.iter().map(|job| job.name.as_str()).collect();
    assert_eq!(
        names,
        ["web", "original", "a"],
        "in the order of the recipe"
    );
    assert!(jobs.iter().all(|job| job.kind == "convert"
        && job.status == JobStatus::Pending
        && job.attempts == 0
        && job.outputs.is_empty()));
    let taken = take_jobs(&store, LEASE).await;
    assert_eq!(taken.len(), 3);
    assert!(taken.iter().all(|job| job.item.upload.id == upload_id
        && job.item.upload.file == Some(file())
        && job.item.spec == Some(new_job("web").spec)));
}

#[tokio::test]
async fn creates_no_jobs_when_the_lease_on_the_check_was_lost() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let upload = new_upload("a.png");
    create(&store, &upload).await;
    let check = take_one(&store, CheckReason::Schedule).await;
    store.release_lease(&check.lease).await.unwrap();
    let is_completed = store
        .complete_upload(&check.lease, &file(), vec![new_job("web")], vec![])
        .await
        .unwrap();
    assert!(!is_completed);
    assert!(take_jobs(&store, LEASE).await.is_empty());
}

#[tokio::test]
async fn gives_an_attempt_back_unless_it_counts() {
    let database = TestDatabase::new();
    let store = database.open().await;
    upload_with_jobs(&store, "a.png", &["web"]).await;
    let now = Timestamp::now();
    for (counts_attempt, next_attempts) in [(false, 1), (true, 2), (false, 2)] {
        let job = take_job(&store).await;
        let postponed = store.postpone_job(&job.lease, now, counts_attempt);
        assert!(postponed.await.unwrap());
        let job = take_job(&store).await;
        assert_eq!(job.item.attempts, next_attempts);
        assert_eq!(job.item.blocked_since.is_some(), !counts_attempt);
        assert!(store.release_lease(&job.lease).await.unwrap());
        assert!(!store.release_lease(&job.lease).await.unwrap());

        let blocked_since = job.item.blocked_since;
        let job = take_job(&store).await;
        assert_eq!(job.item.attempts, next_attempts);
        assert_eq!(job.item.blocked_since, blocked_since, "not a failure");
        assert!(store.release_lease(&job.lease).await.unwrap());
    }

    let job = take_job(&store).await;
    let blocked_since = job.item.blocked_since;
    assert!(store.postpone_job(&job.lease, now, false).await.unwrap());
    let job = take_job(&store).await;
    assert_eq!(job.item.blocked_since, blocked_since, "it goes on");
    let in_an_hour = now + Duration::from_secs(3600);
    let postponed = store.postpone_job(&job.lease, in_an_hour, true);
    assert!(postponed.await.unwrap());
    assert!(take_jobs(&store, LEASE).await.is_empty());
}

#[tokio::test]
async fn records_a_result_with_the_media_details_and_events() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let upload_id = upload_with_jobs(&store, "a.png", &["first", "second"]).await;
    // A newer version may keep more about a file.
    store
        .reader
        .execute(r#"UPDATE uploads SET file = REPLACE(file, '{"', '{"colors":3,"')"#)
        .await
        .unwrap();
    let mut taken = take_jobs(&store, LEASE).await;
    taken.sort_by(|a, b| a.item.name.cmp(&b.item.name));
    let media = Media {
        width: Some(4),
        height: Some(3),
        ..Media::default()
    };
    let result = Ok(vec![output()]);
    let finished = store.finish_job(&taken[0].lease, result, Some(media.clone()), job_events);
    assert!(finished.await.unwrap());
    assert!(finish(&store, &taken[1], Err(job_error())).await);

    let details = store.upload("web", &upload_id).await.unwrap().unwrap();
    assert_eq!(details.upload.file.unwrap().media, Some(media));
    let [first, second] = &details.jobs[..] else {
        panic!("{:?}", details.jobs);
    };
    assert_eq!(first.status, JobStatus::Completed);
    assert_eq!(first.outputs, [output()]);
    assert_eq!(second.status, JobStatus::Failed);
    assert_eq!(second.error, Some(job_error()));
    assert!(first.finished_at.is_some() && second.finished_at.is_some());
    let kinds: Vec<_> = details.events.iter().map(|e| e.kind.as_str()).collect();
    assert_eq!(
        kinds,
        [
            "upload.completed",
            "job.completed",
            "job.failed",
            "file.ready"
        ]
    );
    let payload: String =
        sqlx::query_scalar("SELECT payload FROM events WHERE type = 'file.ready'")
            .fetch_one(&store.reader)
            .await
            .unwrap();
    let payload: serde_json::Value = serde_json::from_str(&payload).unwrap();
    let data = &payload["data"];
    assert_eq!(data["file"]["media"]["width"], 4);
    assert_eq!(data["jobs"][0]["status"], "completed");
    assert_eq!(data["jobs"][1]["attempts"], 1);
    let file: String = sqlx::query_scalar("SELECT file FROM uploads")
        .fetch_one(&store.reader)
        .await
        .unwrap();
    assert!(file.contains(r#""colors":3"#), "{file}");
}

#[tokio::test]
async fn records_only_one_result_when_a_lease_was_lost() {
    let database = TestDatabase::new();
    let nodes = [database.open().await, database.open().await];
    let upload_id = upload_with_jobs(&nodes[0], "a.png", &["web"]).await;
    let slow = take_jobs(&nodes[0], Duration::ZERO).await.pop().unwrap();
    let second = take_job(&nodes[1]).await;

    assert!(!nodes[0].renew_lease(&slow.lease, LEASE).await.unwrap());
    assert!(!nodes[0].release_lease(&slow.lease).await.unwrap());
    let now = Timestamp::now();
    let postponed = nodes[0].postpone_job(&slow.lease, now, false);
    assert!(!postponed.await.unwrap());
    assert!(!finish(&nodes[0], &slow, Err(job_error())).await);
    assert!(finish(&nodes[1], &second, Ok(vec![output()])).await);
    assert!(!finish(&nodes[0], &slow, Err(job_error())).await);
    assert!(!finish(&nodes[1], &second, Ok(vec![])).await);

    let (jobs, events) = jobs_and_events(&nodes[0], &upload_id).await;
    assert_eq!(jobs[0].status, JobStatus::Completed);
    assert_eq!((jobs[0].attempts, jobs[0].outputs.len()), (2, 1));
    assert_eq!(events, ["upload.completed", "job.completed", "file.ready"]);
    assert!(take_jobs(&nodes[0], LEASE).await.is_empty());
}

#[tokio::test]
async fn reports_the_file_ready_once_when_its_last_jobs_end_together() {
    let database = TestDatabase::new();
    let nodes = [database.open().await, database.open().await];
    for round in 0..20 {
        let upload_id =
            upload_with_jobs(&nodes[0], &format!("{round}.png"), &["a", "b", "c", "d"]).await;
        let taken = take_jobs(&nodes[0], LEASE).await;
        let results = taken.iter().enumerate().map(|(number, job)| {
            let result = (number % 2 == 0).then(Vec::new).ok_or_else(job_error);
            finish(&nodes[number % 2], job, result)
        });
        let recorded = futures_util::future::join_all(results).await;
        assert_eq!(recorded, [true; 4]);

        let (_, events) = jobs_and_events(&nodes[1], &upload_id).await;
        assert_eq!(events.len(), 1 + 4 + 1, "{events:?}");
        assert_eq!(events.last().unwrap(), "file.ready");
    }
}

#[tokio::test]
async fn retries_only_a_failed_job_of_the_same_api_key() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let upload_id = upload_with_jobs(&store, "a.png", &["web"]).await;
    let job = take_job(&store).await;
    let id = &job.lease.id;
    let retry = async |api_key| store.retry_job(api_key, id).await.unwrap();
    assert!(matches!(retry("web").await, RetryOutcome::NotFailed));

    assert!(finish(&store, &job, Err(job_error())).await);
    assert!(matches!(retry("other").await, RetryOutcome::NotFound));
    assert!(matches!(
        store.retry_job("web", "job_unknown").await.unwrap(),
        RetryOutcome::NotFound
    ));
    let outcomes = tokio::join!(retry("web"), retry("web"));
    let (RetryOutcome::Retried(retried), RetryOutcome::NotFailed) = outcomes else {
        panic!("{outcomes:?}");
    };
    assert_eq!(retried.status, JobStatus::Pending);
    assert_eq!((retried.attempts, &retried.error), (0, &None));
    assert_eq!(retried.finished_at, None);

    let again = take_job(&store).await;
    assert_eq!(again.item.attempts, 1);
    assert!(finish(&store, &again, Ok(vec![output()])).await);
    let (_, events) = jobs_and_events(&store, &upload_id).await;
    assert_eq!(
        events[1..],
        ["job.failed", "file.ready", "job.completed", "file.ready"]
    );
    assert!(matches!(retry("web").await, RetryOutcome::NotFailed));
}

#[tokio::test]
async fn works_next_to_jobs_of_a_newer_version() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let upload_id = upload_with_jobs(&store, "a.png", &["new", "old", "other"]).await;
    for change in [
        r#"UPDATE jobs SET spec = '{"kind":"hls","height":720}' WHERE name = 'new'"#,
        "UPDATE jobs SET class = 'video' WHERE name = 'other'",
    ] {
        store.reader.execute(change).await.unwrap();
    }
    let mut taken = take_jobs(&store, LEASE).await;
    taken.sort_by(|a, b| a.item.name.cmp(&b.item.name));
    let read: Vec<_> = taken
        .iter()
        .map(|job| (job.item.kind.as_str(), job.item.spec.is_some()))
        .collect();
    assert_eq!(read, [("hls", false), ("convert", true)]);

    let (jobs, _) = jobs_and_events(&store, &upload_id).await;
    assert_eq!(jobs[0].kind, "hls");
}

#[tokio::test]
async fn takes_the_jobs_of_one_bucket_the_longest_waiting_first() {
    let database = TestDatabase::new();
    let store = database.open().await;
    for key in ["a.png", "b.png", "c.png"] {
        upload_with_jobs(&store, key, &["web"]).await;
    }
    for change in [
        "UPDATE jobs SET due_at = due_at - 1000 WHERE upload_id = \
         (SELECT id FROM uploads WHERE key = 'b.png')",
        "UPDATE jobs SET bucket = 'videos' WHERE upload_id = \
         (SELECT id FROM uploads WHERE key = 'c.png')",
    ] {
        store.reader.execute(change).await.unwrap();
    }
    for expected in ["b.png", "a.png"] {
        let taken = store.take_jobs("photos", JobClass::Image, 1, LEASE);
        let taken = taken.await.unwrap();
        assert_eq!(taken[0].item.upload.key, expected);
    }
    assert!(take_jobs(&store, LEASE).await.is_empty());
}

#[tokio::test]
async fn takes_each_job_with_its_own_upload() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let mut expected = Vec::new();
    for key in ["a.png", "b.png"] {
        let upload_id = upload_with_jobs(&store, key, &["web", "small"]).await;
        let (jobs, _) = jobs_and_events(&store, &upload_id).await;
        expected.extend(jobs.into_iter().map(|job| (job.id, upload_id.clone())));
    }
    let taken = take_jobs(&store, LEASE).await.into_iter();
    let mut taken: Vec<_> = taken.map(|job| (job.item.id, job.item.upload.id)).collect();
    taken.sort();
    expected.sort();
    assert_eq!(taken, expected);
}

#[tokio::test]
async fn counts_an_upload_with_waiting_jobs_as_unfinished_once() {
    let database = TestDatabase::new();
    let store = database.open().await;
    upload_with_jobs(&store, "a.png", &["web", "small"]).await;
    let unfinished = async || store.unfinished_uploads().await.unwrap();
    assert_eq!(unfinished().await, [("photos".to_owned(), 1)]);
    for job in take_jobs(&store, LEASE).await {
        assert!(finish(&store, &job, Ok(vec![])).await);
    }
    assert!(unfinished().await.is_empty());
}

#[tokio::test]
async fn finds_due_checks_through_the_index() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let plan = query_plan(&store, DUE_CHECKS).await;
    let expected: &[_] = match store.engine {
        Engine::Sqlite => {
            &["INDEX uploads_check_queue (bucket=? AND check_requested=? AND due_at<?)"]
        }
        Engine::Postgres => &[
            "((bucket = $1) AND (check_requested = 1) AND (due_at <= $2))",
            "((bucket = $1) AND (check_requested = 0) AND (due_at <= $2))",
        ],
    };
    assert!(expected.iter().all(|part| plan.contains(part)), "{plan}");
    let others = ["SCAN uploads", "Seq Scan"];
    assert!(!others.iter().any(|part| plan.contains(part)), "{plan}");
}

#[tokio::test]
async fn finds_due_jobs_through_the_index() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let plan = query_plan(&store, TAKE_JOBS).await;
    let expected: &[_] = match store.engine {
        Engine::Sqlite => &["INDEX jobs_queue (bucket=? AND class=? AND due_at<?)"],
        Engine::Postgres => &[
            "jobs_queue",
            "((bucket = $3) AND (class = $4) AND (due_at <= $5))",
        ],
    };
    assert!(expected.iter().all(|part| plan.contains(part)), "{plan}");
    let others = ["SCAN", "TEMP", "Seq Scan", "Sort"];
    assert!(!others.iter().any(|part| plan.contains(part)), "{plan}");
}

async fn delete(store: &Store, id: &str) -> DeletedUpload {
    store.delete(id).await
}

async fn take_deletion(store: &Store) -> Option<Leased<Deletion>> {
    let taken = store.take_deletions("photos", 10, LEASE).await;
    let mut taken = taken.unwrap();
    assert!(taken.len() <= 1);
    taken.pop()
}

fn kinds(events: Vec<Event>) -> Vec<String> {
    events.into_iter().map(|event| event.kind).collect()
}

#[tokio::test]
async fn cancels_a_waiting_upload_and_frees_its_place() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let upload = new_upload("a.png");
    create(&store, &upload).await;
    let (deleted, woken) = woken_by(&store, delete(&store, &upload.id)).await;
    assert_eq!(woken, [checks_of("photos"), all_deliveries()]);
    assert!(!deleted.is_done);
    let cancelled = deleted.upload;
    assert_eq!(cancelled.status, UploadStatus::Rejected);
    assert_eq!(cancelled.rejection.unwrap().code, "cancelled");
    assert!(cancelled.deleted_at.is_some());
    assert_eq!(cancelled.finished_at, cancelled.deleted_at);

    let only_one = WaitingLimits {
        per_api_key: 1,
        per_owner: 1,
    };
    let other = store.create_upload(new_upload("b.png"), only_one).await;
    assert!(matches!(other.unwrap(), CreateOutcome::Created(_)));
    let second = second_upload("a.png");
    assert!(matches!(
        create(&store, &second).await,
        CreateOutcome::KeyTaken
    ));

    // A signal does not bring it back, and repeating the request changes nothing.
    store.request_check("web", &upload.id).await.unwrap();
    let (repeated, woken) = woken_by(&store, delete(&store, &upload.id)).await;
    assert!(woken.is_empty());
    assert!(!repeated.is_done);
    assert_eq!(repeated.upload.deleted_at, cancelled.deleted_at);
    let deletion = take_one(&store, CheckReason::Signal).await;
    assert_eq!(deletion.item.status, UploadStatus::Rejected);
    let recorded = store.record_file_deleted(&deletion.lease, Some(Timestamp::now()));
    assert!(recorded.await.unwrap());
    assert!(delete(&store, &upload.id).await.is_done);
    let (_, events) = read(&store, &upload.id).await;
    assert_eq!(kinds(events), ["upload.rejected"]);
    assert!(matches!(
        create(&store, &second).await,
        CreateOutcome::Created(_)
    ));
}

#[tokio::test]
async fn a_running_check_cannot_complete_a_cancelled_upload() {
    let database = TestDatabase::new();
    let nodes = [database.open().await, database.open().await];
    let upload = new_upload("a.png");
    create(&nodes[0], &upload).await;
    let lease_duration = Duration::from_millis(300);
    let check = nodes[0].take_checks("photos", 1, 1, lease_duration).await;
    let check = check.unwrap().scheduled.pop().unwrap();
    delete(&nodes[1], &upload.id).await;

    let events = vec![event(EventType::UploadCompleted)];
    let file = file();
    let completed = nodes[0].complete_upload(&check.lease, &file, vec![], events);
    assert!(!completed.await.unwrap());
    let renewed = nodes[0].renew_lease(&check.lease, LEASE);
    assert!(!renewed.await.unwrap());
    // It may be joining the parts, so its lease has to end first.
    assert!(take(&nodes[1], CheckReason::Signal).await.is_empty());
    tokio::time::sleep(lease_duration).await;
    take_one(&nodes[1], CheckReason::Signal).await;
}

/// The file that is at its key now was not there when it expired.
#[tokio::test]
async fn cancels_an_expired_upload_without_deleting_a_file() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let id = create_expired(&store, "a.png").await;
    let other_id = create_expired(&store, "b.png").await;
    create(&store, &second_upload("b.png")).await;
    take_one(&store, CheckReason::Schedule).await;
    // A signal has started a check of the first one.
    store.request_check("web", &id).await.unwrap();
    let check = take_one(&store, CheckReason::Signal).await;
    store.request_check("web", &id).await.unwrap();

    // The key of the other one has passed to a newer upload.
    for id in [&id, &other_id] {
        let (deleted, woken) = woken_by(&store, delete(&store, id)).await;
        assert!(deleted.is_done);
        assert_eq!(woken, [all_deliveries()]);
        assert_eq!(deleted.upload.status, UploadStatus::Rejected);
        assert_eq!(deleted.upload.rejection.unwrap().code, "cancelled");
        assert_eq!(deleted.upload.finished_at, deleted.upload.deleted_at);
        store.request_check("web", id).await.unwrap();
        assert!(delete(&store, id).await.is_done);
        let (_, events) = read(&store, id).await;
        assert_eq!(kinds(events), ["upload.expired", "upload.rejected"]);
    }
    let events = vec![event(EventType::UploadCompleted)];
    let file = file();
    let completed = store.complete_upload(&check.lease, &file, vec![], events);
    assert!(!completed.await.unwrap());
    assert!(take(&store, CheckReason::Signal).await.is_empty());
    let next = create(&store, &second_upload_of("a.png", "third")).await;
    assert!(matches!(next, CreateOutcome::Created(_)));
}

/// Its file was moved away, so the key was free.
#[tokio::test]
async fn deletes_no_file_of_a_newer_upload() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let upload = new_upload("a.png");
    create(&store, &upload).await;
    let check = take_one(&store, CheckReason::Schedule).await;
    let rejection = rejection();
    let rejected = event(EventType::UploadRejected);
    let rejected = store.reject_upload(&check.lease, &rejection, false, rejected);
    assert!(rejected.await.unwrap());
    let next = create(&store, &second_upload("a.png")).await;
    assert!(matches!(next, CreateOutcome::Created(_)));

    let deleted = delete(&store, &upload.id).await;
    assert!(deleted.is_done);
    assert!(deleted.upload.deleted_at.is_some());
    assert_eq!(deleted.upload.rejection, Some(rejection));
    assert!(take(&store, CheckReason::Signal).await.is_empty());
}

#[tokio::test]
async fn deletes_a_rejected_file_that_was_kept() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let upload = new_upload("a.png");
    create(&store, &upload).await;
    let check = take_one(&store, CheckReason::Schedule).await;
    let rejection = rejection();
    let rejected = event(EventType::UploadRejected);
    let rejected = store.reject_upload(&check.lease, &rejection, false, rejected);
    assert!(rejected.await.unwrap());

    let finished_at = read(&store, &upload.id).await.0.finished_at;
    let deleted = delete(&store, &upload.id).await;
    assert!(!deleted.is_done);
    assert_eq!(deleted.upload.rejection, Some(rejection));
    assert_eq!(deleted.upload.finished_at, finished_at);
    let deletion = take_one(&store, CheckReason::Signal).await;
    assert!(deletion.item.deleted_at.is_some());
    let recorded = store.record_file_deleted(&deletion.lease, None);
    assert!(recorded.await.unwrap());
    assert!(delete(&store, &upload.id).await.is_done);
    let (_, events) = read(&store, &upload.id).await;
    assert_eq!(kinds(events), ["upload.rejected"]);
}

/// The first deletion is still to come, or only the second one.
#[tokio::test]
async fn leaves_the_deletion_of_a_rejected_file_as_it_is() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let upload = new_upload("a.png");
    create(&store, &upload).await;
    let check = take_one(&store, CheckReason::Schedule).await;
    let rejection = rejection();
    let rejected = event(EventType::UploadRejected);
    let rejected = store.reject_upload(&check.lease, &rejection, true, rejected);
    assert!(rejected.await.unwrap());

    let deletion = take_one(&store, CheckReason::Signal).await;
    let deleted = delete(&store, &upload.id).await;
    assert!(!deleted.is_done);
    assert!(deleted.upload.deleted_at.is_some());
    let next = Some(Timestamp::now());
    let recorded = store.record_file_deleted(&deletion.lease, next);
    assert!(recorded.await.unwrap(), "it keeps its lease");
    let repeated = delete(&store, &upload.id).await;
    assert!(repeated.is_done);
    assert_eq!(repeated.upload.deleted_at, deleted.upload.deleted_at);
    take_one(&store, CheckReason::Schedule).await;
}

#[tokio::test]
async fn deletes_only_uploads_of_the_same_api_key() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let upload_id = upload_with_jobs(&store, "a.png", &[]).await;
    for (api_key_id, id) in [("other", &*upload_id), ("web", "upl_unknown")] {
        let deleted = store.delete_upload(api_key_id, id, LEASE, upload_event);
        assert!(deleted.await.unwrap().is_none());
    }
    assert!(take_deletion(&store).await.is_none());
}

#[tokio::test]
async fn ends_the_jobs_of_a_deleted_upload() {
    let database = TestDatabase::new();
    let nodes = [database.open().await, database.open().await];
    let store = &nodes[0];
    let upload_id = upload_with_jobs(store, "a.png", &["done", "running", "waiting"]).await;
    let taken = store.take_jobs("photos", JobClass::Image, 2, LEASE).await;
    let [done, running] = taken.unwrap().try_into().unwrap();
    assert!(finish(store, &done, Ok(vec![output()])).await);

    let started_at = Timestamp::now();
    let requests = (0..6).map(|number| delete(&nodes[number % 2], &upload_id));
    let deleted = futures_util::future::join_all(requests).await;
    assert!(deleted.iter().all(|deleted| !deleted.is_done));
    let upload = &deleted[0].upload;
    assert_eq!(upload.status, UploadStatus::Completed);
    assert!(upload.deleted_at.is_some());

    assert!(!finish(store, &running, Ok(vec![output()])).await);
    assert!(take_jobs(store, LEASE).await.is_empty());
    let (jobs, _) = jobs_and_events(store, &upload_id).await;
    for job in jobs {
        let code = job.error.map(|error| error.code);
        let (status, expected) = if job.id == done.item.id {
            (JobStatus::Completed, None)
        } else {
            let retried = store.retry_job("web", &job.id).await.unwrap();
            assert!(matches!(retried, RetryOutcome::UploadDeleted));
            (JobStatus::Failed, Some("upload_deleted"))
        };
        assert_eq!((job.status, code.as_deref()), (status, expected));
    }

    // Until the running job has noticed, it may store outputs.
    assert!(take_deletion(store).await.is_none());
    let due_at = due_at_of_deletion(store, &upload_id).await;
    assert!(due_at >= started_at.as_millisecond() + LEASE.as_millis() as i64);
}

async fn due_at_of_deletion(store: &Store, id: &str) -> i64 {
    let query = sqlx::query_scalar("SELECT due_at FROM deletions WHERE id = $1");
    query.bind(id).fetch_one(&store.reader).await.unwrap()
}

/// Its node had lost the database, but not the bucket.
#[tokio::test]
async fn waits_for_a_job_whose_lease_is_over_but_not_taken() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let upload_id = upload_with_jobs(&store, "a.png", &["web"]).await;
    let running = take_jobs(&store, Duration::from_millis(1)).await;
    assert_eq!(running.len(), 1);
    tokio::time::sleep(Duration::from_millis(5)).await;
    let started_at = Timestamp::now();
    delete(&store, &upload_id).await;
    let due_at = due_at_of_deletion(&store, &upload_id).await;
    assert!(due_at >= started_at.as_millisecond() + LEASE.as_millis() as i64);
}

#[tokio::test]
async fn reports_a_deletion_once_and_keeps_the_key() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let upload_id = upload_with_jobs(&store, "a.png", &["web"]).await;
    let (_, woken) = woken_by(&store, delete(&store, &upload_id)).await;
    assert_eq!(woken, [deletions_of("photos")]);
    let unfinished = async || store.unfinished_uploads().await.unwrap();
    assert_eq!(unfinished().await, [("photos".to_owned(), 1)]);

    let deletion = take_deletion(&store).await.unwrap();
    let end =
        async |lease, event, next| store.end_deletion(lease, event, next, LEASE).await.unwrap();
    let deleted = || Some(event(EventType::UploadDeleted));
    let next = Some(Timestamp::now());
    let (ended, woken) = woken_by(&store, end(&deletion.lease, deleted(), next)).await;
    assert_eq!(ended, DeletionEnd::Recorded);
    assert_eq!(woken, [all_deliveries()]);
    let repeated = end(&deletion.lease, deleted(), next).await;
    assert_eq!(repeated, DeletionEnd::LeaseLost);
    assert!(delete(&store, &upload_id).await.is_done);

    let last = take_deletion(&store).await.unwrap();
    assert!(last.item.is_reported);
    assert_eq!(end(&last.lease, None, None).await, DeletionEnd::Recorded);
    assert!(take_deletion(&store).await.is_none());
    assert!(unfinished().await.is_empty());
    assert!(delete(&store, &upload_id).await.is_done);

    let (_, events) = jobs_and_events(&store, &upload_id).await;
    assert_eq!(events, ["upload.completed", "upload.deleted"]);
    let taken = create(&store, &second_upload("a.png")).await;
    assert!(matches!(taken, CreateOutcome::KeyTaken));
    let repeated = create(&store, &new_upload("a.png")).await;
    assert!(matches!(repeated, CreateOutcome::Repeated(_)));
}

#[tokio::test]
async fn an_older_node_neither_ends_a_deletion_nor_leaves_outputs_behind() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let upload_id = upload_with_jobs(&store, "a.png", &["web"]).await;
    delete(&store, &upload_id).await;
    // It takes everything that is due in the tables that it knows.
    assert!(take(&store, CheckReason::Signal).await.is_empty());
    assert!(take(&store, CheckReason::Schedule).await.is_empty());

    let deletion = take_deletion(&store).await.unwrap();
    // It does not know that the upload was deleted.
    store.restart_jobs().await;
    let running = take_job(&store).await;
    let deleted = || Some(event(EventType::UploadDeleted));
    let ended = store.end_deletion(&deletion.lease, deleted(), None, LEASE);
    assert_eq!(ended.await.unwrap(), DeletionEnd::Repeated);
    assert!(!finish(&store, &running, Ok(vec![output()])).await);
    assert!(
        take_deletion(&store).await.is_none(),
        "until its lease ends"
    );
    assert!(!delete(&store, &upload_id).await.is_done);
    let (_, events) = jobs_and_events(&store, &upload_id).await;
    assert_eq!(events, ["upload.completed"]);
}

#[tokio::test]
async fn finds_due_deletions_through_the_index() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let plan = query_plan(&store, TAKE_DELETIONS).await;
    let expected: &[_] = match store.engine {
        Engine::Sqlite => &["INDEX deletions_queue (bucket=? AND due_at<?)"],
        Engine::Postgres => &["deletions_queue", "((bucket = $3) AND (due_at <= $4))"],
    };
    assert!(expected.iter().all(|part| plan.contains(part)), "{plan}");
    let others = ["SCAN", "TEMP", "Seq Scan", "Sort"];
    assert!(!others.iter().any(|part| plan.contains(part)), "{plan}");
}

/// The sizes of the queues that are not empty.
async fn queue_sizes(store: &Store) -> Vec<(Worker, u64)> {
    let mut sizes = Vec::new();
    for worker in workers() {
        let state = store.queue_state(&worker).await.unwrap();
        if state.size > 0 {
            sizes.push((worker, state.size));
        } else {
            assert_eq!(state.oldest_age, Duration::ZERO);
        }
    }
    sizes
}

#[tokio::test]
async fn measures_the_work_that_is_due_and_not_taken() {
    let database = TestDatabase::new();
    let store = database.open().await;
    assert_eq!(queue_sizes(&store).await, []);

    let now = Timestamp::now();
    let first_checks = [
        ("photos", "old.png", now - Duration::from_secs(90)),
        ("photos", "new.png", now - Duration::from_secs(5)),
        ("photos", "later.png", now + Duration::from_secs(90)),
        ("videos", "other.png", now),
    ];
    for (bucket, key, first_check_at) in first_checks {
        let upload = NewUpload {
            bucket: bucket.to_owned(),
            first_check_at,
            ..new_upload(key)
        };
        create(&store, &upload).await;
    }
    let sizes = |photos| [(checks_of("photos"), photos), (checks_of("videos"), 1)];
    assert_eq!(queue_sizes(&store).await, sizes(2));
    let state = store.queue_state(&checks_of("photos")).await.unwrap();
    let age = state.oldest_age.as_secs();
    assert!((90..100).contains(&age), "{age}");

    // What is taken leaves the queue, and comes back when its lease ends.
    let check = store.take_checks("photos", 1, 1, LEASE).await.unwrap();
    let lease = &check.scheduled[0].lease;
    assert_eq!(queue_sizes(&store).await, sizes(1));
    store.renew_lease(lease, Duration::ZERO).await.unwrap();
    assert_eq!(queue_sizes(&store).await, sizes(2));

    // What waits for another try is not due.
    let next = Some(now + Duration::from_secs(60));
    assert!(store.postpone_check(lease, next).await.unwrap());
    assert_eq!(queue_sizes(&store).await, sizes(1));
}

#[tokio::test]
async fn measures_jobs_deletions_and_all_events_that_are_not_delivered() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let upload_id = upload_with_jobs(&store, "a.png", &["web", "small"]).await;
    let image_jobs = jobs_of("photos", JobClass::Image);
    let expected = [(image_jobs, 2), (all_deliveries(), 1)];
    assert_eq!(queue_sizes(&store).await, expected);
    assert_eq!(store.pending_events().await.unwrap(), 1);

    for job in take_jobs(&store, LEASE).await {
        assert!(finish(&store, &job, Ok(vec![])).await);
    }
    delete(&store, &upload_id).await;
    let events = store.pending_events().await.unwrap();
    let deletion = [(deletions_of("photos"), 1)];
    let expected = [(all_deliveries(), events), deletion[0].clone()];
    assert_eq!(queue_sizes(&store).await, expected);

    // While they are sent, and between two tries, they are pending, but not due.
    let taken = store.take_deliveries(&DeliveryScope::All, 100, LEASE);
    let taken = taken.await.unwrap();
    assert_eq!(taken.len() as u64, events);
    assert_eq!(queue_sizes(&store).await, deletion);
    assert_eq!(store.pending_events().await.unwrap(), events);
    let next = Some(Timestamp::now() + Duration::from_secs(60));
    for delivery in &taken {
        let undelivered = store.record_undelivered(&delivery.lease, "status 500".into(), next);
        assert!(undelivered.await.unwrap());
    }
    assert_eq!(queue_sizes(&store).await, deletion);
    assert_eq!(store.pending_events().await.unwrap(), events);
}

#[tokio::test]
async fn measures_the_waiting_work_through_the_indexes() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let checks = "uploads_check_queue (bucket=? AND check_requested=? AND due_at<?)";
    let jobs = "jobs_queue (bucket=? AND class=? AND due_at<?)";
    let queries = [
        (checks_of("photos").queue().2, checks),
        (jobs_of("photos", JobClass::Image).queue().2, jobs),
        (
            deletions_of("photos").queue().2,
            "deletions_queue (bucket=? AND due_at<?)",
        ),
        (all_deliveries().queue().2, "events_queue (due_at<?)"),
        (
            Worker::Deliveries(deliveries_of(&["posts", "web"]))
                .queue()
                .2,
            "events_api_key_queue (api_key_id=? AND <expr><?)",
        ),
        (PENDING_EVENTS.into(), "events_queue (due_at>?)"),
    ];
    for (query, search) in queries {
        let plan = query_plan(&store, &query).await;
        let is_expected = match store.engine {
            Engine::Sqlite => plan.contains(&format!("COVERING INDEX {search}")),
            // Without rows, it need not choose to read the index alone. A condition that the index
            // does not cover would be a filter.
            Engine::Postgres => {
                let index = search.split(' ').next().unwrap();
                // Both indexes of the queue have all pending events.
                let is_indexed = plan.contains(index)
                    || query == PENDING_EVENTS && plan.contains("events_api_key_queue");
                is_indexed && !plan.contains("Filter") && !plan.contains("Seq Scan")
            }
        };
        assert!(is_expected, "{query}: {plan}");
    }
}

fn new_import(upload: NewUpload, jobs: &[&str]) -> NewImport {
    NewImport {
        upload,
        file: file(),
        jobs: jobs.iter().map(|name| new_job(name)).collect(),
        events: vec![event(EventType::UploadCompleted)],
    }
}

async fn import(store: &Store, upload: &NewUpload) -> CreateOutcome {
    let import = new_import(upload.clone(), &[]);
    store.import_upload(import).await.unwrap()
}

#[tokio::test]
async fn imports_a_file_as_a_completed_upload() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let upload = new_upload("a.png");
    let import = new_import(upload.clone(), &["web", "small"]);
    let (outcome, woken) = woken_by(&store, store.import_upload(import)).await;
    assert!(matches!(outcome, Ok(CreateOutcome::Created(_))));
    let images = jobs_of("photos", JobClass::Image);
    assert_eq!(woken, [images, all_deliveries()]);

    let (read, _) = read(&store, &upload.id).await;
    assert_eq!(read.status, UploadStatus::Completed);
    assert_eq!(read.file, Some(file()));
    assert!(read.finished_at.is_some());
    // Any version of a node could reject what is due, and delete its file.
    assert!(take(&store, CheckReason::Signal).await.is_empty());
    assert!(take(&store, CheckReason::Schedule).await.is_empty());
    store.request_check("web", &upload.id).await.unwrap();
    let keys = vec!["a.png".to_owned()];
    store.request_checks("photos", keys).await.unwrap();
    assert!(take(&store, CheckReason::Signal).await.is_empty());

    let (jobs, events) = jobs_and_events(&store, &upload.id).await;
    let names: Vec<_> = jobs.iter().map(|job| job.name.as_str()).collect();
    assert_eq!(names, ["web", "small"]);
    assert_eq!(events, ["upload.completed"]);
    assert_eq!(take_jobs(&store, LEASE).await.len(), 2);

    // It does not count as waiting.
    let no_more = WaitingLimits {
        per_api_key: 1,
        per_owner: 1,
    };
    let other = store.create_upload(new_upload("b.png"), no_more).await;
    assert!(matches!(other, Ok(CreateOutcome::Created(_))));
}

#[tokio::test]
async fn events_of_imports_and_later_runs_go_to_the_webhook_of_their_api_key() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let posts = deliveries_of(&["posts"]);
    let expected = [all_deliveries(), Worker::Deliveries(posts.clone())];
    let upload = NewUpload {
        api_key_id: "posts".to_owned(),
        ..new_upload("a.png")
    };
    let imported = store.import_upload(new_import(upload.clone(), &[]));
    assert_eq!(woken_by(&store, imported).await.1, expected);

    let request = NewProcessRequest {
        api_key_id: "posts".to_owned(),
        ..process_request(&upload.id, "again", &["web"])
    };
    let started = store.process_upload(request).await.unwrap();
    assert_eq!(started, ProcessOutcome::Started);
    let job = take_jobs(&store, LEASE).await.remove(0);
    let finished = store.finish_job(&job.lease, Ok(vec![]), None, job_events);
    assert_eq!(woken_by(&store, finished).await.1, expected);

    let other = deliveries_of(&["web"]);
    let taken = store.take_deliveries(&other, 10, LEASE).await.unwrap();
    assert!(taken.is_empty());
    let taken = store.take_deliveries(&posts, 10, LEASE).await.unwrap();
    let details = store.upload("posts", &upload.id).await.unwrap().unwrap();
    let kinds = kinds(details.events);
    assert_eq!(kinds, ["upload.completed", "job.completed", "file.ready"]);
    assert_eq!(taken.len(), kinds.len());
}

#[tokio::test]
async fn simultaneous_imports_of_one_file_give_one_upload() {
    let database = TestDatabase::new();
    let nodes = [database.open().await, database.open().await];
    for round in 0..20 {
        let key = format!("{round}.png");
        if round % 2 == 0 {
            create_expired(&nodes[0], &key).await;
        }
        let requests = (0..8).map(|number| {
            // Each is sent twice.
            let request = second_upload_of(&key, &format!("{round}-{}", number / 2));
            let store = &nodes[number % 2];
            async move { import(store, &request).await }
        });
        let outcomes = futures_util::future::join_all(requests).await;
        let count = |is_wanted: fn(&CreateOutcome) -> bool| {
            outcomes.iter().filter(|outcome| is_wanted(outcome)).count()
        };
        assert_eq!(count(|it| matches!(it, CreateOutcome::Created(_))), 1);
        assert_eq!(count(|it| matches!(it, CreateOutcome::Repeated(_))), 1);
        assert_eq!(count(|it| matches!(it, CreateOutcome::KeyTaken)), 6);
    }
}

/// The other node records it between the queries of the lookup.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_import_recognizes_itself_while_another_node_records_it() {
    let database = TestDatabase::new();
    let (store, faster) = (database.open().await, database.open().await);
    if store.engine != Engine::Postgres {
        return;
    }
    let upload = new_upload("a.png");
    let request = NewUpload {
        id: new_id("upl"),
        ..upload.clone()
    };
    let recorded = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&recorded);
    let record = move || {
        let imported = import(&faster, &upload);
        let outcome = block_in_place(|| Handle::current().block_on(imported));
        assert!(matches!(outcome, CreateOutcome::Created(_)));
        count.fetch_add(1, Ordering::Relaxed);
    };
    let file = (&*request.bucket, &*request.key);
    let (key, hash) = (&request.idempotency_key, &request.request_hash);
    let lookup = store.find_import_outcome("web", key, hash, file);
    let outcome = act_after("FROM uploads", record, lookup).await.unwrap();
    assert_eq!(recorded.load(Ordering::Relaxed), 1);
    assert!(
        matches!(outcome, Some(CreateOutcome::Repeated(_))),
        "{outcome:?}"
    );
}

/// Creates an upload and rejects its file.
async fn create_rejected(store: &Store, upload: &NewUpload, deletes_file: bool) {
    create(store, upload).await;
    let check = take_one(store, CheckReason::Schedule).await;
    let rejected = event(EventType::UploadRejected);
    let rejection = rejection();
    let rejected = store.reject_upload(&check.lease, &rejection, deletes_file, rejected);
    assert!(rejected.await.unwrap());
}

/// Whether an import is refused because of the key, both before and after a look at the file.
async fn is_key_taken(store: &Store, upload: &NewUpload) -> bool {
    let file = (&*upload.bucket, &*upload.key);
    let known = store
        .find_import_outcome(
            &upload.api_key_id,
            &upload.idempotency_key,
            &upload.request_hash,
            file,
        )
        .await
        .unwrap();
    let is_taken = matches!(import(store, upload).await, CreateOutcome::KeyTaken);
    assert_eq!(matches!(known, Some(CreateOutcome::KeyTaken)), is_taken);
    assert!(is_taken || known.is_none());
    is_taken
}

/// Otherwise the other upload could delete the imported file as its own.
#[tokio::test]
async fn an_import_ends_all_deletions_at_its_key_or_is_refused() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let waiting = new_upload("a.png");
    let new = second_upload("a.png");
    create(&store, &waiting).await;
    assert!(is_key_taken(&store, &new).await, "it waits for its file");

    let check = take_one(&store, CheckReason::Schedule).await;
    let rejected = event(EventType::UploadRejected);
    let rejection = rejection();
    let rejected = store.reject_upload(&check.lease, &rejection, true, rejected);
    assert!(rejected.await.unwrap());
    assert!(
        is_key_taken(&store, &new).await,
        "its file is to be deleted"
    );
    let deletion = take_one(&store, CheckReason::Signal).await;
    assert!(
        is_key_taken(&store, &new).await,
        "its file is being deleted"
    );
    let next = Some(Timestamp::now());
    let deleted = store.record_file_deleted(&deletion.lease, next);
    assert!(deleted.await.unwrap());

    assert!(!is_key_taken(&store, &new).await);
    assert!(take(&store, CheckReason::Schedule).await.is_empty());
    delete(&store, &waiting.id).await;
    assert!(take(&store, CheckReason::Signal).await.is_empty());
    assert!(take_deletion(&store).await.is_none());
}

/// It belongs to the API key that uploaded it, which can still ask to delete it.
#[tokio::test]
async fn an_import_never_gets_a_rejected_file_that_was_kept() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let kept = new_upload("a.png");
    create_rejected(&store, &kept, false).await;
    let new = NewUpload {
        api_key_id: "other".to_owned(),
        ..second_upload("a.png")
    };
    assert!(is_key_taken(&store, &new).await);
    assert!(!delete(&store, &kept.id).await.is_done);
    let deletion = take_one(&store, CheckReason::Signal).await;
    assert!(is_key_taken(&store, &new).await);
    let deleted = store.record_file_deleted(&deletion.lease, None);
    assert!(deleted.await.unwrap());

    // What is there now is another file.
    assert!(!is_key_taken(&store, &new).await);
}

/// The URL of the earlier upload may still work, and its own second deletion is cancelled.
#[tokio::test]
async fn an_import_takes_over_the_second_deletion_of_the_earlier_upload() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let now = Timestamp::now();
    for (key, checks_end_at, is_repeated) in [
        ("a.png", now + Duration::from_secs(3600), true),
        ("b.png", now - Duration::from_secs(3600), false),
    ] {
        let earlier = NewUpload {
            checks_end_at,
            ..new_upload(key)
        };
        create_rejected(&store, &earlier, true).await;
        let deletion = take_one(&store, CheckReason::Signal).await;
        let deleted = store.record_file_deleted(&deletion.lease, Some(now));
        assert!(deleted.await.unwrap());
        let new = NewUpload {
            checks_end_at: Timestamp::UNIX_EPOCH,
            ..second_upload_of(key, key)
        };
        let imported = import(&store, &new).await;
        assert!(matches!(imported, CreateOutcome::Created(_)));

        // The time is only used after a request to delete the import. Until then no node finds
        // anything to do, so none can reject the file or delete it.
        for id in [&earlier.id, &new.id] {
            store.request_check("web", id).await.unwrap();
        }
        let keys = vec![key.to_owned()];
        store.request_checks("photos", keys).await.unwrap();
        for reason in [CheckReason::Signal, CheckReason::Schedule] {
            assert!(take(&store, reason).await.is_empty());
        }
        assert!(take_deletion(&store).await.is_none());

        delete(&store, &new.id).await;
        let deletion = take_deletion(&store).await.unwrap();
        let next = next_deletion_at(&deletion.item.upload, now);
        assert_eq!(next.is_some(), is_repeated, "{key}");
        assert!(next.is_none_or(|next| next > checks_end_at));
        let ended = store.end_deletion(&deletion.lease, None, None, LEASE);
        assert_eq!(ended.await.unwrap(), DeletionEnd::Recorded);
    }
}

/// A check that found the file wrong for its own upload must not record that any more.
#[tokio::test]
async fn an_import_ends_the_running_check_of_an_expired_upload() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let expired_id = create_expired(&store, "a.png").await;
    store.request_check("web", &expired_id).await.unwrap();
    let check = take_one(&store, CheckReason::Signal).await;
    let imported = import(&store, &second_upload("a.png")).await;
    assert!(matches!(imported, CreateOutcome::Created(_)));

    let rejection = rejection();
    let rejected = event(EventType::UploadRejected);
    let rejected = store.reject_upload(&check.lease, &rejection, true, rejected);
    assert!(!rejected.await.unwrap());
    assert!(take(&store, CheckReason::Signal).await.is_empty());
}

fn process_request(upload_id: &str, idempotency_key: &str, jobs: &[&str]) -> NewProcessRequest {
    NewProcessRequest {
        api_key_id: "web".to_owned(),
        idempotency_key: idempotency_key.to_owned(),
        request_hash: jobs.join(" "),
        upload_id: upload_id.to_owned(),
        recipe: "again".to_owned(),
        jobs: jobs.iter().map(|name| new_job(name)).collect(),
    }
}

#[tokio::test]
async fn replaces_only_ended_jobs_of_the_same_name() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let upload_id = upload_with_jobs(&store, "a.png", &["web", "small"]).await;
    let other_id = upload_with_jobs(&store, "b.png", &["web"]).await;
    let process = async |key: &str, jobs: &[&str]| {
        let request = process_request(&upload_id, key, jobs);
        store.process_upload(request).await.unwrap()
    };
    let mut running = take_jobs(&store, LEASE).await;
    let pending = process("first", &["large", "web"]).await;
    assert_eq!(pending, ProcessOutcome::JobPending);
    let (before, _) = jobs_and_events(&store, &upload_id).await;
    assert_eq!(before.len(), 2, "a refused request changes nothing");

    running.sort_by(|a, b| a.item.name.cmp(&b.item.name));
    for job in &running {
        if job.item.upload.id == other_id || job.item.name == "web" {
            assert!(finish(&store, job, Ok(vec![output()])).await);
        }
    }
    let request = process_request(&upload_id, "first", &["large", "web"]);
    let (outcome, woken) = woken_by(&store, store.process_upload(request)).await;
    assert_eq!(outcome.unwrap(), ProcessOutcome::Started);
    assert_eq!(woken, [jobs_of("photos", JobClass::Image)]);
    let repeated = process("first", &["large", "web"]).await;
    assert_eq!(repeated, ProcessOutcome::Repeated);
    let conflict = process("first", &["web"]).await;
    assert_eq!(conflict, ProcessOutcome::IdempotencyConflict);

    let (after, _) = jobs_and_events(&store, &upload_id).await;
    let states: Vec<_> = after
        .iter()
        .map(|job| (job.name.as_str(), job.status, job.outputs.len()))
        .collect();
    let pending = JobStatus::Pending;
    assert_eq!(
        states,
        [
            ("small", pending, 0),
            ("large", pending, 0),
            ("web", pending, 0)
        ]
    );
    assert_eq!(after[0], before[1], "it goes on");
    assert_ne!(after[2].id, before[0].id);
    let retried = store.retry_job("web", &before[0].id).await.unwrap();
    assert!(matches!(retried, RetryOutcome::NotFound));
    let (others, _) = jobs_and_events(&store, &other_id).await;
    assert_eq!(others[0].status, JobStatus::Completed);
    let (upload, _) = read(&store, &upload_id).await;
    assert_eq!(upload.recipe.as_deref(), Some("again"));

    // The file is ready again only when the last job has ended, whatever recipe it is of.
    for job in take_jobs(&store, LEASE).await {
        assert!(finish(&store, &job, Ok(vec![output()])).await);
    }
    let (_, events) = jobs_and_events(&store, &upload_id).await;
    let ended = "job.completed";
    assert_eq!(events, ["upload.completed", ended, ended, ended]);
    let small = running.iter().find(|job| job.item.name == "small").unwrap();
    assert!(finish(&store, small, Err(job_error())).await);
    let (_, events) = jobs_and_events(&store, &upload_id).await;
    assert_eq!(events[4..], ["job.failed", "file.ready"]);
}

/// A node that lost its lease finds no job of its own any more.
#[tokio::test]
async fn records_no_result_of_a_job_that_was_replaced() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let upload_id = upload_with_jobs(&store, "a.png", &["web"]).await;
    let slow = take_jobs(&store, Duration::ZERO).await.pop().unwrap();
    let second = take_job(&store).await;
    assert!(finish(&store, &second, Err(job_error())).await);
    let request = process_request(&upload_id, "first", &["web"]);
    let outcome = store.process_upload(request).await.unwrap();
    assert_eq!(outcome, ProcessOutcome::Started);
    for old in [&slow, &second] {
        assert!(!finish(&store, old, Ok(vec![output()])).await);
        assert!(!store.renew_lease(&old.lease, LEASE).await.unwrap());
    }
    let (jobs, _) = jobs_and_events(&store, &upload_id).await;
    assert_eq!(jobs[0].status, JobStatus::Pending);
}

#[tokio::test]
async fn processes_only_completed_uploads_of_the_same_api_key() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let waiting = new_upload("a.png");
    create(&store, &waiting).await;
    let process = async |id: &str, api_key: &str| {
        let request = NewProcessRequest {
            api_key_id: api_key.to_owned(),
            ..process_request(id, "first", &["web"])
        };
        store.process_upload(request).await.unwrap()
    };
    let outcome = process(&waiting.id, "web").await;
    assert_eq!(outcome, ProcessOutcome::NotCompleted);
    take_one(&store, CheckReason::Schedule).await;
    let upload_id = upload_with_jobs(&store, "b.png", &[]).await;
    let outcome = process(&upload_id, "other").await;
    assert_eq!(outcome, ProcessOutcome::NotFound);
    delete(&store, &upload_id).await;
    let outcome = process(&upload_id, "web").await;
    assert_eq!(outcome, ProcessOutcome::UploadDeleted);
    assert!(take_jobs(&store, LEASE).await.is_empty());
}

#[tokio::test]
async fn simultaneous_requests_process_an_upload_once() {
    let database = TestDatabase::new();
    let nodes = [database.open().await, database.open().await];
    for round in 0..20 {
        let upload_id = upload_with_jobs(&nodes[0], &format!("{round}.png"), &[]).await;
        let requests = (0..8).map(|number| {
            // Each is sent twice.
            let key = format!("{round}-{}", number / 2);
            let request = process_request(&upload_id, &key, &["web"]);
            nodes[number % 2].process_upload(request)
        });
        let outcomes = futures_util::future::join_all(requests).await;
        let count = |wanted| {
            let outcomes = outcomes.iter().map(|outcome| outcome.as_ref().unwrap());
            outcomes.filter(|outcome| **outcome == wanted).count()
        };
        assert_eq!(count(ProcessOutcome::Started), 1);
        assert_eq!(count(ProcessOutcome::Repeated), 1);
        assert_eq!(count(ProcessOutcome::JobPending), 6);
        assert_eq!(take_jobs(&nodes[0], LEASE).await.len(), 1);
    }
}
