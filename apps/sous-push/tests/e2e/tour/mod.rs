//! Per-feature tour hooks invoked by `tests/e2e/features.rs`. Each package fills in its own file.

mod clear_everywhere;
mod direct;
mod encryption;
mod fallback;
mod grouping;
mod harmonyos;
mod hms;
mod kaios;
mod limits;
mod live_activities;
mod only_when_needed;
mod quiet_hours;
mod templates;
mod tracking;
mod ubuntu_touch;
mod unified_push;
mod wns;

use crate::support::{Api, Feature, Providers, WebhookReceiver};

pub struct TourContext<'a> {
    pub api: &'a Api,
    pub providers: &'a Providers,
    pub receiver: &'a WebhookReceiver,
}

pub async fn run_on(feature: Feature, ctx: &TourContext<'_>) {
    match feature {
        Feature::Templates => templates::when_on(ctx).await,
        Feature::QuietHours => quiet_hours::when_on(ctx).await,
        Feature::Limits => limits::when_on(ctx).await,
        Feature::Grouping => grouping::when_on(ctx).await,
        Feature::LiveActivities => live_activities::when_on(ctx).await,
        Feature::OnlyWhenNeeded => only_when_needed::when_on(ctx).await,
        Feature::ClearEverywhere => clear_everywhere::when_on(ctx).await,
        Feature::Fallback => fallback::when_on(ctx).await,
        Feature::Tracking => tracking::when_on(ctx).await,
        Feature::Encryption => encryption::when_on(ctx).await,
        Feature::UnifiedPush => unified_push::when_on(ctx).await,
        Feature::Kaios => kaios::when_on(ctx).await,
        Feature::Direct => direct::when_on(ctx).await,
        Feature::Hms => hms::when_on(ctx).await,
        Feature::Harmonyos => harmonyos::when_on(ctx).await,
        Feature::UbuntuTouch => ubuntu_touch::when_on(ctx).await,
        Feature::Wns => wns::when_on(ctx).await,
    }
}

pub async fn run_off(feature: Feature, ctx: &TourContext<'_>) {
    match feature {
        Feature::Templates => templates::when_off(ctx).await,
        Feature::QuietHours => quiet_hours::when_off(ctx).await,
        Feature::Limits => limits::when_off(ctx).await,
        Feature::Grouping => grouping::when_off(ctx).await,
        Feature::LiveActivities => live_activities::when_off(ctx).await,
        Feature::OnlyWhenNeeded => only_when_needed::when_off(ctx).await,
        Feature::ClearEverywhere => clear_everywhere::when_off(ctx).await,
        Feature::Fallback => fallback::when_off(ctx).await,
        Feature::Tracking => tracking::when_off(ctx).await,
        Feature::Encryption => encryption::when_off(ctx).await,
        Feature::UnifiedPush => unified_push::when_off(ctx).await,
        Feature::Kaios => kaios::when_off(ctx).await,
        Feature::Direct => direct::when_off(ctx).await,
        Feature::Hms => hms::when_off(ctx).await,
        Feature::Harmonyos => harmonyos::when_off(ctx).await,
        Feature::UbuntuTouch => ubuntu_touch::when_off(ctx).await,
        Feature::Wns => wns::when_off(ctx).await,
    }
}
