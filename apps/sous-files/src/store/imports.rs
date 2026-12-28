use jiff::Timestamp;
use sqlx::{AnyConnection, AssertSqlSafe};

use super::{
    CreateOutcome, Store, StoreError,
    events::insert_events,
    jobs::insert_jobs,
    row::to_json,
    uploads::{
        GIVES_UP_KEY, NEW_COLUMNS, OWNS_NO_REJECTED_FILE, bind_new_columns, find_repeated_request,
        release_key,
    },
    wake::classes,
};
use crate::model::{File, NewEvent, NewJob, NewUpload};

/// Whether an import gets a file whose key another upload holds. Beside what a new upload needs, the
/// bucket must not have kept the file of the other one, which still belongs to it.
fn gives_up_key() -> String {
    format!("{GIVES_UP_KEY} AND {OWNS_NO_REJECTED_FILE}")
}

/// A verified file that was in the bucket before, with the upload that is to stand for it.
#[derive(Clone, Debug)]
pub struct NewImport {
    pub upload: NewUpload,
    pub file: File,
    pub jobs: Vec<NewJob>,
    pub events: Vec<NewEvent>,
}

impl Store {
    /// The outcome of a request to import a file, if it is certain without a look at the file: the
    /// request was made before, or another upload keeps the bucket key.
    pub async fn find_import_outcome(
        &self,
        api_key_id: &str,
        idempotency_key: &str,
        request_hash: &str,
        (bucket, key): (&str, &str),
    ) -> Result<Option<CreateOutcome>, StoreError> {
        self.read(async |connection| {
            let query = format!(
                "SELECT id FROM uploads \
                 WHERE bucket = $1 AND key = $2 AND holds_key = 1 AND NOT ({}) \
                 UNION ALL SELECT key FROM used_keys WHERE bucket = $1 AND key = $2",
                gives_up_key()
            );
            let holder = sqlx::query(AssertSqlSafe(query))
                .bind(bucket)
                .bind(key)
                .fetch_optional(&mut *connection)
                .await?;
            // Another node can record the same request between the two queries. In the other order,
            // its upload would look like one of somebody else.
            let repeated =
                find_repeated_request(connection, api_key_id, idempotency_key, request_hash);
            let repeated = repeated.await?;
            Ok(repeated.or(holder.map(|_| CreateOutcome::KeyTaken)))
        })
        .await
    }

    /// Records a completed upload. At no time does it wait for a file, because any node may reject
    /// a waiting upload and delete what is at its key.
    pub async fn import_upload(&self, import: NewImport) -> Result<CreateOutcome, StoreError> {
        let bucket = import.upload.bucket.clone();
        let api_key_id = import.upload.api_key_id.clone();
        let job_classes = classes(&import.jobs);
        let outcome = self
            .writer
            .run(import, |import, connection| {
                Box::pin(import_upload(connection, import))
            })
            .await?;
        if let CreateOutcome::Created(_) = outcome {
            self.wake_jobs(&bucket, job_classes);
            self.wake_deliveries(&api_key_id);
        }
        Ok(outcome)
    }
}

async fn import_upload(
    connection: &mut AnyConnection,
    import: &NewImport,
) -> sqlx::Result<CreateOutcome> {
    let upload = &import.upload;
    if !insert_completed(connection, upload, &import.file).await? {
        // The caller looked this up before, but the same request may have come in since.
        let repeated = find_repeated_request(
            connection,
            &upload.api_key_id,
            &upload.idempotency_key,
            &upload.request_hash,
        );
        if let Some(outcome) = repeated.await? {
            return Ok(outcome);
        }
        let Some(checks_end_at) = release_key(connection, upload, &gives_up_key()).await? else {
            return Ok(CreateOutcome::KeyTaken);
        };
        // The URL of the other upload may still work, and nothing else will delete what it stores
        // after the deletion of this upload.
        let upload = NewUpload {
            checks_end_at,
            ..upload.clone()
        };
        if !insert_completed(connection, &upload, &import.file).await? {
            return Ok(CreateOutcome::KeyTaken);
        }
    }
    insert_jobs(connection, &upload.id, &import.jobs).await?;
    insert_events(connection, &upload.id, &import.events).await?;
    Ok(CreateOutcome::Created(Box::new(upload.clone().into())))
}

/// Returns `false` when the request was made before, or another upload holds the bucket key.
async fn insert_completed(
    connection: &mut AnyConnection,
    upload: &NewUpload,
    file: &File,
) -> sqlx::Result<bool> {
    let query = format!(
        "INSERT INTO uploads ({NEW_COLUMNS}, file, finished_at, status, holds_key, \
         check_requested, deletes_file) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, \
         $19, $20, 'completed', 1, 0, 0) \
         ON CONFLICT DO NOTHING"
    );
    let inserted = bind_new_columns(sqlx::query(AssertSqlSafe(query)), upload)
        .bind(to_json(file))
        .bind(Timestamp::now().as_millisecond())
        .execute(connection)
        .await?;
    Ok(inserted.rows_affected() == 1)
}
