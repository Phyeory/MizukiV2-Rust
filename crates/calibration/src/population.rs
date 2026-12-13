//! Population and same-mint calibration layers.

use std::collections::BTreeMap;
use std::path::PathBuf;

use engine_v2::estimate::{self, Overrides, Stats, Tape};
use rusqlite::{Connection, OpenFlags, params};

use crate::CalibrationError;

/// Newest completed recordings pooled for population medians.
pub const N_POPULATION_RECS: usize = 50;
/// Fewer usable recordings than this falls back to defaults.
pub const MIN_RECS_REQUIRED: usize = 10;
/// Same-mint candles kept (newest).
const MAX_MINT_CANDLES: usize = 86_400;

/// The two recording corpora pooled by `pool_all`.
#[derive(Debug, Clone)]
pub struct Corpora {
    pub unseen: PathBuf,
    pub original: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PopulationSource {
    /// Both corpora.
    PoolAll,
    /// Only the recording's own database.
    Selected,
}

impl PopulationSource {
    pub fn parse(s: &str) -> Result<Self, CalibrationError> {
        match s {
            "pool_all" => Ok(Self::PoolAll),
            "selected" => Ok(Self::Selected),
            other => Err(CalibrationError::UnknownSource(other.to_string())),
        }
    }
}

fn open(path: &std::path::Path) -> Option<Connection> {
    if !path.exists() {
        return None;
    }
    Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX).ok()
}

/// Rows `[open, high, low, close, volume, buy, sell, pool]` → estimator tape.
fn tape(rows: &[[f64; 8]]) -> Tape {
    Tape {
        close: rows.iter().map(|r| r[3]).collect(),
        volume: rows.iter().map(|r| r[4]).collect(),
        buy_volume: rows.iter().map(|r| r[5]).collect(),
        sell_volume: rows.iter().map(|r| r[6]).collect(),
        pool_sol: rows.iter().map(|r| r[7]).collect(),
    }
}

/// A row with any NULL numeric column (the reference rejected the whole
/// population in that case).
fn row8(r: &rusqlite::Row, from: usize) -> rusqlite::Result<Option<[f64; 8]>> {
    let mut out = [0.0; 8];
    for (i, slot) in out.iter_mut().enumerate() {
        match r.get::<_, Option<f64>>(from + i)? {
            Some(v) => *slot = v,
            None => return Ok(None),
        }
    }
    Ok(Some(out))
}

struct Candidate {
    corpus: &'static str,
    id: i64,
    started_at: f64,
    duration_s: f64,
}

/// Population medians from the newest completed recordings that ended
/// before `before_unix`; the five always-explicit knobs come back on every
/// path (they alone mean "defaults").
pub fn calibrate_from_population(
    db_path: &std::path::Path,
    corpora: &Corpora,
    before_unix: f64,
    tau_vr: bool,
    tau_scale: f64,
    source: PopulationSource,
) -> Overrides {
    let fallback: Overrides = crate::ALWAYS_EXPLICIT.into_iter().collect();
    let before = before_unix.floor();
    let dbs: Vec<(&'static str, PathBuf)> = match source {
        PopulationSource::Selected => vec![("selected", db_path.to_path_buf())],
        PopulationSource::PoolAll => vec![("unseen", corpora.unseen.clone()), ("original", corpora.original.clone())],
    };
    let mut cands = Vec::new();
    for (corpus, path) in &dbs {
        let Some(c) = open(path) else { continue };
        let Ok(mut st) = c.prepare(
            "SELECT id, started_at, stopped_at FROM recordings
             WHERE status='completed' AND stopped_at IS NOT NULL AND stopped_at <= ?
               AND started_at < ? AND started_at > 0
             ORDER BY started_at DESC LIMIT ?",
        ) else {
            return fallback;
        };
        let rows = st.query_map(params![before, before, N_POPULATION_RECS as i64], |r| {
            let started: f64 = r.get(1)?;
            let stopped: Option<f64> = r.get(2)?;
            Ok(Candidate {
                corpus,
                id: r.get(0)?,
                started_at: started,
                duration_s: (stopped.unwrap_or(0.0) - started).max(0.0),
            })
        });
        match rows {
            Ok(rows) => cands.extend(rows.flatten()),
            Err(_) => return fallback,
        }
    }
    cands.sort_by(|a, b| b.started_at.total_cmp(&a.started_at).then(a.corpus.cmp(b.corpus)).then(a.id.cmp(&b.id)));
    cands.truncate(N_POPULATION_RECS);
    if cands.len() < MIN_RECS_REQUIRED {
        return fallback;
    }

    let mut stats: Vec<Stats> = Vec::new();
    for (corpus, path) in &dbs {
        let ids: Vec<&Candidate> = cands.iter().filter(|c| c.corpus == *corpus).collect();
        if ids.is_empty() {
            continue;
        }
        let Some(c) = open(path) else { return fallback };
        let ph = vec!["?"; ids.len()].join(",");
        let sql = format!(
            "SELECT recording_id, open, high, low, close, volume, buy_volume, sell_volume, pool_sol FROM candles
             WHERE recording_id IN ({ph}) AND time < ? AND close > 0 AND open > 0 ORDER BY recording_id, rowid"
        );
        let mut args: Vec<rusqlite::types::Value> = ids.iter().map(|c| c.id.into()).collect();
        args.push(before.into());
        let Ok(mut st) = c.prepare(&sql) else { return fallback };
        let Ok(rows) = st.query_map(rusqlite::params_from_iter(args), |r| Ok((r.get::<_, i64>(0)?, row8(r, 1)?)))
        else {
            return fallback;
        };
        let mut by_rec: BTreeMap<i64, Vec<[f64; 8]>> = BTreeMap::new();
        for row in rows {
            match row {
                Ok((id, Some(v))) => by_rec.entry(id).or_default().push(v),
                _ => return fallback,
            }
        }
        for (id, rows) in by_rec {
            let dur = ids.iter().find(|c| c.id == id).map_or(0.0, |c| c.duration_s);
            if let Some(s) = estimate::tape_stats(&tape(&rows), dur) {
                stats.push(s);
            }
        }
    }
    if stats.len() < MIN_RECS_REQUIRED {
        return fallback;
    }
    let mut out = estimate::to_overrides(&estimate::aggregate(&stats), tau_vr, tau_scale);
    out.extend(fallback);
    out
}

/// Same-mint calibration from the mint's recorded candles and chain-fetched
/// history inside `[ceil(start - lookback), floor(start))`; empty when
/// fewer than `max(min_candles, 20)` buckets exist.
pub fn calibrate_from_mint_history(
    db_path: &std::path::Path,
    mint: &str,
    started_at: f64,
    lookback_seconds: f64,
    tau_vr: bool,
    tau_scale: f64,
    min_candles: usize,
) -> Overrides {
    if mint.is_empty() || !lookback_seconds.is_finite() || lookback_seconds <= 0.0 {
        return Overrides::new();
    }
    let Some(c) = open(db_path) else { return Overrides::new() };
    let before = started_at.floor();
    let lower = (started_at - lookback_seconds).ceil();
    let mut merged: BTreeMap<i64, [f64; 8]> = BTreeMap::new();
    let recorded = c
        .prepare(
            "SELECT c.time, c.open, c.high, c.low, c.close, c.volume, c.buy_volume, c.sell_volume, c.pool_sol
             FROM candles c JOIN recordings r ON r.id = c.recording_id
             WHERE r.mint = ? AND r.started_at > 0 AND r.started_at < ? AND c.time >= ? AND c.time < ?
               AND c.close > 0 AND c.open > 0 ORDER BY c.time ASC",
        )
        .and_then(|mut st| {
            st.query_map(params![mint, before, lower, before], |r| Ok((r.get::<_, i64>(0)?, row8(r, 1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()
        });
    let Ok(recorded) = recorded else { return Overrides::new() };
    for (t, row) in recorded {
        let Some(row) = row else { return Overrides::new() };
        merged.insert(t, row); // later duplicate rows win, as before
    }
    let chain = c
        .prepare(
            "SELECT time, open, high, low, close, volume, buy_volume, sell_volume, pool_sol FROM mint_history_candles
             WHERE mint = ? AND time >= ? AND time < ? AND source IN ('chain', 'watch') ORDER BY time ASC, source DESC",
        )
        .and_then(|mut st| {
            st.query_map(params![mint, lower, before], |r| Ok((r.get::<_, i64>(0)?, row8(r, 1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .unwrap_or_default(); // table may not exist yet
    for (t, row) in chain {
        if let Some(row) = row {
            merged.entry(t).or_insert(row);
        }
    }
    if merged.len() < min_candles.max(20) {
        return Overrides::new();
    }
    let times: Vec<i64> = merged.keys().copied().collect();
    let rows: Vec<[f64; 8]> = merged.into_values().collect();
    let skip = rows.len().saturating_sub(MAX_MINT_CANDLES);
    let (mut times, mut rows) = (times[skip..].to_vec(), rows[skip..].to_vec());

    // Gap-segmentation (2026-12-13, Python `df01fb4` parity): chain-fetched
    // history can be SPARSE (stride-sampled signatures; genuinely empty
    // seconds). The estimator assumes a contiguous 1 s grid — its coarse
    // autocorrelation windows then mix across hours-long holes and
    // clip-pin. Keep the LONGEST segment bridged over gaps > 10 s (single
    // missing seconds forward-filled below); fall back to the full tail
    // when no segment is meaningfully dense, so dense recordings are
    // untouched.
    {
        let mut bounds: Vec<(usize, usize)> = Vec::new(); // [start, end)
        let mut seg_start = 0usize;
        for i in 1..times.len() {
            if times[i] - times[i - 1] > 10 {
                bounds.push((seg_start, i));
                seg_start = i;
            }
        }
        bounds.push((seg_start, times.len()));
        let best = bounds.iter().max_by_key(|(a, b)| b - a).copied().unwrap_or((0, times.len()));
        if (best.1 - best.0) >= min_candles.max(20) && (best.1 - best.0) < times.len() {
            let mut n_times: Vec<i64> = Vec::with_capacity(best.1 - best.0);
            let mut n_rows: Vec<[f64; 8]> = Vec::with_capacity(best.1 - best.0);
            let mut prev_t: Option<i64> = None;
            let mut prev_row: Option<[f64; 8]> = None;
            for i in best.0..best.1 {
                let t = times[i];
                if let (Some(pt), Some(pr)) = (prev_t, prev_row) {
                    let gap = t - pt;
                    if gap > 1 && gap <= 10 {
                        for gt in pt + 1..t {
                            // forward-fill: prev OHLC kept, zero volume
                            let mut f = pr;
                            f[4] = 0.0;
                            f[5] = 0.0;
                            f[6] = 0.0;
                            n_times.push(gt);
                            n_rows.push(f);
                        }
                    }
                }
                n_times.push(t);
                n_rows.push(rows[i]);
                prev_t = Some(t);
                prev_row = Some(rows[i]);
            }
            times = n_times;
            rows = n_rows;
        }
    }
    let duration = (times[times.len() - 1] - times[0] + 1) as f64;
    match estimate::tape_stats(&tape(&rows), duration) {
        Some(s) => estimate::to_overrides(&s, tau_vr, tau_scale),
        None => Overrides::new(),
    }
}
