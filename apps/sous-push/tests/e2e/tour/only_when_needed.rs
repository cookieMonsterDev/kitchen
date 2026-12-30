//! Feature tour hook for `only_when_needed`.

use super::TourContext;

pub async fn when_on(_: &TourContext<'_>) {}

pub async fn when_off(_: &TourContext<'_>) {}
