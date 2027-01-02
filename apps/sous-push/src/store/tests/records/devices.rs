use std::{sync::Arc, time::Duration};

use kitchen_telemetry::testing::Logs;
use serde_json::json;
use tokio::time::timeout;

use super::*;
use crate::{
    message::Address,
    model::{Platform, ProviderKind},
    reason::StoredReason,
    store::{Engine, GoneDevice, GoneOutcome, Registration, tests::refuse},
    testing::{APP, apns, device, fcm, web_push},
};

pub(super) fn registration(user: &str, id: &str, address: Address) -> Registration {
    let device = device(user, id, address);
    Registration {
        app: APP.into(),
        user: device.user,
        device: device.id,
        platform: device.platform,
        address: device.address.unwrap(),
        language: Some("en".into()),
        time_zone: Some("Europe/Berlin".into()),
        app_version: Some("4.10.1".into()),
        version_number: Some(4_010_001),
        attributes: Some(serde_json::from_str(r#"{"plan":"pro","age":30}"#).unwrap()),
        encryption: None,
        replaces: None,
        confirm_hash: None,
    }
}

fn gone(user: &str, id: &str, address: &Address, not_after: Millis) -> GoneDevice {
    GoneDevice {
        app: APP.into(),
        user: user.into(),
        device: id.into(),
        address_hash: address.hash(&APP.into()),
        not_after,
    }
}

impl Setup {
    /// The devices of a user, with the reason of those that are removed.
    async fn devices(&self, user: &str) -> Vec<(String, Option<Reason>)> {
        let devices = self.store.devices(&APP.into(), user).await.unwrap();
        let devices = devices.into_iter().map(|device| {
            let reason = device.removed.map(|(_, reason)| match reason {
                StoredReason::Known(reason) => reason,
                StoredReason::Unknown(code) => panic!("{code}"),
            });
            (device.id.into(), reason)
        });
        devices.collect()
    }

    /// User, device and reason of each event `device.removed`.
    async fn removed(&mut self) -> Vec<(String, String, String)> {
        let events = self.events().await.into_iter();
        let events = events.filter(|(kind, _)| kind == "device.removed");
        let text = |data: &Value, name: &str| data[name].as_str().unwrap().to_owned();
        let mut events: Vec<_> = events
            .map(|(_, data)| {
                (
                    text(&data, "user"),
                    text(&data, "device"),
                    text(&data, "reason"),
                )
            })
            .collect();
        events.sort();
        events
    }
}

fn event(user: &str, device: &str, reason: Reason) -> (String, String, String) {
    (user.into(), device.into(), reason.code().into())
}

#[tokio::test]
async fn a_device_keeps_all_that_it_registers() {
    let mut setup = Setup::new().await;
    let app = APP.into();
    let before = now();
    let odd = r#"a "user"/ü\"#;
    let addresses = [
        apns("80d3"),
        fcm("80d3"),
        web_push("https://push.example/80d3"),
    ];
    let registrations = addresses.iter().enumerate();
    let registrations =
        registrations.map(|(i, address)| registration(odd, &format!("d{i}"), address.clone()));
    let registered = setup.store.register(registrations.collect()).await.unwrap();
    assert!(registered.iter().all(|device| device.is_new));

    let devices = setup.store.devices(&app, odd).await.unwrap();
    let providers: Vec<_> = devices.iter().map(|device| device.provider).collect();
    assert_eq!(
        providers,
        [ProviderKind::Apns, ProviderKind::Fcm, ProviderKind::WebPush]
    );
    let first = &devices[0];
    assert_eq!((&*first.user, &*first.id), (odd, "d0"));
    assert_eq!(first.platform, Platform::Ios);
    assert_eq!(first.language.as_deref(), Some("en"));
    assert_eq!(first.time_zone.as_deref(), Some("Europe/Berlin"));
    assert_eq!(first.app_version.as_deref(), Some("4.10.1"));
    let attributes = first.attributes.as_ref().unwrap().get();
    let attributes: Value = serde_json::from_str(attributes).unwrap();
    assert_eq!(attributes, json!({ "plan": "pro", "age": 30 }));
    assert_eq!(first.registered_at, registered[0].registered_at);
    assert_eq!(first.created_at, first.registered_at);
    assert!((before..=now()).contains(&first.created_at));
    assert_eq!(first.removed, None);
    let number = setup
        .number("SELECT version_number FROM devices WHERE device_id = 'd0'")
        .await;
    assert_eq!(number, 4_010_001);

    let device = setup.store.device(&app, odd, "d1").await.unwrap().unwrap();
    assert_eq!(&*device.id, "d1");
    assert!(setup.store.device(&app, odd, "d3").await.unwrap().is_none());
    let other = setup.store.devices(&"bare".into(), odd).await.unwrap();
    assert!(other.is_empty());

    // The loader gets back exactly the address.
    let not_after = 0;
    let wrong = addresses
        .iter()
        .enumerate()
        .map(|(i, _)| gone(odd, &format!("d{i}"), &apns("other"), not_after));
    let outcomes = setup.store.remove_gone(wrong.collect()).await.unwrap();
    for (outcome, address) in outcomes.iter().zip(&addresses) {
        let GoneOutcome::NewAddress(device) = outcome else {
            panic!("{outcome:?}");
        };
        assert_eq!(device.address.as_ref(), Some(address));
        assert_eq!((&*device.user, device.removed.as_ref()), (odd, None));
    }
}

#[test]
fn the_log_shows_no_address_of_a_registration() {
    let registration = Registration {
        replaces: Some("hunter2".into()),
        ..registration("ann", "phone", apns("hunter2"))
    };
    let text = format!("{registration:?}");
    assert!(!text.contains("hunter2"), "{text}");
}

#[tokio::test]
async fn a_registration_replaces_what_was_known() {
    let mut setup = Setup::new().await;
    let first = registration("ann", "phone", apns("1"));
    let first = setup.store.register(vec![first]).await.unwrap()[0];
    let changed_at = "SELECT changed_at FROM devices";
    assert_eq!(setup.number(changed_at).await, first.registered_at);

    // Only the address is new, which no rule reads.
    let second = registration("ann", "phone", apns("2"));
    let second = setup.store.register(vec![second]).await.unwrap()[0];
    assert!(!second.is_new);
    assert!(second.registered_at > first.registered_at);
    assert_eq!(setup.number(changed_at).await, first.registered_at);

    let third = Registration {
        language: None,
        attributes: None,
        app_version: None,
        version_number: None,
        ..registration("ann", "phone", apns("2"))
    };
    let third = setup.store.register(vec![third]).await.unwrap()[0];
    assert_eq!(setup.number(changed_at).await, third.registered_at);
    let device = setup.store.device(&APP.into(), "ann", "phone").await;
    let device = device.unwrap().unwrap();
    assert_eq!((device.language, device.app_version), (None, None));
    assert!(device.attributes.is_none());
    assert_eq!(device.created_at, first.registered_at);
    assert!(setup.removed().await.is_empty());
}

#[tokio::test]
async fn a_removed_device_can_come_back() {
    let mut setup = Setup::new().await;
    let app = APP.into();
    let register = || vec![registration("ann", "phone", apns("1"))];
    setup.store.register(register()).await.unwrap();
    assert!(setup.store.unregister(&app, "ann", "phone").await.unwrap());
    assert!(!setup.store.unregister(&app, "ann", "phone").await.unwrap());
    assert!(!setup.store.unregister(&app, "bob", "phone").await.unwrap());
    let devices = setup.devices("ann").await;
    assert_eq!(devices, [("phone".to_owned(), Some(Reason::Unregistered))]);
    let addresses = "SELECT count(*) FROM devices WHERE address IS NOT NULL OR address_hash IS NOT NULL \
                     OR details IS NOT NULL";
    assert_eq!(setup.number(addresses).await, 0);

    let again = setup.store.register(register()).await.unwrap()[0];
    assert!(!again.is_new);
    assert_eq!(setup.devices("ann").await, [("phone".to_owned(), None)]);
    let changed_at = setup.number("SELECT changed_at FROM devices").await;
    assert_eq!(changed_at, again.registered_at);
    // The app did all of this itself.
    assert!(setup.removed().await.is_empty());
}

#[tokio::test]
async fn an_address_belongs_to_the_user_who_registered_it_last() {
    let mut setup = Setup::new().await;
    let store = &setup.store;
    for user in ["ann", "bob"] {
        let registration = registration(user, "phone", apns("1"));
        store.register(vec![registration]).await.unwrap();
    }
    // The same text of another app is another address.
    let other = Registration {
        app: "bare".into(),
        ..registration("ann", "phone", apns("1"))
    };
    store.register(vec![other]).await.unwrap();
    assert_eq!(
        setup.devices("ann").await,
        [("phone".to_owned(), Some(Reason::RegisteredElsewhere))]
    );
    assert_eq!(setup.devices("bob").await, [("phone".to_owned(), None)]);
    let expected = [event("ann", "phone", Reason::RegisteredElsewhere)];
    assert_eq!(setup.removed().await, expected);
}

#[tokio::test]
async fn in_one_call_the_last_registration_wins() {
    let mut setup = Setup::new().await;
    let registrations = vec![
        registration("ann", "phone", apns("1")),
        registration("bob", "phone", apns("1")),
        registration("cid", "phone", apns("2")),
        registration("cid", "phone", apns("3")),
    ];
    let registered = setup.store.register(registrations).await.unwrap();
    assert!(registered.iter().all(|device| device.is_new));
    assert_eq!(registered[2], registered[3]);
    assert_eq!(
        setup.devices("ann").await,
        [("phone".to_owned(), Some(Reason::RegisteredElsewhere))]
    );
    assert_eq!(setup.devices("bob").await, [("phone".to_owned(), None)]);
    let of_third = "SELECT count(*) FROM devices WHERE user_id = 'cid' AND address = '3'";
    assert_eq!(setup.number(of_third).await, 1);
    let expected = [event("ann", "phone", Reason::RegisteredElsewhere)];
    assert_eq!(setup.removed().await, expected);
    assert!(setup.store.register(Vec::new()).await.unwrap().is_empty());
}

#[tokio::test]
async fn two_devices_can_swap_their_addresses() {
    let mut setup = Setup::new().await;
    for (first, second) in [("1", "2"), ("2", "1")] {
        let registrations = vec![
            registration("ann", "phone", apns(first)),
            registration("ann", "tablet", apns(second)),
        ];
        setup.store.register(registrations).await.unwrap();
    }
    let of_phone = "SELECT count(*) FROM devices WHERE device_id = 'phone' AND address = '2'";
    assert_eq!(setup.number(of_phone).await, 1);
    let live = "SELECT count(*) FROM devices WHERE removed_at IS NULL";
    assert_eq!(setup.number(live).await, 2);
    assert!(setup.removed().await.is_empty());
}

#[tokio::test]
async fn a_new_address_removes_the_old_one_of_the_same_phone() {
    let mut setup = Setup::new().await;
    let store = &setup.store;
    let first = vec![
        registration("ann", "old", apns("1")),
        registration("bob", "phone", apns("2")),
    ];
    store.register(first).await.unwrap();

    // It moved to Firebase. The app names only the old address.
    let replacing = |user, id, address, old: &str| Registration {
        replaces: Some(old.into()),
        ..registration(user, id, address)
    };
    let next = vec![
        replacing("ann", "new", fcm("9"), "1"),
        // The own old address, one that nobody has, and the same one again are fine.
        replacing("bob", "phone", apns("3"), "2"),
        replacing("cid", "phone", apns("4"), "unknown"),
        replacing("dan", "phone", apns("5"), "5"),
    ];
    store.register(next).await.unwrap();
    assert_eq!(
        setup.devices("ann").await,
        [
            ("new".to_owned(), None),
            ("old".to_owned(), Some(Reason::ReplacedRegistration)),
        ]
    );
    for user in ["bob", "cid", "dan"] {
        assert_eq!(setup.devices(user).await, [("phone".to_owned(), None)]);
    }
    let expected = [event("ann", "old", Reason::ReplacedRegistration)];
    assert_eq!(setup.removed().await, expected);

    // In one call, the old registration of the phone comes first.
    let both = vec![
        registration("eve", "old", apns("6")),
        replacing("eve", "new", apns("7"), "6"),
    ];
    setup.store.register(both).await.unwrap();
    assert_eq!(
        setup.devices("eve").await,
        [
            ("new".to_owned(), None),
            ("old".to_owned(), Some(Reason::ReplacedRegistration)),
        ]
    );
}

/// All nodes register at the same time, so that some meet in the middle of their transactions.
async fn race(setup: &Setup, registrations: impl Fn(usize) -> Vec<Registration>) {
    const NODES: usize = 4;
    const ROUNDS: usize = 10;
    let mut tasks = Vec::new();
    for node in 0..NODES {
        let store = setup.database.open().await;
        let calls: Vec<_> = (0..ROUNDS).map(|_| registrations(node)).collect();
        tasks.push(tokio::spawn(async move {
            for call in calls {
                store.register(call).await.unwrap();
            }
        }));
    }
    for task in tasks {
        task.await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn nodes_that_register_one_address_at_once_leave_it_to_one_user() {
    let mut setup = Setup::new().await;
    race(&setup, |node| {
        vec![registration(&format!("user{node}"), "phone", apns("1"))]
    })
    .await;
    let live = "SELECT count(*) FROM devices WHERE address IS NOT NULL";
    assert_eq!(setup.number(live).await, 1);
    assert_eq!(setup.number("SELECT count(*) FROM devices").await, 4);
    // Each time when the address moved, the user who lost it is told.
    let moves = setup.removed().await.len();
    assert!((3..40).contains(&moves), "{moves}");
}

#[tokio::test(flavor = "multi_thread")]
async fn nodes_that_register_one_device_at_once_leave_it_one_address() {
    let mut setup = Setup::new().await;
    race(&setup, |node| {
        vec![registration("ann", "phone", apns(&node.to_string()))]
    })
    .await;
    assert_eq!(setup.devices("ann").await, [("phone".to_owned(), None)]);
    let created = setup.store.device(&APP.into(), "ann", "phone").await;
    let created = created.unwrap().unwrap();
    assert!(created.registered_at > created.created_at);
    assert!(setup.removed().await.is_empty());
}

/// Each node locks what the others need next.
#[tokio::test(flavor = "multi_thread")]
async fn nodes_that_move_the_same_addresses_in_turn_all_succeed() {
    let mut setup = Setup::new().await;
    race(&setup, |node| {
        let devices = (0..20).map(|i| {
            let place = if node % 2 == 0 { i } else { 19 - i };
            registration(
                &format!("user{node}"),
                &format!("d{place}"),
                apns(&place.to_string()),
            )
        });
        devices.collect()
    })
    .await;
    let live = "SELECT count(DISTINCT address) FROM devices WHERE removed_at IS NULL";
    assert_eq!(setup.number(live).await, 20);
    let live = "SELECT count(*) FROM devices WHERE removed_at IS NULL";
    assert_eq!(setup.number(live).await, 20);
}

#[tokio::test]
async fn a_user_keeps_the_hundred_newest_devices() {
    let mut setup = Setup::new().await;
    let register = async |setup: &Setup, numbers: std::ops::Range<u32>| {
        let registrations = numbers.map(|number| {
            let name = format!("d{number:03}");
            registration("ann", &name, apns(&name))
        });
        setup.store.register(registrations.collect()).await.unwrap();
    };
    register(&setup, 0..100).await;
    let older = "UPDATE devices SET registered_at = registered_at - 1000 WHERE device_id < 'd003'";
    setup.execute(older).await;
    // One that registers again stays, because it is in use.
    register(&setup, 0..1).await;
    assert!(setup.removed().await.is_empty());
    register(&setup, 100..102).await;
    let expected = [
        event("ann", "d001", Reason::TooManyDevices),
        event("ann", "d002", Reason::TooManyDevices),
    ];
    assert_eq!(setup.removed().await, expected);
    let live = "SELECT count(*) FROM devices WHERE removed_at IS NULL";
    assert_eq!(setup.number(live).await, 100);

    // Removed ones cannot fill the table either. Those that the last call removed come on top.
    for start in [200, 300, 400] {
        register(&setup, start..start + 100).await;
    }
    assert_eq!(setup.number(live).await, 100);
    assert_eq!(setup.number("SELECT count(*) FROM devices").await, 300);
}

#[tokio::test]
async fn an_address_that_is_gone_removes_its_device() {
    let mut setup = Setup::new().await;
    let address = apns("1");
    let registered = vec![registration("ann", "phone", address.clone())];
    let registered = setup.store.register(registered).await.unwrap()[0];
    // Two messages can meet the same address.
    let report = gone("ann", "phone", &address, registered.registered_at);
    let outcomes = setup
        .store
        .remove_gone(vec![report.clone(), report.clone()]);
    let outcomes = outcomes.await.unwrap();
    assert!(
        matches!(outcomes[..], [GoneOutcome::Removed, GoneOutcome::Removed]),
        "{outcomes:?}"
    );
    assert_eq!(
        setup.devices("ann").await,
        [("phone".to_owned(), Some(Reason::DeviceGone))]
    );
    let expected = [event("ann", "phone", Reason::DeviceGone)];
    assert_eq!(setup.removed().await, expected);

    let again = setup.store.remove_gone(vec![report]).await.unwrap();
    assert!(matches!(again[..], [GoneOutcome::Removed]), "{again:?}");
    assert_eq!(setup.removed().await, expected);
    assert!(
        setup
            .store
            .remove_gone(Vec::new())
            .await
            .unwrap()
            .is_empty()
    );
}

/// A newer version can have other kinds of addresses. While both run, a delivery to one waits.
#[tokio::test]
async fn an_address_that_cannot_be_read_stops_no_other_report() {
    let mut setup = Setup::new().await;
    let registrations = vec![
        registration("ann", "phone", apns("1")),
        registration("bob", "phone", apns("2")),
    ];
    let stored = setup.store.register(registrations).await.unwrap();
    let update = "UPDATE devices SET details = '{}' WHERE user_id = 'bob'";
    setup.execute(update).await;

    let at = stored[0].registered_at;
    let reports = vec![
        gone("ann", "phone", &apns("1"), at),
        gone("bob", "phone", &apns("3"), at),
    ];
    let outcomes = setup.store.remove_gone(reports).await;
    let Ok([GoneOutcome::Removed, GoneOutcome::NewAddress(bob)]) = outcomes.as_deref() else {
        panic!("{outcomes:?}");
    };
    assert_eq!((&*bob.user, &*bob.id), ("bob", "phone"));
    assert_eq!((&bob.address, &bob.removed), (&None, &None));
    let expected = [event("ann", "phone", Reason::DeviceGone)];
    assert_eq!(setup.removed().await, expected);
}

/// SQLite does not check that a text is UTF-8, and one that is not fails the whole statement.
#[tokio::test]
async fn an_address_that_is_no_text_stops_no_other_report() {
    let mut setup = Setup::new().await;
    if setup.store.engine == Engine::Postgres {
        return;
    }
    let users = ["ann", "bob", "eve"];
    let registrations = users.map(|user| registration(user, "phone", apns(user)));
    let stored = setup.store.register(registrations.into()).await.unwrap();
    let update = "UPDATE devices SET address = CAST(x'ff' AS TEXT) WHERE user_id = 'bob'";
    setup.execute(update).await;
    let at = stored[0].registered_at;
    let address = |user| {
        if user == "bob" {
            apns("other")
        } else {
            apns(user)
        }
    };
    let reports = users.map(|user| gone(user, "phone", &address(user), at));
    let removing = setup.store.remove_gone(reports.into());
    let outcomes = timeout(Duration::from_secs(20), removing).await.unwrap();
    assert!(
        matches!(
            outcomes.as_deref(),
            Ok([
                GoneOutcome::Removed,
                GoneOutcome::NotRemoved,
                GoneOutcome::Removed
            ])
        ),
        "{outcomes:?}"
    );
}

/// The nodes of a new version can have more platforms and providers.
#[tokio::test]
async fn a_device_of_an_unknown_kind_can_be_removed() {
    let mut setup = Setup::new().await;
    let users = ["ann", "bob", "cid", "eve"];
    let registrations = users.map(|user| registration(user, "phone", apns(user)));
    let stored = setup.store.register(registrations.into()).await.unwrap();
    let update = "UPDATE devices SET platform = 99, provider = 99 WHERE user_id <> 'eve'";
    setup.execute(update).await;

    // By the app, by the provider, and by another user who has its address now.
    let store = setup.store.clone();
    let removed = store.unregister(&APP.into(), "ann", "phone").await;
    assert!(matches!(removed, Ok(true)), "{removed:?}");
    let at = stored[0].registered_at;
    let reports = ["bob", "eve"].map(|user| gone(user, "phone", &apns(user), at));
    let outcomes = store.remove_gone(reports.into()).await;
    assert!(
        matches!(
            outcomes.as_deref(),
            Ok([GoneOutcome::Removed, GoneOutcome::Removed])
        ),
        "{outcomes:?}"
    );
    let taken = registration("zoe", "phone", apns("cid"));
    store.register(vec![taken]).await.unwrap();
    let left = "SELECT count(*) FROM devices WHERE address IS NOT NULL";
    assert_eq!(setup.number(left).await, 1);
    let expected = [event("eve", "phone", Reason::DeviceGone)];
    assert_eq!(setup.removed().await, expected);
}

#[tokio::test]
async fn a_list_leaves_out_a_device_that_cannot_be_read() {
    let mut setup = Setup::new().await;
    let registrations = ["pad", "phone"].map(|id| registration("ann", id, apns(id)));
    setup.store.register(registrations.into()).await.unwrap();
    let update = "UPDATE devices SET platform = 99 WHERE device_id = 'pad'";
    setup.execute(update).await;
    let devices = setup.store.devices(&APP.into(), "ann").await.unwrap();
    assert_eq!(devices.len(), 1);
    assert_eq!(&*devices[0].id, "phone");
}

/// The recorder waits for the answer, and everything that the node sends waits for the recorder.
#[tokio::test]
async fn a_device_that_cannot_be_removed_stops_no_other_report() {
    let mut setup = Setup::new().await;
    let users = ["ann", "eve", "zoe"];
    let registrations = users.map(|user| registration(user, "phone", apns(user)));
    setup.store.register(registrations.into()).await.unwrap();
    let store = setup.store.clone();
    let condition = "new.user_id = 'eve'";
    refuse(&store, &mut setup.connection, "devices", condition).await;
    let reports = users.map(|user| gone(user, "phone", &apns(user), now() + 1));
    let (logs, _guards) = Logs::collect();
    let removing = store.remove_gone(reports.into());
    let removing = timeout(Duration::from_secs(20), removing);
    let outcomes = removing.await.unwrap().unwrap();
    assert!(
        matches!(
            outcomes[..],
            [
                GoneOutcome::Removed,
                GoneOutcome::NotRemoved,
                GoneOutcome::Removed
            ]
        ),
        "{outcomes:?}"
    );
    let logs = logs.lines();
    let errors = logs.iter().filter(|line| line.contains("ERROR"));
    assert_eq!(errors.count(), 1, "{logs:?}");
    assert!(logs.iter().all(|line| !line.contains("eve")), "{logs:?}");
}

#[tokio::test]
async fn a_device_that_registered_after_the_report_stays() {
    let mut setup = Setup::new().await;
    let store = &setup.store;
    let (old, new) = (apns("1"), apns("2"));
    let registrations = vec![
        registration("ann", "phone", old.clone()),
        registration("bob", "phone", apns("3")),
        registration("cid", "phone", apns("4")),
    ];
    let first = store.register(registrations).await.unwrap()[0].registered_at;
    // Bob has a new address, and that of Cid belongs to Dan now.
    let registrations = vec![
        registration("bob", "phone", new.clone()),
        registration("dan", "phone", apns("4")),
    ];
    store.register(registrations).await.unwrap();

    let reports = vec![
        gone("ann", "phone", &old, first - 1),
        gone("bob", "phone", &apns("3"), first),
        gone("cid", "phone", &apns("4"), first - 1),
        gone("eve", "phone", &apns("5"), first),
    ];
    let outcomes = store.remove_gone(reports).await.unwrap();
    let [ann, bob, cid, eve] = &outcomes[..] else {
        panic!("{outcomes:?}");
    };
    assert!(matches!(ann, GoneOutcome::RegisteredAgain), "{ann:?}");
    assert!(
        matches!(bob, GoneOutcome::NewAddress(device) if device.address == Some(new)),
        "{bob:?}"
    );
    assert!(matches!(cid, GoneOutcome::Removed), "{cid:?}");
    assert!(matches!(eve, GoneOutcome::Removed), "{eve:?}");
    for user in ["ann", "bob", "dan"] {
        assert_eq!(setup.devices(user).await, [("phone".to_owned(), None)]);
    }
    let expected = [event("cid", "phone", Reason::RegisteredElsewhere)];
    assert_eq!(setup.removed().await, expected);
}

/// A report and a registration of the same address: whichever comes first, the device stays.
#[tokio::test(flavor = "multi_thread")]
async fn a_registration_wins_against_a_report_at_the_same_time() {
    let mut setup = Setup::new().await;
    let address = apns("1");
    let register = || vec![registration("ann", "phone", address.clone())];
    let first = setup.store.register(register()).await.unwrap()[0];
    let other = Arc::new(setup.database.open().await);
    for _ in 0..20 {
        let report = gone("ann", "phone", &address, first.registered_at);
        let (removed, registered) = tokio::join!(
            setup.store.remove_gone(vec![report]),
            other.register(register())
        );
        removed.unwrap();
        registered.unwrap();
        assert_eq!(setup.devices("ann").await, [("phone".to_owned(), None)]);
    }
    assert_eq!(setup.number("SELECT count(*) FROM devices").await, 1);
}
