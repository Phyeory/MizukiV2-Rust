//! Recording backtests (old `backtester` + the batch launchers + the two
//! research tools that survived the cull).
//!
//! * [`run`] — one recording: load (effective basis), V2 tick-0
//!   calibration, replay through the forward tester, persist, write the
//!   per-recording results file.  [`run::run_batch`] fans out on rayon.
//! * [`results`] — the per-recording JSON results files (old shape, so
//!   batches written by either implementation compare).
//! * [`aggregate`] / [`paired`] — batch headline and the baseline-vs-
//!   candidate significance gate.

pub mod aggregate;
pub mod paired;
pub mod results;
pub mod run;
mod stats;

#[derive(Debug, thiserror::Error)]
pub enum BacktestError {
    #[error(transparent)]
    Store(#[from] store::StoreError),
    #[error(transparent)]
    Engine(#[from] engines::FactoryError),
    #[error(transparent)]
    Calibration(#[from] calibration::CalibrationError),
    #[error("Recording {0} not found")]
    NotFound(i64),
    #[error("Recording {0} has no candles")]
    NoCandles(i64),
    /// Python BT raises `AttributeError` here: V1 has no
    /// `set_holder_flow_events`, so any recording with holder-flow rows
    /// fails the whole backtest (batch records it as a per-recording error).
    #[error("'StrategyEngine' object has no attribute 'set_holder_flow_events'")]
    MissingHolderFlowMethod,
    #[error("results file: {0}")]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

pub type Result<T> = std::result::Result<T, BacktestError>;
