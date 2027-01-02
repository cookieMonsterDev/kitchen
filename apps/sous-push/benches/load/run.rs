//! A run: a warm-up, the measured part, and the wait until all has arrived.

use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, bail};
use hdrhistogram::Histogram;
use jiff::Timestamp;
use serde_json::{Value, json};
use tokio::{
    sync::Semaphore,
    task::JoinSet,
    time::{Instant, sleep, sleep_until},
};

use crate::{
    client::{Client, Protocol},
    options::Options,
    prepare::wait_until_ready,
    simulator::{Counts, Simulator},
    target::{Batch, Requests, Target},
    usage::Meter,
};

const WARM_UP: &str = "warm-up";
const MAIN: &str = "main";
pub const URGENT: &str = "urgent";

const URGENT_CONNECTIONS: usize = 4;

/// How often to ask the simulator what arrived. The window is filled again as often.
const POLL_INTERVAL: Duration = Duration::from_millis(20);

/// What has not arrived after so much time without any arrival is lost. Longer than the time after
/// which the servers repeat a request, which is up to 72 seconds after Firebase has asked to wait.
pub const PATIENCE: Duration = Duration::from_secs(100);

/// For the server to store the last results, which it does after the provider has answered.
pub const SETTLE_TIME: Duration = Duration::from_secs(1);

const HIGHEST_LATENCY_US: u64 = 3_600_000_000;

/// Requests of one form to the server.
#[derive(Clone)]
pub struct Stream {
    group: &'static str,
    connections: usize,
    /// Deliveries for each second.
    rate: Option<u64>,
    /// `None` goes on until the main stream has ended.
    total: Option<u64>,
    messages: u64,
    recipients: u64,
    first_device: u64,
}

impl Stream {
    pub fn urgent(options: &Options) -> Self {
        Self {
            group: URGENT,
            connections: URGENT_CONNECTIONS,
            rate: Some(options.urgent_rate),
            total: None,
            messages: 1,
            recipients: 1,
            first_device: options.devices / 2,
        }
    }
}

/// What became of the requests of a stream.
#[derive(Default)]
pub struct Sent {
    pub deliveries: AtomicU64,
    /// Deliveries of requests that the server refused, by the status, and those of requests without
    /// an answer.
    refused: Mutex<BTreeMap<u16, u64>>,
    failed: AtomicU64,
    /// One of the answers that refused a request, or an error.
    problem: Mutex<Option<String>>,
    /// From the time that a request was due until its answer.
    answers: Mutex<Option<Histogram<u64>>>,
}

pub struct Run {
    pub options: Options,
    requests: Requests,
    pub simulator: Simulator,
}

pub async fn run(options: Options) -> anyhow::Result<Value> {
    if options.target == Target::SousPush {
        wait_until_ready(&options.server).await?;
    }
    Arc::new(Run::new(options)?).measure().await
}

impl Run {
    pub fn new(options: Options) -> anyhow::Result<Self> {
        Ok(Self {
            requests: Requests::new(&options),
            simulator: Simulator::new(&options.control)?,
            options,
        })
    }

    async fn measure(self: Arc<Self>) -> anyhow::Result<Value> {
        let options = &self.options;
        if let Some(behaviour) = &options.behaviour {
            self.simulator.behave(behaviour).await?;
        }
        let main = Stream {
            group: MAIN,
            connections: options.connections,
            rate: options.rate,
            total: Some(options.total),
            messages: options.messages,
            recipients: options.recipients,
            first_device: 0,
        };
        if options.warm_up > 0 {
            self.simulator.forget().await?;
            let warm_up = Stream {
                group: WARM_UP,
                total: Some(options.warm_up),
                // Others than the measured part begins with.
                first_device: options.devices.saturating_sub(options.warm_up),
                ..main.clone()
            };
            let (sent, counts) = self.send(vec![warm_up]).await?;
            if counts.finished() == 0 {
                let problem = lock(&sent[0].problem);
                bail!("nothing arrived: {problem:?}, {:?}", counts.notes);
            }
        }

        self.simulator.forget().await?;
        let mut streams = vec![main];
        if options.urgent_rate > 0 {
            streams.push(Stream::urgent(options));
        }
        let meter = Meter::start(&options.cgroups)?;
        let started_at = Timestamp::now().as_microsecond();
        let behaviours = tokio::spawn(Arc::clone(&self).change_behaviour());
        let (sent, counts) = self.send(streams).await?;
        if behaviours.is_finished() {
            behaviours.await??;
        } else {
            behaviours.abort();
        }
        let usage = meter.finish(counts.accepted)?;
        Ok(self.report(&sent, &counts, started_at, usage))
    }

    pub async fn change_behaviour(self: Arc<Self>) -> anyhow::Result<()> {
        let started_at = Instant::now();
        for (after, behaviour) in &self.options.later_behaviours {
            sleep_until(started_at + *after).await;
            self.simulator.behave(behaviour).await?;
        }
        Ok(())
    }

    /// Sends all streams, the first of which says when the others end, and waits until all arrived
    /// or nothing arrives any more.
    async fn send(
        self: &Arc<Self>,
        streams: Vec<Stream>,
    ) -> anyhow::Result<(Vec<Arc<Sent>>, Counts)> {
        let sent: Vec<_> = streams.iter().map(|_| Arc::new(Sent::default())).collect();
        let window = Arc::new(Semaphore::new(self.options.window as usize));
        let is_over = Arc::new(AtomicBool::new(false));
        let mut streams = streams.into_iter().zip(&sent).map(|(stream, sent)| {
            let sender = Sender {
                run: Arc::clone(self),
                stream,
                sent: Arc::clone(sent),
                window: Arc::clone(&window),
                is_over: Arc::clone(&is_over),
            };
            tokio::spawn(Arc::new(sender).send())
        });
        let main = streams.next().context("there is no stream")?;
        let others: Vec<_> = streams.collect();
        let sending = async {
            main.await??;
            is_over.store(true, Ordering::Relaxed);
            for other in others {
                other.await??;
            }
            anyhow::Ok(())
        };
        let mut sending = std::pin::pin!(sending);
        let mut is_sent = false;
        let mut finished = 0;
        let mut last_arrival = Instant::now();
        loop {
            tokio::select! {
                result = &mut sending, if !is_sent => {
                    result?;
                    is_sent = true;
                }
                () = sleep(POLL_INTERVAL) => {}
            }
            let counts = self.simulator.counts().await?;
            let new = counts.finished().saturating_sub(finished);
            if new > 0 {
                window.add_permits(new as usize);
                finished += new;
                last_arrival = Instant::now();
            }
            let deliveries = sent
                .iter()
                .map(|sent| sent.deliveries.load(Ordering::Relaxed));
            let has_all = is_sent && finished >= deliveries.sum();
            if has_all || last_arrival.elapsed() > PATIENCE {
                // Ends those that wait for what was lost.
                window.close();
                if !is_sent {
                    sending.await?;
                }
                sleep(SETTLE_TIME).await;
                return Ok((sent, self.simulator.counts().await?));
            }
        }
    }

    pub fn report(
        &self,
        sent: &[Arc<Sent>],
        counts: &Counts,
        started_at: i64,
        usage: Value,
    ) -> Value {
        let expected = sent
            .iter()
            .map(|sent| sent.deliveries.load(Ordering::Relaxed));
        let expected: u64 = expected.sum();
        let failed = sent.iter().map(|sent| sent.failed.load(Ordering::Relaxed));
        let last_at = counts.last_at.unwrap_or(started_at);
        let seconds = (last_at - started_at) as f64 / 1e6;
        let mut refused = BTreeMap::new();
        let mut problems = Vec::new();
        let mut latencies = counts.latencies.clone();
        for (sent, group) in sent.iter().zip(["answers", "urgent answers"]) {
            for (status, count) in &*lock(&sent.refused) {
                *refused.entry(*status).or_insert(0) += count;
            }
            let problem = lock(&sent.problem).clone();
            problems.extend(problem.map(|problem| format!("not accepted: {problem}")));
            if let Some(answers) = &*lock(&sent.answers) {
                latencies.insert(group.to_owned(), describe(answers));
            }
        }
        let recognized = counts.latencies.values().map(|one| one["count"].as_u64());
        let recognized: u64 = recognized.flatten().sum();
        let unknown = counts.accepted.saturating_sub(recognized);
        if unknown > 0 {
            problems.push(format!(
                "{unknown} messages arrived without their data, so repeated ones may hide lost ones"
            ));
        }
        json!({
            "seconds": seconds,
            "deliveries": {
                "expected": expected,
                "arrived": counts.different,
                "gone": counts.gone(),
                "lost": expected.saturating_sub(counts.finished()),
                "repeated": counts.accepted - counts.different,
                "refused": refused,
                "without_answer": failed.sum::<u64>(),
                "per_second": counts.finished() as f64 / seconds.max(f64::MIN_POSITIVE),
            },
            "latencies": latencies,
            "usage": usage,
            "simulator": {
                "answers": counts.answers,
                "connections": counts.connections,
                "not_processed": counts.not_processed,
                "no_answer": counts.no_answer,
                "notes": counts.notes,
            },
            "problems": problems,
        })
    }
}

/// Sends the requests of one stream.
pub struct Sender {
    pub run: Arc<Run>,
    pub stream: Stream,
    pub sent: Arc<Sent>,
    pub window: Arc<Semaphore>,
    pub is_over: Arc<AtomicBool>,
}

impl Sender {
    pub async fn send(self: Arc<Self>) -> anyhow::Result<()> {
        let next = Arc::new(AtomicU64::new(0));
        let start = (Instant::now(), Timestamp::now().as_microsecond());
        let mut workers = JoinSet::new();
        for _ in 0..self.stream.connections {
            workers.spawn(Arc::clone(&self).work(Arc::clone(&next), start));
        }
        let mut all = new_histogram();
        for answers in workers.join_all().await {
            all.add(answers)?;
        }
        *lock(&self.sent.answers) = Some(all);
        Ok(())
    }

    /// Sends the next request that no other worker has taken, until there are no more.
    async fn work(self: Arc<Self>, next: Arc<AtomicU64>, start: (Instant, i64)) -> Histogram<u64> {
        let Stream {
            group,
            rate,
            total,
            messages,
            recipients,
            first_device,
            ..
        } = self.stream;
        let (started_at, started_us) = start;
        let deliveries = messages * recipients;
        let requests = total.map(|total| total.div_ceil(deliveries));
        let options = &self.run.options;
        let protocol = match options.target {
            Target::SousPush | Target::Gorush => Protocol::Http1,
            Target::GorushGrpc => Protocol::Grpc,
        };
        let mut client = Client::new(&options.server, protocol);
        let mut answers = new_histogram();
        loop {
            let number = next.fetch_add(1, Ordering::Relaxed);
            if requests.is_some_and(|requests| number >= requests) {
                return answers;
            }
            let after = match rate {
                Some(rate) => {
                    let after = due_after(number * deliveries, rate);
                    sleep_until(started_at + after).await;
                    after
                }
                None => {
                    let Ok(permits) = self.window.acquire_many(deliveries as u32).await else {
                        return answers;
                    };
                    // They come back when the messages arrive.
                    permits.forget();
                    started_at.elapsed()
                }
            };
            if total.is_none() && self.is_over.load(Ordering::Relaxed) {
                return answers;
            }
            let request = self.run.requests.of(&Batch {
                group,
                due_us: started_us + after.as_micros() as i64,
                number,
                first_device: first_device + number * deliveries,
                messages,
                recipients,
                is_urgent: group == URGENT,
            });
            let answer = client.send(request).await;
            let latency = (started_at + after).elapsed().as_micros();
            answers.saturating_record((latency as u64).max(1));
            self.count(answer, deliveries);
        }
    }

    fn count(&self, answer: anyhow::Result<crate::client::Answer>, deliveries: u64) {
        let problem = match answer {
            Ok(answer) if answer.status.is_success() => {
                self.sent
                    .deliveries
                    .fetch_add(deliveries, Ordering::Relaxed);
                return;
            }
            Ok(answer) => {
                let status = answer.status.as_u16();
                *lock(&self.sent.refused).entry(status).or_default() += deliveries;
                format!("{status}: {}", String::from_utf8_lossy(&answer.body))
            }
            Err(error) => {
                self.sent.failed.fetch_add(deliveries, Ordering::Relaxed);
                format!("{error:#}")
            }
        };
        lock(&self.sent.problem).get_or_insert(problem);
        if self.stream.rate.is_none() {
            self.window.add_permits(deliveries as usize);
        }
    }
}

/// When the delivery with this number is due after the start.
fn due_after(delivery: u64, rate: u64) -> Duration {
    let nanoseconds = u128::from(delivery) * 1_000_000_000 / u128::from(rate);
    Duration::from_nanos(nanoseconds as u64)
}

fn new_histogram() -> Histogram<u64> {
    Histogram::new_with_bounds(1, HIGHEST_LATENCY_US, 3).expect("the bounds are valid")
}

/// In the form of the simulator.
fn describe(latencies: &Histogram<u64>) -> Value {
    json!({
        "count": latencies.len(),
        "p50_us": latencies.value_at_quantile(0.5),
        "p90_us": latencies.value_at_quantile(0.9),
        "p99_us": latencies.value_at_quantile(0.99),
        "p999_us": latencies.value_at_quantile(0.999),
        "highest_us": latencies.max(),
    })
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use axum::{
        Json, Router,
        extract::State,
        http::StatusCode,
        routing::{delete, get, post, put},
    };
    use tokio::net::TcpListener;

    use super::*;

    /// A server that loses and refuses some requests, and the simulator that counts the others but
    /// does not find the data of the first ones.
    #[derive(Default)]
    struct Fake {
        loses_every: u64,
        refuses_every: u64,
        unknown: u64,
        requests: AtomicU64,
        arrived: AtomicU64,
        behaviours: AtomicU64,
    }

    impl Fake {
        async fn run(self, arguments: &str) -> (Arc<Self>, Value) {
            let fake = Arc::new(self);
            let router = Router::new()
                .route("/health/ready", get(StatusCode::OK))
                .route("/v1/apps/bench/messages", post(accept))
                .route("/counts", get(count))
                .route("/requests", delete(forget))
                .route("/behaviour", put(change))
                .with_state(Arc::clone(&fake));
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            tokio::spawn(axum::serve(listener, router).into_future());
            let arguments = format!("run --server {address} --control {address} {arguments}");
            let arguments = arguments.split_whitespace().map(str::to_owned);
            let result = run(Options::from_arguments(arguments).unwrap()).await;
            (fake, result.unwrap())
        }
    }

    async fn accept(State(fake): State<Arc<Fake>>, Json(message): Json<Value>) -> StatusCode {
        let is_nth = |number: u64, every: u64| every > 0 && number.is_multiple_of(every);
        let number = 1 + fake.requests.fetch_add(1, Ordering::Relaxed);
        if is_nth(number, fake.refuses_every) {
            return StatusCode::SERVICE_UNAVAILABLE;
        }
        let recipients = message["to"]["users"].as_array().map_or(1, Vec::len) as u64;
        if !is_nth(number, fake.loses_every) {
            fake.arrived.fetch_add(recipients, Ordering::Relaxed);
        }
        StatusCode::ACCEPTED
    }

    async fn count(State(fake): State<Arc<Fake>>) -> Json<Value> {
        let arrived = fake.arrived.load(Ordering::Relaxed);
        let latency = json!({ "count": arrived - arrived.min(fake.unknown), "p50_us": 7 });
        Json(json!({
            "not_processed": 0, "no_answer": 0, "answers": {}, "accepted": arrived,
            "different": arrived, "connections": 1, "notes": [], "latencies": { "main": latency },
            "last_at": Timestamp::now().as_microsecond(),
        }))
    }

    async fn forget(State(fake): State<Arc<Fake>>) -> StatusCode {
        fake.arrived.store(0, Ordering::Relaxed);
        StatusCode::NO_CONTENT
    }

    async fn change(State(fake): State<Arc<Fake>>) -> StatusCode {
        fake.behaviours.fetch_add(1, Ordering::Relaxed);
        StatusCode::NO_CONTENT
    }

    #[tokio::test(start_paused = true)]
    async fn sends_all_at_the_given_rate() {
        let arguments = "--recipients 5 --rate 1000 --total 3000 --warm-up 100 --urgent-rate 10 \
                         --behaviour {} --later 1={}";
        let (fake, result) = Fake::default().run(arguments).await;

        let deliveries = &result["deliveries"];
        let expected = deliveries["expected"].as_u64().unwrap();
        assert!((3025..=3035).contains(&expected), "{expected}");
        assert_eq!(deliveries["arrived"], expected);
        assert_eq!(deliveries["lost"], 0);
        assert_eq!(result["latencies"]["main"]["p50_us"], 7);
        assert_eq!(result["latencies"]["answers"]["count"], 600);
        assert_eq!(result["problems"], json!([]));
        assert_eq!(fake.behaviours.load(Ordering::Relaxed), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn counts_what_was_lost_or_refused() {
        let fake = Fake {
            loses_every: 10,
            refuses_every: 7,
            ..Fake::default()
        };
        let (_, result) = fake.run("--total 210 --connections 1").await;
        let deliveries = &result["deliveries"];
        assert_eq!(deliveries["refused"], json!({ "503": 30 }));
        assert_eq!(deliveries["expected"], 180);
        assert_eq!(deliveries["lost"], 18);
        assert_eq!(result["problems"], json!(["not accepted: 503: "]));
    }

    #[tokio::test(start_paused = true)]
    async fn says_when_messages_are_not_recognized() {
        let fake = Fake {
            unknown: 3,
            ..Fake::default()
        };
        let (_, result) = fake.run("--total 10").await;
        let problem = "3 messages arrived without their data, so repeated ones may hide lost ones";
        assert_eq!(result["problems"], json!([problem]));
    }

    /// Everything that is on its way is lost, so nothing makes room for more.
    #[tokio::test(start_paused = true)]
    async fn ends_when_the_window_stays_full() {
        let fake = Fake {
            loses_every: 1,
            ..Fake::default()
        };
        let (_, result) = fake.run("--total 1000 --window 20").await;
        assert_eq!(result["deliveries"]["expected"], 20);
        assert_eq!(result["deliveries"]["lost"], 20);
    }

    #[test]
    fn deliveries_are_due_in_equal_distances() {
        assert_eq!(due_after(0, 3), Duration::ZERO);
        assert_eq!(due_after(3, 3), Duration::from_secs(1));
        assert_eq!(
            due_after(36_000_000_000, 10_000),
            Duration::from_secs(3_600_000)
        );
    }
}
