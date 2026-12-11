//! V1 exits: confidence-scaled and global stops (hard or trailing), take
//! profit, exhaustion/reversal regime exits and the stale-tape exit.

use domain::{Regime, Signal};

use crate::engine::V1Engine;

impl V1Engine {
    /// The original V1 lerp: endpoints used as given; an empty confidence
    /// band selects `high_val`.
    fn confidence_lerp(&self, low_val: f64, high_val: f64) -> f64 {
        let range = self.cfg.confidence_high - self.cfg.confidence_low;
        if range <= 0.0 {
            return high_val;
        }
        let t = ((self.trend_confidence - self.cfg.confidence_low) / range).clamp(0.0, 1.0);
        low_val + t * (high_val - low_val)
    }

    pub(crate) fn effective_takeprofit_pct(&self) -> f64 {
        let c = &self.cfg;
        domain::position::effective_takeprofit_pct(
            c.takeprofit_pct,
            c.takeprofit_pct_low,
            c.takeprofit_pct_high,
            |lo, hi| self.confidence_lerp(lo, hi),
        )
    }

    /// Signed: negative = hard stop, positive = trailing; 0 = off.
    fn effective_stoploss_pct(&self) -> f64 {
        let c = &self.cfg;
        let (lo, hi) = (c.stoploss_pct_low, c.stoploss_pct_high);
        if lo == 0.0 && hi == 0.0 {
            return 0.0;
        }
        let sign = if lo < 0.0 || hi < 0.0 { -1.0 } else { 1.0 };
        let pick = |v: f64| if v != 0.0 { v.abs() } else { c.stoploss_pct.abs() };
        sign * self.confidence_lerp(pick(lo), pick(hi))
    }

    fn stop_hit(&mut self, pct_signed: f64, c: f64, l: f64) -> bool {
        if pct_signed == 0.0 {
            return false;
        }
        let pct = pct_signed.abs();
        let check = if l > 0.0 { l } else { c };
        if pct_signed < 0.0 {
            if check <= self.entry_price * (1.0 - pct / 100.0) {
                self.exit_reason = "hard_stop".into();
                return true;
            }
            return false;
        }
        let activation = self.entry_price * (1.0 + pct / 100.0);
        let arm = activation * (1.0 + self.cfg.trailing_stop_arm_buffer_pct / 100.0);
        if self.peak_price >= arm {
            let floor = self.entry_price * (1.0 + self.cfg.trail_floor_pct / 100.0);
            let trail = (self.peak_price * (1.0 - pct / 100.0)).max(floor);
            if check <= trail {
                self.exit_reason = "trailing_stop".into();
                return true;
            }
        }
        false
    }

    pub(crate) fn check_exit(&mut self, c: f64, l: f64) -> Option<Signal> {
        if !self.in_position {
            return None;
        }
        let exit = Some(Signal::Exit);
        if self.stop_hit(self.effective_stoploss_pct(), c, l) || self.stop_hit(self.cfg.stoploss_pct, c, l) {
            return exit;
        }
        let tp = self.effective_takeprofit_pct();
        if tp > 0.0 && c >= self.entry_price * (1.0 + tp / 100.0) {
            self.exit_reason = "take_profit".into();
            return exit;
        }
        let cfg = &self.cfg;
        if self.regime == Regime::Exhaustion && self.exhaustion_bar_count as f64 >= cfg.exhaustion_bars_limit.trunc() {
            self.exit_reason = "exhaustion_exit".into();
            return exit;
        }
        if self.regime == Regime::Reversal {
            if self.reversal_bar_count as f64 >= cfg.reversal_exit_confirm_bars.trunc()
                && self.signal_strength > cfg.signal_noise
            {
                self.exit_reason = "reversal_exit".into();
                return exit;
            }
            if self.reversal_bar_count as f64 >= cfg.reversal_exit_bars_max.trunc() {
                self.exit_reason = "reversal_exit_max".into();
                return exit;
            }
        }
        if self.no_motion_count >= 60 {
            self.exit_reason = "stale_exit".into();
            return exit;
        }
        self.exit_reason.clear();
        None
    }
}
