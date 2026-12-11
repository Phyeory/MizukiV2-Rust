//! Saved backtest runs (`backtest_data.db`).

use std::path::{Path, PathBuf};

use rusqlite::{OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::Result;
use crate::conn::{now, ro, rw};

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS backtests (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    recording_id    INTEGER NOT NULL,
    mint            TEXT NOT NULL,
    token_name      TEXT DEFAULT '',
    token_symbol    TEXT DEFAULT '',
    timeframe       TEXT NOT NULL,
    engine_params   TEXT DEFAULT '{}',
    created_at      REAL NOT NULL,
    total_trades    INTEGER DEFAULT 0,
    win_rate        REAL DEFAULT 0,
    total_pnl       REAL DEFAULT 0,
    max_drawdown    REAL DEFAULT 0,
    final_balance   REAL DEFAULT 1.0,
    summary_json    TEXT DEFAULT '{}',
    batch_id        TEXT,
    recordings_db   TEXT DEFAULT 'main'
);
CREATE TABLE IF NOT EXISTS backtest_candles (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    backtest_id   INTEGER NOT NULL,
    time          INTEGER NOT NULL,
    open          REAL NOT NULL,
    high          REAL NOT NULL,
    low           REAL NOT NULL,
    close         REAL NOT NULL,
    volume        REAL DEFAULT 0,
    regime        TEXT DEFAULT 'idle',
    direction     TEXT DEFAULT 'none',
    signal        TEXT DEFAULT 'none',
    signal_strength REAL DEFAULT 0,
    ema_fast      REAL,
    ema_slow      REAL,
    atr           REAL,
    roc           REAL,
    confidence    REAL DEFAULT 0,
    trade_action  TEXT,
    trade_label   TEXT,
    balance       REAL,
    unrealized_pnl REAL DEFAULT 0,
    FOREIGN KEY (backtest_id) REFERENCES backtests(id) ON DELETE CASCADE
);
CREATE TABLE IF NOT EXISTS backtest_trades (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    backtest_id   INTEGER NOT NULL,
    entry_time    INTEGER,
    entry_price   REAL,
    exit_time     INTEGER,
    exit_price    REAL,
    size_sol      REAL,
    pnl_sol       REAL DEFAULT 0,
    pnl_pct       REAL DEFAULT 0,
    entry_reason  TEXT DEFAULT '',
    exit_reason   TEXT DEFAULT '',
    fees_paid     REAL DEFAULT 0,
    slippage_cost REAL DEFAULT 0,
    entry_params  TEXT DEFAULT '{}',
    exit_params   TEXT DEFAULT '{}',
    FOREIGN KEY (backtest_id) REFERENCES backtests(id) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS idx_bt_candles ON backtest_candles(backtest_id, time);
CREATE INDEX IF NOT EXISTS idx_bt_trades  ON backtest_trades(backtest_id);
";

/// Per-candle chart row of a backtest (closing state of each candle).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CandleResult {
    pub time: i64,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
    pub volume: f64,
    pub regime: String,
    pub direction: String,
    pub signal: String,
    pub signal_strength: f64,
    pub ema_fast: Option<f64>,
    pub ema_slow: Option<f64>,
    pub atr: Option<f64>,
    pub roc: Option<f64>,
    pub confidence: f64,
    pub trade_action: Option<String>,
    pub trade_label: Option<String>,
    pub balance: Option<f64>,
    pub unrealized_pnl: f64,
}

/// A trade as stored (snapshots are opaque JSON).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StoredTrade {
    pub entry_time: Option<i64>,
    pub entry_price: Option<f64>,
    pub exit_time: Option<i64>,
    pub exit_price: Option<f64>,
    pub size_sol: f64,
    pub pnl_sol: f64,
    pub pnl_pct: f64,
    pub entry_reason: String,
    pub exit_reason: String,
    pub fees_paid: f64,
    pub slippage_cost: f64,
    pub entry_params: Value,
    pub exit_params: Value,
}

/// Everything needed to save one run.
#[derive(Debug, Clone)]
pub struct NewBacktest<'a> {
    pub recording_id: i64,
    pub mint: &'a str,
    pub token_name: &'a str,
    pub token_symbol: &'a str,
    pub timeframe: &'a str,
    pub engine_params: &'a Value,
    /// The forward tester's stats object.
    pub stats: &'a Value,
    pub candles: &'a [CandleResult],
    pub trades: &'a [StoredTrade],
    pub batch_id: Option<&'a str>,
    pub recordings_db: &'a str,
}

/// A saved run's header row (JSON columns decoded).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BacktestRow {
    pub id: i64,
    pub recording_id: i64,
    pub mint: String,
    pub token_name: String,
    pub token_symbol: String,
    pub timeframe: String,
    pub engine_params: Value,
    pub created_at: f64,
    pub total_trades: i64,
    pub win_rate: f64,
    pub total_pnl: f64,
    pub max_drawdown: f64,
    pub final_balance: f64,
    pub summary_json: Value,
    pub batch_id: Option<String>,
    pub recordings_db: Option<String>,
}

fn json_col(r: &Row, name: &str) -> rusqlite::Result<Value> {
    let s: Option<String> = r.get(name)?;
    Ok(s.and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_else(|| json!({})))
}

impl BacktestRow {
    fn from_row(r: &Row) -> rusqlite::Result<Self> {
        Ok(BacktestRow {
            id: r.get("id")?,
            recording_id: r.get("recording_id")?,
            mint: r.get("mint")?,
            token_name: r.get::<_, Option<String>>("token_name")?.unwrap_or_default(),
            token_symbol: r.get::<_, Option<String>>("token_symbol")?.unwrap_or_default(),
            timeframe: r.get("timeframe")?,
            engine_params: json_col(r, "engine_params")?,
            created_at: r.get("created_at")?,
            total_trades: r.get::<_, Option<i64>>("total_trades")?.unwrap_or(0),
            win_rate: r.get::<_, Option<f64>>("win_rate")?.unwrap_or(0.0),
            total_pnl: r.get::<_, Option<f64>>("total_pnl")?.unwrap_or(0.0),
            max_drawdown: r.get::<_, Option<f64>>("max_drawdown")?.unwrap_or(0.0),
            final_balance: r.get::<_, Option<f64>>("final_balance")?.unwrap_or(1.0),
            summary_json: json_col(r, "summary_json")?,
            batch_id: r.get("batch_id")?,
            recordings_db: r.get("recordings_db")?,
        })
    }
}

#[derive(Debug, Clone)]
pub struct BacktestDb {
    path: PathBuf,
}

impl BacktestDb {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        BacktestDb { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn init(&self) -> Result<()> {
        let c = rw(&self.path)?;
        c.execute_batch(SCHEMA)?;
        let _ = c.execute("ALTER TABLE backtests ADD COLUMN recordings_db TEXT DEFAULT 'main'", []);
        Ok(())
    }

    pub fn create(&self, b: &NewBacktest) -> Result<i64> {
        let mut c = rw(&self.path)?;
        let tx = c.transaction()?;
        let s = |k: &str, d: f64| b.stats.get(k).and_then(Value::as_f64).unwrap_or(d);
        tx.execute(
            "INSERT INTO backtests (recording_id, mint, token_name, token_symbol, timeframe, engine_params, created_at,
             total_trades, win_rate, total_pnl, max_drawdown, final_balance, summary_json, batch_id, recordings_db)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            params![
                b.recording_id,
                b.mint,
                b.token_name,
                b.token_symbol,
                b.timeframe,
                serde_json::to_string(b.engine_params)?,
                now(),
                s("total_trades", 0.0) as i64,
                s("win_rate", 0.0),
                s("total_pnl_sol", 0.0),
                s("max_drawdown_pct", 0.0),
                s("current_balance", 1.0),
                serde_json::to_string(b.stats)?,
                b.batch_id,
                b.recordings_db
            ],
        )?;
        let id = tx.last_insert_rowid();
        {
            let mut st = tx.prepare(
                "INSERT INTO backtest_candles (backtest_id, time, open, high, low, close, volume, regime, direction, signal,
                 signal_strength, ema_fast, ema_slow, atr, roc, confidence, trade_action, trade_label, balance, unrealized_pnl)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )?;
            for r in b.candles {
                st.execute(params![
                    id,
                    r.time,
                    r.open,
                    r.high,
                    r.low,
                    r.close,
                    r.volume,
                    r.regime,
                    r.direction,
                    r.signal,
                    r.signal_strength,
                    r.ema_fast,
                    r.ema_slow,
                    r.atr,
                    r.roc,
                    r.confidence,
                    r.trade_action,
                    r.trade_label,
                    r.balance,
                    r.unrealized_pnl
                ])?;
            }
            let mut st = tx.prepare(
                "INSERT INTO backtest_trades (backtest_id, entry_time, entry_price, exit_time, exit_price, size_sol, pnl_sol,
                 pnl_pct, entry_reason, exit_reason, fees_paid, slippage_cost, entry_params, exit_params)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )?;
            for t in b.trades {
                st.execute(params![
                    id,
                    t.entry_time,
                    t.entry_price,
                    t.exit_time,
                    t.exit_price,
                    t.size_sol,
                    t.pnl_sol,
                    t.pnl_pct,
                    t.entry_reason,
                    t.exit_reason,
                    t.fees_paid,
                    t.slippage_cost,
                    serde_json::to_string(&t.entry_params)?,
                    serde_json::to_string(&t.exit_params)?
                ])?;
            }
        }
        tx.commit()?;
        Ok(id)
    }

    pub fn list(&self) -> Result<Vec<BacktestRow>> {
        let c = ro(&self.path)?;
        let mut st = c.prepare("SELECT * FROM backtests ORDER BY created_at DESC")?;
        Ok(st.query_map([], BacktestRow::from_row)?.collect::<rusqlite::Result<_>>()?)
    }

    /// Header plus `candles` and `trades`, as the old API returned it.
    pub fn get(&self, id: i64) -> Result<Option<Value>> {
        let c = ro(&self.path)?;
        let Some(head) = c.query_row("SELECT * FROM backtests WHERE id = ?", [id], BacktestRow::from_row).optional()?
        else {
            return Ok(None);
        };
        let mut out = serde_json::to_value(&head)?;
        let mut st = c.prepare("SELECT * FROM backtest_candles WHERE backtest_id = ? ORDER BY time")?;
        let candles: Vec<Value> = st.query_map([id], row_to_json)?.collect::<rusqlite::Result<_>>()?;
        let mut st = c.prepare("SELECT * FROM backtest_trades WHERE backtest_id = ? ORDER BY entry_time")?;
        let trades: Vec<Value> = st
            .query_map([id], row_to_json)?
            .map(|r| {
                r.map(|mut t| {
                    for k in ["entry_params", "exit_params"] {
                        let decoded = t.get(k).and_then(Value::as_str).and_then(|s| serde_json::from_str(s).ok());
                        t[k] = decoded.unwrap_or_else(|| json!({}));
                    }
                    t
                })
            })
            .collect::<rusqlite::Result<_>>()?;
        out["candles"] = Value::Array(candles);
        out["trades"] = Value::Array(trades);
        Ok(Some(out))
    }

    pub fn delete(&self, id: i64) -> Result<()> {
        let c = rw(&self.path)?;
        c.execute("DELETE FROM backtest_candles WHERE backtest_id = ?", [id])?;
        c.execute("DELETE FROM backtest_trades WHERE backtest_id = ?", [id])?;
        c.execute("DELETE FROM backtests WHERE id = ?", [id])?;
        Ok(())
    }

    pub fn delete_batch(&self, batch_id: &str) -> Result<()> {
        let c = rw(&self.path)?;
        let sub = "(SELECT id FROM backtests WHERE batch_id = ?)";
        c.execute(&format!("DELETE FROM backtest_candles WHERE backtest_id IN {sub}"), [batch_id])?;
        c.execute(&format!("DELETE FROM backtest_trades WHERE backtest_id IN {sub}"), [batch_id])?;
        c.execute("DELETE FROM backtests WHERE batch_id = ?", [batch_id])?;
        Ok(())
    }

    pub fn delete_all(&self) -> Result<()> {
        let c = rw(&self.path)?;
        c.execute_batch("DELETE FROM backtest_candles; DELETE FROM backtest_trades; DELETE FROM backtests;")?;
        Ok(())
    }
}

/// A row as a JSON object keyed by column name.
fn row_to_json(r: &Row) -> rusqlite::Result<Value> {
    let stmt = r.as_ref();
    let mut m = serde_json::Map::new();
    for i in 0..stmt.column_count() {
        let name = stmt.column_name(i)?.to_string();
        let v = match r.get_ref(i)? {
            rusqlite::types::ValueRef::Null => Value::Null,
            rusqlite::types::ValueRef::Integer(n) => json!(n),
            rusqlite::types::ValueRef::Real(f) => json!(f),
            rusqlite::types::ValueRef::Text(t) => json!(String::from_utf8_lossy(t)),
            rusqlite::types::ValueRef::Blob(_) => Value::Null,
        };
        m.insert(name, v);
    }
    Ok(Value::Object(m))
}
