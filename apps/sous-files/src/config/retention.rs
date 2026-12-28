use std::time::Duration;

use kitchen_config::EnvReader;

/// Less would delete an event soon after the last try of its delivery, which comes after 3 days, and
/// records that a client still asks for.
const MIN_DAYS: u32 = 7;

/// A century.
const MAX_DAYS: u32 = 36_500;

/// How long records are kept: an ended event from its creation, and an upload from the last thing that
/// happened to it. `None` keeps them forever.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Retention {
    pub events: Option<Duration>,
    /// Expired and rejected ones.
    pub failed_uploads: Option<Duration>,
    pub completed_uploads: Option<Duration>,
}

pub fn read(env: &mut EnvReader) -> Retention {
    Retention {
        events: period(env, "EVENT_RETENTION_DAYS"),
        failed_uploads: period(env, "FAILED_UPLOAD_RETENTION_DAYS"),
        completed_uploads: period(env, "COMPLETED_UPLOAD_RETENTION_DAYS"),
    }
}

fn period(env: &mut EnvReader, name: &str) -> Option<Duration> {
    let days: u32 = env.optional_parsed(name)?;
    if !(MIN_DAYS..=MAX_DAYS).contains(&days) {
        env.problem(
            name,
            format!("must be between {MIN_DAYS} and {MAX_DAYS}, or not set to keep the records"),
        );
    }
    Some(Duration::from_secs(u64::from(days) * 24 * 60 * 60))
}
