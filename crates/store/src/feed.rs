//! Feed database: discovery/screen events, cached organic-screen profiles,
//! the rug blacklist, tape outcomes of fed mints, and audit rows.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};

use crate::Result;
use crate::conn::{now, ro, rw};

/// Outcome window after a fed event.
pub const OUTCOME_WINDOW_S: f64 = 1800.0;
const OUTCOME_MIN_AGE_S: f64 = OUTCOME_WINDOW_S + 120.0;
const JOIN_SLACK_S: f64 = 600.0;
/// Default freshness of a cached organic-screen profile.
pub const PROFILE_TTL_S: f64 = 600.0;

/// Python-equality for JSON values: numbers compare by value across
/// int/float representations (`22 == 22.0` in Python, unequal as serde
/// `Value`s), recursively through objects/arrays.  Used for profile and
/// reject-memory fingerprints so a shared DB behaves identically after a
/// cross-stack cutover regardless of which side wrote a numeric knob.
pub fn py_value_eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => match (x.as_f64(), y.as_f64(), x.as_i64(), y.as_i64(), x.as_u64(), y.as_u64()) {
            (Some(fx), Some(fy), _, _, _, _) if x.is_f64() || y.is_f64() => fx == fy,
            (_, _, Some(ix), Some(iy), _, _) => ix == iy,
            (_, _, _, _, Some(ux), Some(uy)) => ux == uy,
            _ => x.to_string() == y.to_string(),
        },
        (Value::Array(xs), Value::Array(ys)) => xs.len() == ys.len() && xs.iter().zip(ys).all(|(u, v)| py_value_eq(u, v)),
        (Value::Object(xs), Value::Object(ys)) => {
            xs.len() == ys.len()
                && xs.iter().all(|(k, v)| ys.get(k).is_some_and(|w| py_value_eq(v, w)))
        }
        _ => a == b,
    }
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS feed_events (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    ts          REAL NOT NULL,
    mint        TEXT NOT NULL,
    source      TEXT NOT NULL,
    decision    TEXT NOT NULL,
    reason      TEXT DEFAULT '',
    symbol      TEXT DEFAULT '',
    market_cap  REAL DEFAULT 0,
    risk_score  REAL DEFAULT 0,
    vector_json TEXT DEFAULT '{}'
);
CREATE INDEX IF NOT EXISTS idx_feed_events_mint_ts ON feed_events(mint, ts);
CREATE INDEX IF NOT EXISTS idx_feed_events_decision ON feed_events(decision);
CREATE TABLE IF NOT EXISTS feed_outcomes (
    mint                   TEXT NOT NULL,
    event_ts               REAL NOT NULL,
    recording_id           INTEGER,
    computed_at            REAL,
    candle_count_window    INTEGER DEFAULT 0,
    max_drawdown_pct_30m   REAL,
    max_1s_dump_pct        REAL,
    price_death            INTEGER DEFAULT 0,
    forward_return_pct_30m REAL,
    PRIMARY KEY (mint, event_ts)
);
CREATE TABLE IF NOT EXISTS feed_calibration_audit (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    ts           REAL NOT NULL,
    kind         TEXT NOT NULL,
    payload_json TEXT DEFAULT '{}'
);
CREATE TABLE IF NOT EXISTS autofeed_decisions (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    ts          REAL NOT NULL,
    mint        TEXT NOT NULL,
    symbol      TEXT DEFAULT '',
    verdict     TEXT NOT NULL,
    mode        TEXT DEFAULT '',
    reasons     TEXT DEFAULT '',
    metrics_json TEXT DEFAULT '{}',
    error       TEXT DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_afd_ts ON autofeed_decisions(ts);
CREATE INDEX IF NOT EXISTS idx_afd_mint ON autofeed_decisions(mint);
CREATE TABLE IF NOT EXISTS organic_profiles (
    mint          TEXT PRIMARY KEY,
    fetched_at    REAL NOT NULL,
    source        TEXT DEFAULT '',
    verdict       TEXT DEFAULT '',
    risk_score    REAL DEFAULT 0,
    reasons_json  TEXT DEFAULT '[]',
    metrics_json  TEXT DEFAULT '{}',
    payload_json  TEXT DEFAULT '{}',
    params_json   TEXT DEFAULT '{}'
);
CREATE INDEX IF NOT EXISTS idx_organic_profiles_fetched ON organic_profiles(fetched_at);
CREATE TABLE IF NOT EXISTS rug_blacklist (
    kind         TEXT NOT NULL,
    key          TEXT NOT NULL,
    mint         TEXT DEFAULT '',
    ts           REAL NOT NULL,
    reason       TEXT DEFAULT '',
    PRIMARY KEY (kind, key)
);
";

/// A feed event as written by discovery and the autofeed screen.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct FeedEvent {
    pub mint: String,
    pub source: String,
    pub decision: String,
    pub reason: String,
    pub symbol: String,
    pub market_cap: f64,
    pub risk_score: f64,
    pub vector: Value,
}

/// A cached organic-screen verdict.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Profile {
    pub mint: String,
    pub fetched_at: f64,
    pub source: String,
    pub verdict: String,
    pub risk_score: f64,
    pub reasons: Value,
    pub metrics: Value,
    pub payload: Value,
    pub params: Value,
}

/// The last durable screen reject for a mint.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ScreenReject {
    pub mint: String,
    pub ts: f64,
    pub reasons: Vec<String>,
    pub risk_score: f64,
    pub screen_params: Value,
}

#[derive(Debug, Clone)]
pub struct FeedDb {
    path: PathBuf,
}

fn parse(s: Option<String>, default: Value) -> Value {
    s.and_then(|s| serde_json::from_str(&s).ok()).unwrap_or(default)
}

impl FeedDb {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        FeedDb { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn init(&self) -> Result<()> {
        let c = rw(&self.path)?;
        c.execute_batch(SCHEMA)?;
        // `params_json` arrived after the first organic_profiles schema.
        let _ = c.execute("ALTER TABLE organic_profiles ADD COLUMN params_json TEXT DEFAULT '{}'", []);
        Ok(())
    }

    pub fn record_event(&self, e: &FeedEvent, ts: Option<f64>) -> Result<()> {
        let c = rw(&self.path)?;
        let vector = if e.vector.is_null() { "{}".to_string() } else { serde_json::to_string(&e.vector)? };
        c.execute(
            "INSERT INTO feed_events (ts, mint, source, decision, reason, symbol, market_cap, risk_score, vector_json)
             VALUES (?,?,?,?,?,?,?,?,?)",
            params![
                ts.unwrap_or_else(now),
                e.mint,
                e.source,
                e.decision,
                e.reason,
                e.symbol,
                e.market_cap,
                e.risk_score,
                vector
            ],
        )?;
        Ok(())
    }

    pub fn record_profile(&self, p: &Profile) -> Result<()> {
        let c = rw(&self.path)?;
        c.execute(
            "INSERT OR REPLACE INTO organic_profiles (mint, fetched_at, source, verdict, risk_score, reasons_json,
             metrics_json, payload_json, params_json) VALUES (?,?,?,?,?,?,?,?,?)",
            params![
                p.mint,
                p.fetched_at,
                p.source,
                p.verdict,
                p.risk_score,
                serde_json::to_string(&p.reasons)?,
                serde_json::to_string(&p.metrics)?,
                serde_json::to_string(&p.payload)?,
                serde_json::to_string(&p.params)?
            ],
        )?;
        Ok(())
    }

    /// A profile fresher than `ttl_s`, screened under exactly `params`
    /// (when given).
    pub fn load_profile(&self, mint: &str, ttl_s: f64, params: Option<&Value>) -> Option<Profile> {
        let c = ro(&self.path).ok()?;
        let p = c
            .query_row(
                "SELECT mint, fetched_at, source, verdict, risk_score, reasons_json, metrics_json, payload_json,
                        params_json FROM organic_profiles WHERE mint = ?",
                [mint],
                |r| {
                    Ok(Profile {
                        mint: r.get(0)?,
                        fetched_at: r.get(1)?,
                        source: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                        verdict: r.get::<_, Option<String>>(3)?.unwrap_or_default(),
                        risk_score: r.get::<_, Option<f64>>(4)?.unwrap_or(0.0),
                        reasons: parse(r.get(5)?, json!([])),
                        metrics: parse(r.get(6)?, json!({})),
                        payload: parse(r.get(7)?, json!({})),
                        params: parse(r.get(8)?, json!({})),
                    })
                },
            )
            .optional()
            .ok()??;
        if now() - p.fetched_at > ttl_s || params.is_some_and(|want| !py_value_eq(want, &p.params)) {
            return None;
        }
        Some(p)
    }

    /// Most recent durable autofeed screen reject since `since_ts`
    /// (tape-integrity and echo rejects are not screen verdicts).
    pub fn recent_screen_reject(&self, mint: &str, since_ts: f64, params: Option<&Value>) -> Option<ScreenReject> {
        let c = ro(&self.path).ok()?;
        let mut st = c
            .prepare(
                "SELECT ts, reason, risk_score, vector_json FROM feed_events
                 WHERE mint = ? AND source = 'autofeed' AND decision = 'rejected' AND ts >= ?
                 ORDER BY ts DESC LIMIT 50",
            )
            .ok()?;
        let rows = st
            .query_map(params![mint, since_ts], |r| {
                Ok((
                    r.get::<_, f64>(0)?,
                    r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                    r.get::<_, Option<f64>>(2)?.unwrap_or(0.0),
                    r.get::<_, Option<String>>(3)?,
                ))
            })
            .ok()?;
        for (ts, reason, risk, vector) in rows.flatten() {
            if reason.starts_with("tape:") || reason.starts_with("prior_screen_reject") {
                continue;
            }
            let vector = parse(vector, json!({}));
            let Some(obj) = vector.as_object().filter(|o| o.contains_key("screen")) else { continue };
            let stored = obj.get("screen_params").filter(|v| v.is_object()).cloned();
            if let (Some(want), Some(s)) = (params, stored.as_ref())
                && s.as_object().is_some_and(|o| !o.is_empty())
                && !py_value_eq(s, want)
            {
                continue;
            }
            return Some(ScreenReject {
                mint: mint.to_string(),
                ts,
                reasons: reason.split(',').filter(|r| !r.is_empty()).map(str::to_string).collect(),
                risk_score: risk,
                screen_params: stored.unwrap_or_else(|| json!({})),
            });
        }
        None
    }

    pub fn blacklist_add(&self, kind: &str, key: &str, mint: &str, reason: &str) -> Result<()> {
        let c = rw(&self.path)?;
        c.execute(
            "INSERT OR REPLACE INTO rug_blacklist (kind, key, mint, ts, reason) VALUES (?,?,?,?,?)",
            params![kind, key, mint, now(), reason],
        )?;
        Ok(())
    }

    /// `{"creator": {...}, "mint": {...}}`.
    pub fn blacklist_all(&self) -> BTreeMap<String, BTreeSet<String>> {
        let mut out: BTreeMap<String, BTreeSet<String>> =
            [("creator".to_string(), BTreeSet::new()), ("mint".to_string(), BTreeSet::new())].into();
        let Ok(c) = ro(&self.path) else { return out };
        let Ok(mut st) = c.prepare("SELECT kind, key FROM rug_blacklist") else { return out };
        if let Ok(rows) = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))) {
            for (k, v) in rows.flatten() {
                if let Some(set) = out.get_mut(&k) {
                    set.insert(v);
                }
            }
        }
        out
    }

    pub fn audit(&self, kind: &str, payload: &Value) -> Result<()> {
        let c = rw(&self.path)?;
        c.execute(
            "INSERT INTO feed_calibration_audit (ts, kind, payload_json) VALUES (?,?,?)",
            params![now(), kind, serde_json::to_string(payload)?],
        )?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_autofeed_decision(
        &self,
        mint: &str,
        symbol: &str,
        verdict: &str,
        mode: &str,
        reasons: &str,
        metrics: &Value,
        error: &str,
    ) -> Result<()> {
        let c = rw(&self.path)?;
        c.execute(
            "INSERT INTO autofeed_decisions (ts, mint, symbol, verdict, mode, reasons, metrics_json, error)
             VALUES (?,?,?,?,?,?,?,?)",
            params![now(), mint, symbol, verdict, mode, reasons, serde_json::to_string(metrics)?, error],
        )?;
        Ok(())
    }

    fn record_outcome(&self, mint: &str, event_ts: f64, rec: Option<i64>, m: &Outcome) -> Result<()> {
        let c = rw(&self.path)?;
        c.execute(
            "INSERT OR REPLACE INTO feed_outcomes (mint, event_ts, recording_id, computed_at, candle_count_window,
             max_drawdown_pct_30m, max_1s_dump_pct, price_death, forward_return_pct_30m) VALUES (?,?,?,?,?,?,?,?,?)",
            params![
                mint,
                event_ts,
                rec,
                now(),
                m.candle_count_window,
                m.max_drawdown_pct_30m,
                m.max_1s_dump_pct,
                i64::from(m.price_death),
                m.forward_return_pct_30m
            ],
        )?;
        Ok(())
    }

    /// Compute tape outcomes for fed events old enough to have a full
    /// window, joining each to its recording in `recordings_db`.
    pub fn run_outcome_reaper(&self, recordings_db: &Path, limit: i64) -> Result<usize> {
        let due: Vec<(String, f64)> = {
            let c = ro(&self.path)?;
            let mut st = c.prepare(
                "SELECT e.mint, e.ts FROM feed_events e LEFT JOIN feed_outcomes o
                   ON o.mint = e.mint AND o.event_ts = e.ts
                 WHERE e.decision = 'fed' AND o.mint IS NULL AND e.ts <= ? ORDER BY e.ts ASC LIMIT ?",
            )?;
            st.query_map(params![now() - OUTCOME_MIN_AGE_S, limit], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?
        };
        let rc = ro(recordings_db)?;
        let mut computed = 0;
        for (mint, ts) in due {
            let rec: Option<(i64, String, Option<f64>)> = rc
                .query_row(
                    "SELECT id, COALESCE(status, ''), stopped_at FROM recordings
                     WHERE mint = ? AND started_at <= ? AND started_at >= ? ORDER BY started_at DESC LIMIT 1",
                    params![mint, ts + JOIN_SLACK_S, ts - JOIN_SLACK_S],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;
            let Some((rec_id, status, stopped_at)) = rec else {
                self.record_outcome(&mint, ts, None, &Outcome::default())?;
                continue;
            };
            let mut st = rc.prepare(
                "SELECT time, open, high, low, close, COALESCE(volume, 0) FROM candles WHERE recording_id = ? ORDER BY time ASC",
            )?;
            let candles: Vec<[f64; 6]> = st
                .query_map([rec_id], |r| {
                    Ok([r.get::<_, i64>(0)? as f64, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?])
                })?
                .collect::<rusqlite::Result<_>>()?;
            let Some(last) = candles.last() else { continue };
            let terminal = status == "completed" || stopped_at.is_some();
            if last[0] < ts + OUTCOME_WINDOW_S && !terminal {
                continue;
            }
            self.record_outcome(&mint, ts, Some(rec_id), &compute_tape_outcome(&candles, ts))?;
            computed += 1;
        }
        Ok(computed)
    }

    pub fn stats(&self) -> Value {
        let run = || -> Result<Value> {
            let c = ro(&self.path)?;
            let one = |sql: &str| -> Result<Option<f64>> { Ok(c.query_row(sql, [], |r| r.get::<_, Option<f64>>(0))?) };
            Ok(json!({
                "events": one("SELECT COUNT(*) FROM feed_events")?.unwrap_or(0.0) as i64,
                "events_fed": one("SELECT SUM(CASE WHEN decision='fed' THEN 1 ELSE 0 END) FROM feed_events")?.unwrap_or(0.0) as i64,
                "outcomes": one("SELECT COUNT(*) FROM feed_outcomes")?.unwrap_or(0.0) as i64,
                "fed_with_outcome": one("SELECT COUNT(*) FROM feed_events e JOIN feed_outcomes o ON o.mint = e.mint AND o.event_ts = e.ts WHERE e.decision='fed'")?.unwrap_or(0.0) as i64,
                "profiles": one("SELECT COUNT(*) FROM organic_profiles")?.unwrap_or(0.0) as i64,
                "profiles_rejected": one("SELECT COUNT(*) FROM organic_profiles WHERE verdict='reject'")?.unwrap_or(0.0) as i64,
                "last_event_ts": one("SELECT MAX(ts) FROM feed_events")?,
                "db": self.path.display().to_string(),
            }))
        };
        run().unwrap_or_else(|e| json!({"error": e.to_string(), "db": self.path.display().to_string()}))
    }
}

/// Forward-tape outcome of one fed event.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize)]
pub struct Outcome {
    pub candle_count_window: i64,
    pub max_drawdown_pct_30m: Option<f64>,
    pub max_1s_dump_pct: Option<f64>,
    pub price_death: bool,
    pub forward_return_pct_30m: Option<f64>,
}

fn round2(v: f64) -> f64 {
    domain::numeric::py_round(v, 2)
}

/// Candles are `[time, open, high, low, close, volume]`.
pub fn compute_tape_outcome(candles: &[[f64; 6]], event_ts: f64) -> Outcome {
    let window: Vec<&[f64; 6]> =
        candles.iter().filter(|c| c[0] >= event_ts && c[0] <= event_ts + OUTCOME_WINDOW_S).collect();
    let mut out = Outcome { candle_count_window: window.len() as i64, ..Outcome::default() };
    let Some(first) = window.first() else { return out };
    let base = first[1];
    if base <= 0.0 {
        return out;
    }
    let min_low = window.iter().map(|c| c[3]).filter(|l| *l > 0.0).fold(f64::INFINITY, f64::min);
    if min_low.is_finite() {
        out.max_drawdown_pct_30m = Some(round2((min_low / base - 1.0) * 100.0));
    }
    let (mut worst, mut streak, mut max_flat) = (None::<f64>, 0, 0);
    for c in &window {
        let (o, cl) = (c[1], c[4]);
        if o > 0.0 && cl > 0.0 {
            let chg = (cl / o - 1.0) * 100.0;
            worst = Some(worst.map_or(chg, |w| w.min(chg)));
        }
        if o > 0.0 && (cl - o).abs() / o <= 1e-9 && c[5] == 0.0 {
            streak += 1;
            max_flat = max_flat.max(streak);
        } else {
            streak = 0;
        }
    }
    out.max_1s_dump_pct = worst.map(round2);
    out.price_death = max_flat >= 60;
    let last = window[window.len() - 1][4];
    if last > 0.0 {
        out.forward_return_pct_30m = Some(round2((last / base - 1.0) * 100.0));
    }
    out
}

#[cfg(test)]
mod py_value_eq_tests {
    use super::py_value_eq;
    use serde_json::json;

    #[test]
    fn numbers_compare_by_value() {
        assert!(py_value_eq(&json!(22), &json!(22.0)));
        assert!(py_value_eq(&json!(22.0), &json!(22)));
        assert!(py_value_eq(&json!({"a": 22, "b": [1, 2.5]}), &json!({"b": [1.0, 2.5], "a": 22.0})));
        assert!(!py_value_eq(&json!(22), &json!(23)));
        assert!(!py_value_eq(&json!(22), &json!(22.5)));
        assert!(!py_value_eq(&json!({"a": 1}), &json!({"a": 1, "b": 2})));
        assert!(py_value_eq(&json!(true), &json!(true)));
        assert!(!py_value_eq(&json!(1), &json!(true)));
    }
}
