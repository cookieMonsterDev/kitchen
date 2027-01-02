//! Per-feature statement and allocation cost checks added by Phases 2 to 5.
//!
//! Each package that touches the sending path adds its own `<feature>.rs` module here and calls
//! `crate::cost_of_feature(Feature::..., count, request)` from `benches/costs.rs`.

pub mod direct;
pub mod encryption;
pub mod fallback;
pub mod grouping;
pub mod limits;
pub mod quiet_hours;
pub mod reading;
pub mod templates;
pub mod tracking;
