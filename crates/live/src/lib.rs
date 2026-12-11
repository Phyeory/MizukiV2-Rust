//! Live trading.
//!
//! * [`book`] — the synchronous signal/position state machine.  It applies
//!   the same 4-state expansion and `ExecutionPolicy` as the backtester, so
//!   live, paper and backtest share one signal pipeline.
//! * [`exec`] — the async executor: Jupiter quotes and swaps, signing,
//!   multi-RPC broadcast, settle/confirm, sells and the watchdog.
//! * [`trader`] — one session: a book, an executor and the journal.
//!
//! The wallet key is only ever supplied at runtime; nothing here reads it
//! from disk except [`settings::KeyStore`], and no test touches the network.

pub mod book;
pub mod exec;
pub mod fleet;
pub mod journal;
pub mod settings;
pub mod trade;
pub mod trader;

pub use book::{Book, BookConfig, Command, Effect, Stop};
pub use settings::{KeyStore, LiveSettings, SettingsStore};
pub use trade::{LiveStats, LiveTrade, Status};
pub use trader::{TradeSettings, Trader};
