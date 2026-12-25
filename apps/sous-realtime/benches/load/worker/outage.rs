//! An interruption that cuts all connections at once, and how the clients come back.

use std::{
    hash::{BuildHasher, RandomState},
    time::Duration,
};

use super::{Worker, clients::Client};

/// The defaults of the official JavaScript SDK, whose
/// [documentation](https://github.com/centrifugal/centrifuge-js#configuration-options) also says
/// that the delay grows with each attempt and has jitter.
const MIN_RETRY_DELAY: Duration = Duration::from_millis(500);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(20);

impl Worker {
    /// Without a word to the server, as when a proxy restarts.
    pub fn cut_connections(&mut self, outage_end: u64) {
        self.outage_end = Some(outage_end);
        for connection in self.connections.drain() {
            let mut client = connection.client;
            client.attempts += 1;
            self.absent.insert((outage_end, client.number), client);
        }
    }

    /// The next client that may connect again.
    pub fn next_absent(&mut self) -> Option<Client> {
        let next = self.absent.first_entry()?;
        let (return_at, _) = *next.key();
        (return_at <= self.shared.now()).then(|| next.remove())
    }

    /// Lets a client that could not come back try again later.
    pub fn retry_later(&mut self, mut client: Client) {
        self.statistics.failed_returns += 1;
        let return_at = self.shared.now() + retry_delay(client.attempts).as_nanos() as u64;
        client.attempts += 1;
        self.absent.insert((return_at, client.number), client);
    }
}

/// `attempts` is at least one.
fn retry_delay(attempts: u32) -> Duration {
    let highest_jitter = MIN_RETRY_DELAY.saturating_mul(1 << (attempts - 1).min(16));
    let share = RandomState::new().hash_one(attempts) as f64 / u64::MAX as f64;
    let delay = MIN_RETRY_DELAY + highest_jitter.min(MAX_RETRY_DELAY).mul_f64(share);
    delay.min(MAX_RETRY_DELAY)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waits_longer_after_each_attempt_and_never_too_long() {
        for (attempts, highest) in [(1, 1000), (2, 1500), (4, 4500), (7, 20_000), (99, 20_000)] {
            let delays = (0..200).map(|_| retry_delay(attempts));
            let delays: Vec<_> = delays.collect();
            let range = MIN_RETRY_DELAY..=Duration::from_millis(highest);
            assert!(delays.iter().all(|delay| range.contains(delay)));
            // The clients do not come back together.
            assert!(delays.iter().max() > delays.iter().min());
        }
    }
}
