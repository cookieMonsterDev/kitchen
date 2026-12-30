//! Campaign batch feeder loop (Phase 2B).
//!
//! One loop runs per node, woken by `NextDue.campaigns` and campaign creation/resume. For each due
//! active part it checks provider-scoped backpressure before reading a 5,000-row audience page
//! outside of any transaction, then compare-and-swaps the cursor and inserts up to 1,000-recipient
//! `open_messages` batches (never splitting a user across two batches) in one transaction.

use std::{sync::Arc, time::Duration};

use tokio::{
    sync::Notify,
    time::{Instant, sleep_until},
};

use super::{MAX_BATCH_RECIPIENTS, effective_speed, split_batches};
use crate::{
    config::Apps,
    dispatch::Dispatcher,
    message::{Content, InCampaign, Message, Positions},
    model::{AppName, Lane, MessageId, Millis, now},
    outage::OutageLog,
    reason::Reason,
    shutdown::Shutdown,
    store::{DuePart, FeedBatch, FeedOutcome, FeedPart, PageOf, Store},
    story::Story,
};

/// Maximum queued lane-2 batches buffered per `(app, provider)` before backpressure pauses feeding.
const MAX_QUEUED_BATCHES: usize = 3;

/// Maximum due parts fetched per turn.
const DUE_PARTS_LIMIT: u32 = 64;

/// Re-check interval while a due part is paused by backpressure.
const BACKPRESSURE_POLL: Duration = Duration::from_millis(100);

/// Periodic completion-detection sweep interval.
const FINISH_CHECK_INTERVAL: Duration = Duration::from_secs(10);

/// Backoff after a transient database error.
const ERROR_POLL: Duration = Duration::from_secs(1);

/// Feeds due campaign parts into lane-2 `open_messages` batches on this node.
pub struct Feeder {
    store: Store,
    dispatcher: Arc<Dispatcher<Store>>,
    apps: Apps,
    wake: Arc<Notify>,
    outages: Arc<OutageLog>,
}

impl Feeder {
    pub fn new(
        store: Store,
        dispatcher: Arc<Dispatcher<Store>>,
        apps: Apps,
        wake: Arc<Notify>,
        outages: Arc<OutageLog>,
    ) -> Self {
        Self {
            store,
            dispatcher,
            apps,
            wake,
            outages,
        }
    }

    pub async fn run(self, shutdown: Shutdown) {
        let app_names: Vec<AppName> = self.apps.keys().cloned().collect();
        let mut last_finish_check = Instant::now();

        while !shutdown.stop.is_cancelled() {
            if last_finish_check.elapsed() >= FINISH_CHECK_INTERVAL {
                match self.store.finish_running_campaigns(&app_names).await {
                    Ok(_) => self.outages.record_success(),
                    Err(error) => self.outages.record_failure(&error),
                }
                last_finish_check = Instant::now();
            }

            let parts = match self.store.due_campaign_parts(now(), DUE_PARTS_LIMIT).await {
                Ok(parts) => {
                    self.outages.record_success();
                    parts
                }
                Err(error) => {
                    self.outages.record_failure(&error);
                    let until = Instant::now() + ERROR_POLL;
                    tokio::select! {
                        () = shutdown.stop.cancelled() => return,
                        () = self.wake.notified() => {},
                        () = sleep_until(until) => {},
                    }
                    continue;
                }
            };

            let mut keep_going = false;
            let mut had_backpressure = false;
            let mut next_speed_wake: Option<Instant> = None;

            for part in parts {
                if shutdown.stop.is_cancelled() {
                    return;
                }
                match self.process_part(part).await {
                    PartStep::Continue => keep_going = true,
                    PartStep::SpeedWait(until) => {
                        next_speed_wake = Some(match next_speed_wake {
                            Some(earlier) => earlier.min(until),
                            None => until,
                        });
                    }
                    PartStep::Backpressure => had_backpressure = true,
                    PartStep::Done => {}
                }
            }

            if keep_going {
                continue;
            }

            let mut deadline = last_finish_check + FINISH_CHECK_INTERVAL;
            if had_backpressure {
                deadline = deadline.min(Instant::now() + BACKPRESSURE_POLL);
            }
            if let Some(speed_at) = next_speed_wake {
                deadline = deadline.min(speed_at);
            }
            tokio::select! {
                () = shutdown.stop.cancelled() => return,
                () = self.wake.notified() => {},
                () = sleep_until(deadline) => {},
            }
        }
    }

    async fn process_part(&self, part: DuePart) -> PartStep {
        // Backpressure check BEFORE reading a page: check lane-2 queue depth and THIS provider's
        // target state so a downed/throttled provider stops only its own part.
        if let Some(reason) =
            self.dispatcher
                .campaign_backpressure(&part.app, part.provider, MAX_QUEUED_BATCHES)
        {
            if part.reason.as_deref() != Some(reason.code())
                && let Err(error) = self
                    .store
                    .set_part_reason(part.campaign_id, part.number, Some(reason))
                    .await
            {
                self.outages.record_failure(&error);
            }
            return PartStep::Backpressure;
        }

        // Read a page of up to 5,000 rows OUTSIDE of any transaction.
        let page_of = PageOf {
            app: &part.app,
            audience: &part.audience,
            provider: Some(part.provider),
            zones: part.zones.as_ref(),
        };
        let page = match self.store.page(&page_of, part.cursor.as_ref()).await {
            Ok(page) => {
                self.outages.record_success();
                page
            }
            Err(error) => {
                self.outages.record_failure(&error);
                return PartStep::Backpressure;
            }
        };

        let devices = page.recipients.len() as u32;
        let chunks = split_batches(page.recipients, MAX_BATCH_RECIPIENTS);
        let node = self.store.lease().node();
        let base_id = MessageId::new();
        let expires_at = part.starts_at.saturating_add(part.lifetime);

        let mut messages = Vec::with_capacity(chunks.len());
        for (index, recipients) in chunks.into_iter().enumerate() {
            let batch_no = part.batches.saturating_add(index as u32);
            let mut options = part.options.clone().unwrap_or_default();
            options.part = Some(part.number);
            options.batch = Some(batch_no);
            messages.push(Arc::new(Message {
                id: base_id.nth(index as u32),
                app: part.app.clone(),
                lane: Lane::Campaign,
                urgency: part.urgency,
                category: part.category.clone(),
                replace_id: part.replace_id,
                expires_at,
                recipients,
                content: clone_content(&part.content),
                is_partial: false,
                story: Story::default(),
                traceparent: None,
                campaign: Some(InCampaign {
                    id: part.campaign_id,
                    part: part.number,
                    batch: batch_no,
                }),
                options: Some(Box::new(options)),
                done: Positions::default(),
            }));
        }

        let reservation = if messages.is_empty() {
            None
        } else {
            let bytes: usize = messages.iter().map(|m| m.memory()).sum();
            Some(
                self.dispatcher
                    .reserve(node, &part.app, Lane::Campaign, messages.len(), bytes),
            )
        };
        let waits_reason = reservation
            .as_ref()
            .and_then(|res| res.as_ref().err().copied());
        let feed_batches: Vec<FeedBatch> = messages
            .iter()
            .map(|message| FeedBatch {
                message: Arc::clone(message),
                waits_reason,
            })
            .collect();

        let at = now();
        let speed = effective_speed(
            part.speed,
            self.apps.get(&part.app).map(Arc::as_ref),
            part.provider,
        );
        let part_done = page.last.is_none();
        let (next_due, part_reason) = next_part_due(part.due_at, at, devices, speed, part_done);

        let feed = FeedPart {
            campaign_id: part.campaign_id,
            app: part.app.clone(),
            name: part.name.clone(),
            campaign_status: part.status,
            part: part.number,
            old_cursor: part.cursor,
            new_cursor: page.last,
            next_due,
            part_reason,
            scanned: page.scanned,
            devices,
            batches: feed_batches,
            node,
        };

        match self.store.feed_part(feed).await {
            Ok(FeedOutcome::Fed { part_done }) => {
                self.outages.record_success();
                if let Some(reserved) = reservation {
                    match reserved {
                        Ok(reservation) => {
                            self.dispatcher
                                .send_campaign(messages, part.provider, reservation);
                        }
                        Err(_) => self.dispatcher.wake(),
                    }
                }
                if part_done {
                    PartStep::Done
                } else if next_due > at {
                    let wait = Duration::from_millis((next_due - at) as u64);
                    PartStep::SpeedWait(Instant::now() + wait)
                } else {
                    PartStep::Continue
                }
            }
            Ok(FeedOutcome::LostRace) => {
                // Drop `reservation` and immediately re-read due parts.
                drop(reservation);
                PartStep::Continue
            }
            Err(error) => {
                drop(reservation);
                self.outages.record_failure(&error);
                PartStep::Backpressure
            }
        }
    }
}

enum PartStep {
    /// More pages of this part are due right now (or another node won the CAS race).
    Continue,
    /// Part is rate-limited until this instant.
    SpeedWait(Instant),
    /// Part paused by backpressure; re-check after ~100 ms.
    Backpressure,
    /// Part reached the end of its audience.
    Done,
}

/// Computes the next `due_at` and optional `campaign_parts.reason` after feeding `devices` from a
/// page. Uses `part_due_at` as the base when recently due (avoiding drift) and resets to `now`
/// after a pause or backpressure stall (avoiding bursts).
pub fn next_part_due(
    part_due_at: Millis,
    at: Millis,
    devices: u32,
    speed: Option<u32>,
    part_done: bool,
) -> (Millis, Option<Reason>) {
    if part_done {
        return (at, None);
    }
    let Some(speed) = speed.filter(|&speed| speed > 0) else {
        return (part_due_at.max(at), None);
    };
    if devices == 0 {
        return (part_due_at.max(at), None);
    }
    let delay_ms = (i64::from(devices) * 60_000) / i64::from(speed);
    let base = if part_due_at >= at - 1_000 {
        part_due_at
    } else {
        at
    };
    let next_due = base.saturating_add(delay_ms);
    let reason = (next_due > at).then_some(Reason::CampaignSpeed);
    (next_due, reason)
}

fn clone_content(content: &Content) -> Content {
    Content {
        title: content.title.clone(),
        subtitle: content.subtitle.clone(),
        text: content.text.clone(),
        data: content.data.clone(),
        link: content.link.clone(),
        extras: content.extras.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_part_due_enforces_speed_without_drift_or_burst() {
        // 60,000 devices/min = 1,000/s. 5,000 devices -> 5,000 ms delay.
        let (due, reason) = next_part_due(10_000, 10_020, 5_000, Some(60_000), false);
        assert_eq!(due, 15_000);
        assert_eq!(reason, Some(Reason::CampaignSpeed));

        // After a 30s stall, base resets to `at` so there is no catch-up burst.
        let (due, reason) = next_part_due(10_000, 40_000, 5_000, Some(60_000), false);
        assert_eq!(due, 45_000);
        assert_eq!(reason, Some(Reason::CampaignSpeed));

        // Done part clears reason and stops advancing.
        let (due, reason) = next_part_due(10_000, 10_020, 5_000, Some(60_000), true);
        assert_eq!(due, 10_020);
        assert_eq!(reason, None);

        // Unlimited speed has no wait and no reason.
        let (due, reason) = next_part_due(10_000, 10_020, 5_000, None, false);
        assert_eq!(due, 10_020);
        assert_eq!(reason, None);
    }
}
