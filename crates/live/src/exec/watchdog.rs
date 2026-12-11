//! Background loops: the position watchdog, the balance and blockhash
//! caches, and emergency stops.

use std::sync::Arc;
use std::time::Duration;

use serde_json::json;

use super::{BALANCE_CACHE_TTL, BLOCKHASH_REFRESH, jupiter};
use crate::book::Stop;
use crate::trader::{Trader, now};

const WATCHDOG_INTERVAL: Duration = Duration::from_secs(6);
/// Seconds after an exit signal before the watchdog intervenes.
const WATCHDOG_TIMEOUT_S: f64 = 45.0;
const STOP_SELL_TIMEOUT: Duration = Duration::from_secs(300);

impl Trader {
    /// Start the watchdog and the hot-path caches (once per session).
    pub fn start_watchdog(self: &Arc<Self>) {
        let t = Arc::clone(self);
        self.spawn(async move { t.watchdog().await });
        let t = Arc::clone(self);
        self.spawn(async move { t.balance_cache().await });
        let t = Arc::clone(self);
        self.spawn(async move { t.blockhash_cache().await });
        let t = Arc::clone(self);
        self.spawn(async move {
            let amount = ((t.settings().buy_size_sol * 1e9) as u64).to_string();
            let q = [("inputMint", jupiter::WSOL_MINT), ("outputMint", t.mint.as_str()), ("amount", amount.as_str())];
            let _ = t.http.get(jupiter::QUOTE_URL).query(&q).timeout(Duration::from_millis(2500)).send().await;
        });
    }

    async fn balance_cache(self: Arc<Self>) {
        while self.is_alive() {
            let (sol, tok) =
                tokio::join!(self.sol_balance(Duration::from_millis(1200)), self.token_balance("processed"));
            if let Some(sol) = sol {
                {
                    let mut w = self.wallet();
                    w.sol = sol;
                    w.sol_ts = now();
                }
                let mut b = self.book();
                b.stats.wallet_balance = sol;
                if b.stats.starting_balance <= 0.0 {
                    b.stats.starting_balance = sol;
                    b.stats.current_balance = sol;
                }
            }
            if tok > 0 {
                self.wallet().token = tok;
            }
            tokio::time::sleep(BALANCE_CACHE_TTL).await;
        }
    }

    async fn blockhash_cache(self: Arc<Self>) {
        while self.is_alive() {
            let _ = self.refresh_blockhash().await;
            tokio::time::sleep(BLOCKHASH_REFRESH).await;
        }
    }

    async fn watchdog(self: Arc<Self>) {
        self.journal.info(&format!("[WATCHDOG] Armed — interval={WATCHDOG_INTERVAL:?} timeout={WATCHDOG_TIMEOUT_S}s"));
        while self.is_alive() {
            tokio::time::sleep(WATCHDOG_INTERVAL).await;
            self.watchdog_tick().await;
        }
    }

    async fn watchdog_tick(self: &Arc<Self>) {
        if self.book().no_motion_due(now()) {
            let secs = {
                let mut b = self.book();
                b.no_motion_stop = true;
                b.cfg.no_motion_stop_seconds
            };
            self.journal.warn(&format!("[NO-MOTION STOP] No price motion for >{secs:.0}s and session idle — stopping"));
            self.status(
                "no_motion_stop",
                &format!("No price motion for {secs:.0}s — idle session stopped"),
                "",
                0.0,
                0.0,
                None,
            );
            return;
        }
        if self.book().orphan_check_due() {
            let orphan = self.token_balance("confirmed").await;
            if orphan > 0 && self.book().orphan_check_due() {
                self.journal.warn(&format!(
                    "[WATCHDOG] Wallet holds {orphan} tokens with no tracked trade — adopting and selling"
                ));
                self.wallet().token = orphan;
                let ui = self.ui(orphan);
                self.with_book(|b| b.adopt_orphan(ui, now()));
                return;
            }
        }
        self.with_book(|b| b.resync_engine(now()));

        let since = {
            let b = self.book();
            if b.current.is_none() || b.swap_in_flight || b.is_buy_pending() || b.last_exit_signal_ts <= 0.0 {
                return;
            }
            b.last_exit_signal_ts
        };
        let elapsed = now() - since;
        if elapsed < WATCHDOG_TIMEOUT_S {
            return;
        }
        let on_chain = self.token_balance("confirmed").await;
        if on_chain > 0 {
            self.journal.warn(&format!(
                "[WATCHDOG] {elapsed:.0}s since sell signal, {on_chain} tokens still on-chain — forcing sell retry"
            ));
            self.retry_sell();
            return;
        }
        match self.prove_sold(since.max(now() - 600.0)).await {
            Some(p) => {
                self.book().begin_close("watchdog_finalise");
                self.finalize_sale(&p, "watchdog_finalise", "watchdog_finalise");
            }
            None => {
                self.journal.warn(&format!(
                    "[WATCHDOG] {elapsed:.0}s since sell signal, no sale provable on-chain (reads blind) — forcing sell retry"
                ));
                self.retry_sell();
            }
        }
    }

    fn retry_sell(self: &Arc<Self>) {
        self.book().mark_watchdog_retry();
        let t = Arc::clone(self);
        self.spawn(async move {
            t.execute_sell("watchdog_retry").await;
        });
    }

    /// Emergency stop: wait out an in-flight swap, sell any open position
    /// (300 s cap; the watchdog keeps trying), then report the stop.
    pub(crate) async fn emergency_stop(self: &Arc<Self>, stop: &Stop) {
        self.journal.warn(&format!("[STOP] {}", stop.detail));
        if self.book().current.is_some() {
            let start = now();
            while self.book().swap_in_flight {
                if now() - start > STOP_SELL_TIMEOUT.as_secs_f64() {
                    self.journal.error("[STOP] In-flight swap did not clear — terminating; watchdog continues");
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            let can_sell = {
                let b = self.book();
                b.current.is_some() && !b.swap_in_flight
            };
            if can_sell {
                self.book().begin_close(stop.exit_reason);
                match tokio::time::timeout(STOP_SELL_TIMEOUT, self.execute_sell(stop.exit_reason)).await {
                    Ok(Some(sig)) => self.journal.info(&format!("[STOP] Emergency sell settled (sig={sig})")),
                    Ok(None) => {
                        self.journal.error("[STOP] Emergency sell returned without a signature — terminating anyway")
                    }
                    Err(_) => {
                        self.journal.error("[STOP] Emergency sell exceeded 300s — terminating; watchdog continues")
                    }
                }
            }
        }
        self.event(stop.event, json!({"detail": stop.detail}));
        self.status(stop.event, &stop.detail, "", 0.0, 0.0, None);
    }
}
