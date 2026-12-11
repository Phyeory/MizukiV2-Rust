//! Parity against the original Python V1 engine (fixtures from
//! `tools/golden/gen_v1.py`): per-state indicator trace, regime, exit
//! reason, and every trade.

#![allow(clippy::unwrap_used)]

mod common;

use common::{candles, fixtures, rel};
use domain::ParamMap;
use engine_v1::{V1Config, V1Engine};
use serde_json::Value;
use simulate::{Costs, ForwardTester, RECORDING_ENDED};

const KEYS: [&str; 5] = ["m_hat", "trend_confidence", "signal_strength", "atr", "s_effective"];

fn check(name: &str, v: &Value) -> Vec<String> {
    let params: ParamMap = v["params"].as_object().cloned().unwrap_or_default();
    let mut ft = ForwardTester::new(Box::new(V1Engine::new(V1Config::from_params(&params))), Costs::default());
    let tr = &v["trace"];
    let mut errs = Vec::new();
    let mut i = 0;
    'outer: for c in candles(v) {
        for s in c.states() {
            ft.update(&s);
            let snap = ft.engine.snapshot();
            let step = ft.last_step.clone().unwrap();
            let got = [snap.m_hat, snap.trend_confidence, snap.signal_strength, snap.atr, snap.s_effective];
            for (k, key) in KEYS.iter().enumerate() {
                let want = tr[*key][i].as_f64().unwrap();
                if rel(want, got[k]) > 1e-9 {
                    errs.push(format!("{name}: state {i} {key} py={want:e} rs={:e}", got[k]));
                    break 'outer;
                }
            }
            let (wr, we) = (tr["regime"][i].as_str().unwrap(), tr["exit_reason"][i].as_str().unwrap());
            if wr != step.regime.as_str() || we != step.exit_reason {
                errs.push(format!(
                    "{name}: state {i} regime/exit py={wr}/{we} rs={}/{}",
                    step.regime.as_str(),
                    step.exit_reason
                ));
                break 'outer;
            }
            i += 1;
        }
    }
    ft.finish(RECORDING_ENDED);
    let want = v["trades"].as_array().unwrap();
    if want.len() != ft.history.len() {
        errs.push(format!("{name}: trade count py={} rs={}", want.len(), ft.history.len()));
    }
    for (w, g) in want.iter().zip(&ft.history) {
        let same = w["entry_time"].as_i64() == Some(g.entry_time)
            && w["exit_time"].as_i64() == g.exit_time
            && w["exit_reason"].as_str() == Some(g.exit_reason.as_str())
            && rel(w["entry_price"].as_f64().unwrap(), g.entry_price) < 1e-12
            && rel(w["exit_price"].as_f64().unwrap(), g.exit_price.unwrap_or(0.0)) < 1e-12;
        if !same {
            errs.push(format!("{name}: trade py={w} rs={g:?}"));
        }
    }
    errs
}

#[test]
fn v1_matches_python() {
    let fx = fixtures("v1_rec", "");
    assert!(!fx.is_empty(), "no V1 golden fixtures");
    let errs: Vec<String> = fx.iter().flat_map(|(n, v)| check(n, v)).collect();
    assert!(errs.is_empty(), "{} parity failures:\n{}", errs.len(), errs.join("\n"));
}
