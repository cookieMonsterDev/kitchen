//! Campaign engine, local-time moments, progress and "why not" (S2, Phases 2B, 2C, 2D, 3D).

pub mod feeder;
pub mod moments;
pub mod postponed;
pub mod progress;
pub mod view;
pub mod why;

use crate::{
    audience::Zones,
    config::App,
    model::{Millis, ProviderKind},
};

/// Minimal campaign schedule input needed to compute campaign parts.
pub struct CampaignSchedule<'a> {
    pub send_at: Option<Millis>,
    pub send_at_local: Option<&'a str>,
}

/// One provider and local-time slice of a campaign (`campaign_parts` row).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Part {
    pub number: u16,
    pub provider: ProviderKind,
    pub zones: Option<Zones>,
    pub starts_at: Millis,
    pub due_at: Millis,
}

/// Builds the parts of a campaign: one for each configured provider of `app` and each local-time
/// moment (or a single moment when `send_at_local` is not set). Full scheduling lives in Phases 2B
/// and 2C.
pub fn parts_of(campaign: &CampaignSchedule<'_>, app: &App, now: Millis) -> Vec<Part> {
    let providers = configured_providers(app);
    let moments: Vec<(Millis, Option<Zones>)> = match campaign.send_at_local {
        Some(local) => moments::moments(local, &app.time_zone, now)
            .into_iter()
            .map(|(at, zones)| (at, Some(zones)))
            .collect(),
        None => vec![(campaign.send_at.unwrap_or(now), None)],
    };
    let mut parts = Vec::with_capacity(providers.len() * moments.len());
    let mut number: u16 = 0;
    for (starts_at, zones) in moments {
        for &provider in &providers {
            parts.push(Part {
                number,
                provider,
                zones: zones.clone(),
                starts_at,
                due_at: starts_at,
            });
            number = number.saturating_add(1);
        }
    }
    parts
}

fn configured_providers(app: &App) -> Vec<ProviderKind> {
    let mut providers = Vec::new();
    if app.apns.is_some() {
        providers.push(ProviderKind::Apns);
    }
    if app.fcm.is_some() {
        providers.push(ProviderKind::Fcm);
    }
    if app.web_push.is_some() {
        providers.push(ProviderKind::WebPush);
    }
    if app.hms.is_some() {
        providers.push(ProviderKind::Hms);
    }
    if app.harmonyos.is_some() {
        providers.push(ProviderKind::Harmonyos);
    }
    if app.ubuntu_touch.is_some() {
        providers.push(ProviderKind::UbuntuTouch);
    }
    if app.wns.is_some() {
        providers.push(ProviderKind::Wns);
    }
    if app.direct.is_some() {
        providers.push(ProviderKind::Socket);
    }
    providers
}
