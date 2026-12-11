//! The forward tester: drives an engine over intra-candle states and fills
//! its signals with fees and slippage (old `ForwardTester`).
//!
//! Execution is signal-instant (invariant 3): a signal fills at the signal
//! state's close.  The engine's `ExecutionPolicy` may defer a fill by a
//! delay, priced on the recorded intra-candle path once the candle holding
//! the target timestamp is complete.

use std::collections::BTreeMap;

use domain::{Engine, ExecutionPolicy, Regime, Signal, Snapshot, Step, Tick};
use serde::{Deserialize, Serialize};

/// Cost model for simulated fills.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Costs {
    pub starting_balance: f64,
    pub buy_size_sol: f64,
    pub priority_fee: f64,
    pub bribe_fee: f64,
    pub slippage_pct: f64,
    /// Execution-level calibration: shift buy/sell fills by this percent.
    pub exec_offset_pct_buy: f64,
    pub exec_offset_pct_sell: f64,
}

impl Default for Costs {
    fn default() -> Self {
        Costs {
            starting_balance: 1.0,
            buy_size_sol: 0.1,
            priority_fee: 0.0001,
            bribe_fee: 0.0,
            slippage_pct: 1.0,
            exec_offset_pct_buy: 0.0,
            exec_offset_pct_sell: 0.0,
        }
    }
}

/// A closed (or open) simulated position.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct SimTrade {
    pub entry_time: i64,
    pub entry_price: f64,
    pub size_sol: f64,
    pub size_tokens: f64,
    pub exit_time: Option<i64>,
    pub exit_price: Option<f64>,
    pub pnl_sol: f64,
    pub pnl_pct: f64,
    pub exit_reason: String,
    pub entry_reason: String,
    pub fees_paid: f64,
    pub slippage_cost_sol: f64,
    /// "W" or "L" once closed.
    pub outcome: String,
    pub entry_params: Option<Snapshot>,
    pub exit_params: Option<Snapshot>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Stats {
    pub starting_balance: f64,
    pub current_balance: f64,
    pub total_trades: u32,
    pub winning_trades: u32,
    pub losing_trades: u32,
    pub total_pnl_sol: f64,
    pub total_fees_paid: f64,
    pub max_drawdown_pct: f64,
    pub peak_balance: f64,
    pub win_rate: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Buy,
    Exit,
}

/// What one state did to the book.
#[derive(Debug, Clone, PartialEq)]
pub struct Outcome {
    pub action: Action,
    pub label: String,
    pub price: f64,
}

#[derive(Debug, Clone)]
struct Pending {
    action: Action,
    target_ts: f64,
    reason: String,
    snapshot: Snapshot,
}

pub struct ForwardTester {
    pub engine: Box<dyn Engine>,
    costs: Costs,
    policy: ExecutionPolicy,
    pub balance: f64,
    pub stats: Stats,
    pub current: Option<SimTrade>,
    pub history: Vec<SimTrade>,
    path: BTreeMap<i64, [f64; 4]>,
    pending: Option<Pending>,
    last_state: Option<Tick>,
    /// The engine's output for the most recent state.
    pub last_step: Option<Step>,
}

impl ForwardTester {
    pub fn new(engine: Box<dyn Engine>, costs: Costs) -> Self {
        let policy = engine.execution();
        let b = costs.starting_balance;
        ForwardTester {
            engine,
            costs,
            policy,
            balance: b,
            stats: Stats {
                starting_balance: b,
                current_balance: b,
                total_trades: 0,
                winning_trades: 0,
                losing_trades: 0,
                total_pnl_sol: 0.0,
                total_fees_paid: 0.0,
                max_drawdown_pct: 0.0,
                peak_balance: b,
                win_rate: 0.0,
            },
            current: None,
            history: Vec::new(),
            path: BTreeMap::new(),
            pending: None,
            last_state: None,
            last_step: None,
        }
    }

    /// Research overlay: explicit latencies (> 0) replace the engine's
    /// delay knobs; an explicit exit latency defers every exit class.
    pub fn override_latency(&mut self, entry_seconds: f64, exit_seconds: f64) {
        if entry_seconds > 0.0 {
            self.policy.entry_delay_seconds = entry_seconds;
        }
        if exit_seconds > 0.0 {
            self.policy.exit_delay_seconds = exit_seconds;
            self.policy.exit_delay_armed_only = false;
        }
    }

    fn fees(&self) -> f64 {
        self.costs.priority_fee + self.costs.bribe_fee
    }

    fn latency_mode(&self) -> bool {
        self.policy.entry_delay_seconds > 0.0 || self.policy.exit_delay_seconds > 0.0
    }

    /// Price on the recorded intra-candle path at `target_ts` (clamps to
    /// the last close past the tape end).
    fn path_price_at(&self, target_ts: f64) -> f64 {
        let t0 = target_ts.floor() as i64;
        let Some((&t, &[o, h, l, c])) = self.path.range(..=t0).next_back() else {
            return self.path.values().next().map_or(0.0, |p| p[0]);
        };
        let span = self.path.range(t + 1..).next().map_or(1, |(&next, _)| next - t);
        let frac = ((target_ts - t as f64) / span as f64).clamp(0.0, 1.0);
        intrabar_price(o, h, l, c, frac)
    }

    /// Feed one engine state.  Returns the fill this state produced, if any.
    pub fn update(&mut self, s: &Tick) -> Option<Outcome> {
        let mut outcome = None;
        if self.latency_mode() {
            self.path.insert(s.time, [s.open, s.high, s.low, s.close]);
            if let Some(p) = self.pending.as_ref().filter(|p| s.time as f64 > p.target_ts) {
                let p = p.clone();
                self.pending = None;
                let price = self.path_price_at(p.target_ts);
                let fill_time = p.target_ts.floor() as i64;
                outcome = match p.action {
                    Action::Buy => self.open_long(s, fill_time, p.reason, price, p.snapshot),
                    Action::Exit => self.close_long(s, fill_time, p.reason, price, Some(p.snapshot)),
                };
            }
        }

        let step = self.engine.update(s);
        self.last_state = Some(*s);
        let idle = self.pending.is_none();
        match step.signal {
            Signal::Buy if self.current.is_none() && idle => {
                let reason = format!("buy_{}", step.regime.as_str());
                let snapshot = self.engine.snapshot();
                if self.policy.entry_delay_seconds > 0.0 {
                    self.pending = Some(Pending {
                        action: Action::Buy,
                        target_ts: s.time as f64 + self.policy.entry_delay_seconds,
                        reason,
                        snapshot,
                    });
                } else if let Some(o) = self.open_long(s, s.time, reason, s.close, snapshot) {
                    outcome = Some(o);
                }
            }
            Signal::Exit if self.current.is_some() && idle => {
                let reason = if step.exit_reason.is_empty() {
                    fallback_exit_reason(step.regime).to_string()
                } else {
                    step.exit_reason.clone()
                };
                let snapshot = self.engine.snapshot();
                if self.policy.defers_exit(&reason) {
                    self.pending = Some(Pending {
                        action: Action::Exit,
                        target_ts: s.time as f64 + self.policy.exit_delay_seconds,
                        reason,
                        snapshot,
                    });
                } else if let Some(o) = self.close_long(s, s.time, reason, s.close, Some(snapshot)) {
                    outcome = Some(o);
                }
            }
            _ => {}
        }
        self.last_step = Some(step);
        outcome
    }

    /// Force-close any open position at the last state's close.
    pub fn finish(&mut self, reason: &str) -> Option<Outcome> {
        let s = self.last_state?;
        self.current.as_ref()?;
        self.pending = None;
        self.close_long(&s, s.time, reason.to_string(), s.close, None)
    }

    fn open_long(&mut self, s: &Tick, time: i64, reason: String, raw: f64, snap: Snapshot) -> Option<Outcome> {
        if self.current.is_some() || s.open <= 0.0 {
            return None;
        }
        let mut exec = raw * (1.0 + self.costs.slippage_pct / 100.0);
        if self.costs.exec_offset_pct_buy != 0.0 {
            exec *= 1.0 + self.costs.exec_offset_pct_buy / 100.0;
        }
        let fees = self.fees();
        let size = self.costs.buy_size_sol.min(self.balance - fees);
        if size <= 0.0 {
            return None;
        }
        let tokens = size / exec;
        let ideal = size / s.open;
        self.balance -= size + fees;
        self.current = Some(SimTrade {
            entry_time: time,
            entry_price: exec,
            size_sol: size,
            size_tokens: tokens,
            entry_reason: reason.clone(),
            fees_paid: fees,
            slippage_cost_sol: ((ideal - tokens) * s.open).max(0.0),
            entry_params: Some(snap),
            ..SimTrade::default()
        });
        self.engine.notify_opened(exec);
        Some(Outcome { action: Action::Buy, label: reason, price: exec })
    }

    fn close_long(
        &mut self,
        s: &Tick,
        time: i64,
        reason: String,
        raw: f64,
        snap: Option<Snapshot>,
    ) -> Option<Outcome> {
        let mut t = self.current.take()?;
        let fees = self.fees();
        let mut exec = raw * (1.0 - self.costs.slippage_pct / 100.0);
        if self.costs.exec_offset_pct_sell != 0.0 {
            exec *= 1.0 - self.costs.exec_offset_pct_sell / 100.0;
        }
        let mut proceeds = t.size_tokens * exec;
        let slip = (t.size_tokens * s.open - proceeds).max(0.0);
        proceeds -= fees;
        let pnl = proceeds - t.size_sol;
        t.exit_time = Some(time);
        t.exit_price = Some(exec);
        t.pnl_sol = pnl;
        t.pnl_pct = if t.size_sol > 0.0 { pnl / t.size_sol * 100.0 } else { 0.0 };
        t.exit_reason = reason.clone();
        t.fees_paid += fees;
        t.slippage_cost_sol += slip;
        t.exit_params = snap;
        self.balance += proceeds;

        let st = &mut self.stats;
        st.current_balance = self.balance;
        st.total_trades += 1;
        st.total_pnl_sol += pnl;
        st.total_fees_paid += t.fees_paid;
        if pnl > 0.0 {
            st.winning_trades += 1;
            t.outcome = "W".into();
        } else {
            st.losing_trades += 1;
            t.outcome = "L".into();
        }
        st.win_rate = f64::from(st.winning_trades) / f64::from(st.total_trades) * 100.0;
        if self.balance > st.peak_balance {
            st.peak_balance = self.balance;
        }
        let dd = if st.peak_balance > 0.0 {
            (st.peak_balance - self.balance) / st.peak_balance * 100.0
        } else {
            0.0
        };
        if dd > st.max_drawdown_pct {
            st.max_drawdown_pct = dd;
        }
        self.history.push(t);
        self.engine.notify_closed();
        Some(Outcome { action: Action::Exit, label: reason, price: exec })
    }
}

fn fallback_exit_reason(regime: Regime) -> &'static str {
    match regime {
        Regime::Reversal => "reversal_exit",
        Regime::Exhaustion => "exhaustion_exit",
        Regime::Continuation => "continuation_exit",
        Regime::Trend => "trend_exit",
        _ => "exit_signal",
    }
}

/// Price along `open → extreme1 → extreme2 → close` at `frac ∈ [0, 1]`.
pub fn intrabar_price(o: f64, h: f64, l: f64, c: f64, frac: f64) -> f64 {
    let (p1, p2) = if c >= o { (h, l) } else { (l, h) };
    if frac <= 1.0 / 3.0 {
        o + (p1 - o) * (frac * 3.0)
    } else if frac <= 2.0 / 3.0 {
        p1 + (p2 - p1) * ((frac - 1.0 / 3.0) * 3.0)
    } else {
        p2 + (c - p2) * ((frac - 2.0 / 3.0) * 3.0)
    }
}
