use std::{borrow::Cow, collections::HashSet};

use serde::Deserialize;
use serde_json::value::RawValue;
use tracing::error;

use super::{
    Store, StoreError, row,
    rows::{DeliveryId, Rows},
    sql,
};
use crate::{
    message::{Address, Device},
    model::{AppName, Lane, MessageId, Millis, Platform, ProviderKind, Unknown},
    reason::StoredReason,
};

/// A user or a device whose facts are needed.
#[derive(Clone, Copy, Debug)]
pub struct Asked<'a> {
    pub app: &'a AppName,
    pub user: &'a str,
    pub device: Option<&'a str>,
}

/// Deliveries that ended or wait already.
pub type HandledBefore = HashSet<DeliveryId>;

/// An element of the answer to [`sql::LOAD`].
#[derive(Deserialize)]
struct Loaded<'a> {
    position: u32,
    id: Box<str>,
    platform: i64,
    provider: i64,
    #[serde(borrow)]
    address: Option<Cow<'a, str>>,
    #[serde(borrow)]
    details: Option<&'a RawValue>,
    removed_at: Option<Millis>,
    #[serde(borrow)]
    removed_reason: Option<Cow<'a, str>>,
    language: Option<Box<str>>,
    time_zone: Option<Box<str>>,
    registered_at: Millis,
    is_confirmed: i64,
}

impl Loaded<'_> {
    fn device(self, asked: &Asked<'_>) -> Device {
        let address = self.address();
        let encryption = self
            .details
            .and_then(|details| Address::read_encryption(details.get()));
        let mut device = Device::unreadable(asked.user.into(), self.id);
        match address {
            Ok(address) => (device.platform, device.address) = address,
            Err(error) => error!(app = %asked.app, %error, "cannot read a device"),
        }
        let reason = self.removed_reason.unwrap_or_default();
        device.removed = self.removed_at.map(|at| (at, StoredReason::read(&reason)));
        device.language = self.language;
        device.time_zone = self.time_zone;
        device.registered_at = self.registered_at;
        device.encryption = encryption;
        device.is_confirmed = self.is_confirmed != 0;
        device
    }

    fn address(&self) -> Result<(Platform, Option<Address>), Unknown> {
        let provider = ProviderKind::try_from(self.provider)?;
        let address = self.address.as_deref().zip(self.details);
        let address =
            address.map(|(address, details)| Address::read(provider, address, details.get()));
        Ok((Platform::try_from(self.platform)?, address.transpose()?))
    }
}

impl Store {
    /// Reads the devices of up to 1,000 recipients of any apps, also removed ones and those of which
    /// this version cannot read the address. Each comes with the position of its recipient in `asked`,
    /// and those of a recipient follow each other. Urgent messages have a connection of their own.
    /// When `with_locale` is `false`, `language` and `time_zone` are returned as `None`.
    pub async fn load(
        &self,
        lane: Lane,
        asked: &[Asked<'_>],
        with_locale: bool,
    ) -> Result<Vec<(u32, Device)>, StoreError> {
        if asked.is_empty() {
            return Ok(Vec::new());
        }
        let recipients = asked.iter();
        let recipients = Rows::of(recipients.map(|asked| (asked.app, asked.user, asked.device)));
        let query = sqlx::query(self.text(sql::LOAD))
            .bind(recipients.text())
            .bind(i64::from(with_locale));
        let answer = self.read_batch(lane, "devices", asked.len(), async |connection| {
            query.fetch_one(connection).await
        });
        let answer = answer.await?;
        let loaded = row::list::<Loaded<'_>>(&answer, 0);
        let loaded = loaded.map_err(|error| self.engine.failure(error))?;
        let devices = loaded.into_iter().map(|loaded| {
            let position = loaded.position;
            (position, loaded.device(&asked[position as usize]))
        });
        let mut devices: Vec<_> = devices.collect();
        // Both databases follow the order of the question, but only by their plan.
        devices.sort_by_key(|(position, _)| *position);
        Ok(devices)
    }

    /// Which deliveries of these messages need nothing more. Only for messages that were taken from
    /// the table, where another node may have sent some before it stopped.
    pub async fn handled_before(&self, ids: &[MessageId]) -> Result<HandledBefore, StoreError> {
        if ids.is_empty() {
            return Ok(HandledBefore::default());
        }
        let ids = Rows::of(ids.iter().map(|id| id.hex()));
        let query = sqlx::query(self.text(sql::HANDLED_BEFORE)).bind(ids.text());
        let answer = self.read_batch(
            Lane::Direct,
            "earlier results",
            ids.count(),
            async |connection| query.fetch_one(connection).await,
        );
        let handled = read_ids(&answer.await?);
        let handled = handled.map_err(|error| self.engine.failure(error))?;
        Ok(handled.into_iter().collect())
    }
}

/// Reads one text with `[[message_id, user_id, device_id], ...]`.
pub fn read_ids(answer: &sqlx::any::AnyRow) -> sqlx::Result<Vec<DeliveryId>> {
    let ids = row::list::<(&str, Box<str>, Box<str>)>(answer, 0)?.into_iter();
    let ids = ids.map(|(id, user, device)| {
        let id = MessageId::from_hex(id).map_err(row::wrong(0))?;
        Ok((id, user, device))
    });
    ids.collect()
}
