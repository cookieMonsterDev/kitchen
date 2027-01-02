//! The targets that this node uses.

use std::{
    collections::HashMap,
    sync::{Arc, RwLock, RwLockReadGuard, atomic::Ordering::Relaxed},
};

use tokio::time::Instant;

use super::{Connect, Hub, outbox::TargetWork};
use crate::{
    locks,
    model::{AppName, Lane, ProviderKind},
    providers::{Provider, TargetKey, has_fixed_host, is_known_service},
    reason::Reason,
};

/// The push services with connections at the same time. Devices name them, so there could be any number.
/// Strangers have their own limit, so that they cannot take the places of those that browsers use. Names
/// below the domains of these can be invented too, so the few with a fixed host count for no limit.
const MAX_STRANGERS: usize = 192;
const MAX_KNOWN: usize = 64;

type Open = HashMap<TargetKey, Arc<TargetWork>>;

pub struct Targets {
    connect: Connect,
    hub: Arc<Hub>,
    open: RwLock<Open>,
}

impl Targets {
    pub fn new(connect: Connect, hub: Arc<Hub>) -> Self {
        Self {
            connect,
            hub,
            open: RwLock::default(),
        }
    }

    pub fn find(&self, key: &TargetKey) -> Option<Arc<TargetWork>> {
        self.read().get(key).cloned()
    }

    /// Whether `key` names an operator-configured UnifiedPush server (`known_servers`) for its app.
    pub(super) fn is_known_server(&self, key: &TargetKey) -> bool {
        key.provider == ProviderKind::WebPush
            && self
                .hub
                .rules
                .of(&key.app)
                .unified_push
                .as_ref()
                .is_some_and(|config| config.known_servers.contains(&*key.scope))
    }

    /// The target with this key, which is created when it is new. `None` when there are too many and all
    /// of them are in use.
    pub fn open(&self, key: &TargetKey, provider: &Arc<dyn Provider>) -> Option<Arc<TargetWork>> {
        if let Some(target) = self.find(key) {
            return Some(target);
        }
        let mut connection = provider.connection_to(key);
        if self.is_known_server(key) {
            connection.is_known_server = true;
        }
        let mut open = locks::write(&self.open);
        if let Some(target) = open.get(key) {
            return Some(Arc::clone(target));
        }
        if connection.is_one_of_many() {
            make_room(&mut open, connection.is_stranger())?;
        }
        let target = TargetWork::new(&connection, Arc::clone(provider), Arc::clone(&self.hub));
        let target = Arc::new(target);
        target.set_handle((self.connect)(Arc::clone(&target), connection));
        open.insert(key.clone(), Arc::clone(&target));
        Some(target)
    }

    /// Whether all of these can be open at the same time. A preview asks for it.
    pub fn have_room_for<'a>(&self, keys: impl Iterator<Item = &'a TargetKey> + Clone) -> bool {
        let open = self.read();
        let is_new = |key: &&TargetKey| {
            let is_one_of_many = matches!(key.provider, ProviderKind::WebPush | ProviderKind::Wns)
                && !has_fixed_host(&key.scope)
                && !self.is_known_server(key);
            is_one_of_many && !open.contains_key(*key)
        };
        let new = keys.filter(is_new);
        [true, false].into_iter().all(|is_stranger| {
            let new = new
                .clone()
                .filter(|key| is_known_service(&key.scope) != is_stranger);
            origins(&open, is_stranger).count() + new.count() <= max_origins(is_stranger)
        })
    }

    pub fn all(&self) -> Vec<Arc<TargetWork>> {
        self.read().values().cloned().collect()
    }

    /// Why messages of an app should wait for a moment, when one of its targets has all that it can
    /// have.
    pub fn holds(&self, app: &AppName, lane: Lane) -> Option<Reason> {
        if self.hub.full.load(Relaxed) == 0 {
            return None;
        }
        let now = Instant::now();
        let open = self.read();
        let mut targets = open.values().filter(|target| target.key().app == *app);
        targets.find_map(|target| target.holds(lane, now))
    }

    /// Like [`Self::holds`], scoped to a single provider of `app` so a full provider does not hold
    /// campaign batches of other providers.
    pub fn holds_for_provider(
        &self,
        app: &AppName,
        provider: ProviderKind,
        lane: Lane,
    ) -> Option<Reason> {
        if self.hub.full.load(Relaxed) == 0 {
            return None;
        }
        let now = Instant::now();
        let open = self.read();
        let mut targets = open
            .values()
            .filter(|target| target.key().app == *app && target.key().provider == provider);
        targets.find_map(|target| target.holds(lane, now))
    }

    /// Why the campaign feeder should pause feeding parts of `(app, provider)`. Checks only this
    /// provider's targets so a downed or throttled provider never blocks other providers.
    pub fn holds_campaign(&self, app: &AppName, provider: ProviderKind) -> Option<Reason> {
        let now = Instant::now();
        let open = self.read();
        let mut matching = open
            .values()
            .filter(|target| target.key().app == *app && target.key().provider == provider);
        if provider == ProviderKind::WebPush {
            // One downed stranger push server must not stop an entire Web Push campaign; pause
            // only if every open Web Push target for this app is held.
            let mut reason = None;
            let mut any = false;
            for target in matching {
                any = true;
                let held = target.holds_campaign(now)?;
                reason.get_or_insert(held);
            }
            return any.then_some(reason).flatten();
        }
        matching.find_map(|target| target.holds_campaign(now))
    }

    fn read(&self) -> RwLockReadGuard<'_, Open> {
        locks::read(&self.open)
    }
}

fn max_origins(is_stranger: bool) -> usize {
    if is_stranger {
        MAX_STRANGERS
    } else {
        MAX_KNOWN
    }
}

/// The targets with a limit for their number: strangers, or the others.
fn origins(open: &Open, is_stranger: bool) -> impl Iterator<Item = &Arc<TargetWork>> {
    let targets = open.values();
    targets.filter(move |target| target.is_one_of_many() && target.is_stranger() == is_stranger)
}

/// Closes the one that was not used for the longest time, when there are too many of its kind.
fn make_room(open: &mut Open, is_stranger: bool) -> Option<()> {
    if origins(open, is_stranger).count() < max_origins(is_stranger) {
        return Some(());
    }
    let targets = origins(open, is_stranger);
    let idle = targets.filter_map(|target| Some((target.idle_since()?, target)));
    let (_, target) = idle.min_by_key(|(since, _)| *since)?;
    if !target.close() {
        return None;
    }
    let key = target.key().clone();
    open.remove(&key);
    Some(())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::{
        config::{App, Apps, UnifiedPushConfig},
        dispatch::{Hub, PLACES, budget::Budget},
        providers::{Providers, testing::test_connector},
        rules::{AppRules, Rules},
        store::Lease,
        telemetry::Metrics,
        testing::APP,
        transport::TargetHandle,
        webhooks::EventBuilder,
    };

    fn hub_with_known(known_servers: &[&str]) -> Arc<Hub> {
        let mut app = App::for_tests(APP);
        app.unified_push = Some(UnifiedPushConfig {
            confirm: false,
            known_servers: known_servers.iter().copied().map(Box::from).collect(),
        });
        let rules = Rules::default().with_app(APP, AppRules::from_app(&app));
        let apps: Apps = [(AppName::from(APP), Arc::new(app))].into_iter().collect();
        let providers = Arc::new(Providers::new(
            &apps,
            reqwest::Client::new(),
            test_connector(),
            Metrics::default(),
        ));
        Arc::new(Hub {
            lease: Lease::for_tests(Duration::from_secs(30)),
            providers,
            rules: Arc::new(rules),
            is_stopping: Default::default(),
            places: Budget::new(PLACES),
            inbox: Arc::default(),
            room: tokio::sync::Notify::new(),
            full: Default::default(),
            events: EventBuilder::default(),
            metrics: Metrics::default(),
        })
    }

    #[test]
    fn known_servers_bypass_stranger_limit_and_unknown_servers_stay_capped() {
        let hub = hub_with_known(&["https://ntfy.example.org"]);
        let targets = Targets::new(Box::new(|_, _| TargetHandle::default()), Arc::clone(&hub));
        let provider = hub
            .providers
            .get(&APP.into(), ProviderKind::WebPush)
            .unwrap();

        let known_key = TargetKey {
            app: APP.into(),
            provider: ProviderKind::WebPush,
            scope: "https://ntfy.example.org".into(),
        };
        let known = targets.open(&known_key, provider).unwrap();
        assert!(!known.is_stranger());
        assert!(!known.is_one_of_many());
        assert!(
            known.chunk() > 16,
            "known server must not be capped at 16 places"
        );

        let unknown_key = TargetKey {
            app: APP.into(),
            provider: ProviderKind::WebPush,
            scope: "https://stranger.example".into(),
        };
        let unknown = targets.open(&unknown_key, provider).unwrap();
        assert!(unknown.is_stranger());
        assert!(unknown.is_one_of_many());
        assert_eq!(
            unknown.chunk(),
            16,
            "unknown server stays capped at 16 places"
        );

        // Even when all MAX_STRANGERS stranger slots are occupied, known_servers still have room.
        let strangers: Vec<TargetKey> = (0..MAX_STRANGERS)
            .map(|i| TargetKey {
                app: APP.into(),
                provider: ProviderKind::WebPush,
                scope: format!("https://s{i}.example").into(),
            })
            .collect();
        assert!(!targets.have_room_for(strangers.iter()));
        let fresh_known = TargetKey {
            app: APP.into(),
            provider: ProviderKind::WebPush,
            scope: "https://ntfy.example.org".into(),
        };
        let mut with_known: Vec<TargetKey> = (0..MAX_STRANGERS - 1)
            .map(|i| TargetKey {
                app: APP.into(),
                provider: ProviderKind::WebPush,
                scope: format!("https://s{i}.example").into(),
            })
            .collect();
        with_known.push(fresh_known);
        assert!(targets.have_room_for(with_known.iter()));
    }
}
