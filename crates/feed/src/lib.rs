//! The autofeed: discovers freshly migrated PumpSwap pools (GeckoTerminal
//! pulse + PumpPortal migrations), gates them on DexScreener market facts
//! and RugCheck chain facts, probes their trade flow, runs the organic
//! holder screen and forwards survivors to the session spawner.
//!
//! The screen is fail-closed: an `unavailable` verdict keeps a candidate
//! queued and it is never fed unscreened.

#![recursion_limit = "256"]

pub mod autofeed;
pub mod candidate;
pub mod config;
pub mod newpairs;
pub mod tune;
pub mod watch;

pub use autofeed::{AutoFeed, Host};
pub use candidate::Candidate;
pub use config::AutofeedConfig;
