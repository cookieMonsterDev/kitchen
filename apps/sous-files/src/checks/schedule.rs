//! Decides when checks run, and takes the ones that are due.

use std::{num::NonZeroU32, time::Duration};

use jiff::Timestamp;

use crate::{
    model::{Upload, UploadStatus},
    rate::RateLimiter,
    storage::JOIN_TIMEOUT,
    store::{Leased, Store, StoreError, TakenChecks},
};

const FIRST_RETRY_DELAY: Duration = Duration::from_secs(1);
const MAX_DELAY: Duration = Duration::from_secs(15 * 60);

/// How long after its expiry an expired upload is still retried when its bucket fails.
const EXPIRED_RETRY_PERIOD: Duration = Duration::from_secs(24 * 60 * 60);

/// Time between the moment when no more file is expected and the last deletion. It covers clocks
/// that differ.
const LAST_DELETION_DELAY: Duration = Duration::from_secs(60);

/// When to look again for a file that is not there yet. Waiting as long again as the upload
/// is old doubles the delay each time.
pub fn next_check_at(upload: &Upload, first_check_after: Duration, now: Timestamp) -> Timestamp {
    let age = Duration::try_from(now.duration_since(upload.created_at)).unwrap_or_default();
    let delay = age.max(first_check_after).min(MAX_DELAY);
    (now + delay).min(upload.checks_end_at)
}

/// When to try again after a check failed. `None` gives up, which happens only to an
/// expired upload: another signal can still revive it.
pub fn retry_at(upload: &Upload, now: Timestamp) -> Option<Timestamp> {
    let expired_at = match upload.status {
        UploadStatus::Expired => upload.finished_at,
        _ => None,
    };
    let is_given_up = expired_at.is_some_and(|at| now >= at + EXPIRED_RETRY_PERIOD);
    (!is_given_up).then(|| now + retry_delay(upload.tries))
}

/// How long to wait after this many failures of the bucket in a row.
pub fn retry_delay(tries: u32) -> Duration {
    let doublings = tries.saturating_sub(1);
    let delay = FIRST_RETRY_DELAY * 2_u32.saturating_pow(doublings);
    delay.min(MAX_DELAY)
}

/// When to delete a file again after a deletion at `now`. A client can store it once more for as
/// long as the URL works. Providers look at the expiry when a request starts, so a slow one ends
/// later, for which there is the grace period. When the upload was cancelled while a check joined
/// its parts, the provider can store the file too.
pub fn next_deletion_at(upload: &Upload, now: Timestamp) -> Option<Timestamp> {
    let may_be_joined = upload.is_cancelled() && upload.multipart.is_some();
    let joined_at = upload.deleted_at.filter(|_| may_be_joined);
    let joined_at = joined_at.map(|deleted_at| deleted_at + JOIN_TIMEOUT);
    let end = upload.checks_end_at.max(joined_at.unwrap_or_default());
    let last = end + LAST_DELETION_DELAY;
    (now < last).then_some(last)
}

/// Takes the due checks of a bucket: signalled ones first and without a rate limit, then
/// scheduled ones.
pub struct DueChecks {
    store: Store,
    bucket: String,
    lease_duration: Duration,
    /// Only one loop takes these checks, so asking for permits and using them need not be one
    /// step.
    rate: RateLimiter,
}

impl DueChecks {
    pub fn new(
        store: Store,
        bucket: &str,
        lease_duration: Duration,
        scheduled_per_second: NonZeroU32,
    ) -> Self {
        Self {
            store,
            bucket: bucket.to_owned(),
            lease_duration,
            rate: RateLimiter::new(scheduled_per_second),
        }
    }

    pub async fn take(&self, limit: u32) -> Result<Vec<Leased<Upload>>, StoreError> {
        let TakenChecks {
            signalled: mut taken,
            scheduled,
        } = self
            .store
            .take_checks(
                &self.bucket,
                limit,
                self.rate.available().min(limit),
                self.lease_duration,
            )
            .await?;
        self.rate.take(scheduled.len() as u32);
        taken.extend(scheduled);
        Ok(taken)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        model::{Multipart, Rejection},
        store::testing::TestDatabase,
        testing::{LEASE, NO_LIMITS, new_upload, upload},
    };

    const FIRST: Duration = Duration::from_secs(30);

    /// Records an upload whose first scheduled check is due, and returns its ID.
    async fn create(store: &Store, key: &str) -> String {
        let upload = new_upload(key);
        let id = upload.id.clone();
        store.create_upload(upload, NO_LIMITS).await.unwrap();
        id
    }

    #[test]
    fn checks_slow_down_until_the_end_of_the_grace_period() {
        let mut upload = upload();
        upload.checks_end_at = upload.created_at + Duration::from_secs(3600);
        for (age, delay) in [(5, 30), (30, 30), (60, 60), (120, 120), (1000, 900)] {
            let now = upload.created_at + Duration::from_secs(age);
            let expected = now + Duration::from_secs(delay);
            assert_eq!(next_check_at(&upload, FIRST, now), expected);
        }
        let late = upload.checks_end_at - Duration::from_secs(5);
        assert_eq!(next_check_at(&upload, FIRST, late), upload.checks_end_at);
    }

    #[test]
    fn retries_a_failed_bucket_ever_less_often_without_an_end() {
        let mut upload = upload();
        let now = upload.checks_end_at + EXPIRED_RETRY_PERIOD * 2;
        for (tries, delay) in [(1, 1), (2, 2), (5, 16), (100, 900)] {
            upload.tries = tries;
            let expected = now + Duration::from_secs(delay);
            assert_eq!(retry_at(&upload, now), Some(expected));
        }
        upload.status = UploadStatus::Rejected;
        upload.finished_at = Some(upload.created_at);
        assert!(retry_at(&upload, now).is_some());
    }

    #[test]
    fn stops_retrying_an_expired_upload_in_the_end() {
        let mut upload = upload();
        let expired_at = upload.checks_end_at;
        upload.status = UploadStatus::Expired;
        upload.finished_at = Some(expired_at);
        assert!(retry_at(&upload, expired_at).is_some());
        let end = expired_at + EXPIRED_RETRY_PERIOD;
        assert_eq!(retry_at(&upload, end), None);
    }

    #[test]
    fn deletes_again_until_a_slow_request_has_ended() {
        let upload = upload();
        assert!(upload.expires_at < upload.checks_end_at);
        let last = upload.checks_end_at + Duration::from_secs(60);
        for now in [upload.created_at, upload.expires_at, upload.checks_end_at] {
            assert_eq!(next_deletion_at(&upload, now), Some(last));
        }
        assert_eq!(next_deletion_at(&upload, last), None);
    }

    #[test]
    fn deletes_again_after_a_check_may_have_joined_the_parts() {
        let mut upload = upload();
        upload.multipart = Some(Multipart {
            id: "id".to_owned(),
            part_size: 5,
        });
        let now = upload.checks_end_at + Duration::from_secs(60);
        upload.deleted_at = Some(now);
        assert_eq!(next_deletion_at(&upload, now), None, "it was completed");
        upload.rejection = Some(Rejection::cancelled());
        let last = now + JOIN_TIMEOUT + Duration::from_secs(60);
        assert_eq!(next_deletion_at(&upload, now), Some(last));
        assert_eq!(next_deletion_at(&upload, last), None);
    }

    #[tokio::test]
    async fn takes_signalled_checks_first_and_beyond_the_rate() {
        let database = TestDatabase::new();
        let store = database.open().await;
        for number in 0..6 {
            create(&store, &format!("scheduled-{number}")).await;
        }
        for number in 0..4 {
            let id = create(&store, &format!("signalled-{number}")).await;
            store.request_check("web", &id).await.unwrap();
        }
        let checks = DueChecks::new(store, "photos", LEASE, 2.try_into().unwrap());

        let taken = checks.take(3).await.unwrap();
        assert!(taken.iter().all(|t| t.item.key.starts_with("signalled")));
        assert_eq!(taken.len(), 3);
        // One signalled check and two scheduled ones, all the rate allows.
        assert_eq!(checks.take(10).await.unwrap().len(), 3);
    }

    #[tokio::test]
    async fn keeps_permits_that_found_no_due_check() {
        let database = TestDatabase::new();
        let store = database.open().await;
        let checks = DueChecks::new(store.clone(), "photos", LEASE, NonZeroU32::MIN);
        assert!(checks.take(10).await.unwrap().is_empty());

        for key in ["a", "b"] {
            create(&store, key).await;
        }
        assert_eq!(checks.take(10).await.unwrap().len(), 1);
        assert_eq!(checks.take(10).await.unwrap().len(), 0, "beyond the rate");
    }
}
