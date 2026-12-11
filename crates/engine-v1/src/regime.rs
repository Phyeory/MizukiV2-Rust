//! The V1 regime state machine: IDLE/EXHAUSTION → CONTINUATION → TREND →
//! EXHAUSTION/REVERSAL, gated by trend confidence.  Entries are emitted only
//! on EXHAUSTION→CONTINUATION or REVERSAL→CONTINUATION up-turns.

use domain::{Direction, Regime, Signal};

use crate::config::bars;
use crate::engine::{V1Engine, min_max};

fn opposite(d: Direction) -> Direction {
    if d == Direction::Up { Direction::Down } else { Direction::Up }
}

impl V1Engine {
    fn enter_exhaustion(&mut self, from: Direction) {
        self.regime = Regime::Exhaustion;
        self.trend_before_exhaustion = from;
        self.exhaustion_bar_count = 0;
        self.reversal_confirm_count = 0;
        self.exhaustion_persist_count = 0;
    }

    /// Up-turn entry confirmation shared by both CONTINUATION paths.
    fn up_turn_entry(&self, c: f64, dir: Direction, delta_aligned: bool) -> bool {
        let cfg = &self.cfg;
        if !self.passes_entry_gate(c, dir) {
            return false;
        }
        let conds = [
            self.signal_strength > cfg.signal_strong,
            delta_aligned,
            self.is_leaving_hvn(c, dir),
            self.accel > 0.0,
            self.ema_cross_valid,
            self.s_effective > cfg.s_effective_threshold,
        ];
        conds.iter().filter(|x| **x).count() >= 3
    }

    fn start_continuation(&mut self, c: f64) {
        self.trend_start_atr = self.atr_val();
        self.start_new_profile(c);
        self.exhaustion_bar_count = 0;
    }

    pub(crate) fn detect_regime(&mut self, c: f64) -> Option<Signal> {
        let direction = self.detect_direction();
        let s = self.signal_strength;
        let cfg = self.cfg.clone();
        let roc_decreasing = self.m_hat.abs() < self.prev_m_hat.abs();
        let roc_zero_cross = self.prev_m_hat != 0.0 && self.m_hat * self.prev_m_hat < 0.0;
        let momentum_decay = self.m_hat.abs() - self.prev_m_hat.abs() < 0.0;
        let atr = self.atr_val();
        let atr_expanding = self.trend_start_atr > 0.0 && atr != 0.0 && atr > self.trend_start_atr * 1.1;
        let in_chop = self.is_chop_zone(c) || self.in_local_chop;
        let n = self.s_hist.len();
        let s_decreasing = n >= 2 && self.s_hist[n - 1] < self.s_hist[n - 2];
        let n_stall = bars(cfg.exhaustion_stall_bars);
        let price_stalling = atr > 0.0 && self.closes.len() >= n_stall && {
            let (lo, hi) = min_max(&self.closes[self.closes.len() - n_stall..]);
            hi - lo < cfg.exhaustion_stall_atr_pct * atr
        };
        let (mut in_hvn_current, mut in_hvn_opposite, mut in_lvn) = (false, false, false);
        let (mut strong_opposite_delta, mut delta_aligned) = (false, false);
        if let Some(p) = &self.profile {
            in_hvn_current = p.in_hvn(c, Some(direction));
            in_hvn_opposite = p.in_hvn(c, Some(opposite(direction)));
            in_lvn = p.in_lvn(c);
            let cum = p.cumulative_delta();
            strong_opposite_delta = (direction == Direction::Up && cum < -cfg.delta_threshold)
                || (direction == Direction::Down && cum > cfg.delta_threshold);
            delta_aligned = (direction == Direction::Up && cum > 0.0)
                || (direction == Direction::Down && cum < 0.0);
        }

        if self.trend_confidence < cfg.confidence_low {
            if self.regime != Regime::Exhaustion && !self.in_position {
                self.enter_exhaustion(self.direction);
                self.exhaustion_phase_high = 0.0;
            }
            return None;
        }

        if self.trend_confidence < cfg.confidence_high {
            return self.low_confidence_hold(c);
        }

        let mut signal = None;
        match self.regime {
            Regime::Trend => {
                self.trend_bar_count += 1;
                if (self.trend_bar_count as f64) < cfg.min_trend_bars.trunc() {
                    return None;
                }
                let conds = [
                    !self.spread_expanding,
                    roc_decreasing,
                    momentum_decay,
                    s < cfg.signal_strong,
                    self.accel < 0.0,
                    s_decreasing,
                    price_stalling,
                    price_stalling,
                ];
                let met = conds.iter().filter(|x| **x).count();
                if met >= if in_chop { 6 } else { 3 } {
                    if momentum_decay && s_decreasing {
                        self.exhaustion_persist_count += 1;
                    } else {
                        self.exhaustion_persist_count = 0;
                    }
                    let needed = if price_stalling { 1.0 } else { cfg.exhaustion_persist_bars.trunc() };
                    if self.exhaustion_persist_count as f64 >= needed {
                        self.enter_exhaustion(self.direction);
                        return None;
                    }
                } else {
                    self.exhaustion_persist_count = 0;
                }
                if direction != self.direction && direction != Direction::None {
                    if self.ema_cross_valid && s > cfg.signal_strong {
                        self.turn_reversal(direction);
                        self.exhaustion_persist_count = 0;
                        return None;
                    }
                    if roc_zero_cross && self.ema_cross_valid {
                        self.trend_reversal_confirm_count += 1;
                        if self.trend_reversal_confirm_count as f64 >= cfg.reversal_confirm_bars.trunc() {
                            self.turn_reversal(direction);
                            return None;
                        }
                    } else {
                        self.trend_reversal_confirm_count = 0;
                    }
                    self.exhaustion_persist_count += 1;
                    if self.exhaustion_persist_count as f64 >= cfg.exhaustion_persist_bars.trunc() {
                        self.enter_exhaustion(self.direction);
                        return None;
                    }
                } else {
                    self.trend_reversal_confirm_count = 0;
                }
            }
            Regime::Exhaustion => {
                self.exhaustion_bar_count += 1;
                if let Some(&last) = self.closes.last() {
                    self.exhaustion_phase_high = self.exhaustion_phase_high.max(last);
                }
                let cold_start = self.trend_before_exhaustion == Direction::None;
                let threshold = if cold_start { cfg.signal_noise } else { cfg.signal_strong };
                if self.spread_expanding && s > threshold && !momentum_decay {
                    self.regime = Regime::Continuation;
                    self.direction = direction;
                    if direction == self.trend_before_exhaustion || cold_start {
                        if cold_start {
                            self.trend_before_exhaustion = opposite(direction);
                        }
                        if direction == Direction::Down && self.in_position {
                            signal = Some(Signal::Exit);
                        }
                    } else if direction == Direction::Up && self.trend_before_exhaustion == Direction::Down {
                        let persist_ok = s > cfg.signal_strong
                            || self.exhaustion_bar_count as f64 >= cfg.exhaustion_persist_bars.trunc();
                        let retraced =
                            self.exhaustion_phase_high <= 0.0 || c < self.exhaustion_phase_high * 0.998;
                        let peaked = self.momentum_past_peak() && !self.spread_expanding;
                        if persist_ok
                            && !self.in_position
                            && s > cfg.signal_weak
                            && self.m_hat > 0.0
                            && !peaked
                            && retraced
                            && self.up_turn_entry(c, direction, delta_aligned)
                        {
                            signal = Some(Signal::Buy);
                        }
                    } else if direction == Direction::Down && self.in_position {
                        signal = Some(Signal::Exit);
                    }
                    self.start_continuation(c);
                    self.exhaustion_phase_high = 0.0;
                    return signal;
                }
                let flipped = direction != Direction::None
                    && direction != self.trend_before_exhaustion
                    && self.ema_cross_valid;
                let rev = [roc_zero_cross, atr_expanding, strong_opposite_delta, in_hvn_opposite || in_lvn, flipped];
                if rev.iter().all(|x| *x) {
                    self.reversal_confirm_count += 1;
                    if self.reversal_confirm_count as f64 >= cfg.reversal_confirm_bars.trunc() {
                        let d = if direction != Direction::None { direction } else { self.direction };
                        self.prev_direction = d;
                        self.direction = d;
                        self.regime = Regime::Reversal;
                        self.reversal_bar_count = 0;
                        self.reversal_confirm_count = 0;
                        self.exhaustion_phase_high = 0.0;
                        return None;
                    }
                } else {
                    self.reversal_confirm_count = 0;
                }
                if self.exhaustion_bar_count as f64 >= cfg.exhaustion_bars_limit.trunc() && self.in_position {
                    signal = Some(Signal::Exit);
                }
            }
            Regime::Reversal => {
                self.reversal_bar_count += 1;
                let new_dir = self.detect_direction();
                let ema_cross =
                    new_dir != Direction::None && new_dir != self.prev_direction && self.ema_cross_valid;
                let conds = [ema_cross, s > cfg.signal_strong, delta_aligned, in_hvn_current, self.spread_expanding];
                if conds.iter().filter(|x| **x).count() >= 3 && ema_cross {
                    self.regime = Regime::Continuation;
                    self.direction = new_dir;
                    if new_dir == Direction::Up && self.prev_direction == Direction::Down {
                        if !self.in_position
                            && s > cfg.signal_weak
                            && self.m_hat > 0.0
                            && self.up_turn_entry(c, new_dir, delta_aligned)
                        {
                            signal = Some(Signal::Buy);
                        }
                    } else if new_dir == Direction::Down
                        && self.prev_direction == Direction::Up
                        && self.in_position
                    {
                        signal = Some(Signal::Exit);
                    }
                    self.start_continuation(c);
                    self.trend_bar_count = 0;
                    return signal;
                }
                if s < cfg.signal_noise && !roc_zero_cross && !momentum_decay {
                    // Unlike the other demotions, this one keeps the
                    // exhaustion persistence counter (original behaviour).
                    let persist = self.exhaustion_persist_count;
                    self.enter_exhaustion(self.prev_direction);
                    self.exhaustion_persist_count = persist;
                    self.exhaustion_phase_high = 0.0;
                    return None;
                }
            }
            Regime::Continuation => {
                if self.trend_confidence >= cfg.entry_confidence_high && self.spread_expanding {
                    self.regime = Regime::Trend;
                    self.trend_bar_count = 0;
                    return None;
                }
            }
            Regime::Idle => {}
        }
        if direction != Direction::None && matches!(self.regime, Regime::Exhaustion | Regime::Reversal) {
            self.direction = direction;
        }
        signal
    }

    fn turn_reversal(&mut self, direction: Direction) {
        self.prev_direction = self.direction;
        self.regime = Regime::Reversal;
        self.direction = direction;
        self.reversal_bar_count = 0;
        self.trend_reversal_confirm_count = 0;
    }

    /// Mid-confidence band: hold the regime; demote a bleeding in-position
    /// TREND to EXHAUSTION, or flag a Langevin drift below entry as REVERSAL.
    fn low_confidence_hold(&mut self, c: f64) -> Option<Signal> {
        let cfg = self.cfg.clone();
        let entry = self.entry_price;
        let long = self.in_position && self.position_direction == Direction::Up;
        let underwater = entry > 0.0 && c < entry * (1.0 - cfg.bleed_underwater_pct / 100.0);
        let in_trend = self.regime == Regime::Trend && long && underwater;
        let eligible = if cfg.bleed_drop_from_peak_pct > 0.0 && self.peak_price > entry {
            let drop = if self.peak_price > 0.0 { (self.peak_price - c) / self.peak_price * 100.0 } else { 0.0 };
            in_trend && drop >= cfg.bleed_drop_from_peak_pct
        } else {
            in_trend
                && self.trend_confidence < cfg.bleed_demote_threshold
                && self.signal_strength < cfg.bleed_signal_threshold
        };
        if eligible {
            self.bleed_eligible += 1;
        } else {
            self.bleed_eligible = 0;
        }
        if eligible && self.bleed_eligible as f64 >= cfg.bleed_persist_bars.trunc() {
            self.regime = Regime::Exhaustion;
            self.trend_before_exhaustion = self.direction;
            self.exhaustion_bar_count = self.exhaustion_bar_count.max(cfg.exhaustion_bars_limit.trunc() as u64);
            self.reversal_confirm_count = 0;
            self.exhaustion_persist_count = 0;
            self.exhaustion_phase_high = self.exhaustion_phase_high.max(self.peak_price);
            self.bleed_eligible = 0;
            return None;
        }
        if long && entry > 0.0 && cfg.langevin_drift_stay > 0.0 {
            let tripwire = entry * (1.0 - cfg.langevin_drift_pct / 100.0);
            let low = if c > 0.0 { self.p_hat.min(c) } else { self.p_hat };
            if low < tripwire {
                self.p_hat_below_entry += 1;
            } else {
                self.p_hat_below_entry = 0;
            }
        } else {
            self.p_hat_below_entry = 0;
        }
        if self.p_hat_below_entry as f64 >= cfg.langevin_drift_stay.trunc() {
            self.regime = Regime::Reversal;
            self.prev_direction = self.direction;
            self.direction = Direction::Down;
            self.reversal_bar_count = 0;
            self.trend_reversal_confirm_count = 0;
            self.exhaustion_persist_count = 0;
            self.p_hat_below_entry = 0;
        }
        None
    }
}
