//! Candidate screens used by the autofeed and the live tripwire.
//!
//! * [`organic`] — holder/cluster forensics before a candidate is fed
//!   (RugCheck raw holder rows + our own chain augment; fail-closed).
//! * [`quality`] — recent PumpSwap trade-flow quality probe.
//! * [`tape`] — tape-integrity rules on a recorded 1 s tape (corpus audit
//!   and post-feed tripwire).
//!
//! Every verdict is a pure function of its inputs; the network wrappers only
//! gather those inputs.

pub mod organic;
pub mod quality;
pub mod tape;

pub use organic::{Holder, OrganicScreen, ScreenConfig, ScreenVerdict, evaluate_holders};
pub use quality::{QualityConfig, QualityVerdict, evaluate_trades};
pub use tape::{LIVE_KILL_REASONS, TapeFeatures, classify, is_rug, tape_features};
