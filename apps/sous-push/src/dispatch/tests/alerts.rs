//! The problems of providers that a person has to solve.

use kitchen_telemetry::testing::Logs;

use super::*;

/// One whose provider refused the credentials ten seconds ago.
async fn refused_world(prepare: impl FnOnce(&World)) -> World {
    let world = World::new(Setup {
        has_alerts: true,
        ..Setup::default()
    });
    prepare(&world);
    world.register(phones(0..2));
    world.network.always_reply(Some(Reply::Status(403)));
    world.send(to_each(0..2));
    sleep(SECOND * 10).await;
    world
}

pub fn alerts(world: &World) -> Vec<Reason> {
    let tables = world.records.tables();
    tables.alerts.iter().map(|alert| alert.reason).collect()
}

#[tokio::test(start_paused = true)]
async fn an_alert_begins_with_a_problem_and_ends_with_an_accepted_message() {
    let world = refused_world(|_| {}).await;
    assert_eq!(alerts(&world), [Reason::CredentialsRefused]);
    world.network.always_reply(None);
    world.finish().await;
    sleep(SECOND * 5).await;
    assert!(alerts(&world).is_empty());
}

#[tokio::test(start_paused = true)]
async fn an_alert_waits_for_the_database() {
    let fail = |world: &World| world.records.fail("alert", 3, Failure::NotStored);
    let world = refused_world(fail).await;
    assert_eq!(alerts(&world), [Reason::CredentialsRefused]);
    assert_eq!(world.records.calls("alert"), 4);
}

#[tokio::test(start_paused = true)]
async fn an_alert_that_can_never_be_stored_does_not_stop_the_others() {
    for trap in [Trap::Panics, Trap::IsRefused] {
        let (logs, _guards) = Logs::collect();
        let world = refused_world(|world| {
            world.records.trap("alert", trap);
            world.register([device("ann", "phone", fcm("a"))]);
            world.send([message([user("ann")])]);
        });
        let world = world.await;
        let targets: Vec<_> = {
            let tables = world.records.tables();
            let alerts = tables.alerts.iter();
            alerts.map(|alert| alert.target.provider).collect()
        };
        assert_eq!(targets, [ProviderKind::Fcm], "{trap:?}");
        let lines = logs.lines();
        let is_mistake = |line: &&String| line.contains("made a mistake with an alert");
        let mistakes: Vec<_> = lines.iter().filter(is_mistake).collect();
        assert_eq!(mistakes.len(), 1, "{lines:#?}");
        assert!(mistakes[0].contains("apns"), "{}", mistakes[0]);
        world.check();
    }
}
