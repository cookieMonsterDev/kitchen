//! A table of batches in memory.

use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering::Relaxed},
};

use futures_util::FutureExt;

use super::*;

/// Its spacing and escapes would not survive being parsed and serialized again.
pub const BODY: &str = r#"{ "type" : "batch", "data": {"events": ["été \u00e9"]} }"#;

/// For the webhook `main`, before its first try.
pub fn event_batch(lane: Lane) -> EventBatch {
    EventBatch {
        id: EventBatchId::new(),
        webhook: "main".into(),
        lane,
        tries: 1,
        count: 3,
        body: BODY.into(),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RowState {
    Due,
    /// With the lease of the node.
    Held,
    Ended(EventsEnd),
}

#[derive(Default)]
pub struct MemoryQueue {
    rows: Mutex<Vec<(EventBatch, RowState)>>,
    /// The limit of each take.
    pub takes: Mutex<Vec<u32>>,
    /// How many batches each statement ended.
    pub ends: Mutex<Vec<usize>>,
    pub is_failing: AtomicBool,
}

impl MemoryQueue {
    /// Adds a batch that waits for its first try.
    pub fn add_due(&self, batch: &EventBatch) {
        self.add(batch, RowState::Due);
    }

    /// Adds a batch as the recorder does before it hands it over.
    pub fn add_held(&self, batch: &EventBatch) {
        self.add(batch, RowState::Held);
    }

    fn add(&self, batch: &EventBatch, state: RowState) {
        let tries = (state == RowState::Held).into();
        let batch = EventBatch {
            tries,
            ..batch.clone()
        };
        self.rows.lock().unwrap().push((batch, state));
    }

    pub fn row(&self, id: EventBatchId) -> (EventBatch, RowState) {
        let rows = self.rows.lock().unwrap();
        rows.iter().find(|(row, _)| row.id == id).unwrap().clone()
    }

    pub fn state(&self, id: EventBatchId) -> RowState {
        self.row(id).1
    }

    /// The number of batches that nobody has taken.
    pub fn due(&self) -> usize {
        let rows = self.rows.lock().unwrap();
        let due = rows.iter().filter(|(_, state)| *state == RowState::Due);
        due.count()
    }

    /// Ends the wait of a batch, after this many tries.
    pub fn make_due(&self, id: EventBatchId, tries: u32) {
        let mut rows = self.rows.lock().unwrap();
        let row = rows.iter_mut().find(|(row, _)| row.id == id).unwrap();
        row.0.tries = tries;
        row.1 = RowState::Due;
    }

    fn check(&self) -> Result<(), StoreError> {
        if self.is_failing.load(Relaxed) {
            return Err(StoreError::Busy);
        }
        Ok(())
    }
}

impl EventQueue for MemoryQueue {
    fn take_events<'a>(
        &'a self,
        webhook: &'a str,
        limit: u32,
    ) -> BoxFuture<'a, Result<Vec<EventBatch>, StoreError>> {
        async move {
            self.takes.lock().unwrap().push(limit);
            self.check()?;
            let mut rows = self.rows.lock().unwrap();
            let due = rows.iter_mut();
            let mut due: Vec<_> = due
                .filter(|(row, state)| *row.webhook == *webhook && *state == RowState::Due)
                .collect();
            due.sort_by_key(|(row, _)| row.lane);
            let taken = due.into_iter().take(limit as usize).map(|(row, state)| {
                row.tries += 1;
                *state = RowState::Held;
                row.clone()
            });
            Ok(taken.collect())
        }
        .boxed()
    }

    fn end_events(&self, ended: Vec<EventsEnded>) -> BoxFuture<'_, Result<(), StoreError>> {
        async move {
            self.check()?;
            let count = ended.len();
            for EventsEnded { id, end } in ended {
                let mut rows = self.rows.lock().unwrap();
                let row = rows.iter_mut().find(|(row, _)| row.id == id).unwrap();
                assert_eq!(row.1, RowState::Held, "{id} ended twice");
                row.1 = match end {
                    EventsEnd::GivenBack => {
                        row.0.tries -= 1;
                        RowState::Due
                    }
                    end => RowState::Ended(end),
                };
            }
            self.ends.lock().unwrap().push(count);
            Ok(())
        }
        .boxed()
    }
}
