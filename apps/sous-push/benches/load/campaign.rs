//! One campaign to all devices, with urgent messages next to it.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, bail};
use http::Request;
use jiff::Timestamp;
use serde_json::{Value, json};
use tokio::{
    sync::Semaphore,
    time::{Instant, sleep},
};

use crate::{
    client::{Client, Protocol},
    devices::Provider,
    options::Options,
    prepare::wait_until_ready,
    run::{PATIENCE, Run, SETTLE_TIME, Sender, Sent, Stream, URGENT},
    target::Requests,
    usage::Meter,
};

const CAMPAIGN: &str = "campaign";

const POLL_INTERVAL: Duration = Duration::from_millis(100);

/// What Google allows a project in a minute. By default, sous-push stays far below it, as Google asks
/// for a campaign.
const FCM_SPEED: u32 = 600_000;

/// The aims for 1 million devices on 2 CPUs.
const MOST_SECONDS: f64 = 120.0;
const HIGHEST_URGENT_P99_US: u64 = 1_000_000;
const MOST_MEMORY: u64 = 150 * 1024 * 1024;

pub async fn run(options: Options) -> anyhow::Result<Value> {
    wait_until_ready(&options.server).await?;
    let is_fcm = options.provider == Provider::Fcm;
    let speed = options.speed.or(is_fcm.then_some(FCM_SPEED));
    let requests = Requests::new(&options);
    let run = Arc::new(Run::new(options)?);
    if let Some(behaviour) = &run.options.behaviour {
        run.simulator.behave(behaviour).await?;
    }
    run.simulator.forget().await?;

    let sent = [Arc::new(Sent::default()), Arc::new(Sent::default())];
    let is_over = Arc::new(AtomicBool::new(false));
    let meter = Meter::start(&run.options.cgroups)?;
    let started_at = Timestamp::now().as_microsecond();
    let behaviours = tokio::spawn(Arc::clone(&run).change_behaviour());
    let urgent = (run.options.urgent_rate > 0).then(|| {
        let sender = Sender {
            run: Arc::clone(&run),
            stream: Stream::urgent(&run.options),
            sent: Arc::clone(&sent[1]),
            // Only for streams without a rate.
            window: Arc::new(Semaphore::new(0)),
            is_over: Arc::clone(&is_over),
        };
        tokio::spawn(Arc::new(sender).send())
    });

    let mut client = Client::new(&run.options.server, Protocol::Http1);
    let campaign = ask(&mut client, requests.campaign(CAMPAIGN, started_at, speed)).await?;
    let id = campaign["id"].as_str().context("the campaign has no ID")?;
    let campaign = wait_until_finished(&mut client, &requests, id).await?;
    is_over.store(true, Ordering::Relaxed);
    if let Some(urgent) = urgent {
        urgent.await??;
    }
    if behaviours.is_finished() {
        behaviours.await??;
    } else {
        behaviours.abort();
    }
    sleep(SETTLE_TIME).await;
    let counts = run.simulator.counts().await?;
    let usage = meter.finish(counts.accepted)?;

    let devices = run.options.devices;
    sent[0].deliveries.store(devices, Ordering::Relaxed);
    let mut report = run.report(&sent, &counts, started_at, usage);
    let missed = missed_aims(&report, &campaign);
    let problems = report["problems"].as_array_mut();
    problems.context("there are no problems")?.extend(missed);
    report["campaign"] = campaign;
    Ok(report)
}

async fn ask(client: &mut Client, request: Request<Vec<u8>>) -> anyhow::Result<Value> {
    let answer = client.send(request).await?;
    if !answer.status.is_success() {
        let text = String::from_utf8_lossy(&answer.body);
        bail!("the server refused with {}: {text}", answer.status);
    }
    Ok(serde_json::from_slice(&answer.body)?)
}

/// Returns the campaign as the server shows it at the end, or when nothing arrives any more.
async fn wait_until_finished(
    client: &mut Client,
    requests: &Requests,
    id: &str,
) -> anyhow::Result<Value> {
    let mut finished = 0;
    let mut last_arrival = Instant::now();
    loop {
        let campaign = ask(client, requests.read_campaign(id)).await?;
        // The urgent messages go on, so what arrives says nothing about the campaign.
        let counts = &campaign["counts"];
        let counts = ["accepted", "failed", "stopped"].map(|name| counts[name].as_u64());
        let now_finished = counts.into_iter().flatten().sum();
        if now_finished > finished {
            finished = now_finished;
            last_arrival = Instant::now();
        }
        if campaign["status"] == "finished" || last_arrival.elapsed() > PATIENCE {
            return Ok(campaign);
        }
        sleep(POLL_INTERVAL).await;
    }
}

fn missed_aims(report: &Value, campaign: &Value) -> Vec<Value> {
    let mut missed = Vec::new();
    if campaign["status"] != "finished" {
        missed.push(json!("the campaign did not end"));
    }
    let seconds = report["seconds"].as_f64().unwrap_or_default();
    if seconds > MOST_SECONDS {
        missed.push(json!(format!("it took {seconds:.0} s")));
    }
    let p99 = report["latencies"][URGENT]["p99_us"].as_u64();
    if let Some(p99) = p99.filter(|p99| *p99 > HIGHEST_URGENT_P99_US) {
        missed.push(json!(format!("1% of the urgent messages took {p99} us")));
    }
    let memory = report["usage"]["server"]["peak_memory_bytes"].as_u64();
    if let Some(memory) = memory.filter(|memory| *memory > MOST_MEMORY) {
        missed.push(json!(format!("the server used {memory} bytes of memory")));
    }
    missed
}

#[cfg(test)]
mod tests {
    use std::sync::{Mutex, atomic::AtomicU64};

    use axum::{
        Json, Router,
        extract::State,
        http::StatusCode,
        routing::{delete, get, post},
    };
    use tokio::net::TcpListener;

    use super::*;

    /// A server that needs some time for a campaign, and the simulator that counts what arrived.
    #[derive(Default)]
    struct Fake {
        campaign: Mutex<Value>,
        reads: AtomicU64,
        urgent: AtomicU64,
    }

    async fn start(
        State(fake): State<Arc<Fake>>,
        Json(body): Json<Value>,
    ) -> (StatusCode, Json<Value>) {
        *fake.campaign.lock().unwrap() = body;
        (StatusCode::ACCEPTED, Json(json!({ "id": "cmp_1" })))
    }

    async fn read(State(fake): State<Arc<Fake>>) -> Json<Value> {
        let read = fake.reads.fetch_add(1, Ordering::Relaxed);
        let status = if read < 5 { "running" } else { "finished" };
        Json(json!({ "status": status, "counts": { "accepted": read.min(5) * 20 } }))
    }

    async fn accept(State(fake): State<Arc<Fake>>) -> StatusCode {
        fake.urgent.fetch_add(1, Ordering::Relaxed);
        StatusCode::ACCEPTED
    }

    async fn count(State(fake): State<Arc<Fake>>) -> Json<Value> {
        let urgent = fake.urgent.load(Ordering::Relaxed);
        Json(json!({
            "not_processed": 0, "no_answer": 0, "answers": {}, "accepted": 100 + urgent,
            "different": 100 + urgent, "connections": 1, "notes": [],
            "latencies": {
                "campaign": { "count": 100 },
                "urgent": { "count": urgent, "p99_us": 2_000_000 },
            },
            "last_at": Timestamp::now().as_microsecond(),
        }))
    }

    #[tokio::test(start_paused = true)]
    async fn sends_urgent_messages_until_the_campaign_ends() {
        let fake = Arc::new(Fake::default());
        let router = Router::new()
            .route("/health/ready", get(StatusCode::OK))
            .route("/v1/apps/bench/campaigns", post(start))
            .route("/v1/apps/bench/campaigns/cmp_1", get(read))
            .route("/v1/apps/bench/messages", post(accept))
            .route("/counts", get(count))
            .route("/requests", delete(StatusCode::NO_CONTENT))
            .with_state(Arc::clone(&fake));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(axum::serve(listener, router).into_future());
        let arguments = format!(
            "campaign --server {address} --control {address} --provider fcm --devices 100 \
             --urgent-rate 50"
        );
        let arguments = arguments.split_whitespace().map(str::to_owned);
        let report = run(Options::from_arguments(arguments).unwrap())
            .await
            .unwrap();

        let body = fake.campaign.lock().unwrap().clone();
        assert_eq!(body["audience"], "everyone");
        assert_eq!(body["speed"], 600_000);
        assert_eq!(report["campaign"]["status"], "finished");
        let urgent = fake.urgent.load(Ordering::Relaxed);
        assert!(urgent > 0);
        assert_eq!(report["deliveries"]["expected"], 100 + urgent);
        assert_eq!(report["deliveries"]["lost"], 0);
        let slow = json!(["1% of the urgent messages took 2000000 us"]);
        assert_eq!(report["problems"], slow);
    }
}
