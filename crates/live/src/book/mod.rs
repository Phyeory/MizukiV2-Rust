//! The live book: a synchronous state machine between the engine and the
//! executor.  It owns the engine, the accumulating candle, the pending
//! BUY/EXIT queue, the open position and the session stats; it never does
//! I/O.  Launch decisions come out as [`Effect::Launch`] and the executor
//! reports back through `confirm_*` / `fail_*`.
//!
//! Signal semantics mirror the backtester: each completed candle is fed as
//! the one 4-state expansion (`Candle::states`), a signal is queued at the
//! state that produced it, and launches at that state unless the engine's
//! `ExecutionPolicy` defers it (`entry/exit_delay_seconds`).  A deferred
//! signal notifies the engine at the delay boundary, exactly as the
//! backtester's deferred fill does.

mod pending;
mod settle;

use std::collections::{BTreeMap, HashMap, VecDeque};

use domain::{Candle, Engine, ExecutionPolicy, Signal, Snapshot, Step};
use serde_json::{Value, json};

use crate::trade::{LiveStats, LiveTrade, Status};

pub use settle::Stop;

/// Seconds a failed buy blocks re-entry.
pub const BUY_FAIL_REENTRY_BLOCK_S: f64 = 120.0;

#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    Buy { reason: String },
    Sell { reason: String },
}

/// Something the book wants done; drained by the trader after each call.
#[derive(Debug, Clone, PartialEq)]
pub enum Effect {
    Launch(Command),
    /// `trades.jsonl` record (the current trade is attached when `data`
    /// carries none).
    Journal(String, Value),
    /// `signals.jsonl` record.
    Signal(Value),
    /// `intake_audit.jsonl` record.
    Intake(Value),
    /// `engine_ticks.jsonl` raw array row (already serialized JSON array).
    Tick(String),
    Log(tracing::Level, String),
}

#[derive(Debug, Clone)]
pub struct BookConfig {
    pub mint: String,
    pub buy_size_sol: f64,
    /// Compute-unit price, micro-lamports.
    pub priority_fee: u64,
    /// Modeled fill slippage applied to entry/exit anchors, percent.
    pub engine_fill_slippage_pct: f64,
    pub min_market_cap_usd: f64,
    pub mcap_floor_frac: f64,
    pub rug_pool_drain_pct: f64,
    pub rug_pool_drain_window_s: f64,
    pub rug_pool_drain_min_span_s: f64,
    pub no_motion_stop_seconds: f64,
}

impl BookConfig {
    pub fn new(mint: &str, buy_size_sol: f64) -> Self {
        BookConfig {
            mint: mint.to_string(),
            buy_size_sol,
            priority_fee: 100_000,
            engine_fill_slippage_pct: 1.0,
            min_market_cap_usd: 3_000.0,
            mcap_floor_frac: 0.0,
            rug_pool_drain_pct: 0.35,
            rug_pool_drain_window_s: 90.0,
            rug_pool_drain_min_span_s: 10.0,
            no_motion_stop_seconds: 0.0,
        }
    }
}

#[derive(Debug, Clone)]
struct PendingBuy {
    reason: String,
    /// Queued at (wall clock).
    queued: f64,
    /// Hold until a state at or past this candle time.
    delay_until_t: f64,
}

#[derive(Debug, Clone)]
struct PendingExit {
    reason: String,
    queued: f64,
    /// 0 = launch at once.
    delay_until_t: f64,
}

pub struct Book {
    pub engine: Box<dyn Engine>,
    pub cfg: BookConfig,
    policy: ExecutionPolicy,
    warmup_candles: u64,
    pub completed: u64,
    warming_up: bool,
    accumulating: Option<Candle>,
    last_result: Value,
    pub last_price: f64,

    pending_buy: Option<PendingBuy>,
    buy_anchor: Option<f64>,
    buy_sig_t: Option<i64>,
    /// Deferred-entry engine notification boundary (latency mode).
    buy_open_boundary: Option<f64>,
    pending_exit: Option<PendingExit>,
    exit_close_boundary: Option<f64>,
    exit_anchor: Option<f64>,
    exit_anchor_exact: bool,
    exit_anchor_target_t: Option<f64>,
    path: BTreeMap<i64, [f64; 4]>,

    pub current: Option<LiveTrade>,
    pub history: Vec<LiveTrade>,
    pub stats: LiveStats,
    /// A swap (buy launch or sell loop) is running.
    pub swap_in_flight: bool,
    /// A broadcast buy's on-chain fate is unknown.
    pub buy_tx_in_flight: bool,
    buy_failed_until: f64,
    buy_fail_announced: bool,
    pub session_first_buy: bool,
    pub adopted_bag: bool,
    /// Wall clock of the last exit signal that has not settled (watchdog).
    pub last_exit_signal_ts: f64,

    pub mcap_stop: bool,
    pub no_motion_stop: bool,
    last_motion_ts: f64,
    last_motion_price: f64,
    mcap_ref_usd: f64,
    pub last_market_cap_usd: f64,
    pool_sol_win: VecDeque<(f64, f64)>,
    engine_desync_since: Option<f64>,

    last_trade_action: Option<&'static str>,
    last_swap_request: Option<Value>,
    suppressed: HashMap<(String, String), (u64, i64)>,
    last_heartbeat_t: i64,
    pub signals_log: Vec<Value>,
    effects: Vec<Effect>,
}

/// Engine output for one candle, as streamed to the dashboard.
pub fn frame(step: &Step, snap: &Snapshot) -> Value {
    json!({
        "time": step.time,
        "signal": step.signal.as_str(),
        "regime": step.regime.as_str(),
        "direction": step.direction.as_str(),
        "exit_reason": step.exit_reason,
        "signal_strength": snap.signal_strength,
        "confidence": snap.trend_confidence,
        "ema_fast": snap.ema_fast,
        "ema_slow": snap.ema_slow,
        "atr": snap.atr,
        "roc": snap.m_hat,
        "snapshot": snap,
    })
}

impl Book {
    pub fn new(engine: Box<dyn Engine>, cfg: BookConfig, now: f64) -> Self {
        let policy = engine.execution();
        let warmup_candles = engine.warmup_candles();
        Book {
            engine,
            cfg,
            policy,
            warmup_candles,
            completed: 0,
            warming_up: false,
            accumulating: None,
            last_result: Value::Object(Default::default()),
            last_price: 0.0,
            pending_buy: None,
            buy_anchor: None,
            buy_sig_t: None,
            buy_open_boundary: None,
            pending_exit: None,
            exit_close_boundary: None,
            exit_anchor: None,
            exit_anchor_exact: false,
            exit_anchor_target_t: None,
            path: BTreeMap::new(),
            current: None,
            history: Vec::new(),
            stats: LiveStats::default(),
            swap_in_flight: false,
            buy_tx_in_flight: false,
            buy_failed_until: 0.0,
            buy_fail_announced: false,
            session_first_buy: true,
            adopted_bag: false,
            last_exit_signal_ts: 0.0,
            mcap_stop: false,
            no_motion_stop: false,
            last_motion_ts: now,
            last_motion_price: 0.0,
            mcap_ref_usd: 0.0,
            last_market_cap_usd: 0.0,
            pool_sol_win: VecDeque::new(),
            engine_desync_since: None,
            last_trade_action: None,
            last_swap_request: None,
            suppressed: HashMap::new(),
            last_heartbeat_t: 0,
            signals_log: Vec::new(),
            effects: Vec::new(),
        }
    }

    pub fn policy(&self) -> ExecutionPolicy {
        self.policy
    }

    pub fn drain(&mut self) -> Vec<Effect> {
        std::mem::take(&mut self.effects)
    }

    fn launch(&mut self, c: Command) {
        self.effects.push(Effect::Launch(c));
    }

    fn journal(&mut self, kind: &str, mut data: Value) {
        if let Some(m) = data.as_object_mut()
            && !m.contains_key("trade")
            && let Some(t) = &self.current
        {
            m.insert("trade".into(), serde_json::to_value(t).unwrap_or_default());
        }
        self.effects.push(Effect::Journal(kind.to_string(), data));
    }

    fn log(&mut self, level: tracing::Level, msg: String) {
        self.effects.push(Effect::Log(level, msg));
    }

    /// Buy broadcast, outcome unknown.  Blocks every entry path and makes
    /// a sell wait for the buy to settle.
    pub fn is_buy_pending(&self) -> bool {
        self.buy_tx_in_flight
            && self.current.as_ref().is_some_and(|t| t.tx_hash_sell.is_empty() && t.exit_time.is_none())
    }

    pub fn has_pending(&self) -> (bool, bool) {
        (self.pending_buy.is_some(), self.pending_exit.is_some())
    }

    fn latency_mode(&self) -> bool {
        self.policy.entry_delay_seconds > 0.0 || self.policy.exit_delay_seconds > 0.0
    }

    fn slip(&self) -> f64 {
        self.cfg.engine_fill_slippage_pct / 100.0
    }

    /// Warm the engine on history: signals are processed but never queued.
    pub fn update_historical(&mut self, c: &Candle, now: f64) -> Value {
        self.last_price = c.close;
        self.warming_up = true;
        let result = self.process_completed(c, now);
        self.warming_up = false;
        self.last_result = result.clone();
        self.pending_buy = None;
        self.buy_anchor = None;
        self.pending_exit = None;
        self.with_live(result, None, None, c.close)
    }

    /// One feed update of the accumulating candle.  `is_new` closes the
    /// previous candle and runs it through the engine.
    pub fn update(&mut self, c: &Candle, is_new: bool, now: f64) -> Value {
        self.last_price = c.close;
        let mut action = None;
        let mut swap_request = None;
        if is_new && let Some(prev) = self.accumulating.take() {
            let result = self.process_completed(&prev, now);
            self.last_result = result;
            self.execute_pending(c.time, [c.open; 4], "retry", now);
            action = self.last_trade_action.take();
            swap_request = self.last_swap_request.take();
        }
        self.accumulating = Some(*c);
        if let Some(a) = action {
            let regime = self.last_result.get("regime").cloned().unwrap_or(Value::Null);
            self.signals_log.push(json!({"time": c.time, "action": a, "price": c.close, "regime": regime}));
        }
        self.with_live(self.last_result.clone(), action, swap_request, c.close)
    }

    fn with_live(&self, mut result: Value, action: Option<&str>, swap_request: Option<Value>, close: f64) -> Value {
        let (mut upnl, mut upct) = (0.0, 0.0);
        if let Some(t) = self.current.as_ref().filter(|t| t.entry_price > 0.0) {
            upct = (close - t.entry_price) / t.entry_price * 100.0;
            upnl = t.size_sol * (upct / 100.0);
        }
        let opened = (action == Some("buy")).then(|| self.current.clone()).flatten();
        let label = match action {
            Some("buy") => opened.as_ref().map(|t| t.entry_reason.clone()).unwrap_or_default(),
            Some("exit") => self
                .current
                .as_ref()
                .map(|t| if t.exit_reason.is_empty() { "exit".into() } else { t.exit_reason.clone() })
                .unwrap_or_default(),
            _ => String::new(),
        };
        let live = json!({
            "balance": domain::numeric::py_round(self.stats.current_balance, 6),
            "trade_action": action,
            "trade_label": label,
            "opened_trade": opened,
            "current_trade": self.current,
            "unrealized_pnl": domain::numeric::py_round(upnl, 6),
            "unrealized_pnl_pct": domain::numeric::py_round(upct, 2),
            "stats": self.stats.to_json(),
            "swap_request": swap_request,
        });
        if let Some(m) = result.as_object_mut() {
            m.insert("live_trade".into(), live);
        }
        result
    }

    /// Feed one completed candle through the 4-state expansion.
    fn process_completed(&mut self, c: &Candle, now: f64) -> Value {
        self.effects.push(Effect::Intake(json!({
            "t": c.time, "o": c.open, "h": c.high, "l": c.low, "c": c.close,
            "vol": c.volume, "buy_vol": c.buy_volume, "sell_vol": c.sell_volume,
        })));
        self.path.insert(c.time, [c.open, c.high, c.low, c.close]);
        let mut first: Option<Step> = None;
        let mut last = Step::default();
        for s in c.states() {
            self.execute_pending(s.time, [s.open, s.high, s.low, s.close], "state", now);
            let step = self.engine.update(&s);
            if let Some(row) = self.engine.debug_tick() {
                self.effects.push(Effect::Tick(serde_json::Value::Array(row).to_string()));
            }
            self.queue_signal(&step, [s.open, s.high, s.low, s.close], s.time, now);
            if step.signal != Signal::None && first.is_none() {
                first = Some(step.clone());
            }
            last = step;
        }
        let mut out = last.clone();
        if let Some(f) = first {
            out.signal = f.signal;
            out.regime = f.regime;
            out.exit_reason = f.exit_reason;
        }
        if self.cfg.no_motion_stop_seconds > 0.0 && (self.last_motion_price == 0.0 || c.close != self.last_motion_price)
        {
            self.last_motion_price = c.close;
            self.last_motion_ts = now;
        }
        self.completed += 1;
        if c.time - self.last_heartbeat_t >= 15 {
            self.last_heartbeat_t = c.time;
            self.heartbeat(c.time, now);
        }
        frame(&out, &self.engine.snapshot())
    }

    fn heartbeat(&mut self, t: i64, now: f64) {
        let in_pos = self.engine.in_position();
        let snap = self.engine.snapshot();
        let flat = if in_pos {
            json!({})
        } else {
            json!({
                "direction": snap.v2.as_ref().map(|v| v.decision_direction),
                "P_up": snap.v2.as_ref().map(|v| domain::numeric::py_round(v.p_up, 4)),
                "E_star": snap.v2.as_ref().map(|v| domain::numeric::py_round(v.e_star, 4)),
                "confidence": domain::numeric::py_round(snap.trend_confidence, 4),
                "regime": snap.regime,
            })
        };
        let suppressed: serde_json::Map<String, Value> =
            self.suppressed.iter().map(|((k, d), (n, _))| (format!("{k}:{d}"), (*n).into())).collect();
        let data = json!({
            "t": t,
            "engine_in_position": in_pos,
            "engine_bar_count": snap.bar_count,
            "has_trade": self.current.is_some(),
            "trade_status": self.current.as_ref().map(|c| c.status),
            "pending_exit": self.pending_exit.is_some(),
            "pending_buy": self.pending_buy.is_some(),
            "pending_buy_age_s": self.pending_buy.as_ref().map(|p| domain::numeric::py_round(now - p.queued, 1)),
            "pending_exit_age_s": self.pending_exit.as_ref().map(|p| domain::numeric::py_round(now - p.queued, 1)),
            "flat_decision": flat,
            "suppressed_total": suppressed,
        });
        self.journal("engine_heartbeat", data);
    }

    /// Re-run pending signals after a settle (`via = "drain"`).
    pub fn drain_pending(&mut self, now: f64) {
        let (t, c) = match &self.accumulating {
            Some(cd) => (cd.time, cd.close),
            None => (now as i64, self.last_price),
        };
        self.execute_pending(t, [c; 4], "drain", now);
    }

    /// Fraction of the signal bar at which an instant exit is modeled to
    /// fill: cheaper priority, bigger size and more slippage fill later.
    fn fill_fraction(&self) -> f64 {
        let total_fee = (self.cfg.priority_fee as f64 / 1e9).max(1e-12);
        let base_delay = 0.0001 / (0.0001 + total_fee);
        let size_penalty = 1.0 + (self.cfg.buy_size_sol / 0.1).max(1.0).log10();
        let slippage_factor = 1.0 + self.cfg.engine_fill_slippage_pct / 100.0;
        (base_delay * size_penalty * slippage_factor).clamp(0.02, 0.98)
    }

    fn path_price_at(&self, target_ts: f64) -> f64 {
        let t0 = target_ts.floor() as i64;
        let Some((&t, &[o, h, l, c])) = self.path.range(..=t0).next_back() else {
            return self.path.values().next().map_or(0.0, |p| p[0]);
        };
        let span = self.path.range(t + 1..).next().map_or(1, |(&n, _)| n - t);
        let frac = ((target_ts - t as f64) / span as f64).clamp(0.0, 1.0);
        simulate::intrabar_price(o, h, l, c, frac)
    }

    fn note_suppressed(&mut self, kind: &str, detail: &str, t: i64) {
        let key = (kind.to_string(), detail.to_string());
        let e = self.suppressed.entry(key).or_insert((0, 0));
        e.0 += 1;
        let (total, last) = *e;
        if last == 0 || (t > 0 && t - last >= 60) {
            e.1 = t;
            self.journal(
                "signal_suppressed",
                json!({"kind": kind, "detail": detail, "t": t, "suppressed_total": total}),
            );
        }
    }

    pub fn current_status(&self) -> Option<Status> {
        self.current.as_ref().map(|t| t.status)
    }
}

#[cfg(test)]
mod tests;
