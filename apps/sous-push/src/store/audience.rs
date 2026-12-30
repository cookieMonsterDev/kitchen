//! Audience paging and counting (S2 finished for `Everyone`; `Topic` and `Filter` in Phase 2A).

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use sqlx::Row;

use super::{Store, StoreError, row, sql::Sql};
use crate::{
    audience::{Filter, Zones},
    message::Recipient,
    model::{AppName, Millis, ProviderKind},
};

/// Maximum number of raw rows scanned per page.
pub const PAGE_SIZE: usize = 5_000;

/// Who a campaign targets. Segments are resolved to their `Filter` when a campaign starts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Audience {
    Everyone,
    Topic(Box<str>),
    Filter(Box<Filter>),
}

/// Primary-key cursor `(user_id, device_id)` between pages of an audience scan.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Key {
    pub user: Box<str>,
    pub device: Box<str>,
}

/// Parameters for one page of an audience scan.
pub struct PageOf<'a> {
    pub app: &'a AppName,
    pub audience: &'a Audience,
    pub provider: Option<ProviderKind>,
    pub zones: Option<&'a Zones>,
}

/// One page of recipients returned by [`Store::page`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Page {
    pub recipients: Vec<Recipient>,
    /// `None` when the scan has reached the end.
    pub last: Option<Key>,
    /// Raw device rows scanned in this page (at most [`PAGE_SIZE`]).
    pub scanned: u32,
}

/// Scans up to `$4` devices of app `$1` in primary-key order after `($2, $3)`.
pub(super) const EVERYONE_PAGE: Sql = Sql::same(
    "
        SELECT user_id, device_id, provider, time_zone, removed_at
        FROM devices
        WHERE app = $1 AND (user_id, device_id) > ($2, $3)
        ORDER BY user_id, device_id
        LIMIT $4",
);

#[cfg(test)]
pub(super) const PLANS: &[(super::sql::PlanKind, Sql)] =
    &[(super::sql::PlanKind::Reader, EVERYONE_PAGE)];

impl Store {
    /// Reads one page of up to [`PAGE_SIZE`] rows of an audience by primary key.
    /// Finished for [`Audience::Everyone`]; [`Audience::Topic`] and [`Audience::Filter`] are
    /// implemented in Phase 2A.
    pub async fn page(&self, of: &PageOf<'_>, after: Option<&Key>) -> Result<Page, StoreError> {
        match of.audience {
            Audience::Everyone => self.page_everyone(of, after).await,
            Audience::Topic(_) | Audience::Filter(_) => {
                Err(StoreError::Refused(Arc::new(sqlx::Error::Protocol(
                    "topic and filter audiences are not implemented yet (Phase 2A)".into(),
                ))))
            }
        }
    }

    async fn page_everyone(
        &self,
        of: &PageOf<'_>,
        after: Option<&Key>,
    ) -> Result<Page, StoreError> {
        let after_user = after.map_or("", |key| &*key.user);
        let after_device = after.map_or("", |key| &*key.device);
        let query = sqlx::query(self.text(EVERYONE_PAGE))
            .bind(&**of.app)
            .bind(after_user)
            .bind(after_device)
            .bind(PAGE_SIZE as i64);
        let rows = self
            .read(async |connection| query.fetch_all(connection).await)
            .await?;
        let scanned = rows.len() as u32;
        let last = if rows.len() == PAGE_SIZE {
            rows.last()
                .map(|last| {
                    Ok::<_, sqlx::Error>(Key {
                        user: row::text(last, 0)?,
                        device: row::text(last, 1)?,
                    })
                })
                .transpose()
                .map_err(|error| self.engine.failure(error))?
        } else {
            None
        };
        let mut recipients = Vec::new();
        for item in &rows {
            let removed_at: Option<Millis> = item
                .try_get(4)
                .map_err(|error| self.engine.failure(error))?;
            if removed_at.is_some() {
                continue;
            }
            let Ok(provider) = row::number::<ProviderKind>(item, 2) else {
                continue;
            };
            if of.provider.is_some_and(|wanted| provider != wanted) {
                continue;
            }
            if let Some(zones) = of.zones {
                let time_zone: Option<&str> = item
                    .try_get(3)
                    .map_err(|error| self.engine.failure(error))?;
                if !zones.matches(time_zone) {
                    continue;
                }
            }
            let user = row::text(item, 0).map_err(|error| self.engine.failure(error))?;
            let device = row::text(item, 1).map_err(|error| self.engine.failure(error))?;
            recipients.push(Recipient {
                user,
                device: Some(device),
            });
        }
        Ok(Page {
            recipients,
            last,
            scanned,
        })
    }
}
