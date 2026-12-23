use std::time::{Duration, Instant};

use jiff::Timestamp;
use sqlx::Executor;

use super::{
    CheckReason, CreateOutcome, IdempotencyLookup, Leased, Store, WaitingLimits,
    testing::TestDatabase,
};
use crate::{
    model::{
        Delivery, Event, EventStatus, EventType, Metadata, NewEvent, NewUpload, Rejection, Upload,
        UploadStatus, new_id,
    },
    testing::{self, LEASE, NO_LIMITS, file},
};

fn new_upload(key: &str) -> NewUpload {
    NewUpload {
        external_id: Some("7".to_owned()),
        metadata: Metadata::from_iter([("album".to_owned(), "été".into())]),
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
    store.upload("web", id).await.unwrap().unwrap()
}

async fn take(store: &Store, reason: CheckReason) -> Vec<Leased<Upload>> {
    store
        .take_checks("photos", reason, 10, LEASE)
        .await
        .unwrap()
}

async fn take_one(store: &Store, reason: CheckReason) -> Leased<Upload> {
    let mut taken = take(store, reason).await;
    assert_eq!(taken.len(), 1);
    taken.pop().unwrap()
}

async fn take_delivery(store: &Store) -> Option<Leased<Delivery>> {
    store.take_deliveries(1, LEASE).await.unwrap().pop()
}

fn event(kind: EventType) -> NewEvent {
    NewEvent {
        id: new_id("evt"),
        kind,
        payload: "{}".to_owned(),
    }
}

#[tokio::test]
async fn answers_a_ping() {
    let database = TestDatabase::new();
    database.open().await.ping().await.unwrap();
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

#[tokio::test]
async fn opens_after_a_newer_version_migrated() {
    let database = TestDatabase::new();
    let store = database.open().await;
    store
        .reader
        .execute(
            "INSERT INTO _sqlx_migrations \
             (version, description, success, checksum, execution_time) \
             VALUES (9999, 'from a newer version', TRUE, 'x', 0)",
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
    assert!(matches!(
        create(&store, &new).await,
        CreateOutcome::Created(_)
    ));

    let (upload, events) = read(&store, &new.id).await;
    assert_eq!(upload.key, "a.png");
    assert_eq!(upload.external_id, new.external_id);
    assert_eq!(upload.metadata, new.metadata);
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
    assert!(matches!(lookup, IdempotencyLookup::Unused));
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

/// Another request for the same bucket key.
fn second_upload(key: &str) -> NewUpload {
    NewUpload {
        idempotency_key: "second".to_owned(),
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
    let rejection = Rejection {
        code: "size_mismatch".to_owned(),
        message: "too small".to_owned(),
    };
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
            .finish_deletion(&deletion.lease, next_deletion_at)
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
        .finish_deletion(&second_deletion.lease, None)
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
    assert!(take(&store, CheckReason::Schedule).await.is_empty());
    assert_eq!(
        take_one(&store, CheckReason::Signal).await.item.id,
        later.id
    );
}

#[tokio::test]
async fn takes_a_check_over_when_its_lease_ends() {
    let database = TestDatabase::new();
    let store = database.open().await;
    create(&store, &new_upload("a.png")).await;
    let crashed = store
        .take_checks("photos", CheckReason::Schedule, 1, Duration::ZERO)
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

    let in_an_hour = Timestamp::now() + Duration::from_secs(3600);
    store
        .postpone_check(&check.lease, Some(in_an_hour))
        .await
        .unwrap();
    take_one(&store, CheckReason::Signal).await;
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
    let database = TestDatabase::new();
    let [busy, quiet] = [database.open().await, database.open().await];
    let load = tokio::spawn(async move {
        let writers = (0..64).map(|number| {
            let busy = &busy;
            async move {
                let upload = new_upload(&format!("{number}.png"));
                create(busy, &upload).await;
                loop {
                    busy.request_check("web", &upload.id).await.unwrap();
                }
            }
        });
        futures_util::future::join_all(writers).await;
    });
    for number in 0..50 {
        let started_at = Instant::now();
        create(&quiet, &new_upload(&format!("quiet-{number}.png"))).await;
        assert!(started_at.elapsed() < Duration::from_secs(1));
    }
    load.abort();
}

async fn upload_with_event(store: &Store) -> String {
    let upload = new_upload("a.png");
    create(store, &upload).await;
    let check = take_one(store, CheckReason::Schedule).await;
    store
        .complete_upload(
            &check.lease,
            &file(),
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

    let count: u32 =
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
    store
        .record_undelivered(&last_try.lease, "status 500".to_owned(), None)
        .await
        .unwrap();
    assert_eq!(take_delivery(&store).await.unwrap().item.tries, 1);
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
        .complete_upload(&check.lease, &file(), vec![])
        .await
        .unwrap();
    assert!(take(&store, CheckReason::Signal).await.is_empty());
    assert!(take(&store, CheckReason::Schedule).await.is_empty());
}
