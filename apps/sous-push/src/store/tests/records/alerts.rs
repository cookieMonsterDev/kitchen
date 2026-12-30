use serde_json::json;

use super::{
    super::{blocked, go_on, pause_before},
    *,
};
use crate::{
    model::ProviderKind,
    providers::TargetKey,
    reason::StoredReason,
    store::{Alert, AlertRecord},
    testing::APP,
};

fn alert(scope: &str, count: u32, at: Millis) -> Alert {
    Alert {
        target: TargetKey {
            app: APP.into(),
            provider: ProviderKind::Apns,
            scope: scope.into(),
        },
        reason: Reason::CredentialsRefused,
        count,
        at,
    }
}

#[tokio::test]
async fn an_alert_has_one_event_when_it_begins_and_one_when_it_ends() {
    let mut setup = Setup::new().await;
    let app = APP.into();
    let store = setup.store.clone();
    let other = setup.database.open().await;
    let start = now();
    assert!(store.alert(alert("production", 1, start)).await.unwrap());
    // Every node sees the same problem.
    let more = alert("production", 40, start + 500);
    assert!(!other.alert(more).await.unwrap());
    assert!(store.alert(alert("sandbox", 1, start)).await.unwrap());

    let alerts = store.alerts(&app).await.unwrap();
    let expected = AlertRecord {
        provider: ProviderKind::Apns,
        scope: "production".into(),
        reason: StoredReason::Known(Reason::CredentialsRefused),
        since: start,
        last_at: start + 500,
        count: 41,
    };
    assert_eq!((alerts.len(), &alerts[0]), (2, &expected));
    assert!(store.alerts(&"bare".into()).await.unwrap().is_empty());

    let end = alert("production", 0, start + 900);
    assert!(other.recover(end.clone()).await.unwrap());
    assert!(!store.recover(end).await.unwrap());
    assert_eq!(store.alerts(&app).await.unwrap().len(), 1);

    let events = setup.events().await;
    let kinds: Vec<_> = events.iter().map(|(kind, _)| &**kind).collect();
    assert_eq!(
        kinds,
        ["provider.alert", "provider.alert", "provider.recovered"]
    );
    let (_, recovered) = &events[2];
    assert_eq!(recovered["scope"], json!("production"));
    assert_eq!(recovered["count"], json!(41));
}

/// This node finds the alert, and another node ends it before this one can count the new cases.
#[tokio::test]
async fn an_alert_that_another_node_ends_meanwhile_begins_again() {
    let mut setup = Setup::new().await;
    let (store, other) = (setup.store.clone(), setup.database.open().await);
    if store.engine == Engine::Sqlite {
        return;
    }
    store.alert(alert("production", 1, now())).await.unwrap();
    let change = "UPDATE ON provider_alerts FOR EACH STATEMENT";
    pause_before(&mut setup.connection, change).await;
    let again = store.clone();
    let again = tokio::spawn(async move { again.alert(alert("production", 7, now())).await });
    blocked(&mut setup.connection, 1).await;
    let end = alert("production", 0, now());
    assert!(other.recover(end).await.unwrap());
    go_on(&mut setup.connection).await;

    let is_new = again.await.unwrap().unwrap();
    let alerts = store.alerts(&APP.into()).await.unwrap();
    let counts: Vec<_> = alerts.iter().map(|alert| alert.count).collect();
    assert_eq!((is_new, counts), (true, vec![7]));
}

/// A newer version had one more provider. The chore that ends alerts also deletes old records after that.
#[tokio::test]
async fn an_alert_of_an_unknown_provider_stops_no_other_one() {
    let mut setup = Setup::new().await;
    let store = setup.store.clone();
    let start = now() - 100;
    for scope in ["production", "sandbox"] {
        store.alert(alert(scope, 1, start)).await.unwrap();
    }
    let change = "UPDATE provider_alerts SET provider = 9 WHERE scope = 'sandbox'";
    setup.execute(change).await;
    let listed = store.alerts(&APP.into()).await.unwrap();
    let scopes: Vec<_> = listed.iter().map(|alert| &*alert.scope).collect();
    assert_eq!(scopes, ["production"]);

    assert_eq!(store.end_silent_alerts(now()).await.unwrap(), 2);
    assert_eq!(
        setup.number("SELECT count(*) FROM provider_alerts").await,
        0
    );
    let events = setup.events().await.into_iter();
    let recovered = events.filter(|(kind, _)| kind == "provider.recovered");
    let scopes: Vec<_> = recovered.map(|(_, data)| data["scope"].clone()).collect();
    assert_eq!(scopes, ["production"]);
}

#[tokio::test]
async fn an_alert_without_new_cases_ends() {
    let mut setup = Setup::new().await;
    let now = now();
    let store = setup.store.clone();
    for (scope, at) in [("production", now - 100), ("sandbox", now)] {
        store.alert(alert(scope, 1, at)).await.unwrap();
    }
    assert_eq!(store.end_silent_alerts(now - 50).await.unwrap(), 1);
    assert_eq!(store.end_silent_alerts(now - 50).await.unwrap(), 0);
    let alerts = store.alerts(&APP.into()).await.unwrap();
    assert_eq!(alerts.len(), 1);
    assert_eq!(&*alerts[0].scope, "sandbox");
    let (kind, data) = setup.events().await.pop().unwrap();
    assert_eq!(kind, "provider.recovered");
    assert_eq!(data["scope"], json!("production"));
}
