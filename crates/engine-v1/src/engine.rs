//! `V1Engine` state, indicator maintenance and the per-state update.

use domain::numeric::py_sum;
use domain::{Direction, Engine, ExecutionPolicy, HolderFlowEvent, Regime, Signal, Snapshot, Step, Tick};

use crate::config::{V1Config, bars};
use crate::kalman::KalmanMomentum;
use crate::profile::VolumeProfile;

pub struct V1Engine {
    pub(crate) cfg: V1Config,
    pub(crate) bar_count: u64,
    pub(crate) regime: Regime,
    pub(crate) direction: Direction,
    pub(crate) prev_direction: Direction,
    pub(crate) trend_before_exhaustion: Direction,
    pub(crate) ema_fast: Option<f64>,
    pub(crate) ema_slow: Option<f64>,
    pub(crate) ema_macro: Option<f64>,
    pub(crate) atr: Option<f64>,
    pub(crate) atr_floor: f64,
    pub(crate) m_hat: f64,
    pub(crate) prev_m_hat: f64,
    pub(crate) p_hat: f64,
    pub(crate) accel: f64,
    kalman: KalmanMomentum,
    pub(crate) signal_strength: f64,
    pub(crate) s_effective: f64,
    pub(crate) closes: Vec<f64>,
    pub(crate) opens: Vec<f64>,
    pub(crate) prev_ema_spread: f64,
    pub(crate) ema_spread: f64,
    pub(crate) spread_expanding: bool,
    pub(crate) trend_start_atr: f64,
    pub(crate) exhaustion_bar_count: u64,
    pub(crate) trend_bar_count: u64,
    pub(crate) exhaustion_persist_count: u64,
    pub(crate) reversal_confirm_count: u64,
    pub(crate) trend_reversal_confirm_count: u64,
    pub(crate) reversal_bar_count: u64,
    pub(crate) profile: Option<VolumeProfile>,
    pub(crate) in_position: bool,
    pub(crate) entry_price: f64,
    pub(crate) position_direction: Direction,
    pub(crate) peak_price: f64,
    pub(crate) exit_reason: String,
    pub(crate) m_hist: Vec<f64>,
    pub(crate) abs_m_hist: Vec<f64>,
    pub(crate) atr_hist: Vec<f64>,
    pub(crate) s_hist: Vec<f64>,
    pub(crate) trend_confidence: f64,
    pub(crate) ema_cross_persist: u64,
    pub(crate) ema_cross_valid: bool,
    pub(crate) in_local_chop: bool,
    pub(crate) pre_entry_stable_up: bool,
    pub(crate) exhaustion_phase_high: f64,
    pub(crate) momentum_declining: u64,
    pub(crate) no_motion_count: u64,
    pub(crate) market_cap_usd: f64,
    pub(crate) p_hat_below_entry: u64,
    pub(crate) bleed_eligible: u64,
}

/// Keep the last `n` elements.
fn trim(v: &mut Vec<f64>, n: usize) {
    if v.len() > n {
        v.drain(..v.len() - n);
    }
}

/// `value·k + prev·(1−k)` with `k = 2/(period+1)` (operand order matters).
fn ema_step(prev: f64, value: f64, period: f64) -> f64 {
    let k = 2.0 / (period + 1.0);
    value * k + prev * (1.0 - k)
}

pub(crate) fn upper_median(v: &[f64]) -> f64 {
    let mut s = v.to_vec();
    s.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    s[s.len() / 2]
}

pub(crate) fn mean(v: &[f64]) -> f64 {
    py_sum(v.iter().copied()) / v.len() as f64
}

impl V1Engine {
    pub fn new(cfg: V1Config) -> Self {
        V1Engine {
            kalman: KalmanMomentum::new(cfg.kalman_gamma),
            cfg,
            bar_count: 0,
            regime: Regime::Exhaustion,
            direction: Direction::None,
            prev_direction: Direction::None,
            trend_before_exhaustion: Direction::None,
            ema_fast: None,
            ema_slow: None,
            ema_macro: None,
            atr: None,
            atr_floor: 0.0,
            m_hat: 0.0,
            prev_m_hat: 0.0,
            p_hat: 0.0,
            accel: 0.0,
            signal_strength: 0.0,
            s_effective: 0.0,
            closes: Vec::new(),
            opens: Vec::new(),
            prev_ema_spread: 0.0,
            ema_spread: 0.0,
            spread_expanding: false,
            trend_start_atr: 0.0,
            exhaustion_bar_count: 0,
            trend_bar_count: 0,
            exhaustion_persist_count: 0,
            reversal_confirm_count: 0,
            trend_reversal_confirm_count: 0,
            reversal_bar_count: 0,
            profile: None,
            in_position: false,
            entry_price: 0.0,
            position_direction: Direction::None,
            peak_price: 0.0,
            exit_reason: String::new(),
            m_hist: Vec::new(),
            abs_m_hist: Vec::new(),
            atr_hist: Vec::new(),
            s_hist: Vec::new(),
            trend_confidence: 0.0,
            ema_cross_persist: 0,
            ema_cross_valid: false,
            in_local_chop: false,
            pre_entry_stable_up: false,
            exhaustion_phase_high: 0.0,
            momentum_declining: 0,
            no_motion_count: 0,
            market_cap_usd: 0.0,
            p_hat_below_entry: 0,
            bleed_eligible: 0,
        }
    }

    pub(crate) fn atr_val(&self) -> f64 {
        self.atr.unwrap_or(0.0)
    }

    pub(crate) fn lookback(&self) -> usize {
        bars(self.cfg.regime_lookback)
    }

    fn update_indicators(&mut self, t: &Tick) {
        let (o, h, l, c) = (t.open, t.high, t.low, t.close);
        self.closes.push(c);
        self.opens.push(o);
        let cfg = &self.cfg;
        match (self.ema_fast, self.ema_slow) {
            (Some(f), Some(s)) => {
                self.ema_fast = Some(ema_step(f, c, cfg.ema_fast));
                self.ema_slow = Some(ema_step(s, c, cfg.ema_slow));
            }
            _ => {
                self.ema_fast = Some(c);
                self.ema_slow = Some(c);
            }
        }
        if cfg.ema_macro_period > 0.0 {
            self.ema_macro = Some(self.ema_macro.map_or(c, |m| ema_step(m, c, cfg.ema_macro_period)));
        }
        let (fast, slow) = (self.ema_fast.unwrap_or(c), self.ema_slow.unwrap_or(c));
        self.prev_ema_spread = self.ema_spread;
        self.ema_spread = fast - slow;
        self.spread_expanding = self.ema_spread.abs() > self.prev_ema_spread.abs();

        let n = self.closes.len();
        let tr = if n >= 2 {
            let pc = self.closes[n - 2];
            (h - l).max((h - pc).abs()).max((l - pc).abs())
        } else {
            h - l
        };
        self.atr = Some(self.atr.map_or(tr, |a| ema_step(a, tr, cfg.atr_period)));

        self.prev_m_hat = self.m_hat;
        (self.p_hat, self.m_hat) = self.kalman.update(c);
        self.accel = self.m_hat - self.prev_m_hat;
        if self.m_hat.abs() < self.prev_m_hat.abs() {
            self.momentum_declining += 1;
        } else {
            self.momentum_declining = 0;
        }

        let lb = self.lookback();
        let atr = self.atr_val();
        self.atr_hist.push(atr);
        trim(&mut self.atr_hist, lb * 4);
        let med = if self.atr_hist.len() >= 3 { upper_median(&self.atr_hist) } else { atr };
        self.atr_floor = atr.max(self.cfg.atr_floor_k * med);
        self.signal_strength = if self.atr_floor > 0.0 && c > 0.0 {
            let m_pct = (self.m_hat / c) * 100.0 * self.cfg.roc_period;
            let floor_pct = (self.atr_floor / c) * 100.0;
            if floor_pct > 0.0 { m_pct.abs() / floor_pct } else { 0.0 }
        } else {
            0.0
        };

        self.m_hist.push(self.m_hat);
        trim(&mut self.m_hist, lb * 2);
        if n >= 2 && c == self.closes[n - 2] && t.volume == 0.0 {
            self.no_motion_count += 1;
        } else {
            self.no_motion_count = 0;
        }
        self.abs_m_hist.push(self.m_hat.abs());
        trim(&mut self.abs_m_hist, lb * 2);
        self.s_hist.push(self.signal_strength);
        trim(&mut self.s_hist, lb * 2);

        self.s_effective = self.compute_s_effective(c);
        self.update_regime_filter(c);
        self.update_ema_cross(c);
        self.update_local_chop(c);
        self.update_pre_entry_stability();
    }

    pub(crate) fn detect_direction(&self) -> Direction {
        match (self.ema_fast, self.ema_slow) {
            (Some(f), Some(s)) if f > s => Direction::Up,
            (Some(f), Some(s)) if f < s => Direction::Down,
            _ => Direction::None,
        }
    }

    fn compute_s_effective(&self, c: f64) -> f64 {
        let s = self.signal_strength;
        let Some(p) = self.profile.as_ref().filter(|p| !p.bins.is_empty()) else { return s };
        if c <= 0.0 {
            return s;
        }
        let up = self.detect_direction() == Direction::Up;
        let mut min_dist = f64::INFINITY;
        for b in p.hvn(5) {
            let mid = b.mid();
            if up && mid > c {
                min_dist = min_dist.min((mid - c) / c);
            }
        }
        if min_dist == f64::INFINITY || min_dist <= 0.0 {
            return s;
        }
        s / min_dist.max(0.001)
    }

    fn update_regime_filter(&mut self, c: f64) {
        let n = self.lookback();
        if self.m_hist.len() < n {
            self.trend_confidence = 0.0;
            return;
        }
        let cfg = &self.cfg;
        let recent = &self.m_hist[self.m_hist.len() - n..];
        let persistence = run_length(recent);
        let long_mean_abs = if self.abs_m_hist.is_empty() { 0.0 } else { mean(&self.abs_m_hist) };
        let atr = self.atr_val();
        let med = if self.atr_hist.len() >= 5 { upper_median(&self.atr_hist) } else { atr };
        let ema_sep_pct = match (self.ema_fast, self.ema_slow) {
            (Some(f), Some(s)) if c > 0.0 => (f - s).abs() / c * 100.0,
            _ => 0.0,
        };
        let persistence_frac = (persistence as f64 / n as f64).min(1.0);
        let norm_momentum = if long_mean_abs > 0.0 { (self.m_hat.abs() / long_mean_abs).min(2.0) / 2.0 } else { 0.0 };
        let vol_expansion = if med > 0.0 { (atr / med).min(2.0) / 2.0 } else { 0.0 };
        let ema_sep_norm = (ema_sep_pct / (cfg.ema_min_spread_pct * 3.0).max(0.01)).min(1.0);
        let mut conf = cfg.confidence_w1 * persistence_frac
            + cfg.confidence_w2 * norm_momentum
            + cfg.confidence_w3 * vol_expansion
            + cfg.confidence_w4 * ema_sep_norm;
        if self.m_hist.len() >= 2 {
            let age_ratio = run_length(&self.m_hist) as f64 / n.max(1) as f64;
            if age_ratio > 2.0 {
                conf -= ((age_ratio - 2.0) * 0.12).min(0.25);
            }
        }
        self.trend_confidence = conf.clamp(0.0, 1.0);
    }

    fn update_ema_cross(&mut self, c: f64) {
        if c <= 0.0 {
            self.ema_cross_valid = false;
            return;
        }
        let spread_pct = self.ema_spread.abs() / c * 100.0;
        let increasing = self.ema_spread.abs() - self.prev_ema_spread.abs() > 0.0;
        if increasing && spread_pct > self.cfg.ema_min_spread_pct {
            self.ema_cross_persist += 1;
        } else {
            self.ema_cross_persist = 0;
        }
        self.ema_cross_valid = self.ema_cross_persist as f64 >= self.cfg.ema_cross_persist_bars;
    }

    fn update_local_chop(&mut self, c: f64) {
        let n = bars(self.cfg.local_range_bars);
        if self.closes.len() < n || c <= 0.0 {
            self.in_local_chop = false;
            return;
        }
        let (lo, hi) = min_max(&self.closes[self.closes.len() - n..]);
        let range_small = (hi - lo) / c * 100.0 < self.cfg.local_range_threshold_pct;
        let m = if self.m_hist.len() >= n { &self.m_hist[self.m_hist.len() - n..] } else { &self.m_hist[..] };
        let flips = m.windows(2).filter(|w| w[1] * w[0] < 0.0).count();
        self.in_local_chop = range_small && flips as f64 >= self.cfg.sign_flip_threshold;
    }

    fn update_pre_entry_stability(&mut self) {
        let n = if self.trend_confidence >= self.cfg.confidence_very_high { 1 } else { bars(self.cfg.stability_bars) };
        if self.m_hist.len() < n + 1 || self.s_hist.len() < n + 1 {
            self.pre_entry_stable_up = false;
            return;
        }
        let m = &self.m_hist[self.m_hist.len() - (n + 1)..];
        let s = &self.s_hist[self.s_hist.len() - (n + 1)..];
        let m_up = m.windows(2).all(|w| w[1] > w[0]);
        let s_up = s.windows(2).all(|w| w[1] > w[0]);
        self.pre_entry_stable_up = self.m_hat > 0.0 && (m_up || (s_up && self.accel > 0.0));
    }

    fn update_profile(&mut self, t: &Tick) {
        let c = t.close;
        let Some(p) = self.profile.as_mut() else { return };
        if t.buy_volume > 0.0 || t.sell_volume > 0.0 {
            if t.buy_volume > 0.0 {
                p.add_trade(c, t.buy_volume, true);
            }
            if t.sell_volume > 0.0 {
                p.add_trade(c, t.sell_volume, false);
            }
        } else if t.volume > 0.0 {
            let is_buy = self.opens.last().is_none_or(|&o| c >= o);
            p.add_trade(c, t.volume, is_buy);
        }
    }

    pub(crate) fn start_new_profile(&mut self, price: f64) {
        self.profile = Some(VolumeProfile::new(price));
    }

    pub(crate) fn momentum_past_peak(&self) -> bool {
        self.momentum_declining as f64 >= self.cfg.momentum_peak_bars
    }

    pub(crate) fn price_overextended(&self, c: f64) -> bool {
        self.p_hat > 0.0 && c > 0.0 && c > self.p_hat * (1.0 + self.cfg.overextension_k)
    }

    pub(crate) fn is_chop_zone(&self, c: f64) -> bool {
        let atr = self.atr_val();
        if atr == 0.0 || c <= 0.0 {
            return false;
        }
        let atr_pct = atr / c * 100.0;
        let spread_pct = if self.ema_spread != 0.0 { self.ema_spread.abs() / c * 100.0 } else { 0.0 };
        atr_pct < self.cfg.chop_atr_pct && spread_pct < self.cfg.chop_spread_pct
    }
}

/// Length of the trailing run of same-sign values (zero counts as positive).
pub(crate) fn run_length(v: &[f64]) -> usize {
    let Some(&last) = v.last() else { return 0 };
    let pos = last >= 0.0;
    v.iter().rev().take_while(|&&x| (x >= 0.0) == pos).count()
}

pub(crate) fn min_max(v: &[f64]) -> (f64, f64) {
    v.iter().fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), &x| (lo.min(x), hi.max(x)))
}

impl Engine for V1Engine {
    fn update(&mut self, t: &Tick) -> Step {
        self.bar_count += 1;
        if t.market_cap_usd > 0.0 {
            self.market_cap_usd = t.market_cap_usd;
        }
        self.update_indicators(t);
        self.update_profile(t);
        if self.profile.is_none() {
            self.start_new_profile(t.close);
        }
        let mut signal = self.detect_regime(t.close);
        let c = t.close;
        if signal.is_none() {
            signal = self.check_exit(c, t.low);
        } else if self.in_position {
            if let Some(s) = self.check_exit(c, t.low) {
                signal = Some(s);
            }
        } else {
            self.exit_reason.clear();
        }
        if self.in_position && signal != Some(Signal::Exit) && t.high > self.peak_price {
            self.peak_price = t.high;
        }
        let w = self.cfg.warmup;
        let min_warmup = (if w <= 100.0 { w * 4.0 } else { w }).max(400.0);
        if self.bar_count as f64 <= min_warmup {
            signal = None;
        }
        Step {
            time: t.time,
            signal: signal.unwrap_or(Signal::None),
            regime: self.regime,
            direction: self.direction,
            exit_reason: self.exit_reason.clone(),
        }
    }

    fn notify_opened(&mut self, entry_price: f64) {
        self.in_position = true;
        self.entry_price = entry_price;
        self.position_direction = Direction::Up;
        self.peak_price = entry_price;
        self.p_hat_below_entry = 0;
    }

    fn notify_closed(&mut self) {
        self.in_position = false;
        self.entry_price = 0.0;
        self.position_direction = Direction::None;
        self.peak_price = 0.0;
        self.p_hat_below_entry = 0;
    }

    fn in_position(&self) -> bool {
        self.in_position
    }

    fn snapshot(&self) -> Snapshot {
        Snapshot {
            regime: self.regime.as_str().into(),
            direction: self.direction.as_str().into(),
            bar_count: self.bar_count,
            trend_confidence: self.trend_confidence,
            signal_strength: self.signal_strength,
            s_effective: self.s_effective,
            m_hat: self.m_hat,
            p_hat: self.p_hat,
            atr: self.atr_val(),
            ema_fast: self.ema_fast.unwrap_or(0.0),
            ema_slow: self.ema_slow.unwrap_or(0.0),
            ema_macro: self.ema_macro.unwrap_or(0.0),
            v2: None,
        }
    }

    fn execution(&self) -> ExecutionPolicy {
        ExecutionPolicy::default()
    }

    fn set_holder_flow(&mut self, _: &[HolderFlowEvent]) {}

    fn append_holder_flow(&mut self, _: &[HolderFlowEvent]) {}

    fn calibration_log(&self) -> Vec<serde_json::Value> {
        Vec::new()
    }

    fn warmup_candles(&self) -> u64 {
        self.cfg.warmup.max(0.0) as u64
    }

    fn signal_capture(
        &self,
        signal: &str,
        price: f64,
    ) -> (serde_json::Value, serde_json::Value, serde_json::Value) {
        use serde_json::{Value, json};
        let r10 = |v: f64| -> f64 { (v * 1e10).round() / 1e10 };
        let field = |live: Value, threshold: Value, cmp: &str, passed: Value| {
            json!({"live_value": live, "threshold": threshold, "comparison": cmp, "passed": passed})
        };
        let cfg = &self.cfg;
        let c = price;
        let mut fields = serde_json::Map::new();
        if signal == "buy" {
            let w = cfg.warmup;
            let floor = if w > 0.0 { if w <= 100.0 { (w * 4.0) as i64 } else { w as i64 } } else { 400 };
            fields.insert("bar_count".into(), field(json!(self.bar_count), json!(floor.max(400)), ">", json!(null)));
            fields.insert("trend_confidence".into(), field(json!(r10(self.trend_confidence)), json!(r10(cfg.entry_confidence_high)), ">=", json!(null)));
            fields.insert("ema_macro_gate_price_vs_ema_macro".into(), field(json!(r10(c)), json!(r10(self.ema_macro.unwrap_or(0.0))), ">=", json!(null)));
            fields.insert("signal_strength_vs_S_strong".into(), field(json!(r10(self.signal_strength)), json!(r10(cfg.signal_strong)), "<=", json!("blow_off_guard")));
            fields.insert("signal_strength_vs_S_strong_x1.2".into(), field(json!(r10(self.signal_strength)), json!(r10(cfg.signal_strong * 1.2)), ">=", json!(null)));
        } else {
            fields.insert("exit_trigger_price".into(), field(json!(r10(c)), json!(null), "", json!(null)));
            fields.insert("exit_regime".into(), field(json!(self.regime.as_str()), json!(null), "", json!(null)));
        }
        let state = json!({
            "m_hat": r10(self.m_hat), "p_hat": r10(self.p_hat),
            "trend_confidence": r10(self.trend_confidence),
            "ema_fast_val": r10(self.ema_fast.unwrap_or(0.0)),
            "ema_slow_val": r10(self.ema_slow.unwrap_or(0.0)),
            "ema_macro_val": r10(self.ema_macro.unwrap_or(0.0)),
            "atr_val": r10(self.atr_val()),
            "bar_count": self.bar_count,
            "trend_bar_count": self.trend_bar_count,
            "exhaustion_bar_count": self.exhaustion_bar_count,
            "reversal_bar_count": self.reversal_bar_count,
        });
        (Value::Object(fields), cfg.to_json(), state)
    }

    fn version(&self) -> u8 {
        1
    }
}
