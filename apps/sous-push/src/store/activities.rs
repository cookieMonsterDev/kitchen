//! Live Activity tokens and broadcast channels persistence (S2, Phase 3C).

use super::{Store, StoreError};
use crate::model::{AppName, Lane, Millis};

/// A Live Activity start or update token stored for a device.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActivityToken {
    pub app: AppName,
    pub user: Box<str>,
    pub device: Box<str>,
    pub kind: Box<str>,
    /// Empty string for activity start tokens.
    pub name: Box<str>,
    pub token: Box<str>,
    pub expires_at: Millis,
}

/// Lookup key for loading Live Activity tokens on the sending path.
#[derive(Clone, Copy, Debug)]
pub struct AskedActivity<'a> {
    pub app: &'a AppName,
    pub user: &'a str,
    pub device: Option<&'a str>,
    pub kind: &'a str,
    pub name: &'a str,
}

impl Store {
    /// Reads Live Activity tokens for a batch of recipients. Stub until Phase 3C.
    pub async fn load_activities(
        &self,
        _lane: Lane,
        _asked: &[AskedActivity<'_>],
    ) -> Result<Vec<ActivityToken>, StoreError> {
        Ok(Vec::new())
    }
}

#[cfg(test)]
pub(super) const PLANS: &[(super::sql::PlanKind, super::sql::Sql)] = &[];
