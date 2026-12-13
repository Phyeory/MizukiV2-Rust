//! V4 engine: post-nuke reversion (old `strategy_engineV4`).  Buy the
//! confirmed bounce after a 40–50% flush from a fresh session high;
//! mechanical TP / jeet-scratch / time-stop exits.  Pure tape machine —
//! holder-flow input is a parity no-op.

pub mod config;
mod engine;

pub use config::V4Config;
pub use engine::V4Engine;
