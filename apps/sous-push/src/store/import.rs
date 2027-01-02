//! Import of devices, which changes nothing that is here already. So it needs no record of its own: a
//! file can be imported again after an error, as often as needed.

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    ops::Range,
};

use sqlx::{AnyConnection, Row};

use super::{
    Registration, Store, StoreError,
    devices::{MAX_DEVICES, NewRow},
    engine::Engine,
    row,
    rows::to_json,
    sql::Sql,
    subscriptions::ADD_SUBSCRIPTIONS,
};
use crate::model::{AppName, Hex, Millis, now};

/// How many subscriptions a transaction adds, apart from the last device, which can have more.
const MAX_SUBSCRIPTIONS: usize = 10_000;

/// A device of another service, and the topics of its user.
pub struct NewImport {
    pub registration: Registration,
    pub topics: Vec<Box<str>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImportOutcome {
    Imported,
    /// The device or its address is here already, possibly from a newer registration.
    Known,
    /// The user has as many devices as a user can have.
    TooManyDevices,
}

/// `$1`: `[[app, user_id, device_id, address_hash], ...]`. The answer has the positions of those whose
/// device or address is here.
pub(super) const FIND_KNOWN: Sql = Sql {
    sqlite: "
        SELECT r.key FROM jsonb_each($1) r
        WHERE EXISTS (SELECT 1 FROM devices d WHERE d.address_hash = unhex(r.value->>3))
            OR EXISTS (SELECT 1 FROM devices d WHERE d.app = r.value->>0
                AND d.user_id = r.value->>1 AND d.device_id = r.value->>2)",
    postgres: "
        SELECT r.i - 1 FROM jsonb_array_elements($1::jsonb) WITH ORDINALITY r(v, i)
        WHERE EXISTS (SELECT 1 FROM devices d
                WHERE d.address_hash = ANY(ARRAY[decode(r.v->>3, 'hex')]))
            OR EXISTS (SELECT 1 FROM devices d WHERE d.app = ANY(ARRAY[r.v->>0])
                AND d.user_id = r.v->>1 AND d.device_id = r.v->>2)",
};

/// `$1`: the rows of [`REGISTER`](super::devices::REGISTER), `$2`: now. The answer has the devices that
/// are new.
pub(super) const IMPORT_DEVICES: Sql = Sql {
    sqlite: "
        INSERT INTO devices (app, user_id, device_id, address_hash, platform, provider, address,
            details, language, time_zone, app_version, version_number, attributes, created_at,
            registered_at, changed_at)
        SELECT value->>0, value->>1, value->>2, unhex(value->>3), value->>4, value->>5, value->>6,
            nullif(value->7, 'null'), value->>8, value->>9, value->>10, value->>11,
            nullif(value->12, 'null'), $2, $2, $2
        FROM jsonb_each($1) WHERE true
        ON CONFLICT DO NOTHING
        RETURNING user_id, device_id",
    postgres: "
        INSERT INTO devices (app, user_id, device_id, address_hash, platform, provider, address,
            details, language, time_zone, app_version, version_number, attributes, created_at,
            registered_at, changed_at)
        SELECT v->>0, v->>1, v->>2, decode(v->>3, 'hex'), (v->>4)::smallint, (v->>5)::smallint, v->>6,
            nullif(v->7, 'null'), v->>8, v->>9, v->>10, (v->>11)::bigint, nullif(v->12, 'null'),
            $2::bigint, $2, $2
        FROM jsonb_array_elements($1::jsonb) t(v)
        ON CONFLICT DO NOTHING
        RETURNING user_id, device_id",
};

/// `$1`: `[[app, user_id], ...]`, `$2`: how many devices a user keeps. The answer has the users with
/// more, and how many more.
pub(super) const FIND_FULL_USERS: Sql = Sql {
    sqlite: "
        SELECT d.user_id, count(*) - $2
        FROM jsonb_each($1) r
        CROSS JOIN devices d ON d.app = r.value->>0 AND d.user_id = r.value->>1
        WHERE d.removed_at IS NULL
        GROUP BY d.user_id HAVING count(*) > $2",
    postgres: "
        SELECT d.user_id, count(*) - $2
        FROM jsonb_array_elements($1::jsonb) r(v)
        JOIN devices d ON d.app = ANY(ARRAY[r.v->>0]) AND d.user_id = r.v->>1
        WHERE d.removed_at IS NULL
        GROUP BY d.user_id HAVING count(*) > $2",
};

/// `$1`: `[[app, user_id, device_id], ...]`.
pub(super) const TAKE_BACK: Sql = Sql {
    sqlite: "
        DELETE FROM devices WHERE (app, user_id, device_id) IN (
            SELECT value->>0, value->>1, value->>2 FROM jsonb_each($1))",
    postgres: "
        DELETE FROM devices USING jsonb_array_elements($1::jsonb) r(v)
        WHERE app = ANY(ARRAY[r.v->>0]) AND user_id = r.v->>1 AND device_id = r.v->>2",
};

#[cfg(test)]
pub(super) const PLANS: &[(super::sql::PlanKind, Sql)] = &[
    (super::sql::PlanKind::Reader, FIND_KNOWN),
    (super::sql::PlanKind::Batch, IMPORT_DEVICES),
    (super::sql::PlanKind::Batch, FIND_FULL_USERS),
    (super::sql::PlanKind::Batch, TAKE_BACK),
];

struct Import {
    user: Box<str>,
    device: Box<str>,
    topics: Vec<Box<str>>,
}

/// The devices of one transaction.
struct Batch {
    engine: Engine,
    app: AppName,
    at: Millis,
    imports: Vec<Import>,
    /// For [`IMPORT_DEVICES`].
    rows: String,
}

impl Batch {
    async fn store(&self, connection: &mut AnyConnection) -> sqlx::Result<Vec<ImportOutcome>> {
        let rows = sqlx::query(IMPORT_DEVICES.text(self.engine))
            .bind(&self.rows)
            .bind(self.at)
            .fetch_all(&mut *connection)
            .await?;
        let mut new = HashSet::new();
        for row in &rows {
            new.insert((row::text(row, 0)?, row::text(row, 1)?));
        }
        // The first one of a device is the new one when a batch has it twice.
        let is_new = |import: &Import| new.remove(&(import.user.clone(), import.device.clone()));
        let mut outcomes: Vec<_> = self
            .imports
            .iter()
            .map(is_new)
            .map(|is_new| match is_new {
                true => ImportOutcome::Imported,
                false => ImportOutcome::Known,
            })
            .collect();
        if rows.is_empty() {
            return Ok(outcomes);
        }
        self.take_back_excess(connection, &mut outcomes).await?;

        let imported = self.imported(&outcomes).map(|(_, import)| import);
        // Several devices of a user can have the same topics.
        let subscriptions: BTreeSet<_> = imported
            .flat_map(|import| {
                let topics = import.topics.iter();
                topics.map(|topic| (&*self.app, &**topic, &*import.user, ""))
            })
            .collect();
        if !subscriptions.is_empty() {
            sqlx::query(ADD_SUBSCRIPTIONS.text(self.engine))
                .bind(to_json(&subscriptions))
                .bind(self.at)
                .execute(connection)
                .await?;
        }
        Ok(outcomes)
    }

    fn imported<'a>(
        &'a self,
        outcomes: &'a [ImportOutcome],
    ) -> impl DoubleEndedIterator<Item = (usize, &'a Import)> {
        let imports = self.imports.iter().enumerate();
        imports.filter(|(index, _)| outcomes[*index] == ImportOutcome::Imported)
    }

    /// Deletes the last new devices of users who have too many now. A registration removes the oldest
    /// devices instead, but here nobody knows how old the new ones are.
    async fn take_back_excess(
        &self,
        connection: &mut AnyConnection,
        outcomes: &mut [ImportOutcome],
    ) -> sqlx::Result<()> {
        let imported = self.imported(outcomes);
        let users: BTreeSet<_> = imported
            .map(|(_, import)| (&*self.app, &*import.user))
            .collect();
        let rows = sqlx::query(FIND_FULL_USERS.text(self.engine))
            .bind(to_json(&users))
            .bind(MAX_DEVICES)
            .fetch_all(&mut *connection)
            .await?;
        let mut excess = HashMap::new();
        for row in &rows {
            excess.insert(row::text(row, 0)?, row.try_get::<i64, _>(1)?);
        }
        let too_many: Vec<_> = self
            .imported(outcomes)
            .rev()
            .filter(|(_, import)| match excess.get_mut(&import.user) {
                Some(count) if *count > 0 => {
                    *count -= 1;
                    true
                }
                _ => false,
            })
            .collect();
        if too_many.is_empty() {
            return Ok(());
        }
        let devices = too_many.iter();
        let devices = devices.map(|(_, import)| (&*self.app, &*import.user, &*import.device));
        sqlx::query(TAKE_BACK.text(self.engine))
            .bind(to_json(&devices.collect::<Vec<_>>()))
            .execute(connection)
            .await?;
        let positions: Vec<_> = too_many.into_iter().map(|(index, _)| index).collect();
        for index in positions {
            outcomes[index] = ImportOutcome::TooManyDevices;
        }
        Ok(())
    }
}

/// Where the transactions begin and end, so that none adds too many subscriptions.
fn parts(imports: &[NewImport]) -> Vec<Range<usize>> {
    let mut parts = Vec::new();
    let (mut start, mut subscriptions) = (0, 0);
    for (index, import) in imports.iter().enumerate() {
        subscriptions += import.topics.len();
        if subscriptions >= MAX_SUBSCRIPTIONS || index + 1 == imports.len() {
            parts.push(start..index + 1);
            (start, subscriptions) = (index + 1, 0);
        }
    }
    parts
}

impl Store {
    /// Which of these devices are here already, or their addresses. The answers have their order.
    pub async fn known_devices(
        &self,
        app: &AppName,
        registrations: impl Iterator<Item = &Registration>,
    ) -> Result<Vec<bool>, StoreError> {
        let rows: Vec<_> = registrations
            .map(|registration| {
                let hash = Hex::of(&registration.address.hash(app));
                (&**app, &*registration.user, &*registration.device, hash)
            })
            .collect();
        let query = sqlx::query(self.text(FIND_KNOWN)).bind(to_json(&rows));
        self.read(async |connection| {
            let mut is_known = vec![false; rows.len()];
            for row in &query.fetch_all(connection).await? {
                is_known[row::number::<usize>(row, 0)?] = true;
            }
            Ok(is_known)
        })
        .await
    }

    /// Stores the devices that are new, with the topics of their users. All of them are of this app. The
    /// outcomes have the order of the devices.
    pub async fn import(
        &self,
        app: &AppName,
        mut devices: Vec<NewImport>,
    ) -> Result<Vec<ImportOutcome>, StoreError> {
        let mut outcomes = Vec::with_capacity(devices.len());
        for part in parts(&devices) {
            let part = &mut devices[part];
            let rows: Vec<_> = part
                .iter()
                .map(|NewImport { registration, .. }| {
                    NewRow::new(registration, registration.address.unique_hash(app), None)
                })
                .collect();
            let batch = Batch {
                engine: self.engine,
                app: app.clone(),
                at: now(),
                rows: to_json(&rows),
                imports: part
                    .iter_mut()
                    .map(|import| Import {
                        user: import.registration.user.clone(),
                        device: import.registration.device.clone(),
                        topics: std::mem::take(&mut import.topics),
                    })
                    .collect(),
            };
            let store =
                self.change_devices(batch, |batch, connection| Box::pin(batch.store(connection)));
            let stored = store.await?;
            for (import, outcome) in part.iter().zip(&stored) {
                if *outcome == ImportOutcome::Imported {
                    let provider = import.registration.address.provider();
                    self.metrics.devices_registered(app, provider, 1);
                }
            }
            outcomes.extend(stored);
        }
        Ok(outcomes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        model::Platform,
        store::testing::TestDatabase,
        testing::{APP, fcm},
    };

    fn registration(user: &str, device: &str, token: &str) -> Registration {
        Registration {
            app: APP.into(),
            user: user.into(),
            device: device.into(),
            platform: Platform::Android,
            address: fcm(token),
            language: None,
            time_zone: None,
            app_version: None,
            version_number: None,
            attributes: None,
            encryption: None,
            replaces: None,
            confirm_hash: None,
        }
    }

    /// The device has the ID of an import and the number in its token.
    fn new(user: &str, number: u32, topics: &[&str]) -> NewImport {
        NewImport {
            registration: registration(user, &format!("fcm-{number}"), &format!("token-{number}")),
            topics: topics.iter().map(|topic| Box::from(*topic)).collect(),
        }
    }

    async fn import(store: &Store, devices: Vec<NewImport>) -> Vec<ImportOutcome> {
        store.import(&APP.into(), devices).await.unwrap()
    }

    /// The IDs of the devices that have an address.
    async fn devices(store: &Store, user: &str) -> Vec<Box<str>> {
        let devices = store.devices(&APP.into(), user).await.unwrap();
        let active = devices
            .into_iter()
            .filter(|device| device.removed.is_none());
        active.map(|device| device.id).collect()
    }

    async fn topics(store: &Store, user: &str) -> Vec<(Box<str>, Option<Box<str>>)> {
        let topics = store.user_topics(&APP.into(), user).await.unwrap();
        let topics = topics.into_iter().map(|topic| (topic.topic, topic.device));
        topics.collect()
    }

    #[tokio::test]
    async fn a_repeat_changes_nothing() {
        let store = TestDatabase::new().open().await;
        let rows = || {
            vec![
                new("ann", 1, &["news", "sport"]),
                new("ann", 2, &["news"]),
                new("bob", 3, &[]),
            ]
        };
        assert_eq!(import(&store, rows()).await, [ImportOutcome::Imported; 3]);
        let expected = [("news".into(), None), ("sport".into(), None)];
        assert_eq!(topics(&store, "ann").await, expected);

        store
            .unsubscribe_user(&APP.into(), "news", "ann")
            .await
            .unwrap();
        let before = store.devices(&APP.into(), "ann").await.unwrap();
        assert_eq!(import(&store, rows()).await, [ImportOutcome::Known; 3]);
        let after = store.devices(&APP.into(), "ann").await.unwrap();
        assert_eq!(after.len(), 2);
        for (before, after) in before.iter().zip(&after) {
            assert_eq!(before.registered_at, after.registered_at);
        }
        // What the user changed since then stays too.
        assert_eq!(topics(&store, "ann").await, expected[1..]);
    }

    #[tokio::test]
    async fn never_replaces_a_registration() {
        let store = TestDatabase::new().open().await;
        let own = registration("ann", "phone", "token-1");
        store.register(vec![own]).await.unwrap();
        // The file names the user who had the phone before.
        for user in ["ann", "bob"] {
            let outcomes = import(&store, vec![new(user, 1, &["news"])]).await;
            assert_eq!(outcomes, [ImportOutcome::Known]);
        }
        assert_eq!(devices(&store, "ann").await, ["phone".into()]);
        assert!(store.devices(&APP.into(), "bob").await.unwrap().is_empty());
        assert!(topics(&store, "ann").await.is_empty());

        // An imported device that was removed stays removed.
        import(&store, vec![new("eve", 2, &[])]).await;
        let removed = store.unregister(&APP.into(), "eve", "fcm-2").await;
        assert!(removed.unwrap());
        let outcomes = import(&store, vec![new("eve", 2, &[])]).await;
        assert_eq!(outcomes, [ImportOutcome::Known]);
        assert!(devices(&store, "eve").await.is_empty());
    }

    #[tokio::test]
    async fn the_first_of_two_equal_rows_wins() {
        let store = TestDatabase::new().open().await;
        let rows = vec![
            new("ann", 1, &["a"]),
            new("ann", 1, &["b"]),
            new("bob", 1, &["c"]),
        ];
        assert_eq!(
            import(&store, rows).await,
            [
                ImportOutcome::Imported,
                ImportOutcome::Known,
                ImportOutcome::Known
            ]
        );
        assert_eq!(topics(&store, "ann").await, [("a".into(), None)]);
        assert!(topics(&store, "bob").await.is_empty());
    }

    #[tokio::test]
    async fn a_user_keeps_the_devices_that_are_there() {
        let store = TestDatabase::new().open().await;
        let own = registration("ann", "phone", "own");
        store.register(vec![own]).await.unwrap();
        let mut rows: Vec<_> = (0..101).map(|number| new("ann", number, &[])).collect();
        rows[99].topics = vec!["news".into()];
        rows.push(new("bob", 200, &[]));

        let outcomes = import(&store, rows).await;

        assert_eq!(outcomes[..99], [ImportOutcome::Imported; 99]);
        assert_eq!(outcomes[99..101], [ImportOutcome::TooManyDevices; 2]);
        assert_eq!(outcomes[101], ImportOutcome::Imported);
        let devices = devices(&store, "ann").await;
        assert_eq!(devices.len(), 100);
        assert!(devices.contains(&"phone".into()));
        assert!(topics(&store, "ann").await.is_empty());
    }

    #[tokio::test]
    async fn finds_devices_and_addresses_that_are_known() {
        let store = TestDatabase::new().open().await;
        store
            .register(vec![
                registration("ann", "fcm-1", "newer"),
                registration("ann", "phone", "token-2"),
            ])
            .await
            .unwrap();
        let rows = [new("ann", 1, &[]), new("bob", 2, &[]), new("ann", 3, &[])];
        let registrations = rows.iter().map(|row| &row.registration);
        let known = store.known_devices(&APP.into(), registrations).await;
        assert_eq!(known.unwrap(), [true, true, false]);
    }

    #[test]
    fn a_transaction_adds_a_limited_number_of_subscriptions() {
        let row = |count: usize| {
            let topics = vec!["a"; count];
            new("ann", 1, &topics)
        };
        assert!(parts(&[]).is_empty());
        assert_eq!(parts(&[row(0), row(0)]).len(), 1);
        let half = MAX_SUBSCRIPTIONS / 2;
        let rows = [row(half), row(half), row(MAX_SUBSCRIPTIONS), row(1)];
        assert_eq!(parts(&rows), [0..2, 2..3, 3..4]);
    }
}
