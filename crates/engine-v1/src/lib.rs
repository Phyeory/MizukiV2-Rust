//! V1 engine: a Kalman momentum filter and EMA/ATR indicators drive a
//! regime state machine (exhaustion → continuation → trend → …) with
//! volume-profile gates; long-only entries on confirmed up-turns.

pub mod config;
mod engine;
mod exits;
mod gate;
pub mod kalman;
mod profile;
mod regime;

pub use config::V1Config;
pub use engine::V1Engine;
