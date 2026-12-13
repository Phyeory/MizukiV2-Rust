//! The V2 exit cascade: an ordered table of rules, first match wins.
//!
//! tp_v2 → gain_retrace → breakeven_scratch → rate_split_flip → reversal_exit
//! → kramers_down_exit → bayesian_flip → kelly_flat → evr_triage →
//! dev_sell_exit.  (`recording_ended` is the backtest's force-close.)

use domain::Tick;
use domain::position::{confidence_lerp, effective_takeprofit_pct};

use crate::config::V2Config;
use crate::engine::{Position, short_wallet};
use crate::flow::{FlowHistory, HolderFlowIndex};
use crate::kramers::Decision;

/// Everything a rule may read about the current state.
pub(crate) struct ExitContext<'a> {
    pub cfg: &'a V2Config,
    pub tick: &'a Tick,
    pub decision: &'a Decision,
    pub trend_confidence: f64,
    pub reversal_active: bool,
    pub reversal_bar_count: u32,
    pub no_long_streak: u32,
    pub flow: &'a FlowHistory,
    pub holder_flow: &'a HolderFlowIndex,
    /// Gain-retrace arm threshold after online geometry refinement
    /// (old adapter's mutable `_gain_retrace_arm_pct`).
    pub gain_arm_pct: f64,
}

type Rule = fn(&ExitContext, &mut Position) -> Option<String>;

const CASCADE: [Rule; 10] = [
    take_profit,
    gain_retrace,
    breakeven_scratch,
    rate_split_flip,
    reversal_exit,
    kramers_down,
    bayesian_flip,
    kelly_flat,
    evr_triage,
    dev_sell,
];

/// Run the cascade (rules may update per-trade latches on `pos`).
pub(crate) fn evaluate(ctx: &ExitContext, pos: &mut Position) -> Option<String> {
    CASCADE.iter().find_map(|rule| rule(ctx, pos))
}

fn fire(reason: &str) -> Option<String> {
    Some(reason.to_string())
}

fn take_profit(ctx: &ExitContext, pos: &mut Position) -> Option<String> {
    let c = ctx.cfg;
    let lerp = |lo, hi| confidence_lerp(lo, hi, ctx.trend_confidence, c.confidence_low, c.confidence_high);
    let tp = effective_takeprofit_pct(c.takeprofit_pct, c.takeprofit_pct_low, c.takeprofit_pct_high, lerp);
    (pos.entry > 0.0 && tp > 0.0 && ctx.tick.close >= pos.entry * (1.0 + tp / 100.0)).then(|| "tp_v2".to_string())
}

fn gain_retrace(ctx: &ExitContext, pos: &mut Position) -> Option<String> {
    let c = ctx.cfg;
    if ctx.gain_arm_pct <= 0.0 || pos.entry <= 0.0 {
        return None;
    }
    let peak_gain = pos.peak / pos.entry - 1.0;
    if peak_gain * 100.0 < ctx.gain_arm_pct {
        return None;
    }
    let floor_gain = peak_gain * (1.0 - c.gain_retrace_give_frac);
    if ctx.tick.close <= pos.entry * (1.0 + floor_gain) { fire("gain_retrace") } else { None }
}

fn breakeven_scratch(ctx: &ExitContext, pos: &mut Position) -> Option<String> {
    let c = ctx.cfg;
    if c.breakeven_arm_dd_pct <= 0.0 || pos.entry <= 0.0 {
        return None;
    }
    let l = ctx.tick.low;
    if !pos.breakeven_armed && l > 0.0 && l <= pos.entry * (1.0 - c.breakeven_arm_dd_pct / 100.0) {
        pos.breakeven_armed = true;
    }
    (pos.breakeven_armed && ctx.tick.close >= pos.entry * (1.0 + c.breakeven_buffer_pct / 100.0))
        .then(|| "breakeven_scratch".to_string())
}

fn rate_split_flip(ctx: &ExitContext, pos: &mut Position) -> Option<String> {
    let c = ctx.cfg;
    if c.v2_rate_split_enable <= 0.0 || pos.entry <= 0.0 {
        return None;
    }
    let armed = c.v2_rate_split_arm_pct > 0.0 && pos.peak >= pos.entry * (1.0 + c.v2_rate_split_arm_pct / 100.0);
    if armed && ctx.decision.down_split() >= c.v2_rate_split_theta {
        pos.rate_split_streak += 1;
    } else {
        pos.rate_split_streak = 0;
    }
    (f64::from(pos.rate_split_streak) >= c.v2_rate_split_persist.trunc()).then(|| "rate_split_flip:armed".to_string())
}

fn reversal_exit(ctx: &ExitContext, _: &mut Position) -> Option<String> {
    (ctx.reversal_active && f64::from(ctx.reversal_bar_count) >= ctx.cfg.reversal_exit_bars.trunc())
        .then(|| "reversal_exit".to_string())
}

fn kramers_down(ctx: &ExitContext, _: &mut Position) -> Option<String> {
    let d = ctx.decision;
    (d.p_down > d.p_up && d.p_down > d.p_zero && d.p_down >= 0.5).then(|| "kramers_down_exit".to_string())
}

fn bayesian_flip(ctx: &ExitContext, _: &mut Position) -> Option<String> {
    let d = ctx.decision;
    (d.direction != 1 && d.e_star > 0.0).then(|| "bayesian_flip".to_string())
}

fn kelly_flat(ctx: &ExitContext, pos: &mut Position) -> Option<String> {
    let c = ctx.cfg;
    let bars = c.no_long_exit_bars.trunc();
    (bars > 0.0
        && c.no_long_offside_pct > 0.0
        && f64::from(ctx.no_long_streak) >= bars
        && pos.entry > 0.0
        && ctx.tick.close <= pos.entry * (1.0 - c.no_long_offside_pct / 100.0))
        .then(|| "kelly_flat".to_string())
}

fn evr_triage(ctx: &ExitContext, pos: &mut Position) -> Option<String> {
    let c = ctx.cfg;
    let (entry, close, now) = (pos.entry, ctx.tick.close, ctx.tick.time);
    if c.v2_evr_enable <= 0.0 || entry <= 0.0 {
        return None;
    }
    let age = (now - pos.opened_at) as f64;
    let delay = c.v2_evr_eval_delay.trunc();
    let grace = c.v2_evr_grace_seconds.trunc();
    if age < delay || (grace > 0.0 && age >= delay + grace) {
        return None;
    }
    if pos.peak >= entry * (1.0 + c.v2_evr_confirm_pct / 100.0)
        || (c.v2_evr_require_offside > 0.0 && close >= entry)
        || (c.v2_evr_offside_min_pct > 0.0 && close > entry * (1.0 - c.v2_evr_offside_min_pct / 100.0))
    {
        return None;
    }
    let ratio = ctx.flow.buy_ratio(now, c.v2_evr_flow_window as i64, c.v2_evr_volume_min_sol)?;
    if ratio >= c.v2_evr_buy_ratio_max {
        return None;
    }
    if c.v2_evr_skip_sell_conc_min > 0.0 {
        if pos.evr_vetoed {
            return None;
        }
        let share = ctx.flow.max_second_sell_share(now, c.v2_evr_skip_conc_window as i64, c.v2_evr_volume_min_sol);
        if share.is_some_and(|s| s > c.v2_evr_skip_sell_conc_min) {
            pos.evr_vetoed = true;
            return None;
        }
    }
    fire("evr_triage")
}

fn dev_sell(ctx: &ExitContext, _: &mut Position) -> Option<String> {
    let c = ctx.cfg;
    if c.v2_holder_flow_exit_enable <= 0.0 {
        return None;
    }
    let window = c.v2_holder_flow_exit_window_seconds as i64;
    ctx.holder_flow
        .recent_dev_sell(ctx.tick.time, window, c)
        .map(|e| format!("dev_sell_exit:{}", short_wallet(&e.wallet)))
}
