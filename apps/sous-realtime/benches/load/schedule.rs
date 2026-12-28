//! When each message is due, and which thread sends it.

const NANOSECONDS: u64 = 1_000_000_000;

/// The share of a thread in the messages of a scenario.
///
/// Message `n` is due `n / rate` seconds after the start, and sender `n % senders` sends it. A
/// sender is a connection that publishes, or stands for a thread that publishes through the
/// server API. Sender `s` belongs to thread `s % threads`.
#[derive(Clone, Debug)]
pub struct Schedule {
    pub rate: u64,
    /// The number of messages of all threads.
    pub total: u64,
    pub senders: u64,
    pub threads: u64,
    pub thread: u64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Turn {
    pub number: u64,
    pub sender: u64,
    /// In nanoseconds after the start.
    pub due_after: u64,
}

impl Schedule {
    pub fn first(&self) -> Option<Turn> {
        self.turn(0, self.thread)
    }

    pub fn after(&self, turn: Turn) -> Option<Turn> {
        let round = turn.number / self.senders;
        let sender = turn.sender + self.threads;
        if sender < self.senders {
            self.turn(round, sender)
        } else {
            self.turn(round + 1, self.thread)
        }
    }

    /// When a message is due, in nanoseconds after the start.
    pub fn due_after(&self, number: u64) -> u64 {
        (u128::from(number) * u128::from(NANOSECONDS) / u128::from(self.rate)) as u64
    }

    fn turn(&self, round: u64, sender: u64) -> Option<Turn> {
        let number = round * self.senders + sender;
        (sender < self.senders && number < self.total).then(|| Turn {
            number,
            sender,
            due_after: self.due_after(number),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn threads_share_all_messages_without_overlap() {
        for (senders, threads) in [(1, 3), (3, 3), (10, 3), (7, 1), (2, 5)] {
            let mut numbers = Vec::new();
            for thread in 0..threads {
                let schedule = Schedule {
                    rate: 1000,
                    total: 101,
                    senders,
                    threads,
                    thread,
                };
                let turns = std::iter::successors(schedule.first(), |&turn| schedule.after(turn));
                let turns: Vec<_> = turns.collect();
                assert!(turns.is_sorted_by_key(|turn| turn.due_after));
                for turn in turns {
                    assert_eq!(turn.sender, turn.number % senders);
                    assert_eq!(turn.sender % threads, thread);
                    assert_eq!(turn.due_after, turn.number * 1_000_000);
                    numbers.push(turn.number);
                }
            }
            numbers.sort_unstable();
            assert!(numbers.into_iter().eq(0..101));
        }
    }
}
