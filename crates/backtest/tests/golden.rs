//! The whole driver (load → V2 tick-0 calibration → engine → tester →
//! force-close) against the original `run_backtest` on the calibration
//! subset (`tools/golden/gen_backtest.py`).  A temp copy only.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::io::Read;
use std::path::PathBuf;

use backtest::run::{Context, Options, Persist, run_one};
use serde_json::Value;
use store::{DataPaths, RecordingsCorpus};

fn fixtures() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures")
}

fn close(a: f64, b: f64) -> bool {
    a == b || (a - b).abs() <= 1e-9 * a.abs().max(b.abs())
}

#[test]
fn driver_matches_python() {
    let dir = tempfile::tempdir().unwrap();
    let mut gz =
        flate2::read::GzDecoder::new(std::fs::File::open(fixtures().join("calibration/calib_subset.db.gz")).unwrap());
    let mut bytes = Vec::new();
    gz.read_to_end(&mut bytes).unwrap();
    let paths = DataPaths::in_dir(dir.path());
    std::fs::write(&paths.unseen_db, bytes).unwrap();
    let ctx = Context::new(&paths, RecordingsCorpus::Unseen, None);
    let cases: Vec<Value> =
        serde_json::from_slice(&std::fs::read(fixtures().join("backtest/expected.json")).unwrap()).unwrap();

    let mut errs = Vec::new();
    for c in &cases {
        let rid = c["recording_id"].as_i64().unwrap();
        let opts = Options {
            version: c["version"].as_u64().unwrap() as u8,
            params: c["params"].as_object().cloned().unwrap(),
            persist: Persist::Nothing,
            ..Options::default()
        };
        let got = run_one(&ctx, rid, &opts).unwrap();
        let tag = format!("v{} {} rec{rid}", opts.version, c["params"]);
        if let Some(src) = c["source"].as_str()
            && got.calibration["source"] != src
        {
            errs.push(format!("{tag}: calibration source {} vs {src}", got.calibration["source"]));
        }
        let want = c["trades"].as_array().unwrap();
        if want.len() != got.trades.len() {
            errs.push(format!("{tag}: {} trades vs python {}", got.trades.len(), want.len()));
            continue;
        }
        for (w, g) in want.iter().zip(&got.trades) {
            let ok = w["entry_time"].as_i64() == Some(g.entry_time)
                && w["exit_time"].as_i64() == g.exit_time
                && w["exit_reason"].as_str() == Some(g.exit_reason.as_str())
                && close(w["entry_price"].as_f64().unwrap(), g.entry_price)
                && close(w["exit_price"].as_f64().unwrap(), g.exit_price.unwrap_or(f64::NAN));
            if !ok {
                errs.push(format!("{tag}: trade differs: python {w} rust {g:?}"));
            }
        }
        let pnl = c["stats"]["total_pnl_sol"].as_f64().unwrap();
        if !close(pnl, got.stats["total_pnl_sol"].as_f64().unwrap()) {
            errs.push(format!("{tag}: pnl {} vs {pnl}", got.stats["total_pnl_sol"]));
        }
    }
    assert!(errs.is_empty(), "{}", errs.join("\n"));
}
