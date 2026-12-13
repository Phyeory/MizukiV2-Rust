//! V3 engine: newborn dump-bottom recovery (old `strategy_engineV3`).
//! The V2 mathematical core specialised into a LAUNCH → DUMP → BOTTOM →
//! ORGANIC lifecycle; entries only on the BOTTOM→ORGANIC transition with
//! Bayesian + organic-flow + mcap-band confirmation; strict TP/SL/band
//! exits.

pub mod config;
mod engine;

pub use config::V3Config;
pub use engine::V3Engine;
