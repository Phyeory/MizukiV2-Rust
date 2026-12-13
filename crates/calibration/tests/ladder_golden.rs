//! The calibration ladder against the original Python implementation on a
//! small recordings subset (`tools/golden/gen_calibration.py`).

#![allow(clippy::unwrap_used)]

use std::io::Read;
use std::path::PathBuf;

use calibration::{Corpora, Request, initialize};
use domain::ParamMap;
use serde_json::Value;
use store::{RecordingsCorpus, RecordingsDb};

fn fixture_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/calibration")
}

fn close(a: &Value, b: &Value) -> bool {
    match (a.as_f64(), b.as_f64()) {
        (Some(x), Some(y)) => x == y || (x - y).abs() <= 1e-12 * x.abs().max(y.abs()),
        _ => a == b,
    }
}

#[test]
fn ladder_matches_python() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("calib.db");
    let mut gz = flate2::read::GzDecoder::new(std::fs::File::open(fixture_dir().join("calib_subset.db.gz")).unwrap());
    let mut bytes = Vec::new();
    gz.read_to_end(&mut bytes).unwrap();
    std::fs::write(&db_path, bytes).unwrap();
    let db = RecordingsDb::new(&db_path, RecordingsCorpus::Unseen, &db_path);
    let corpora = Corpora { unseen: db_path.clone(), original: db_path.clone() };
    let cases: Vec<Value> =
        serde_json::from_slice(&std::fs::read(fixture_dir().join("calibration_expected.json")).unwrap()).unwrap();

    let mut errs = Vec::new();
    for (i, case) in cases.iter().enumerate() {
        let params: ParamMap = case["params"].as_object().cloned().unwrap();
        let req = Request {
            mint: case["mint"].as_str().unwrap(),
            started_at: case["started_at"].as_f64().unwrap(),
            params: &params,
            db: &db,
            corpora: &corpora,
            persist: false,
            chain: None,
        };
        let (merged, audit) = initialize(&req).unwrap();
        if audit["source"] != case["source"] {
            errs.push(format!("case {i}: source py={} rs={}", case["source"], audit["source"]));
        }
        if case["cache_key"].is_string() && audit["cache_key"] != case["cache_key"] {
            errs.push(format!("case {i}: cache key differs"));
        }
        let want = case["merged"].as_object().unwrap();
        for (k, w) in want {
            // The rejected geometry layer is not ported.
            if k == "v2_harvestcal_enable" || k == "v2_percoin_geo_enable" {
                continue;
            }
            match merged.get(k) {
                Some(g) if close(w, g) => {}
                g => errs.push(format!("case {i} {}: {k} py={w} rs={g:?}", case["params"])),
            }
        }
        for k in merged.keys() {
            if !want.contains_key(k) {
                errs.push(format!("case {i}: extra key {k}"));
            }
        }
    }
    assert!(errs.is_empty(), "{} mismatches:\n{}", errs.len(), errs.join("\n"));
}

#[test]
fn watch_union_safety() {
    //! Offline proof (temp DBs only): a mint WITHOUT watch rows calibrates
    //! identically to the pre-watch ladder; a watch tail before the cutoff
    //! enters the fit; a watch row AT the cutoff never leaks.
    use calibration::calibrate_from_mint_history;
    fn build(path: &std::path::Path, watch: bool) {
        let c = rusqlite::Connection::open(path).unwrap();
        c.execute_batch(
            "CREATE TABLE recordings (id INTEGER PRIMARY KEY, mint TEXT, started_at REAL, stopped_at REAL, status TEXT);
             CREATE TABLE candles (id INTEGER PRIMARY KEY, recording_id INTEGER, time INTEGER, open REAL, high REAL, low REAL, close REAL, volume REAL, buy_volume REAL, sell_volume REAL, pool_sol REAL);
             CREATE TABLE mint_history_candles (mint TEXT, time INTEGER, open REAL, high REAL, low REAL, close REAL, volume REAL, buy_volume REAL, sell_volume REAL, pool_sol REAL, source TEXT, fetched_at INTEGER, PRIMARY KEY (mint, time, source));",
        )
        .unwrap();
        c.execute("INSERT INTO recordings VALUES (1,'MintX',900000.0,900300.0,'completed')", []).unwrap();
        for i in 0..300i64 {
            let v = 1e-6 * (1.0 + 0.001 * i as f64);
            c.execute(
                "INSERT INTO candles (recording_id,time,open,high,low,close,volume,buy_volume,sell_volume,pool_sol) VALUES (1,?,?,?,?,?,?,?,?,?)",
                rusqlite::params![900000 + i, v, v * 1.01, v * 0.99, v, 1.0, 0.6, 0.4, 100.0],
            )
            .unwrap();
        }
        for t in 900300..900700i64 {
            c.execute(
                "INSERT INTO mint_history_candles VALUES ('MintX',?,?,?,?,?,?,?,?,?,'chain',1)",
                rusqlite::params![t, 2e-6, 2e-6 * 1.01, 2e-6 * 0.99, 2e-6, 1.0, 0.6, 0.4, 100.0],
            )
            .unwrap();
        }
        if watch {
            for i in 0..300i64 {
                let t = 900700 + i;
                let v = 3e-6 * 0.98f64.powi(i as i32);
                c.execute(
                    "INSERT INTO mint_history_candles VALUES ('MintX',?,?,?,?,?,?,?,?,?,'watch',2)",
                    rusqlite::params![t, v, v * 1.01, v * 0.99, v, 1.0, 0.6, 0.4, 100.0],
                )
                .unwrap();
            }
            c.execute(
                "INSERT INTO mint_history_candles VALUES ('MintX',901000,9e-6,9e-6,9e-6,9e-6,1.0,0.6,0.4,100.0,'watch',3)",
                [],
            )
            .unwrap();
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let p_no = dir.path().join("no.db");
    let p_w = dir.path().join("w.db");
    build(&p_no, false);
    build(&p_w, true);
    let no = calibrate_from_mint_history(&p_no, "MintX", 901000.0, 86400.0, true, 1.0, 20);
    let w = calibrate_from_mint_history(&p_w, "MintX", 901000.0, 86400.0, true, 1.0, 20);
    assert!(!no.is_empty(), "no-watch mint must still calibrate");
    assert_ne!(no, w, "watch tail must enter the union when present");
    // Python reference values (same fixture, 2026-12-13):
    // no_watch lambda_mu=0.49094 lambda_0=0.00143; with_watch lambda_mu=0.04312 lambda_0=0.001
    let tol = 1e-4;
    assert!((no["lambda_mu"] - 0.49094).abs() < tol, "no-watch lambda_mu={}", no["lambda_mu"]);
    assert!((w["lambda_mu"] - 0.04312).abs() < tol, "watch lambda_mu={}", w["lambda_mu"]);
}
