use std::{collections::BTreeMap, sync::Arc};

use axum::{
    Extension, Json,
    extract::State,
    response::{IntoResponse, Response},
};
use jiff::Timestamp;
use serde::Serialize;

use super::{Api, admission::Caller, error::ApiError, id::Names};
use crate::{
    config::{App, Permission},
    dispatch::TargetReport,
    model::{ProviderKind, timestamp},
    reason::Explanation,
    store::AlertRecord,
};

#[derive(Serialize)]
struct TargetList<'a> {
    providers: Vec<TargetView<'a>>,
}

#[derive(Serialize)]
struct TargetView<'a> {
    provider: ProviderKind,
    /// What tells several targets of a provider apart. `None` for the others.
    scope: Option<&'a str>,
    status: &'static str,
    /// The end of a pause.
    until: Option<Timestamp>,
    reason: Option<Explanation<'a>>,
    connections: usize,
    in_flight: usize,
    /// Deliveries that wait for a connection.
    queued: usize,
    limits: Limits,
    alerts: Vec<AlertView<'a>>,
}

/// Those of the configuration. `None` when there is no setting.
#[derive(Serialize)]
struct Limits {
    max_connections: Option<u32>,
    messages_per_minute: Option<u32>,
}

#[derive(Serialize)]
struct AlertView<'a> {
    reason: Explanation<'a>,
    since: Timestamp,
    last_at: Timestamp,
    count: u64,
}

/// What is known of one target.
#[derive(Default)]
struct Facts<'a> {
    report: Option<&'a TargetReport>,
    alerts: Vec<&'a AlertRecord>,
}

/// Each target of the app on this node, and the alerts of all nodes.
pub async fn list(
    State(api): State<Arc<Api>>,
    Extension(caller): Extension<Caller>,
    Names(app): Names<String>,
) -> Result<Response, ApiError> {
    caller.require(&app, Permission::ProvidersRead)?;
    let app = api.app(&app)?;
    let alerts = api.node.ask(api.node.store.alerts(&app.name)).await?;
    let reports = api.node.dispatcher.targets(&app.name);
    Ok(Json(targets(app, &reports, &alerts)).into_response())
}

fn targets<'a>(
    app: &App,
    reports: &'a [TargetReport],
    alerts: &'a [AlertRecord],
) -> TargetList<'a> {
    let mut targets: BTreeMap<(ProviderKind, &str), Facts> = BTreeMap::new();
    for report in reports {
        let facts = targets.entry((report.key.provider, &report.key.scope));
        facts.or_default().report = Some(report);
    }
    for alert in alerts {
        let facts = targets.entry((alert.provider, &alert.scope));
        facts.or_default().alerts.push(alert);
    }
    for provider in ProviderKind::ALL {
        let is_listed = targets.keys().any(|(other, _)| other == provider);
        if is_configured(app, *provider) && !is_listed {
            targets.insert((*provider, ""), Facts::default());
        }
    }
    let providers = targets.iter();
    TargetList {
        providers: providers
            .map(|(key, facts)| view(app, *key, facts))
            .collect(),
    }
}

fn view<'a>(
    app: &App,
    (provider, scope): (ProviderKind, &'a str),
    facts: &Facts<'a>,
) -> TargetView<'a> {
    let pause = facts.report.and_then(|report| report.paused);
    let status = match (facts.report, pause) {
        (_, Some(_)) => "paused",
        (Some(_), None) => "working",
        // This node has sent nothing to it since its start.
        (None, None) => "unused",
    };
    let state = facts
        .report
        .map(|report| report.connections)
        .unwrap_or_default();
    TargetView {
        provider,
        scope: Some(scope).filter(|scope| !scope.is_empty()),
        status,
        until: pause.map(|(until, _)| timestamp(until)),
        reason: pause.map(|(_, reason)| reason.explain()),
        connections: state.connections,
        in_flight: state.in_flight,
        queued: facts.report.map_or(0, |report| report.queued),
        limits: limits(app, provider),
        alerts: facts.alerts.iter().map(|alert| alert_view(alert)).collect(),
    }
}

fn alert_view(alert: &AlertRecord) -> AlertView<'_> {
    AlertView {
        reason: alert.reason.explain(),
        since: timestamp(alert.since),
        last_at: timestamp(alert.last_at),
        count: alert.count,
    }
}

fn is_configured(app: &App, provider: ProviderKind) -> bool {
    match provider {
        ProviderKind::Apns => app.apns.is_some(),
        ProviderKind::Fcm => app.fcm.is_some(),
        ProviderKind::WebPush => app.web_push.is_some(),
        ProviderKind::Hms => app.hms.is_some(),
        ProviderKind::Harmonyos => app.harmonyos.is_some(),
        ProviderKind::UbuntuTouch => app.ubuntu_touch.is_some(),
        ProviderKind::Wns => app.wns.is_some(),
        ProviderKind::Socket => app.direct.is_some(),
    }
}

fn limits(app: &App, provider: ProviderKind) -> Limits {
    let (max_connections, messages_per_minute) = match provider {
        ProviderKind::Apns => (app.apns.as_ref().map(|apns| apns.max_connections), None),
        ProviderKind::Fcm => {
            let fcm = app.fcm.as_ref();
            (
                fcm.map(|fcm| fcm.max_connections),
                fcm.map(|fcm| fcm.messages_per_minute),
            )
        }
        ProviderKind::Hms => (app.hms.as_ref().map(|hms| hms.max_connections), None),
        ProviderKind::Harmonyos => (
            app.harmonyos
                .as_ref()
                .map(|harmonyos| harmonyos.max_connections),
            None,
        ),
        ProviderKind::UbuntuTouch => (app.ubuntu_touch.as_ref().map(|ut| ut.max_connections), None),
        ProviderKind::Wns => (app.wns.as_ref().map(|wns| wns.max_connections), None),
        ProviderKind::WebPush | ProviderKind::Socket => (None, None),
    };
    Limits {
        max_connections: max_connections.map(Into::into),
        messages_per_minute: messages_per_minute.map(Into::into),
    }
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;
    use serde_json::{Value, json};

    use super::*;
    use crate::{
        api::testing::TestApi,
        providers::TargetKey,
        reason::{Reason, StoredReason},
        store::Alert,
        testing::APP,
        transport::ConnectionState,
    };

    const PATH: &str = "/v1/apps/shop/providers";
    const TIME: i64 = 1_798_538_400_012;

    fn report(provider: ProviderKind, scope: &str) -> TargetReport {
        TargetReport {
            key: TargetKey {
                app: APP.into(),
                provider,
                scope: scope.into(),
            },
            connections: ConnectionState {
                connections: 2,
                in_flight: 40,
            },
            queued: 3,
            paused: None,
        }
    }

    fn unused(provider: &str, scope: Option<&str>, limits: Value) -> Value {
        json!({
            "provider": provider,
            "scope": scope,
            "status": "unused",
            "until": null,
            "reason": null,
            "connections": 0,
            "in_flight": 0,
            "queued": 0,
            "limits": limits,
            "alerts": [],
        })
    }

    #[test]
    fn shows_targets_with_their_pauses_and_alerts() {
        let origin = "https://push.example";
        let reports = [
            TargetReport {
                paused: Some((TIME, Reason::CredentialsRefused)),
                ..report(ProviderKind::Apns, "production")
            },
            report(ProviderKind::WebPush, origin),
        ];
        let alert = |scope: &str| AlertRecord {
            provider: ProviderKind::Apns,
            scope: scope.into(),
            reason: Reason::CredentialsRefused.into(),
            since: TIME,
            last_at: TIME,
            count: 9,
        };
        // Another node found the second one.
        let alerts = [alert("production"), alert("sandbox")];
        let app = App::for_tests(APP);
        let list = json!(targets(&app, &reports, &alerts));
        let reason = StoredReason::from(Reason::CredentialsRefused);
        let time = "2026-12-29T10:00:00.012Z";
        let alerts = json!([{
            "reason": reason.explain(),
            "since": time,
            "last_at": time,
            "count": 9,
        }]);
        let apns = json!({ "max_connections": 8, "messages_per_minute": null });
        let mut paused = unused("apns", Some("production"), apns.clone());
        paused["status"] = "paused".into();
        paused["until"] = time.into();
        paused["reason"] = json!(reason.explain());
        paused["alerts"] = alerts.clone();
        let mut sandbox = unused("apns", Some("sandbox"), apns);
        sandbox["alerts"] = alerts;
        let fcm = json!({ "max_connections": 16, "messages_per_minute": 600_000 });
        let web_push = json!({ "max_connections": null, "messages_per_minute": null });
        let mut working = unused("web_push", Some(origin), web_push);
        working["status"] = "working".into();
        for target in [&mut paused, &mut working] {
            target["connections"] = 2.into();
            target["in_flight"] = 40.into();
            target["queued"] = 3.into();
        }
        let expected = [paused, sandbox, unused("fcm", None, fcm), working];
        assert_eq!(list, json!({ "providers": expected }));
    }

    #[tokio::test]
    async fn lists_the_providers_of_one_app() {
        let api = TestApi::new().await;
        let alert = Alert {
            target: report(ProviderKind::Apns, "sandbox").key,
            reason: Reason::CredentialsRefused,
            count: 1,
            at: TIME,
        };
        api.node.store.alert(alert).await.unwrap();
        let answer = api.call("GET", PATH).await;
        assert_eq!(answer.status, StatusCode::OK);
        let providers = answer.body["providers"].as_array().unwrap();
        let names = providers.iter().map(|target| &target["provider"]);
        assert!(names.eq(["apns", "fcm", "web_push"]), "{}", answer.body);
        assert_eq!(providers[0]["alerts"][0]["count"], 1);

        let without_providers = "/v1/apps/bare/providers";
        let answer = api.call("GET", without_providers).await;
        assert_eq!(answer.body, json!({ "providers": [] }));
        api.node.store.close().await;
        assert_eq!(api.call("GET", PATH).await.code(), "unavailable");
    }

    #[tokio::test]
    async fn needs_its_permission_and_an_app_of_the_key() {
        let all = Permission::ALL.iter().copied();
        let others = all.filter(|other| *other != Permission::ProvidersRead);
        let api = TestApi::with_permissions(others).await;
        let answer = api.call("GET", PATH).await;
        assert_eq!(answer.message(), "this needs the permission providers:read");
        let answer = api.call("GET", "/v1/apps/bare/providers").await;
        assert_eq!(answer.code(), "unknown_app");
    }
}
