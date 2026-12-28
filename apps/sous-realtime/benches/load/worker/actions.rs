//! What the clients do themselves at a fixed rate. Each action returns how many deliveries it should
//! cause, or `None` if nothing was sent.

use super::Worker;
use crate::{
    options::ActivityStyle,
    payload::{self, Stamp},
    protocol::{ENDED, channel_name},
    schedule::Turn,
};

/// A client begins, renews twice, ends and pauses. Each of these takes one round.
const STEPS: u64 = 4;
const LAST_STEP: u64 = STEPS - 1;

impl Worker {
    pub fn publish_as_subscriber(&mut self, sender: u64, stamp: Stamp) -> Option<u64> {
        let payload_len = self.options.payload_len;
        self.command(sender, |id, encoding, channel| {
            let write_data = |out: &mut Vec<u8>| payload::write(stamp, payload_len, out);
            encoding.publish(id, &channel_name(channel), write_data)
        })?;
        Some(self.options.plan.subscribers_per_channel())
    }

    pub fn change_subscription(
        &mut self,
        turn: Turn,
        due_at: u64,
        is_measured: bool,
    ) -> Option<u64> {
        let round = turn.number / self.actions.schedule.senders;
        let is_in_channel = self.options.plan.is_in_channel(round, turn.sender);
        if is_in_channel && round == 0 {
            return None;
        }
        self.command(turn.sender, |id, encoding, channel| {
            let channel = channel_name(channel);
            if is_in_channel {
                encoding.subscribe(id, &channel, None)
            } else {
                encoding.unsubscribe(id, &channel)
            }
        })?;
        let key = self.key_of(turn.sender);
        let unanswered = &mut self.connections[key].unanswered;
        unanswered.push_back(is_measured.then_some(due_at));
        Some(1)
    }

    /// The clients are at different steps, so that all steps happen all the time. A client goes on
    /// for longer than a server or a receiver waits for a renewal.
    pub fn change_activity(&mut self, turn: Turn, style: ActivityStyle, start: u64) -> Option<u64> {
        let plan = &self.options.plan;
        let (channels, subscribers) = (plan.channels, plan.subscribers_per_channel());
        let step = (turn.number / plan.actors + turn.sender + turn.sender / channels) % STEPS;
        // In the first round, a client begins with whatever step it is at, except the last.
        let first_turn = turn.number.checked_sub(step * plan.actors);
        let first_turn = first_turn.unwrap_or(turn.sender);
        let is_begin = first_turn == turn.number;
        if is_begin && step == LAST_STEP {
            return None;
        }
        // It stays the same for a renewal, as the name of a user would.
        let stamp = Stamp {
            due_at: start + self.actions.schedule.due_after(first_turn),
            number: first_turn,
        };
        let payload_len = self.options.payload_len;
        let write_data = |out: &mut Vec<u8>| {
            if step == LAST_STEP {
                out.extend(ENDED);
            } else {
                payload::write(stamp, payload_len, out);
            }
        };
        self.command(turn.sender, |id, encoding, channel| match style {
            ActivityStyle::Publications => {
                encoding.publish(id, &style.feed_name(channel), write_data)
            }
            ActivityStyle::BuiltIn => {
                let channel = channel_name(channel);
                let mut data = format!(r#"{{"channel":"{channel}","kind":"typing""#).into_bytes();
                let method = if step == LAST_STEP {
                    "activity:clear"
                } else {
                    data.extend(br#","data":"#);
                    write_data(&mut data);
                    "activity:set"
                };
                data.push(b'}');
                encoding.rpc(id, method, data)
            }
        })?;
        if step == LAST_STEP {
            self.statistics.expected += subscribers;
        }
        Some(if is_begin { subscribers } else { 0 })
    }
}
