//! Pure domain types shared by every crate.  No I/O lives here.

pub mod aggregate;
pub mod engine;
pub mod knobs;
pub mod market;
pub mod numeric;
pub mod pcg64;
pub mod position;

pub use engine::{
    ARMED_EXIT_REASONS, Direction, Engine, ExecutionPolicy, Regime, Signal, Snapshot, Step,
    V2Snapshot,
};
pub use knobs::{Knob, ParamMap};
pub use aggregate::{CandleAggregator, Timeframe};
pub use market::{Candle, HolderFlowEvent, Tick, Trade, TxType};
