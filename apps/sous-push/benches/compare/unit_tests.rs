//! The unit tests of the comparison, because Cargo does not run those of a benchmark.

// `main.rs` uses what the tests do not.
#![allow(dead_code)]

mod docker;
mod limit;
mod options;
mod report;
mod results;
mod runner;
mod scenarios;
mod servers;
mod table;
