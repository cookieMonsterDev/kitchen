//! A provider like that of browsers, whose devices name their push service.

use super::*;
use crate::{
    message::{Address, Content, Device},
    model::{Millis, ProviderKind},
    providers::{
        About, Access, Outcome, Prepared, Provider, Scope, TargetKey, Variant,
        testing::FakeProvider,
    },
    reason::Refusal,
    testing::APP,
    transport::{Answer, PushRequest, Target},
};

/// Each origin is a target. 429 is only about the device, and 403 only about the message.
pub struct PushServices {
    fake: FakeProvider,
    panics_in: &'static str,
}

impl PushServices {
    /// `panics_in` is the method that panics, if there is one. Those that get a device only panic for
    /// one at `bad.example`.
    pub fn new(panics_in: &'static str) -> Self {
        Self {
            fake: FakeProvider::new(APP, ProviderKind::WebPush),
            panics_in,
        }
    }

    fn panic_in(&self, method: &str, device: &Device) {
        let address = device.address.as_ref();
        let is_bad = address.is_some_and(|address| address.text().contains("bad.example"));
        assert!(!is_bad || method != self.panics_in, "{method}");
    }
}

impl Provider for PushServices {
    fn kind(&self) -> ProviderKind {
        assert_ne!(self.panics_in, "kind");
        self.fake.kind()
    }

    fn prepare(
        &self,
        content: &Content,
        about: &About<'_>,
        variant: Variant,
    ) -> Result<Prepared, Refusal> {
        assert_ne!(self.panics_in, "prepare");
        self.fake.prepare(content, about, variant)
    }

    fn request(
        &self,
        prepared: &Prepared,
        personal: &crate::providers::Personal<'_>,
        device: &Device,
        access: &Access,
        now: Millis,
    ) -> Result<PushRequest, Refusal> {
        self.panic_in("request", device);
        self.fake.request(prepared, personal, device, access, now)
    }

    fn outcome(
        &self,
        answer: &Answer,
        device: &Device,
        last_accepted: Option<Millis>,
        now: Millis,
    ) -> Outcome {
        self.panic_in("outcome", device);
        match self.fake.outcome(answer, device, last_accepted, now) {
            Outcome::Later {
                wait,
                reason,
                scope: Scope::Target,
                answer,
            } => Outcome::Later {
                wait,
                reason,
                scope: Scope::Device,
                answer,
            },
            Outcome::Refused { reason, answer, .. } => Outcome::Failed {
                reason,
                answer: Some(answer),
                counts_as_invalid: true,
            },
            other => other,
        }
    }

    fn target(&self, device: &Device) -> Result<TargetKey, Refusal> {
        self.panic_in("target", device);
        let Some(Address::WebPush { origin, .. }) = &device.address else {
            panic!("a device of another provider");
        };
        Ok(TargetKey {
            scope: origin.0.clone(),
            ..self.fake.target(device)?
        })
    }

    fn connection_to(&self, key: &TargetKey) -> Target {
        let host = key.scope.trim_start_matches("https://");
        assert!(host != "bad.example" || self.panics_in != "connection_to");
        Target {
            authority: host.parse().unwrap(),
            is_from_device: true,
            ..self.fake.connection_to(key)
        }
    }
}

/// A world where each user has a browser with a push service at this origin.
fn browsers_at(origin: &str, users: usize, streams: usize) -> World {
    let setup = Setup {
        has_alerts: true,
        streams,
        ..Setup::default()
    };
    browsers_in(setup, origin, users)
}

/// One whose push server answers five requests in a second.
fn slow_push_server(users: usize) -> World {
    let setup = Setup {
        streams: 1,
        latency: Duration::from_millis(200),
        ..Setup::default()
    };
    browsers_in(setup, "https://push.example", users)
}

fn browsers_in(setup: Setup, origin: &str, users: usize) -> World {
    let world = World::new(Setup {
        has_push_services: true,
        ..setup
    });
    let browser = |number: usize| {
        let endpoint = format!("{origin}/{number}");
        device(&number.to_string(), "browser", web_push(&endpoint))
    };
    world.register((0..users).map(browser));
    world
}

#[tokio::test(start_paused = true)]
async fn a_push_service_that_refuses_everything_gets_no_more_messages() {
    let world = browsers_at("https://fcm.googleapis.com", 100, 4);
    world.network.always_reply(Some(Reply::Status(403)));
    world.send(to_each(0..15));
    world.finish().await;
    world.network.always_reply(None);
    world.send(to_each(15..16));
    world.finish().await;
    assert_eq!(world.dispatcher.targets(&APP.into())[0].paused, None);

    world.network.always_reply(Some(Reply::Status(403)));
    world.send(to_each(16..100));
    sleep(SECOND * 30).await;
    let refused = world.network.requests().len() - 16;
    assert!((20..=24).contains(&refused), "{refused}");
    let (_, reason) = world.dispatcher.targets(&APP.into())[0].paused.unwrap();
    assert_eq!(reason, Reason::CredentialsRefused);
    assert_eq!(world.records.tables().alerts[0].reason, reason);

    world.network.always_reply(None);
    world.finish().await;
    let ends = count_by_end(&world);
    let refused = (Status::Failed, Some(Reason::CredentialsRefused));
    assert!((35..=39).contains(&ends[&refused]), "{ends:?}");
}

#[tokio::test(start_paused = true)]
async fn what_an_unknown_push_server_refuses_is_no_problem_of_the_app() {
    for (answer, reason) in [(403, Reason::CredentialsRefused), (410, Reason::DeviceGone)] {
        let world = browsers_at("https://push.example", 200, 100);
        world.network.always_reply(Some(Reply::Status(answer)));
        world.send(to_each(0..200));
        world.finish().await;
        let expected = [((Status::Failed, Some(reason)), 200)];
        assert_eq!(count_by_end(&world), expected.into());
        sleep(SECOND * 5).await;
        assert_eq!(alerts::alerts(&world), []);
    }
}

/// Otherwise its requests would take the places of an unknown server all the time. As many failures are too
/// few to pause a service that browsers use.
#[tokio::test(start_paused = true)]
async fn an_unknown_push_server_that_never_answers_is_paused() {
    for (origin, is_paused) in [
        ("https://push.example", true),
        ("https://fcm.googleapis.com", false),
    ] {
        let setup = Setup {
            latency: SECOND * 30,
            ..Setup::default()
        };
        let world = browsers_in(setup, origin, 16);
        world.network.always_reply(Some(Reply::NoAnswer));
        world.send(to_each(0..16));
        sleep(SECOND * 31).await;
        let paused = world.dispatcher.targets(&APP.into())[0].paused;
        let reason = paused.map(|(_, reason)| reason);
        assert_eq!(reason, is_paused.then_some(Reason::NoAnswer), "{origin}");
    }
}

/// Most wait in the table, because a server that nobody knows may not fill the memory.
#[tokio::test(start_paused = true)]
async fn a_small_push_server_that_answers_fast_gets_many_messages_soon() {
    let world = browsers_at("https://push.example", 1_000, 100);
    let start = Instant::now();
    world.send([to_all(0..1_000)]);
    world.finish().await;
    assert_eq!(count_by_end(&world), all_accepted(1_000));
    assert!(start.elapsed() < SECOND * 30, "{:?}", start.elapsed());
}

/// Each wait is a write, so those in the table must not come back every few seconds.
#[tokio::test(start_paused = true)]
async fn messages_for_a_slow_push_server_wait_as_long_as_it_needs() {
    let setup = Setup {
        latency: SECOND * 12,
        ..Setup::default()
    };
    let world = browsers_in(setup, "https://push.example", 1_000);
    world.send([to_all(0..1_000)]);
    sleep(SECOND * 300).await;
    let sent = world.network.requests().len();
    assert!(sent > 350, "{sent}");
    let tables = world.records.tables();
    let waits = tables.waiting.values().map(|row| row.story.entries().len());
    let waits = waits.max().unwrap();
    assert!(waits <= 6, "{waits}");
}

/// Those that wait in the table come back after five minutes at the latest. When the waits of all of them
/// add up, the server has nothing to do until then.
#[tokio::test(start_paused = true)]
async fn a_push_server_that_needs_long_for_a_campaign_always_has_something_to_do() {
    let world = slow_push_server(3_500);
    for first in (0..3_500).step_by(500) {
        world.send([Message {
            lane: Lane::Campaign,
            ..to_all(first..first + 500)
        }]);
    }
    sleep(SECOND * 600).await;
    let sent = world.network.requests().len();
    assert!(sent > 2_850, "{sent} instead of 3000");
}

#[tokio::test(start_paused = true)]
async fn a_message_does_not_wait_for_a_campaign_to_the_same_push_server() {
    let world = slow_push_server(1_100);
    world.send([Message {
        lane: Lane::Campaign,
        ..to_all(0..1_000)
    }]);
    sleep(SECOND * 10).await;
    let start = Instant::now();
    let sent = world.send([to_all(1_000..1_100)]);
    let is_over = |tables: &Tables| tables.finished.contains_key(&sent[0].id);
    while !is_over(&world.records.tables()) {
        sleep(SECOND).await;
    }
    let took = start.elapsed();
    assert!(took < SECOND * 60, "{took:?}");
}

/// Most browsers need those with a fixed host, whatever other devices name. Below the domain of a large
/// service, any name can be invented.
#[tokio::test(start_paused = true)]
async fn invented_push_services_leave_room_for_those_of_browsers() {
    for domain in ["example", "notify.windows.com"] {
        let world = World::new(Setup {
            has_push_services: true,
            latency: SECOND * 29,
            ..Setup::default()
        });
        let invented = (0..256).map(|number| {
            let endpoint = format!("https://push-{number}.{domain}/x");
            device(&number.to_string(), "browser", web_push(&endpoint))
        });
        let known = web_push("https://fcm.googleapis.com/fcm/send/x");
        world.register(invented.chain([device("ann", "browser", known)]));
        world.send([to_all(0..256)]);
        sleep(SECOND).await;
        let sent = world.send([message([user("ann")])]);
        world.finish().await;
        let ann = world.ended(sent[0].id, "ann", "browser");
        assert_eq!(waits(&ann), [], "{domain}");
    }
}
