//! V1 entry gate and its volume-profile / candle-body helpers.

use domain::Direction;

use crate::config::bars;
use crate::engine::{V1Engine, min_max};

impl V1Engine {
    /// Mean |close−open| of the bodies in `[from, to)` (negative offsets).
    fn mean_body(&self, from: usize, to: usize) -> f64 {
        let n = self.closes.len();
        let bodies: Vec<f64> = (n - from..n - to).map(|i| (self.closes[i] - self.opens[i]).abs()).collect();
        if bodies.is_empty() { 0.0 } else { crate::engine::mean(&bodies) }
    }

    fn last_body(&self) -> f64 {
        let n = self.closes.len();
        (self.closes[n - 1] - self.opens[n - 1]).abs()
    }

    /// Last body > multiplier × mean of the previous `spike_lookback-1` bodies.
    fn short_spike(&self) -> bool {
        let n = self.opens.len();
        if n < 2 {
            return false;
        }
        let lookback = bars(self.cfg.spike_lookback_bars).min(n);
        if lookback < 2 {
            return false;
        }
        let avg = self.mean_body(lookback, 1);
        avg > 0.0 && self.last_body() > self.cfg.spike_atr_multiplier * avg
    }

    fn spike_on_long_baseline(&self) -> bool {
        let base = bars(self.cfg.body_baseline_bars);
        let look = bars(self.cfg.spike_lookback_bars);
        if self.opens.len() < base + look {
            return self.short_spike();
        }
        let avg_calm = self.mean_body(base + look, look);
        avg_calm > 0.0 && self.last_body() > self.cfg.spike_atr_multiplier * avg_calm
    }

    pub(crate) fn is_leaving_hvn(&self, c: f64, direction: Direction) -> bool {
        match &self.profile {
            Some(p) if direction == Direction::Up => !p.in_hvn(c, Some(Direction::Down)),
            _ => true,
        }
    }

    pub(crate) fn passes_entry_gate(&self, c: f64, direction: Direction) -> bool {
        let cfg = &self.cfg;
        let up = direction == Direction::Up;
        let mcap = self.market_cap_usd;
        if up
            && mcap > 0.0
            && ((cfg.mcap_low_usd > 0.0 && mcap < cfg.mcap_low_usd)
                || (cfg.mcap_high_usd > 0.0 && mcap > cfg.mcap_high_usd))
        {
            return false;
        }
        let bc = self.bar_count as f64;
        if cfg.max_entry_bar_count > 0.0 && bc > cfg.max_entry_bar_count.trunc() {
            return false;
        }
        let (lo, hi) = (cfg.forbidden_bc_lo.trunc(), cfg.forbidden_bc_hi.trunc());
        if lo > 0.0 && hi > 0.0 && lo <= bc && bc <= hi {
            return false;
        }
        if up && self.ema_macro.is_some_and(|m| c < m) {
            return false;
        }
        if self.trend_confidence < cfg.entry_confidence_high || self.in_local_chop {
            return false;
        }
        if up {
            if !self.pre_entry_stable_up
                || (self.price_overextended(c) && self.signal_strength > cfg.signal_strong)
                || self.momentum_past_peak()
            {
                return false;
            }
            let spike_context = (bars(cfg.body_baseline_bars) / 2).max(5) as u64;
            if self.trend_bar_count >= spike_context && self.spike_on_long_baseline() {
                return false;
            }
        }
        let lrb = bars(cfg.local_range_bars);
        if self.closes.len() >= lrb {
            let (low, high) = min_max(&self.closes[self.closes.len() - lrb..]);
            let range = high - low;
            if range > 0.0 && c > 0.0 {
                let pos = (c - low) / range;
                if pos < 0.4 {
                    return false;
                }
                if range / c * 100.0 < cfg.consolidation_range_pct && (0.35..=0.65).contains(&pos) {
                    return false;
                }
            }
        }
        if self.atr_val() > 0.0 && self.short_spike() {
            return false;
        }
        if let Some(p) = &self.profile {
            if p.in_hvn(c, None) && self.signal_strength < cfg.signal_strong * 1.2 {
                return false;
            }
            if up {
                for b in p.hvn(3) {
                    let mid = b.mid();
                    if mid > c && (mid - c) / c < 0.005 && b.delta() < 0.0 {
                        return false;
                    }
                }
            }
        }
        true
    }
}
