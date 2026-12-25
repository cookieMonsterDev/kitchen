//! Loads the keys of an identity provider from its JSON Web Key Set (JWKS).

use std::{sync::Arc, time::Duration};

use anyhow::{Context, anyhow, ensure};
use reqwest::{Client, StatusCode, Url};
use tokio::{
    sync::{mpsc, watch},
    time::{Instant, timeout_at},
};
use tracing::warn;

use super::{
    TokenError,
    keys::{self, Key, KeySet},
};
use crate::outgoing::{self, RequestError};

const PACE: Pace = Pace {
    timeout: Duration::from_secs(2),
    pause: Duration::from_secs(5),
    refresh: Duration::from_mins(5),
};

/// When the endpoint is asked.
#[derive(Clone, Copy)]
struct Pace {
    /// How long an answer may take.
    timeout: Duration,
    /// The least time between an answer and the next request, whatever tokens clients invent.
    pause: Duration,
    /// How long keys are used before they are loaded again. A key that the identity provider
    /// removed works until then.
    refresh: Duration,
}

/// The keys at an endpoint. One task loads them for all threads, so that no request depends on
/// the runtime of the thread, or on the client, that needed it first.
pub struct RemoteKeys {
    loaded: watch::Receiver<Loaded>,
    /// Holds at most one wish, which is enough for everybody.
    wishes: mpsc::Sender<()>,
    pause: Duration,
}

#[derive(Default)]
struct Loaded {
    /// From the last request that worked.
    keys: KeySet,
    /// When the last request ended.
    asked_at: Option<Instant>,
    has_failed: bool,
}

impl RemoteKeys {
    /// Starts the task in the current runtime.
    pub fn new(url: Url) -> anyhow::Result<Self> {
        Self::with_pace(url, PACE)
    }

    fn with_pace(url: Url, pace: Pace) -> anyhow::Result<Self> {
        let client = outgoing::client()
            .timeout(pace.timeout)
            .build()
            .context("cannot create the HTTP client for the keys of tokens")?;
        let (sender, loaded) = watch::channel(Loaded::default());
        let (wishes, receiver) = mpsc::channel(1);
        tokio::spawn(keep_loaded(client, url, pace, sender, receiver));
        Ok(Self {
            loaded,
            wishes,
            pause: pace.pause,
        })
    }

    /// Finds the keys with this ID, and loads the set again if it does not hold them.
    ///
    /// When the endpoint does not know the ID either, the token counts as expired, as in
    /// Centrifugo: during a rotation it can be signed with a key that is not published yet. The
    /// client then comes back with a new token, while an invalid one would keep it away.
    pub async fn find(&self, id: &str) -> Result<Arc<[Key]>, TokenError> {
        let mut loaded = self.loaded.clone();
        {
            let loaded = loaded.borrow_and_update();
            if let Some(keys) = loaded.keys.get(id) {
                return Ok(Arc::clone(keys));
            }
            if loaded
                .asked_at
                .is_some_and(|time| time.elapsed() < self.pause)
            {
                return Err(TokenError::Unavailable);
            }
        }
        // It fails when somebody else has the same wish. The answer is for both.
        _ = self.wishes.try_send(());
        let is_stopped = loaded.changed().await.is_err();
        let loaded = loaded.borrow();
        match loaded.keys.get(id) {
            Some(keys) => Ok(Arc::clone(keys)),
            None if is_stopped || loaded.has_failed => Err(TokenError::Unavailable),
            None => Err(TokenError::Expired),
        }
    }
}

/// Loads the keys when somebody needs them for the first time, and then again and again, until
/// [`RemoteKeys`] is dropped.
async fn keep_loaded(
    client: Client,
    url: Url,
    pace: Pace,
    loaded: watch::Sender<Loaded>,
    mut wishes: mpsc::Receiver<()>,
) {
    let mut is_needed = wishes.recv().await.is_some();
    while is_needed {
        let answer = load(&client, url.clone()).await;
        let asked_at = Instant::now();
        loaded.send_modify(|loaded| {
            loaded.asked_at = Some(asked_at);
            loaded.has_failed = answer.is_err();
            match answer {
                Ok(keys) => loaded.keys = keys,
                Err(error) => warn!(
                    error = format!("{error:#}"),
                    "cannot load the keys of tokens"
                ),
            }
        });
        is_needed = loop {
            match timeout_at(asked_at + pace.refresh, wishes.recv()).await {
                // From somebody who waited for the answer that is already there.
                Ok(Some(())) if asked_at.elapsed() < pace.pause => {}
                Ok(wish) => break wish.is_some(),
                Err(_) => break true,
            }
        };
    }
}

async fn load(client: &Client, url: Url) -> anyhow::Result<KeySet> {
    let request = client.get(url).send().await;
    let response = request.map_err(RequestError::from)?;
    let status = response.status();
    ensure!(status == StatusCode::OK, "the endpoint answered {status}");
    let body = outgoing::read_body(response).await?;
    keys::from_jwks(&body).map_err(|_| anyhow!("the answer is not a JSON Web Key Set"))
}

#[cfg(test)]
mod tests {
    use std::{sync::Barrier, thread};

    use serde_json::json;
    use tokio::{
        runtime::Builder,
        time::{sleep, timeout},
    };

    use super::*;
    use crate::auth::testing::{FIXTURES, Provider};

    const LONG: Duration = Duration::from_secs(3600);
    /// Asks when a token needs it, and never waits between two requests.
    const EAGER: Pace = Pace {
        timeout: Duration::from_secs(10),
        pause: Duration::ZERO,
        refresh: LONG,
    };
    /// Asks only once.
    const PATIENT: Pace = Pace {
        pause: LONG,
        ..EAGER
    };

    async fn provider() -> Provider {
        Provider::start(&FIXTURES["jwks"]).await
    }

    fn remote_keys(provider: &Provider, pace: Pace) -> RemoteKeys {
        RemoteKeys::with_pace(provider.url.clone(), pace).unwrap()
    }

    fn error(result: Result<Arc<[Key]>, TokenError>) -> Option<TokenError> {
        result.err()
    }

    #[tokio::test]
    async fn asks_only_when_a_token_needs_it() {
        let provider = provider().await;
        let pace = Pace {
            refresh: Duration::from_millis(1),
            ..EAGER
        };
        let keys = remote_keys(&provider, pace);
        sleep(Duration::from_millis(50)).await;
        assert_eq!(provider.requests(), 0);
        assert!(keys.find("rsa").await.is_ok());
    }

    /// Like the shards of a node, of which the first stops while everybody waits.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn asks_once_for_all_threads() {
        let provider = provider().await;
        provider.delay(Duration::from_millis(500));
        let keys = Arc::new(remote_keys(&provider, PATIENT));
        let start = Arc::new(Barrier::new(9));
        let threads: Vec<_> = (0..9)
            .map(|index| {
                let (keys, start) = (Arc::clone(&keys), Arc::clone(&start));
                thread::spawn(move || {
                    let runtime = Builder::new_current_thread().enable_all().build().unwrap();
                    runtime.block_on(async {
                        if index == 0 {
                            let short = Duration::from_millis(100);
                            assert!(timeout(short, keys.find("rsa")).await.is_err());
                        }
                        start.wait();
                        if index > 0 {
                            assert!(keys.find("rsa").await.is_ok());
                        }
                    });
                })
            })
            .collect();
        for thread in threads {
            tokio::task::spawn_blocking(|| thread.join().unwrap())
                .await
                .unwrap();
        }
        // Time for a second request, which must not come.
        sleep(Duration::from_millis(100)).await;
        assert_eq!(provider.requests(), 1);
    }

    #[tokio::test]
    async fn invented_ids_cause_one_request() {
        let provider = provider().await;
        let keys = remote_keys(&provider, PATIENT);
        // The endpoint has answered that it does not know this one.
        assert_eq!(error(keys.find("0").await), Some(TokenError::Expired));
        for id in 1..100 {
            let result = keys.find(&id.to_string()).await;
            assert_eq!(error(result), Some(TokenError::Unavailable));
        }
        assert!(keys.find("rsa").await.is_ok());
        assert_eq!(provider.requests(), 1);
    }

    #[tokio::test]
    async fn finds_a_key_that_was_added() {
        let provider = Provider::start(json!({"keys": []})).await;
        let keys = remote_keys(&provider, EAGER);
        assert_eq!(error(keys.find("rsa").await), Some(TokenError::Expired));
        provider.answer("200 OK", &FIXTURES["jwks"]);
        assert!(keys.find("rsa").await.is_ok());
    }

    #[tokio::test]
    async fn forgets_a_key_that_was_removed() {
        let provider = provider().await;
        let pace = Pace {
            refresh: Duration::from_millis(20),
            ..PATIENT
        };
        let keys = remote_keys(&provider, pace);
        assert!(keys.find("rsa").await.is_ok());
        provider.answer("200 OK", json!({"keys": []}));
        let is_forgotten = async {
            while keys.find("rsa").await.is_ok() {
                sleep(Duration::from_millis(5)).await;
            }
        };
        timeout(Duration::from_secs(10), is_forgotten)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn keeps_keys_while_the_endpoint_fails() {
        let provider = provider().await;
        let keys = remote_keys(&provider, EAGER);
        assert!(keys.find("rsa").await.is_ok());
        let too_large = format!(r#"{{"keys": []}}{}"#, " ".repeat(1024 * 1024));
        for (status, body) in [
            ("500 Internal Server Error", ""),
            ("302 Found", ""),
            ("404 Not Found", r#"{"keys": []}"#),
            ("200 OK", "<html>"),
            ("200 OK", r#"{"error": "hunter2"}"#),
            ("200 OK", &too_large),
        ] {
            provider.answer(status, body);
            let requests = provider.requests();
            let result = keys.find("new").await;
            assert_eq!(error(result), Some(TokenError::Unavailable), "{status}");
            assert!(provider.requests() > requests, "{status}");
            assert!(keys.find("rsa").await.is_ok(), "{status}");
        }
    }

    #[tokio::test]
    async fn does_not_wait_long_for_an_answer() {
        let provider = provider().await;
        provider.delay(LONG);
        let pace = Pace {
            timeout: Duration::from_millis(50),
            ..EAGER
        };
        let keys = remote_keys(&provider, pace);
        let result = timeout(Duration::from_secs(5), keys.find("rsa")).await;
        assert_eq!(error(result.unwrap()), Some(TokenError::Unavailable));
        provider.delay(Duration::ZERO);
        let is_found = async { while keys.find("rsa").await.is_err() {} };
        timeout(Duration::from_secs(10), is_found).await.unwrap();
    }

    #[tokio::test]
    async fn explains_a_failure_without_the_url() {
        let provider = provider().await;
        let client = outgoing::client().build().unwrap();
        for (status, body, reason) in [
            ("302 Found", "", "answered 302"),
            (
                "200 OK",
                r#"{"error": "hunter2"}"#,
                "not a JSON Web Key Set",
            ),
        ] {
            provider.answer(status, body);
            let error = load(&client, provider.url.clone()).await.unwrap_err();
            let message = format!("{error:#}");
            assert!(message.contains(reason), "{message}");
            assert!(!message.contains("hunter2"), "{message}");
        }
        // Nobody listens on this port.
        let url = "http://127.0.0.1:1/?secret=hunter2".parse().unwrap();
        let message = format!("{:#}", load(&client, url).await.unwrap_err());
        assert!(!message.contains("hunter2"), "{message}");
    }

    #[tokio::test]
    async fn stops_the_task_when_nobody_can_ask_any_more() {
        let provider = provider().await;
        let keys = remote_keys(&provider, PATIENT);
        assert!(keys.find("rsa").await.is_ok());
        let mut loaded = keys.loaded.clone();
        loaded.mark_unchanged();
        drop(keys);
        let end = timeout(Duration::from_secs(5), loaded.changed()).await;
        assert!(end.unwrap().is_err());
    }
}
