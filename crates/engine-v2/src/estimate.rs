//! Physics-based SDE coefficient estimators (old `session_calibrator`).
//!
//! `tape_stats` measures one candle tape; `to_overrides` maps a statistic set
//! (one tape, or the population median) to clipped engine coefficients.  The
//! per-coin online layer and every tick-0 calibration layer share these.

use std::collections::BTreeMap;

use domain::numeric::{self, clip, diff, floor_at};

/// Stability bounds per estimated coefficient (floors ≥ DEFAULT/2).
pub const CLIP: [(&str, f64, f64); 13] = [
    ("sigma_mu", 0.05, 0.50),
    ("lambda_mu", 0.02, 0.80),
    ("kappa_mu", 0.01, 0.20),
    ("sigma_phi", 0.05, 0.15),
    ("alpha", 0.05, 1.00),
    ("beta", 0.50, 3.00),
    ("eta", 0.02, 0.50),
    ("sigma_h", 0.10, 0.35),
    ("theta", 0.02, 0.50),
    ("sigma_ell", 0.05, 0.50),
    ("zeta", 0.15, 1.00),
    ("lambda_0", 1.0 / 86400.0, 1.0 / 120.0),
    ("tau_max", 10.0, 60.0),
];

pub fn clip_bounds(key: &str) -> Option<(f64, f64)> {
    CLIP.iter().find(|(k, _, _)| *k == key).map(|&(_, lo, hi)| (lo, hi))
}

const SMOOTH_W: usize = 10;
const TAU_VR_LADDER: [usize; 6] = [15, 30, 60, 120, 240, 480];
/// Minimum session tape before a per-coin estimate is trusted.
pub const MIN_SESSION_CANDLES: usize = 120;

/// Column view of a candle tape (only the columns the estimators read).
#[derive(Debug, Clone, Default)]
pub struct Tape {
    pub close: Vec<f64>,
    pub volume: Vec<f64>,
    pub buy_volume: Vec<f64>,
    pub sell_volume: Vec<f64>,
    pub pool_sol: Vec<f64>,
}

impl Tape {
    pub fn len(&self) -> usize {
        self.close.len()
    }
    pub fn is_empty(&self) -> bool {
        self.close.is_empty()
    }
}

/// Per-tape statistics; absent liquidity/τ entries fall back to defaults.
pub type Stats = BTreeMap<&'static str, f64>;
/// Clipped coefficient overrides keyed by engine knob name.
pub type Overrides = BTreeMap<&'static str, f64>;

fn lag1_autocorr(a: &[f64]) -> f64 {
    if a.len() < 4 {
        return 0.0;
    }
    let x = &a[..a.len() - 1];
    let y = &a[1..];
    let mx = numeric::mean(x);
    let my = numeric::mean(y);
    let prod: Vec<f64> = x.iter().zip(y).map(|(a, b)| (a - mx) * (b - my)).collect();
    let sx: Vec<f64> = x.iter().map(|a| (a - mx) * (a - mx)).collect();
    let sy: Vec<f64> = y.iter().map(|b| (b - my) * (b - my)).collect();
    let cov = numeric::mean(&prod);
    let vx = numeric::mean(&sx);
    let vy = numeric::mean(&sy);
    let denom = (vx * vy).max(1e-30).sqrt();
    clip(cov / denom, -0.9999, 0.9999)
}

/// OU rate from lag-1 autocorrelation, on 10-sample block means when the
/// series is long enough (`coarse`), raw otherwise.
fn ou_rate(series: &[f64], block: impl Fn(&[f64]) -> f64) -> f64 {
    let n = series.len();
    if n >= SMOOTH_W * 2 {
        let coarse: Vec<f64> = (0..n - SMOOTH_W).step_by(SMOOTH_W).map(|i| block(&series[i..i + SMOOTH_W])).collect();
        let rho = lag1_autocorr(&coarse).abs().max(1e-6);
        (-rho.ln() / SMOOTH_W as f64).max(0.0)
    } else {
        let rho = lag1_autocorr(series).abs().max(1e-6);
        (-rho.ln()).max(0.0)
    }
}

fn tau_vr(close: &[f64]) -> Option<f64> {
    let n = close.len();
    if n < 300 {
        return None;
    }
    let lc: Vec<f64> = floor_at(close, 1e-30).iter().map(|v| v.ln()).collect();
    let mut best: Option<f64> = None;
    let mut best_v = -1.0;
    for h in TAU_VR_LADDER {
        if n <= h + 10 {
            break;
        }
        let r: Vec<f64> = (0..n - h).map(|i| lc[h + i] - lc[i]).collect();
        let v = numeric::var(&r) / h as f64;
        if v > best_v {
            best_v = v;
            best = Some(h as f64);
        }
    }
    best
}

/// Statistics of one tape (`None` when thinner than 20 candles).
pub fn tape_stats(tape: &Tape, duration_s: f64) -> Option<Stats> {
    let n = tape.len();
    if n < 20 {
        return None;
    }
    let closes = &tape.close;
    let lr = diff(&floor_at(closes, 1e-30).iter().map(|v| v.ln()).collect::<Vec<_>>());
    if lr.len() < 4 {
        return None;
    }
    let mut s = Stats::new();

    s.insert("sigma_mu", numeric::std(&diff(&lr)) / 2.0_f64.sqrt());

    let lambda_mu = if n >= SMOOTH_W * 2 {
        let coarse: Vec<f64> = (0..n - SMOOTH_W)
            .step_by(SMOOTH_W)
            .map(|i| (closes[i + SMOOTH_W].max(1e-30) / closes[i].max(1e-30)).ln())
            .collect();
        let rho = lag1_autocorr(&coarse).abs().max(1e-6);
        (-rho.ln() / SMOOTH_W as f64).max(0.0)
    } else {
        let rho = lag1_autocorr(&lr).abs().max(1e-6);
        (-rho.ln()).max(0.0)
    };
    s.insert("lambda_mu", lambda_mu);

    let tot_vol = floor_at(&tape.volume, 1e-9);
    let phi: Vec<f64> = (0..n).map(|i| (tape.buy_volume[i] - tape.sell_volume[i]) / tot_vol[i]).collect();
    let dphi = diff(&phi);
    let dphi_var = numeric::var(&dphi);
    let kappa = if dphi_var > 1e-12 { numeric::cov(&lr[..dphi.len()], &dphi) / dphi_var } else { 0.05 };
    s.insert("kappa_mu", kappa);

    let obs_phi_std = numeric::std(&phi);
    s.insert("alpha", ou_rate(&phi, numeric::mean));
    s.insert("sigma_phi", numeric::std(&dphi));
    // The imbalance ratio equals φ (same formula), so β = std(φ)/std(φ).
    s.insert("beta", obs_phi_std / obs_phi_std.max(1e-6));

    let log_r2: Vec<f64> = lr.iter().map(|r| (r * r).max(1e-20).ln()).collect();
    s.insert("eta", ou_rate(&log_r2, numeric::mean));

    let sigma_h = if lr.len() >= 20 {
        let a = 2.0 / (SMOOTH_W as f64 + 1.0);
        let mut ewma = Vec::with_capacity(lr.len());
        ewma.push(lr[0] * lr[0]);
        for i in 1..lr.len() {
            let prev = ewma[i - 1];
            ewma.push(a * (lr[i] * lr[i]) + (1.0 - a) * prev);
        }
        let log_ewma: Vec<f64> = floor_at(&ewma, 1e-20).iter().map(|v| v.ln()).collect();
        let d = diff(&log_ewma);
        let iqr = numeric::percentile(&d, 75.0) - numeric::percentile(&d, 25.0);
        if iqr > 0.0 { iqr / 1.349 } else { 0.20 }
    } else {
        0.20
    };
    s.insert("sigma_h", sigma_h);
    s.insert("duration_s", duration_s);
    if let Some(t) = tau_vr(closes) {
        s.insert("tau_vr", t);
    }

    let (pool_valid, vol_valid): (Vec<f64>, Vec<f64>) =
        tape.pool_sol.iter().zip(&tape.volume).filter(|(p, _)| **p > 0.0).map(|(p, v)| (*p, *v)).unzip();
    if pool_valid.len() >= 20 {
        let log_pool: Vec<f64> = floor_at(&pool_valid, 1e-9).iter().map(|v| v.ln()).collect();
        s.insert("theta", ou_rate(&log_pool, numeric::mean));
        let dlog = diff(&log_pool);
        let trimmed: Vec<f64> = dlog.iter().copied().filter(|d| d.abs() < 3.0).collect();
        s.insert("sigma_ell", if trimmed.len() > 1 { numeric::std(&trimmed) } else { 0.10 });
        let med_vol = numeric::median(&vol_valid);
        let zeta = if med_vol > 0.0 {
            let spikes: Vec<f64> =
                dlog.iter().zip(&vol_valid).filter(|(_, v)| **v > 3.0 * med_vol).map(|(d, _)| d.abs()).collect();
            if spikes.is_empty() { 0.30 } else { numeric::median(&spikes) }
        } else {
            0.30
        };
        s.insert("zeta", zeta);
    }
    Some(s)
}

/// Median of each statistic across tapes (finite values only).
pub fn aggregate(stats: &[Stats]) -> Stats {
    let mut keys: Vec<&'static str> = stats.iter().flat_map(|s| s.keys().copied()).collect();
    keys.sort_unstable();
    keys.dedup();
    let mut out = Stats::new();
    for k in keys {
        if k == "duration_s" {
            continue;
        }
        let vals: Vec<f64> = stats.iter().filter_map(|s| s.get(k)).copied().filter(|v| v.is_finite()).collect();
        if !vals.is_empty() {
            out.insert(k, numeric::median(&vals));
        }
    }
    let durations: Vec<f64> = stats.iter().filter_map(|s| s.get("duration_s")).copied().filter(|d| *d > 0.0).collect();
    if !durations.is_empty() {
        out.insert("duration_s", numeric::median(&durations));
    }
    out
}

fn round_to_5(v: f64) -> i64 {
    (numeric::round_half_even(v / 5.0) as i64) * 5
}

/// Physics formula layer: statistics → clipped coefficient overrides.
pub fn to_overrides(stats: &Stats, use_tau_vr: bool, tau_scale: f64) -> Overrides {
    let mut out = Overrides::new();
    for &(key, lo, hi) in &CLIP[..11] {
        if let Some(&v) = stats.get(key) {
            let v = if key == "kappa_mu" { v.abs() } else { v };
            out.insert(key, clip(v, lo, hi));
        }
    }
    let duration = stats.get("duration_s").copied().filter(|d| *d > 0.0);
    if let Some(d) = duration {
        let (lo, hi) = (1.0 / 86400.0, 1.0 / 120.0);
        out.insert("lambda_0", clip(1.0 / d.max(1.0), lo, hi));
    }
    let tau_vr = stats.get("tau_vr").copied().filter(|t| *t != 0.0);
    if let (true, Some(h)) = (use_tau_vr, tau_vr) {
        let raw = clip(tau_scale * h, 10.0, 60.0);
        out.insert("tau_max", round_to_5(raw).clamp(10, 60) as f64);
    } else if let Some(&lm) = out.get("lambda_mu").filter(|v| **v > 0.0) {
        let tau_hi = duration.map_or(60.0, |d| (d / 8.0).clamp(10.0, 60.0));
        let raw = clip(1.0 / lm, 10.0, tau_hi);
        out.insert("tau_max", round_to_5(raw).min(tau_hi as i64).max(10) as f64);
    }
    out
}

/// Forward-60s run-up window for the harvest-geometry estimator.
pub const GEOM_RUNUP_WINDOW_S: usize = 60;
/// Minimum run-up samples for a geometry estimate.
pub const GEOM_MIN_CANDLES: usize = 120;

/// Harvest-geometry estimate (old `estimate_geometry_from_candles`):
/// median forward-60s max-up from each close, in percent.  Returns
/// `(arm_pct, runup_q50_pct)` or `None` on thin/degenerate tapes.
pub fn estimate_geometry(closes: &[f64], highs: &[f64], arm_scale: f64, arm_min: f64, arm_max: f64) -> Option<(f64, f64)> {
    let n = closes.len();
    let k = GEOM_RUNUP_WINDOW_S;
    if n < GEOM_MIN_CANDLES + k || highs.len() != n {
        return None;
    }
    if closes.iter().chain(highs.iter()).any(|v| !v.is_finite() || *v <= 0.0) {
        return None;
    }
    let mut runup: Vec<f64> = Vec::with_capacity(n - k);
    for i in 0..(n - k) {
        let mut fmax = f64::NEG_INFINITY;
        for &hv in &highs[i + 1..=i + k] {
            fmax = fmax.max(hv);
        }
        let r = fmax / closes[i] - 1.0;
        if r.is_finite() {
            runup.push(r);
        }
    }
    if runup.len() < GEOM_MIN_CANDLES {
        return None;
    }
    let q50 = numeric::median(&runup) * 100.0;
    if !q50.is_finite() || q50 <= 0.0 {
        return None;
    }
    Some((clip(arm_scale * q50, arm_min, arm_max), q50))
}

/// Per-coin online estimate from the session's own completed candles.
pub fn estimate_session(tape: &Tape, duration_s: f64, use_tau_vr: bool, tau_scale: f64) -> Overrides {
    if tape.len() < MIN_SESSION_CANDLES {
        return Overrides::new();
    }
    let lr = diff(&floor_at(&tape.close, 1e-30).iter().map(|v| v.ln()).collect::<Vec<_>>());
    if lr.len() < 4 || numeric::std(&lr) < 1e-6 {
        return Overrides::new();
    }
    match tape_stats(tape, duration_s.max(1.0)) {
        Some(stats) => to_overrides(&stats, use_tau_vr, tau_scale),
        None => Overrides::new(),
    }
}
