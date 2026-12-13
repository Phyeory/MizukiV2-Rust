//! `V4Engine`: post-nuke reversion state machine over tape observables.

use std::collections::VecDeque;

use domain::{Direction, Engine, ExecutionPolicy, HolderFlowEvent, Regime, Signal, Snapshot, Step, Tick};

use crate::config::V4Config;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Warmup = 0,
    WaitBounce = 1,
    WaitFlat = 2,
    In = 3,
    Done = 4,
}

/// EMA/ATR/momentum projection shared with the V4 capture dicts
/// (old `_maintain_v1_indicators`; V4's EMAs use its own periods).
#[derive(Debug, Clone, Default)]
struct Indicators {
    prev_close: Option<f64>,
    ema_fast: f64,
    ema_slow: f64,
    ema_macro: f64,
    atr: f64,
    m_hat: f64,
    prev_m_hat: f64,
    p_hat: f64,
    signal_strength: f64,
    trend_confidence: f64,
    ema_spread: f64,
    prev_ema_spread: f64,
    spread_expanding: bool,
    momentum_acceleration: f64,
    momentum_peak_declining: u32,
    momentum_past_peak: bool,
    price_overextended: bool,
}

pub struct V4Engine {
    cfg: V4Config,
    ind: Indicators,
    state: State,
    bar_count: u64,
    time: i64,
    start_time: Option<i64>,
    market_cap_usd: f64,
    pool_sol: f64,
    peak_mcap: f64,
    local_low: f64,
    flush_low: f64,
    flatbox: VecDeque<(i64, f64)>,
    flow_window: VecDeque<(f64, f64)>,
    entries_used: u32,
    regime: Regime,
    direction: Direction,
    exit_reason: String,
    in_position: bool,
    entry_price: f64,
    peak_price: f64,
    trade_open_time: Option<i64>,
}

impl V4Engine {
    pub fn new(cfg: V4Config) -> Self {
        V4Engine {
            cfg,
            ind: Indicators::default(),
            state: State::Warmup,
            bar_count: 0,
            time: 0,
            start_time: None,
            market_cap_usd: 0.0,
            pool_sol: 0.0,
            peak_mcap: 0.0,
            local_low: 0.0,
            flush_low: 0.0,
            flatbox: VecDeque::new(),
            flow_window: VecDeque::new(),
            entries_used: 0,
            regime: Regime::Idle,
            direction: Direction::None,
            exit_reason: String::new(),
            in_position: false,
            entry_price: 0.0,
            peak_price: 0.0,
            trade_open_time: None,
        }
    }

    fn mcap(&self) -> f64 {
        if self.market_cap_usd > 0.0 {
            return self.market_cap_usd;
        }
        if self.ind.p_hat > 0.0 {
            return self.ind.p_hat * 1e9;
        }
        0.0
    }

    fn drawdown(&self) -> Option<f64> {
        let m = self.mcap();
        if m <= 0.0 || self.peak_mcap <= 0.0 {
            None
        } else {
            Some(1.0 - m / self.peak_mcap)
        }
    }

    fn bounce_frac(&self) -> f64 {
        if self.local_low <= 0.0 {
            return 0.0;
        }
        let m = self.mcap();
        if m <= self.local_low {
            0.0
        } else {
            (m - self.local_low) / self.local_low
        }
    }

    fn trailing_flow_ratio(&self) -> Option<f64> {
        let n = self.cfg.v4_flow_window_states as usize;
        if n == 0 || self.flow_window.is_empty() {
            return None;
        }
        let (mut b, mut s) = (0.0, 0.0);
        for &(buy, sell) in self.flow_window.iter().rev().take(n) {
            b += buy;
            s += sell;
        }
        if s <= 0.0 {
            if b > 0.0 {
                return Some(f64::INFINITY);
            }
            return None;
        }
        Some(b / s)
    }

    fn maintain_indicators(&mut self, t: &Tick) {
        let (o, h, l, c) = (t.open, t.high, t.low, t.close);
        let _ = o;
        let ind = &mut self.ind;
        match ind.prev_close {
            None => {
                ind.ema_fast = c;
                ind.ema_slow = c;
                ind.ema_macro = c;
                ind.atr = (h - l).max(1e-12);
            }
            Some(prev) => {
                // Old V4 periods: fast 3, slow 7, macro 7, ATR 7.
                let a_fast = 2.0 / (3.0 + 1.0);
                let a_slow = 2.0 / (7.0 + 1.0);
                ind.ema_fast += a_fast * (c - ind.ema_fast);
                ind.ema_slow += a_slow * (c - ind.ema_slow);
                ind.ema_macro += a_slow * (c - ind.ema_macro);
                let tr = (h - l).max((h - prev).abs()).max((l - prev).abs());
                let atr_alpha = 2.0 / (7.0 + 1.0);
                ind.atr += atr_alpha * (tr - ind.atr);
            }
        }
        ind.prev_close = Some(c);
        ind.prev_ema_spread = ind.ema_spread;
        ind.ema_spread = ind.ema_fast - ind.ema_slow;
        ind.spread_expanding = ind.ema_spread.abs() > ind.prev_ema_spread.abs();

        ind.prev_m_hat = ind.m_hat;
        if c > 0.0 {
            if ind.ema_slow != 0.0 {
                ind.m_hat = (ind.ema_fast - ind.ema_slow) / ind.ema_slow * 100.0;
            }
            ind.p_hat = c;
        }
        ind.momentum_acceleration = ind.m_hat - ind.prev_m_hat;
        if ind.m_hat.abs() < ind.prev_m_hat.abs() {
            ind.momentum_peak_declining += 1;
        } else {
            ind.momentum_peak_declining = 0;
        }
        ind.momentum_past_peak = ind.momentum_peak_declining >= 1;
        ind.price_overextended = ind.p_hat != 0.0 && c > ind.p_hat * (1.0 + 0.08);

        if ind.atr > 0.0 && c > 0.0 {
            let m_hat_pct = (ind.m_hat / c) * 100.0 * 3.0;
            let atr_pct = (ind.atr / c) * 100.0;
            ind.signal_strength = if atr_pct > 0.0 { m_hat_pct.abs() / atr_pct } else { 0.0 };
        } else {
            ind.signal_strength = 0.0;
        }
    }

    /// Old V4 sets trend_confidence from drawdown depth + bounce fraction
    /// (runs inside indicator maintenance, using pre-update mcap state).
    fn refresh_trend_confidence(&mut self) {
        if let Some(dd) = self.drawdown() {
            let depth = ((dd - self.cfg.v4_dd_min) / 0.4).clamp(0.0, 1.0);
            let bounce = self.bounce_frac().clamp(0.0, 1.0);
            self.ind.trend_confidence = 0.5 * (1.0 - depth) + 0.5 * bounce;
        }
    }
}

impl Engine for V4Engine {
    fn update(&mut self, t: &Tick) -> Step {
        let cfg = self.cfg.clone();
        self.bar_count += 1;
        self.time = t.time;
        if self.start_time.is_none() {
            self.start_time = Some(t.time);
        }
        if t.market_cap_usd > 0.0 {
            self.market_cap_usd = t.market_cap_usd;
        }
        if t.pool_sol > 0.0 {
            self.pool_sol = t.pool_sol;
        }

        let prev_close = self.ind.prev_close;
        self.maintain_indicators(t);
        self.refresh_trend_confidence();

        if t.buy_volume + t.sell_volume > 0.0 {
            self.flow_window.push_back((t.buy_volume, t.sell_volume));
            let cap = 4 * (cfg.v4_flow_window_states.max(cfg.v4_flat_window_s) as usize);
            while self.flow_window.len() > cap {
                self.flow_window.pop_front();
            }
        }

        self.flatbox.push_back((t.time, self.mcap()));
        let cutoff = t.time - cfg.v4_flat_window_s as i64;
        while self.flatbox.front().is_some_and(|&(bt, _)| bt < cutoff) {
            self.flatbox.pop_front();
        }

        if prev_close.is_some_and(|p| t.close > p) {
            self.direction = Direction::Up;
        } else if prev_close.is_some_and(|p| t.close < p) {
            self.direction = Direction::Down;
        } else {
            self.direction = Direction::None;
        }

        let mut signal = Signal::None;
        let age_s = t.time - self.start_time.unwrap_or(t.time);

        if age_s < cfg.v4_warmup_s as i64 {
            self.peak_mcap = self.peak_mcap.max(self.mcap());
            self.regime = Regime::Idle;
        } else if self.state != State::Done && !self.in_position {
            self.peak_mcap = self.peak_mcap.max(self.mcap());
        }

        if !self.in_position && self.state != State::Done {
            match self.state {
                State::Warmup => {
                    let dd = self.drawdown();
                    if dd.is_some_and(|d| {
                        self.peak_mcap >= cfg.v4_min_peak_mcap
                            && age_s >= cfg.v4_min_age_s as i64
                            && d >= cfg.v4_dd_min
                            && d <= cfg.v4_dd_max
                    }) {
                        self.local_low = self.mcap();
                        self.flush_low = self.mcap();
                        self.state = if cfg.mode_is_bounce() { State::WaitBounce } else { State::WaitFlat };
                        self.regime = Regime::Exhaustion;
                    } else if dd.is_some_and(|d| d > cfg.v4_dd_max) {
                        self.state = State::Done;
                        self.regime = Regime::Reversal;
                    } else {
                        self.regime = Regime::Idle;
                    }
                }
                State::WaitBounce => {
                    self.regime = Regime::Exhaustion;
                    match self.drawdown() {
                        None => {}
                        Some(dd) if dd > cfg.v4_dd_max => {
                            self.state = State::Done;
                            self.regime = Regime::Reversal;
                        }
                        Some(dd) => {
                            let m = self.mcap();
                            if m > 0.0 && (self.local_low <= 0.0 || m < self.local_low) {
                                self.local_low = m;
                            }
                            if self.local_low > 0.0 && dd <= cfg.v4_dd_min - cfg.v4_bounce_depth {
                                if let Some(fr) = self.trailing_flow_ratio()
                                    && fr >= cfg.v4_flow_ratio
                                    && self.entries_used < cfg.v4_max_entries as u32
                                {
                                    signal = Signal::Buy;
                                    self.exit_reason.clear();
                                }
                            }
                        }
                    }
                }
                State::WaitFlat => {
                    self.regime = Regime::Exhaustion;
                    match self.drawdown() {
                        None => {}
                        Some(dd) if dd > cfg.v4_dd_max => {
                            self.state = State::Done;
                            self.regime = Regime::Reversal;
                        }
                        Some(_) => {
                            let m = self.mcap();
                            if m > 0.0 && (self.flush_low <= 0.0 || m < self.flush_low) {
                                self.flush_low = m;
                            }
                            if self.flatbox.len() >= 2 {
                                let (mut vmin, mut vmax) = (f64::INFINITY, f64::NEG_INFINITY);
                                let mut any = false;
                                for &(_, v) in &self.flatbox {
                                    if v > 0.0 {
                                        any = true;
                                        vmin = vmin.min(v);
                                        vmax = vmax.max(v);
                                    }
                                }
                                if any {
                                    let range_ok = (vmax - vmin) / vmin <= cfg.v4_flat_range_pct;
                                    let nnl_cut = t.time - cfg.v4_flat_no_new_low_s as i64;
                                    let no_new_low = self
                                        .flatbox
                                        .iter()
                                        .filter(|&&(bt, _)| bt >= nnl_cut)
                                        .all(|&(_, v)| v >= self.flush_low * 0.999);
                                    let window_full = self.flatbox.front().is_some_and(|&(bt, _)| {
                                        t.time - bt >= (cfg.v4_flat_window_s * 0.75) as i64
                                    });
                                    if range_ok
                                        && no_new_low
                                        && window_full
                                        && self.entries_used < cfg.v4_max_entries as u32
                                    {
                                        signal = Signal::Buy;
                                        self.exit_reason.clear();
                                    }
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        if self.in_position {
            self.regime = Regime::Continuation;
            let entry = self.entry_price;
            let trade_age = t.time - self.trade_open_time.unwrap_or(t.time);
            if entry > 0.0 && t.close > 0.0 {
                let tp = cfg.v4_tp_pct;
                if tp > 0.0 && t.close >= entry * (1.0 + tp / 100.0) {
                    signal = Signal::Exit;
                    self.exit_reason = "nuke_tp".into();
                } else if trade_age >= cfg.v4_jeet_grace_s as i64
                    && t.close <= entry * (1.0 - cfg.v4_jeet_tol / 100.0)
                {
                    signal = Signal::Exit;
                    self.exit_reason = "jeet_scratch".into();
                } else if trade_age > cfg.v4_max_hold_s as i64 {
                    signal = Signal::Exit;
                    self.exit_reason = "nuke_time_stop".into();
                }
            }
            if signal != Signal::Exit && t.high > self.peak_price {
                self.peak_price = t.high;
            }
        }

        if signal == Signal::Buy {
            self.state = State::In;
            self.entries_used += 1;
        }

        Step { time: t.time, signal, regime: self.regime, direction: self.direction, exit_reason: self.exit_reason.clone() }
    }

    fn notify_opened(&mut self, entry_price: f64) {
        self.in_position = true;
        self.entry_price = entry_price;
        self.peak_price = entry_price;
        self.trade_open_time = Some(self.time);
        self.exit_reason.clear();
    }

    fn notify_closed(&mut self) {
        self.in_position = false;
        self.entry_price = 0.0;
        self.peak_price = 0.0;
        self.trade_open_time = None;
        if self.state == State::In {
            self.state = if self.cfg.mode_is_bounce() { State::WaitBounce } else { State::WaitFlat };
            self.local_low = 0.0;
        }
    }

    fn in_position(&self) -> bool {
        self.in_position
    }

    fn snapshot(&self) -> Snapshot {
        Snapshot {
            regime: self.regime.as_str().into(),
            direction: self.direction.as_str().into(),
            bar_count: self.bar_count,
            trend_confidence: self.ind.trend_confidence,
            signal_strength: self.ind.signal_strength,
            s_effective: self.ind.signal_strength,
            m_hat: self.ind.m_hat,
            p_hat: self.ind.p_hat,
            atr: self.ind.atr,
            ema_fast: self.ind.ema_fast,
            ema_slow: self.ind.ema_slow,
            ema_macro: self.ind.ema_macro,
            v2: None,
        }
    }

    fn execution(&self) -> ExecutionPolicy {
        ExecutionPolicy::default()
    }

    fn set_holder_flow(&mut self, _events: &[HolderFlowEvent]) {}

    fn append_holder_flow(&mut self, _events: &[HolderFlowEvent]) {}

    fn calibration_log(&self) -> Vec<serde_json::Value> {
        Vec::new()
    }

    fn warmup_candles(&self) -> u64 {
        (self.cfg.warmup_bars as u64) / 4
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
            if let Some(dd) = self.drawdown() {
                fields.insert(
                    "v4_drawdown".into(),
                    field(
                        json!(r10(dd)),
                        json!(r10(cfg.v4_dd_min)),
                        "in_band",
                        json!(cfg.v4_dd_min <= dd && dd <= cfg.v4_dd_max),
                    ),
                );
                fields.insert("v4_dd_band_max".into(), field(json!(r10(dd)), json!(r10(cfg.v4_dd_max)), "<=", json!(null)));
                fields.insert("v4_bounce_trigger_dd".into(), field(json!(r10(dd)), json!(r10(cfg.v4_dd_min - cfg.v4_bounce_depth)), "<=", json!(null)));
            }
            fields.insert("v4_peak_mcap".into(), field(json!(r10(self.peak_mcap)), json!(r10(cfg.v4_min_peak_mcap)), ">=", json!(null)));
            fields.insert("v4_entries_used".into(), field(json!(self.entries_used), json!(cfg.v4_max_entries as i64), "<", json!(null)));
            if let Some(fr) = self.trailing_flow_ratio() {
                fields.insert("v4_trailing_flow_ratio".into(), field(json!(r10(fr)), json!(r10(cfg.v4_flow_ratio)), ">=", json!(null)));
            }
        } else if self.entry_price > 0.0 {
            let entry = self.entry_price;
            fields.insert("v4_tp_exit_level".into(), field(json!(r10(c)), json!(r10(entry * (1.0 + cfg.v4_tp_pct / 100.0))), ">=", json!(null)));
            fields.insert("v4_jeet_scratch_level".into(), field(json!(r10(c)), json!(r10(entry * (1.0 - cfg.v4_jeet_tol / 100.0))), "<=", json!(null)));
            if let Some(open_t) = self.trade_open_time {
                let age = self.time - open_t;
                fields.insert("v4_trade_age_vs_jeet_grace_s".into(), field(json!(age), json!(cfg.v4_jeet_grace_s as i64), ">=", json!(null)));
                fields.insert("v4_trade_age_vs_max_hold_s".into(), field(json!(age), json!(cfg.v4_max_hold_s as i64), ">", json!(null)));
            }
        }
        let mut state = json!({
            "m_hat": r10(self.ind.m_hat), "p_hat": r10(self.ind.p_hat),
            "trend_confidence": r10(self.ind.trend_confidence),
            "ema_fast_val": r10(self.ind.ema_fast), "ema_slow_val": r10(self.ind.ema_slow),
            "ema_macro_val": r10(self.ind.ema_macro), "atr_val": r10(self.ind.atr),
            "bar_count": self.bar_count,
        });
        if self.entry_price > 0.0
            && let Some(m) = state.as_object_mut()
        {
            m.insert("entry_price".into(), json!(r10(self.entry_price)));
            m.insert("peak_price".into(), json!(r10(self.peak_price)));
            m.insert("peak_gain_pct".into(), json!(r10((self.peak_price / self.entry_price - 1.0) * 100.0)));
        }
        (Value::Object(fields), cfg.to_json(), state)
    }

    fn version(&self) -> u8 {
        4
    }
}
