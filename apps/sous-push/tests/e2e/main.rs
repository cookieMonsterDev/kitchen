//! Black-box tests of the running server. They rely only on what sous-docs promises.
//!
//! The server is the built program, or the Docker image that `TEST_IMAGE` names. It uses SQLite, or
//! the PostgreSQL server of `TEST_DATABASE_URL`.

// The simulated providers can do more than these tests need.
#![allow(dead_code)]

mod access;
mod activities;
mod apns;
mod audiences;
mod campaigns;
mod client_tokens;
mod devices;
mod encryption;
mod erasure;
mod fallback;
mod fcm;
mod features;
mod grouping;
mod harmonyos;
mod hms;
mod import;
mod kaios;
mod limits;
mod messages;
mod needed;
mod nodes;
mod operation;
mod outages;
mod preferences;
mod preview;
mod privacy;
mod quiet_hours;
mod reading;
mod rich;
mod scheduling;
#[path = "../../simulator/sim/mod.rs"]
mod sim;
mod socket;
mod stories;
mod support;
mod telemetry;
mod templates;
mod tour;
mod tracking;
mod ubuntu_touch;
mod unifiedpush;
mod web_push;
mod webhooks;
mod wns;
