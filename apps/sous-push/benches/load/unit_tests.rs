//! The unit tests of the load generator, because Cargo does not run those of a benchmark.

// `main.rs` uses what the tests do not.
#![allow(dead_code)]

mod campaign;
mod client;
mod devices;
mod options;
mod prepare;
mod protobuf;
mod run;
mod simulator;
mod target;
mod usage;
