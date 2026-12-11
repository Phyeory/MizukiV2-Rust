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
