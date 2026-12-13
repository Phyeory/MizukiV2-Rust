//! Differential dump: run the Rust backtest driver over a corpus and emit
//! one JSONL row per recording (stats, calibration source, trades,
//! per-coin log) in the same shape `/tmp/parity/scripts/bench_drive.py`
//! produces for Python.  Compare with `compare.py`.
//!
//! Env: CORPUS=unseen|original, OUT, CELL (A-F), ONLY_REC, WORKERS,
//! PUMPCHART_PRICE_DB / PUMPCHART_ORIGINAL_DB (scratch copies).

use std::io::Write;
use std::time::Instant;

use backtest::run::{Context, Options, Persist, Window, run_batch, select};
use domain::ParamMap;
use serde_json::{json, Value};
use simulate::{Costs, ExecMode};
use store::{DataPaths, RecordingsCorpus};

fn main() -> anyhow::Result<()> {
    let corpus_name = std::env::var("CORPUS").unwrap_or_else(|_| "unseen".into());
    let corpus = RecordingsCorpus::parse(Some(&corpus_name))?;
    let out_path = std::env::var("OUT").expect("OUT env required");
    let cells: Vec<String> = std::env::var("CELL").unwrap_or_else(|_| "A".into()).split(',').map(str::to_string).collect();
    let only: Option<Vec<i64>> = std::env::var("ONLY_REC").ok().map(|s| s.split(',').filter_map(|x| x.trim().parse().ok()).collect());
    let workers: usize = std::env::var("WORKERS").ok().and_then(|s| s.parse().ok()).unwrap_or(8);
    let paths = DataPaths::from_env();
    let ctx = Context::new(&paths, corpus, None);
    let recs = select(&ctx, Window::All, only.as_deref())?;
    let ids: Vec<i64> = recs.iter().map(|r| r.id).collect();

    let mut fh = std::fs::File::create(&out_path)?;
    for cell in &cells {
        let (version, params, entry_lat, exit_lat, exec_mode, hf_lat): (u8, ParamMap, f64, f64, ExecMode, f64) = match cell.as_str() {
            "A" => (2, ParamMap::new(), 0.0, 0.0, ExecMode::Instant, 0.0),
            "B" => {
                let mut p = ParamMap::new();
                p.insert("v2_exit_delay_seconds".into(), json!(0));
                (2, p, 0.0, 0.0, ExecMode::Instant, 0.0)
            }
            "C" => (2, ParamMap::new(), 5.0, 20.0, ExecMode::Instant, 0.0),
            "D" => {
                let mut p = ParamMap::new();
                p.insert("v2_exit_delay_seconds".into(), json!(0));
                (2, p, 0.0, 0.0, ExecMode::Legacy, 0.0)
            }
            "E" => (1, ParamMap::new(), 0.0, 0.0, ExecMode::Instant, 0.0),
            "F" => (2, ParamMap::new(), 0.0, 0.0, ExecMode::Instant, 2.0),
            other => anyhow::bail!("unknown cell {other}"),
        };
        let opts = Options {
            version,
            params,
            costs: Costs::default(),
            holder_flow_latency_seconds: hf_lat,
            entry_latency_seconds: entry_lat,
            exit_latency_seconds: exit_lat,
            exec_mode,
            batch_id: None,
            persist: Persist::Nothing,
        };
        let t0 = Instant::now();
        let out = run_batch(&ctx, &recs, &opts, workers);
        let elapsed = t0.elapsed().as_secs_f64();
        for (item, rid) in out.iter().zip(&ids) {
            let row: Value = match item {
                Ok(s) => json!({
                    "cell": cell,
                    "recording_id": rid,
                    "stats": s.stats,
                    "calibration_source": s.calibration.get("source").cloned().unwrap_or(Value::Null),
                    "calibration_cache_hit": s.calibration.get("cache_hit").cloned().unwrap_or(Value::Null),
                    "calibration_updates": s.calibration_updates,
                    "trades": s.trades.iter().map(|t| json!({
                        "entry_time": t.entry_time,
                        "entry_price": t.entry_price,
                        "size_sol": t.size_sol,
                        "size_tokens": t.size_tokens,
                        "exit_time": t.exit_time,
                        "exit_price": t.exit_price,
                        "pnl_sol": t.pnl_sol,
                        "pnl_pct": t.pnl_pct,
                        "exit_reason": t.exit_reason,
                        "entry_reason": t.entry_reason,
                        "fees_paid": t.fees_paid,
                        "slippage_cost_sol": t.slippage_cost_sol,
                        "outcome": t.outcome,
                    })).collect::<Vec<_>>(),
                }),
                Err((_, e)) => json!({"cell": cell, "recording_id": rid, "error": e}),
            };
            writeln!(fh, "{row}")?;
        }
        fh.flush()?;
        println!("rs cell {}: {:.2}s wall ({} recs)", cell, elapsed, recs.len());
    }
    Ok(())
}
