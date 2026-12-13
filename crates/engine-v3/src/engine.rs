//! `V3Engine`: V2 core + LAUNCH → DUMP → BOTTOM → ORGANIC lifecycle.

use std::collections::{BTreeMap, VecDeque};

use domain::{Direction, Engine, ExecutionPolicy, HolderFlowEvent, ParamMap, Regime, Signal, Snapshot, Step, Tick, V2Snapshot};
use engine_v2::core::{Core, Observation};
use engine_v2::kramers::Decision;

use crate::config::V3Config;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Launch = 0,
    Dump = 1,
    Bottom = 2,
    Organic = 3,
}

impl Phase {
    fn public(self) -> Regime {
        match self {
            Phase::Launch => Regime::Trend,
            Phase::Dump => Regime::Exhaustion,
            Phase::Bottom => Regime::Idle,
            Phase::Organic => Regime::Continuation,
        }
    }
}

/// EMA/ATR/momentum projection (old V3 `_maintain_v1_indicators` reads the
/// *previous* core posterior; the confidence projection matches V2's).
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

#[derive(Debug, Clone, Copy)]
struct FlowRow {
    time: i64,
    buy: f64,
    sell: f64,
}

pub struct V3Engine {
    cfg: V3Config,
    core: Core,
    warmup: u64,
    ind: Indicators,
    phase: Phase,
    launch_high: f64,
    dump_low: f64,
    bar_count: u64,
    time: i64,
    market_cap_usd: f64,
    regime: Regime,
    direction: Direction,
    exit_reason: String,
    decision: Decision,
    flow: VecDeque<FlowRow>,
    holder_flow: BTreeMap<i64, Vec<HolderFlowEvent>>,
    in_position: bool,
    entry_price: f64,
    peak_price: f64,
    kramers_down_streak: u32,
}

impl V3Engine {
    pub fn new(params: &ParamMap) -> Self {
        let cfg = V3Config::from_params(params);
        let core_cfg = cfg.core_config(params);
        let warmup = cfg.warmup_bars as u64;
        let core = Core::new(&core_cfg, warmup);
        V3Engine {
            decision: Decision::flat(core_cfg.tau_max.trunc()),
            cfg,
            core,
            warmup,
            ind: Indicators::default(),
            phase: Phase::Launch,
            launch_high: 0.0,
            dump_low: 0.0,
            bar_count: 0,
            time: 0,
            market_cap_usd: 0.0,
            regime: Regime::Idle,
            direction: Direction::None,
            exit_reason: String::new(),
            flow: VecDeque::new(),
            holder_flow: BTreeMap::new(),
            in_position: false,
            entry_price: 0.0,
            peak_price: 0.0,
            kramers_down_streak: 0,
        }
    }

    fn maintain_indicators(&mut self, t: &Tick, prev_mu: f64, prev_sigma_t: f64, prev_tau_max: f64, prev_dist: [f64; 7]) {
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
        ind.m_hat = prev_mu * 200.0;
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

        let mut entropy_sum = 0.0;
        let mut any = false;
        for &p in &prev_dist {
            if p > 0.0 {
                entropy_sum += p * p.ln();
                any = true;
            }
        }
        if any {
            let conf_entropy = 1.0 - (-entropy_sum) / 7.0_f64.ln();
            let mu_star = if prev_sigma_t > 0.0 { prev_sigma_t / prev_tau_max.max(1.0).sqrt() } else { 1e-6 };
            let mu_conf = if mu_star > 0.0 { (prev_mu.abs() / (5.0 * mu_star)).min(1.0) } else { 0.0 };
            ind.trend_confidence = (0.6 * conf_entropy + 0.4 * mu_conf).clamp(0.0, 1.0);
        }
    }

    fn push_flow(&mut self, t: &Tick) {
        if t.buy_volume + t.sell_volume <= 0.0 {
            return;
        }
        match self.flow.back_mut() {
            Some(last) if last.time == t.time => {
                last.buy = t.buy_volume;
                last.sell = t.sell_volume;
            }
            _ => {
                self.flow.push_back(FlowRow { time: t.time, buy: t.buy_volume, sell: t.sell_volume });
                if self.flow.len() > 600 {
                    self.flow.pop_front();
                }
            }
        }
    }

    fn window_flow(&self, window_seconds: i64) -> Option<(f64, f64)> {
        let cutoff = self.time - window_seconds;
        let (mut b, mut s) = (0.0, 0.0);
        for r in self.flow.iter().rev() {
            if r.time < cutoff {
                break;
            }
            b += r.buy;
            s += r.sell;
        }
        if b + s <= 0.0 { None } else { Some((b, s)) }
    }

    fn trailing_buy_ratio(&self, window_seconds: i64) -> Option<f64> {
        let (b, s) = self.window_flow(window_seconds)?;
        Some(b / (b + s + 1e-9))
    }

    fn has_recent_dev_sell(&self, window_seconds: i64) -> bool {
        let cutoff = self.time - window_seconds;
        self.holder_flow.range(cutoff..=self.time).flat_map(|(_, evs)| evs.iter()).any(|e| {
            e.side.eq_ignore_ascii_case("sell") && e.amount_usd >= self.cfg.v3_holder_flow_min_usd
        })
    }

    fn update_lifecycle(&mut self, t: &Tick) {
        let cfg = &self.cfg;
        match self.phase {
            Phase::Launch => {
                self.launch_high = self.launch_high.max(t.high);
                let gain = if t.close > 0.0 { self.launch_high / t.close - 1.0 } else { 0.0 };
                if self.launch_high > 0.0 && gain * 100.0 >= cfg.v3_launch_gain_min_pct {
                    self.phase = Phase::Dump;
                }
            }
            Phase::Dump => {
                if t.low > 0.0 && t.low <= self.launch_high * (1.0 - cfg.v3_dump_retrace_pct / 100.0) {
                    self.dump_low = t.low;
                    self.phase = Phase::Bottom;
                }
            }
            Phase::Bottom => {
                self.dump_low = if self.dump_low > 0.0 { self.dump_low.min(t.low) } else { t.low };
                match self.trailing_buy_ratio(cfg.v3_dump_window_seconds as i64) {
                    None => self.phase = Phase::Organic,
                    Some(br) if br > 1.0 - cfg.v3_dump_sell_ratio_min => self.phase = Phase::Organic,
                    _ => {}
                }
            }
            Phase::Organic => {
                if self.dump_low > 0.0 && t.low < self.dump_low * 0.85 {
                    self.dump_low = t.low;
                    self.phase = Phase::Bottom;
                }
            }
        }
    }

    fn passes_entry_gate(&mut self, c: f64) -> bool {
        let cfg = self.cfg.clone();
        let d = &self.decision;
        if d.direction != 1 || d.e_star <= 0.0 || d.p_up < cfg.v3_p_up_min {
            return false;
        }
        let Some(br) = self.trailing_buy_ratio(cfg.v3_organic_window_seconds as i64) else { return false };
        let Some((b, s)) = self.window_flow(cfg.v3_organic_window_seconds as i64) else { return false };
        if b + s < cfg.v3_organic_volume_min_sol || br < cfg.v3_organic_buy_ratio_min {
            return false;
        }
        let mcap = self.market_cap_usd;
        if mcap <= 0.0 || mcap < cfg.v3_mcap_entry_min_usd || mcap > cfg.v3_mcap_entry_max_usd {
            return false;
        }
        if self.core.sigma_t < cfg.v3_sigma_t_min {
            return false;
        }
        if cfg.v3_holder_flow_enable > 0.0
            && self.has_recent_dev_sell(cfg.v3_holder_flow_window_seconds as i64)
        {
            self.exit_reason = "holder_flow_block".into();
            return false;
        }
        let _ = c;
        true
    }

    fn check_exit(&mut self, c: f64) -> Option<String> {
        let cfg = self.cfg.clone();
        let entry = self.entry_price;
        if entry <= 0.0 {
            return None;
        }
        let tp = cfg.v3_takeprofit_pct;
        if tp > 0.0 && c >= entry * (1.0 + tp / 100.0) {
            return Some("v3_take_profit".into());
        }
        if cfg.v3_mcap_exit_usd > 0.0 && self.market_cap_usd >= cfg.v3_mcap_exit_usd {
            return Some("v3_mcap_band_exit".into());
        }
        let sl = cfg.v3_stoploss_pct;
        if sl > 0.0 && c <= entry * (1.0 - sl / 100.0) {
            return Some("v3_stop_loss".into());
        }
        if cfg.v3_kramers_down_persist > 0.0 && c <= entry * (1.0 - cfg.v3_kramers_offside_pct / 100.0) {
            let d = &self.decision;
            if d.p_down > d.p_up && d.p_down > d.p_zero && d.p_down >= 0.5 {
                self.kramers_down_streak += 1;
                if self.kramers_down_streak >= cfg.v3_kramers_down_persist as u32 {
                    return Some("v3_kramers_down_exit".into());
                }
            } else {
                self.kramers_down_streak = 0;
            }
        }
        if cfg.v3_holder_flow_enable > 0.0
            && self.has_recent_dev_sell(cfg.v3_holder_flow_window_seconds as i64)
        {
            return Some("v3_dev_sell_exit".into());
        }
        None
    }
}

impl Engine for V3Engine {
    fn update(&mut self, t: &Tick) -> Step {
        self.bar_count += 1;
        self.time = t.time;
        if t.market_cap_usd > 0.0 {
            self.market_cap_usd = t.market_cap_usd;
        }
        self.push_flow(t);

        let prev_close = self.ind.prev_close;
        let prev_mu = self.core.state.mu;
        let prev_sigma = self.core.sigma_t;
        let prev_tau = self.core.tau_max;
        let prev_dist = self.core.state.regime_dist;
        self.maintain_indicators(t, prev_mu, prev_sigma, prev_tau, prev_dist);

        let log_return = match prev_close {
            Some(p) if p > 0.0 && t.close > 0.0 => (t.close / p).ln(),
            _ => 0.0,
        };
        let spread = if t.open > 0.0 && t.close > 0.0 { (t.open / t.close).ln().abs() } else { 1e-3 };
        self.core.update(&Observation {
            log_return,
            volume: t.volume,
            signed_delta: t.buy_volume - t.sell_volume,
            spread,
        });
        if t.buy_volume + t.sell_volume > 0.0 {
            self.core.compute_potential();
        }

        self.update_lifecycle(t);
        let mu = self.core.state.mu;
        self.direction = if mu > 0.0 {
            Direction::Up
        } else if mu < 0.0 {
            Direction::Down
        } else {
            Direction::None
        };
        self.regime = self.phase.public();

        self.decision = self.core.decide();

        let mut signal = Signal::None;
        let min_warmup = self.warmup.max(16);
        if self.bar_count <= min_warmup {
            self.exit_reason.clear();
        } else if self.in_position {
            if let Some(reason) = self.check_exit(t.close) {
                self.exit_reason = reason;
                signal = Signal::Exit;
            }
        } else if self.phase == Phase::Organic && self.passes_entry_gate(t.close) {
            signal = Signal::Buy;
            self.exit_reason.clear();
        }

        if self.in_position && signal != Signal::Exit && t.high > self.peak_price {
            self.peak_price = t.high;
        }

        Step { time: t.time, signal, regime: self.regime, direction: self.direction, exit_reason: self.exit_reason.clone() }
    }

    fn notify_opened(&mut self, entry_price: f64) {
        self.in_position = true;
        self.entry_price = entry_price;
        self.peak_price = entry_price;
        self.kramers_down_streak = 0;
        self.exit_reason.clear();
    }

    fn notify_closed(&mut self) {
        self.in_position = false;
        self.entry_price = 0.0;
        self.peak_price = 0.0;
        self.kramers_down_streak = 0;
    }

    fn in_position(&self) -> bool {
        self.in_position
    }

    fn snapshot(&self) -> Snapshot {
        let d = &self.decision;
        let st = &self.core.state;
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
            v2: Some(V2Snapshot {
                k_up: d.k_up,
                k_down: d.k_down,
                p_up: d.p_up,
                p_down: d.p_down,
                p_zero: d.p_zero,
                e_star: d.e_star,
                n_star: d.n_star,
                tau: d.tau,
                decision_direction: d.direction,
                mu: st.mu,
                phi: st.phi,
                h: st.h,
                var_phi: st.var_phi,
                sigma_t: self.core.sigma_t,
                regime_code: st.regime.code() as i32,
            }),
        }
    }

    fn execution(&self) -> ExecutionPolicy {
        ExecutionPolicy::default()
    }

    fn set_holder_flow(&mut self, events: &[HolderFlowEvent]) {
        self.holder_flow.clear();
        for e in events {
            self.holder_flow.entry(e.time).or_default().push(e.clone());
        }
    }

    fn append_holder_flow(&mut self, events: &[HolderFlowEvent]) {
        for e in events {
            self.holder_flow.entry(e.time).or_default().push(e.clone());
        }
    }

    fn calibration_log(&self) -> Vec<serde_json::Value> {
        Vec::new()
    }

    fn warmup_candles(&self) -> u64 {
        self.warmup / 4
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
        let d = &self.decision;
        let c = price;
        let mut fields = serde_json::Map::new();
        if signal == "buy" {
            fields.insert("bar_count".into(), field(json!(self.bar_count), json!(self.warmup.max(16)), ">", json!(null)));
            fields.insert("trend_confidence".into(), field(json!(r10(self.ind.trend_confidence)), json!(cfg.entry_confidence_high), ">=", json!(null)));
            fields.insert("ema_macro_gate_price_vs_ema_macro".into(), field(json!(r10(c)), json!(r10(self.ind.ema_macro)), ">=", json!(null)));
            fields.insert("signal_strength_vs_S_strong".into(), field(json!(r10(self.ind.signal_strength)), json!(4.0), "<=", json!("blow_off_guard")));
            fields.insert("signal_strength_vs_S_strong_x1.2".into(), field(json!(r10(self.ind.signal_strength)), json!(4.0 * 1.2), ">=", json!(null)));
            fields.insert("v2_P_up".into(), field(json!(r10(d.p_up)), json!(r10(cfg.v3_p_up_min)), ">=", json!(null)));
            fields.insert("v2_E_star".into(), field(json!(r10(d.e_star)), json!(0.0), ">", json!(d.direction == 1 && d.e_star > 0.0)));
            fields.insert("v2_direction".into(), field(json!(d.direction), json!(1), "==", json!(null)));
            fields.insert("v2_sigma_t".into(), field(json!(r10(self.core.sigma_t)), json!(r10(cfg.v3_sigma_t_min)), ">=", json!(null)));
            if self.market_cap_usd > 0.0 {
                fields.insert("market_cap_usd".into(), field(json!(r10(self.market_cap_usd)), json!(null), "", json!(null)));
            }
            if cfg.v3_holder_flow_enable > 0.0 {
                let has_dev = self.has_recent_dev_sell(cfg.v3_holder_flow_window_seconds as i64);
                fields.insert(
                    "holder_flow_entry_window".into(),
                    field(
                        json!(if has_dev { "recent_dev_sell_present" } else { "no_recent_dev_sell" }),
                        json!(r10(cfg.v3_holder_flow_window_seconds)),
                        "s_clear",
                        json!(null),
                    ),
                );
            }
        } else {
            fields.insert("exit_trigger_price".into(), field(json!(r10(c)), json!(null), "", json!(null)));
            if self.entry_price > 0.0 {
                let entry = self.entry_price;
                fields.insert("tp_v2_exit_level".into(), field(json!(r10(c)), json!(r10(entry * (1.0 + cfg.v3_takeprofit_pct / 100.0))), ">=", json!(null)));
                let peak_gain = self.peak_price / entry - 1.0;
                fields.insert("gain_retrace_arm_peak_gain_pct".into(), field(json!(r10(peak_gain * 100.0)), json!(r10(cfg.v3_stoploss_pct)), ">=", json!(null)));
                fields.insert("v2_P_down".into(), field(json!(r10(d.p_down)), json!(0.5), ">=", json!(null)));
                fields.insert("v2_P_down_vs_P_up".into(), field(json!(r10(d.p_down)), json!(r10(d.p_up)), ">", json!(null)));
                fields.insert("v2_P_down_vs_P_zero".into(), field(json!(r10(d.p_down)), json!(r10(d.p_zero)), ">", json!(null)));
                fields.insert("exit_regime".into(), field(json!(self.regime.as_str()), json!(null), "", json!(null)));
            }
            if cfg.v3_holder_flow_enable > 0.0 {
                fields.insert(
                    "holder_flow_exit_window".into(),
                    field(json!("dev_sell_scanned"), json!(r10(cfg.v3_holder_flow_window_seconds)), "s_window", json!(null)),
                );
            }
        }
        let st = &self.core.state;
        let mut state = json!({
            "v2_x": r10(st.x), "v2_mu": r10(st.mu), "v2_h": r10(st.h),
            "v2_phi": r10(st.phi), "v2_ell": r10(st.ell), "v2_var_phi": r10(st.var_phi),
            "v2_sigma_t": r10(self.core.sigma_t),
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
        3
    }
}
