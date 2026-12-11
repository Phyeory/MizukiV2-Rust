//! Sell: settle the authoritative balance, then retry quote → swap → sign
//! → confirm in groups until the sale is proven on-chain.  A position is
//! never abandoned while the wallet still holds its tokens.

use std::sync::Arc;
use std::time::Duration;

use serde_json::json;

use super::{PROCEEDS_SANITY_FRAC, jupiter, parse};
use crate::trade::LiveTrade;
use crate::trader::{Trader, now};

const QUOTE_RETRIES_PER_GROUP: u32 = 3;
const BUY_CONFIRM_TIMEOUT_S: f64 = 75.0;
const MAX_SLIPPAGE_BPS: u32 = 9000;

/// A sale proven after the fact (wallet empty).
pub(crate) struct Proven {
    pub sig: String,
    pub proceeds: f64,
    pub fee: f64,
    pub source: &'static str,
    pub estimated: bool,
}

impl Trader {
    pub(crate) async fn execute_sell(self: &Arc<Self>, reason: &str) -> Option<String> {
        {
            let mut b = self.book();
            if b.swap_in_flight {
                drop(b);
                self.journal.warn("[SELL] Swap already in flight — skipping");
                return None;
            }
            b.swap_in_flight = true;
        }
        let original = self.settings().slippage_bps;
        let r = self.sell_inner(reason).await;
        self.wallet().slippage_bps = original;
        self.book().swap_in_flight = false;
        self.fleet.release_sell();
        r
    }

    fn escalate_slippage(&self, group: u32) {
        if group < 2 {
            return;
        }
        let base = self.settings().slippage_bps;
        let new = ((f64::from(base) * 1.5f64.powi(group as i32 - 1)) as u32).min(MAX_SLIPPAGE_BPS);
        let mut w = self.wallet();
        if new != w.slippage_bps {
            self.journal.warn(&format!("[SELL SLIPPAGE ↑] {} → {new} bps", w.slippage_bps));
            w.slippage_bps = new;
        }
    }

    fn set_token(&self, raw: u64, verified: Option<bool>) {
        let mut w = self.wallet();
        w.token = raw;
        if let Some(v) = verified {
            w.token_verified = v;
        }
    }

    /// The balance to sell: a confirmed on-chain read when possible, the
    /// buy's exact delivery next, else the cached figure less 3 %.
    async fn sell_amount(&self) -> u64 {
        let (cached, verified) = {
            let w = self.wallet();
            (w.token, w.token_verified)
        };
        let fresh = if verified && cached > 0 { cached } else { self.token_balance("processed").await };
        let mut amount = cached;
        if fresh > 0 {
            amount = fresh;
            self.set_token(fresh, Some(true));
        }
        let mut exact = false;
        if !self.wallet().token_verified || self.fleet.trader_count() > 1 {
            let confirmed = self.token_balance("confirmed").await;
            if confirmed > 0 && (self.fleet.trader_count() <= 1 || amount == 0 || confirmed < amount) {
                amount = confirmed;
                self.set_token(confirmed, Some(true));
                exact = true;
            }
        }
        let buy_sig = self.book().current.as_ref().map(|t| t.tx_hash_buy.clone()).unwrap_or_default();
        if !buy_sig.is_empty() && !self.wallet().token_verified && !exact {
            let delivered = match self.tx(&buy_sig, 1).await {
                Some(r) => parse::token_delivered(&r, &self.mint, &self.wallet).and_then(|v| u64::try_from(v).ok()),
                None => None,
            };
            if let Some(d) = delivered.filter(|d| *d > 0 && (amount == 0 || *d < amount)) {
                self.journal.info(&format!("[SELL] Clamping cached balance to buy-TX ledger: {amount} → {d}"));
                amount = d;
                self.set_token(d, Some(true));
                exact = true;
            }
        }
        if amount > 0 && !self.wallet().token_verified && !exact {
            let cut = (amount as f64 * 0.97) as u64;
            if cut > 0 {
                self.journal.warn(&format!("[SELL] Provisional balance haircut (unverified): {amount} → {cut}"));
                self.event("sell_provisional_haircut", json!({"from": amount, "to": cut}));
                amount = cut;
                self.set_token(cut, None);
            }
        }
        amount
    }

    async fn sell_inner(self: &Arc<Self>, reason: &str) -> Option<String> {
        let start = now();
        self.book().last_exit_signal_ts = now();
        if self.book().is_buy_pending() {
            self.journal.info("[SELL] Buy still pending — waiting for it to settle before selling");
            let deadline = now() + BUY_CONFIRM_TIMEOUT_S + 5.0;
            while self.book().is_buy_pending() && now() < deadline {
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            if self.book().current.is_none() {
                self.journal.info("[SELL] Buy failed while waiting — no position to sell");
                return None;
            }
            if self.book().is_buy_pending() {
                self.event("sell_deferred", json!({"reason": reason}));
                self.status(
                    "sell_pending",
                    "Buy still confirming on-chain — sell fires once it lands",
                    reason,
                    0.0,
                    0.0,
                    None,
                );
                return None;
            }
        }
        if !self.fleet.acquire_sell(Duration::from_secs(30)).await {
            self.journal.warn("[SELL] Fleet sell slot busy >30s — proceeding with a fresh confirmed balance read");
            self.event("sell_mutex_timeout", json!({}));
        }
        let post_buy = self.wallet().post_buy_sol;
        let pre = if post_buy > 0.0 {
            post_buy
        } else {
            tokio::time::timeout(Duration::from_millis(1500), self.sol_balance(Duration::from_millis(1200)))
                .await
                .ok()
                .flatten()
                .unwrap_or(0.0)
        };
        {
            let mut w = self.wallet();
            w.pre_sell_sol = pre;
            w.last_sell_sig.clear();
        }
        self.event("sell_attempt", json!({"reason": reason}));

        let mut amount = self.sell_amount().await;
        if amount == 0 {
            self.journal.warn("[SELL] No token balance readable yet — arming watchdog to retry until tokens appear");
            self.book().last_exit_signal_ts = now();
            self.event("sell_pending", json!({"reason": reason}));
            self.status("sell_pending", "Waiting for token balance to appear", reason, 0.0, 0.0, None);
            return None;
        }
        let cap = self.fleet.sell_cap(amount);
        if cap < amount {
            self.journal.info(&format!("[SELL] Fleet clamp: wallet {amount} units, this trader's share {cap}"));
            amount = cap;
            self.set_token(cap, None);
        }
        if amount == 0 {
            self.event("sell_skipped_no_fleet_share", json!({}));
            return None;
        }
        let probe_floor = (amount as f64 * 0.95) as u64;
        let mut fail_streak = 0;
        let mut group = 0u32;
        loop {
            group += 1;
            let fee = self.settings().priority_fee;
            self.event(
                "sell_attempt_group",
                json!({"group": group, "fee": fee, "slippage_bps": self.wallet().slippage_bps}),
            );
            for inner in 1..=QUOTE_RETRIES_PER_GROUP {
                let label = format!("G{group}/Q{inner}");
                if group > 1 || inner > 1 {
                    let live = self.token_balance("confirmed").await;
                    if live > 0 && live < amount {
                        amount = live;
                        self.set_token(live, None);
                    }
                }
                let slip = self.wallet().slippage_bps;
                let quote = jupiter::quote(&self.http, &self.mint, jupiter::WSOL_MINT, amount, slip).await;
                let swap = match &quote {
                    Some(q) => jupiter::swap_tx(&self.http, q, &self.wallet, fee).await,
                    None => None,
                };
                let (Some(quote), Some(swap)) = (quote, swap) else {
                    fail_streak += 1;
                    let backoff = (0.25 * 2f64.powi(fail_streak - 1)).min(3.0);
                    self.journal
                        .error(&format!("[SELL FAILED {label}] quote/swap build failed — retrying in {backoff:.2}s"));
                    tokio::time::sleep(Duration::from_secs_f64(backoff)).await;
                    continue;
                };
                fail_streak = 0;
                let sent = self.sign_and_send(&swap, true, group > 1 || inner > 1).await.unwrap_or_default();
                if let Some(s) = sent.sig.as_ref().or(sent.broadcast_sig.as_ref()) {
                    self.wallet().last_sell_sig = s.clone();
                }
                let Some(sig) = sent.sig else {
                    let err = sent.error.unwrap_or_else(|| "broadcast_rejected".into());
                    if parse::custom_error_code(&err).is_some_and(|c| parse::NONSIMULATION_ABORT_CODES.contains(&c)) {
                        let live = self.token_balance("processed").await;
                        if live > 0 && live < amount {
                            self.journal.warn(&format!("[SELL AMOUNT CLAMP] {label} error={err}: {amount} → {live}"));
                            amount = live;
                            self.set_token(live, None);
                        } else if live == 0 && amount > probe_floor {
                            let trimmed = (amount as f64 * 0.98) as u64;
                            self.journal
                                .warn(&format!("[SELL AMOUNT PROBE] {label} error={err}: {amount} → {trimmed}"));
                            amount = trimmed;
                            self.set_token(trimmed, None);
                        }
                    }
                    self.journal.warn(&format!(
                        "[SELL FAILED {label}] TX not confirmed (err={err}) — retrying with fresh quote"
                    ));
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                };
                return Some(self.book_sell(&sig, &quote, amount, reason, group, start).await);
            }
            // Group exhausted: is the wallet empty (a sale landed after all)?
            let mut bal = 0;
            for chk in 0..3 {
                bal = self.token_balance("confirmed").await;
                if bal > 0 {
                    break;
                }
                if chk < 2 {
                    tokio::time::sleep(Duration::from_millis(350)).await;
                }
            }
            if bal == 0 {
                if let Some(p) = self.prove_sold(start).await {
                    self.finalize_sale(&p, reason, "verified_empty_wallet");
                    return Some("verified_empty".into());
                }
                let stall = (0.05 * 2f64.powi((group as i32 - 1).min(7))).min(5.0);
                self.journal.warn(&format!(
                    "[SELL RETRY] G{group}: no sell proven on-chain and reads are blind — retrying in {stall:.2}s"
                ));
                self.event("sell_retry_blind_reads", json!({"group": group}));
                self.book().last_exit_signal_ts = now();
                self.escalate_slippage(group);
                tokio::time::sleep(Duration::from_secs_f64(stall)).await;
                continue;
            }
            amount = bal;
            self.escalate_slippage(group);
            self.journal.info(&format!("[SELL] Group {group} exhausted; retrying (still holding {bal} raw tokens)"));
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// A confirmed sell signature: measure proceeds and close the trade.
    async fn book_sell(
        self: &Arc<Self>,
        sig: &str,
        quote: &serde_json::Value,
        amount: u64,
        reason: &str,
        group: u32,
        start: f64,
    ) -> String {
        let est = self.estimate_value();
        let quote_out = jupiter::out_amount(quote) as f64 / 1e9;
        let floor = PROCEEDS_SANITY_FRAC * quote_out.max(est);
        let (mut received, mut source, mut fee) = (quote_out.max(0.0), "quote_estimate", 0.0);
        if let Some((r, f)) = self.tx_sol_proceeds(sig).await {
            (received, fee, source) = (r, f, "tx_delta");
            self.book().stats.total_fees_sol += f;
        } else if let Some(m) = self.measure_sell_proceeds(floor).await {
            (received, source) = (m, "wallet_delta");
        }
        if received <= 0.0 && est > 0.0 {
            (received, source) = (est, "price_estimate");
        }
        self.set_token(0, None);
        let tokens_ui = if amount > 0 { self.ui(amount) } else { 0.0 };
        let closed = {
            let mut b = self.book();
            b.last_exit_signal_ts = 0.0;
            let tokens = if tokens_ui > 0.0 { tokens_ui } else { b.current.as_ref().map_or(0.0, |t| t.size_tokens) };
            let px = if received > 0.0 && tokens > 0.0 { received / tokens } else { b.last_price };
            let c = b.confirm_sell(sig, received, px, now());
            let effects = b.drain();
            drop(b);
            self.handle(effects);
            c
        };
        self.after_close();
        if let Some(c) = closed.clone() {
            let (t, s) = (Arc::clone(self), sig.to_string());
            self.spawn(async move { t.verify_sell_settled(&s, c).await });
        }
        self.status("sell_confirmed", sig, reason, 0.0, received, closed.as_ref());
        self.journal.info(&format!(
            "[SELL OK] sig={sig} received={received:.6} SOL ({source}) group={group} elapsed={:.1}s",
            now() - start
        ));
        self.event(
            "sell_confirmed",
            json!({
                "sig": sig, "sol_received": received, "proceeds_source": source, "sell_fee_sol": fee,
                "estimated": !matches!(source, "tx_delta" | "wallet_delta"),
                "pnl_sol": closed.as_ref().map(|c| c.pnl_sol), "pnl_pct": closed.as_ref().map(|c| c.pnl_pct),
                "trade": closed,
            }),
        );
        sig.to_string()
    }

    /// After any close: let a queued re-entry launch once the swap clears.
    fn after_close(self: &Arc<Self>) {
        self.fleet.release_claim();
        let t = Arc::clone(self);
        self.spawn(async move {
            for _ in 0..20 {
                if !t.book().swap_in_flight {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            t.with_book(|b| b.drain_pending(now()));
        });
    }

    /// The wallet is empty: prove which sale emptied it and for how much.
    pub(crate) async fn prove_sold(&self, since: f64) -> Option<Proven> {
        let last = self.wallet().last_sell_sig.clone();
        let (mut confirmed, mut proceeds, mut fee, mut source, mut sig) =
            (false, None, 0.0, "price_estimate", last.clone());
        if !last.is_empty() && self.signature_landed(&last).await {
            confirmed = true;
            if let Some((p, f)) = self.tx_sol_proceeds(&last).await {
                (proceeds, fee, source) = (Some(p), f, "tx_delta");
            }
        }
        let est = self.estimate_value();
        if proceeds.is_none()
            && let Some((s, p, f)) = self.resolve_landed_sell(since, PROCEEDS_SANITY_FRAC * est).await
        {
            (sig, proceeds, fee, source, confirmed) = (s, Some(p), f, "tx_delta_resolved", true);
        }
        if proceeds.is_none()
            && let Some(m) = self.measure_sell_proceeds(PROCEEDS_SANITY_FRAC * est).await
        {
            (proceeds, source) = (Some(m), "wallet_delta");
        }
        if !confirmed && proceeds.is_none_or(|p| p <= 0.0) {
            return None;
        }
        self.book().stats.total_fees_sol += fee;
        let estimated = !matches!(source, "tx_delta" | "tx_delta_resolved" | "wallet_delta");
        let proceeds = match proceeds {
            Some(p) => p,
            None => {
                source = "price_estimate";
                est
            }
        };
        Some(Proven { sig, proceeds, fee, source, estimated })
    }

    /// Close the trade on a proven sale.
    pub(crate) fn finalize_sale(self: &Arc<Self>, p: &Proven, reason: &str, via: &str) {
        self.journal.info(&format!(
            "[SELL VERIFIED] wallet empty and sale proven (sol_received={:.6} via={}{})",
            p.proceeds,
            p.source,
            if p.estimated { " estimated" } else { "" }
        ));
        self.set_token(0, None);
        let closed = self.with_book(|b| {
            b.last_exit_signal_ts = 0.0;
            let tokens = b.current.as_ref().map_or(0.0, |t| t.size_tokens);
            let px = if p.proceeds > 0.0 && tokens > 0.0 { p.proceeds / tokens } else { b.last_price };
            b.confirm_sell(&p.sig, p.proceeds, px, now())
        });
        self.after_close();
        self.event(
            "sell_confirmed",
            json!({
                "sig": p.sig, "via": via, "sol_received": p.proceeds, "estimated": p.estimated,
                "proceeds_source": p.source, "sell_fee_sol": p.fee,
                "pnl_sol": closed.as_ref().map(|c| c.pnl_sol), "pnl_pct": closed.as_ref().map(|c| c.pnl_pct),
                "trade": closed,
            }),
        );
        self.status("sell_confirmed", &p.sig, reason, 0.0, p.proceeds, closed.as_ref());
    }

    /// Two stable non-zero confirmed reads after a "confirmed" sell mean a
    /// partial fill: reopen the trade so the watchdog sells the rest.
    async fn verify_sell_settled(self: &Arc<Self>, sig: &str, closed: LiveTrade) {
        tokio::time::sleep(Duration::from_millis(800)).await;
        if self.token_balance("confirmed").await == 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        let left = self.token_balance("confirmed").await;
        if left == 0 {
            return;
        }
        self.journal.warn(&format!(
            "[SELL PARTIAL] {left} tokens still on-chain after confirmed sell sig={sig} — re-arming watchdog"
        ));
        self.event("sell_partial", json!({"sig": sig, "remaining_raw": left, "trade": closed}));
        self.set_token(left, Some(true));
        let ui = self.ui(left);
        self.with_book(|b| b.reopen_partial(&closed, ui, now()));
    }
}
