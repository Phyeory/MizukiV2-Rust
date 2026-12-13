//! Parity against the original Python V3/V4/V6 engines (fixtures from
//! `tools/golden/gen_v346.py`): per-state indicator trace, regime, exit
//! reason, and every trade.  Holder flow is replayed from the fixture.

#![allow(clippy::unwrap_used)]

mod common;

use common::{candles, fixtures, rel};
use domain::{HolderFlowEvent, ParamMap};
use engine_v3::{V3Config, V3Engine};
use engine_v4::{V4Config, V4Engine};
use engine_v6::{V6Config, V6Engine};
use serde_json::Value;
use simulate::{Costs, ForwardTester, RECORDING_ENDED};

const KEYS: [&str; 5] = ["m_hat", "trend_confidence", "signal_strength", "atr", "s_effective"];

fn holder_flow(v: &Value) -> Vec<HolderFlowEvent> {
    v["holder_flow"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|e| HolderFlowEvent {
                    time: e["time"].as_i64().unwrap_or(0),
                    wallet: e["wallet"].as_str().unwrap_or("").to_string(),
                    tag: e["tag"].as_str().unwrap_or("").to_string(),
                    side: e["side"].as_str().unwrap_or("").to_string(),
                    amount_usd: e["amount_usd"].as_f64().unwrap_or(0.0),
                    amount_sol: e["amount_sol"].as_f64().unwrap_or(0.0),
                    tx_hash: e["tx_hash"].as_str().unwrap_or("").to_string(),
                })
                .collect()
        })
        .unwrap_or_default()
}

fn check(name: &str, v: &Value, mut ft: ForwardTester) -> Vec<String> {
    let flow = holder_flow(v);
    if !flow.is_empty() {
        ft.engine.set_holder_flow(&flow);
    }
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
            && w["entry_reason"].as_str() == Some(g.entry_reason.as_str())
            && rel(w["entry_price"].as_f64().unwrap(), g.entry_price) < 1e-12
            && rel(w["exit_price"].as_f64().unwrap(), g.exit_price.unwrap_or(0.0)) < 1e-12;
        if !same {
            errs.push(format!("{name}: trade py={w} rs={g:?}"));
        }
    }
    errs
}

#[test]
fn v3_matches_python() {
    let fx = fixtures("v3_rec", "");
    assert!(!fx.is_empty(), "no V3 golden fixtures");
    let errs: Vec<String> = fx
        .iter()
        .flat_map(|(n, v)| {
            let params: ParamMap = v["params"].as_object().cloned().unwrap_or_default();
            let _ = V3Config::default(); // defaults documented in config.rs
            check(n, v, ForwardTester::new(Box::new(V3Engine::new(&params)), Costs::default()))
        })
        .collect();
    assert!(errs.is_empty(), "{} parity failures:\n{}", errs.len(), errs.join("\n"));
}

#[test]
fn v4_matches_python() {
    let fx = fixtures("v4_rec", "");
    assert!(!fx.is_empty(), "no V4 golden fixtures");
    let errs: Vec<String> = fx
        .iter()
        .flat_map(|(n, v)| {
            let params: ParamMap = v["params"].as_object().cloned().unwrap_or_default();
            check(n, v, ForwardTester::new(Box::new(V4Engine::new(V4Config::from_params(&params))), Costs::default()))
        })
        .collect();
    assert!(errs.is_empty(), "{} parity failures:\n{}", errs.len(), errs.join("\n"));
}

#[test]
fn v6_matches_python() {
    let fx = fixtures("v6_rec", "");
    assert!(!fx.is_empty(), "no V6 golden fixtures");
    let errs: Vec<String> = fx
        .iter()
        .flat_map(|(n, v)| {
            let params: ParamMap = v["params"].as_object().cloned().unwrap_or_default();
            check(n, v, ForwardTester::new(Box::new(V6Engine::new(V6Config::from_params(&params))), Costs::default()))
        })
        .collect();
    assert!(errs.is_empty(), "{} parity failures:\n{}", errs.len(), errs.join("\n"));
}
