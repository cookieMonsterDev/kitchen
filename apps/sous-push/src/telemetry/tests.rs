//! What a local collector gets.

use std::{collections::BTreeMap, time::Duration};

use allocation_counter::measure;
use kitchen_telemetry::testing::Collector;
use opentelemetry::trace::{SpanKind, TraceContextExt};
use tracing::info;

use super::{export::APP, *};
use crate::{
    model::{Lane, ProviderKind, Status},
    providers::TargetKey,
    reason::Reason,
    transport::ConnectionState,
};

fn target(app: &str, provider: ProviderKind, scope: &str) -> TargetKey {
    TargetKey {
        app: app.into(),
        provider,
        scope: scope.into(),
    }
}

fn state(connections: usize, in_flight: usize) -> ConnectionState {
    ConnectionState {
        connections,
        in_flight,
    }
}

/// Records each metric of the way of a message, for the app of this name.
fn record_a_batch(metrics: &Metrics, app: &TargetKey) {
    let time = Duration::from_millis(3);
    metrics.messages_accepted(&app.app, Lane::Urgent, 2);
    metrics.committed(CommitKind::Accept, time, 2);
    metrics.waited(Lane::Urgent, time);
    metrics.connections(app, state(1, 2));
    metrics.provider_answered(ProviderKind::Apns, "accepted", time);
    metrics.connections(app, state(1, 0));
    let apns = Some(ProviderKind::Apns);
    metrics.deliveries_finished(&app.app, apns, Status::Accepted, None, 2);
    metrics.committed(CommitKind::Record, time, 2);
    metrics.memory(Buffer::InFlight, 6000);
    metrics.throttled(app, Reason::SpeedLimit);
}

/// Records each of the others.
fn record_the_rest(metrics: &Metrics, app: &TargetKey) {
    let time = Duration::from_millis(3);
    let (name, fcm) = (&app.app, ProviderKind::Fcm);
    let failed = Status::Failed;
    metrics.deliveries_finished(name, Some(fcm), failed, Some(Reason::DeviceGone), 1);
    metrics.deliveries_finished(name, None, failed, Some(Reason::NoDevice), 3);
    metrics.connection_closed(app, "goaway");
    metrics.paused(app, Some(Reason::CredentialsRefused));
    metrics.devices_removed(name, fcm, Reason::DeviceGone, 1);
    metrics.devices_registered(name, fcm, 4);
    for (queue, age) in [
        (QueueKind::OpenMessages, 1),
        (QueueKind::Waiting, 2),
        (QueueKind::Events, 3),
    ] {
        metrics.queue(queue, Lane::Direct, 5, Duration::from_secs(age));
    }
    metrics.committed(CommitKind::Take, time, 0);
    metrics.committed(CommitKind::Other, time, 1);
    metrics.memory(Buffer::Requests, 1);
    metrics.memory(Buffer::Intake, 2);
    metrics.memory(Buffer::Events, 3);
    metrics.webhook_answered("main", "delivered", 250, time);
    metrics.clock_difference(-0.25);
    metrics.lease_lost();
}

/// Runs `record`, and returns the exported metrics, such as `s histogram` with their series.
async fn exported(record: impl FnOnce(&Metrics)) -> BTreeMap<String, (String, Vec<String>)> {
    let collector = Collector::start().await;
    let telemetry = Telemetry::exported_to(&collector);
    record(&telemetry.metrics());
    telemetry.shutdown().await;
    let metrics = collector.metrics().into_iter();
    let metrics = metrics.map(|(name, metric)| {
        let kind = format!("{} {}", metric.unit, metric.kind);
        (name, (kind, metric.series.into_iter().collect()))
    });
    metrics.collect()
}

#[tokio::test]
async fn exports_each_metric_with_few_attributes() {
    let apns = target("shop", ProviderKind::Apns, "production");
    let metrics = exported(|metrics| {
        record_a_batch(metrics, &apns);
        record_the_rest(metrics, &apns);
    });
    let expected = [
        (
            "sous_push.delivery.finished",
            "{delivery} counter",
            vec![
                "app=shop provider=apns status=accepted 2",
                "app=shop provider=fcm reason=device_gone status=failed 1",
                "app=shop reason=no_device status=failed 3",
            ],
        ),
        (
            "sous_push.delivery.queue.duration",
            "s histogram",
            vec!["lane=urgent 1"],
        ),
        (
            "sous_push.device.registered",
            "{device} counter",
            vec!["app=shop provider=fcm 4"],
        ),
        (
            "sous_push.device.removed",
            "{device} counter",
            vec!["app=shop provider=fcm reason=device_gone 1"],
        ),
        ("sous_push.lease.lost", "{lease} counter", vec!["1"]),
        (
            "sous_push.memory.used",
            "By gauge",
            vec![
                "buffer=events 3",
                "buffer=in_flight 6000",
                "buffer=intake 2",
                "buffer=requests 1",
            ],
        ),
        (
            "sous_push.message.accepted",
            "{message} counter",
            vec!["app=shop lane=urgent 2"],
        ),
        (
            "sous_push.provider.connection.closed",
            "{connection} counter",
            vec!["app=shop provider=apns reason=goaway 1"],
        ),
        (
            "sous_push.provider.connections",
            "{connection} gauge",
            vec!["app=shop provider=apns 1"],
        ),
        (
            "sous_push.provider.in_flight",
            "{request} gauge",
            vec!["app=shop provider=apns 0"],
        ),
        (
            "sous_push.provider.paused",
            "1 gauge",
            vec!["app=shop provider=apns reason=credentials_refused 1"],
        ),
        (
            "sous_push.provider.request.duration",
            "s histogram",
            vec!["outcome=accepted provider=apns 1"],
        ),
        (
            "sous_push.provider.throttled",
            "{time} counter",
            vec!["app=shop provider=apns reason=speed_limit 1"],
        ),
        (
            "sous_push.queue.oldest.age",
            "s gauge",
            vec![
                "lane=direct queue=events 3",
                "lane=direct queue=open 1",
                "lane=direct queue=waiting 2",
            ],
        ),
        (
            "sous_push.queue.size",
            "{item} gauge",
            vec![
                "lane=direct queue=events 5",
                "lane=direct queue=open 5",
                "lane=direct queue=waiting 5",
            ],
        ),
        (
            "sous_push.store.commit.duration",
            "s histogram",
            vec![
                "kind=accept 1",
                "kind=other 1",
                "kind=record 1",
                "kind=take 1",
            ],
        ),
        ("sous_push.clock.difference", "s gauge", vec!["-0.25"]),
        (
            "sous_push.store.commit.rows",
            "{row} histogram",
            vec![
                "kind=accept 1",
                "kind=other 1",
                "kind=record 1",
                "kind=take 1",
            ],
        ),
        (
            "sous_push.webhook.events",
            "{event} counter",
            vec!["outcome=delivered webhook=main 250"],
        ),
        (
            "sous_push.webhook.request.duration",
            "s histogram",
            vec!["outcome=delivered webhook=main 1"],
        ),
    ];
    let expected = expected.map(|(name, kind, series)| {
        let series: Vec<_> = series.into_iter().map(str::to_owned).collect();
        (name.to_owned(), (kind.to_owned(), series))
    });
    assert_eq!(metrics.await, BTreeMap::from(expected));
}

#[tokio::test]
async fn adds_up_the_targets_of_an_app_and_provider() {
    let metrics = exported(|metrics| {
        let [first, second] = ["https://one.example", "https://two.example"]
            .map(|origin| target("shop", ProviderKind::WebPush, origin));
        let other = target("other", ProviderKind::WebPush, "https://one.example");
        metrics.connections(&first, state(2, 10));
        metrics.connections(&second, state(1, 5));
        metrics.connections(&other, state(4, 7));
        metrics.connections(&first, state(1, 3));
        metrics.connections(&other, state(0, 0));

        metrics.paused(&first, Some(Reason::ProviderUnreachable));
        metrics.paused(&second, Some(Reason::ProviderUnreachable));
        metrics.paused(&second, None);
        metrics.paused(&second, None);
        metrics.paused(&other, Some(Reason::ProviderUnreachable));
        metrics.paused(&other, Some(Reason::DomainBlocked));
    });
    let metrics = metrics.await;
    let series = |name: &str| metrics[name].1.clone();
    assert_eq!(
        series("sous_push.provider.connections"),
        [
            "app=other provider=web_push 0",
            "app=shop provider=web_push 2",
        ]
    );
    assert_eq!(
        series("sous_push.provider.in_flight"),
        [
            "app=other provider=web_push 0",
            "app=shop provider=web_push 8",
        ]
    );
    assert_eq!(
        series("sous_push.provider.paused"),
        [
            "app=other provider=web_push reason=domain_blocked 1",
            "app=other provider=web_push reason=provider_unreachable 0",
            "app=shop provider=web_push reason=provider_unreachable 1",
        ]
    );
}

#[tokio::test]
async fn recording_on_the_way_of_a_message_allocates_nothing() {
    let collector = Collector::start().await;
    let telemetry = Telemetry::exported_to(&collector);
    let metrics = telemetry.metrics();
    let apns = target("shop", ProviderKind::Apns, "production");
    let first = measure(|| record_a_batch(&metrics, &apns));
    assert!(first.count_total > 0, "nothing was recorded");
    let others = measure(|| {
        for _ in 0..100 {
            record_a_batch(&metrics, &apns);
        }
    });
    assert_eq!(others.count_total, 0);
    telemetry.shutdown().await;
}

#[tokio::test]
async fn measures_nothing_without_an_export_of_metrics() {
    let collector = Collector::start().await;
    let shared = collector.telemetry_without_metrics(&APP);
    for telemetry in [Telemetry::default(), Telemetry::new(shared)] {
        let metrics = telemetry.metrics();
        let apns = target("shop", ProviderKind::Apns, "production");
        let recorded = measure(|| {
            record_a_batch(&metrics, &apns);
            record_the_rest(&metrics, &apns);
        });
        assert_eq!(recorded.count_total, 0);
        telemetry.shutdown().await;
    }
}

#[tokio::test]
async fn background_work_has_a_trace_of_its_own() {
    let collector = Collector::start().await;
    let telemetry = Telemetry::exported_to(&collector);
    let context = telemetry.metrics().span("webhook", SpanKind::Client);
    assert!(context.span().span_context().is_valid());
    drop(context);
    telemetry.shutdown().await;
    let spans = collector.spans();
    assert!(spans["webhook"][0].parent_span_id.is_empty());

    let shared = collector.telemetry_without_traces(&APP);
    for telemetry in [Telemetry::default(), Telemetry::new(shared)] {
        let context = telemetry.metrics().span("webhook", SpanKind::Client);
        assert!(!context.span().span_context().is_valid());
    }
}

#[tokio::test]
async fn exports_nothing_that_names_a_target() {
    let collector = Collector::start().await;
    let telemetry = Telemetry::exported_to(&collector);
    let _logs = telemetry.export_logs();
    let metrics = telemetry.metrics();
    let web_push = target("shop", ProviderKind::WebPush, "https://push.example");
    record_a_batch(&metrics, &web_push);
    record_the_rest(&metrics, &web_push);
    drop(metrics.span("webhook", SpanKind::Client));
    info!("a line");
    telemetry.shutdown().await;
    collector.assert_nothing_private(&APP, &["push.example"]);
}
