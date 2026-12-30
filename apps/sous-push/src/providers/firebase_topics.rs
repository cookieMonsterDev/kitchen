//! The topics that devices have in Firebase, which the import can read. Only with the HTTP v1 API, see
//! <https://firebase.google.com/docs/cloud-messaging/manage-topic-subscriptions>.

use std::{sync::Arc, time::Duration};

use bytes::Bytes;
use futures_util::{StreamExt, TryStreamExt, stream};
use http::{StatusCode, header::AUTHORIZATION};
use kitchen_http::describe;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use reqwest::Url;
use serde::Deserialize;
use tokio::time::{Instant, sleep, timeout_at};
use tracing::warn;

use super::{Access, AccessState, AccessTokens, Backoff, TargetKey, read_start, status_words};
use crate::{config::FcmConfig, model::now, reason::Reason, story::Words, transport::Answer};

/// How many devices of a request are read at the same time.
const CONCURRENT_READS: usize = 16;

/// The most that Google allows. It is also the most topics that a device can have.
const PAGE_SIZE: &str = "2000";

/// Google can answer with less than a page has. This ends a list that never does.
const MAX_PAGES: usize = 100;

/// Room for a full page of topics with the longest names, which have 900 bytes.
const MAX_ANSWER_BYTES: usize = 8 * 1024 * 1024;

const TIMEOUT: Duration = Duration::from_secs(10);

const MAX_TRIES: u32 = 4;

/// The characters of a token that are plain text in a path.
const TOKEN: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

#[derive(Debug, PartialEq, Eq)]
pub enum DeviceTopics {
    Topics(Vec<Box<str>>),
    /// The app was deleted, or has another token by now.
    Gone,
    /// This is no address of Firebase.
    Invalid,
}

/// Why nothing can be read now, for no device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TopicsError {
    /// Google does not let the service account read topics.
    Refused,
    /// With the wait that Google asked for.
    Unavailable(Option<Duration>),
}

/// Reads topics from the Firebase project of an app.
pub struct FirebaseTopics<'a> {
    pub(super) http: &'a reqwest::Client,
    pub(super) access: &'a AccessTokens,
    pub(super) config: &'a FcmConfig,
    pub(super) target: TargetKey,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Page {
    /// Missing for a device without topics.
    #[serde(default)]
    topic_subscriptions: Vec<Subscription>,
    next_page_token: Option<Box<str>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Subscription {
    topic_name: Box<str>,
}

enum Asked {
    Page(Page),
    Gone,
    Invalid,
}

impl FirebaseTopics<'_> {
    /// The topics of devices with these tokens or installation IDs, in their order.
    pub async fn read(
        &self,
        ids: &[&str],
        deadline: Instant,
    ) -> Result<Vec<DeviceTopics>, TopicsError> {
        // The compiler does not take a closure here, because the task moves between threads.
        let mut waiting = Vec::with_capacity(ids.len());
        for id in ids {
            waiting.push(self.read_one(id, deadline));
        }
        let reads = stream::iter(waiting)
            .buffered(CONCURRENT_READS)
            .try_collect();
        match timeout_at(deadline, reads).await {
            Ok(result) => result,
            Err(_) => Err(self.unavailable("no time left", None)),
        }
    }

    async fn read_one(&self, id: &str, deadline: Instant) -> Result<DeviceTopics, TopicsError> {
        let path = format!(
            "/v1/projects/{}/registrations/{}/topicSubscriptions",
            self.config.project_id,
            utf8_percent_encode(id, TOKEN),
        );
        let first_page = self.config.url.join(&path);
        let mut first_page = first_page.expect("a project ID and an encoded token fit in a path");
        first_page
            .query_pairs_mut()
            .append_pair("pageSize", PAGE_SIZE);

        let mut topics = Vec::new();
        let mut url = first_page.clone();
        for _ in 0..MAX_PAGES {
            let page = match self.ask(&url, deadline).await? {
                Asked::Page(page) => page,
                Asked::Gone => return Ok(DeviceTopics::Gone),
                Asked::Invalid => return Ok(DeviceTopics::Invalid),
            };
            let names = page.topic_subscriptions.into_iter();
            topics.extend(names.map(|subscription| subscription.topic_name));
            let next = page.next_page_token.filter(|token| !token.is_empty());
            let Some(next) = next else {
                return Ok(DeviceTopics::Topics(topics));
            };
            url = first_page.clone();
            url.query_pairs_mut().append_pair("pageToken", &next);
        }
        Err(self.unavailable("a list without an end", None))
    }

    async fn ask(&self, url: &Url, deadline: Instant) -> Result<Asked, TopicsError> {
        let mut tries = 0;
        loop {
            tries += 1;
            let access = self.access().await?;
            let sent_at = now();
            let (problem, wait) = match self.request(url, &access).await {
                Ok(answer) => match answer.status {
                    StatusCode::OK => {
                        let page = serde_json::from_slice(&answer.body).map(Asked::Page);
                        return page.map_err(|_| self.unavailable("not a list of topics", None));
                    }
                    StatusCode::NOT_FOUND => return Ok(Asked::Gone),
                    StatusCode::BAD_REQUEST => return Ok(Asked::Invalid),
                    StatusCode::UNAUTHORIZED if tries < MAX_TRIES => {
                        self.access.refresh(&self.target, sent_at);
                        (status_words(&answer), None)
                    }
                    StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                        let (app, error) = (&self.target.app, status_words(&answer));
                        warn!(%app, %error, "Firebase does not let the service account read topics");
                        return Err(TopicsError::Refused);
                    }
                    _ => {
                        let wait = super::retry_after(&answer.headers, now());
                        (status_words(&answer), wait)
                    }
                },
                Err(error) => (Words::from(describe(error)), None),
            };
            let backoff = Backoff {
                at_least: wait,
                ..Backoff::doubling(Duration::from_secs(1))
            };
            let retry_at = Instant::now() + backoff.after(tries);
            if tries == MAX_TRIES || retry_at >= deadline {
                return Err(self.unavailable(&problem, wait));
            }
            sleep(retry_at - Instant::now()).await;
        }
    }

    /// Waits for the first access token.
    async fn access(&self) -> Result<Arc<Access>, TopicsError> {
        let mut state = self.access.watch(&self.target);
        loop {
            match &*state.borrow_and_update() {
                AccessState::Pending => {}
                AccessState::Ready(access) => return Ok(Arc::clone(access)),
                AccessState::Failed(Reason::CredentialsRefused) => {
                    return Err(TopicsError::Refused);
                }
                AccessState::Failed(_) => return Err(TopicsError::Unavailable(None)),
            }
            // The last connection for messages took the access with it.
            if state.changed().await.is_err() {
                state = self.access.watch(&self.target);
            }
        }
    }

    async fn request(&self, url: &Url, access: &Access) -> reqwest::Result<Answer> {
        let request = self
            .http
            .get(url.clone())
            .header(AUTHORIZATION, access.authorization.clone())
            .timeout(TIMEOUT);
        let mut response = request.send().await?;
        let body = read_start(&mut response, MAX_ANSWER_BYTES).await?;
        Ok(Answer {
            status: response.status(),
            headers: std::mem::take(response.headers_mut()),
            body: Bytes::from(body),
        })
    }

    /// `problem` must not have a URL, because the token of the device is in it.
    fn unavailable(&self, problem: &str, wait: Option<Duration>) -> TopicsError {
        warn!(app = %self.target.app, error = problem, "cannot read topics from Firebase");
        TopicsError::Unavailable(wait)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        sync::{
            Mutex,
            atomic::{AtomicUsize, Ordering},
        },
    };

    use axum::{
        Router,
        extract::{Path, Query},
        http::HeaderMap,
        response::IntoResponse,
        routing::get,
    };
    use kitchen_telemetry::testing::{Logs, serve};
    use serde_json::json;

    use super::*;
    use crate::{config::App, providers::Providers, testing::APP};

    /// An app whose project is at this URL.
    fn app(url: &str) -> App {
        let mut app = App::for_tests(APP);
        app.fcm.as_mut().unwrap().url = url.parse().unwrap();
        app
    }

    async fn read(router: Router, ids: &[&str]) -> Result<Vec<DeviceTopics>, TopicsError> {
        let app = app(&serve(router).await);
        let providers = Providers::fake(APP, Vec::new());
        let topics = providers.firebase_topics(&app).unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        topics.read(ids, deadline).await
    }

    const PATH: &str = "/v1/projects/shop-example/registrations/{id}/topicSubscriptions";

    /// Answers each request with the next one of these statuses, and the last one again and again.
    fn statuses(statuses: &'static [u16]) -> Router {
        let asked = Arc::new(AtomicUsize::new(0));
        let answer = async move || {
            let asked = asked.fetch_add(1, Ordering::Relaxed);
            let status = statuses[asked.min(statuses.len() - 1)];
            (StatusCode::from_u16(status).unwrap(), "{}")
        };
        Router::new().route(PATH, get(answer))
    }

    #[tokio::test]
    async fn follows_the_pages_of_each_device() {
        let answer = async |Path(id): Path<String>,
                            Query(query): Query<HashMap<String, String>>,
                            headers: HeaderMap| {
            assert!(headers.contains_key(AUTHORIZATION));
            assert_eq!(query["pageSize"], "2000");
            let page = |topics: &[&str], next: Option<&str>| {
                let topics = topics.iter().map(|topic| json!({ "topicName": topic }));
                let topics: Vec<_> = topics.collect();
                json!({ "topicSubscriptions": topics, "nextPageToken": next }).to_string()
            };
            match (&*id, query.get("pageToken").map(String::as_str)) {
                ("a:1/?", None) => page(&["news"], Some("2&=")).into_response(),
                ("a:1/?", Some("2&=")) => page(&["sport"], Some("")).into_response(),
                ("gone", None) => StatusCode::NOT_FOUND.into_response(),
                ("wrong", None) => StatusCode::BAD_REQUEST.into_response(),
                (_, None) => "{}".into_response(),
                (_, Some(_)) => StatusCode::IM_A_TEAPOT.into_response(),
            }
        };
        let router = Router::new().route(PATH, get(answer));

        let topics = read(router, &["gone", "a:1/?", "none", "wrong"]).await;

        let expected = [
            DeviceTopics::Gone,
            DeviceTopics::Topics(vec!["news".into(), "sport".into()]),
            DeviceTopics::Topics(Vec::new()),
            DeviceTopics::Invalid,
        ];
        assert_eq!(topics.unwrap(), expected);
    }

    #[tokio::test]
    async fn asks_for_a_limited_number_of_devices_at_a_time() {
        let counts = Arc::new(Mutex::new((0, 0)));
        let shared = Arc::clone(&counts);
        let answer = async move || {
            {
                let (now, most) = &mut *shared.lock().unwrap();
                *now += 1;
                *most = (*now).max(*most);
            }
            sleep(Duration::from_millis(100)).await;
            shared.lock().unwrap().0 -= 1;
            "{}"
        };
        let ids = ["a"; 3 * CONCURRENT_READS];
        let topics = read(Router::new().route(PATH, get(answer)), &ids).await;
        assert_eq!(topics.unwrap().len(), ids.len());
        assert_eq!(counts.lock().unwrap().1, CONCURRENT_READS);
    }

    #[tokio::test]
    async fn tries_again_only_when_that_can_help() {
        let (logs, _guards) = Logs::collect();
        let topics = read(statuses(&[503, 200]), &["hunter2"]).await;
        assert_eq!(topics.unwrap(), [DeviceTopics::Topics(Vec::new())]);
        assert!(logs.lines().is_empty());

        let topics = read(statuses(&[403, 200]), &["hunter2"]).await;
        assert_eq!(topics.unwrap_err(), TopicsError::Refused);
        let lines = logs.lines().concat();
        assert!(lines.contains("status 403"), "{lines}");
        assert!(!lines.contains("hunter2"), "{lines}");
    }

    #[tokio::test]
    async fn ends_before_a_wait_that_is_too_long() {
        let (logs, _guards) = Logs::collect();
        let answer = async || (StatusCode::TOO_MANY_REQUESTS, [("retry-after", "60")]);
        let router = Router::new().route(PATH, get(answer));
        let topics = read(router, &["hunter2"]).await;
        let wait = Some(Duration::from_mins(1));
        assert_eq!(topics.unwrap_err(), TopicsError::Unavailable(wait));

        // Nothing listens there.
        let app = app("http://127.0.0.1:1");
        let providers = Providers::fake(APP, Vec::new());
        let topics = providers.firebase_topics(&app).unwrap();
        let topics = topics.read(&["hunter2"], Instant::now()).await;
        assert_eq!(topics.unwrap_err(), TopicsError::Unavailable(None));
        assert!(!logs.lines().concat().contains("hunter2"));
    }
}
