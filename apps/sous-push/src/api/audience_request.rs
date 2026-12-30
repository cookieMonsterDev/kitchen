//! The audience in the body of a request: `"everyone"`, or an object that names a topic, a segment or a
//! filter.

use serde::Deserialize;
use serde_json::value::RawValue;

use super::{
    Api,
    error::ApiError,
    request::{Text, check_name},
    segments::{MAX_SEGMENT_NAME_BYTES, UNKNOWN_SEGMENT},
    topics::MAX_TOPIC_BYTES,
};
use crate::{audience::Filter, model::AppName, store::Audience};

const EVERYONE: &str = "everyone";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AudienceObject<'a> {
    #[serde(borrow)]
    topic: Option<Text<'a>>,
    segment: Option<Text<'a>>,
    filter: Option<&'a RawValue>,
}

/// Reads it, and looks up the filter of a segment.
pub async fn read_audience(
    api: &Api,
    app: &AppName,
    audience: &RawValue,
) -> Result<Audience, ApiError> {
    let wrong = || {
        ApiError::invalid_request(
            "audience must be \"everyone\", or an object with exactly one of `topic`, `segment` and \
             `filter`",
        )
    };
    // An untagged enum could not have the filter as it was written.
    if audience.get().starts_with('"') {
        let word: Text = serde_json::from_str(audience.get()).map_err(|_| wrong())?;
        let everyone = (&*word == EVERYONE).then_some(Audience::Everyone);
        return everyone.ok_or_else(wrong);
    }
    let named: AudienceObject = serde_json::from_str(audience.get()).map_err(|_| wrong())?;
    match (named.topic, named.segment, named.filter) {
        (Some(topic), None, None) => {
            check_name("topic", &topic, MAX_TOPIC_BYTES)?;
            Ok(Audience::Topic(topic.into()))
        }
        (None, Some(segment), None) => {
            check_name("segment", &segment, MAX_SEGMENT_NAME_BYTES)?;
            let found = api.node.ask(api.node.store.segment(app, &segment)).await?;
            let segment = found.ok_or_else(|| ApiError::not_found(UNKNOWN_SEGMENT))?;
            Ok(Audience::Filter(Box::new(segment.filter)))
        }
        (None, None, Some(filter)) => {
            let filter = Filter::from_json(filter.get());
            let filter = filter.map_err(|error| ApiError::invalid_request(error.to_string()))?;
            Ok(Audience::Filter(Box::new(filter)))
        }
        _ => Err(wrong()),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use crate::api::testing::TestApi;

    #[tokio::test]
    async fn takes_exactly_one_kind() {
        let api = TestApi::new().await;
        for (audience, status) in [
            (json!("everyone"), 200),
            (json!({ "topic": "news" }), 200),
            (
                json!({ "filter": { "all": [{ "platform": ["ios"] }, { "language": "de" }] } }),
                200,
            ),
            (json!("all"), 422),
            (json!(["everyone"]), 422),
            (json!(null), 422),
            (json!({}), 422),
            (json!({ "topic": "" }), 422),
            (json!({ "topic": "a", "segment": "b" }), 422),
            (json!({ "users": ["ann"] }), 422),
            (json!({ "filter": { "platform": ["plan9"] } }), 422),
            (json!({ "segment": "unknown" }), 404),
        ] {
            let path = "/v1/apps/shop/audiences/preview";
            let answer = api.send_json("POST", path, audience.clone()).await;
            assert_eq!(answer.status, status, "{audience}");
        }
    }
}
