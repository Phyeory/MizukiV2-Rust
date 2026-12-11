//! Per-recording results files:
//! `<results_dir>/<symbol>_rec<id>[_<batch>]_<UTC %Y%m%dT%H%M%S>.json`,
//! the old shape, so batches from either implementation can be compared.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use domain::numeric::py_round;
use serde::Serialize;
use serde_json::{Value, json};
use simulate::{SimTrade, Stats};
use store::Recording;

use crate::Result;

/// Default results directory (`BACKTEST_RESULTS_DIR` overrides).
pub fn default_dir() -> PathBuf {
    std::env::var_os("BACKTEST_RESULTS_DIR")
        .filter(|v| !v.is_empty())
        .map_or_else(|| PathBuf::from("backtest_results"), PathBuf::from)
}

/// Replace everything but word characters and `-` with `_`.
pub fn safe_filename(s: &str) -> String {
    let out: String = s.chars().map(|c| if c.is_alphanumeric() || c == '_' || c == '-' { c } else { '_' }).collect();
    let out = out.trim_matches('_');
    if out.is_empty() { "unknown".into() } else { out.into() }
}

#[derive(Debug, Serialize)]
struct Summary {
    total_trades: u32,
    winning_trades: u32,
    losing_trades: u32,
    win_rate_pct: f64,
    total_pnl_sol: f64,
    max_drawdown_pct: f64,
}

#[derive(Debug, Serialize)]
struct Entry {
    entry_time: i64,
    exit_time: Option<i64>,
    entry_price: f64,
    exit_price: Option<f64>,
    outcome: String,
    pnl_pct: f64,
    pnl_sol: f64,
    exit_reason: String,
    entry_reason: String,
    entry_params: Value,
    exit_params: Value,
}

/// One recording's trade log.
#[derive(Debug, Serialize)]
pub struct TradeLog {
    token_symbol: String,
    token_name: String,
    recording_id: i64,
    batch_id: Option<String>,
    generated_at: String,
    engine_params: Value,
    summary: Summary,
    trades: Vec<Entry>,
}

impl TradeLog {
    pub fn new(rec: &Recording, batch_id: Option<&str>, params: &Value, stats: &Stats, trades: &[SimTrade]) -> Self {
        let snap =
            |s: &Option<domain::Snapshot>| s.as_ref().and_then(|s| serde_json::to_value(s).ok()).unwrap_or(json!({}));
        TradeLog {
            token_symbol: rec.token_symbol.clone(),
            token_name: rec.token_name.clone(),
            recording_id: rec.id,
            batch_id: batch_id.map(str::to_string),
            generated_at: chrono::Utc::now().format("%Y%m%dT%H%M%S").to_string(),
            engine_params: params.clone(),
            summary: Summary {
                total_trades: stats.total_trades,
                winning_trades: stats.winning_trades,
                losing_trades: stats.losing_trades,
                win_rate_pct: py_round(stats.win_rate, 2),
                total_pnl_sol: py_round(stats.total_pnl_sol, 6),
                max_drawdown_pct: py_round(stats.max_drawdown_pct, 2),
            },
            trades: trades
                .iter()
                .map(|t| Entry {
                    entry_time: t.entry_time,
                    exit_time: t.exit_time,
                    entry_price: t.entry_price,
                    exit_price: t.exit_price,
                    outcome: t.outcome.clone(),
                    pnl_pct: py_round(t.pnl_pct, 4),
                    pnl_sol: py_round(t.pnl_sol, 6),
                    exit_reason: t.exit_reason.clone(),
                    entry_reason: t.entry_reason.clone(),
                    entry_params: snap(&t.entry_params),
                    exit_params: snap(&t.exit_params),
                })
                .collect(),
        }
    }

    pub fn write(&self, dir: &Path) -> Result<PathBuf> {
        std::fs::create_dir_all(dir)?;
        let label = [&self.token_symbol, &self.token_name].into_iter().find(|s| !s.is_empty()).cloned();
        let label = safe_filename(&label.unwrap_or_else(|| self.recording_id.to_string()));
        let batch = self.batch_id.as_deref().map(|b| format!("_{}", safe_filename(b))).unwrap_or_default();
        let path = dir.join(format!("{label}_rec{}{batch}_{}.json", self.recording_id, self.generated_at));
        std::fs::write(&path, serde_json::to_vec_pretty(self)?)?;
        Ok(path)
    }
}

/// Recording id from a results file name (`…_rec<id>_…`).
fn rec_id(name: &str) -> Option<i64> {
    let at = name.find("_rec")?;
    let rest = &name[at + 4..];
    let end = rest.find('_')?;
    rest[..end].parse().ok()
}

/// `{recording_id: file}` for a batch (a later file for the same recording
/// wins, by name), or — without a batch id — the newest file per recording.
pub fn files_for(dir: &Path, batch_id: Option<&str>) -> BTreeMap<i64, PathBuf> {
    let mut files: Vec<(String, PathBuf, std::time::SystemTime)> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let stem = name.strip_suffix(".json")?.to_string();
            let ok = batch_id.is_none_or(|b| stem.contains(&format!("_{b}_")));
            let mtime = e.metadata().and_then(|m| m.modified()).ok()?;
            ok.then(|| (name, e.path(), mtime))
        })
        .collect();
    if batch_id.is_some() {
        files.sort_by(|a, b| a.0.cmp(&b.0));
    } else {
        files.sort_by_key(|f| f.2);
    }
    let mut out = BTreeMap::new();
    for (name, path, _) in files {
        if let Some(id) = rec_id(&name) {
            out.insert(id, path);
        }
    }
    out
}

/// Every results file of a batch in name order (aggregate semantics), or
/// the newest per recording without a batch id.
pub fn records(dir: &Path, batch_id: Option<&str>) -> Vec<Value> {
    let paths: Vec<PathBuf> = match batch_id {
        Some(b) => {
            let mut v: Vec<PathBuf> = std::fs::read_dir(dir)
                .into_iter()
                .flatten()
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    name.strip_suffix(".json").is_some_and(|stem| stem.contains(&format!("_{b}_")))
                })
                .collect();
            v.sort();
            v
        }
        None => files_for(dir, None).into_values().collect(),
    };
    paths.iter().filter_map(|p| serde_json::from_slice(&std::fs::read(p).ok()?).ok()).collect()
}

/// Parsed results files of a batch keyed by recording (unreadable files
/// are skipped).
pub fn load(dir: &Path, batch_id: Option<&str>) -> BTreeMap<i64, Value> {
    files_for(dir, batch_id)
        .into_iter()
        .filter_map(|(id, p)| {
            let v: Value = serde_json::from_slice(&std::fs::read(&p).ok()?).ok()?;
            Some((id, v))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert_eq!(safe_filename("$PEPE coin!"), "PEPE_coin");
        assert_eq!(safe_filename("!!"), "unknown");
        assert_eq!(rec_id("SYM_rec42_iter1_17_20260101T000000.json"), Some(42));
    }
}
