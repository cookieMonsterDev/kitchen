//! What happened to a message or a delivery, and when.
//!
//! The usual steps are not stored, because other columns tell them: a message is queued at the time in
//! its ID, and a delivery has the times of its last try and of its end. A story holds the other steps.
//! It never has content, addresses, keys or the text of an answer.

use std::borrow::Cow;

use jiff::Timestamp;
use serde::{
    Deserialize, Deserializer, Serialize, Serializer,
    de::{Error as _, IgnoredAny, SeqAccess, Visitor},
    ser::SerializeSeq,
};

use crate::{
    model::{MessageId, Millis, Status, Unknown, timestamp},
    reason::{Explanation, Reason, StoredReason},
};

/// Words of the documentation of a provider, or `status` with a number. Never other text of an answer.
pub type Words = Cow<'static, str>;

const MAX_ENTRIES: usize = 40;

/// When a story is full, those after this many first ones go.
const FIRST_ENTRIES: usize = 20;

/// Stands in the stored form for entries that are gone, with their number.
const OMITTED: &str = "omitted";

macro_rules! steps {
    ($($step:ident $name:literal,)*) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum Step { $($step,)* }

        impl Step {
            pub const fn name(self) -> &'static str {
                match self { $(Self::$step => $name,)* }
            }

            fn read(name: &str) -> Option<Self> {
                match name { $($name => Some(Self::$step),)* _ => None }
            }
        }
    };
}

steps! {
    Queued "queued",
    Waiting "waiting",
    Sent "sent",
    Retried "retried",
    Accepted "accepted",
    Failed "failed",
    Skipped "skipped",
    Cancelled "cancelled",
    Expired "expired",
    Replaced "replaced",
    Delivered "delivered",
    Opened "opened",
    Read "read",
}

/// The last step, for those that can be stored.
impl TryFrom<Status> for Step {
    type Error = Unknown;

    fn try_from(status: Status) -> Result<Self, Unknown> {
        match status {
            Status::Accepted => Ok(Self::Accepted),
            Status::Failed => Ok(Self::Failed),
            Status::Skipped => Ok(Self::Skipped),
            Status::Cancelled => Ok(Self::Cancelled),
            Status::Expired => Ok(Self::Expired),
            Status::Replaced => Ok(Self::Replaced),
            Status::Queued | Status::Waiting | Status::Sending => Err(Unknown("end")),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub step: Step,
    pub at: Millis,
    pub reason: Option<StoredReason>,
    /// The end of a wait.
    pub until: Option<Millis>,
    pub answer: Option<Words>,
    /// The number of a try that was not the first.
    pub tries: Option<u32>,
}

impl Entry {
    pub fn new(step: Step, at: Millis) -> Self {
        Self {
            step,
            at,
            reason: None,
            until: None,
            answer: None,
            tries: None,
        }
    }

    pub fn waiting(at: Millis, reason: Reason, until: Option<Millis>) -> Self {
        Self {
            reason: Some(reason.into()),
            until,
            ..Self::new(Step::Waiting, at)
        }
    }

    /// The try with this number, which began at this time.
    pub fn tried(at: Millis, number: u32) -> Self {
        if number <= 1 {
            return Self::new(Step::Sent, at);
        }
        Self {
            tries: Some(number),
            ..Self::new(Step::Retried, at)
        }
    }

    pub fn with_answer(self, answer: Option<Words>) -> Self {
        Self { answer, ..self }
    }

    /// The stored form, which SQL can append to a story.
    pub fn compact(&self) -> String {
        serde_json::to_string(self).expect("an entry has only text and numbers")
    }

    /// The form of the API.
    pub fn view(&self) -> EntryView<'_> {
        EntryView::Entry {
            at: timestamp(self.at),
            step: self.step.name(),
            until: self.until.map(timestamp),
            reason: self.reason.as_ref().map(|reason| Explanation {
                answer: self.answer.as_deref(),
                ..reason.explain()
            }),
            number: self.tries,
        }
    }
}

/// `[step, at, reason, until, answer, tries]`, without the empty values at its end.
impl Serialize for Entry {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let reason = self.reason.as_ref().map(StoredReason::code);
        let count = match self {
            Self { tries: Some(_), .. } => 6,
            Self {
                answer: Some(_), ..
            } => 5,
            Self { until: Some(_), .. } => 4,
            Self {
                reason: Some(_), ..
            } => 3,
            _ => 2,
        };
        let mut values = serializer.serialize_seq(Some(count))?;
        values.serialize_element(self.step.name())?;
        values.serialize_element(&self.at)?;
        if count > 2 {
            values.serialize_element(&reason)?;
        }
        if count > 3 {
            values.serialize_element(&self.until)?;
        }
        if count > 4 {
            values.serialize_element(&self.answer)?;
        }
        if count > 5 {
            values.serialize_element(&self.tries)?;
        }
        values.end()
    }
}

/// An element of a stored story.
enum Stored {
    Entry(Entry),
    Omitted(u32),
}

impl<'de> Deserialize<'de> for Stored {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct StoredVisitor;

        impl<'de> Visitor<'de> for StoredVisitor {
            type Value = Stored;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("an entry of a story")
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut values: A) -> Result<Stored, A::Error> {
                let missing = || A::Error::custom("an entry needs a step and a time");
                let name: Cow<'de, str> = values.next_element()?.ok_or_else(missing)?;
                if name == OMITTED {
                    let count = values.next_element()?.ok_or_else(missing)?;
                    return Ok(Stored::Omitted(count));
                }
                let at = values.next_element()?.ok_or_else(missing)?;
                let reason: Option<Option<Cow<'de, str>>> = values.next_element()?;
                let until = values.next_element()?.flatten();
                let answer: Option<Option<String>> = values.next_element()?;
                let tries = values.next_element()?.flatten();
                while values.next_element::<IgnoredAny>()?.is_some() {}
                // A newer node may have stored a step that this version does not know.
                let Some(step) = Step::read(&name) else {
                    return Ok(Stored::Omitted(1));
                };
                Ok(Stored::Entry(Entry {
                    step,
                    at,
                    reason: reason.flatten().map(|code| StoredReason::read(&code)),
                    until,
                    answer: answer.flatten().map(Words::Owned),
                    tries,
                }))
            }
        }

        deserializer.deserialize_seq(StoredVisitor)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Story {
    entries: Vec<Entry>,
    /// How many are missing after the first ones.
    omitted: u32,
}

impl Story {
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty() && self.omitted == 0
    }

    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    pub fn push(&mut self, entry: Entry) {
        if self.entries.len() == MAX_ENTRIES {
            self.entries.remove(FIRST_ENTRIES);
            self.omitted += 1;
        }
        self.entries.push(entry);
    }

    /// Reads the column of a row. `NULL` is an empty story.
    pub fn read(stored: Option<&str>) -> serde_json::Result<Self> {
        stored.map_or_else(|| Ok(Self::default()), serde_json::from_str)
    }

    /// The value of the column. An empty story is `NULL`, because SQL appends to the text of others.
    #[cfg(test)]
    pub fn stored(&self) -> Option<String> {
        let to_json = || serde_json::to_string(self).expect("a story has only text and numbers");
        (!self.is_empty()).then(to_json)
    }

    /// The story of a message, which begins when it is queued. Those of its deliveries tell its end.
    pub fn of_message(&self, id: MessageId) -> Vec<EntryView<'_>> {
        let queued = EntryView::Entry {
            at: timestamp(id.created_at()),
            step: Step::Queued.name(),
            until: None,
            reason: None,
            number: None,
        };
        [queued].into_iter().chain(self.views()).collect()
    }

    /// The story of a delivery, with its last try and its end.
    pub fn of_delivery<'a>(&'a self, end: &'a DeliveryEnd) -> Vec<EntryView<'a>> {
        let mut views: Vec<_> = self.views().collect();
        let stored_end = match self.entries.last() {
            Some(last) if Some(last.step) == end.status.try_into().ok() => views.pop(),
            _ => None,
        };
        if let Some(took) = end.took {
            let at = end.finished_at - Millis::from(took);
            let number = (end.tries > 1).then_some(end.tries);
            views.push(EntryView::Entry {
                at: timestamp(at),
                step: number.map_or(Step::Sent, |_| Step::Retried).name(),
                until: None,
                reason: None,
                number,
            });
        }
        views.push(stored_end.unwrap_or_else(|| EntryView::Entry {
            at: timestamp(end.finished_at),
            step: end.status.name(),
            until: None,
            reason: end.reason.as_ref().map(StoredReason::explain),
            number: None,
        }));
        let mut after: Vec<(Millis, Step)> = [
            end.delivered_at.map(|at| (at, Step::Delivered)),
            end.opened_at.map(|at| (at, Step::Opened)),
            end.read_at.map(|at| (at, Step::Read)),
        ]
        .into_iter()
        .flatten()
        .collect();
        after.sort_by_key(|(at, _)| *at);
        for (at, step) in after {
            views.push(EntryView::Entry {
                at: timestamp(at),
                step: step.name(),
                until: None,
                reason: None,
                number: None,
            });
        }
        views
    }

    fn views(&self) -> impl Iterator<Item = EntryView<'_>> {
        let (first, last) = self.parts();
        let omitted = self.omitted;
        let gap = (omitted > 0).then_some(EntryView::Omitted { omitted });
        let first = first.iter().map(Entry::view);
        first.chain(gap).chain(last.iter().map(Entry::view))
    }

    /// The entries before and after those that are omitted.
    fn parts(&self) -> (&[Entry], &[Entry]) {
        self.entries.split_at(self.entries.len().min(FIRST_ENTRIES))
    }
}

/// What the columns of a delivery tell about its end. When its story ends with the same step, that
/// entry has more: the answer of the provider.
pub struct DeliveryEnd {
    pub status: Status,
    pub reason: Option<StoredReason>,
    pub finished_at: Millis,
    /// Milliseconds of the last try. `None` when nothing was sent.
    pub took: Option<u32>,
    pub tries: u32,
    pub delivered_at: Option<Millis>,
    pub opened_at: Option<Millis>,
    pub read_at: Option<Millis>,
}

impl Serialize for Story {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let (first, last) = self.parts();
        let mut entries = serializer.serialize_seq(None)?;
        for entry in first {
            entries.serialize_element(entry)?;
        }
        if self.omitted > 0 {
            entries.serialize_element(&(OMITTED, self.omitted))?;
        }
        for entry in last {
            entries.serialize_element(entry)?;
        }
        entries.end()
    }
}

impl<'de> Deserialize<'de> for Story {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut story = Self::default();
        for stored in Vec::<Stored>::deserialize(deserializer)? {
            match stored {
                Stored::Entry(entry) => story.push(entry),
                Stored::Omitted(count) => story.omitted = story.omitted.saturating_add(count),
            }
        }
        Ok(story)
    }
}

/// An entry as the API shows it.
#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum EntryView<'a> {
    Entry {
        at: Timestamp,
        step: &'static str,
        #[serde(skip_serializing_if = "Option::is_none")]
        until: Option<Timestamp>,
        #[serde(skip_serializing_if = "Option::is_none")]
        reason: Option<Explanation<'a>>,
        #[serde(rename = "try", skip_serializing_if = "Option::is_none")]
        number: Option<u32>,
    },
    Omitted {
        omitted: u32,
    },
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const START: Millis = 1_798_538_400_012;

    fn waiting(at: Millis) -> Entry {
        Entry::waiting(at, Reason::ProviderBusy, None)
    }

    fn story(entries: impl IntoIterator<Item = Entry>) -> Story {
        let mut story = Story::default();
        for entry in entries {
            story.push(entry);
        }
        story
    }

    #[test]
    fn an_empty_story_is_not_stored() {
        assert_eq!(Story::default().stored(), None);
        assert_eq!(Story::read(None).unwrap(), Story::default());
    }

    #[test]
    fn the_stored_form_leaves_out_what_an_entry_does_not_have() {
        let answered =
            Entry::waiting(3, Reason::NoAnswer, None).with_answer(Some("TooManyRequests".into()));
        let story = story([
            Entry::tried(1, 1),
            Entry::waiting(2, Reason::ServerBusy, Some(9)),
            waiting(3),
            answered,
            Entry::tried(4, 2),
        ]);
        let stored = story.stored().unwrap();
        assert_eq!(
            stored,
            r#"[["sent",1],["waiting",2,"server_busy",9],["waiting",3,"provider_busy"],"#
                .to_owned()
                + r#"["waiting",3,"no_answer",null,"TooManyRequests"],"#
                + r#"["retried",4,null,null,null,2]]"#
        );
        assert_eq!(Story::read(Some(&stored)).unwrap(), story);
    }

    /// The database appends an entry like this when it gives a message back.
    #[test]
    fn an_entry_can_be_appended_to_the_stored_text() {
        let stored = story([waiting(1)]).stored().unwrap();
        let more = Entry::waiting(2, Reason::NodeStopped, None);
        let text = format!("{},{}]", &stored[..stored.len() - 1], more.compact());
        assert_eq!(Story::read(Some(&text)).unwrap(), story([waiting(1), more]));
    }

    #[test]
    fn a_long_story_loses_its_middle() {
        let story = story((1..=50).map(waiting));
        let times: Vec<_> = story.entries().iter().map(|entry| entry.at).collect();
        let expected: Vec<_> = (1..=20).chain(31..=50).collect();
        assert_eq!(times, expected);

        let stored = story.stored().unwrap();
        assert!(stored.contains(r#"["waiting",20,"provider_busy"],["omitted",10],["waiting",31"#));
        let mut read = Story::read(Some(&stored)).unwrap();
        assert_eq!(read, story);
        read.push(waiting(51));
        assert!(read.stored().unwrap().contains(r#"["omitted",11]"#));
        let views = read.of_message(MessageId::first_at(START));
        assert_eq!(json!(views[21]), json!({ "omitted": 11 }));
    }

    #[test]
    fn reads_the_story_of_a_newer_version() {
        let stored = r#"[["future_step",1,"because",2,null,3,"more"],["waiting",2,"comet",null,null,null,7]]"#;
        let story = Story::read(Some(stored)).unwrap();
        assert_eq!(story.omitted, 1);
        let reason = story.entries()[0].reason.as_ref().unwrap();
        assert_eq!(reason, &StoredReason::Unknown("comet".into()));
    }

    #[test]
    fn a_broken_story_is_an_error() {
        for stored in ["", "{}", "[[]]", r#"[["sent"]]"#, r#"[[1,"sent"]]"#] {
            assert!(Story::read(Some(stored)).is_err(), "{stored}");
        }
    }

    #[test]
    fn a_message_is_queued_when_its_id_is_made() {
        let story = story([Entry::waiting(START + 1000, Reason::ServerBusy, None)]);
        assert_eq!(
            json!(story.of_message(MessageId::first_at(START))),
            json!([
                { "at": "2026-12-29T10:00:00.012Z", "step": "queued" },
                {
                    "at": "2026-12-29T10:00:01.012Z",
                    "step": "waiting",
                    "reason": {
                        "code": "server_busy",
                        "sentence": Reason::ServerBusy.sentence(),
                        "remedy": Reason::ServerBusy.remedy(),
                    },
                },
            ])
        );
    }

    #[test]
    fn a_delivery_shows_its_tries_and_its_end() {
        let end = |status, reason: Option<Reason>, tries| DeliveryEnd {
            status,
            reason: reason.map(StoredReason::from),
            finished_at: START + 300,
            took: (tries > 0).then_some(60),
            tries,
            delivered_at: None,
            opened_at: None,
            read_at: None,
        };
        let steps = |story: &Story, end: &DeliveryEnd| {
            let views = json!(story.of_delivery(end));
            let steps = views.as_array().unwrap().iter();
            let steps = steps.map(|entry| {
                let step = entry["step"].as_str().unwrap().to_owned();
                match entry["try"].as_u64() {
                    Some(number) => format!("{step} {number}"),
                    None => step,
                }
            });
            (steps.collect::<Vec<_>>().join(", "), views)
        };

        let accepted = end(Status::Accepted, None, 1);
        let (text, views) = steps(&Story::default(), &accepted);
        assert_eq!(text, "sent, accepted");
        assert_eq!(views[0]["at"], "2026-12-29T10:00:00.252Z");
        assert_eq!(views[1]["at"], "2026-12-29T10:00:00.312Z");

        let waited = story([Entry::tried(START, 1), waiting(START + 5)]);
        let second = end(Status::Accepted, None, 2);
        let (text, _) = steps(&waited, &second);
        assert_eq!(text, "sent, waiting, retried 2, accepted");

        let skipped = end(Status::Skipped, Some(Reason::NoDevice), 0);
        let (text, views) = steps(&Story::default(), &skipped);
        assert_eq!(text, "skipped");
        assert_eq!(views[0]["reason"]["code"], "no_device");

        let mut last = Entry::new(Step::Failed, START + 300);
        last.reason = Some(Reason::AddressInvalid.into());
        let answered = story([last.with_answer(Some("BadDeviceToken".into()))]);
        let failed = end(Status::Failed, Some(Reason::AddressInvalid), 1);
        let (text, views) = steps(&answered, &failed);
        assert_eq!(text, "sent, failed");
        assert_eq!(views[1]["reason"]["answer"], "BadDeviceToken");
    }
}
