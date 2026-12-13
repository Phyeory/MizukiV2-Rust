//! `V2Engine`: drives the core per intra-candle state, maintains the
//! auxiliary indicators the entry gate reads, and runs the exit cascade.

use domain::{Direction, Engine, ExecutionPolicy, HolderFlowEvent, Regime, Signal, Snapshot, Step, Tick, V2Snapshot};

use crate::config::{ResolvedV2, V2Config};
use crate::core::{Core, Observation};
use crate::exits::{self, ExitContext};
use crate::flow::{FlowHistory, HolderFlowIndex};
use crate::kramers::Decision;
use crate::percoin::PerCoin;
use crate::regime::Regime as V2Regime;

/// Indicators maintained alongside the core (EMA/ATR/confidence).
#[derive(Debug, Clone, Default)]
pub(crate) struct Indicators {
    prev_close: Option<f64>,
    pub ema_fast: f64,
    pub ema_slow: f64,
    pub ema_macro: f64,
    pub atr: f64,
    pub m_hat: f64,
    pub p_hat: f64,
    pub signal_strength: f64,
    pub trend_confidence: f64,
}

/// Open long position bookkeeping shared by the exit rules.
#[derive(Debug, Clone, Default)]
pub(crate) struct Position {
    pub entry: f64,
    pub peak: f64,
    pub opened_at: i64,
    pub breakeven_armed: bool,
    pub evr_vetoed: bool,
    pub rate_split_streak: u32,
}

pub struct V2Engine {
    resolved: ResolvedV2,
    warmup: u64,
    core: Core,
    ind: Indicators,
    position: Option<Position>,
    bar_count: u64,
    time: i64,
    last_tick: Option<Tick>,
    market_cap_usd: f64,
    regime: Regime,
    direction: Direction,
    reversal_bar_count: u32,
    no_long_streak: u32,
    exit_reason: String,
    decision: Decision,
    flow: FlowHistory,
    holder_flow: HolderFlowIndex,
    percoin: Option<PerCoin>,
}

impl V2Engine {
    pub fn new(resolved: ResolvedV2) -> Self {
        let warmup = resolved.warmup_intakes();
        let core = Core::new(&resolved.cfg, warmup);
        let percoin = resolved.percoin_enabled().then(|| PerCoin::new(&resolved.cfg));
        V2Engine {
            warmup,
            core,
            ind: Indicators::default(),
            position: None,
            bar_count: 0,
            time: 0,
            last_tick: None,
            market_cap_usd: 0.0,
            regime: Regime::Idle,
            direction: Direction::None,
            reversal_bar_count: 0,
            no_long_streak: 0,
            exit_reason: String::new(),
            decision: Decision::flat(resolved.cfg.tau_max.trunc()),
            flow: FlowHistory::default(),
            holder_flow: HolderFlowIndex::default(),
            percoin,
            resolved,
        }
    }

    fn cfg(&self) -> &V2Config {
        &self.resolved.cfg
    }

    /// Indicators read the PREVIOUS core state (they run before the core
    /// update, as in the original adapter) — the entry gate depends on it.
    fn maintain_indicators(&mut self, t: &Tick) {
        let (h, l, c) = (t.high, t.low, t.close);
        let ind = &mut self.ind;
        match ind.prev_close {
            None => {
                ind.ema_fast = c;
                ind.ema_slow = c;
                ind.ema_macro = c;
                ind.atr = h - l;
            }
            Some(prev) => {
                ind.ema_fast += 0.5 * (c - ind.ema_fast);
                ind.ema_slow += 0.25 * (c - ind.ema_slow);
                ind.ema_macro += 0.25 * (c - ind.ema_macro);
                let tr = (h - l).max((h - prev).abs()).max((l - prev).abs());
                ind.atr += 0.25 * (tr - ind.atr);
            }
        }
        ind.prev_close = Some(c);

        let st = &self.core.state;
        ind.m_hat = st.mu * 200.0;
        if c > 0.0 {
            ind.p_hat = c;
        }
        ind.signal_strength = if ind.atr > 0.0 && c > 0.0 {
            let m_pct = (ind.m_hat / c) * 100.0 * 3.0;
            let atr_pct = (ind.atr / c) * 100.0;
            if atr_pct > 0.0 { m_pct.abs() / atr_pct } else { 0.0 }
        } else {
            0.0
        };

        let mut entropy_sum = 0.0;
        let mut any = false;
        for &p in &st.regime_dist {
            if p > 0.0 {
                entropy_sum += p * p.ln();
                any = true;
            }
        }
        ind.trend_confidence = if any {
            let conf_entropy = 1.0 - (-entropy_sum) / 7.0_f64.ln();
            let sigma_t = self.core.sigma_t;
            let mu_star = if sigma_t > 0.0 { sigma_t / self.core.tau_max.max(1.0).sqrt() } else { 1e-6 };
            let mu_conf = if mu_star > 0.0 { (st.mu.abs() / (5.0 * mu_star)).min(1.0) } else { 0.0 };
            (0.6 * conf_entropy + 0.4 * mu_conf).clamp(0.0, 1.0)
        } else {
            0.0
        };
    }

    fn entry_gate(&self, c: f64) -> bool {
        let cfg = self.cfg();
        let d = &self.decision;
        if self.ind.trend_confidence < cfg.entry_confidence_high || d.p_up < cfg.v2_p_up_min {
            return false;
        }
        if cfg.v2_sigma_t_min > 0.0 && self.core.sigma_t < cfg.v2_sigma_t_min {
            return false;
        }
        if d.direction != 1 || c < self.ind.ema_macro {
            return false;
        }
        !(cfg.iter05_decay_entry_block > 0.0
            && self.core.decay_neg_count as f64 >= cfg.iter05_decay_window_thresh * cfg.iter05_decay_window)
    }

    fn mcap_blocked(&self) -> bool {
        let (m, cfg) = (self.market_cap_usd, self.cfg());
        m > 0.0
            && ((cfg.mcap_low_usd > 0.0 && m < cfg.mcap_low_usd) || (cfg.mcap_high_usd > 0.0 && m > cfg.mcap_high_usd))
    }

    fn try_entry(&mut self, c: f64) -> Signal {
        if !(self.decision.direction == 1 && self.decision.e_star > 0.0) {
            return Signal::None;
        }
        let cfg = &self.resolved.cfg;
        if self.mcap_blocked() {
            self.exit_reason = "mcap_bound_block".into();
            return Signal::None;
        }
        if cfg.v2_holder_flow_entry_block > 0.0 {
            let window = cfg.v2_holder_flow_entry_window_seconds as i64;
            if let Some(ev) = self.holder_flow.recent_dev_sell(self.time, window, cfg) {
                self.exit_reason = format!("holder_flow_block:{}", short_wallet(&ev.wallet));
                return Signal::None;
            }
        }
        if self.entry_gate(c) {
            self.exit_reason.clear();
            self.no_long_streak = 0;
            return Signal::Buy;
        }
        Signal::None
    }
}

pub(crate) fn short_wallet(w: &str) -> &str {
    w.get(..8).unwrap_or(w)
}

impl Engine for V2Engine {
    fn update(&mut self, t: &Tick) -> Step {
        self.bar_count += 1;
        self.time = t.time;
        self.last_tick = Some(*t);
        if t.market_cap_usd > 0.0 {
            self.market_cap_usd = t.market_cap_usd;
        }
        self.flow.record(t);
        if let Some(pc) = self.percoin.as_mut() {
            pc.observe(t, &self.resolved, &mut self.core);
        }

        let prev_close = self.ind.prev_close;
        self.maintain_indicators(t);
        let (o, c) = (t.open, t.close);
        let log_return = match prev_close {
            Some(p) if p > 0.0 && c > 0.0 => (c / p).ln(),
            _ => 0.0,
        };
        let spread = if o > 0.0 && c > 0.0 { (o / c).ln().abs() } else { 1e-3 };
        self.core.update(&Observation {
            log_return,
            volume: t.volume,
            signed_delta: t.buy_volume - t.sell_volume,
            spread,
        });
        if t.buy_volume + t.sell_volume > 0.0 {
            self.core.compute_potential();
        }

        let v2_regime = self.core.state.regime;
        self.reversal_bar_count = if v2_regime == V2Regime::Reversal { self.reversal_bar_count + 1 } else { 0 };
        self.regime = v2_regime.public();
        let mu = self.core.state.mu;
        self.direction = if mu > 0.0 {
            Direction::Up
        } else if mu < 0.0 {
            Direction::Down
        } else {
            Direction::None
        };

        self.decision = self.core.decide();
        if self.decision.direction == 1 && self.decision.e_star > 0.0 {
            self.no_long_streak = 0;
        } else {
            self.no_long_streak += 1;
        }

        let signal = if self.bar_count <= self.warmup.max(400) {
            self.exit_reason.clear();
            Signal::None
        } else if self.position.is_some() {
            let ctx = ExitContext {
                cfg: &self.resolved.cfg,
                tick: t,
                decision: &self.decision,
                trend_confidence: self.ind.trend_confidence,
                reversal_active: self.regime == Regime::Reversal,
                reversal_bar_count: self.reversal_bar_count,
                no_long_streak: self.no_long_streak,
                flow: &self.flow,
                holder_flow: &self.holder_flow,
                gain_arm_pct: self.percoin.as_ref().map_or(self.resolved.cfg.gain_retrace_arm_pct, PerCoin::gain_arm_pct),
            };
            let pos = self.position.as_mut().map(|p| exits::evaluate(&ctx, p));
            match pos.flatten() {
                Some(reason) => {
                    self.exit_reason = reason;
                    Signal::Exit
                }
                None => Signal::None,
            }
        } else {
            self.try_entry(c)
        };

        if let Some(p) = self.position.as_mut().filter(|p| signal != Signal::Exit && t.high > p.peak) {
            p.peak = t.high;
        }
        Step {
            time: t.time,
            signal,
            regime: self.regime,
            direction: self.direction,
            exit_reason: self.exit_reason.clone(),
        }
    }

    fn notify_opened(&mut self, entry_price: f64) {
        self.position =
            Some(Position { entry: entry_price, peak: entry_price, opened_at: self.time, ..Position::default() });
    }

    fn notify_closed(&mut self) {
        self.position = None;
        self.no_long_streak = 0;
    }

    fn in_position(&self) -> bool {
        self.position.is_some()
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
        let c = self.cfg();
        ExecutionPolicy {
            entry_delay_seconds: c.v2_entry_delay_seconds.max(0.0),
            exit_delay_seconds: c.v2_exit_delay_seconds.max(0.0),
            exit_delay_armed_only: c.v2_exit_delay_armed_only > 0.0,
        }
    }

    fn set_holder_flow(&mut self, events: &[HolderFlowEvent]) {
        self.holder_flow = HolderFlowIndex::default();
        self.holder_flow.extend(events);
    }

    fn append_holder_flow(&mut self, events: &[HolderFlowEvent]) {
        self.holder_flow.extend(events);
    }

    fn calibration_log(&self) -> Vec<serde_json::Value> {
        self.percoin.as_ref().map(PerCoin::log).unwrap_or_default()
    }

    fn warmup_candles(&self) -> u64 {
        self.warmup / 4
    }

    fn holder_flow_exit(&self, now: i64) -> Option<String> {
        let cfg = self.cfg();
        if cfg.v2_holder_flow_exit_enable <= 0.0 {
            return None;
        }
        let window = cfg.v2_holder_flow_exit_window_seconds as i64;
        self.holder_flow
            .recent_dev_sell(now.max(self.time), window, cfg)
            .map(|e| format!("dev_sell_exit:{}", short_wallet(&e.wallet)))
    }

    fn signal_capture(
        &self,
        signal: &str,
        price: f64,
    ) -> (serde_json::Value, serde_json::Value, serde_json::Value) {
        use serde_json::{Value, json};
        let r10 = |v: f64| -> f64 { (v * 1e10).round() / 1e10 };
        let field = |live: serde_json::Value, threshold: serde_json::Value, cmp: &str, passed: serde_json::Value| {
            json!({"live_value": live, "threshold": threshold, "comparison": cmp, "passed": passed})
        };
        let cfg = self.cfg();
        let d = &self.decision;
        let c = price;
        let mut fields = serde_json::Map::new();
        if signal == "buy" {
            fields.insert(
                "bar_count".into(),
                field(json!(self.bar_count), json!(self.warmup.max(400)), ">", json!(null)),
            );
            fields.insert("trend_confidence".into(), field(json!(r10(self.ind.trend_confidence)), json!(cfg.entry_confidence_high), ">=", json!(null)));
            fields.insert("ema_macro_gate_price_vs_ema_macro".into(), field(json!(r10(c)), json!(r10(self.ind.ema_macro)), ">=", json!(null)));
            fields.insert("signal_strength_vs_S_strong".into(), field(json!(r10(self.ind.signal_strength)), json!(4.0), "<=", json!("blow_off_guard")));
            fields.insert("signal_strength_vs_S_strong_x1.2".into(), field(json!(r10(self.ind.signal_strength)), json!(4.0 * 1.2), ">=", json!(null)));
            fields.insert("v2_P_up".into(), field(json!(r10(d.p_up)), json!(r10(cfg.v2_p_up_min)), ">=", json!(null)));
            fields.insert(
                "v2_E_star".into(),
                field(json!(r10(d.e_star)), json!(0.0), ">", json!(d.direction == 1 && d.e_star > 0.0)),
            );
            fields.insert("v2_direction".into(), field(json!(d.direction), json!(1), "==", json!(null)));
            fields.insert("v2_sigma_t".into(), field(json!(r10(self.core.sigma_t)), json!(r10(cfg.v2_sigma_t_min)), ">=", json!(null)));
            if cfg.iter05_decay_window > 0.0 {
                fields.insert(
                    "iter05_mu_dot_neg_frac".into(),
                    field(
                        json!(r10(self.core.decay_neg_count as f64 / cfg.iter05_decay_window)),
                        json!(r10(cfg.iter05_decay_window_thresh)),
                        "<",
                        json!(null),
                    ),
                );
            }
            if self.market_cap_usd > 0.0 {
                fields.insert("market_cap_usd".into(), field(json!(r10(self.market_cap_usd)), json!(null), "", json!(null)));
                if cfg.mcap_low_usd > 0.0 {
                    fields.insert("mcap_low_gate".into(), field(json!(r10(self.market_cap_usd)), json!(r10(cfg.mcap_low_usd)), ">=", json!(null)));
                }
                if cfg.mcap_high_usd > 0.0 {
                    fields.insert("mcap_high_gate".into(), field(json!(r10(self.market_cap_usd)), json!(r10(cfg.mcap_high_usd)), "<=", json!(null)));
                }
            }
            if cfg.v2_holder_flow_entry_block > 0.0 {
                let has_dev = self
                    .holder_flow
                    .recent_dev_sell(self.time, cfg.v2_holder_flow_entry_window_seconds as i64, cfg)
                    .is_some();
                fields.insert(
                    "holder_flow_entry_window".into(),
                    field(
                        json!(if has_dev { "recent_dev_sell_present" } else { "no_recent_dev_sell" }),
                        json!(r10(cfg.v2_holder_flow_entry_window_seconds)),
                        "s_clear",
                        json!(null),
                    ),
                );
            }
        } else {
            fields.insert("exit_trigger_price".into(), field(json!(r10(c)), json!(null), "", json!(null)));
            if let Some(pos) = &self.position {
                let entry = pos.entry;
                if entry > 0.0 {
                    let lerp = |lo: f64, hi: f64| {
                        domain::position::confidence_lerp(lo, hi, self.ind.trend_confidence, cfg.confidence_low, cfg.confidence_high)
                    };
                    let tp = domain::position::effective_takeprofit_pct(
                        cfg.takeprofit_pct,
                        cfg.takeprofit_pct_low,
                        cfg.takeprofit_pct_high,
                        lerp,
                    );
                    if tp > 0.0 {
                        fields.insert("tp_v2_exit_level".into(), field(json!(r10(c)), json!(r10(entry * (1.0 + tp / 100.0))), ">=", json!(null)));
                    }
                    let peak_gain = pos.peak / entry - 1.0;
                    let floor_gain = peak_gain * (1.0 - cfg.gain_retrace_give_frac);
                    let arm_pct = self.percoin.as_ref().map_or(cfg.gain_retrace_arm_pct, PerCoin::gain_arm_pct);
                    fields.insert("gain_retrace_arm_peak_gain_pct".into(), field(json!(r10(peak_gain * 100.0)), json!(r10(arm_pct)), ">=", json!(null)));
                    fields.insert("gain_retrace_exit_level".into(), field(json!(r10(c)), json!(r10(entry * (1.0 + floor_gain))), "<=", json!(null)));
                    fields.insert("breakeven_scratch_exit_level".into(), field(json!(r10(c)), json!(r10(entry * (1.0 + cfg.breakeven_buffer_pct / 100.0))), ">=", json!(null)));
                    fields.insert(
                        "breakeven_scratch_arm_level".into(),
                        field(json!(if pos.breakeven_armed { "armed" } else { "not_armed" }), json!(r10(cfg.breakeven_arm_dd_pct)), "% dd", json!(null)),
                    );
                    if cfg.v2_rate_split_enable > 0.0 {
                        fields.insert("v2_rate_split_s".into(), field(json!(r10(d.down_split())), json!(r10(cfg.v2_rate_split_theta)), ">=", json!(null)));
                        fields.insert("v2_rate_split_streak".into(), field(json!(pos.rate_split_streak), json!(cfg.v2_rate_split_persist as i64), ">=", json!(null)));
                    }
                    fields.insert("v2_P_down".into(), field(json!(r10(d.p_down)), json!(0.5), ">=", json!(null)));
                    fields.insert("v2_P_down_vs_P_up".into(), field(json!(r10(d.p_down)), json!(r10(d.p_up)), ">", json!(null)));
                    fields.insert("v2_P_down_vs_P_zero".into(), field(json!(r10(d.p_down)), json!(r10(d.p_zero)), ">", json!(null)));
                    let bf_e = if d.e_star <= -900.0 { Value::Null } else { json!(r10(d.e_star)) };
                    fields.insert(
                        "v2_bayesian_flip_E_star".into(),
                        field(bf_e.clone(), json!(0.0), ">", json!(d.direction != 1 && bf_e.is_number() && d.e_star > 0.0)),
                    );
                    if cfg.no_long_exit_bars > 0.0 {
                        fields.insert("kelly_flat_streak".into(), field(json!(self.no_long_streak), json!(cfg.no_long_exit_bars as i64), ">=", json!(null)));
                        fields.insert("kelly_flat_offside_level".into(), field(json!(r10(c)), json!(r10(entry * (1.0 - cfg.no_long_offside_pct / 100.0))), "<=", json!(null)));
                        fields.insert("kelly_flat_mu_neg_frac".into(), field(json!(null), json!(0.0), ">=", json!(null)));
                    }
                    if cfg.v2_evr_enable > 0.0 {
                        fields.insert("evr_confirm_level".into(), field(json!(r10(pos.peak)), json!(r10(entry * (1.0 + cfg.v2_evr_confirm_pct / 100.0))), "<", json!(null)));
                        fields.insert("evr_offside_level".into(), field(json!(r10(c)), json!(r10(entry * (1.0 - cfg.v2_evr_offside_min_pct / 100.0))), "<=", json!(null)));
                        if let Some(ratio) = self.flow.buy_ratio(self.time, cfg.v2_evr_flow_window as i64, cfg.v2_evr_volume_min_sol) {
                            fields.insert("evr_trailing_buy_ratio".into(), field(json!(r10(ratio)), json!(r10(cfg.v2_evr_buy_ratio_max)), "<", json!(null)));
                        }
                        if let Some(share) = self.flow.max_second_sell_share(self.time, cfg.v2_evr_skip_conc_window as i64, cfg.v2_evr_volume_min_sol) {
                            fields.insert("evr_maxsec_sell_share".into(), field(json!(r10(share)), json!(r10(cfg.v2_evr_skip_sell_conc_min)), "<=", json!(null)));
                        }
                    }
                    fields.insert("reversal_bar_count".into(), field(json!(self.reversal_bar_count), json!(cfg.reversal_exit_bars as i64), ">=", json!(null)));
                }
            }
            if cfg.v2_holder_flow_exit_enable > 0.0 {
                fields.insert(
                    "holder_flow_exit_window".into(),
                    field(json!("dev_sell_scanned"), json!(r10(cfg.v2_holder_flow_exit_window_seconds)), "s_window", json!(null)),
                );
            }
            fields.insert("exit_regime".into(), field(json!(self.regime.as_str()), json!(null), "", json!(null)));
        }

        // Coefficients: full cfg via the knob JSON (dashboard names).
        let coeffs = cfg.to_json();

        // Engine state: posterior + indicators + counters.
        let st = &self.core.state;
        let mut state = json!({
            "v2_x": r10(st.x), "v2_mu": r10(st.mu), "v2_h": r10(st.h),
            "v2_phi": r10(st.phi), "v2_ell": r10(st.ell), "v2_var_phi": r10(st.var_phi),
            "v2_regime": r10(st.regime.code() as f64),
            "v2_sigma_t": r10(self.core.sigma_t),
            "v2_mu_dot": r10(self.core.mu_dot),
            "m_hat": r10(self.ind.m_hat), "p_hat": r10(self.ind.p_hat),
            "trend_confidence": r10(self.ind.trend_confidence),
            "ema_fast_val": r10(self.ind.ema_fast), "ema_slow_val": r10(self.ind.ema_slow),
            "ema_macro_val": r10(self.ind.ema_macro), "atr_val": r10(self.ind.atr),
            "bar_count": self.bar_count, "reversal_bar_count": self.reversal_bar_count,
            "trend_bar_count": 0, "exhaustion_bar_count": 0,
        });
        if let Some(pos) = &self.position {
            if let Some(m) = state.as_object_mut() {
                m.insert("entry_price".into(), json!(r10(pos.entry)));
                m.insert("peak_price".into(), json!(r10(pos.peak)));
                if pos.entry > 0.0 {
                    m.insert("peak_gain_pct".into(), json!(r10((pos.peak / pos.entry - 1.0) * 100.0)));
                }
            }
        }
        (Value::Object(fields), coeffs, state)
    }

    fn debug_tick(&self) -> Option<Vec<serde_json::Value>> {
        let pos = self.position.as_ref()?;
        let d = &self.decision;
        let r = |v: f64, nd: i32| -> serde_json::Value {
            let f = 10f64.powi(nd);
            serde_json::json!((v * f).round() / f)
        };
        let lt = self.last_tick?;
        Some(vec![
            serde_json::json!(self.time),
            r(lt.open, 12),
            r(lt.high, 12),
            r(lt.low, 12),
            r(lt.close, 12),
            r(pos.entry, 12),
            r(pos.peak, 12),
            r(d.k_up, 8),
            r(d.k_down, 8),
            r(d.p_up, 6),
            r(d.p_down, 6),
            r(d.p_zero, 6),
            serde_json::json!(d.direction),
            r(d.e_star, 6),
            r(d.tau, 2),
            serde_json::json!(self.exit_reason),
            serde_json::json!(self.no_long_streak),
        ])
    }

    fn version(&self) -> u8 {
        2
    }
}
