//! Why a user did not get a message.

use std::sync::Arc;

use axum::{
    Extension, Json,
    extract::State,
    response::{IntoResponse, Response},
};
use serde::Serialize;

use super::{
    Api,
    admission::Caller,
    error::ApiError,
    id::{Names, parse},
    messages::{DeliveryView, UNKNOWN_MESSAGE},
};
use crate::{
    config::Permission,
    message::end_of,
    model::{MessageId, Status, millis, now},
    reason::{Explanation, Reason, StoredReason},
    store::WhyRecord,
    story::EntryView,
};

/// How much the answer can be trusted. Those to questions about messages are always read from records,
/// as long as there are some. Campaigns derive answers from current facts when nothing changed.
#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Certainty {
    Recorded,
    Derived,
    Unknown,
}

#[derive(Serialize)]
struct WhyView<'a> {
    message: MessageId,
    user: &'a str,
    certainty: Certainty,
    /// `None` when it is not known, or when the message does not name the user.
    status: Option<Status>,
    reason: Option<Explanation<'a>>,
    /// Of the message, which can have waited before its deliveries.
    story: Vec<EntryView<'a>>,
    deliveries: Vec<DeliveryView<'a>>,
}

/// Answers from the records, and says when they were deleted.
pub async fn why(
    State(api): State<Arc<Api>>,
    Extension(caller): Extension<Caller>,
    Names((app, id, user)): Names<(String, String, String)>,
) -> Result<Response, ApiError> {
    caller.require(&app, Permission::MessagesRead)?;
    let app = &api.app(&app)?.name;
    let id: MessageId = parse(&id, UNKNOWN_MESSAGE)?;
    let record = api.node.ask(api.node.store.why(app, id, &user)).await?;
    let (certainty, status, reason) = match &record {
        Some(record) => match status_of(record) {
            Some((status, reason)) => (Certainty::Recorded, Some(status), reason),
            None => (
                Certainty::Recorded,
                None,
                Some(Reason::NotARecipient.into()),
            ),
        },
        // Retention counts from the end of a message, so only an old one can be deleted already.
        None if id.created_at() < now() - millis(api.retention) => (
            Certainty::Unknown,
            None,
            Some(Reason::RecordsDeleted.into()),
        ),
        None => return Err(ApiError::not_found(UNKNOWN_MESSAGE)),
    };
    let record = record.as_ref();
    let view = WhyView {
        message: id,
        user: &user,
        certainty,
        status,
        reason: reason.as_ref().map(StoredReason::explain),
        story: record.map_or_else(Vec::new, |record| record.story.of_message(id)),
        deliveries: record.map_or_else(Vec::new, |record| {
            record.deliveries.iter().map(DeliveryView).collect()
        }),
    };
    Ok(Json(view).into_response())
}

/// One answer for all devices of the user: what went best counts. `None` when the message does not name
/// the user.
fn status_of(record: &WhyRecord) -> Option<(Status, Option<StoredReason>)> {
    if !record.is_recipient && record.deliveries.is_empty() {
        return None;
    }
    let find = |status| {
        record
            .deliveries
            .iter()
            .find(|delivery| delivery.status == status)
    };
    if let Some(best) = find(Status::Accepted).or_else(|| find(Status::Waiting)) {
        return Some((best.status, best.reason.clone()));
    }
    let message = &record.message;
    let is_in_progress = matches!(message.status, Status::Queued | Status::Sending);
    if is_in_progress || record.deliveries.is_empty() {
        return Some((message.status, message.reason.clone()));
    }
    // A reason that this version does not know is only in the answer for its device.
    let known = |reason: &StoredReason| match reason {
        StoredReason::Known(reason) => Some(*reason),
        StoredReason::Unknown(_) => None,
    };
    let ends = record.deliveries.iter();
    let ends = ends.map(|delivery| (delivery.status, delivery.reason.as_ref().and_then(known)));
    let (status, reason) = end_of(ends);
    Some((status, reason.map(Into::into)))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use axum::http::StatusCode;
    use serde_json::{Value, json};

    use super::*;
    use crate::{
        api::testing::TestApi,
        message::Counts,
        model::{ProviderKind, Urgency},
        store::{DeliveryRecord, Finished, MessageSummary, Results},
        story::Story,
        testing::{ended, message, user},
    };

    fn path(id: MessageId) -> String {
        format!("/v1/apps/shop/messages/{id}/users/ann")
    }

    fn explain(reason: Reason) -> Value {
        json!(StoredReason::from(reason).explain())
    }

    #[tokio::test]
    async fn shows_each_device_of_the_user() {
        let api = TestApi::new().await;
        let message = api.accept(message([user("ann"), user("bob")]), true).await;
        let gone = |device| ended("ann", device, Status::Failed, Some(Reason::DeviceGone));
        let deliveries = vec![
            gone("phone"),
            gone("tablet"),
            ended("bob", "phone", Status::Accepted, None),
        ];
        let finished = Finished {
            message: Arc::clone(&message),
            finished_at: now(),
            deliveries,
        };
        let results = Results {
            finished: vec![finished],
            ..Results::default()
        };
        api.node.store.record_now(results).await.unwrap();

        let answer = api.call("GET", &path(message.id)).await;
        assert_eq!(answer.status, StatusCode::OK);
        let answer = answer.body;
        assert_eq!(answer["message"], json!(message.id));
        assert_eq!(answer["user"], "ann");
        assert_eq!(answer["certainty"], "recorded");
        assert_eq!(answer["status"], "failed");
        assert_eq!(answer["reason"], explain(Reason::DeviceGone));
        assert_eq!(answer["story"][0]["step"], "queued");
        let deliveries = answer["deliveries"].as_array().unwrap();
        assert_eq!(deliveries.len(), 2);
        assert_eq!(deliveries[0]["device"], "phone");
        assert_eq!(deliveries[0]["status"], "failed");
        assert_eq!(deliveries[0]["reason"], explain(Reason::DeviceGone));
        assert_eq!(deliveries[0]["story"].as_array().unwrap().len(), 2);

        let path = path(message.id).replace("ann", "zoe");
        let answer = api.call("GET", &path).await.body;
        assert_eq!(answer["certainty"], "recorded");
        assert_eq!(answer["status"], Value::Null);
        assert_eq!(answer["reason"], explain(Reason::NotARecipient));
    }

    #[test]
    fn the_device_with_the_best_end_counts() {
        let delivery = |(status, reason): (Status, Option<Reason>)| DeliveryRecord {
            user: "ann".into(),
            device: Some("phone".into()),
            provider: Some(ProviderKind::Apns),
            status,
            reason: reason.map(Into::into),
            tries: 1,
            finished_at: (status != Status::Waiting).then(now),
            delivered_at: None,
            opened_at: None,
            read_at: None,
            took: Some(50),
            story: Story::default(),
        };
        let accepted = (Status::Accepted, None);
        let waiting = (Status::Waiting, Some(Reason::NoAnswer));
        let skipped = (Status::Skipped, Some(Reason::DeviceRemoved));
        let gone = (Status::Failed, Some(Reason::DeviceGone));
        let refused = (Status::Failed, Some(Reason::AddressInvalid));
        for (status, deliveries, expected) in [
            (Status::Sending, vec![skipped, waiting, accepted], accepted),
            (Status::Waiting, vec![skipped, waiting], waiting),
            // Another device of the user can still be on its way.
            (Status::Sending, vec![skipped], (Status::Sending, None)),
            (Status::Queued, vec![], (Status::Queued, None)),
            // The message waits for others.
            (Status::Waiting, vec![skipped], skipped),
            // Two reasons have no answer in common.
            (Status::Failed, vec![gone, refused], (Status::Failed, None)),
        ] {
            let record = WhyRecord {
                message: MessageSummary {
                    id: MessageId::new(),
                    status,
                    reason: None,
                    urgency: Urgency::Normal,
                    category: None,
                    recipients: 1,
                    counts: Counts::default(),
                    finished_at: None,
                },
                story: Story::default(),
                is_recipient: true,
                deliveries: deliveries.into_iter().map(delivery).collect(),
            };
            let (status, reason) = expected;
            let expected = Some((status, reason.map(Into::into)));
            assert_eq!(status_of(&record), expected);
        }
    }

    #[tokio::test]
    async fn says_when_the_records_can_be_deleted() {
        let api = TestApi::with(|config| config.retention = Duration::from_hours(24)).await;
        let old = MessageId::first_at(now() - 25 * 3_600_000);
        let answer = api.call("GET", &path(old)).await;
        let expected = json!({
            "message": old,
            "user": "ann",
            "certainty": "unknown",
            "status": null,
            "reason": explain(Reason::RecordsDeleted),
            "story": [],
            "deliveries": [],
        });
        assert_eq!((answer.status, answer.body), (StatusCode::OK, expected));

        let answer = api.call("GET", &path(MessageId::new())).await;
        assert_eq!(answer.status, StatusCode::NOT_FOUND);
        assert_eq!(answer.code(), "not_found");
    }

    #[tokio::test]
    async fn needs_the_permission_to_read_messages() {
        let all = Permission::ALL.iter().copied();
        let others = all.filter(|other| *other != Permission::MessagesRead);
        let api = TestApi::with_permissions(others).await;
        let path = path(MessageId::new());
        let answer = api.call("GET", &path).await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN);
        let answer = api.call("GET", &path.replace("shop", "bare")).await;
        assert_eq!(answer.code(), "unknown_app");
    }
}
