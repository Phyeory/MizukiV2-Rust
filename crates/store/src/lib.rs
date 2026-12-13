//! SQLite persistence.  One data directory holds every database; each
//! database has one repository type here.  Schemas are the original ones
//! (created if missing, never migrated destructively), so existing data
//! dirs open unchanged.
//!
//! Every repository holds a path and opens a connection per operation
//! (reads read-only), which keeps them `Send + Sync` and lets callers run
//! them on blocking threads.

mod backtests;
pub mod basis;
mod conn;
mod feed;
pub mod newpairs;
mod paths;
mod recordings;

pub use backtests::{BacktestDb, BacktestRow, CandleResult, NewBacktest, StoredTrade};
pub use feed::{
    FeedDb, FeedEvent, OUTCOME_WINDOW_S, Outcome, PROFILE_TTL_S, Profile, ScreenReject, compute_tape_outcome,
};
pub use paths::{DataPaths, RecordingsCorpus};
pub use newpairs::{BirthMeta, NewPairRecording, NewPairsDb};
pub use recordings::{CalibrationCacheEntry, Recording, RecordingsDb};

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
    #[error("unknown recordings DB {0:?} (use 'unseen' or 'original')")]
    UnknownCorpus(String),
    #[error("not found: {0}")]
    NotFound(String),
}

pub type Result<T> = std::result::Result<T, StoreError>;
