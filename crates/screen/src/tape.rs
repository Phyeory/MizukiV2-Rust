//! Tape-integrity rules: from the recorded 1 s tape alone, is this a real
//! two-sided market or manufactured activity?  Death is not evidence of
//! manipulation; every rule is a physical impossibility or a mechanical
//! fingerprint:
//!
//! * R1 `test_fixture` — ≥90% of candles trade the exact same SOL size.
//! * R2 `activity_padding` — hundreds of identical sub-fee prints.
//! * R3 `no_tradable_market` — < 2 SOL above the fee floor on the tape.
//! * R4 `mechanical_ladder` — ≥10% of price steps identical to 1e-5.
//! * R5 `rug_pull` — ≥65% collapse inside 60 s that never recovers, with
//!   pool SOL at ≤50% of its 60 s high.

use std::collections::HashMap;

use domain::Candle;
use domain::numeric;
use serde::Serialize;

pub const FEE_FLOOR_SOL: f64 = 1e-5;
pub const FIXTURE_SHARE: f64 = 0.90;
pub const PAD_MIN_COUNT: usize = 50;
pub const PAD_MIN_SHARE: f64 = 0.20;
pub const FIXED_MIN_COUNT: usize = 200;
pub const FIXED_MIN_SHARE: f64 = 0.10;
pub const LADDER_EQ: f64 = 0.10;
pub const NO_MARKET_SOL: f64 = 2.0;
pub const MIN_CANDLES: usize = 100;
pub const RUG_DROP_60S: f64 = 0.35;
pub const RUG_RECOVERY: f64 = 1.6;
pub const RUG_POOL_KILL: f64 = 0.50;
pub const RUG_NOPOOL_DROP: f64 = 0.20;
pub const RUG_NOPOOL_SPIKE: f64 = 10.0;
const WIN_S: f64 = 60.0;

/// Rules that justify stopping a live session.
pub const LIVE_KILL_REASONS: [&str; 5] =
    ["rug_pull", "activity_padding", "fixed_size_bot", "mechanical_ladder", "test_fixture"];

/// Tape metrics (`full` is absent for fewer than 5 priced candles).
#[derive(Debug, Clone, Default, Serialize)]
pub struct TapeFeatures {
    pub n: usize,
    #[serde(flatten)]
    pub full: Option<Full>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Full {
    pub dur_s: f64,
    pub price_path: f64,
    pub range_ratio: Option<f64>,
    pub final_over_peak: Option<f64>,
    #[serde(rename = "V")]
    pub volume: f64,
    pub real_vol_sol: f64,
    pub real_candles: usize,
    pub dust_candle_frac: f64,
    pub v_modal_sol: f64,
    pub v_modal_count: usize,
    pub v_modal_share: f64,
    pub subfee_modal: bool,
    pub ladder_eq: f64,
    pub ps_cov: f64,
    pub ps_med: f64,
    pub amm_ratio: Option<f64>,
    pub dd60: f64,
    pub dd60_pos: Option<f64>,
    pub dd60_recovery: f64,
    pub dd60_vol: f64,
    pub dd60_vol_spike: f64,
    pub dd60_pool_drop: Option<f64>,
    pub basis_steps: usize,
}

/// numpy `np.round(v, 9)`.
fn round9(v: f64) -> f64 {
    (v * 1e9).round_ties_even() / 1e9
}

/// (modal value, count, share) of exact (9-dp) size repetition; ties go to
/// the value seen first.
fn modal(values: &[f64]) -> (f64, usize, f64) {
    if values.is_empty() {
        return (0.0, 0, 0.0);
    }
    let mut counts: HashMap<u64, (usize, usize)> = HashMap::new();
    for (i, v) in values.iter().enumerate() {
        let key = round9(*v);
        counts.entry((key + 0.0).to_bits()).or_insert((0, i)).0 += 1;
    }
    let (&bits, &(n, _)) =
        counts.iter().max_by(|a, b| a.1.0.cmp(&b.1.0).then(b.1.1.cmp(&a.1.1))).unwrap_or((&0, &(0, 0)));
    (f64::from_bits(bits), n, n as f64 / values.len() as f64)
}

fn max(a: &[f64]) -> f64 {
    a.iter().copied().fold(f64::NEG_INFINITY, f64::max)
}

/// `np.searchsorted(t, x)` (left).
fn searchsorted(t: &[f64], x: f64) -> usize {
    t.partition_point(|v| *v < x)
}

pub fn tape_features(candles: &[Candle]) -> TapeFeatures {
    let mut f = TapeFeatures { n: candles.len(), full: None };
    if candles.len() < 5 {
        return f;
    }
    let rows: Vec<&Candle> = candles.iter().filter(|c| c.close > 0.0 && c.open > 0.0).collect();
    if rows.len() < 5 {
        return f;
    }
    let col = |g: fn(&Candle) -> f64| -> Vec<f64> { rows.iter().map(|c| g(c)).collect() };
    let (t, hi, lo, cl, v, ps) = (
        col(|c| c.time as f64),
        col(|c| c.high),
        col(|c| c.low),
        col(|c| c.close),
        col(|c| c.volume),
        col(|c| c.pool_sol),
    );
    let n = cl.len();
    f.n = n;
    let logc: Vec<f64> = cl.iter().map(|c| c.ln()).collect();
    let lr = numeric::diff(&logc);
    let abs_lr: Vec<f64> = lr.iter().map(|x| x.abs()).collect();
    let path = if lr.is_empty() { 0.0 } else { numeric::sum(&abs_lr) };
    let hi_max = max(&hi);
    let lo_pos: Vec<f64> = lo.iter().copied().filter(|x| *x > 0.0).collect();
    let real: Vec<f64> = v.iter().copied().filter(|x| *x >= FEE_FLOOR_SOL).collect();
    let vpos: Vec<f64> = v.iter().copied().filter(|x| *x > 0.0).collect();
    let (mval, mcount, mshare) = modal(&vpos);

    let al: Vec<f64> = abs_lr.iter().copied().filter(|x| *x > 1e-9).collect();
    let ladder_eq = if al.len() >= 100 {
        let eq = (1..al.len()).filter(|&i| (al[i] - al[i - 1]).abs() / al[i - 1] < 1e-5).count();
        eq as f64 / (al.len() - 1) as f64
    } else {
        0.0
    };

    let ps_pos: Vec<f64> = ps.iter().copied().filter(|x| *x > 0.0).collect();
    let ps_med = if ps_pos.is_empty() { 0.0 } else { numeric::median(&ps_pos) };
    let amm_ratio = (!ps_pos.is_empty() && path > 0.0).then(|| numeric::sum(&real) / (ps_med * path));

    let (mut dd60, mut dd_i) = (1.0, None);
    for j in 0..n {
        let k = searchsorted(&t, t[j] - WIN_S);
        let peak = max(&hi[k..=j]);
        if peak > 0.0 && cl[j] / peak < dd60 {
            (dd60, dd_i) = (cl[j] / peak, Some(j));
        }
    }
    let vmed = if vpos.is_empty() { 0.0 } else { numeric::median(&vpos) };
    let span = t[n - 1] - t[0];
    let dd60_pool_drop = dd_i.filter(|&i| !ps_pos.is_empty() && ps[i] > 0.0).and_then(|i| {
        let k = searchsorted(&t, t[i] - WIN_S);
        let win: Vec<f64> = ps[k..=i].iter().copied().filter(|x| *x > 0.0).collect();
        (!win.is_empty()).then(|| ps[i] / max(&win))
    });
    let basis_steps = if ps_pos.len() > 20 {
        let lp: Vec<f64> = ps_pos.iter().map(|x| x.ln()).collect();
        let lc: Vec<f64> = (0..n).filter(|&i| ps[i] > 0.0).map(|i| cl[i].ln()).collect();
        let (dlp, dlc) = (numeric::diff(&lp), numeric::diff(&lc));
        dlp.iter().zip(&dlc).filter(|(p, c)| **p < -0.6 && (**c - **p).abs() < 0.6).count()
    } else {
        0
    };
    f.full = Some(Full {
        dur_s: span,
        price_path: path,
        range_ratio: (!lo_pos.is_empty()).then(|| hi_max / lo_pos.iter().copied().fold(f64::INFINITY, f64::min)),
        final_over_peak: (hi_max > 0.0).then(|| cl[n - 1] / hi_max),
        volume: numeric::sum(&v),
        real_vol_sol: numeric::sum(&real),
        real_candles: real.len(),
        dust_candle_frac: (n - real.len()) as f64 / n as f64,
        v_modal_sol: mval,
        v_modal_count: mcount,
        v_modal_share: mshare,
        subfee_modal: mval < FEE_FLOOR_SOL,
        ladder_eq,
        ps_cov: ps_pos.len() as f64 / n as f64,
        ps_med,
        amm_ratio,
        dd60,
        dd60_pos: dd_i.map(|i| (t[i] - t[0]) / span.max(1.0)),
        dd60_recovery: dd_i.map_or(1.0, |i| max(&cl[i..]) / cl[i]),
        dd60_vol: dd_i.map_or(0.0, |i| v[i]),
        dd60_vol_spike: dd_i.filter(|_| vmed > 0.0).map_or(0.0, |i| v[i] / vmed),
        dd60_pool_drop,
        basis_steps,
    });
    f
}

/// R5: was the pool destroyed while the tape ran?
pub fn is_rug(f: &TapeFeatures) -> bool {
    let Some(x) = &f.full else { return false };
    if x.dd60 >= RUG_DROP_60S || x.dd60_recovery >= RUG_RECOVERY {
        return false;
    }
    if let (true, Some(drop)) = (x.ps_cov > 0.5, x.dd60_pool_drop) {
        return drop < RUG_POOL_KILL;
    }
    x.dd60 < RUG_NOPOOL_DROP && x.dd60_vol_spike >= RUG_NOPOOL_SPIKE && x.dd60_vol >= 5.0
}

/// Every rule the tape trips (empty: clean).
pub fn classify(f: &TapeFeatures) -> Vec<&'static str> {
    if f.n == 0 {
        return vec!["empty_tape"];
    }
    if f.n < MIN_CANDLES {
        return vec!["stillborn_lt100"];
    }
    let Some(x) = &f.full else { return Vec::new() };
    let mut r = Vec::new();
    if x.v_modal_share >= FIXTURE_SHARE {
        r.push("test_fixture");
    }
    let fixed = x.v_modal_count >= FIXED_MIN_COUNT && x.v_modal_share >= FIXED_MIN_SHARE;
    if x.subfee_modal && ((x.v_modal_count >= PAD_MIN_COUNT && x.v_modal_share >= PAD_MIN_SHARE) || fixed) {
        r.push("activity_padding");
    } else if fixed {
        r.push("fixed_size_bot");
    }
    if x.real_vol_sol < NO_MARKET_SOL {
        r.push("no_tradable_market");
    }
    if x.ladder_eq >= LADDER_EQ {
        r.push("mechanical_ladder");
    }
    if is_rug(f) {
        r.push("rug_pull");
    }
    r
}
