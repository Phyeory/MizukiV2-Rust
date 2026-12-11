//! Tick-0 calibration of the V2 SDE coefficients (old
//! `calibration_startup` + the population/mint layers of
//! `session_calibrator`).
//!
//! Ladder: cached snapshot → same-mint history (recorded + chain-fetched
//! candles in the lookback window) → live-only chain fetch then retry →
//! population medians of the newest completed recordings → defaults.
//! Every layer is causal: nothing at or after `floor(started_at - lag)` is
//! read.  Replays (`persist = false`) read the cache and never fetch.

mod ladder;
mod population;

pub use ladder::{ChainHistory, Request, initialize, strip_stale_sde_echo};
pub use population::{Corpora, PopulationSource, calibrate_from_mint_history, calibrate_from_population};

#[derive(Debug, thiserror::Error)]
pub enum CalibrationError {
    #[error("calibration start must be a positive timestamp")]
    BadStart,
    #[error("calibration history requires finite nonnegative lag and positive lookback")]
    BadWindow,
    #[error("unknown population source {0:?}")]
    UnknownSource(String),
}

/// Knobs every calibrated result pins explicitly (the adopted execution
/// cell and the holder-flow gates).
pub const ALWAYS_EXPLICIT: [(&str, f64); 5] = [
    ("v2_exit_delay_seconds", 20.0),
    ("v2_exit_delay_armed_only", 1.0),
    ("v2_entry_delay_seconds", 0.0),
    ("v2_holder_flow_entry_block", 0.0),
    ("v2_holder_flow_exit_enable", 0.0),
];
