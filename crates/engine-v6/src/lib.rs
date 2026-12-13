//! V6 engine: insider-dump absorption (old `strategy_engineV6`).  Keys on
//! verified-insider SELL events (dev/sniper/bundler/rat_trader); enters on
//! the reclaim after the absorption window holds; immediate exit on a
//! second qualifying sell.

pub mod config;
mod engine;

pub use config::V6Config;
pub use engine::V6Engine;
