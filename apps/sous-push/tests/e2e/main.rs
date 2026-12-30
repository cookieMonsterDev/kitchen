//! Black-box tests of the running server. They rely only on what sous-docs promises.
//!
//! The server is the built program, or the Docker image that `TEST_IMAGE` names. It uses SQLite, or
//! the PostgreSQL server of `TEST_DATABASE_URL`.

// The simulated providers can do more than these tests need.
#![allow(dead_code)]

mod access;
mod apns;
mod client_tokens;
mod devices;
mod erasure;
mod fcm;
mod messages;
mod nodes;
mod operation;
mod outages;
mod preview;
mod privacy;
#[path = "../../simulator/sim/mod.rs"]
mod sim;
mod stories;
mod support;
mod telemetry;
mod web_push;
mod webhooks;
