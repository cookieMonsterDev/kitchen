//! What a message would do now.

use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};

use http::HeaderMap;
use serde_json::Value;

use super::{
    Dispatcher, Records,
    clock::Time,
    loader::{Devices, Look, MAX_RECIPIENTS, Way},
    outbox::Rehearsal,
};
use crate::{
    decision::{End, MessageFacts, Verdict},
    message::{Device, Message},
    model::{Lane, Millis, ProviderKind},
    providers::{Prepared, Provider, TargetKey},
    reason::Reason,
    store::{Asked, StoreError},
};

#[derive(Debug, Default)]
pub struct Preview {
    pub devices: Vec<PreviewDevice>,
    /// Those that are not in the list.
    pub more: u32,
    pub counts: PreviewCounts,
    pub payloads: Vec<PreviewPayload>,
    pub assumptions: Vec<Assumption>,
}

#[derive(Debug)]
pub struct PreviewDevice {
    pub user: Box<str>,
    /// `None` when the verdict is about the user, and the message names no device.
    pub device: Option<Box<str>>,
    pub provider: Option<ProviderKind>,
    pub verdict: Verdict,
    /// The position of its payload. `None` when it gets nothing.
    pub payload: Option<usize>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct PreviewCounts {
    pub send: u32,
    pub wait: u32,
    pub fail: u32,
    pub expire: u32,
    pub skip: u32,
    pub replace: u32,
    pub reasons: BTreeMap<Reason, u32>,
}

/// A request that would go out now, without what differs between devices, above all addresses and keys.
#[derive(Debug)]
pub struct PreviewPayload {
    pub provider: ProviderKind,
    pub size: usize,
    pub limit: usize,
    pub headers: HeaderMap,
    pub body: Value,
}

/// A fact that the preview takes for granted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Assumption {
    ProviderDecides,
    TargetStateOfThisNode,
}

impl Assumption {
    pub const fn code(self) -> &'static str {
        match self {
            Self::ProviderDecides => "provider_decides",
            Self::TargetStateOfThisNode => "target_state_of_this_node",
        }
    }

    pub const fn sentence(self) -> &'static str {
        match self {
            Self::ProviderDecides => "The provider can still refuse a message.",
            Self::TargetStateOfThisNode => {
                "A provider is paused or slow on this node, other messages are in front, or the message has too many devices to send all at once. So it may wait, or wait for another time than shown. Other nodes may see it differently."
            }
        }
    }
}

impl Preview {
    fn count(&mut self, verdict: Verdict) {
        let counts = &mut self.counts;
        let (count, reason) = match verdict {
            Verdict::Send => (&mut counts.send, None),
            Verdict::Wait { reason, .. } => (&mut counts.wait, Some(reason)),
            Verdict::End { end, reason } => match end {
                End::Failed => (&mut counts.fail, Some(reason)),
                End::Expired => (&mut counts.expire, Some(reason)),
                End::Skipped => (&mut counts.skip, Some(reason)),
                End::Replaced => (&mut counts.replace, Some(reason)),
            },
        };
        *count += 1;
        if let Some(reason) = reason {
            *counts.reasons.entry(reason).or_default() += 1;
        }
    }
}

impl PreviewPayload {
    fn of(provider: &dyn Provider, prepared: &Prepared, now: Millis) -> Self {
        let (headers, body) = provider.shared(prepared, now);
        let text = || String::from_utf8_lossy(&body).into_owned();
        Self {
            provider: provider.kind(),
            size: prepared.size,
            limit: prepared.limit,
            headers,
            body: serde_json::from_slice(&body).unwrap_or_else(|_| Value::String(text())),
        }
    }
}

impl<R: Records> Dispatcher<R> {
    /// Runs all rules for a message that is not stored, and sends nothing. At most `limit` devices are
    /// in the answer.
    pub async fn preview(&self, message: &Message, limit: usize) -> Result<Preview, StoreError> {
        let mut preview = Preview::default();
        let mut look = Look::new(message, self.hub.providers_of(&message.app));
        let mut payloads = Vec::<Arc<Prepared>>::new();
        let mut rehearsals = HashMap::<TargetKey, Rehearsal>::new();
        for recipients in message.recipients.chunks(MAX_RECIPIENTS) {
            let asked = recipients.iter().map(|recipient| Asked {
                app: &message.app,
                user: &recipient.user,
                device: recipient.device.as_deref(),
            });
            let asked: Vec<_> = asked.collect();
            // Urgent messages do not wait for a preview.
            let mut devices = Devices::read(&self.records, Lane::Direct, &asked).await?;
            let now = Time::now();
            let mut state_of = |way: &Way<'_>, device: &Device, facts: &MessageFacts| {
                let new = || {
                    let target = way.provider.connection_to(&way.target);
                    Rehearsal::new(&target, &**way.provider, &self.hub)
                };
                let rehearsal = rehearsals.entry(way.target.clone()).or_insert_with(new);
                let open = self.targets.find(&way.target);
                rehearsal.state_for(open.as_deref(), device, facts, now, &self.hub)
            };
            let (mut of_user, mut decided) = (Vec::new(), Vec::new());
            for (position, recipient) in recipients.iter().enumerate() {
                devices.take(position, &mut of_user);
                look.decide(
                    recipient,
                    &mut of_user,
                    now.millis,
                    &mut state_of,
                    &mut decided,
                );
                for decided in decided.drain(..) {
                    preview.count(decided.verdict);
                    let is_end = matches!(decided.verdict, Verdict::End { .. });
                    let payload = decided.way.filter(|_| !is_end).map(|way| {
                        let is_it = |other: &Arc<Prepared>| Arc::ptr_eq(other, &way.prepared);
                        payloads.iter().position(is_it).unwrap_or_else(|| {
                            let payload =
                                PreviewPayload::of(&**way.provider, &way.prepared, now.millis);
                            preview.payloads.push(payload);
                            payloads.push(way.prepared);
                            payloads.len() - 1
                        })
                    });
                    if preview.devices.len() == limit {
                        preview.more += 1;
                        continue;
                    }
                    let provider = decided.device.as_ref().and_then(Device::provider);
                    let device = decided.device.map(|device| device.id);
                    preview.devices.push(PreviewDevice {
                        user: recipient.user.clone(),
                        provider,
                        device: device.or_else(|| recipient.device.clone()),
                        verdict: decided.verdict,
                        payload,
                    });
                }
            }
        }
        let goes_out = preview.counts.send + preview.counts.wait > 0;
        // Those that wait to be loaded can be for any target. Without room, this message waits in the
        // table, behind those of all apps.
        let (app, lane) = (&message.app, message.lane);
        let free = self.intake.budget.free(lane);
        let is_loader_busy = self.targets.holds(app, lane).is_some()
            || self.intake.queue(lane).has(app)
            || free.count == 0
            || free.bytes < message.memory();
        let is_uncertain = rehearsals.values().any(Rehearsal::is_uncertain)
            || !self.targets.have_room_for(rehearsals.keys())
            || (is_loader_busy && goes_out);
        let assumptions = [
            (Assumption::ProviderDecides, goes_out),
            (Assumption::TargetStateOfThisNode, is_uncertain),
        ];
        let assumptions = assumptions.into_iter().filter(|(_, holds)| *holds);
        preview.assumptions = assumptions.map(|(assumption, _)| assumption).collect();
        Ok(preview)
    }
}
