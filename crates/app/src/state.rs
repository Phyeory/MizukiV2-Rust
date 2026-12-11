//! Process-wide state shared by every handler.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize};
use std::sync::{Arc, Mutex, MutexGuard};

use feed::AutoFeed;
use live::{KeyStore, SettingsStore};
use serde_json::Value;
use store::{BacktestDb, DataPaths, FeedDb, RecordingsCorpus, RecordingsDb};
use tokio::sync::{Semaphore, broadcast};

use crate::session::LiveSession;

/// Live sessions starting at once from the autofeed.
pub const AUTOFEED_SPAWN_CONCURRENCY: usize = 2;
/// Autofeed spawns queued before candidates are released for a later tick.
pub const AUTOFEED_MAX_PENDING_SPAWNS: usize = 4;
/// Concurrent DexScreener/pump.fun resolutions.
const RESOLVE_CONCURRENCY: usize = 8;

/// A manual recorder task.
pub struct Recorder {
    pub mint: String,
    pub token_name: String,
    pub token_symbol: String,
    pub timeframe: String,
    pub stop: tokio::sync::watch::Sender<bool>,
}

#[derive(Default)]
pub struct Counters {
    pub pending_spawns: AtomicUsize,
    pub spawn_dropped_stale: AtomicU64,
    pub spawn_failed: AtomicU64,
    pub sessions_started: AtomicU64,
}

pub struct AppState {
    pub paths: DataPaths,
    pub frontend: PathBuf,
    pub log_root: PathBuf,
    /// Per-run JSON trade logs (`$BACKTEST_RESULTS_DIR`).
    pub results_dir: PathBuf,
    /// Where new recordings and live sessions write (the unseen corpus).
    pub recordings: RecordingsDb,
    pub backtests: BacktestDb,
    pub feed_db: FeedDb,
    pub keys: KeyStore,
    pub settings: SettingsStore,
    pub autofeed: Arc<AutoFeed>,
    /// `/ws/autofeed` fan-out.
    pub autofeed_tx: broadcast::Sender<String>,
    pub counters: Counters,
    pub sessions: Mutex<HashMap<String, Arc<LiveSession>>>,
    /// Mints whose session is being created right now.
    pub creating: Mutex<HashSet<String>>,
    pub completed: Mutex<Vec<Value>>,
    pub trade_events: Mutex<Vec<Value>>,
    pub recorders: Mutex<HashMap<i64, Recorder>>,
    pub live_recording_ids: Mutex<HashSet<i64>>,
    /// Session calibration runs one at a time.
    pub calibration_gate: Semaphore,
    pub spawn_gate: Semaphore,
    pub resolve_gate: Semaphore,
}

pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl AppState {
    pub fn new(paths: DataPaths, frontend: PathBuf, results_dir: PathBuf) -> anyhow::Result<Arc<Self>> {
        std::fs::create_dir_all(&paths.dir)?;
        let recordings = RecordingsDb::new(&paths.unseen_db, RecordingsCorpus::Unseen, &paths.unseen_db);
        recordings.init()?;
        let backtests = BacktestDb::new(&paths.backtest_db);
        backtests.init()?;
        let feed_db = FeedDb::new(&paths.feed_db);
        feed_db.init()?;
        sources::vr::set_sidecar(paths.unseen_db.clone());
        let autofeed = AutoFeed::new(feed::AutofeedConfig::default(), feed_db.clone(), Some(recordings.clone()));
        let (autofeed_tx, _) = broadcast::channel(200);
        Ok(Arc::new(AppState {
            log_root: paths.dir.join("live_logs"),
            results_dir,
            keys: KeyStore::new(&paths.dir),
            settings: SettingsStore::new(&paths.dir),
            paths,
            frontend,
            recordings,
            backtests,
            feed_db,
            autofeed,
            autofeed_tx,
            counters: Counters::default(),
            sessions: Mutex::default(),
            creating: Mutex::default(),
            completed: Mutex::default(),
            trade_events: Mutex::default(),
            recorders: Mutex::default(),
            live_recording_ids: Mutex::default(),
            calibration_gate: Semaphore::new(1),
            spawn_gate: Semaphore::new(AUTOFEED_SPAWN_CONCURRENCY),
            resolve_gate: Semaphore::new(RESOLVE_CONCURRENCY),
        }))
    }

    /// Recordings DB for a `recordings_db` query value.
    pub fn recordings_for(&self, name: Option<&str>) -> Result<RecordingsDb, store::StoreError> {
        let corpus = RecordingsCorpus::parse(name)?;
        Ok(RecordingsDb::new(self.paths.recordings(corpus), corpus, &self.paths.unseen_db))
    }

    pub fn active_session(&self, mint: &str) -> Option<Arc<LiveSession>> {
        lock(&self.sessions).get(mint).filter(|s| !s.is_cancelled()).cloned()
    }

    /// Sessions running plus spawns already reserved.
    pub fn active_count(&self) -> usize {
        lock(&self.sessions).len() + self.counters.pending_spawns.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn session_cap(&self) -> usize {
        usize::try_from(self.autofeed.config().max_concurrent_feed).unwrap_or(0)
    }

    /// Whether another session may start (`reserved`: this caller already
    /// holds one of the pending-spawn slots).
    pub fn slot_available(&self, reserved: bool) -> bool {
        let cap = self.session_cap();
        if cap == 0 {
            return true;
        }
        let n_active = lock(&self.sessions).len();
        let pending = self.counters.pending_spawns.load(std::sync::atomic::Ordering::Relaxed);
        let pending = if reserved { pending.saturating_sub(1) } else { pending };
        n_active + pending < cap
    }
}
