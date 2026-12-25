//! The course of a scenario: open the connections, warm up, measure, wait for the last
//! messages, and report.

use std::{
    sync::{Arc, atomic::Ordering},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, bail};
use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
use serde_json::{Value, json};

use crate::{
    http,
    options::Options,
    presence,
    server_usage::{Memory, Usage},
    statistics::Statistics,
    worker::{Shared, Timeline, Worker},
};

const HEALTH_PATIENCE: Duration = Duration::from_secs(30);

/// How long the opening of connections may take without any progress.
const OPENING_PATIENCE: Duration = Duration::from_secs(30);

/// What the pools of Go hold is only garbage for the second collection. More of them did not
/// change the memory of Centrifugo any further.
const GARBAGE_COLLECTIONS: usize = 2;

const TICK: Duration = Duration::from_millis(5);

/// Between the last connection and the first message.
const LEAD: Duration = Duration::from_millis(50);

pub fn run(options: Options) -> anyhow::Result<Value> {
    raise_open_files_limit()?;
    wait_for_health(&options)?;
    collect_garbage(&options)?;
    let usage_before = read_usage(&options)?;

    let options = Arc::new(options);
    let shared = Arc::new(Shared::new());
    let opening_since = Instant::now();
    let threads: Vec<_> = (0..options.threads)
        .map(|thread| {
            let worker = Worker::new(Arc::clone(&options), Arc::clone(&shared), thread)?;
            let name = format!("load-{thread}");
            thread::Builder::new()
                .name(name)
                .spawn(move || worker.run())
        })
        .collect::<Result<_, _>>()?;
    let opened = wait_for_connections(&options, &shared);
    let opening_time = opening_since.elapsed();

    let measured = opened.and_then(|()| measure(&options, &shared));
    // While the clients are still connected.
    let wrong_presence = measured
        .is_ok()
        .then(|| presence::count_wrong_channels(&options));
    let usage_at_end = measured.is_ok().then(|| {
        collect_garbage(&options)?;
        read_usage(&options)
    });
    shared.is_stopped.store(true, Ordering::Relaxed);
    let mut statistics = Statistics::default();
    for thread in threads {
        let result = thread.join().expect("a thread of the generator panicked");
        statistics.merge(result?);
    }
    let measured = measured.with_context(|| format!("problems: {:?}", statistics.problems))?;
    let memory = usage_at_end
        .transpose()?
        .flatten()
        .map(|usage| usage.memory);

    let plan = &options.plan;
    let window = options.window.as_secs_f64();
    let scheduled = plan.rate * options.window.as_secs();
    let (expected, delivered) = (statistics.expected, statistics.measured_delivered);
    let server = usage_before.zip(measured).zip(memory);
    let redis = server.and_then(|((_, measured), _)| {
        let (start, end) = measured.redis?;
        Some(json!({
            "cpu_seconds": end.cpu.since(start.cpu),
            "memory_at_window_end": end.memory,
        }))
    });
    let server = server.map(|((before, measured), after_garbage)| {
        let Measured {
            start, end, peak, ..
        } = measured;
        json!({
            "cpu_seconds": end.cpu.since(start.cpu),
            "memory_before_connections": before.memory,
            "memory_at_window_start": start.memory,
            "memory_at_window_end": end.memory,
            "memory_at_end": after_garbage,
            "memory_peak": peak,
            "memory_per_connection": (plan.connections > 0)
                .then(|| after_garbage.per_connection(before.memory, plan.connections)),
        })
    });
    Ok(json!({
        "scenario": options.scenario,
        "options": options.to_json(),
        "messages": {
            "scheduled": scheduled,
            "sent": statistics.measured_sent,
            "refused": statistics.refused,
        },
        "deliveries": {
            "offered_per_second": plan.offered_deliveries(),
            "achieved_per_second": statistics.deliveries_in_window as f64 / window,
            "in_window": statistics.deliveries_in_window,
            "expected": expected,
            "delivered": delivered,
            "lost": expected.saturating_sub(delivered),
            "duplicated": statistics.duplicated + delivered.saturating_sub(expected),
            "misrouted": statistics.misrouted,
        },
        "connections": {
            "opened_before_window": plan.connections,
            "opening_seconds": opening_time.as_secs_f64(),
            "in_window": statistics.connects_in_window,
            "per_second": statistics.connects_in_window as f64 / window,
            "failed": shared.failed.load(Ordering::Relaxed),
            "pings_in_window": statistics.pings_in_window,
            "received_messages_in_window": statistics.received_messages,
            "received_bytes_in_window": statistics.received_bytes,
        },
        "recovery": plan.outage.map(|_| {
            let recovered = statistics.recovery_latency.count();
            json!({
                "recovered": recovered,
                "not_recovered": statistics.not_recovered,
                "absent": plan.connections - recovered - statistics.not_recovered,
                "failed_attempts": statistics.failed_returns,
            })
        }),
        "channels_with_wrong_presence": wrong_presence.transpose()?.flatten(),
        "latency_microseconds": statistics.latencies(),
        "generator": { "thread_busy_shares": statistics.thread_busy_shares },
        "server": server,
        "redis": redis,
        "problems": statistics.problems,
    }))
}

/// What the server used in the window, or after an outage until all clients were back.
#[derive(Clone, Copy)]
struct Measured {
    start: Usage,
    end: Usage,
    /// The highest values while the clients came back.
    peak: Option<Memory>,
    redis: Option<(Usage, Usage)>,
}

/// Returns nothing if the usage of the server is not known.
fn measure(options: &Options, shared: &Shared) -> anyhow::Result<Option<Measured>> {
    let start = shared.now() + LEAD.as_nanos() as u64;
    let measure_from = start + options.warm_up.as_nanos() as u64;
    let timeline = Timeline {
        start,
        measure_from,
        measure_until: measure_from + options.window.as_nanos() as u64,
    };
    shared
        .timeline
        .set(timeline)
        .expect("the timeline is set once");
    let sleep_until = |time: u64| {
        thread::sleep(Duration::from_nanos(time.saturating_sub(shared.now())));
    };
    sleep_until(timeline.measure_from);
    if let Some(outage) = options.plan.outage {
        thread::sleep(outage.duration);
    }
    let start = (read_usage(options)?, read_redis_usage(options)?);
    let peak = if options.plan.outage.is_some() {
        let give_up_at = timeline.measure_until + options.patience.as_nanos() as u64;
        watch_return(options, shared, give_up_at)?
    } else {
        sleep_until(timeline.measure_until);
        None
    };
    let end = (read_usage(options)?, read_redis_usage(options)?);
    sleep_until(timeline.measure_until);

    let deadline = Instant::now() + options.patience;
    // Gives the threads the time to notice the end of the window.
    thread::sleep(LEAD);
    let is_complete = || {
        let has_sent_all = shared.finished.load(Ordering::Acquire) == options.threads;
        let expected = shared.expected.load(Ordering::Relaxed);
        has_sent_all && shared.measured_delivered.load(Ordering::Relaxed) >= expected
    };
    while !is_complete() && Instant::now() < deadline {
        thread::sleep(TICK);
    }
    // For duplicates of the last messages.
    thread::sleep(LEAD);
    Ok(start.0.zip(end.0).map(|(before, after)| Measured {
        start: before,
        end: after,
        peak,
        redis: start.1.zip(end.1),
    }))
}

/// Waits until all clients are back, and returns the highest memory of the server until then.
fn watch_return(
    options: &Options,
    shared: &Shared,
    give_up_at: u64,
) -> anyhow::Result<Option<Memory>> {
    let mut peak: Option<Memory> = None;
    loop {
        // All of them have subscribed a second time then.
        let are_all_back =
            shared.subscribed.load(Ordering::Relaxed) >= 2 * options.plan.connections;
        if let Some(usage) = read_usage(options)? {
            peak.get_or_insert_default().raise_to(usage.memory);
        }
        if are_all_back || shared.now() > give_up_at {
            return Ok(peak);
        }
        thread::sleep(TICK);
    }
}

fn wait_for_connections(options: &Options, shared: &Shared) -> anyhow::Result<()> {
    let needed = options.plan.connections;
    let mut last_progress = (0, Instant::now());
    loop {
        let subscribed = shared.subscribed.load(Ordering::Relaxed);
        if subscribed >= needed {
            return Ok(());
        }
        let failed = shared.failed.load(Ordering::Relaxed);
        if failed > 0 {
            bail!("{failed} connections failed, {subscribed} of {needed} have subscribed");
        }
        if subscribed > last_progress.0 {
            last_progress = (subscribed, Instant::now());
        }
        if last_progress.1.elapsed() > OPENING_PATIENCE {
            bail!("only {subscribed} of {needed} connections have subscribed");
        }
        thread::sleep(TICK);
    }
}

fn read_usage(options: &Options) -> anyhow::Result<Option<Usage>> {
    let is_known = !options.cgroups.is_empty();
    is_known
        .then(|| Usage::of_all(&options.cgroups))
        .transpose()
}

fn read_redis_usage(options: &Options) -> anyhow::Result<Option<Usage>> {
    options.redis_cgroup.as_deref().map(Usage::read).transpose()
}

fn collect_garbage(options: &Options) -> anyhow::Result<()> {
    if let Some(path) = &options.garbage_path {
        for _ in 0..GARBAGE_COLLECTIONS {
            for &address in &options.addresses {
                let status = http::get(address, path).context("cannot collect garbage")?;
                if status != 200 {
                    bail!("the request to collect garbage got the status {status}");
                }
            }
            thread::sleep(options.garbage_wait);
        }
    }
    Ok(())
}

fn wait_for_health(options: &Options) -> anyhow::Result<()> {
    let Some(path) = &options.health_path else {
        return Ok(());
    };
    let deadline = Instant::now() + HEALTH_PATIENCE;
    for &address in &options.addresses {
        while !matches!(http::get(address, path), Ok(200)) {
            if Instant::now() > deadline {
                bail!("the server does not become healthy");
            }
            thread::sleep(Duration::from_millis(20));
        }
    }
    Ok(())
}

fn raise_open_files_limit() -> anyhow::Result<()> {
    let limit = getrlimit(Resource::Nofile);
    let wanted = Rlimit {
        // macOS has a limit for each process besides this one, and refuses more than that.
        current: limit.maximum.or(Some(100_000)),
        maximum: limit.maximum,
    };
    setrlimit(Resource::Nofile, wanted).context("cannot raise the limit for open files")
}
