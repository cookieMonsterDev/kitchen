//! Why something waits or ended. The reference in sous-docs has the same table, and a test compares
//! both.

use std::{
    fmt::{self, Display, Formatter},
    str::FromStr,
};

use serde::Serialize;

use crate::model::Unknown;

/// How much the answer to "why not" can be trusted. That about a message is read from its records. That
/// about a campaign can also come from the facts of now, when none of them changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Certainty {
    Recorded,
    Derived,
    Unknown,
}

/// Defines each reason with its code, its sentence and, where there is something to do, its remedy.
/// Codes are in the database and in the programs of callers, so they never change.
macro_rules! reasons {
    ($($name:ident $code:literal $sentence:literal $(=> $remedy:literal)?;)*) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub enum Reason { $($name,)* }

        impl Reason {
            #[cfg(test)]
            pub const ALL: &[Self] = &[$(Self::$name,)*];

            pub const fn code(self) -> &'static str {
                match self { $(Self::$name => $code,)* }
            }

            pub const fn sentence(self) -> &'static str {
                match self { $(Self::$name => $sentence,)* }
            }

            pub const fn remedy(self) -> Option<&'static str> {
                match self { $(Self::$name => reasons!(@remedy $($remedy)?),)* }
            }
        }

        impl FromStr for Reason {
            type Err = Unknown;

            fn from_str(code: &str) -> Result<Self, Unknown> {
                match code {
                    $($code => Ok(Self::$name),)*
                    _ => Err(Unknown("reason")),
                }
            }
        }
    };
    (@remedy) => { None };
    (@remedy $remedy:literal) => { Some($remedy) };
}

reasons! {
    ServerBusy "server_busy"
        "The server had no room in memory for this message, or could not reach its database, so the message waited there."
        => "Send to large audiences with a campaign. Otherwise check whether the database or a provider is slow, or whether a limit is reached. If not, add a node.";
    NodeStopped "node_stopped"
        "The node that had this message failed, or lost its database, before the result was stored. It may have been sent twice."
        => "If it happens often, look at the logs of the node.";
    StoredDataUnreadable "stored_data_unreadable"
        "The server could not read this message, or a device that it is for, from its database."
        => "Look at the log of the server. For a short time this is normal while nodes of different versions run.";
    ServerRestarted "server_restarted"
        "The server was stopped before it sent this message. It was sent after the restart, or by another node.";
    InternalError "internal_error"
        "The server made a mistake while it handled this message."
        => "Report it. The log has an error with the ID of the message.";
    SpeedLimit "speed_limit"
        "The limit for this provider in the configuration was reached."
        => "Raise `messages_per_minute` if the provider allows more.";
    ProviderBusy "provider_busy"
        "All connections to the provider were in use."
        => "Check why answers are slow. For Apple and Firebase, you can also raise `max_connections`.";
    ProviderThrottled "provider_throttled"
        "The provider asked to send more slowly for the whole app."
        => "Lower the speed of campaigns, send to large audiences with a campaign, or ask the provider for a higher quota.";
    DeviceThrottled "device_throttled"
        "The provider limits messages to this one device."
        => "Send fewer messages to it, or use a replace key.";
    ProviderUnavailable "provider_unavailable"
        "The provider answered that it cannot take messages now."
        => "Nothing. Use another way for messages that cannot wait.";
    ProviderUnreachable "provider_unreachable"
        "No connection to the provider could be opened."
        => "Check DNS, firewall and certificates of the server.";
    NoAnswer "no_answer"
        "The push service did not answer in time, or the connection to it broke."
        => "Nothing. It may have taken the message. Then a repeat replaces the first notification where the platform can.";
    ConnectionClosed "connection_closed"
        "The provider closed the connection before it looked at the message. It was sent again at once.";
    CredentialsRefused "credentials_refused"
        "The provider refused the credentials of the app."
        => "Check the key, its ID and team, or the service account.";
    TopicRefused "topic_refused"
        "Apple does not accept this bundle ID with this key."
        => "Check `topic` in the configuration and the rights of the key.";
    DomainBlocked "domain_blocked"
        "The push service blocks this server."
        => "Contact the push service.";
    Expired "expired"
        "The message expired before it could be sent."
        => "Send it with a longer `expires_in`, or see the wait before it.";
    CancelledByRequest "cancelled_by_request"
        "The message was cancelled through the API.";
    UserErased "user_erased"
        "The data of the user was deleted.";
    ReplacedByNewer "replaced_by_newer"
        "A newer message with the same replace key was sent while this one waited.";
    NoDevice "no_device"
        "The user has no device."
        => "Register a device of the user first.";
    AllDevicesRemoved "all_devices_removed"
        "All devices of the user were removed."
        => "The app must register again. See the reason of each device.";
    DeviceRemoved "device_removed"
        "This device was removed."
        => "The app must register again.";
    DeviceGone "device_gone"
        "The provider says that this address no longer exists, so the device was removed."
        => "Nothing. The app registers again when it is opened.";
    DeviceRegisteredAgain "device_registered_again"
        "The provider refused the address, but the device registered later than that. It was kept."
        => "Nothing, unless it repeats.";
    AddressInvalid "address_invalid"
        "The provider does not know this address. The device was kept."
        => "Check that the app registers with the right environment and project.";
    AddressOfOtherApp "address_of_other_app"
        "The address belongs to another app or project."
        => "Check the bundle ID or the Firebase project of the app build.";
    EndpointNotFound "endpoint_not_found"
        "The push server does not know this endpoint, but it has not accepted anything lately either. The device was kept."
        => "Check the push server.";
    EndpointBlocked "endpoint_blocked"
        "The endpoint is in a private network that is not allowed."
        => "Add it to `SOUS_PUSH_ALLOWED_PRIVATE_ADDRESSES` if it is yours.";
    EndpointRedirected "endpoint_redirected"
        "The push server answered with a redirect, which is not followed."
        => "Register the final address.";
    PayloadTooLarge "payload_too_large"
        "The message is larger than this provider allows."
        => "Shorten the text or the data.";
    RequestRefused "request_refused"
        "The provider refused the request as wrong."
        => "This is a mistake of sous-push or of the content. See `answer`.";
    UnexpectedAnswer "unexpected_answer"
        "The provider answered in a way that sous-push does not know."
        => "See `answer`, and report it.";
    DroppedByProvider "dropped_by_provider"
        "The provider took the message and said that it drops it.";
    ProviderNotConfigured "provider_not_configured"
        "The app has no credentials for the provider of this device."
        => "Add them to the configuration.";
    VapidKeyMissing "vapid_key_missing"
        "The browser subscribed with a VAPID key that is no longer in the configuration."
        => "Add the key again next to the new one, or let the site subscribe with the new one.";
    AppNotConfigured "app_not_configured"
        "The app is no longer in the configuration."
        => "Add it again, or ignore this.";
    RegisteredElsewhere "registered_elsewhere"
        "Another device or user registered this address."
        => "Nothing. This is normal after a change of account.";
    ReplacedRegistration "replaced_registration"
        "The app replaced this address with a new one.";
    Unregistered "unregistered"
        "The app or the backend removed the device.";
    TooManyDevices "too_many_devices"
        "The user had more than 100 devices, so the oldest was removed.";
    ManyInvalidAddresses "many_invalid_addresses"
        "The provider refused the addresses of many devices as invalid. The devices were kept."
        => "Pause running campaigns and check the credentials and the environment.";
    ManyDevicesGone "many_devices_gone"
        "The provider reported many devices as gone, and they were removed."
        => "Nothing after a message to devices that were quiet for long. Otherwise check the last release of the app.";
    NotARecipient "not_a_recipient"
        "The message does not name this user. A user whose data was deleted is not named any more either.";
    RecordsDeleted "records_deleted"
        "It cannot be known, because the records were deleted.";
    Scheduled "scheduled"
        "The message is planned for later.";
    CampaignSpeed "campaign_speed"
        "The campaign sends at its own speed."
        => "Raise `speed`.";
    CampaignPaused "campaign_paused"
        "The campaign was paused by a request."
        => "Resume it.";
    CampaignCancelled "campaign_cancelled"
        "The campaign was cancelled by a request.";
    CategoryOff "category_off"
        "The user turned this category off.";
    QuietHours "quiet_hours"
        "It is night for the user, so the message waits until the morning."
        => "Use `urgency: urgent` if it cannot wait.";
    QuietHoursDropped "quiet_hours_dropped"
        "It was night for the user, and the app drops such messages."
        => "Use `urgency: urgent` if it must arrive.";
    Grouping "grouping"
        "The message waits a moment, so that several become one.";
    Combined "combined"
        "The message became part of a newer one of its group.";
    LimitReached "limit_reached"
        "The user already got as many messages in this time as the app allows."
        => "Raise the limit, or use `urgency: urgent`.";
    NotSupported "not_supported"
        "The platform of this device cannot show this kind of message."
        => "See the table of platforms.";
    ActivityUnknown "activity_unknown"
        "The device has no token for this Live Activity."
        => "The app must send its token after the start.";
    WaitingForUser "waiting_for_user"
        "The server waits a moment, in case the user sees the message without a push.";
    UserOnline "user_online"
        "The user was online, so no push was needed.";
    AlreadyRead "already_read"
        "The user has read the message, so no push was needed.";
    NotOpened "not_opened"
        "The user did not open the message in time.";
    EndpointNotConfirmed "endpoint_not_confirmed"
        "The device has not confirmed its endpoint yet."
        => "The app must return the code that it got.";
    EncryptionKeyMissing "encryption_key_missing"
        "The device has no key for encryption."
        => "Update the app, so that it registers one.";
    SealedContentMissing "sealed_content_missing"
        "The request has no encrypted content for this device."
        => "Encrypt the content for each device of the user.";
    DeviceOffline "device_offline"
        "The device is not connected. The message waits for it.";
    ProviderQuota "provider_quota"
        "Huawei allows no more messages of this kind today."
        => "Ask Huawei for the right category.";
    ContentRefused "content_refused"
        "The provider refused the content of the message."
        => "Check the text and the category.";
    NotInAudience "not_in_audience"
        "The campaign was not for this user.";
    RegisteredLater "registered_later"
        "The user registered after the campaign had passed.";
    NotReachedYet "not_reached_yet"
        "The campaign has not come to this user yet.";
    NotRecorded "not_recorded"
        "A campaign keeps counts, and not each result.";
    ChangedSince "changed_since"
        "Something that decides about this user changed after the campaign.";
}

impl Reason {
    pub const fn explain(self) -> Explanation<'static> {
        Explanation {
            code: self.code(),
            sentence: self.sentence(),
            remedy: self.remedy(),
            answer: None,
        }
    }
}

impl Display for Reason {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.code())
    }
}

/// A reason that was read from the database. A newer node may have stored one that this version does
/// not know.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StoredReason {
    Known(Reason),
    Unknown(Box<str>),
}

impl StoredReason {
    pub fn read(code: &str) -> Self {
        let known = code.parse().map(Self::Known);
        known.unwrap_or_else(|_| Self::Unknown(code.into()))
    }

    pub fn code(&self) -> &str {
        match self {
            Self::Known(reason) => reason.code(),
            Self::Unknown(code) => code,
        }
    }

    pub fn explain(&self) -> Explanation<'_> {
        match self {
            Self::Known(reason) => reason.explain(),
            Self::Unknown(code) => Explanation {
                code,
                sentence: "This version of sous-push does not know this reason.",
                remedy: None,
                answer: None,
            },
        }
    }
}

impl From<Reason> for StoredReason {
    fn from(reason: Reason) -> Self {
        Self::Known(reason)
    }
}

/// Why something cannot go to a provider, found before the provider is asked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refusal {
    pub reason: Reason,
    /// The size of what is too large, and its limit.
    pub size: Option<(usize, usize)>,
}

impl From<Reason> for Refusal {
    fn from(reason: Reason) -> Self {
        Self { reason, size: None }
    }
}

/// A reason as the API shows it.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Explanation<'a> {
    pub code: &'a str,
    pub sentence: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remedy: Option<&'static str>,
    /// The word of the provider.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub answer: Option<&'a str>,
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use serde_json::json;

    use super::*;

    #[test]
    fn a_code_names_one_reason() {
        let codes: BTreeSet<_> = Reason::ALL.iter().map(|reason| reason.code()).collect();
        assert_eq!(codes.len(), Reason::ALL.len());
        for reason in Reason::ALL {
            assert_eq!(reason.code().parse(), Ok(*reason));
            assert_eq!(
                StoredReason::read(reason.code()),
                StoredReason::Known(*reason)
            );
            let is_plain = |byte| matches!(byte, b'a'..=b'z' | b'_');
            assert!(reason.code().bytes().all(is_plain), "{reason}");
        }
    }

    #[test]
    fn the_reference_has_the_same_table() {
        const HEAD: &str = "| Code | Sentence | Remedy |\n| --- | --- | --- |\n";
        let page = include_str!("../../sous-docs/src/content/docs/sous-push/reference/reasons.md");
        let (_, table) = page.split_once(HEAD).unwrap();
        let mut rows = table.lines().take_while(|line| line.starts_with('|'));
        for reason in Reason::ALL {
            let remedy = reason.remedy().map(|remedy| format!("{remedy} "));
            let (sentence, remedy) = (reason.sentence(), remedy.unwrap_or_default());
            let expected = format!("| `{reason}` | {sentence} | {remedy}|");
            assert_eq!(rows.next(), Some(&*expected));
        }
        assert_eq!(rows.next(), None);
    }

    #[test]
    fn explains_in_whole_sentences() {
        for reason in Reason::ALL {
            for text in [Some(reason.sentence()), reason.remedy()]
                .into_iter()
                .flatten()
            {
                assert!(text.ends_with('.') && !text.contains("  "), "{text}");
                assert!(text.starts_with(|first: char| first.is_uppercase()));
            }
        }
    }

    #[test]
    fn shows_a_reason_of_a_newer_version() {
        let reason = StoredReason::read("comet_impact");
        assert_eq!(reason, StoredReason::Unknown("comet_impact".into()));
        assert_eq!(
            json!(reason.explain()),
            json!({
                "code": "comet_impact",
                "sentence": "This version of sous-push does not know this reason.",
            })
        );
    }

    #[test]
    fn leaves_out_what_a_reason_does_not_have() {
        let mut explanation = StoredReason::from(Reason::CancelledByRequest);
        assert_eq!(
            json!(explanation.explain()),
            json!({
                "code": "cancelled_by_request",
                "sentence": "The message was cancelled through the API.",
            })
        );
        explanation = Reason::NoDevice.into();
        let answer = Some("Unregistered");
        let explanation = Explanation {
            answer,
            ..explanation.explain()
        };
        assert_eq!(
            json!(explanation),
            json!({
                "code": "no_device",
                "sentence": "The user has no device.",
                "remedy": "Register a device of the user first.",
                "answer": "Unregistered",
            })
        );
    }
}
