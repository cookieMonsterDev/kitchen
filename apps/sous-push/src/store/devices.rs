use std::{
    collections::{BTreeSet, HashMap, HashSet},
    fmt::{self, Debug, Formatter},
    sync::Arc,
};

use futures_util::future::BoxFuture;
use serde::Serialize;
use serde_json::value::RawValue;
use sqlx::{AnyConnection, Row, any::AnyRow, error::DatabaseError};
use tracing::error;

use super::{
    Queue, Store, StoreError, engine::Engine, events::insert_events, row, rows::to_json, sql::Sql,
};
use crate::{
    message::{Address, Device, Keys, address_hash},
    model::{AppName, Digest, Hex, Millis, Platform, ProviderKind, now},
    reason::{Reason, StoredReason},
    webhooks::{EventBuilder, RemovedEvent, batches},
};

/// How many devices a user keeps. As many removed ones stay to explain what happened to them.
pub(super) const MAX_DEVICES: i64 = 100;

/// How often a write starts again after it met one of another node.
const MAX_ATTEMPTS: u32 = 5;

/// The current facts of a device, which replace all that were known.
pub struct Registration {
    pub app: AppName,
    pub user: Box<str>,
    pub device: Box<str>,
    pub platform: Platform,
    pub address: Address,
    pub language: Option<Box<str>>,
    pub time_zone: Option<Box<str>>,
    pub app_version: Option<Box<str>>,
    /// `app_version` as a number that sorts like it.
    pub version_number: Option<i64>,
    pub attributes: Option<Box<RawValue>>,
    /// Optional end-to-end encryption keys registered for this device.
    pub encryption: Option<Box<Keys>>,
    /// The old address of the same phone, which another device may still have. Its provider is not
    /// known.
    pub replaces: Option<Box<str>>,
    /// SHA-256 hash of a pending UnifiedPush endpoint confirmation code, when `confirm = true`.
    pub confirm_hash: Option<[u8; 32]>,
}

/// Without the old address and what the app tells about the user.
impl Debug for Registration {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Registration")
            .field("app", &self.app)
            .field("platform", &self.platform)
            .field("address", &self.address)
            .finish_non_exhaustive()
    }
}

impl Registration {
    fn key(&self) -> DeviceKey {
        (self.app.clone(), self.user.clone(), self.device.clone())
    }

    /// The hashes that the address in `replaces` can have.
    fn replaced_hashes(&self) -> impl Iterator<Item = Digest> {
        let old = self.replaces.iter();
        old.flat_map(|address| {
            let providers = ProviderKind::ALL.iter();
            providers.map(|provider| address_hash(&self.app, *provider, address))
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Registered {
    /// Whether the user had no device with this ID, not even a removed one.
    pub is_new: bool,
    pub registered_at: Millis,
    /// Whether the stored row still requires UnifiedPush endpoint confirmation.
    pub needs_confirm: bool,
}

/// A device as the API shows it, without its address.
#[derive(Debug)]
pub struct DeviceRecord {
    pub user: Box<str>,
    pub id: Box<str>,
    pub platform: Platform,
    pub provider: ProviderKind,
    pub language: Option<Box<str>>,
    pub time_zone: Option<Box<str>>,
    pub app_version: Option<Box<str>>,
    pub attributes: Option<Box<RawValue>>,
    pub created_at: Millis,
    pub registered_at: Millis,
    pub removed: Option<(Millis, StoredReason)>,
}

/// An address that a provider reported as gone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GoneDevice {
    pub app: AppName,
    pub user: Box<str>,
    pub device: Box<str>,
    pub address_hash: Digest,
    /// A registration after this time is newer than the report: the time of Apple, or the start of the
    /// try.
    pub not_after: Millis,
}

/// How a delivery to a gone address goes on.
#[derive(Clone, Debug)]
pub enum GoneOutcome {
    /// It ends as `device_gone`. The event `device.removed` is stored.
    Removed,
    /// The device registered the same address again, so it ends as `device_registered_again`.
    RegisteredAgain,
    /// The device stays, because its removal can never succeed. That is a mistake of sous-push.
    NotRemoved,
    /// The device has another address now, to which the message goes once more. It has none when this
    /// version cannot read it.
    NewAddress(Box<Device>),
}

/// Removes devices. `$1`: now, `$2`: the reason. The answer has what a [`Removed`] needs.
macro_rules! remove_devices {
    ($which:literal) => {
        concat!(
            "
        UPDATE devices SET address = NULL, address_hash = NULL, details = NULL,
            confirm_hash = NULL, removed_at = $1, removed_reason = $2
        ",
            $which,
            "
        RETURNING app, user_id, device_id, platform, provider"
        )
    };
}

/// `$3`: `[[app, user_id, device_id, address_hash], ...]`. Takes the addresses away from other
/// devices.
pub(super) const FORGET_ADDRESSES: Sql = Sql {
    sqlite: remove_devices!(
        "FROM jsonb_each($3) r
        WHERE devices.address_hash = unhex(r.value->>3) AND NOT (devices.app = r.value->>0
            AND devices.user_id = r.value->>1 AND devices.device_id = r.value->>2)"
    ),
    postgres: remove_devices!(
        "FROM jsonb_array_elements($3::jsonb) r(v)
        WHERE devices.address_hash = ANY(ARRAY[decode(r.v->>3, 'hex')])
            AND NOT (devices.app = r.v->>0 AND devices.user_id = r.v->>1
                AND devices.device_id = r.v->>2)"
    ),
};

/// `$1`: `[[app, user_id, device_id, address_hash, platform, provider, address, details, language,
/// time_zone, app_version, version_number, attributes, removed_reason, confirm_hash], ...]`, `$2`: now.
///
/// `changed_at` is `registered_at` when something changed that a rule, a segment or a campaign reads. A
/// device that existed is never registered at the time of its creation, so that the answer tells it from
/// a new one.
pub(super) const REGISTER: Sql = Sql {
    sqlite: "
        INSERT INTO devices (app, user_id, device_id, address_hash, platform, provider, address,
            details, language, time_zone, app_version, version_number, attributes, created_at,
            registered_at, changed_at, removed_at, removed_reason, confirm_hash)
        SELECT value->>0, value->>1, value->>2, unhex(value->>3), value->>4, value->>5, value->>6,
            nullif(value->7, 'null'), value->>8, value->>9, value->>10, value->>11,
            nullif(value->12, 'null'), $2, $2, $2, CASE WHEN value->>13 IS NOT NULL THEN $2 END,
            value->>13, unhex(value->>14)
        FROM jsonb_each($1) WHERE true
        ON CONFLICT (app, user_id, device_id) DO UPDATE SET address_hash = excluded.address_hash,
            platform = excluded.platform, provider = excluded.provider, address = excluded.address,
            details = excluded.details, language = excluded.language, time_zone = excluded.time_zone,
            app_version = excluded.app_version, version_number = excluded.version_number,
            attributes = excluded.attributes, removed_at = excluded.removed_at,
            removed_reason = excluded.removed_reason,
            confirm_hash = CASE
                WHEN excluded.confirm_hash IS NULL THEN NULL
                WHEN devices.removed_at IS NULL AND devices.confirm_hash IS NULL
                    AND devices.address_hash IS NOT NULL
                    AND devices.address_hash = excluded.address_hash THEN NULL
                ELSE excluded.confirm_hash
            END,
            registered_at = max(excluded.registered_at, devices.created_at + 1),
            changed_at = CASE WHEN devices.removed_at IS NULL
                AND (devices.platform, devices.provider, devices.language, devices.time_zone,
                    devices.app_version, devices.attributes) IS NOT DISTINCT FROM (excluded.platform,
                    excluded.provider, excluded.language, excluded.time_zone, excluded.app_version,
                    excluded.attributes)
                AND (devices.confirm_hash IS NULL) = (excluded.confirm_hash IS NULL
                    OR (devices.confirm_hash IS NULL AND devices.address_hash IS NOT NULL
                        AND devices.address_hash = excluded.address_hash))
                THEN devices.changed_at ELSE max(excluded.registered_at, devices.created_at + 1) END
        RETURNING app, user_id, device_id, created_at, registered_at, changed_at,
            CASE WHEN confirm_hash IS NOT NULL THEN 1 ELSE 0 END",
    postgres: "
        INSERT INTO devices (app, user_id, device_id, address_hash, platform, provider, address,
            details, language, time_zone, app_version, version_number, attributes, created_at,
            registered_at, changed_at, removed_at, removed_reason, confirm_hash)
        SELECT v->>0, v->>1, v->>2, decode(v->>3, 'hex'), (v->>4)::smallint, (v->>5)::smallint, v->>6,
            nullif(v->7, 'null'), v->>8, v->>9, v->>10, (v->>11)::bigint, nullif(v->12, 'null'),
            $2::bigint, $2, $2, CASE WHEN v->>13 IS NOT NULL THEN $2 END, v->>13,
            decode(v->>14, 'hex')
        FROM jsonb_array_elements($1::jsonb) t(v)
        ON CONFLICT (app, user_id, device_id) DO UPDATE SET address_hash = excluded.address_hash,
            platform = excluded.platform, provider = excluded.provider, address = excluded.address,
            details = excluded.details, language = excluded.language, time_zone = excluded.time_zone,
            app_version = excluded.app_version, version_number = excluded.version_number,
            attributes = excluded.attributes, removed_at = excluded.removed_at,
            removed_reason = excluded.removed_reason,
            confirm_hash = CASE
                WHEN excluded.confirm_hash IS NULL THEN NULL
                WHEN devices.removed_at IS NULL AND devices.confirm_hash IS NULL
                    AND devices.address_hash IS NOT NULL
                    AND devices.address_hash = excluded.address_hash THEN NULL
                ELSE excluded.confirm_hash
            END,
            registered_at = greatest(excluded.registered_at, devices.created_at + 1),
            changed_at = CASE WHEN devices.removed_at IS NULL
                AND (devices.platform, devices.provider, devices.language, devices.time_zone,
                    devices.app_version, devices.attributes) IS NOT DISTINCT FROM (excluded.platform,
                    excluded.provider, excluded.language, excluded.time_zone, excluded.app_version,
                    excluded.attributes)
                AND (devices.confirm_hash IS NULL) = (excluded.confirm_hash IS NULL
                    OR (devices.confirm_hash IS NULL AND devices.address_hash IS NOT NULL
                        AND devices.address_hash = excluded.address_hash))
                THEN devices.changed_at
                ELSE greatest(excluded.registered_at, devices.created_at + 1) END
        RETURNING app, user_id, device_id, created_at, registered_at, changed_at,
            CASE WHEN confirm_hash IS NOT NULL THEN 1 ELSE 0 END",
};

/// `$1`: `[[app, user_id], ...]`, `$2`: how many devices a user keeps, and how many removed ones. The
/// answer has the oldest ones above that, with 1 for those that are removed.
pub(super) const FIND_EXCESS: Sql = Sql {
    sqlite: "
        SELECT app, user_id, device_id, is_removed
        FROM (SELECT d.app, d.user_id, d.device_id, d.removed_at IS NOT NULL AS is_removed,
                row_number() OVER (PARTITION BY d.app, d.user_id, d.removed_at IS NULL
                    ORDER BY coalesce(d.removed_at, d.registered_at) DESC, d.device_id) AS place
            FROM jsonb_each($1) r
            CROSS JOIN devices d ON d.app = r.value->>0 AND d.user_id = r.value->>1) x
        WHERE place > $2",
    postgres: "
        SELECT app, user_id, device_id, is_removed::int
        FROM (SELECT d.app, d.user_id, d.device_id, d.removed_at IS NOT NULL AS is_removed,
                row_number() OVER (PARTITION BY r.v, d.removed_at IS NULL
                    ORDER BY coalesce(d.removed_at, d.registered_at) DESC, d.device_id) AS place
            FROM jsonb_array_elements($1::jsonb) r(v)
            JOIN devices d ON d.app = ANY(ARRAY[r.v->>0]) AND d.user_id = r.v->>1) x
        WHERE place > $2",
};

/// `$3` to `$5`: the device.
pub(super) const REMOVE_ONE: Sql = Sql::same(remove_devices!(
    "WHERE app = $3 AND user_id = $4 AND device_id = $5 AND removed_at IS NULL"
));

/// `$3`: `[[address_hash, not_after], ...]`
pub(super) const REMOVE: Sql = Sql {
    sqlite: remove_devices!(
        "FROM jsonb_each($3) r
        WHERE devices.address_hash = unhex(r.value->>0) AND devices.registered_at <= r.value->>1"
    ),
    postgres: remove_devices!(
        "FROM jsonb_array_elements($3::jsonb) r(v)
        WHERE devices.address_hash = ANY(ARRAY[decode(r.v->>0, 'hex')])
            AND devices.registered_at <= (r.v->>1)::bigint"
    ),
};

/// `$1`: `[[app, user_id, device_id], ...]`. The answer has the position in `$1` and the columns of
/// [`Device`] of those that have an address.
pub(super) const FIND_ADDRESSES: Sql = Sql {
    sqlite: "
        SELECT r.key, d.user_id, d.device_id, d.platform, d.provider, d.address, d.details
        FROM jsonb_each($1) r
        CROSS JOIN devices d ON d.app = r.value->>0 AND d.user_id = r.value->>1
            AND d.device_id = r.value->>2
        WHERE d.address IS NOT NULL",
    postgres: "
        SELECT r.i - 1, d.user_id, d.device_id, d.platform, d.provider, d.address, d.details::text
        FROM jsonb_array_elements($1::jsonb) WITH ORDINALITY r(v, i)
        JOIN devices d ON d.app = ANY(ARRAY[r.v->>0]) AND d.user_id = r.v->>1 AND d.device_id = r.v->>2
        WHERE d.address IS NOT NULL",
};

macro_rules! device_records {
    ($condition:literal) => {
        Sql::same(concat!(
            "
        SELECT user_id, device_id, platform, provider, language, time_zone, app_version,
            CAST(attributes AS TEXT), created_at, registered_at, removed_at, removed_reason
        FROM devices WHERE app = $1 AND user_id = $2",
            $condition
        ))
    };
}

pub(super) const DEVICES: Sql = device_records!(" ORDER BY device_id");
pub(super) const DEVICE: Sql = device_records!(" AND device_id = $3");

#[cfg(test)]
pub(super) const PLANS: &[(super::sql::PlanKind, Sql)] = &[
    (super::sql::PlanKind::Batch, FORGET_ADDRESSES),
    (super::sql::PlanKind::Batch, REGISTER),
    (super::sql::PlanKind::Batch, FIND_EXCESS),
    (super::sql::PlanKind::Batch, REMOVE_ONE),
    (super::sql::PlanKind::Batch, REMOVE),
    (super::sql::PlanKind::Batch, FIND_ADDRESSES),
    (super::sql::PlanKind::Reader, DEVICES),
    (super::sql::PlanKind::Reader, DEVICE),
];

/// App, user and device.
type DeviceKey = (AppName, Box<str>, Box<str>);

/// A device that lost its address.
#[derive(Clone, Debug)]
struct Removed {
    key: DeviceKey,
    platform: Platform,
    provider: ProviderKind,
    reason: Reason,
}

impl Removed {
    /// `None` for a device of another version, whose platform or provider this one does not know. It is
    /// removed too, but no event can tell it.
    fn read(row: &AnyRow, reason: Reason) -> sqlx::Result<Option<Self>> {
        let key = read_key(row)?;
        let kind = row::number(row, 3).and_then(|platform| Ok((platform, row::number(row, 4)?)));
        Ok(match kind {
            Ok((platform, provider)) => Some(Self {
                key,
                platform,
                provider,
                reason,
            }),
            Err(error) => {
                error!(app = %key.0, %error, "a device was removed without an event");
                None
            }
        })
    }
}

fn read_key(row: &AnyRow) -> sqlx::Result<DeviceKey> {
    let app: &str = row.try_get(0)?;
    Ok((app.into(), row::text(row, 1)?, row::text(row, 2)?))
}

/// Stores the event `device.removed` of each device.
async fn tell_removed(
    connection: &mut AnyConnection,
    engine: Engine,
    events: &EventBuilder,
    removed: &[Removed],
    at: Millis,
) -> sqlx::Result<()> {
    let events = removed.iter().filter_map(|removed| {
        let (app, user, device) = &removed.key;
        events.device_removed(&RemovedEvent {
            app,
            user,
            device,
            platform: removed.platform,
            reason: removed.reason,
            at,
        })
    });
    insert_events(connection, engine, &batches(events.collect(), at), None, at).await
}

/// A row of [`FORGET_ADDRESSES`].
type Claim<'a> = (&'a str, &'a str, &'a str, Hex);

/// An element of [`REGISTER`] and of the import.
#[derive(Serialize)]
pub(super) struct NewRow<'a>(
    &'a str,
    &'a str,
    &'a str,
    Option<Hex>,
    i64,
    i64,
    Option<&'a str>,
    Option<Box<RawValue>>,
    Option<&'a str>,
    Option<&'a str>,
    Option<&'a str>,
    Option<i64>,
    Option<&'a RawValue>,
    Option<&'static str>,
    Option<String>,
);

impl<'a> NewRow<'a> {
    /// `lost` is why the address belongs to a later registration of the same call already.
    pub(super) fn new(
        registration: &'a Registration,
        hash: Option<Digest>,
        lost: Option<Reason>,
    ) -> Self {
        let address = lost.is_none().then_some(&registration.address);
        let details = address.map(|address| {
            let text = address.details_with_encryption(registration.encryption.as_deref());
            RawValue::from_string(text).expect("the details of an address are JSON")
        });
        let confirm_hash = address.and(registration.confirm_hash).map(hex::encode);
        Self(
            &registration.app,
            &registration.user,
            &registration.device,
            address.and(hash).map(|hash| Hex::of(&hash)),
            registration.platform.number(),
            registration.address.provider().number(),
            address.map(Address::text),
            details,
            registration.language.as_deref(),
            registration.time_zone.as_deref(),
            registration.app_version.as_deref(),
            registration.version_number,
            registration.attributes.as_deref(),
            lost.map(Reason::code),
            confirm_hash,
        )
    }
}

/// The registrations of one call, ready for their statements.
struct Batch {
    engine: Engine,
    events: EventBuilder,
    at: Millis,
    /// The device of each registration.
    devices: Vec<DeviceKey>,
    /// The old addresses that the apps name, for [`FORGET_ADDRESSES`].
    replaced: Option<String>,
    /// The new addresses, for [`FORGET_ADDRESSES`].
    claimed: Option<String>,
    /// For [`REGISTER`].
    rows: String,
    /// Those that lose their address to a later registration at once.
    lost: Vec<Removed>,
}

impl Batch {
    fn new(
        engine: Engine,
        events: EventBuilder,
        at: Millis,
        registrations: &[Registration],
    ) -> Self {
        let mut devices = HashSet::new();
        let mut taken = HashMap::<Digest, Reason>::new();
        let mut replaced = Vec::<Claim<'_>>::new();
        let mut claimed = Vec::<Claim<'_>>::new();
        let mut rows = Vec::new();
        let mut lost = Vec::new();
        // The last one wins, so it comes first here.
        for registration in registrations.iter().rev() {
            let (app, user, device) = (
                &registration.app,
                &*registration.user,
                &*registration.device,
            );
            if !devices.insert((app, user, device)) {
                continue;
            }
            let hash = registration.address.unique_hash(app);
            let reason = hash.and_then(|hash| taken.get(&hash).copied());
            rows.push(NewRow::new(registration, hash, reason));
            match (hash, reason) {
                (_, Some(reason)) => lost.push(Removed {
                    key: registration.key(),
                    platform: registration.platform,
                    provider: registration.address.provider(),
                    reason,
                }),
                (Some(hash), None) => {
                    claimed.push((app, user, device, Hex::of(&hash)));
                    taken.insert(hash, Reason::RegisteredElsewhere);
                }
                (None, None) => {}
            }
            for old in registration
                .replaced_hashes()
                .filter(|old| Some(*old) != hash)
            {
                replaced.push((app, user, device, Hex::of(&old)));
                taken.entry(old).or_insert(Reason::ReplacedRegistration);
            }
        }
        Self {
            engine,
            events,
            at,
            devices: registrations.iter().map(Registration::key).collect(),
            replaced: (!replaced.is_empty()).then(|| to_json(&replaced)),
            claimed: (!claimed.is_empty()).then(|| to_json(&claimed)),
            rows: to_json(&rows),
            lost,
        }
    }

    async fn store(
        &self,
        connection: &mut AnyConnection,
    ) -> sqlx::Result<(Vec<Registered>, Vec<Removed>)> {
        let mut forgotten = Vec::new();
        let replaced = self
            .replaced
            .as_ref()
            .map(|addresses| (addresses, Reason::ReplacedRegistration));
        let claimed = self
            .claimed
            .as_ref()
            .map(|addresses| (addresses, Reason::RegisteredElsewhere));
        for (addresses, reason) in replaced.into_iter().chain(claimed) {
            let rows = sqlx::query(FORGET_ADDRESSES.text(self.engine))
                .bind(self.at)
                .bind(reason.code())
                .bind(addresses)
                .fetch_all(&mut *connection)
                .await?;
            for row in &rows {
                forgotten.extend(Removed::read(row, reason)?);
            }
        }

        let rows = sqlx::query(REGISTER.text(self.engine))
            .bind(&self.rows)
            .bind(self.at)
            .fetch_all(&mut *connection)
            .await?;
        let mut registered = HashMap::new();
        let mut changed_users = BTreeSet::new();
        for row in &rows {
            let key = read_key(row)?;
            let registered_at = row.try_get(4)?;
            if row.try_get::<Millis, _>(5)? == registered_at {
                changed_users.insert((key.0.clone(), key.1.clone()));
            }
            let answer = Registered {
                is_new: row.try_get::<Millis, _>(3)? == registered_at,
                registered_at,
                needs_confirm: row.try_get::<i64, _>(6)? != 0,
            };
            registered.insert(key, answer);
        }
        // Those of this call have another address now, or are in `lost`.
        forgotten.retain(|device| !registered.contains_key(&device.key));
        let mut removed = [forgotten, self.lost.clone()].concat();
        if !changed_users.is_empty() {
            removed.extend(self.remove_excess(connection, &changed_users).await?);
        }
        tell_removed(connection, self.engine, &self.events, &removed, self.at).await?;
        let answers = self.devices.iter().map(|device| registered[device]);
        Ok((answers.collect(), removed))
    }

    /// Removes the oldest devices of users who have too many. Of the removed ones, too many are deleted:
    /// an app could otherwise fill the table with new devices, which sending would then read.
    async fn remove_excess(
        &self,
        connection: &mut AnyConnection,
        users: &BTreeSet<(AppName, Box<str>)>,
    ) -> sqlx::Result<Vec<Removed>> {
        let excess = sqlx::query(FIND_EXCESS.text(self.engine))
            .bind(to_json(users))
            .bind(MAX_DEVICES)
            .fetch_all(&mut *connection)
            .await?;
        let mut removed = Vec::new();
        for row in &excess {
            let (app, user, device) = read_key(row)?;
            let is_removed = row.try_get::<i64, _>(3)? == 1;
            if is_removed {
                sqlx::query(
                    "DELETE FROM devices WHERE app = $1 AND user_id = $2 AND device_id = $3",
                )
                .bind(&*app)
                .bind(&*user)
                .bind(&*device)
                .execute(&mut *connection)
                .await?;
            } else {
                let key = (app, user, device);
                let reason = Reason::TooManyDevices;
                let device = remove_one(connection, self.engine, &key, reason, self.at);
                removed.extend(device.await?.flatten());
            }
        }
        Ok(removed)
    }
}

/// `None` when there is no device with an address, otherwise what [`Removed::read`] returns.
async fn remove_one(
    connection: &mut AnyConnection,
    engine: Engine,
    (app, user, device): &DeviceKey,
    reason: Reason,
    at: Millis,
) -> sqlx::Result<Option<Option<Removed>>> {
    let row = sqlx::query(REMOVE_ONE.text(engine))
        .bind(at)
        .bind(reason.code())
        .bind(&**app)
        .bind(&**user)
        .bind(&**device)
        .fetch_optional(connection)
        .await?;
    row.map(|row| Removed::read(&row, reason)).transpose()
}

/// Reports of providers, ready for their statements.
struct Gone {
    engine: Engine,
    events: EventBuilder,
    at: Millis,
    devices: Arc<[GoneDevice]>,
}

impl Gone {
    async fn store(
        &self,
        connection: &mut AnyConnection,
    ) -> sqlx::Result<(Vec<GoneOutcome>, Vec<Removed>)> {
        let devices = self.devices.iter();
        let addresses = devices.map(|device| (Hex::of(&device.address_hash), device.not_after));
        let rows = sqlx::query(REMOVE.text(self.engine))
            .bind(self.at)
            .bind(Reason::DeviceGone.code())
            .bind(to_json(&addresses.collect::<Vec<_>>()))
            .fetch_all(&mut *connection)
            .await?;
        let mut removed = Vec::new();
        for row in &rows {
            removed.extend(Removed::read(row, Reason::DeviceGone)?);
        }
        tell_removed(connection, self.engine, &self.events, &removed, self.at).await?;

        let devices = self.devices.iter();
        let keys = devices.map(|device| (&device.app, &device.user, &device.device));
        let rows = sqlx::query(FIND_ADDRESSES.text(self.engine))
            .bind(to_json(&keys.collect::<Vec<_>>()))
            .fetch_all(&mut *connection)
            .await?;
        let mut outcomes = vec![GoneOutcome::Removed; self.devices.len()];
        for row in &rows {
            let position: usize = row::number(row, 0)?;
            let asked = &self.devices[position];
            outcomes[position] = match read_device(row) {
                Ok((_, address)) if address.hash(&asked.app) == asked.address_hash => {
                    GoneOutcome::RegisteredAgain
                }
                Ok((device, address)) => GoneOutcome::NewAddress(Box::new(Device {
                    address: Some(address),
                    ..device
                })),
                Err(error) => {
                    error!(app = %asked.app, %error, "cannot read the new address of a device");
                    let (user, id) = (asked.user.clone(), asked.device.clone());
                    GoneOutcome::NewAddress(Box::new(Device::unreadable(user, id)))
                }
            };
        }
        Ok((outcomes, removed))
    }
}

/// Reads a row of [`FIND_ADDRESSES`], with the address apart.
fn read_device(row: &AnyRow) -> sqlx::Result<(Device, Address)> {
    let details: Option<&str> = row.try_get(6)?;
    let details = details.unwrap_or("{}");
    let address = Address::read(row::number(row, 4)?, row.try_get(5)?, details);
    let device = Device {
        user: row::text(row, 1)?,
        id: row::text(row, 2)?,
        platform: row::number(row, 3)?,
        address: None,
        removed: None,
        language: None,
        time_zone: None,
        registered_at: 0,
        encryption: Address::read_encryption(details),
        is_confirmed: true,
    };
    Ok((device, address.map_err(row::wrong(6))?))
}

fn read_record(row: &AnyRow) -> sqlx::Result<DeviceRecord> {
    let removed_at: Option<Millis> = row.try_get(10)?;
    Ok(DeviceRecord {
        user: row::text(row, 0)?,
        id: row::text(row, 1)?,
        platform: row::number(row, 2)?,
        provider: row::number(row, 3)?,
        language: row::optional_text(row, 4)?,
        time_zone: row::optional_text(row, 5)?,
        app_version: row::optional_text(row, 6)?,
        attributes: row::optional_json(row, 7)?,
        created_at: row.try_get(8)?,
        registered_at: row.try_get(9)?,
        removed: removed_at.zip(row::reason(row, 11)?),
    })
}

/// Whether the write failed only because another node changed the same devices at the same time: it
/// stored the same address first, or both waited for each other.
fn met_another_node(engine: Engine, error: &StoreError) -> bool {
    let (StoreError::Database(error) | StoreError::Refused(error)) = error else {
        return false;
    };
    let answer = error.as_database_error();
    answer.is_some_and(DatabaseError::is_unique_violation) || engine.is_conflict(error)
}

impl Store {
    /// Registers devices, and takes their addresses away from others, with the event `device.removed`
    /// for those. In one call, the last registration of a device or an address wins. The answers have
    /// the order of the registrations.
    pub async fn register(
        &self,
        registrations: Vec<Registration>,
    ) -> Result<Vec<Registered>, StoreError> {
        let batch = Batch::new(self.engine, self.events.clone(), now(), &registrations);
        let store =
            self.change_devices(batch, |batch, connection| Box::pin(batch.store(connection)));
        let (registered, removed) = store.await?;
        for registration in &registrations {
            let provider = registration.address.provider();
            self.metrics
                .devices_registered(&registration.app, provider, 1);
        }
        self.count_removed(&removed);
        Ok(registered)
    }

    /// Removes a device for the app or the backend, without an event. `false` when there is none, or
    /// when it was removed before.
    pub async fn unregister(
        &self,
        app: &AppName,
        user: &str,
        device: &str,
    ) -> Result<bool, StoreError> {
        let key: DeviceKey = (app.clone(), user.into(), device.into());
        let (engine, at) = (self.engine, now());
        let remove = self.change_devices(key, move |key, connection| {
            Box::pin(remove_one(
                connection,
                engine,
                key,
                Reason::Unregistered,
                at,
            ))
        });
        let removed = remove.await?;
        self.count_removed(removed.as_ref().map_or(&[], Option::as_slice));
        Ok(removed.is_some())
    }

    /// Removes addresses that a provider reported as gone. The answers have the order of `devices`.
    pub async fn remove_gone(
        &self,
        devices: Vec<GoneDevice>,
    ) -> Result<Vec<GoneOutcome>, StoreError> {
        let remove = async |devices| {
            let gone = Gone {
                engine: self.engine,
                events: self.events.clone(),
                at: now(),
                devices,
            };
            let store =
                self.change_devices(gone, |gone, connection| Box::pin(gone.store(connection)));
            let (outcomes, removed) = store.await?;
            self.count_removed(&removed);
            Ok(outcomes)
        };
        let skip = |device: &GoneDevice, error: &StoreError| {
            error!(app = %device.app, %error, "a device that is gone cannot be removed");
            GoneOutcome::NotRemoved
        };
        self.write_in_parts(devices, remove, skip).await
    }

    /// Removes devices whose address hash matches and that have not re-registered after
    /// `not_after`, emitting `device.removed` events. Returns the number of devices removed.
    pub async fn remove_gone_by_hash(
        &self,
        addresses: Vec<(Digest, Millis)>,
    ) -> Result<u32, StoreError> {
        if addresses.is_empty() {
            return Ok(0);
        }
        let rows: Vec<_> = addresses
            .iter()
            .map(|(hash, not_after)| (Hex::of(hash), *not_after))
            .collect();
        let payload = to_json(&rows);
        let (engine, events, at) = (self.engine, self.events.clone(), now());
        let removed = self
            .change_devices((payload, events), move |(payload, events), connection| {
                Box::pin(async move {
                    let rows = sqlx::query(REMOVE.text(engine))
                        .bind(at)
                        .bind(Reason::DeviceGone.code())
                        .bind(payload)
                        .fetch_all(&mut *connection)
                        .await?;
                    let mut removed = Vec::new();
                    for row in &rows {
                        removed.extend(Removed::read(row, Reason::DeviceGone)?);
                    }
                    tell_removed(connection, engine, events, &removed, at).await?;
                    Ok(removed)
                })
            })
            .await?;
        self.count_removed(&removed);
        Ok(removed.len() as u32)
    }

    /// All devices of a user, removed ones too.
    pub async fn devices(
        &self,
        app: &AppName,
        user: &str,
    ) -> Result<Vec<DeviceRecord>, StoreError> {
        let query = sqlx::query(self.text(DEVICES)).bind(&**app).bind(user);
        self.read(async |connection| {
            let rows = query.fetch_all(connection).await?;
            let devices = rows.iter().filter_map(|row| {
                let skip =
                    |error| error!(%app, %error, "cannot read a device, so it is not listed");
                read_record(row).map_err(skip).ok()
            });
            Ok(devices.collect())
        })
        .await
    }

    pub async fn device(
        &self,
        app: &AppName,
        user: &str,
        device: &str,
    ) -> Result<Option<DeviceRecord>, StoreError> {
        let query = sqlx::query(self.text(DEVICE))
            .bind(&**app)
            .bind(user)
            .bind(device);
        self.read(async |connection| {
            let row = query.fetch_optional(connection).await?;
            row.as_ref().map(read_record).transpose()
        })
        .await
    }

    /// Runs a write that changes devices. Nodes with PostgreSQL write at the same time, and the unique
    /// index of addresses decides between two that register the same one. The second starts again, and
    /// finds what the first has stored.
    pub(super) async fn change_devices<I, T, F>(&self, input: I, write: F) -> Result<T, StoreError>
    where
        I: Send + Sync + 'static,
        T: Send + 'static,
        F: for<'a> Fn(&'a I, &'a mut AnyConnection) -> BoxFuture<'a, sqlx::Result<T>>
            + Copy
            + Send
            + 'static,
    {
        let input = Arc::new(input);
        let mut attempts = 1;
        loop {
            let input = Arc::clone(&input);
            let run = self
                .writer
                .run(Queue::Other, input, move |input, connection| {
                    write(input, connection)
                });
            match run.await {
                Err(error) if attempts < MAX_ATTEMPTS && met_another_node(self.engine, &error) => {
                    attempts += 1;
                }
                result => return result,
            }
        }
    }

    fn count_removed(&self, removed: &[Removed]) {
        for device in removed {
            let (app, ..) = &device.key;
            self.metrics
                .devices_removed(app, device.provider, device.reason, 1);
        }
    }
}
