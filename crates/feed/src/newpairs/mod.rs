//! New-pairs discovery feed (old `newpairs.NewPairsFeed`): PumpPortal
//! `subscribeNewToken` births → filters → optional global-fees
//! qualification → spawn callback.  Recording-only: no engine, no trading.

pub mod config;
pub mod feed;

pub use config::NewPairsConfig;
pub use feed::{Callbacks, Candidate, NewPairsFeed};
