//! `V6Engine`: insider-dump absorption state machine.

use domain::{Direction, Engine, ExecutionPolicy, HolderFlowEvent, Regime, Signal, Snapshot, Step, Tick};

use crate::config::V6Config;

/// Verified-insider sell classes (old `_INSIDER_TAGS`).
const INSIDER_TAGS: [&str; 4] = ["dev", "sniper", "bundler", "rat_trader"];

fn qualifying(e: &HolderFlowEvent) -> bool {
    e.side.eq_ignore_ascii_case("sell")
        && INSIDER_TAGS.contains(&e.tag.to_lowercase().as_str())
        && e.amount_usd.is_finite()
        && e.amount_usd >= 1e-12
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Idle = 0,
    Absorb = 1,
    Dead = 2,
    Ready = 3,
    In = 4,
}

/// EMA/ATR/momentum projection (old V6 `_maintain_v1_indicators`).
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

pub struct V6Engine {
    cfg: V6Config,
    ind: Indicators,
    events: Vec<HolderFlowEvent>,
    event_times: Vec<i64>,
    delivered_idx: usize,
    state: State,
    bar_count: u64,
    time: i64,
    event_t0: i64,
    event_p0: f64,
    event_sol: f64,
    post_sell_vol: f64,
    window_low: f64,
    trade_open_time: Option<i64>,
    regime: Regime,
    direction: Direction,
    exit_reason: String,
    in_position: bool,
    entry_price: f64,
    peak_price: f64,
}

impl V6Engine {
    pub fn new(cfg: V6Config) -> Self {
        V6Engine {
            cfg,
            ind: Indicators::default(),
            events: Vec::new(),
            event_times: Vec::new(),
            delivered_idx: 0,
            state: State::Idle,
            bar_count: 0,
            time: 0,
            event_t0: 0,
            event_p0: 0.0,
            event_sol: 0.0,
            post_sell_vol: 0.0,
            window_low: 0.0,
            trade_open_time: None,
            regime: Regime::Idle,
            direction: Direction::None,
            exit_reason: String::new(),
            in_position: false,
            entry_price: 0.0,
            peak_price: 0.0,
        }
    }

    fn maintain_indicators(&mut self, t: &Tick) {
        let (h, l, c) = (t.high, t.low, t.close);
        let ind = &mut self.ind;
        match ind.prev_close {
            None => {
                ind.ema_fast = c;
                ind.ema_slow = c;
                ind.ema_macro = c;
                ind.atr = (h - l).max(1e-12);
            }
            Some(prev) => {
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
        if ind.ema_slow != 0.0 {
            ind.m_hat = (ind.ema_fast - ind.ema_slow) / ind.ema_slow * 100.0;
        }
        if c > 0.0 {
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

    fn refresh_trend_confidence(&mut self) {
        if matches!(self.state, State::Absorb | State::Ready | State::In) && self.event_p0 > 0.0 {
            let hold_frac = (1.0 - self.window_low / self.event_p0 / self.cfg.v6_absorb_dd.max(1e-9)).clamp(0.0, 1.0);
            self.ind.trend_confidence = 0.5 + 0.5 * hold_frac;
        } else {
            self.ind.trend_confidence = 0.0;
        }
    }

    fn price_of_event(&self) -> f64 {
        if self.ind.p_hat > 0.0 { self.ind.p_hat } else { 0.0 }
    }

    /// Consume qualifying events with `time <= now`; returns true when a
    /// new qualifying event (≥ min USD) was delivered on this state.
    fn deliver_events(&mut self, now: i64) -> bool {
        let mut newly = false;
        while self.delivered_idx < self.event_times.len() && self.event_times[self.delivered_idx] <= now {
            let ev = self.events[self.delivered_idx].clone();
            self.delivered_idx += 1;
            if !qualifying(&ev) {
                continue;
            }
            if ev.amount_usd < self.cfg.v6_min_event_usd {
                continue;
            }
            newly = true;
            self.event_t0 = ev.time;
            self.event_p0 = self.price_of_event();
            self.event_sol = if ev.amount_sol > 0.0 { ev.amount_sol } else { 0.0 };
            self.post_sell_vol = 0.0;
            self.window_low = self.event_p0;
            if self.state != State::In {
                self.state = State::Absorb;
            }
        }
        newly
    }
}

impl Engine for V6Engine {
    fn update(&mut self, t: &Tick) -> Step {
        let cfg = self.cfg.clone();
        self.bar_count += 1;
        self.time = t.time;

        let prev_close = self.ind.prev_close;
        self.maintain_indicators(t);
        self.refresh_trend_confidence();

        if t.sell_volume > 0.0 && self.state == State::Absorb && self.event_t0 != 0 {
            self.post_sell_vol += t.sell_volume;
        }
        let new_event = self.deliver_events(t.time);

        if prev_close.is_some_and(|p| t.close > p) {
            self.direction = Direction::Up;
        } else if prev_close.is_some_and(|p| t.close < p) {
            self.direction = Direction::Down;
        } else {
            self.direction = Direction::None;
        }

        let mut signal = Signal::None;

        if self.in_position {
            if new_event {
                signal = Signal::Exit;
                self.exit_reason = "dev_resell_exit".into();
                if self.state == State::Absorb {
                    self.trade_open_time = None;
                }
            }
            if signal != Signal::Exit {
                self.regime = Regime::Continuation;
                let entry = self.entry_price;
                let trade_age = t.time - self.trade_open_time.unwrap_or(t.time);
                if entry > 0.0 && t.close > 0.0 {
                    let tp = cfg.v6_tp_pct;
                    if tp > 0.0 && t.close >= entry * (1.0 + tp / 100.0) {
                        signal = Signal::Exit;
                        self.exit_reason = "absorb_tp".into();
                    } else if trade_age >= cfg.v6_scratch_grace_s as i64
                        && t.close <= entry * (1.0 - cfg.v6_scratch_tol / 100.0)
                    {
                        signal = Signal::Exit;
                        self.exit_reason = "absorb_scratch".into();
                    } else if trade_age > cfg.v6_max_hold_s as i64 {
                        signal = Signal::Exit;
                        self.exit_reason = "absorb_time_stop".into();
                    }
                }
                if signal != Signal::Exit && t.high > self.peak_price {
                    self.peak_price = t.high;
                }
            }
        } else if self.state == State::Absorb && self.event_t0 != 0 {
            self.regime = Regime::Exhaustion;
            if t.close > 0.0 && (self.window_low <= 0.0 || t.close < self.window_low) {
                self.window_low = t.close;
            }
            if self.event_p0 > 0.0 && self.window_low < self.event_p0 * (1.0 - cfg.v6_absorb_dd) {
                self.state = State::Dead;
            } else {
                let b_ok = self.event_sol <= 0.0 || self.post_sell_vol <= cfg.v6_post_sell_mult * self.event_sol;
                if t.time - self.event_t0 >= cfg.v6_absorb_window_s as i64 {
                    self.state = if b_ok { State::Ready } else { State::Dead };
                }
            }
        } else if self.state == State::Ready {
            self.regime = Regime::Trend;
            if self.event_p0 > 0.0 && t.close >= self.event_p0 * (1.0 + cfg.v6_reclaim_pct / 100.0) {
                signal = Signal::Buy;
                self.exit_reason.clear();
                self.state = State::In;
            }
        } else if matches!(self.state, State::Idle | State::Dead) {
            self.regime = Regime::Idle;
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
            self.state = State::Idle;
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

    fn set_holder_flow(&mut self, events: &[HolderFlowEvent]) {
        let mut kept: Vec<HolderFlowEvent> = events.iter().filter(|e| qualifying(e)).cloned().collect();
        kept.sort_by_key(|e| e.time);
        self.event_times = kept.iter().map(|e| e.time).collect();
        self.events = kept;
        self.delivered_idx = 0;
    }

    fn append_holder_flow(&mut self, events: &[HolderFlowEvent]) {
        for e in events {
            if !qualifying(e) {
                continue;
            }
            if self.event_times.contains(&e.time) {
                continue;
            }
            let idx = self.event_times.partition_point(|&x| x < e.time);
            self.events.insert(idx, e.clone());
            self.event_times.insert(idx, e.time);
        }
    }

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
            let reclaim = if self.event_p0 > 0.0 {
                json!(r10(self.event_p0 * (1.0 + cfg.v6_reclaim_pct / 100.0)))
            } else {
                Value::Null
            };
            fields.insert("v6_reclaim_price".into(), field(json!(r10(c)), reclaim, ">=", json!(null)));
            let breakdown = if self.event_p0 > 0.0 {
                json!(r10(self.event_p0 * (1.0 - cfg.v6_absorb_dd)))
            } else {
                Value::Null
            };
            fields.insert("v6_window_low_vs_breakdown".into(), field(json!(r10(self.window_low)), breakdown, ">=", json!(null)));
            let post_cap = if self.event_sol > 0.0 {
                json!(r10(cfg.v6_post_sell_mult * self.event_sol))
            } else {
                Value::Null
            };
            fields.insert("v6_post_sell_vol".into(), field(json!(r10(self.post_sell_vol)), post_cap, "<=", json!(null)));
        } else if self.entry_price > 0.0 {
            let entry = self.entry_price;
            fields.insert("v6_tp_exit_level".into(), field(json!(r10(c)), json!(r10(entry * (1.0 + cfg.v6_tp_pct / 100.0))), ">=", json!(null)));
            fields.insert("v6_scratch_exit_level".into(), field(json!(r10(c)), json!(r10(entry * (1.0 - cfg.v6_scratch_tol / 100.0))), "<=", json!(null)));
            if let Some(open_t) = self.trade_open_time {
                let age = self.time - open_t;
                fields.insert("v6_trade_age_vs_scratch_grace_s".into(), field(json!(age), json!(cfg.v6_scratch_grace_s as i64), ">=", json!(null)));
                fields.insert("v6_trade_age_vs_max_hold_s".into(), field(json!(age), json!(cfg.v6_max_hold_s as i64), ">", json!(null)));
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
        6
    }
}
