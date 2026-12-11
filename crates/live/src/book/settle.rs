//! Executor feedback (buy/sell settled or failed), emergency stops and the
//! watchdog's book-side checks.

use serde_json::json;

use super::{BUY_FAIL_REENTRY_BLOCK_S, Book, Command};
use crate::trade::{LiveTrade, Status, effective_mcap_floor};

/// An emergency stop the trader must act on: sell (if in position), then
/// terminate the session.
#[derive(Debug, Clone, PartialEq)]
pub struct Stop {
    pub exit_reason: &'static str,
    pub event: &'static str,
    pub detail: String,
}

impl Book {
    /// The buy landed: `tokens_ui` held for `sig`.
    pub fn confirm_open(&mut self, sig: &str, tokens_ui: f64) {
        self.buy_tx_in_flight = false;
        if let Some(t) = self.current.as_mut().filter(|t| t.tx_hash_buy == sig) {
            t.status = Status::Open;
            t.size_tokens = tokens_ui;
        }
        self.session_first_buy = false;
    }

    /// The buy broadcast: record the signature and provisional size.
    pub fn buy_broadcast(&mut self, sig: &str, tokens_ui: f64) {
        self.buy_tx_in_flight = true;
        if let Some(t) = self.current.as_mut() {
            t.tx_hash_buy = sig.to_string();
            t.size_tokens = tokens_ui;
            t.status = Status::Pending;
        }
        self.last_exit_signal_ts = 0.0;
    }

    /// A failed buy whose tokens turned out to be in the wallet anyway:
    /// adopt them as the open position.
    pub fn adopt_failed_buy(&mut self, tokens_ui: f64) {
        self.buy_tx_in_flight = false;
        if let Some(t) = self.current.as_mut() {
            t.status = Status::Open;
            t.size_tokens = tokens_ui;
        }
        self.session_first_buy = false;
    }

    /// The buy definitively failed and the wallet holds nothing: go flat,
    /// clear every pending signal and block re-entry.
    pub fn fail_buy_flat(&mut self, detail: &str, now: f64) {
        if let Some(mut failed) = self.current.take() {
            failed.status = Status::Failed;
            failed.exit_reason = format!("buy_failed: {detail}");
            failed.exit_time = Some(now);
            self.journal("buy_failed", json!({"detail": detail, "trade": failed}));
            self.history.push(failed);
        }
        self.buy_tx_in_flight = false;
        self.pending_buy = None;
        self.buy_anchor = None;
        self.buy_open_boundary = None;
        self.buy_sig_t = None;
        self.exit_close_boundary = None;
        self.pending_exit = None;
        self.buy_failed_until = now + BUY_FAIL_REENTRY_BLOCK_S;
        self.buy_fail_announced = false;
        self.engine.notify_closed();
    }

    /// Book a confirmed sell.  PnL is cash (SOL received − basis); the
    /// modeled PnL prices the same tokens at the frozen exit anchor.
    pub fn confirm_sell(&mut self, sig: &str, sol_received: f64, actual_price: f64, now: f64) -> Option<LiveTrade> {
        let mut t = self.current.take()?;
        t.tx_hash_sell = sig.to_string();
        t.exit_price_actual = Some(actual_price);
        t.cash_sol_received = sol_received;
        t.exit_time = Some(now);
        let basis = if t.size_sol > 0.0 { t.size_sol } else { t.cost_sol };
        t.cash_pnl_sol = if basis > 0.0 { sol_received - basis } else { sol_received };
        let slip = self.slip();
        let anchor = self.exit_anchor.take().unwrap_or_else(|| {
            let base = if self.last_price != 0.0 { self.last_price } else { actual_price };
            if base != 0.0 { base * (1.0 - slip) } else { actual_price }
        });
        self.exit_anchor_exact = false;
        self.exit_anchor_target_t = None;
        t.exit_price = Some(anchor);
        if basis > 0.0 && t.entry_price > 0.0 && anchor > 0.0 {
            let fees = basis * 0.001;
            t.fee_sol = fees;
            let proceeds = basis / t.entry_price * anchor;
            t.modeled_pnl_sol = proceeds - fees - basis;
            t.modeled_pnl_pct = t.modeled_pnl_sol / basis * 100.0;
        } else {
            t.modeled_pnl_sol = t.cash_pnl_sol;
            t.modeled_pnl_pct = if t.entry_price > 0.0 && anchor > 0.0 {
                (anchor - t.entry_price) / t.entry_price * 100.0
            } else {
                0.0
            };
        }
        t.pnl_sol = t.cash_pnl_sol;
        t.pnl_pct = if basis > 0.0 { t.pnl_sol / basis * 100.0 } else { t.modeled_pnl_pct };
        t.status = Status::Closed;
        self.stats.book_close(t.pnl_sol, t.cash_pnl_sol);
        self.history.push(t.clone());
        if t.entry_reason == "watchdog_adopted_orphan" {
            self.adopted_bag = false;
        }
        if self.exit_close_boundary.is_none() {
            self.engine.notify_closed();
        }
        self.pending_exit = None;
        self.last_exit_signal_ts = 0.0;
        self.journal(
            "trade_closed",
            json!({
                "trade": t,
                "tx_hash_buy": (!t.tx_hash_buy.is_empty()).then_some(&t.tx_hash_buy),
                "tx_hash_sell": (!t.tx_hash_sell.is_empty()).then_some(&t.tx_hash_sell),
                "sol_received": sol_received, "exit_price": t.exit_price, "exit_price_actual": actual_price,
                "cash_sol_received": sol_received, "cash_pnl_sol": t.cash_pnl_sol,
                "pnl_sol": t.pnl_sol, "pnl_pct": t.pnl_pct, "fee_sol": t.fee_sol,
                "modeled_pnl_sol": t.modeled_pnl_sol, "modeled_pnl_pct": t.modeled_pnl_pct,
                "stats": self.stats.to_json(),
            }),
        );
        Some(t)
    }

    /// A "confirmed" sell left `remaining_ui` tokens behind: reopen the
    /// trade and undo its booking so the watchdog sells the rest.
    pub fn reopen_partial(&mut self, closed: &LiveTrade, remaining_ui: f64, now: f64) {
        if self.current.is_some() {
            return;
        }
        let mut t = closed.clone();
        t.status = Status::Open;
        t.exit_time = None;
        t.exit_price = None;
        t.exit_reason = "watchdog_retry".into();
        t.size_tokens = remaining_ui;
        t.pnl_sol = 0.0;
        t.pnl_pct = 0.0;
        t.tx_hash_sell.clear();
        if self.history.last() == Some(closed) {
            self.history.pop();
        }
        self.stats.unbook_close(closed.pnl_sol);
        self.current = Some(t);
        self.last_exit_signal_ts = now;
        self.engine.notify_opened(self.last_price);
        self.journal("trade_resurrected", json!({"remaining_tokens": remaining_ui}));
    }

    /// The old `confirm_failed` hook: a buy that failed outright goes flat;
    /// a failed sell returns the trade to open.
    pub fn confirm_failed(&mut self, buy: bool) {
        if buy {
            if self.current.take().is_some() {
                self.engine.notify_closed();
            }
        } else if let Some(t) = self.current.as_mut() {
            t.status = Status::Open;
        }
    }

    /// Manual buy: open a pending position outside the signal path.
    pub fn begin_manual_buy(&mut self, now: f64) -> bool {
        if self.current.is_some() || self.is_buy_pending() {
            return false;
        }
        let price = if self.last_price != 0.0 { self.last_price } else { 1.0 };
        self.current = Some(LiveTrade::new(
            &self.cfg.mint,
            now.floor(),
            price,
            self.cfg.buy_size_sol,
            "manual_test_buy",
            Status::Pending,
        ));
        self.last_motion_ts = now;
        self.journal("manual_buy_triggered", json!({}));
        true
    }

    /// Mark the position closing with `reason` (manual sell, teardown, stops).
    pub fn begin_close(&mut self, reason: &str) -> bool {
        let Some(t) = self.current.as_mut() else { return false };
        t.status = Status::Closing;
        t.exit_reason = reason.to_string();
        true
    }

    /// A dev/insider sell inside the exit window while holding: the exit
    /// reason to fire at once.
    pub fn holder_flow_exit(&self, now: f64) -> Option<String> {
        if self.current.is_none() || self.swap_in_flight || self.pending_exit.is_some() || self.is_buy_pending() {
            return None;
        }
        self.engine.holder_flow_exit(now as i64)
    }

    /// Fire a holder-flow exit as a consumed action (no pending retry can
    /// double-fire it).
    pub fn fire_immediate_exit(&mut self, reason: &str) {
        if self.current.is_none() || self.swap_in_flight {
            return;
        }
        self.begin_close(reason);
        self.pending_exit = None;
        self.pending_buy = None;
        self.buy_anchor = None;
        self.buy_open_boundary = None;
        self.buy_sig_t = None;
        self.exit_close_boundary = None;
        self.last_trade_action = Some("exit");
        self.engine.notify_closed();
        self.launch(Command::Sell { reason: reason.to_string() });
    }

    /// Market-cap floor and pool-drain guard.  Returns the stop to execute
    /// (once; later calls return `None` after a stop was raised).
    pub fn market_cap(&mut self, mcap_usd: f64, pool_sol: f64, now: f64) -> Option<Stop> {
        if self.mcap_stop {
            return None;
        }
        if pool_sol > 0.0 && self.cfg.rug_pool_drain_pct > 0.0 {
            self.pool_sol_win.push_back((now, pool_sol));
            let cut = now - self.cfg.rug_pool_drain_window_s;
            self.pool_sol_win.retain(|(t, _)| *t >= cut);
            let (peak_ts, peak) =
                self.pool_sol_win.iter().copied().fold((now, 0.0), |a, b| if b.1 > a.1 { b } else { a });
            if peak > 0.0
                && now - peak_ts >= self.cfg.rug_pool_drain_min_span_s
                && pool_sol <= peak * (1.0 - self.cfg.rug_pool_drain_pct)
            {
                self.mcap_stop = true;
                return Some(Stop {
                    exit_reason: "pool_drain_stop",
                    event: "pool_drain_stop",
                    detail: format!("Pool drained {peak:.2}->{pool_sol:.2} SOL — session stopped"),
                });
            }
        }
        if mcap_usd <= 0.0 {
            return None;
        }
        self.last_market_cap_usd = mcap_usd;
        if self.cfg.mcap_floor_frac > 0.0 && self.mcap_ref_usd <= 0.0 {
            self.mcap_ref_usd = mcap_usd;
        }
        let floor = effective_mcap_floor(self.mcap_ref_usd, self.cfg.min_market_cap_usd, self.cfg.mcap_floor_frac);
        if mcap_usd >= floor {
            return None;
        }
        self.mcap_stop = true;
        Some(Stop {
            exit_reason: "mcap_floor_stop",
            event: "mcap_stop",
            detail: format!("Market cap ${mcap_usd:.0} below ${floor:.0} floor — session stopped"),
        })
    }

    /// Idle and no price change for `no_motion_stop_seconds`.
    pub fn no_motion_due(&self, now: f64) -> bool {
        if self.cfg.no_motion_stop_seconds <= 0.0 || self.no_motion_stop || self.warming_up {
            return false;
        }
        if self.current.is_some()
            || self.pending_buy.is_some()
            || self.pending_exit.is_some()
            || self.swap_in_flight
            || self.is_buy_pending()
        {
            return false;
        }
        now - self.last_motion_ts > self.cfg.no_motion_stop_seconds
    }

    /// Flat, idle, not adopted: the watchdog may check for an orphan bag.
    pub fn orphan_check_due(&self) -> bool {
        self.current.is_none() && !self.swap_in_flight && !self.is_buy_pending() && !self.adopted_bag
    }

    /// Adopt wallet tokens with no tracked trade into a monitored position
    /// and launch its sale.
    pub fn adopt_orphan(&mut self, tokens_ui: f64, now: f64) {
        self.adopted_bag = true;
        let price = self.last_price;
        let mut t = LiveTrade::new(&self.cfg.mint, now.floor(), price, 0.0, "watchdog_adopted_orphan", Status::Open);
        t.size_tokens = tokens_ui;
        self.current = Some(t);
        self.engine.notify_opened(price);
        self.last_exit_signal_ts = now;
        self.journal("bag_adopted", json!({"tokens": tokens_ui}));
        self.launch(Command::Sell { reason: "watchdog_adopted_orphan".into() });
    }

    /// Re-align engine and trader position state after 20 s of steady
    /// disagreement (never while anything is in flight).
    pub fn resync_engine(&mut self, now: f64) {
        let open = self.current.as_ref().is_some_and(|t| t.status == Status::Open);
        let eng = self.engine.in_position();
        let busy = self.swap_in_flight
            || self.is_buy_pending()
            || self.pending_buy.is_some()
            || self.pending_exit.is_some()
            || self.mcap_stop
            || self.no_motion_stop;
        if open == eng || busy {
            self.engine_desync_since = None;
            return;
        }
        let Some(since) = self.engine_desync_since else {
            self.engine_desync_since = Some(now);
            return;
        };
        if now - since < 20.0 {
            return;
        }
        self.engine_desync_since = None;
        if open {
            let entry = self.current.as_ref().map_or(0.0, |t| t.entry_price);
            let anchor = if entry > 0.0 { entry } else { self.last_price };
            self.engine.notify_opened(anchor);
            self.buy_open_boundary = None;
            self.log(
                tracing::Level::WARN,
                format!("[ENGINE RESYNC] trader OPEN but engine flat — re-notified open (entry={anchor:.4e})"),
            );
            self.journal("engine_resync", json!({"kind": "open", "anchor": anchor}));
        } else {
            self.engine.notify_closed();
            self.exit_close_boundary = None;
            self.log(
                tracing::Level::WARN,
                "[ENGINE RESYNC] engine in position but trader flat — notified closed".into(),
            );
            self.journal("engine_resync", json!({"kind": "close"}));
        }
    }

    /// Mark `watchdog_retry` on the open trade.
    pub fn mark_watchdog_retry(&mut self) {
        self.begin_close("watchdog_retry");
    }
}
