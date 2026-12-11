//! `V2Engine`: drives the core per intra-candle state, maintains the
//! auxiliary indicators the entry gate reads, and runs the exit cascade.

use domain::{
    Direction, Engine, ExecutionPolicy, HolderFlowEvent, Regime, Signal, Snapshot, Step, Tick,
    V2Snapshot,
};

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
            let mu_star =
                if sigma_t > 0.0 { sigma_t / self.core.tau_max.max(1.0).sqrt() } else { 1e-6 };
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
            && self.core.decay_neg_count as f64
                >= cfg.iter05_decay_window_thresh * cfg.iter05_decay_window)
    }

    fn mcap_blocked(&self) -> bool {
        let (m, cfg) = (self.market_cap_usd, self.cfg());
        m > 0.0
            && ((cfg.mcap_low_usd > 0.0 && m < cfg.mcap_low_usd)
                || (cfg.mcap_high_usd > 0.0 && m > cfg.mcap_high_usd))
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
        self.reversal_bar_count =
            if v2_regime == V2Regime::Reversal { self.reversal_bar_count + 1 } else { 0 };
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
        self.position = Some(Position {
            entry: entry_price,
            peak: entry_price,
            opened_at: self.time,
            ..Position::default()
        });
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
        self.holder_flow.recent_dev_sell(now.max(self.time), window, cfg).map(|e| format!("dev_sell_exit:{}", short_wallet(&e.wallet)))
    }

    fn version(&self) -> u8 {
        2
    }
}
