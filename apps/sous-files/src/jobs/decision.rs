//! Decides what to record about an attempt to run a job.

use std::{io, ops::RangeInclusive, time::Duration};

use jiff::Timestamp;

use crate::{
    media::MediaError,
    model::{JobError, MAX_ATTEMPTS, Output},
    storage::StorageError,
};

/// The waits after the attempts in which ffmpeg failed. The last one has none.
const RETRY_DELAYS: [Duration; MAX_ATTEMPTS as usize - 1] =
    [Duration::from_secs(10), Duration::from_secs(60)];

const MIN_POSTPONEMENT: Duration = Duration::from_secs(5);
const MAX_POSTPONEMENT: Duration = Duration::from_secs(15 * 60);

/// Shortens each postponement by a random part, so that jobs that filled the disk together do
/// not return together.
const JITTER: RangeInclusive<f64> = 0.5..=1.0;

/// How long a job is postponed before it fails.
const POSTPONEMENT_PERIOD: Duration = Duration::from_secs(24 * 60 * 60);

/// Why an attempt made no outputs.
#[derive(Debug, PartialEq)]
pub enum Failure {
    /// Another attempt cannot help.
    Final(JobError),
    /// ffmpeg failed, perhaps only this time.
    Conversion(String),
    /// The bucket or this node failed, which says nothing about the file.
    Environment(String),
}

#[derive(Debug, PartialEq)]
pub enum Decision {
    Finish(Result<Vec<Output>, JobError>),
    Retry {
        at: Timestamp,
        reason: String,
    },
    /// Like a retry, but the attempt does not count.
    Postpone {
        at: Timestamp,
        reason: String,
    },
}

impl Failure {
    /// The last allowed attempt has ended with its node.
    pub fn interrupted() -> Self {
        Self::Final(job_error("interrupted", "the last attempt was interrupted"))
    }
}

impl From<StorageError> for Failure {
    fn from(error: StorageError) -> Self {
        match error {
            StorageError::Changed | StorageError::Unreadable => {
                Self::Final(job_error("file_changed", error))
            }
            StorageError::Unavailable(_) | StorageError::LocalFile(_) => {
                Self::Environment(error.to_string())
            }
        }
    }
}

impl From<MediaError> for Failure {
    fn from(error: MediaError) -> Self {
        match error {
            MediaError::InvalidFile(_) => Self::Final(job_error("invalid_file", error)),
            MediaError::LimitExceeded(_) => Self::Final(job_error("limit_exceeded", error)),
            MediaError::MissingTrack(_) => Self::Final(job_error("missing_track", error)),
            MediaError::Failed(_) | MediaError::Stopped(_) => Self::Conversion(error.to_string()),
            MediaError::Environment(_) => Self::Environment(error.to_string()),
        }
    }
}

impl From<io::Error> for Failure {
    fn from(error: io::Error) -> Self {
        StorageError::from(error).into()
    }
}

/// `attempts` includes the one that ended with `result` at `now`. `blocked_since` is set when
/// the environment failed the attempts before it, too.
pub fn decide(
    result: Result<Vec<Output>, Failure>,
    attempts: u32,
    blocked_since: Option<Timestamp>,
    now: Timestamp,
) -> Decision {
    let error = match result {
        Ok(outputs) => return Decision::Finish(Ok(outputs)),
        Err(Failure::Final(error)) => error,
        Err(Failure::Conversion(reason)) => {
            let attempts_before = attempts.saturating_sub(1) as usize;
            if let Some(delay) = RETRY_DELAYS.get(attempts_before) {
                let at = now + *delay;
                return Decision::Retry { at, reason };
            }
            job_error("conversion_failed", reason)
        }
        Err(Failure::Environment(reason)) => {
            let blocked_for = now.duration_since(blocked_since.unwrap_or(now));
            let blocked_for = Duration::try_from(blocked_for).unwrap_or_default();
            if blocked_for < POSTPONEMENT_PERIOD {
                // Waiting as long again makes the wait ever longer.
                let delay = blocked_for.clamp(MIN_POSTPONEMENT, MAX_POSTPONEMENT);
                let at = now + delay.mul_f64(rand::random_range(JITTER));
                return Decision::Postpone { at, reason };
            }
            // The reason is only for the logs: it can name the parts of this installation.
            job_error("unavailable", "the bucket or the server failed for a day")
        }
    };
    Decision::Finish(Err(error))
}

fn job_error(code: &str, message: impl ToString) -> JobError {
    JobError {
        code: code.to_owned(),
        message: message.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const START: Timestamp = Timestamp::UNIX_EPOCH;

    /// Decides about a job that has been blocked for so long.
    fn decide_after(failure: Failure, attempts: u32, blocked_for: Duration) -> Decision {
        decide(Err(failure), attempts, Some(START), START + blocked_for)
    }

    fn code(decision: Decision) -> String {
        match decision {
            Decision::Finish(Err(error)) => error.code,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn fails_at_once_when_the_file_is_the_reason() {
        let text = String::new;
        for (failure, expected) in [
            (MediaError::InvalidFile(text()).into(), "invalid_file"),
            (MediaError::LimitExceeded(text()).into(), "limit_exceeded"),
            (MediaError::MissingTrack(text()).into(), "missing_track"),
            (StorageError::Changed.into(), "file_changed"),
            (Failure::interrupted(), "interrupted"),
        ] {
            assert_eq!(code(decide_after(failure, 1, Duration::ZERO)), expected);
        }
    }

    #[test]
    fn repeats_a_failed_conversion_twice() {
        for failure in [MediaError::Failed, MediaError::Stopped] {
            let failure = || Failure::from(failure("exit status 1".to_owned()));
            for (attempts, seconds) in [(1, 10), (2, 60)] {
                let expected = Decision::Retry {
                    at: START + Duration::from_secs(seconds),
                    reason: "exit status 1".to_owned(),
                };
                let decision = decide(Err(failure()), attempts, None, START);
                assert_eq!(decision, expected);
            }
            let last = decide(Err(failure()), MAX_ATTEMPTS, None, START);
            assert_eq!(code(last), "conversion_failed");
        }
    }

    /// At most so many seconds, and at least half of them.
    fn assert_waits(at: Timestamp, now: Timestamp, seconds: u64) {
        let delay = Duration::from_secs(seconds);
        assert!((now + delay / 2..=now + delay).contains(&at), "{at}");
    }

    #[test]
    fn postpones_a_job_ever_longer_for_a_day() {
        let failures = || {
            [
                StorageError::Unavailable("it answered 503".to_owned()).into(),
                MediaError::Environment(io::ErrorKind::NotFound.into()).into(),
                io::Error::from(io::ErrorKind::StorageFull).into(),
            ]
        };
        let postponed_to = |decision| match decision {
            Decision::Postpone { at, .. } => at,
            other => panic!("{other:?}"),
        };
        for (seconds, delay) in [(0, 5), (7, 7), (600, 600), (86_399, 900)] {
            let blocked_for = Duration::from_secs(seconds);
            for failure in failures() {
                let decision = decide_after(failure, MAX_ATTEMPTS, blocked_for);
                assert_waits(postponed_to(decision), START + blocked_for, delay);
            }
        }
        for failure in failures() {
            let first = decide(Err(failure), 1, None, START);
            assert_waits(postponed_to(first), START, 5);
        }
        for failure in failures() {
            let last = decide_after(failure, 1, POSTPONEMENT_PERIOD);
            assert_eq!(code(last), "unavailable");
        }
    }
}
