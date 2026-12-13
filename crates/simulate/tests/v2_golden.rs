//! Parity against the original Python V2 engine + forward tester.
//!
//! Fixtures (`tests/fixtures/golden/v2_rec*.json`) were produced by
//! `tools/golden/gen_v2.py` from the old backend.  Each carries the corrected
//! candle tape, the engine params, every trade and a per-state trace.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::{candles, fixtures, rel};
use domain::ParamMap;
use engine_v2::{ResolvedV2, V2Engine};
use serde_json::Value;
use simulate::{Costs, ForwardTester, RECORDING_ENDED};

struct Run {
    ft: ForwardTester,
    trace: Vec<[f64; 6]>,
    reasons: Vec<String>,
}

fn run(v: &Value) -> Run {
    let params: ParamMap = v["params"].as_object().cloned().unwrap_or_default();
    let engine = Box::new(V2Engine::new(ResolvedV2::from_params(&params)));
    let mut ft = ForwardTester::new(engine, Costs::default());
    // Mirror tools/golden/gen_v2.py: engine-keyed latency adoption.
    let pol = ft.engine.execution();
    if pol.entry_delay_seconds > 0.0 {
        ft.enable_entry_latency(pol.entry_delay_seconds);
    }
    if pol.exit_delay_seconds > 0.0 {
        ft.enable_exit_latency(pol.exit_delay_seconds, pol.exit_delay_armed_only);
    }
    let mut trace = Vec::new();
    let mut reasons = Vec::new();
    for c in candles(v) {
        for s in c.states() {
            ft.update(&s);
            let snap = ft.engine.snapshot();
            let v2 = snap.v2.unwrap();
            trace.push([v2.mu, v2.h, v2.e_star, v2.p_up, snap.trend_confidence, v2.sigma_t]);
            reasons.push(ft.last_step.as_ref().map(|s| s.exit_reason.clone()).unwrap_or_default());
        }
    }
    ft.finish(RECORDING_ENDED);
    Run { ft, trace, reasons }
}

const TRACE_KEYS: [&str; 6] = ["mu", "h", "E_star", "P_up", "trend_confidence", "sigma_t"];

/// First state whose trace differs beyond `tol`, with a description.
fn first_divergence(v: &Value, r: &Run, tol: f64) -> Option<String> {
    let tr = &v["trace"];
    for (k, key) in TRACE_KEYS.iter().enumerate() {
        let want = tr[*key].as_array().unwrap();
        assert_eq!(want.len(), r.trace.len(), "trace length");
        for (i, w) in want.iter().enumerate() {
            let w = w.as_f64().unwrap();
            let g = r.trace[i][k];
            if rel(w, g) > tol {
                return Some(format!("state {i} (candle {}, sub {}): {key} py={w:e} rs={g:e}", i / 4, i % 4));
            }
        }
    }
    let want = tr["exit_reason"].as_array().unwrap();
    for (i, w) in want.iter().enumerate() {
        if w.as_str().unwrap() != r.reasons[i] {
            return Some(format!("state {i}: exit_reason py={w} rs={}", r.reasons[i]));
        }
    }
    None
}

/// The old tester's legacy mid-bar fill fraction for the default costs
/// (fee 0.0001, size 0.1 SOL, slippage 1%):
/// `0.0001/(0.0001+0.0001) · 1 · 1.01`.
const LEGACY_FILL_FRACTION: f64 = 0.505;

/// In latency mode the old tester filled NON-deferred exits (loss book,
/// `recording_ended`) at the legacy mid-bar fraction of the signal state's
/// bar instead of its close; the port fills at the close (signal-instant,
/// as live does).  Returns whether `py_price` is that legacy price for some
/// state of the exit candle.
fn is_legacy_midbar_exit(v: &Value, exit_time: i64, py_price: f64) -> bool {
    let Some(c) = candles(v).into_iter().find(|c| c.time == exit_time) else { return false };
    c.states().iter().any(|s| {
                let raw = simulate::intrabar_price(s.open, s.high, s.low, s.close, LEGACY_FILL_FRACTION);
                rel(raw * 0.99, py_price) < 1e-12
    // (kept for reference; the Rust tester now reproduces the legacy price)
    })
}

fn compare_trades(name: &str, v: &Value, r: &Run, legacy_midbar_exits: bool) -> Vec<String> {
    let want = v["trades"].as_array().unwrap();
    let got = &r.ft.history;
    let mut errs = Vec::new();
    if want.len() != got.len() {
        errs.push(format!("{name}: trade count py={} rs={}", want.len(), got.len()));
    }
    for (w, g) in want.iter().zip(got) {
        let wt = (w["entry_time"].as_i64(), w["exit_time"].as_i64(), w["exit_reason"].as_str());
        let gt = (Some(g.entry_time), g.exit_time, Some(g.exit_reason.as_str()));
        let pe = rel(w["entry_price"].as_f64().unwrap(), g.entry_price);
        let py_exit = w["exit_price"].as_f64().unwrap();
        let mut px = rel(py_exit, g.exit_price.unwrap_or(0.0));
        let deferred = domain::ARMED_EXIT_REASONS.contains(&g.exit_reason.as_str());
        if legacy_midbar_exits && !deferred && px > 0.0 {
            match g.exit_time {
                Some(t) if is_legacy_midbar_exit(v, t, py_exit) => px = 0.0,
                _ => {}
            }
        }
        if wt != gt || pe > 1e-12 || px > 1e-12 {
            errs.push(format!("{name}: trade py={wt:?} rs={gt:?} entry_rel={pe:e} exit_rel={px:e}"));
        }
    }
    errs
}

fn check(suffix: &str, trace_tol: f64) {
    let with_trace = suffix == "_instant";
    let fx = fixtures("v2_rec", suffix);
    assert!(!fx.is_empty(), "no golden fixtures for suffix {suffix:?}");
    let mut errs = Vec::new();
    for (name, v) in &fx {
        let r = run(v);
        if let Some(d) = with_trace.then(|| first_divergence(v, &r, trace_tol)).flatten() {
            errs.push(format!("{name}: {d}"));
        }
        errs.extend(compare_trades(name, v, &r, suffix == "_deferred"));
    }
    assert!(errs.is_empty(), "{} parity failures:\n{}", errs.len(), errs.join("\n"));
}

/// Signal-instant execution, per-coin recalibration off: exact engine parity.
#[test]
fn v2_instant_matches_python() {
    check("_instant", 1e-9);
}

/// 5 s entry delay + adopted 20 s armed-only exit delay, path-priced.
#[test]
fn v2_deferred_fills_match_python() {
    check("_deferred", 1e-9);
}

/// Per-coin online recalibration on (the default), signal-instant fills.
#[test]
fn v2_percoin_matches_python() {
    check("_percoin", 1e-9);
}
