//! The one `Engine` trait every strategy engine implements and every pipeline
//! (backtest, paper, live) drives.

use serde::{Deserialize, Serialize};

use crate::market::{HolderFlowEvent, Tick};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Signal {
    #[default]
    None,
    Buy,
    Exit,
}

impl Signal {
    pub fn as_str(self) -> &'static str {
        match self {
            Signal::None => "none",
            Signal::Buy => "buy",
            Signal::Exit => "exit",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Regime {
    #[default]
    Idle,
    Trend,
    Exhaustion,
    Reversal,
    Continuation,
}

impl Regime {
    pub fn as_str(self) -> &'static str {
        match self {
            Regime::Idle => "idle",
            Regime::Trend => "trend",
            Regime::Exhaustion => "exhaustion",
            Regime::Reversal => "reversal",
            Regime::Continuation => "continuation",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    #[default]
    None,
    Up,
    Down,
}

impl Direction {
    pub fn as_str(self) -> &'static str {
        match self {
            Direction::None => "none",
            Direction::Up => "up",
            Direction::Down => "down",
        }
    }
}

/// Output of one engine update.
#[derive(Debug, Clone, PartialEq, Serialize, Default)]
pub struct Step {
    pub time: i64,
    pub signal: Signal,
    pub regime: Regime,
    pub direction: Direction,
    /// Exit reason (on `Signal::Exit`) or the last suppression note.
    pub exit_reason: String,
}

/// Execution timing owned by the engine config (invariant 4).  Pipelines read
/// it; the engine never consumes it.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize)]
pub struct ExecutionPolicy {
    /// Deferred BUY fill, seconds after the signal state (0 = signal-instant).
    pub entry_delay_seconds: f64,
    /// Deferred EXIT fill, seconds after the signal state.
    pub exit_delay_seconds: f64,
    /// Defer only the armed/harvest exit classes (`ARMED_EXIT_REASONS`).
    pub exit_delay_armed_only: bool,
}

/// Exit classes eligible for a deferred fill under `exit_delay_armed_only`.
/// The loss book (kelly_flat, evr_triage, kramers_down_exit, dev_sell_exit,
/// recording_ended) always fills at the signal instant.
pub const ARMED_EXIT_REASONS: [&str; 5] =
    ["gain_retrace", "rate_split_flip:armed", "tp_v2", "breakeven_scratch", "reversal_exit"];

impl ExecutionPolicy {
    pub fn defers_exit(&self, reason: &str) -> bool {
        self.exit_delay_seconds > 0.0 && (!self.exit_delay_armed_only || ARMED_EXIT_REASONS.contains(&reason))
    }
}

/// Read-only engine state captured at fills (per-trade `entry_params` /
/// `exit_params`) and pushed to the dashboard.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct Snapshot {
    pub regime: String,
    pub direction: String,
    pub bar_count: u64,
    pub trend_confidence: f64,
    pub signal_strength: f64,
    pub s_effective: f64,
    pub m_hat: f64,
    pub p_hat: f64,
    pub atr: f64,
    pub ema_fast: f64,
    pub ema_slow: f64,
    pub ema_macro: f64,
    /// V2 decision snapshot (absent on V1).
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub v2: Option<V2Snapshot>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct V2Snapshot {
    pub k_up: f64,
    pub k_down: f64,
    #[serde(rename = "P_up")]
    pub p_up: f64,
    #[serde(rename = "P_down")]
    pub p_down: f64,
    #[serde(rename = "P_zero")]
    pub p_zero: f64,
    #[serde(rename = "E_star")]
    pub e_star: f64,
    pub n_star: f64,
    pub tau: f64,
    pub decision_direction: i32,
    pub mu: f64,
    pub phi: f64,
    pub h: f64,
    pub var_phi: f64,
    pub sigma_t: f64,
    pub regime_code: i32,
}

/// The single engine surface.  Implemented by V1 and V2; built only through
/// the `engines::build` factory.
pub trait Engine: Send {
    /// Ingest one intra-candle state and return the decision.
    fn update(&mut self, tick: &Tick) -> Step;
    /// A long position was filled at `entry_price`.
    fn notify_opened(&mut self, entry_price: f64);
    /// The position was closed.
    fn notify_closed(&mut self);
    /// Whether the engine believes it holds a position.
    fn in_position(&self) -> bool;
    fn snapshot(&self) -> Snapshot;
    fn execution(&self) -> ExecutionPolicy;
    /// Replace the holder-flow event index (backtest: whole recording).
    fn set_holder_flow(&mut self, events: &[HolderFlowEvent]);
    /// Append newly observed events (live).
    fn append_holder_flow(&mut self, events: &[HolderFlowEvent]);
    /// Per-coin online recalibration attempts so far (JSON audit rows).
    fn calibration_log(&self) -> Vec<serde_json::Value>;
    fn version(&self) -> u8;
    /// Completed candles before live trading may act on signals.
    fn warmup_candles(&self) -> u64 {
        100
    }
    /// Live only: the exit reason when a qualifying dev/insider sell landed
    /// inside the exit window ending at `max(now, last state time)`; the
    /// trader fires it without waiting for the next state.
    fn holder_flow_exit(&self, _now: i64) -> Option<String> {
        None
    }
    /// Signal-time capture payload (old `signal_capture`): decision fields,
    /// coefficients and latent state at the signal instant.  Read-only;
    /// engines without a rich surface return empty objects.
    fn signal_capture(
        &self,
        _signal: &str,
        _price: f64,
    ) -> (serde_json::Value, serde_json::Value, serde_json::Value) {
        (serde_json::json!({}), serde_json::json!({}), serde_json::json!({}))
    }
    /// Per-tick debug row while in position (old `_v2_debug_tick_log`):
    /// `[t, o, h, l, c, entry, peak, k_up, k_down, P_up, P_down, P_zero,
    /// direction, E_star, tau, exit_reason, no_long_streak]`, rounded as
    /// Python rounds them.  `None` when flat or unsupported.
    fn debug_tick(&self) -> Option<Vec<serde_json::Value>> {
        None
    }
}
