//! Decides for each message, user and device: send now, wait, or end. Sending, retries, the preview and
//! "why not" all ask here, so they cannot disagree.
//!
//! The functions are pure: they read no clock, no database and no lock.

use crate::{
    message::Device,
    model::{Lane, Millis, Status, Urgency},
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

/// Rule 7 ("only when needed") outcome for a user.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NeededState {
    #[default]
    Send,
    /// The grace period before checking whether the user is online has not elapsed yet.
    WaitUntil(Millis),
    /// The user is online, so no push is needed.
    Online,
}

/// Rule 8 (quiet hours) outcome for a user.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum QuietState {
    #[default]
    None,
    WaitUntil(Millis),
    Drop,
}

pub struct MessageFacts {
    /// Whether the app is still in the configuration.
    pub is_app_known: bool,
    pub lane: Lane,
    pub urgency: Urgency,
    /// When it was accepted or scheduled.
    pub due_at: Millis,
    pub expires_at: Millis,
    /// Whether a provider got a request for the delivery that this is about.
    pub was_tried: bool,
    /// Whether this is an internal UnifiedPush endpoint confirmation message, which is allowed to
    /// be sent to an unconfirmed device.
    pub is_confirmation: bool,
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
    /// True for a device-level wait (`waiting.provider` is set): it already passed rules 4 to 10
    /// and must not be checked or counted by them again.
    pub passed_user_rules: bool,
    /// Rule 4: local wall-clock delivery time when `send_at_local` is not reached yet.
    pub local_due_at: Option<Millis>,
    /// The user has read what the message shows, on another device or in the app. This also counts for a
    /// device-level wait.
    pub is_read: bool,
    /// Rule 6: category is turned off by the user and is not required.
    pub category_off: bool,
    /// Rule 7: "only when needed" grace wait or online skip.
    pub needed: NeededState,
    /// Rule 8: quiet hours postpone or drop (ignored for urgent messages).
    pub quiet_hours: QuietState,
    /// Rule 9: open grouping window end time.
    pub group_until: Option<Millis>,
    /// Rule 10: user exceeded a frequency limit (ignored for urgent messages).
    pub limit_reached: bool,
}

impl<'a> UserFacts<'a> {
    pub fn plain(devices: &'a [Device], asked_device: Option<&'a str>) -> Self {
        Self {
            devices,
            asked_device,
            passed_user_rules: false,
            local_due_at: None,
            is_read: false,
            category_off: false,
            needed: NeededState::Send,
            quiet_hours: QuietState::None,
            group_until: None,
            limit_reached: false,
        }
    }
}

pub struct DeviceFacts<'a> {
    pub device: &'a Device,
    /// Rule 12: whether the app has credentials for the provider of the device.
    pub is_configured: bool,
    /// Rule 13: whether the platform supports this kind of message.
    pub is_supported: bool,
    /// Rule 13: whether a Live Activity token is missing for this device.
    pub activity_unknown: bool,
    /// Rule 14: missing device encryption key or missing backend-sealed payload.
    pub encryption_problem: Option<Reason>,
    /// Rule 15: why the message could not be prepared for the device (such as `payload_too_large`).
    pub refusal: Option<&'a Refusal>,
}

/// The state of the target of a device.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TargetState {
    /// The end of a wait, and its reason: of a pause of the target, of one that the provider asked for
    /// this device, or of an estimated one, because the target is slow.
    pub paused: Option<(Millis, Reason)>,
}

/// Rules 1 to 3: the rules for the message as a whole.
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

/// Rules 4 to 10: the rules for one user, after those of the message.
pub fn decide_user(message: &MessageFacts, user: &UserFacts<'_>, now: Millis) -> Verdict {
    // Rule 4: local time not reached.
    if !user.passed_user_rules
        && let Some(until) = user.local_due_at
        && until > now
    {
        return decide_wait(message, until, Reason::Scheduled);
    }
    // Rule 5: no device or all removed.
    if user.devices.is_empty() {
        return fail(Reason::NoDevice);
    }
    if !user.devices.iter().any(is_registered) {
        return fail(match user.asked_device {
            Some(_) => Reason::DeviceRemoved,
            None => Reason::AllDevicesRemoved,
        });
    }
    if user.is_read {
        return skip(Reason::AlreadyRead);
    }
    if user.passed_user_rules {
        return Verdict::Send;
    }
    // Rule 6: category off and not required.
    if user.category_off {
        return skip(Reason::CategoryOff);
    }
    // Rule 7: only when needed (wait first, then online check).
    match user.needed {
        NeededState::Send => {}
        NeededState::WaitUntil(until) if until > now => {
            return decide_wait(message, until, Reason::WaitingForUser);
        }
        NeededState::WaitUntil(_) => {}
        NeededState::Online => return skip(Reason::UserOnline),
    }
    // Rule 8: quiet hours, not urgent.
    if message.urgency != Urgency::Urgent {
        match user.quiet_hours {
            QuietState::None => {}
            QuietState::WaitUntil(until) if until > now => {
                return decide_wait(message, until, Reason::QuietHours);
            }
            QuietState::WaitUntil(_) => {}
            QuietState::Drop => return skip(Reason::QuietHoursDropped),
        }
    }
    // Rule 9: the window of the group is open.
    if let Some(until) = user.group_until
        && until > now
    {
        return decide_wait(message, until, Reason::Grouping);
    }
    // Rule 10: above a limit, not urgent. Last, because it counts.
    if message.urgency != Urgency::Urgent && user.limit_reached {
        return skip(Reason::LimitReached);
    }
    Verdict::Send
}

/// Rules 11 to 15: the rules for one device, after those of its user.
pub fn decide_device(
    message: &MessageFacts,
    device: &DeviceFacts<'_>,
    target: &TargetState,
    now: Millis,
) -> Verdict {
    // Rule 11: removed, unreadable, or endpoint not confirmed.
    if !is_registered(device.device) {
        return fail(Reason::DeviceRemoved);
    }
    if device.device.address.is_none() {
        let until = now + PAUSE_OF_UNREADABLE;
        return decide_wait(message, until, Reason::StoredDataUnreadable);
    }
    if !device.device.is_confirmed && !message.is_confirmation {
        return skip(Reason::EndpointNotConfirmed);
    }
    // Rule 12: provider not configured.
    if !device.is_configured {
        return fail(Reason::ProviderNotConfigured);
    }
    // Rule 13: content not supported by the platform, or missing Live Activity token.
    if !device.is_supported {
        return skip(Reason::NotSupported);
    }
    if device.activity_unknown {
        return skip(Reason::ActivityUnknown);
    }
    // Rule 14: encryption key missing or sealed content missing.
    if let Some(reason) = device.encryption_problem {
        return fail(reason);
    }
    // Rule 15: payload too large (or other prepare refusal), then target paused.
    if let Some(refusal) = device.refusal {
        return match refusal.reason {
            Reason::NotSupported | Reason::ActivityUnknown => skip(refusal.reason),
            reason => fail(reason),
        };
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

fn skip(reason: Reason) -> Verdict {
    Verdict::End {
        end: End::Skipped,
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
            urgency: Urgency::Normal,
            due_at: NOW,
            expires_at: NOW + 60_000,
            was_tried: false,
            is_confirmation: false,
        }
    }

    fn urgent_facts() -> MessageFacts {
        MessageFacts {
            lane: Lane::Urgent,
            urgency: Urgency::Urgent,
            ..facts()
        }
    }

    fn removed(id: &str) -> Device {
        Device {
            address: None,
            removed: Some((NOW, StoredReason::from(Reason::DeviceGone))),
            ..device("ann", id, apns("t"))
        }
    }

    fn plain_device<'a>(device: &'a Device) -> DeviceFacts<'a> {
        DeviceFacts {
            device,
            is_configured: true,
            is_supported: true,
            activity_unknown: false,
            encryption_problem: None,
            refusal: None,
        }
    }

    #[test]
    fn rules_1_to_3_message_stops_by_first_rule() {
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
    fn rule_4_local_time_precedes_no_device_and_expires_if_past_lifetime() {
        let user = UserFacts {
            local_due_at: Some(NOW + 10_000),
            ..UserFacts::plain(&[], None)
        };
        assert_eq!(
            decide_user(&facts(), &user, NOW),
            Verdict::Wait {
                until: NOW + 10_000,
                reason: Reason::Scheduled,
            }
        );
        // Past message expiry turns a server wait into Expired.
        let late = UserFacts {
            local_due_at: Some(NOW + 70_000),
            ..UserFacts::plain(&[], None)
        };
        assert_eq!(
            decide_user(&facts(), &late, NOW),
            END(End::Expired, Reason::Expired)
        );
        // Already reached falls through to rule 5.
        let due = UserFacts {
            local_due_at: Some(NOW),
            ..UserFacts::plain(&[], None)
        };
        assert_eq!(
            decide_user(&facts(), &due, NOW),
            END(End::Failed, Reason::NoDevice)
        );
    }

    #[test]
    fn rule_5_user_needs_a_device_that_is_not_removed() {
        let (phone, old) = (device("ann", "phone", apns("t")), removed("old"));
        let only = |devices: &[Device], asked_device| {
            decide_user(&facts(), &UserFacts::plain(devices, asked_device), NOW)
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
    fn rules_6_to_10_user_rules_apply_in_exact_order() {
        let phones = [device("ann", "phone", apns("t"))];
        let mut user = UserFacts {
            category_off: true,
            needed: NeededState::WaitUntil(NOW + 5_000),
            quiet_hours: QuietState::WaitUntil(NOW + 10_000),
            group_until: Some(NOW + 15_000),
            limit_reached: true,
            ..UserFacts::plain(&phones, None)
        };

        // Rule 6: category_off
        assert_eq!(
            decide_user(&facts(), &user, NOW),
            END(End::Skipped, Reason::CategoryOff)
        );

        // Rule 7a: waiting_for_user
        user.category_off = false;
        assert_eq!(
            decide_user(&facts(), &user, NOW),
            Verdict::Wait {
                until: NOW + 5_000,
                reason: Reason::WaitingForUser,
            }
        );

        // Rule 7b: user_online
        user.needed = NeededState::Online;
        assert_eq!(
            decide_user(&facts(), &user, NOW),
            END(End::Skipped, Reason::UserOnline)
        );

        // Rule 8a: quiet_hours wait (skipped for urgent)
        user.needed = NeededState::Send;
        assert_eq!(
            decide_user(&facts(), &user, NOW),
            Verdict::Wait {
                until: NOW + 10_000,
                reason: Reason::QuietHours,
            }
        );
        // Urgent skips rule 8 and hits rule 9 (grouping).
        assert_eq!(
            decide_user(&urgent_facts(), &user, NOW),
            Verdict::Wait {
                until: NOW + 15_000,
                reason: Reason::Grouping,
            }
        );

        // Rule 8b: quiet_hours_dropped
        user.quiet_hours = QuietState::Drop;
        assert_eq!(
            decide_user(&facts(), &user, NOW),
            END(End::Skipped, Reason::QuietHoursDropped)
        );

        // Rule 9: grouping wait
        user.quiet_hours = QuietState::None;
        assert_eq!(
            decide_user(&facts(), &user, NOW),
            Verdict::Wait {
                until: NOW + 15_000,
                reason: Reason::Grouping,
            }
        );

        // Rule 10: limit_reached (ignored for urgent)
        user.group_until = None;
        assert_eq!(
            decide_user(&facts(), &user, NOW),
            END(End::Skipped, Reason::LimitReached)
        );
        assert_eq!(decide_user(&urgent_facts(), &user, NOW), Verdict::Send);

        // All clear -> Send
        user.limit_reached = false;
        assert_eq!(decide_user(&facts(), &user, NOW), Verdict::Send);
    }

    #[test]
    fn device_wait_skips_rules_4_and_6_to_10_but_still_checks_rule_5() {
        let phones = [device("ann", "phone", apns("t"))];
        let user = UserFacts {
            passed_user_rules: true,
            local_due_at: Some(NOW + 10_000),
            category_off: true,
            needed: NeededState::Online,
            quiet_hours: QuietState::Drop,
            group_until: Some(NOW + 5_000),
            limit_reached: true,
            ..UserFacts::plain(&phones, Some("phone"))
        };
        assert_eq!(decide_user(&facts(), &user, NOW), Verdict::Send);

        // If the device was removed while waiting, rule 5 still ends it.
        let removed_devices = [removed("phone")];
        let gone = UserFacts {
            devices: &removed_devices,
            ..user
        };
        assert_eq!(
            decide_user(&facts(), &gone, NOW),
            END(End::Failed, Reason::DeviceRemoved)
        );
    }

    #[test]
    fn what_a_user_has_read_goes_to_no_other_device() {
        let phones = [device("ann", "phone", apns("t"))];
        let mut user = UserFacts {
            is_read: true,
            category_off: true,
            needed: NeededState::Online,
            quiet_hours: QuietState::Drop,
            limit_reached: true,
            ..UserFacts::plain(&phones, None)
        };
        let read = END(End::Skipped, Reason::AlreadyRead);
        assert_eq!(decide_user(&facts(), &user, NOW), read);
        assert_eq!(decide_user(&urgent_facts(), &user, NOW), read);
        // A device that waited for its provider can still be the only one that has not shown it.
        user.passed_user_rules = true;
        assert_eq!(decide_user(&facts(), &user, NOW), read);
        // Why nothing can arrive is said first.
        let gone = [removed("phone")];
        user.devices = &gone;
        let failed = END(End::Failed, Reason::AllDevicesRemoved);
        assert_eq!(decide_user(&facts(), &user, NOW), failed);
    }

    #[test]
    fn a_device_that_cannot_be_read_waits_while_the_message_lives() {
        let unreadable = Device::unreadable("ann".into(), "watch".into());
        let device = DeviceFacts {
            is_configured: false,
            ..plain_device(&unreadable)
        };
        let decide = |now| decide_device(&facts(), &device, &TargetState::default(), now);
        let reason = Reason::StoredDataUnreadable;
        let until = NOW + 59_999;
        assert_eq!(decide(NOW - 1), Verdict::Wait { until, reason });
        assert_eq!(decide(NOW), END(End::Failed, reason));
    }

    #[test]
    fn rules_11_to_15_device_stops_by_first_rule() {
        let old = removed("old");
        let unconfirmed = Device {
            is_confirmed: false,
            ..device("ann", "phone", apns("t"))
        };
        let phone = device("ann", "phone", apns("t"));
        let too_large = Refusal {
            reason: Reason::PayloadTooLarge,
            size: Some((5000, 4096)),
        };
        let paused = TargetState {
            paused: Some((NOW + 1, Reason::ProviderUnavailable)),
        };

        // Rule 11a: removed
        assert_eq!(
            decide_device(
                &facts(),
                &DeviceFacts {
                    device: &old,
                    is_configured: false,
                    is_supported: false,
                    activity_unknown: true,
                    encryption_problem: Some(Reason::EncryptionKeyMissing),
                    refusal: Some(&too_large),
                },
                &paused,
                NOW
            ),
            END(End::Failed, Reason::DeviceRemoved)
        );

        // Rule 11b: endpoint not confirmed
        assert_eq!(
            decide_device(
                &facts(),
                &DeviceFacts {
                    device: &unconfirmed,
                    is_configured: false,
                    is_supported: false,
                    activity_unknown: true,
                    encryption_problem: Some(Reason::EncryptionKeyMissing),
                    refusal: Some(&too_large),
                },
                &paused,
                NOW
            ),
            END(End::Skipped, Reason::EndpointNotConfirmed)
        );
        // Confirmation messages bypass Rule 11b so the device can receive its code.
        let confirm_facts = MessageFacts {
            is_confirmation: true,
            ..facts()
        };
        assert_eq!(
            decide_device(
                &confirm_facts,
                &plain_device(&unconfirmed),
                &TargetState::default(),
                NOW
            ),
            Verdict::Send
        );

        // Rule 12: provider not configured
        assert_eq!(
            decide_device(
                &facts(),
                &DeviceFacts {
                    is_configured: false,
                    is_supported: false,
                    activity_unknown: true,
                    encryption_problem: Some(Reason::EncryptionKeyMissing),
                    refusal: Some(&too_large),
                    ..plain_device(&phone)
                },
                &paused,
                NOW
            ),
            END(End::Failed, Reason::ProviderNotConfigured)
        );

        // Rule 13a: not supported
        assert_eq!(
            decide_device(
                &facts(),
                &DeviceFacts {
                    is_supported: false,
                    activity_unknown: true,
                    encryption_problem: Some(Reason::EncryptionKeyMissing),
                    refusal: Some(&too_large),
                    ..plain_device(&phone)
                },
                &paused,
                NOW
            ),
            END(End::Skipped, Reason::NotSupported)
        );

        // Rule 13b: activity unknown
        assert_eq!(
            decide_device(
                &facts(),
                &DeviceFacts {
                    activity_unknown: true,
                    encryption_problem: Some(Reason::EncryptionKeyMissing),
                    refusal: Some(&too_large),
                    ..plain_device(&phone)
                },
                &paused,
                NOW
            ),
            END(End::Skipped, Reason::ActivityUnknown)
        );

        // Rule 14a: encryption key missing
        assert_eq!(
            decide_device(
                &facts(),
                &DeviceFacts {
                    encryption_problem: Some(Reason::EncryptionKeyMissing),
                    refusal: Some(&too_large),
                    ..plain_device(&phone)
                },
                &paused,
                NOW
            ),
            END(End::Failed, Reason::EncryptionKeyMissing)
        );

        // Rule 14b: sealed content missing
        assert_eq!(
            decide_device(
                &facts(),
                &DeviceFacts {
                    encryption_problem: Some(Reason::SealedContentMissing),
                    refusal: Some(&too_large),
                    ..plain_device(&phone)
                },
                &paused,
                NOW
            ),
            END(End::Failed, Reason::SealedContentMissing)
        );

        // Rule 15a: payload too large
        assert_eq!(
            decide_device(
                &facts(),
                &DeviceFacts {
                    refusal: Some(&too_large),
                    ..plain_device(&phone)
                },
                &paused,
                NOW
            ),
            END(End::Failed, Reason::PayloadTooLarge)
        );

        // Rule 15b: target paused
        assert_eq!(
            decide_device(&facts(), &plain_device(&phone), &paused, NOW),
            Verdict::Wait {
                until: NOW + 1,
                reason: Reason::ProviderUnavailable,
            }
        );

        // Clear -> Send
        assert_eq!(
            decide_device(
                &facts(),
                &plain_device(&phone),
                &TargetState::default(),
                NOW
            ),
            Verdict::Send
        );
        let over = TargetState {
            paused: Some((NOW, Reason::ProviderUnavailable)),
        };
        assert_eq!(
            decide_device(&facts(), &plain_device(&phone), &over, NOW),
            Verdict::Send
        );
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
