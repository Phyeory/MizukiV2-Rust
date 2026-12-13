//! New-pair recordings: the separate `newpairs_data.db` for newborn
//! bonding-curve tokens (old `newpairs_store`).  Schema mirrors the Python
//! store exactly (plus birth-event metadata columns).

use std::path::{Path, PathBuf};

use domain::Candle;
use rusqlite::{OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};

use crate::Result;
use crate::conn::{now, ro, rw};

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
    status      TEXT DEFAULT 'recording',
    creator          TEXT DEFAULT '',
    twitter          TEXT DEFAULT '',
    telegram         TEXT DEFAULT '',
    website          TEXT DEFAULT '',
    initial_sol      REAL DEFAULT 0,
    market_cap_sol0  REAL DEFAULT 0,
    global_fees_sol  REAL DEFAULT 0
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
CREATE INDEX IF NOT EXISTS idx_np_candles_rec_time ON candles(recording_id, time);
";

/// Birth-event metadata captured at spawn time.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BirthMeta {
    #[serde(default)]
    pub creator: String,
    #[serde(default)]
    pub twitter: String,
    #[serde(default)]
    pub telegram: String,
    #[serde(default)]
    pub website: String,
    #[serde(default)]
    pub initial_sol: f64,
    #[serde(default)]
    pub market_cap_sol0: f64,
    #[serde(default)]
    pub global_fees_sol: f64,
    /// Bonding-curve SOL depth at birth (seed candle's `pool_sol`).
    #[serde(default)]
    pub pool_sol: f64,
    /// Approximate USD market cap at creation (seed candle's mcap).
    #[serde(default)]
    pub market_cap_usd: f64,
    /// Birth timestamp (seed candle time).
    #[serde(default)]
    pub first_seen: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NewPairRecording {
    pub id: i64,
    pub mint: String,
    pub token_name: String,
    pub token_symbol: String,
    pub timeframe: String,
    pub started_at: f64,
    pub stopped_at: Option<f64>,
    pub candle_count: i64,
    pub status: String,
    pub creator: String,
    pub twitter: String,
    pub telegram: String,
    pub website: String,
    pub initial_sol: f64,
    pub market_cap_sol0: f64,
    pub global_fees_sol: f64,
}

impl NewPairRecording {
    fn from_row(r: &Row) -> rusqlite::Result<Self> {
        Ok(NewPairRecording {
            id: r.get("id")?,
            mint: r.get("mint")?,
            token_name: r.get::<_, Option<String>>("token_name")?.unwrap_or_default(),
            token_symbol: r.get::<_, Option<String>>("token_symbol")?.unwrap_or_default(),
            timeframe: r.get("timeframe")?,
            started_at: r.get("started_at")?,
            stopped_at: r.get("stopped_at")?,
            candle_count: r.get::<_, Option<i64>>("candle_count")?.unwrap_or(0),
            status: r.get::<_, Option<String>>("status")?.unwrap_or_default(),
            creator: r.get::<_, Option<String>>("creator")?.unwrap_or_default(),
            twitter: r.get::<_, Option<String>>("twitter")?.unwrap_or_default(),
            telegram: r.get::<_, Option<String>>("telegram")?.unwrap_or_default(),
            website: r.get::<_, Option<String>>("website")?.unwrap_or_default(),
            initial_sol: r.get::<_, Option<f64>>("initial_sol")?.unwrap_or(0.0),
            market_cap_sol0: r.get::<_, Option<f64>>("market_cap_sol0")?.unwrap_or(0.0),
            global_fees_sol: r.get::<_, Option<f64>>("global_fees_sol")?.unwrap_or(0.0),
        })
    }
}

/// Repository over `newpairs_data.db` (one connection per operation).
#[derive(Debug, Clone)]
pub struct NewPairsDb {
    path: PathBuf,
}

impl NewPairsDb {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        NewPairsDb { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn init(&self) -> Result<()> {
        let c = rw(&self.path)?;
        c.execute_batch(SCHEMA)?;
        // Migrate DBs created before the fees column existed (no-op when present).
        let _ = c.execute("ALTER TABLE recordings ADD COLUMN global_fees_sol REAL DEFAULT 0", []);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create(
        &self,
        mint: &str,
        timeframe: &str,
        name: &str,
        symbol: &str,
        meta: &BirthMeta,
    ) -> Result<i64> {
        let c = rw(&self.path)?;
        c.execute(
            "INSERT INTO recordings (mint, token_name, token_symbol, timeframe, started_at, creator, twitter, telegram, website, initial_sol, market_cap_sol0, global_fees_sol) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            params![
                mint,
                name,
                symbol,
                timeframe,
                now(),
                meta.creator,
                meta.twitter,
                meta.telegram,
                meta.website,
                meta.initial_sol,
                meta.market_cap_sol0,
                meta.global_fees_sol
            ],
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

    /// Upsert one candle (delete-then-insert; one row per bucket).
    pub fn upsert_candle(&self, id: i64, k: &Candle) -> Result<()> {
        let mut c = rw(&self.path)?;
        let tx = c.transaction()?;
        tx.execute("DELETE FROM candles WHERE recording_id = ? AND time = ?", params![id, k.time])?;
        tx.execute(
            "INSERT INTO candles (recording_id, time, open, high, low, close, volume, buy_volume, sell_volume, pool_sol, market_cap_usd) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            params![
                id,
                k.time,
                k.open,
                k.high,
                k.low,
                k.close,
                k.volume,
                k.buy_volume,
                k.sell_volume,
                k.pool_sol,
                k.market_cap_usd
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn list(&self) -> Result<Vec<NewPairRecording>> {
        let c = ro(&self.path)?;
        let mut st = c.prepare("SELECT * FROM recordings ORDER BY started_at DESC")?;
        let rows = st.query_map([], NewPairRecording::from_row)?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn get(&self, id: i64) -> Result<Option<NewPairRecording>> {
        let c = ro(&self.path)?;
        Ok(c.query_row("SELECT * FROM recordings WHERE id = ?", [id], NewPairRecording::from_row).optional()?)
    }

    /// One candle per time bucket (highest-id row wins), ordered by time.
    pub fn candles(&self, id: i64) -> Result<Vec<Candle>> {
        let c = ro(&self.path)?;
        let mut st = c.prepare(
            "SELECT time, open, high, low, close, volume,
                    COALESCE(buy_volume, 0.0), COALESCE(sell_volume, 0.0),
                    COALESCE(pool_sol, 0.0), COALESCE(market_cap_usd, 0.0)
             FROM candles
             WHERE id IN (SELECT MAX(id) FROM candles WHERE recording_id = ? GROUP BY time)
             ORDER BY time",
        )?;
        let rows = st
            .query_map([id], |r| {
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
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn delete(&self, id: i64) -> Result<()> {
        let c = rw(&self.path)?;
        c.execute("DELETE FROM candles WHERE recording_id = ?", [id])?;
        c.execute("DELETE FROM recordings WHERE id = ?", [id])?;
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
        if !ids.is_empty() {
            let marks = ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
            tx.execute(&format!("DELETE FROM candles WHERE recording_id IN ({marks})"), rusqlite::params_from_iter(ids.iter()))?;
            tx.execute(&format!("DELETE FROM recordings WHERE id IN ({marks})"), rusqlite::params_from_iter(ids.iter()))?;
        }
        tx.commit()?;
        Ok(ids.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let db = NewPairsDb::new(dir.path().join("newpairs_data.db"));
        db.init().unwrap();
        let meta = BirthMeta { creator: "dev1".into(), initial_sol: 0.5, ..BirthMeta::default() };
        let id = db.create("MintA", "1s", "Name", "SYM", &meta).unwrap();
        db.upsert_candle(
            id,
            &Candle { time: 100, open: 1.0, high: 1.2, low: 0.9, close: 1.1, volume: 3.0, ..Candle::default() },
        )
        .unwrap();
        db.upsert_candle(
            id,
            &Candle { time: 100, open: 1.0, high: 1.3, low: 0.9, close: 1.2, volume: 4.0, ..Candle::default() },
        )
        .unwrap();
        let got = db.candles(id).unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].close, 1.2);
        db.stop(id).unwrap();
        let rec = db.get(id).unwrap().unwrap();
        assert_eq!(rec.creator, "dev1");
        assert_eq!(rec.status, "completed");
        assert_eq!(db.cleanup_small(30).unwrap(), 1);
    }
}
