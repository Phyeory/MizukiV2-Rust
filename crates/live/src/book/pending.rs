//! Queue and launch engine signals.  A signal that cannot launch yet (swap
//! in flight, previous sell settling, re-entry block) stays pending and is
//! retried at every later state, as the backtester never drops a queued
//! signal.

use domain::{Regime, Signal, Step};
use serde_json::json;

use super::{Book, Command, PendingBuy, PendingExit};
use crate::trade::{LiveTrade, Status};

fn fallback_exit_reason(regime: Regime) -> &'static str {
    match regime {
        Regime::Reversal => "reversal_exit",
        Regime::Exhaustion => "exhaustion_exit",
        Regime::Continuation => "continuation_exit",
        Regime::Trend => "trend_exit",
        Regime::Idle => "exit_signal",
    }
}

impl Book {
    /// Resolve deferred anchors and boundaries, then launch whatever is
    /// pending and allowed.  `s` is the current state `[o, h, l, c]`.
    pub(super) fn execute_pending(&mut self, t: i64, s: [f64; 4], via: &str, now: f64) {
        if self.warming_up {
            return;
        }
        self.resolve_exit_anchor(t);
        if self.latency_mode() {
            if let Some(b) = self.buy_open_boundary.filter(|b| t as f64 > *b) {
                self.buy_open_boundary = None;
                let price = self.buy_anchor.unwrap_or(self.last_price);
                self.engine.notify_opened(price);
                self.journal("engine_boundary", json!({"kind": "open", "boundary_t": b, "price": self.buy_anchor}));
            }
            if let Some(b) = self.exit_close_boundary.filter(|b| t as f64 > *b) {
                self.exit_close_boundary = None;
                self.engine.notify_closed();
                self.journal("engine_boundary", json!({"kind": "close", "boundary_t": b}));
            }
        }

        if let Some(p) = self.pending_buy.clone() {
            let allowed = self.current.is_none()
                && !self.swap_in_flight
                && !self.is_buy_pending()
                && now >= self.buy_failed_until
                && !self.mcap_stop
                && !self.no_motion_stop;
            if !allowed || (t as f64) < p.delay_until_t {
                return;
            }
            let fill = self.buy_anchor.unwrap_or(s[3] * (1.0 + self.slip()));
            let entry_t = self.buy_sig_t.unwrap_or(t);
            self.journal(
                "signal_launch",
                json!({
                    "action": "buy", "reason": p.reason, "signal_t": entry_t, "launch_t": t, "via": via,
                    "fill_source": if self.buy_anchor.is_some() { "anchor" } else { "sc_fallback" },
                    "fill_price": fill,
                }),
            );
            self.current = Some(LiveTrade::new(
                &self.cfg.mint,
                entry_t as f64,
                fill,
                self.cfg.buy_size_sol,
                &p.reason,
                Status::Pending,
            ));
            self.last_trade_action = Some("buy");
            self.last_motion_ts = now;
            if self.policy.entry_delay_seconds <= 0.0 {
                self.engine.notify_opened(fill);
                self.buy_anchor = None;
                self.buy_sig_t = None;
            }
            self.pending_buy = None;
            self.last_swap_request = Some(json!({
                "action": "buy", "token": self.cfg.mint, "amount_sol": self.cfg.buy_size_sol,
                "reason": p.reason, "price": s[3],
            }));
            self.launch(Command::Buy { reason: p.reason });
        } else if let Some(p) = self.pending_exit.clone() {
            if self.current.is_none() || self.swap_in_flight {
                return;
            }
            if p.delay_until_t > 0.0 && (t as f64) < p.delay_until_t {
                return;
            }
            let was_deferred = p.delay_until_t > 0.0;
            if let Some(tr) = self.current.as_mut() {
                tr.status = Status::Closing;
                tr.exit_reason = p.reason.clone();
            }
            self.last_trade_action = Some("exit");
            if !was_deferred || self.exit_close_boundary.is_none() {
                self.exit_close_boundary = None;
                self.engine.notify_closed();
            }
            self.pending_exit = None;
            let anchor_state = match (self.exit_anchor, self.exit_anchor_exact) {
                (Some(_), true) => "frozen_exact",
                (Some(_), false) => "frozen_provisional",
                (None, _) => "instant_or_fallback",
            };
            self.journal(
                "signal_launch",
                json!({"action": "exit", "reason": p.reason, "launch_t": t, "via": via, "anchor_state": anchor_state}),
            );
            self.last_swap_request =
                Some(json!({"action": "sell", "token": self.cfg.mint, "reason": p.reason, "price": s[3]}));
            self.launch(Command::Sell { reason: p.reason });
        }
    }

    /// Freeze a deferred exit's anchor at the path price of its target
    /// time: exact once a later candle bounds the target, provisional once
    /// the clock has passed it.
    fn resolve_exit_anchor(&mut self, t: i64) {
        let Some(target) = self.exit_anchor_target_t else { return };
        if self.exit_anchor.is_some() && self.exit_anchor_exact {
            return;
        }
        let bounded = self.path.range(..=target.floor() as i64).next_back().is_some()
            && self.path.range(target.floor() as i64 + 1..).next().is_some();
        if bounded {
            let raw = self.path_price_at(target);
            self.exit_anchor_target_t = None;
            if raw > 0.0 {
                self.exit_anchor = Some(raw * (1.0 - self.slip()));
                self.exit_anchor_exact = true;
            }
        } else if self.exit_anchor.is_none() && t as f64 > target {
            let raw = self.path_price_at(target);
            if raw > 0.0 {
                self.exit_anchor = Some(raw * (1.0 - self.slip()));
                self.exit_anchor_exact = false;
            }
        }
    }

    fn clear_pending_buy(&mut self) {
        self.pending_buy = None;
        self.buy_anchor = None;
        self.buy_open_boundary = None;
        self.buy_sig_t = None;
    }

    /// Queue the signal one engine state produced.
    pub(super) fn queue_signal(&mut self, step: &Step, s: [f64; 4], t: i64, now: f64) {
        if self.warming_up || self.completed < self.warmup_candles {
            return;
        }
        let in_pos = self.engine.in_position();
        let closing = self.current.as_ref().is_some_and(|c| c.status == Status::Closing);
        let slip = self.slip();
        match step.signal {
            Signal::Buy if self.pending_buy.is_none() && !in_pos && (self.current.is_none() || closing) => {
                if now < self.buy_failed_until {
                    if !self.buy_fail_announced {
                        self.buy_fail_announced = true;
                        let left = (self.buy_failed_until - now).max(0.0);
                        self.log(
                            tracing::Level::INFO,
                            format!("[BUY BLOCK] BUY signal suppressed — re-entry block active for another {left:.0}s"),
                        );
                    }
                    self.note_suppressed("buy", "buy_fail_block", t);
                    self.clear_pending_buy();
                    return;
                }
                let reason = format!("buy_{}", step.regime.as_str());
                self.capture_signal("buy", &reason, t, s[3]);
                let delay = self.policy.entry_delay_seconds;
                self.pending_buy = Some(PendingBuy { reason, queued: now, delay_until_t: t as f64 + delay });
                if delay > 0.0 {
                    self.buy_anchor = Some(s[0] * (1.0 + slip));
                    self.buy_sig_t = Some(t);
                    self.buy_open_boundary = Some(t as f64 + delay);
                } else {
                    self.buy_anchor = Some(s[3] * (1.0 + slip));
                }
                self.pending_exit = None;
                if delay <= 0.0 {
                    self.execute_pending(t, s, "state", now);
                }
            }
            Signal::Exit if self.current.is_some() && self.pending_exit.is_none() && !closing => {
                let reason = if step.exit_reason.is_empty() {
                    fallback_exit_reason(step.regime).to_string()
                } else {
                    step.exit_reason.clone()
                };
                self.capture_signal("exit", &reason, t, s[3]);
                self.pending_buy = None;
                self.buy_anchor = None;
                let delay_until_t =
                    if self.policy.defers_exit(&reason) { t as f64 + self.policy.exit_delay_seconds } else { 0.0 };
                self.pending_exit = Some(PendingExit { reason, queued: now, delay_until_t });
                if delay_until_t > 0.0 {
                    self.exit_close_boundary = Some(delay_until_t);
                    self.exit_anchor = None;
                    self.exit_anchor_exact = false;
                    self.exit_anchor_target_t = Some(delay_until_t);
                } else {
                    let raw = simulate::intrabar_price(s[0], s[1], s[2], s[3], self.fill_fraction());
                    self.exit_anchor = Some(raw * (1.0 - slip));
                }
                self.execute_pending(t, s, "state", now);
            }
            Signal::Buy => {
                if self.pending_buy.is_some() {
                    self.note_suppressed("buy", "already_pending", t);
                } else if in_pos {
                    self.note_suppressed("buy", "engine_in_position", t);
                } else if let Some(c) = self.current.as_ref().filter(|c| c.status != Status::Closing) {
                    let st = serde_json::to_value(c.status).ok().and_then(|v| v.as_str().map(String::from));
                    self.note_suppressed("buy", &format!("position_open:{}", st.unwrap_or_default()), t);
                }
            }
            Signal::Exit => {
                let detail = if self.current.is_none() {
                    "no_position"
                } else if self.pending_exit.is_some() {
                    "already_pending"
                } else {
                    "already_closing"
                };
                self.note_suppressed("exit", detail, t);
            }
            Signal::None => {}
        }
    }

    /// `signals.jsonl`: the engine's full snapshot at the signal instant.
    fn capture_signal(&mut self, signal: &str, reason: &str, t: i64, price: f64) {
        let now = chrono::Utc::now();
        let (fields, coefficients, engine_state) = self.engine.signal_capture(signal, price);
        let rounded_price = (price * 1e10).round() / 1e10;
        let rec = json!({
            "ts": now.timestamp_micros() as f64 / 1e6,
            "iso": now.format("%Y-%m-%dT%H:%M:%S%.3f+00:00").to_string(),
            "event": format!("{signal}_signal"),
            "signal": signal,
            "engine_version": self.engine.version(),
            "reason": reason,
            "candle_time": t,
            "price": rounded_price,
            "fields": fields,
            "coefficients": coefficients,
            "engine_state": engine_state,
        });
        self.effects.push(super::Effect::Signal(rec));
    }
}
