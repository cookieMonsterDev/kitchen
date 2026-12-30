//! Decides for each message, user and device: send now, wait, or end. Sending, retries, the preview and
//! "why not" all ask here, so they cannot disagree.
//!
//! The functions are pure: they read no clock, no database and no lock.

use crate::{
    message::Device,
    model::{Lane, Millis, Status},
    reason::{Reason, Refusal},
};

/// A message that expires when it is accepted gets one try. After this time, it is too late for that.
const TIME_FOR_ONE_TRY: Millis = 5_000;

/// Until the next try with a message or a device that this version cannot read. A newer node may take it
/// then.
pub const PAUSE_OF_UNREADABLE: Millis = 60_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Send,
    /// A wait that would end after the message expires is an end at once, so nobody waits for what
    /// cannot happen.
    Wait {
        until: Millis,
        reason: Reason,
    },
    End {
        end: End,
        reason: Reason,
    },
}

/// How a delivery ends without a request to a provider.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum End {
    Failed,
    Expired,
    Skipped,
    Replaced,
}

impl From<End> for Status {
    fn from(end: End) -> Self {
        match end {
            End::Failed => Self::Failed,
            End::Expired => Self::Expired,
            End::Skipped => Self::Skipped,
            End::Replaced => Self::Replaced,
        }
    }
}

pub struct MessageFacts {
    /// Whether the app is still in the configuration.
    pub is_app_known: bool,
    pub lane: Lane,
    /// When it was accepted.
    pub due_at: Millis,
    pub expires_at: Millis,
    /// Whether a provider got a request for the delivery that this is about.
    pub was_tried: bool,
}

impl MessageFacts {
    fn has_lifetime(&self) -> bool {
        // Lifetimes are whole seconds, so less than one is none.
        self.expires_at - self.due_at >= 500
    }

    /// From when on it is not sent any more.
    pub fn ends_at(&self) -> Millis {
        if self.has_lifetime() {
            self.expires_at
        } else {
            self.due_at + TIME_FOR_ONE_TRY
        }
    }
}

pub struct UserFacts<'a> {
    /// Of the user, or only the one that the message names. Removed ones too.
    pub devices: &'a [Device],
    pub asked_device: Option<&'a str>,
}

pub struct DeviceFacts<'a> {
    pub device: &'a Device,
    /// Whether the app has credentials for the provider of the device.
    pub is_configured: bool,
    /// Why the message could not be prepared for the device.
    pub refusal: Option<&'a Refusal>,
}

/// The state of the target of a device.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TargetState {
    /// The end of a wait, and its reason: of a pause of the target, of one that the provider asked for
    /// this device, or of an estimated one, because the target is slow.
    pub paused: Option<(Millis, Reason)>,
}

/// The rules for the message as a whole.
pub fn decide_message(message: &MessageFacts, now: Millis) -> Verdict {
    if !message.is_app_known {
        return fail(Reason::AppNotConfigured);
    }
    if now >= message.ends_at() {
        return Verdict::End {
            end: End::Expired,
            reason: Reason::Expired,
        };
    }
    Verdict::Send
}

/// The rules for one user, after those of the message.
pub fn decide_user(_: &MessageFacts, user: &UserFacts<'_>, _: Millis) -> Verdict {
    if user.devices.is_empty() {
        return fail(Reason::NoDevice);
    }
    if user.devices.iter().any(is_registered) {
        return Verdict::Send;
    }
    fail(match user.asked_device {
        Some(_) => Reason::DeviceRemoved,
        None => Reason::AllDevicesRemoved,
    })
}

/// The rules for one device, after those of its user.
pub fn decide_device(
    message: &MessageFacts,
    device: &DeviceFacts<'_>,
    target: &TargetState,
    now: Millis,
) -> Verdict {
    if !is_registered(device.device) {
        return fail(Reason::DeviceRemoved);
    }
    if device.device.address.is_none() {
        let until = now + PAUSE_OF_UNREADABLE;
        return decide_wait(message, until, Reason::StoredDataUnreadable);
    }
    if !device.is_configured {
        return fail(Reason::ProviderNotConfigured);
    }
    if let Some(refusal) = device.refusal {
        return fail(refusal.reason);
    }
    match target.paused {
        Some((until, reason)) if until > now => decide_wait(message, until, reason),
        _ => Verdict::Send,
    }
}

/// The rule for a delivery that cannot go before `until`, because of its provider or of this server.
pub fn decide_wait(message: &MessageFacts, until: Millis, reason: Reason) -> Verdict {
    if reason == Reason::EndpointBlocked {
        return fail(reason);
    }
    let has_another_try = message.has_lifetime() || !message.was_tried;
    if until < message.ends_at() && has_another_try {
        return Verdict::Wait { until, reason };
    }
    if is_from_provider(reason) {
        return fail(reason);
    }
    Verdict::End {
        end: End::Expired,
        reason: Reason::Expired,
    }
}

/// Whether a device can still get messages. The others only tell why it cannot.
pub fn is_registered(device: &Device) -> bool {
    device.removed.is_none()
}

/// Whether a provider makes a delivery wait, and not this server. A device that cannot be read counts as
/// that, so that the message ends with this reason.
pub fn is_from_provider(reason: Reason) -> bool {
    !matches!(
        reason,
        Reason::ServerBusy
            | Reason::NodeStopped
            | Reason::ServerRestarted
            | Reason::InternalError
            | Reason::SpeedLimit
            | Reason::ProviderBusy
            | Reason::Scheduled
            | Reason::CampaignSpeed
            | Reason::CampaignPaused
            | Reason::QuietHours
            | Reason::Grouping
            | Reason::WaitingForUser
            | Reason::DeviceOffline
    )
}

fn fail(reason: Reason) -> Verdict {
    Verdict::End {
        end: End::Failed,
        reason,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        reason::StoredReason,
        testing::{apns, device},
    };

    const NOW: Millis = 1_798_538_400_000;

    const END: fn(End, Reason) -> Verdict = |end, reason| Verdict::End { end, reason };

    fn facts() -> MessageFacts {
        MessageFacts {
            is_app_known: true,
            lane: Lane::Direct,
            due_at: NOW,
            expires_at: NOW + 60_000,
            was_tried: false,
        }
    }

    fn removed(id: &str) -> Device {
        Device {
            address: None,
            removed: Some((NOW, StoredReason::from(Reason::DeviceGone))),
            ..device("ann", id, apns("t"))
        }
    }

    #[test]
    fn a_message_stops_by_the_first_rule_that_fits() {
        let known = facts();
        assert_eq!(decide_message(&known, NOW), Verdict::Send);
        let mut message = facts();
        message.expires_at = NOW + 1_000;
        assert_eq!(
            decide_message(&message, NOW + 1_000),
            END(End::Expired, Reason::Expired)
        );
        message.is_app_known = false;
        assert_eq!(
            decide_message(&message, NOW + 9_000),
            END(End::Failed, Reason::AppNotConfigured)
        );
    }

    #[test]
    fn a_message_expires_at_its_time_and_not_before() {
        let message = facts();
        assert_eq!(decide_message(&message, NOW + 59_999), Verdict::Send);
        assert_ne!(decide_message(&message, NOW + 60_000), Verdict::Send);
    }

    #[test]
    fn a_message_without_a_lifetime_gets_one_try() {
        for expires_at in [NOW - 3, NOW, NOW + 3] {
            let message = MessageFacts {
                expires_at,
                ..facts()
            };
            assert_eq!(decide_message(&message, NOW + 4_999), Verdict::Send);
            assert_ne!(decide_message(&message, NOW + 5_000), Verdict::Send);
            let next_try = decide_wait(&message, NOW + 10_000, Reason::NoAnswer);
            assert_eq!(next_try, END(End::Failed, Reason::NoAnswer));

            let (until, reason) = (NOW + 1_000, Reason::DeviceThrottled);
            let wait = Verdict::Wait { until, reason };
            assert_eq!(decide_wait(&message, until, reason), wait);
            let tried = MessageFacts {
                was_tried: true,
                ..message
            };
            let failed = END(End::Failed, reason);
            assert_eq!(decide_wait(&tried, until, reason), failed);
        }
    }

    #[test]
    fn a_user_needs_a_device_that_is_not_removed() {
        let (phone, old) = (device("ann", "phone", apns("t")), removed("old"));
        let only = |devices: &[Device], asked_device| {
            decide_user(
                &facts(),
                &UserFacts {
                    devices,
                    asked_device,
                },
                NOW,
            )
        };
        let failed = |reason| END(End::Failed, reason);
        assert_eq!(only(&[], None), failed(Reason::NoDevice));
        assert_eq!(only(&[], Some("old")), failed(Reason::NoDevice));
        let old = [old];
        assert_eq!(only(&old, None), failed(Reason::AllDevicesRemoved));
        assert_eq!(only(&old, Some("old")), failed(Reason::DeviceRemoved));
        let [old] = old;
        assert_eq!(only(&[old, phone], None), Verdict::Send);
        let unreadable = Device::unreadable("ann".into(), "watch".into());
        assert_eq!(only(&[unreadable], None), Verdict::Send);
    }

    #[test]
    fn a_device_that_cannot_be_read_waits_while_the_message_lives() {
        let device = DeviceFacts {
            device: &Device::unreadable("ann".into(), "watch".into()),
            is_configured: false,
            refusal: None,
        };
        let decide = |now| decide_device(&facts(), &device, &TargetState::default(), now);
        let reason = Reason::StoredDataUnreadable;
        let until = NOW + 59_999;
        assert_eq!(decide(NOW - 1), Verdict::Wait { until, reason });
        assert_eq!(decide(NOW), END(End::Failed, reason));
    }

    #[test]
    fn a_device_stops_by_the_first_rule_that_fits() {
        let (phone, old) = (device("ann", "phone", apns("t")), removed("old"));
        let too_large = Refusal {
            reason: Reason::PayloadTooLarge,
            size: Some((5000, 4096)),
        };
        let paused = TargetState {
            paused: Some((NOW + 1, Reason::ProviderUnavailable)),
        };
        let decide = |device, is_configured, refusal, target| {
            let device = DeviceFacts {
                device,
                is_configured,
                refusal,
            };
            decide_device(&facts(), &device, &target, NOW)
        };
        for (device, is_configured, refusal, target, reason) in [
            (&old, false, Some(&too_large), paused, Reason::DeviceRemoved),
            (
                &phone,
                false,
                Some(&too_large),
                paused,
                Reason::ProviderNotConfigured,
            ),
            (
                &phone,
                true,
                Some(&too_large),
                paused,
                Reason::PayloadTooLarge,
            ),
        ] {
            let verdict = decide(device, is_configured, refusal, target);
            assert_eq!(verdict, END(End::Failed, reason));
        }
        let waits = Verdict::Wait {
            until: NOW + 1,
            reason: Reason::ProviderUnavailable,
        };
        assert_eq!(decide(&phone, true, None, paused), waits);
        assert_eq!(
            decide(&phone, true, None, TargetState::default()),
            Verdict::Send
        );
        let over = TargetState {
            paused: Some((NOW, Reason::ProviderUnavailable)),
        };
        assert_eq!(decide(&phone, true, None, over), Verdict::Send);
    }

    #[test]
    fn a_wait_beyond_the_expiry_is_a_stop_at_once() {
        for reason in Reason::ALL.iter().copied() {
            if reason == Reason::EndpointBlocked {
                continue;
            }
            let until = NOW + 59_999;
            assert_eq!(
                decide_wait(&facts(), until, reason),
                Verdict::Wait { until, reason }
            );
            let expected = if is_from_provider(reason) {
                END(End::Failed, reason)
            } else {
                END(End::Expired, Reason::Expired)
            };
            assert_eq!(decide_wait(&facts(), until + 1, reason), expected);
        }
    }

    #[test]
    fn nobody_waits_for_an_address_that_is_not_allowed() {
        assert_eq!(
            decide_wait(&facts(), NOW + 1, Reason::EndpointBlocked),
            END(End::Failed, Reason::EndpointBlocked)
        );
    }
}
