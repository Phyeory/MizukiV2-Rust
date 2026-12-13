//! The pure screen functions against the original Python implementation
//! (`tools/golden/gen_screen.py`): holder verdicts, trade-flow verdicts and
//! tape-integrity features/rules on recorded tapes.

#![allow(clippy::unwrap_used)]

use std::io::Read;
use std::path::PathBuf;

use screen::quality::Swap;
use screen::{Holder, QualityConfig, ScreenConfig, classify, evaluate_holders, evaluate_trades, is_rug, tape_features};
use serde_json::{Map, Value};
use store::{RecordingsCorpus, RecordingsDb};

fn fixtures() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures")
}

fn gunzip(path: PathBuf) -> Vec<u8> {
    let mut out = Vec::new();
    flate2::read::GzDecoder::new(std::fs::File::open(path).unwrap()).read_to_end(&mut out).unwrap();
    out
}

/// Exact equality, except floats may differ in the last few ulps.
fn same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => {
            let (x, y) = (x.as_f64().unwrap(), y.as_f64().unwrap());
            x == y || (x - y).abs() <= 1e-12 * x.abs().max(y.abs())
        }
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len() && x.iter().all(|(k, v)| y.get(k).is_some_and(|w| same(v, w)))
        }
        (Value::Array(x), Value::Array(y)) => x.len() == y.len() && x.iter().zip(y).all(|(v, w)| same(v, w)),
        _ => a == b,
    }
}

fn expected() -> Value {
    serde_json::from_slice(&gunzip(fixtures().join("screen/screen_expected.json.gz"))).unwrap()
}

#[test]
fn holder_verdicts_match_python() {
    let exp = expected();
    let mut bad = Vec::new();
    for (i, c) in exp["holders"].as_array().unwrap().iter().enumerate() {
        let holders: Vec<Holder> = serde_json::from_value(c["holders"].clone()).unwrap();
        let cfg: ScreenConfig = serde_json::from_value(c["cfg"].clone()).unwrap();
        let ev = evaluate_holders(
            &holders,
            c["creator"].as_str().unwrap(),
            &cfg,
            c["age"].as_f64(),
            c["total"].as_i64().unwrap(),
        );
        let ok = ev.verdict == c["verdict"]
            && serde_json::to_value(&ev.reasons).unwrap() == c["reasons"]
            && same(&Value::Object(ev.metrics.clone()), &c["metrics"])
            && same(&serde_json::json!(ev.score), &c["score"]);
        if !ok {
            bad.push(format!(
                "case {i}: rust {} {:?} {} {:?}\n  python {} {} {} {}",
                ev.verdict, ev.reasons, ev.score, ev.metrics, c["verdict"], c["reasons"], c["score"], c["metrics"]
            ));
        }
    }
    assert!(
        bad.is_empty(),
        "{} mismatches:\n{}",
        bad.len(),
        bad.iter().take(5).cloned().collect::<Vec<_>>().join("\n")
    );
}

#[test]
fn trade_flow_verdicts_match_python() {
    // The fixture predates the 2026-12-13 continuity-of-motion policy and
    // uses fixed 2026 timestamps — the recency rule (`now() - last`) is
    // wall-clock dependent and would make every fixture case stale.  Pin
    // the motion rules OFF here (they are unit-tested in
    // `screen/src/quality.rs` with now-relative tapes, mirroring Python's
    // test_market_quality.py) and compare only the metric keys the
    // fixture carries.
    let exp = expected();
    let cfg = QualityConfig {
        motion_min_span_seconds: f64::MAX,
        motion_max_recency_seconds: 0.0,
        // Pre-policy defaults (fixture era): min_swaps 20 / wallets 15.
        min_swaps: 20,
        min_unique_traders: 15,
        ..QualityConfig::default()
    };
    for (i, c) in exp["trades"].as_array().unwrap().iter().enumerate() {
        let trades: Vec<Swap> = serde_json::from_value(c["trades"].clone()).unwrap();
        let v = evaluate_trades(&trades, &cfg, "M");
        assert_eq!(v.verdict, c["verdict"].as_str().unwrap(), "case {i}");
        assert_eq!(serde_json::to_value(&v.reasons).unwrap(), c["reasons"], "case {i}");
        let want = c["metrics"].as_object().unwrap();
        let got: Map<String, Value> =
            v.metrics.iter().filter(|(k, _)| want.contains_key(*k)).map(|(k, x)| (k.clone(), x.clone())).collect();
        assert!(same(&Value::Object(got.clone()), &c["metrics"]), "case {i}: {got:?} vs {}", c["metrics"]);
    }
}

#[test]
fn tape_rules_match_python() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("subset.db");
    std::fs::write(&db_path, gunzip(fixtures().join("calibration/calib_subset.db.gz"))).unwrap();
    let db = RecordingsDb::new(&db_path, RecordingsCorpus::Unseen, &db_path);
    let exp = expected();
    for c in exp["tapes"].as_array().unwrap() {
        let (rid, cut) = (c["recording_id"].as_i64().unwrap(), c["cut"].as_u64().unwrap() as usize);
        let candles = db.candles(rid, false).unwrap();
        let f = tape_features(&candles[..cut]);
        let got = serde_json::to_value(&f).unwrap();
        let want: Map<String, Value> = c["features"].as_object().unwrap().clone();
        assert!(same(&got, &Value::Object(want)), "rec {rid} cut {cut}:\n rust {got}\n python {}", c["features"]);
        if !c["classify"].is_null() {
            assert_eq!(serde_json::to_value(classify(&f)).unwrap(), c["classify"], "rec {rid} cut {cut}");
        }
        assert_eq!(is_rug(&f), c["is_rug"].as_bool().unwrap(), "rec {rid} cut {cut}");
    }
}
