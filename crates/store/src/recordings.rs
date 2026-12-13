//! Recording corpora: recordings, candles, holder flow, the tick-0
//! calibration cache and chain-fetched mint history.

use std::path::{Path, PathBuf};

use domain::{Candle, HolderFlowEvent};
use rusqlite::{OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::Result;
use crate::basis;
use crate::conn::{now, ro, rw};
use crate::paths::RecordingsCorpus;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS recordings (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    mint        TEXT NOT NULL,
    token_name  TEXT DEFAULT '',
    token_symbol TEXT DEFAULT '',
    timeframe   TEXT NOT NULL,
    started_at  REAL NOT NULL,
    stopped_at  REAL,
    candle_count INTEGER DEFAULT 0,
    status      TEXT DEFAULT 'recording'
);
CREATE TABLE IF NOT EXISTS candles (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    recording_id INTEGER NOT NULL,
    time         INTEGER NOT NULL,
    open         REAL NOT NULL,
    high         REAL NOT NULL,
    low          REAL NOT NULL,
    close        REAL NOT NULL,
    volume       REAL DEFAULT 0,
    buy_volume   REAL DEFAULT 0,
    sell_volume  REAL DEFAULT 0,
    pool_sol     REAL DEFAULT 0,
    market_cap_usd REAL DEFAULT 0,
    FOREIGN KEY (recording_id) REFERENCES recordings(id) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS idx_candles_rec_time ON candles(recording_id, time);
CREATE TABLE IF NOT EXISTS holder_flow (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    recording_id INTEGER NOT NULL,
    time         INTEGER NOT NULL,
    wallet       TEXT NOT NULL,
    tag          TEXT DEFAULT '',
    side         TEXT NOT NULL,
    amount_usd   REAL DEFAULT 0,
    amount_sol   REAL DEFAULT 0,
    tx_hash      TEXT DEFAULT '',
    FOREIGN KEY (recording_id) REFERENCES recordings(id) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS idx_holder_flow_rec_time ON holder_flow(recording_id, time);
CREATE INDEX IF NOT EXISTS idx_holder_flow_wallet ON holder_flow(wallet);
CREATE TABLE IF NOT EXISTS calibration_init_cache (
    cache_key  TEXT PRIMARY KEY,
    mint       TEXT NOT NULL,
    cutoff     REAL NOT NULL,
    source     TEXT NOT NULL,
    overrides  TEXT NOT NULL,
    audit      TEXT NOT NULL,
    created_at REAL NOT NULL
);
CREATE TABLE IF NOT EXISTS mint_history_candles (
    mint TEXT NOT NULL,
    time INTEGER NOT NULL,
    open REAL NOT NULL, high REAL NOT NULL,
    low REAL NOT NULL, close REAL NOT NULL,
    volume REAL NOT NULL, buy_volume REAL NOT NULL,
    sell_volume REAL NOT NULL, pool_sol REAL NOT NULL,
    source TEXT NOT NULL DEFAULT 'chain',
    fetched_at INTEGER NOT NULL,
    PRIMARY KEY (mint, time, source)
);
";

/// Columns added after the first schema; `ALTER` is a no-op when present.
const LATE_CANDLE_COLUMNS: [&str; 4] = ["buy_volume", "sell_volume", "pool_sol", "market_cap_usd"];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Recording {
    pub id: i64,
    pub mint: String,
    pub token_name: String,
    pub token_symbol: String,
    pub timeframe: String,
    pub started_at: f64,
    pub stopped_at: Option<f64>,
    pub candle_count: i64,
    pub status: String,
}

impl Recording {
    fn from_row(r: &Row) -> rusqlite::Result<Self> {
        Ok(Recording {
            id: r.get("id")?,
            mint: r.get("mint")?,
            token_name: r.get::<_, Option<String>>("token_name")?.unwrap_or_default(),
            token_symbol: r.get::<_, Option<String>>("token_symbol")?.unwrap_or_default(),
            timeframe: r.get("timeframe")?,
            started_at: r.get("started_at")?,
            stopped_at: r.get("stopped_at")?,
            candle_count: r.get::<_, Option<i64>>("candle_count")?.unwrap_or(0),
            status: r.get::<_, Option<String>>("status")?.unwrap_or_default(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CalibrationCacheEntry {
    pub mint: String,
    pub cutoff: f64,
    pub source: String,
    pub overrides: Value,
    pub audit: Value,
    pub created_at: f64,
}

/// One recordings database.
#[derive(Debug, Clone)]
pub struct RecordingsDb {
    path: PathBuf,
    corpus: RecordingsCorpus,
    /// The active corpus, which holds the VR-resolution sidecar for both.
    sidecar: PathBuf,
}

fn candle_from_row(r: &Row) -> rusqlite::Result<Candle> {
    Ok(Candle {
        time: r.get(0)?,
        open: r.get(1)?,
        high: r.get(2)?,
        low: r.get(3)?,
        close: r.get(4)?,
        volume: r.get::<_, Option<f64>>(5)?.unwrap_or(0.0),
        buy_volume: r.get(6)?,
        sell_volume: r.get(7)?,
        pool_sol: r.get(8)?,
        market_cap_usd: r.get(9)?,
    })
}

fn event_from_row(r: &Row) -> rusqlite::Result<(i64, i64, HolderFlowEvent)> {
    Ok((
        r.get("id")?,
        r.get("recording_id")?,
        HolderFlowEvent {
            time: r.get("time")?,
            wallet: r.get("wallet")?,
            tag: r.get::<_, Option<String>>("tag")?.unwrap_or_default(),
            side: r.get("side")?,
            amount_usd: r.get::<_, Option<f64>>("amount_usd")?.unwrap_or(0.0),
            amount_sol: r.get::<_, Option<f64>>("amount_sol")?.unwrap_or(0.0),
            tx_hash: r.get::<_, Option<String>>("tx_hash")?.unwrap_or_default(),
        },
    ))
}

impl RecordingsDb {
    pub fn new(path: impl Into<PathBuf>, corpus: RecordingsCorpus, sidecar: impl Into<PathBuf>) -> Self {
        RecordingsDb { path: path.into(), corpus, sidecar: sidecar.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn corpus(&self) -> RecordingsCorpus {
        self.corpus
    }

    /// Create missing tables/columns/indexes (never drops anything).
    pub fn init(&self) -> Result<()> {
        let c = rw(&self.path)?;
        c.execute_batch(SCHEMA)?;
        for col in LATE_CANDLE_COLUMNS {
            // Fails harmlessly when the column already exists.
            let _ = c.execute(&format!("ALTER TABLE candles ADD COLUMN {col} REAL DEFAULT 0"), []);
        }
        Ok(())
    }

    pub fn list(&self) -> Result<Vec<Recording>> {
        let c = ro(&self.path)?;
        let mut st = c.prepare("SELECT * FROM recordings ORDER BY started_at DESC")?;
        let rows = st.query_map([], Recording::from_row)?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn get(&self, id: i64) -> Result<Option<Recording>> {
        let c = ro(&self.path)?;
        Ok(c.query_row("SELECT * FROM recordings WHERE id = ?", [id], Recording::from_row).optional()?)
    }

    /// One candle per time bucket (the most recently written row wins),
    /// ordered by time.  With `effective_basis`, pre-epoch PumpSwap-era
    /// candles are lifted to the executable basis (see [`basis`]).
    pub fn candles(&self, id: i64, effective_basis: bool) -> Result<Vec<Candle>> {
        let c = ro(&self.path)?;
        let mut st = c.prepare(
            "SELECT time, open, high, low, close, volume,
                    COALESCE(buy_volume, 0.0), COALESCE(sell_volume, 0.0),
                    COALESCE(pool_sol, 0.0), COALESCE(market_cap_usd, 0.0)
             FROM candles
             WHERE id IN (SELECT MAX(id) FROM candles WHERE recording_id = ? GROUP BY time)
             ORDER BY time",
        )?;
        let mut candles = st.query_map([id], candle_from_row)?.collect::<rusqlite::Result<Vec<_>>>()?;
        if effective_basis {
            let rec: Option<(String, f64)> = c
                .query_row("SELECT mint, COALESCE(started_at, 0.0) FROM recordings WHERE id = ?", [id], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })
                .optional()?;
            if let Some((mint, started_at)) = rec {
                // Single-sidecar semantics (Python parity): the resolution
                // row is read ONLY from the active price DB
                // (`PRICE_DB_PATH` = $PUMPCHART_PRICE_DB or the unseen
                // corpus file) for BOTH corpora.  Python resolves over the
                // network (DexScreener + RPC) and stores into that same
                // file when the row is missing; this loader never fetches,
                // so a missing/zero row there means "no correction" —
                // never a second file.
                let pool = basis::load_resolution(&self.sidecar, &mint);
                basis::correct_candles(&mut candles, started_at, pool.as_ref());
            }
        }
        Ok(candles)
    }

    pub fn holder_flow(&self, id: i64, start: Option<i64>, end: Option<i64>) -> Result<Vec<HolderFlowEvent>> {
        let c = ro(&self.path)?;
        let mut st = c.prepare(
            "SELECT * FROM holder_flow WHERE recording_id = ?1
               AND (?2 IS NULL OR time >= ?2) AND (?3 IS NULL OR time <= ?3)
             ORDER BY time ASC",
        )?;
        let rows = st.query_map(params![id, start, end], event_from_row)?;
        Ok(rows.map(|r| r.map(|(_, _, e)| e)).collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Events with `id > after_id` (lossless id-cursor delivery), with ids.
    pub fn holder_flow_since(&self, id: i64, after_id: i64, limit: i64) -> Result<Vec<(i64, HolderFlowEvent)>> {
        let c = ro(&self.path)?;
        let mut st =
            c.prepare("SELECT * FROM holder_flow WHERE recording_id = ? AND id > ? ORDER BY id ASC LIMIT ?")?;
        let rows = st.query_map(params![id, after_id, limit], event_from_row)?;
        Ok(rows.map(|r| r.map(|(i, _, e)| (i, e))).collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn create(
        &self,
        mint: &str,
        timeframe: &str,
        name: &str,
        symbol: &str,
        started_at: Option<f64>,
    ) -> Result<i64> {
        let c = rw(&self.path)?;
        c.execute(
            "INSERT INTO recordings (mint, token_name, token_symbol, timeframe, started_at) VALUES (?, ?, ?, ?, ?)",
            params![mint, name, symbol, timeframe, started_at.unwrap_or_else(now)],
        )?;
        Ok(c.last_insert_rowid())
    }

    pub fn stop(&self, id: i64) -> Result<()> {
        let c = rw(&self.path)?;
        let n: i64 = c.query_row("SELECT COUNT(*) FROM candles WHERE recording_id = ?", [id], |r| r.get(0))?;
        c.execute(
            "UPDATE recordings SET stopped_at = ?, candle_count = ?, status = 'completed' WHERE id = ?",
            params![now(), n, id],
        )?;
        Ok(())
    }

    /// Upsert one candle (exactly one row per bucket).
    pub fn upsert_candle(&self, id: i64, k: &Candle) -> Result<()> {
        let mut c = rw(&self.path)?;
        let tx = c.transaction()?;
        tx.execute("DELETE FROM candles WHERE recording_id = ? AND time = ?", params![id, k.time])?;
        insert_candle(&tx, id, k)?;
        tx.commit()?;
        Ok(())
    }

    pub fn insert_candles(&self, id: i64, candles: &[Candle]) -> Result<()> {
        let mut c = rw(&self.path)?;
        let tx = c.transaction()?;
        for k in candles {
            insert_candle(&tx, id, k)?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn insert_holder_flow(&self, id: i64, e: &HolderFlowEvent) -> Result<i64> {
        let c = rw(&self.path)?;
        c.execute(
            "INSERT INTO holder_flow (recording_id, time, wallet, tag, side, amount_usd, amount_sol, tx_hash)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            params![id, e.time, e.wallet, e.tag, e.side, e.amount_usd, e.amount_sol, e.tx_hash],
        )?;
        Ok(c.last_insert_rowid())
    }

    pub fn delete(&self, id: i64) -> Result<()> {
        let c = rw(&self.path)?;
        c.execute("DELETE FROM candles WHERE recording_id = ?", [id])?;
        c.execute("DELETE FROM recordings WHERE id = ?", [id])?;
        Ok(())
    }

    pub fn update_candle_count(&self, id: i64) -> Result<()> {
        let c = rw(&self.path)?;
        c.execute(
            "UPDATE recordings SET candle_count = (SELECT COUNT(*) FROM candles WHERE recording_id = ?1) WHERE id = ?1",
            [id],
        )?;
        Ok(())
    }

    /// Delete recordings with fewer than `min_candles` distinct buckets.
    pub fn cleanup_small(&self, min_candles: i64) -> Result<usize> {
        let mut c = rw(&self.path)?;
        let tx = c.transaction()?;
        let ids: Vec<i64> = {
            let mut st = tx.prepare(
                "SELECT r.id FROM recordings r
                 LEFT JOIN (SELECT recording_id, COUNT(DISTINCT time) AS cnt FROM candles GROUP BY recording_id) c
                   ON r.id = c.recording_id
                 WHERE COALESCE(c.cnt, r.candle_count, 0) < ?",
            )?;
            st.query_map([min_candles], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?
        };
        for id in &ids {
            tx.execute("DELETE FROM candles WHERE recording_id = ?", [id])?;
            tx.execute("DELETE FROM recordings WHERE id = ?", [id])?;
        }
        tx.commit()?;
        Ok(ids.len())
    }

    pub fn load_calibration_cache(&self, key: &str) -> Option<CalibrationCacheEntry> {
        let c = ro(&self.path).ok()?;
        c.query_row(
            "SELECT mint, cutoff, source, overrides, audit, created_at FROM calibration_init_cache WHERE cache_key = ?",
            [key],
            |r| {
                let o: Option<String> = r.get(3)?;
                let a: Option<String> = r.get(4)?;
                Ok(CalibrationCacheEntry {
                    mint: r.get(0)?,
                    cutoff: r.get(1)?,
                    source: r.get(2)?,
                    overrides: serde_json::from_str(o.as_deref().unwrap_or("{}")).unwrap_or(Value::Null),
                    audit: serde_json::from_str(a.as_deref().unwrap_or("{}")).unwrap_or(Value::Null),
                    created_at: r.get(5)?,
                })
            },
        )
        .ok()
    }

    pub fn save_calibration_cache(&self, key: &str, e: &CalibrationCacheEntry) -> Result<()> {
        let c = rw(&self.path)?;
        c.execute_batch(SCHEMA)?;
        c.execute(
            "INSERT OR REPLACE INTO calibration_init_cache
             (cache_key, mint, cutoff, source, overrides, audit, created_at) VALUES (?, ?, ?, ?, ?, ?, ?)",
            params![
                key,
                e.mint,
                e.cutoff,
                e.source,
                serde_json::to_string(&e.overrides)?,
                serde_json::to_string(&e.audit)?,
                now()
            ],
        )?;
        Ok(())
    }

    /// Chain-fetched candles for `mint` in `[lower, upper)`.
    /// Mints with a recording started after `cutoff` (Unix seconds).
    pub fn mints_since(&self, cutoff: f64) -> Result<std::collections::HashSet<String>> {
        let c = ro(&self.path)?;
        let mut st = c.prepare("SELECT DISTINCT mint FROM recordings WHERE started_at > ?")?;
        let rows = st.query_map([cutoff], |r| r.get::<_, String>(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn mint_history(&self, mint: &str, lower: f64, upper: f64) -> Result<Vec<Candle>> {
        let c = ro(&self.path)?;
        let mut st = c.prepare(
            "SELECT time, open, high, low, close, volume, buy_volume, sell_volume, pool_sol, 0.0
             FROM mint_history_candles
             WHERE mint = ? AND time >= ? AND time < ? AND source IN ('chain', 'watch')
             ORDER BY time ASC, source DESC",
        )?;
        Ok(st.query_map(params![mint, lower, upper], candle_from_row)?.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Store chain-fetched candles (existing buckets kept); returns inserts.
    pub fn save_mint_history(&self, mint: &str, candles: &[Candle]) -> Result<usize> {
        self.save_mint_history_source(mint, candles, "chain")
    }

    /// Store mint-history candles under an explicit source ('chain' tick-0
    /// fetches, 'watch' screen-phase tails). The PK includes source, so the
    /// two never collide; returns inserts.
    pub fn save_mint_history_source(&self, mint: &str, candles: &[Candle], source: &str) -> Result<usize> {
        let mut c = rw(&self.path)?;
        c.execute_batch(SCHEMA)?;
        let tx = c.transaction()?;
        let fetched = now() as i64;
        let mut n = 0;
        for k in candles {
            n += tx.execute(
                "INSERT OR IGNORE INTO mint_history_candles
                 (mint, time, open, high, low, close, volume, buy_volume, sell_volume, pool_sol, source, fetched_at)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                params![
                    mint,
                    k.time,
                    k.open,
                    k.high,
                    k.low,
                    k.close,
                    k.volume,
                    k.buy_volume,
                    k.sell_volume,
                    k.pool_sol,
                    source,
                    fetched
                ],
            )?;
        }
        tx.commit()?;
        Ok(n)
    }
}

fn insert_candle(c: &rusqlite::Connection, id: i64, k: &Candle) -> Result<()> {
    c.execute(
        "INSERT INTO candles (recording_id, time, open, high, low, close, volume, buy_volume, sell_volume, pool_sol, market_cap_usd)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        params![id, k.time, k.open, k.high, k.low, k.close, k.volume, k.buy_volume, k.sell_volume, k.pool_sol, k.market_cap_usd],
    )?;
    Ok(())
}
