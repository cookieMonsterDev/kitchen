//! The control API of the simulated providers.

use std::collections::BTreeMap;

use reqwest::Method;
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::Value;

/// The most subscriptions that the simulator gives at once.
pub const MAX_SUBSCRIPTIONS: u64 = 10_000;

pub struct Simulator {
    client: reqwest::Client,
    url: String,
}

/// What arrived so far.
#[derive(Clone, Deserialize, Default, Debug)]
pub struct Counts {
    pub not_processed: u64,
    pub no_answer: u64,
    pub answers: BTreeMap<u16, u64>,
    pub accepted: u64,
    /// Without repeated ones.
    pub different: u64,
    pub connections: u64,
    pub notes: Value,
    pub latencies: BTreeMap<String, Value>,
    /// In microseconds of Unix time.
    pub last_at: Option<i64>,
}

impl Counts {
    /// Deliveries to devices that the provider does not know any more. They end with this answer.
    pub fn gone(&self) -> u64 {
        [404, 410]
            .iter()
            .filter_map(|status| self.answers.get(status))
            .sum()
    }

    pub fn finished(&self) -> u64 {
        self.different + self.gone()
    }
}

impl Simulator {
    pub fn new(address: &str) -> anyhow::Result<Self> {
        Ok(Self {
            client: reqwest::Client::builder().no_proxy().build()?,
            url: format!("http://{address}"),
        })
    }

    pub async fn counts(&self) -> anyhow::Result<Counts> {
        self.get("/counts").await
    }

    /// Counts from zero again.
    pub async fn forget(&self) -> anyhow::Result<()> {
        self.change(Method::DELETE, "/requests", None).await
    }

    pub async fn behave(&self, behaviour: &Value) -> anyhow::Result<()> {
        self.change(Method::PUT, "/behaviour", Some(behaviour))
            .await
    }

    /// Browsers that subscribed to a push service with this origin.
    pub async fn subscriptions(
        &self,
        origin: &str,
        first: u64,
        count: u64,
    ) -> anyhow::Result<Vec<Value>> {
        let path = format!("/subscriptions?origin={origin}&first={first}&count={count}");
        self.get(&path).await
    }

    async fn get<T: DeserializeOwned>(&self, path: &str) -> anyhow::Result<T> {
        let answer = self
            .client
            .get(format!("{}{path}", self.url))
            .send()
            .await?;
        Ok(answer.error_for_status()?.json().await?)
    }

    async fn change(&self, method: Method, path: &str, body: Option<&Value>) -> anyhow::Result<()> {
        let mut request = self.client.request(method, format!("{}{path}", self.url));
        if let Some(body) = body {
            request = request.json(body);
        }
        request.send().await?.error_for_status()?;
        Ok(())
    }
}
