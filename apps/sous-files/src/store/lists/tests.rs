use sqlx::{AssertSqlSafe, Executor};

use super::*;
use crate::{
    model::{NewUpload, new_id},
    store::{
        CreateOutcome, Engine,
        testing::{TestDatabase, query_plan},
    },
    testing::{NO_LIMITS, new_upload},
};

fn page(limit: u32) -> PageRequest {
    PageRequest {
        limit,
        before: None,
    }
}

fn status<T: std::str::FromStr<Err = String>>(text: &str) -> Option<T> {
    (!text.is_empty()).then(|| text.parse().unwrap())
}

fn text(text: &str) -> Option<String> {
    (!text.is_empty()).then(|| text.to_owned())
}

/// Creates an upload, and gives it a status without the work that leads there.
async fn create(store: &Store, upload: NewUpload, status: &str) -> String {
    let id = upload.id.clone();
    let created = store.create_upload(upload, NO_LIMITS).await.unwrap();
    assert!(matches!(created, CreateOutcome::Created(_)), "{created:?}");
    run(
        store,
        &format!("UPDATE uploads SET status = '{status}' WHERE id = '{id}'"),
    )
    .await;
    id
}

async fn create_simple(store: &Store, key: &str) -> String {
    create(store, new_upload(key), "completed").await
}

async fn run(store: &Store, query: &str) {
    store
        .reader
        .execute(AssertSqlSafe(query.to_owned()))
        .await
        .unwrap();
}

/// Inserts a job as a version did that knew no API keys in this table.
async fn insert_job(store: &Store, id: &str, upload_id: &str, bucket: &str, status: &str) {
    run(
        store,
        &format!(
            "INSERT INTO jobs (id, upload_id, bucket, name, spec, class, status, attempts) VALUES \
             ('{id}', '{upload_id}', '{bucket}', '{id}', '{{\"kind\":\"probe\"}}', 'image', \
              '{status}', 1)"
        ),
    )
    .await;
}

/// Inserts events as a version did that knew no API keys in this table.
async fn insert_events(store: &Store, ids: &[String], upload_id: &str, kind: &str, status: &str) {
    let rows: Vec<_> = ids
        .iter()
        .map(|id| format!("('{id}', '{upload_id}', '{kind}', '{{}}', '{status}', 1, 0)"))
        .collect();
    run(
        store,
        &format!(
            "INSERT INTO events (id, upload_id, type, payload, status, tries, created_at) VALUES {}",
            rows.join(", ")
        ),
    )
    .await;
}

async fn uploads_of(
    store: &Store,
    api_key: &str,
    filter: &UploadFilter,
    page: PageRequest,
) -> (Vec<String>, Option<String>) {
    let page = store.list_uploads(api_key, filter.clone(), page).await;
    let page = page.unwrap();
    let ids = page.items.into_iter().map(|upload| upload.id).collect();
    (ids, page.next)
}

async fn jobs_of(store: &Store, api_key: &str, filter: JobFilter) -> Vec<String> {
    let page = store.list_jobs(api_key, filter, page(100)).await.unwrap();
    assert_eq!(page.next, None);
    page.items.into_iter().map(|job| job.item.id).collect()
}

async fn events_of(store: &Store, api_key: &str, filter: EventFilter) -> Vec<String> {
    let page = store.list_events(api_key, filter, page(100)).await.unwrap();
    assert_eq!(page.next, None);
    page.items.into_iter().map(|event| event.item.id).collect()
}

/// The IDs with these numbers, the newest first.
fn picked(ids: &[String], numbers: &[usize]) -> Vec<String> {
    numbers
        .iter()
        .rev()
        .map(|&number| ids[number].clone())
        .collect()
}

#[tokio::test]
async fn filters_uploads() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let mut ids = Vec::new();
    for (number, (status, bucket, owner, external_id)) in [
        ("pending", "photos", "ann", "1"),
        ("completed", "photos", "ann", "1"),
        ("completed", "videos", "ann", ""),
        ("rejected", "photos", "bob", "2"),
        ("expired", "photos", "bob", "1"),
        ("completed", "photos", "bob", "2"),
    ]
    .into_iter()
    .enumerate()
    {
        let upload = NewUpload {
            bucket: bucket.to_owned(),
            owner: owner.to_owned(),
            external_id: text(external_id),
            ..new_upload(&number.to_string())
        };
        ids.push(create(&store, upload, status).await);
    }
    for (given, expected) in [
        (["", "", "", ""], &[0, 1, 2, 3, 4, 5][..]),
        (["pending", "", "", ""], &[0]),
        (["completed", "", "", ""], &[1, 2, 5]),
        (["rejected", "", "", ""], &[3]),
        (["expired", "", "", ""], &[4]),
        (["", "photos", "", ""], &[0, 1, 3, 4, 5]),
        (["", "", "bob", ""], &[3, 4, 5]),
        (["", "", "", "1"], &[0, 1, 4]),
        (["completed", "photos", "", ""], &[1, 5]),
        (["completed", "", "ann", ""], &[1, 2]),
        (["completed", "", "", "1"], &[1]),
        (["", "videos", "ann", ""], &[2]),
        (["", "", "bob", "2"], &[3, 5]),
        (["completed", "photos", "bob", "2"], &[5]),
        (["expired", "videos", "", ""], &[]),
        (["", "music", "", ""], &[]),
        (["", "", "", "3"], &[]),
    ] {
        let filter = UploadFilter {
            status: status(given[0]),
            bucket: text(given[1]),
            owner: text(given[2]),
            external_id: text(given[3]),
        };
        let listed = uploads_of(&store, "web", &filter, page(100)).await;
        assert_eq!(listed, (picked(&ids, expected), None), "{given:?}");
        let listed = uploads_of(&store, "other", &filter, page(100)).await;
        assert_eq!(listed, (vec![], None), "{given:?}");
    }
}

#[tokio::test]
async fn filters_jobs_and_events() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let (first, second) = (
        create_simple(&store, "1").await,
        create_simple(&store, "2").await,
    );
    let other = NewUpload {
        api_key_id: "other".to_owned(),
        ..new_upload("3")
    };
    let other = create(&store, other, "completed").await;

    let (mut jobs, mut events) = (Vec::new(), Vec::new());
    for (upload_id, bucket, job_status, kind, event_status) in [
        (&first, "photos", "failed", "job.failed", "delivered"),
        (&first, "photos", "completed", "file.ready", "failed"),
        (&second, "videos", "failed", "job.failed", "failed"),
        (&second, "videos", "pending", "file.ready", "pending"),
        (&other, "photos", "failed", "job.failed", "failed"),
    ] {
        jobs.push(new_id("job"));
        insert_job(&store, &jobs[jobs.len() - 1], upload_id, bucket, job_status).await;
        events.push(new_id("evt"));
        let id = &events[events.len() - 1..];
        insert_events(&store, id, upload_id, kind, event_status).await;
    }

    for (given, expected) in [
        (["", "", ""], &[0, 1, 2, 3][..]),
        (["failed", "", ""], &[0, 2]),
        (["pending", "", ""], &[3]),
        (["", "photos", ""], &[0, 1]),
        (["", "", &first], &[0, 1]),
        (["failed", "photos", ""], &[0]),
        (["failed", "", &first], &[0]),
        (["", "videos", &first], &[]),
        (["failed", "videos", &second], &[2]),
        (["", "", &other], &[]),
        (["failed", "", &other], &[]),
        (["", "", "upl_unknown"], &[]),
    ] {
        let filter = JobFilter {
            status: status(given[0]),
            bucket: text(given[1]),
            upload_id: text(given[2]),
        };
        let listed = jobs_of(&store, "web", filter).await;
        assert_eq!(listed, picked(&jobs, expected), "{given:?}");
    }
    for (given, expected) in [
        (["", "", ""], &[0, 1, 2, 3][..]),
        (["failed", "", ""], &[1, 2]),
        (["delivered", "", ""], &[0]),
        (["", "job.failed", ""], &[0, 2]),
        (["", "", &second], &[2, 3]),
        (["failed", "job.failed", ""], &[2]),
        (["failed", "", &first], &[1]),
        (["", "upload.expired", ""], &[]),
        (["failed", "file.ready", &first], &[1]),
        (["", "", &other], &[]),
        (["failed", "job.failed", &other], &[]),
    ] {
        let filter = EventFilter {
            status: status(given[0]),
            kind: status(given[1]),
            upload_id: text(given[2]),
        };
        let listed = events_of(&store, "web", filter).await;
        assert_eq!(listed, picked(&events, expected), "{given:?}");
    }
    let listed = jobs_of(&store, "other", JobFilter::default()).await;
    assert_eq!(listed, picked(&jobs, &[4]));
    let listed = events_of(&store, "other", EventFilter::default()).await;
    assert_eq!(listed, picked(&events, &[4]));
}

#[tokio::test]
async fn shows_another_page_only_when_there_is_more() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let mut ids: Vec<String> = Vec::new();
    for count in 0..=4 {
        // With and without a filter that has no index, which takes another way.
        for owner in [None, text("ann")] {
            let filter = UploadFilter {
                owner,
                ..UploadFilter::default()
            };
            let (shown, next) = uploads_of(&store, "web", &filter, page(2)).await;
            let newest: Vec<_> = ids.iter().rev().take(2).cloned().collect();
            assert_eq!(shown, newest, "{count}");
            assert_eq!(next.is_some(), count > 2, "{count}");
            let Some(before) = next else {
                continue;
            };
            let second = PageRequest {
                limit: 2,
                before: Some(before),
            };
            let (shown, next) = uploads_of(&store, "web", &filter, second).await;
            let older: Vec<_> = ids.iter().rev().skip(2).cloned().collect();
            assert_eq!((shown, next), (older, None), "{count}");
        }
        ids.push(create_simple(&store, &count.to_string()).await);
    }
}

#[tokio::test]
async fn pages_through_rows_of_the_same_millisecond() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let mut ids = Vec::new();
    // Several nodes create them, so they are not recorded in the order of their IDs.
    for (number, end) in ["5", "2", "f", "0", "a", "9", "c"].iter().enumerate() {
        let upload = NewUpload {
            id: format!("upl_01a2a3e8f6407{}", end.repeat(19)),
            ..new_upload(&number.to_string())
        };
        let status = UploadStatus::TEXTS[number % UploadStatus::TEXTS.len()];
        ids.push(create(&store, upload, status).await);
    }
    ids.sort_unstable_by(|a, b| b.cmp(a));
    for limit in 1..=3 {
        let (mut seen, mut request) = (Vec::new(), page(limit));
        // With a limit, a wrong cursor fails the test instead of keeping it busy forever.
        for _ in 0..=ids.len() {
            let (shown, next) = uploads_of(&store, "web", &UploadFilter::default(), request).await;
            seen.extend(shown);
            let Some(before) = next else {
                break;
            };
            request = PageRequest {
                limit,
                before: Some(before),
            };
        }
        assert_eq!(seen, ids, "{limit}");
    }
}

#[tokio::test]
async fn rows_added_or_retried_between_pages_do_not_move_the_others() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let upload_id = create_simple(&store, "1").await;
    let mut ids = Vec::new();
    for _ in 0..4 {
        ids.push(new_id("job"));
        insert_job(&store, &ids[ids.len() - 1], &upload_id, "photos", "failed").await;
    }
    let failed = || JobFilter {
        status: Some(JobStatus::Failed),
        ..JobFilter::default()
    };
    let first = store.list_jobs("web", failed(), page(2)).await.unwrap();
    let shown: Vec<_> = first.items.iter().map(|job| job.item.id.clone()).collect();
    assert_eq!(shown, picked(&ids, &[2, 3]));

    insert_job(&store, &new_id("job"), &upload_id, "photos", "failed").await;
    for id in &shown {
        let retried = store.retry_job("web", id).await.unwrap();
        assert!(matches!(retried, crate::store::RetryOutcome::Retried(_)));
    }
    let second = PageRequest {
        limit: 2,
        before: first.next,
    };
    let second = store.list_jobs("web", failed(), second).await.unwrap();
    let shown: Vec<_> = second.items.iter().map(|job| job.item.id.clone()).collect();
    assert_eq!(shown, picked(&ids, &[0, 1]));
    assert_eq!(second.next, None);
}

/// Such a page can have few rows or none, but the next ones have the rest.
#[tokio::test]
async fn a_page_ends_after_the_rows_it_may_examine() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let upload_id = create_simple(&store, "1").await;
    let id = || new_id("evt");
    let oldest = [id()];
    insert_events(&store, &oldest, &upload_id, "job.failed", "failed").await;
    let others: Vec<_> = (0..MAX_EXAMINED).map(|_| id()).collect();
    for ids in others.chunks(1000) {
        insert_events(&store, ids, &upload_id, "file.ready", "delivered").await;
    }
    let newest = [id()];
    insert_events(&store, &newest, &upload_id, "job.failed", "delivered").await;

    let filter = EventFilter {
        kind: status("job.failed"),
        ..EventFilter::default()
    };
    let list = async |request| {
        let page = store.list_events("web", filter.clone(), request).await;
        let page = page.unwrap();
        let ids: Vec<_> = page.items.into_iter().map(|event| event.item.id).collect();
        (ids, page.next)
    };
    // The newest row and all others but the oldest of these.
    let (shown, next) = list(page(1)).await;
    assert_eq!(shown, newest);
    assert_eq!(next.as_ref(), Some(&others[1]));
    let (shown, next) = list(PageRequest {
        limit: 1,
        before: next,
    })
    .await;
    assert_eq!((shown, next), (oldest.to_vec(), None));

    // A status has an index, so its rare rows are found at once.
    let filter = EventFilter {
        status: Some(EventStatus::Failed),
        ..EventFilter::default()
    };
    assert_eq!(events_of(&store, "web", filter).await, oldest);
}

/// The oldest row that was examined could show that the upload of another API key exists.
#[tokio::test]
async fn gives_no_cursor_for_an_upload_of_another_api_key() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let upload_id = create_simple(&store, "1").await;
    let ids: Vec<_> = (0..=MAX_EXAMINED).map(|_| new_id("evt")).collect();
    for ids in ids.chunks(1000) {
        insert_events(&store, ids, &upload_id, "file.ready", "failed").await;
    }
    for (api_key, next) in [("web", Some(&ids[1])), ("other", None)] {
        let filter = EventFilter {
            status: Some(EventStatus::Pending),
            upload_id: Some(upload_id.clone()),
            ..EventFilter::default()
        };
        let page = store.list_events(api_key, filter, page(100)).await.unwrap();
        assert!(page.items.is_empty(), "{api_key}");
        assert_eq!(page.next.as_ref(), next, "{api_key}");
    }
}

/// Both queries of a page must see the same moment. The only match is one row older than those that a
/// page examines. When another row leaves the list between the queries, only the second one would
/// examine it, and the next page would start after it.
#[tokio::test]
async fn loses_no_row_when_another_one_changes_during_a_page() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let upload_id = create_simple(&store, "1").await;
    let searched = [new_id("evt")];
    insert_events(&store, &searched, &upload_id, "job.failed", "failed").await;
    let others: Vec<_> = (0..MAX_EXAMINED).map(|_| new_id("evt")).collect();
    for ids in others.chunks(1000) {
        insert_events(&store, ids, &upload_id, "file.ready", "failed").await;
    }
    let mut connection = database.connect().await;
    let changing = others[others.len() - 1].clone();
    let changes = tokio::spawn(async move {
        for status in ["delivered", "failed"].into_iter().cycle() {
            let query = format!("UPDATE events SET status = '{status}' WHERE id = '{changing}'");
            connection.execute(AssertSqlSafe(query)).await.unwrap();
        }
    });
    for _ in 0..500 {
        let filter = EventFilter {
            status: Some(EventStatus::Failed),
            kind: Some(EventType::JobFailed),
            ..EventFilter::default()
        };
        let page = store.list_events("web", filter, page(1)).await.unwrap();
        let is_lost = page.items.is_empty() && page.next.as_ref() == Some(&searched[0]);
        assert!(!is_lost);
    }
    changes.abort();
}

#[tokio::test]
async fn lists_what_was_recorded_before_the_lists() {
    let database = TestDatabase::new();
    // The versions without and with the API key of events, but not of jobs.
    for version in [2, 3] {
        database.migrate_to(version).await;
        let mut connection = database.connect().await;
        for (api_key, number) in [("web", 1), ("other", 2)] {
            let id = format!("{version}{number}");
            connection
                .execute(AssertSqlSafe(format!(
                    "INSERT INTO uploads (id, api_key_id, idempotency_key, request_hash, bucket, \
                     key, holds_key, content_type, size, owner, metadata, status, created_at, \
                     expires_at, checks_end_at, check_requested, deletes_file) VALUES \
                     ('upl_{id}', '{api_key}', '{id}', '', 'photos', '{id}', 1, 'image/png', 1, \
                     'ann', '{{}}', 'completed', 0, 0, 0, 0, 0)"
                )))
                .await
                .unwrap();
            connection
                .execute(AssertSqlSafe(format!(
                    "INSERT INTO jobs (id, upload_id, bucket, name, spec, class, status, attempts) \
                     VALUES ('job_{id}', 'upl_{id}', 'photos', 'web', '{{\"kind\":\"probe\"}}', \
                     'image', 'failed', 3)"
                )))
                .await
                .unwrap();
            connection
                .execute(AssertSqlSafe(format!(
                    "INSERT INTO events (id, upload_id, type, payload, status, tries, created_at) \
                     VALUES ('evt_{id}', 'upl_{id}', 'job.failed', '{{}}', 'failed', 24, 0)"
                )))
                .await
                .unwrap();
        }
    }
    // Two nodes that are updated at the same time.
    let (store, _) = tokio::join!(database.open(), database.open());
    for (api_key, number) in [("web", 1), ("other", 2)] {
        let ids = |prefix| [3, 2].map(|version| format!("{prefix}_{version}{number}"));
        let (uploads, _) = uploads_of(&store, api_key, &UploadFilter::default(), page(100)).await;
        assert_eq!(uploads, ids("upl"));
        let jobs = jobs_of(&store, api_key, JobFilter::default()).await;
        assert_eq!(jobs, ids("job"));
        let events = events_of(&store, api_key, EventFilter::default()).await;
        assert_eq!(events, ids("evt"));
    }
}

#[tokio::test]
async fn searches_only_the_rows_of_the_api_key() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let uploads = |filter| List::of_uploads("web", filter);
    let jobs = |filter| List::of_jobs("web", filter);
    let events = |filter| List::of_events("web", filter);
    let request = PageRequest {
        limit: 100,
        before: Some("id".to_owned()),
    };
    for (list, index, columns) in [
        (
            uploads(UploadFilter::default()),
            "uploads_list",
            "api_key_id=? AND status=? AND id<?",
        ),
        (
            uploads(UploadFilter {
                status: Some(UploadStatus::Rejected),
                owner: text("ann"),
                ..UploadFilter::default()
            }),
            "uploads_list",
            "api_key_id=? AND status=? AND id<?",
        ),
        (
            uploads(UploadFilter {
                external_id: text("7"),
                ..UploadFilter::default()
            }),
            "uploads_external_id",
            "api_key_id=? AND external_id=? AND id<?",
        ),
        (
            jobs(JobFilter::default()),
            "jobs_list",
            "api_key_id=? AND status=? AND id<?",
        ),
        (
            jobs(JobFilter {
                upload_id: text("upl_1"),
                ..JobFilter::default()
            }),
            "jobs_upload_name",
            "upload_id=?",
        ),
        (
            events(EventFilter::default()),
            "events_list",
            "api_key_id=? AND status=? AND id<?",
        ),
        (
            events(EventFilter {
                upload_id: text("upl_1"),
                ..EventFilter::default()
            }),
            "events_upload",
            "upload_id=?",
        ),
    ] {
        let searches = list.searches.len();
        for statement in [list.rows(&request, 101), list.last_examined(&request)] {
            let plan = query_plan(&store, &statement.sql).await;
            let found = match store.engine {
                Engine::Sqlite => plan.matches(&format!("INDEX {index} ({columns})")).count(),
                Engine::Postgres => plan.matches(&format!(" {index} on ")).count(),
            };
            assert_eq!(found, searches, "{index}: {plan}");
            // A search for only the API key would read all of its rows.
            let every_row = match store.engine {
                Engine::Sqlite => "(api_key_id=?)",
                Engine::Postgres => "Index Cond: (api_key_id",
            };
            assert!(!plan.contains(every_row), "{plan}");
            assert!(!plan.contains("Seq Scan"), "{plan}");
            assert!(!plan.contains(&format!("SCAN {}\n", list.table)), "{plan}");
        }
    }
}
