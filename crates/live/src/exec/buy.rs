//! Buy: balance check → Jupiter quote → swap tx → sign → broadcast, then a
//! background settle that confirms the position or goes flat.

use std::sync::Arc;
use std::time::Duration;

use serde_json::json;

use super::{CONFIRM_REBROADCAST_S, CONFIRM_TIMEOUT_S, jupiter, parse};
use crate::trade::quote_price_sol;
use crate::trader::{Trader, now};

const BUY_CONFIRM_TIMEOUT_S: f64 = 75.0;
const BUY_SETTLE_GRACE: Duration = Duration::from_secs(8);
const BUY_BALANCE_PROBE_EVERY_S: f64 = 1.5;
const BUY_SETTLE_POLL: Duration = Duration::from_millis(400);
/// First buy of a session also pays the token account's rent.
const ATA_RENT_SOL: f64 = 0.0034;

impl Trader {
    /// Launch a buy.  Returns the broadcast signature; the position is
    /// confirmed (or failed flat) by the background settle.
    pub(crate) async fn execute_buy(self: &Arc<Self>, reason: &str) -> Option<String> {
        {
            let mut b = self.book();
            if b.swap_in_flight {
                drop(b);
                self.journal.warn("[BUY] Swap already in flight — skipping");
                return None;
            }
            b.swap_in_flight = true;
        }
        let r = self.buy_inner(reason).await;
        self.book().swap_in_flight = false;
        r
    }

    async fn buy_inner(self: &Arc<Self>, reason: &str) -> Option<String> {
        let start = now();
        let s = self.settings();
        let lamports = (s.buy_size_sol * 1e9) as u64;
        let (cached, cached_ts) = {
            let w = self.wallet();
            (w.sol, w.sol_ts)
        };
        let fresh_enough = cached_ts > 0.0 && cached > 0.0 && now() - cached_ts <= 30.0;
        let mut bal = fresh_enough.then_some(cached);
        if bal.is_none() {
            let mut fresh = self.sol_balance(Duration::from_millis(1500)).await;
            if fresh.is_none() {
                fresh = self.sol_balance(Duration::from_millis(2500)).await;
            }
            bal = match fresh {
                Some(f) => {
                    let mut w = self.wallet();
                    w.sol = f;
                    w.sol_ts = now();
                    Some(f)
                }
                None => (cached > 0.0 && cached_ts > 0.0).then_some(cached),
            };
        }
        self.wallet().pre_buy_sol = bal.unwrap_or(0.0);
        self.journal.info(&format!(
            "[BUY] Starting buy: mint={} size={} SOL balance={:.4} SOL reason={reason}",
            self.mint,
            s.buy_size_sol,
            bal.unwrap_or(0.0)
        ));
        self.event("buy_attempt", json!({"reason": reason, "size_sol": s.buy_size_sol, "balance": bal}));
        let Some(bal) = bal else {
            self.event("balance_check_failed", json!({"reason": reason}));
            self.fail_buy_flat("RPC balance check failed", reason).await;
            return None;
        };

        let first = self.book().session_first_buy;
        let priority_sol = (s.priority_fee as f64 * 200_000.0 / 1e6) / 1e9;
        let gas_floor = (0.000005 + priority_sol).max(0.00025);
        let required = s.buy_size_sol + gas_floor + if first { ATA_RENT_SOL } else { 0.0 };
        let reserved = self.fleet.wallet_reserved();
        if bal < required + reserved {
            self.journal.warn(&format!(
                "[BUY] Insufficient SOL: {bal:.4} available, {required:.4} required + {reserved:.4} reserved by other sessions"
            ));
            self.event("insufficient_sol", json!({"balance": bal, "required": required, "reserved": reserved}));
            self.fail_buy_flat(&format!("Insufficient SOL ({bal:.4} available, {required:.4} required)"), reason).await;
            return None;
        }
        self.fleet.add_reserve(required);
        self.wallet().sol_reserved = required;

        let Some(quote) =
            jupiter::quote(&self.http, jupiter::WSOL_MINT, &self.mint, lamports, s.buy_slippage_bps).await
        else {
            self.event("buy_rejected", json!({"stage": "quote"}));
            self.fail_buy_flat("Jupiter quote failed", reason).await;
            return None;
        };
        let out = jupiter::out_amount(&quote);
        self.note_quote_premium(lamports, out);
        let Some(swap) = jupiter::swap_tx(&self.http, &quote, &self.wallet, s.priority_fee).await else {
            self.event("swap_tx_build_failed", json!({"action": "buy"}));
            self.fail_buy_flat("Swap TX build failed", reason).await;
            return None;
        };
        let Some(sent) = self.sign_and_send(&swap, false, false).await else {
            self.event("broadcast_rejected_all_rpcs", json!({"action": "buy"}));
            self.fail_buy_flat("Broadcast rejected by all RPCs", reason).await;
            return None;
        };
        let sig = sent.sig.clone().unwrap_or_default();
        let tokens = self.ui(out);
        self.book().buy_broadcast(&sig, tokens);
        {
            let mut w = self.wallet();
            w.token = out;
            w.token_verified = false;
            w.signed_buy = Some(sent.signed_b64.clone());
        }
        let t = Arc::clone(self);
        let (sig2, lvh) = (sig.clone(), sent.last_valid_height);
        self.spawn(async move { t.settle_buy(&sig2, out, lvh).await });
        self.status("buy_pending", &sig, reason, tokens, 0.0, None);
        self.journal.info(&format!(
            "[BUY BROADCAST] sig={sig} tokens={tokens:.4} elapsed={:.2}s (pending on-chain confirmation)",
            now() - start
        ));
        self.event("buy_broadcast", json!({"sig": sig, "tokens": tokens, "elapsed_s": now() - start}));
        Some(sig)
    }

    /// Quote price vs the modeled entry (attribution only).
    fn note_quote_premium(&self, lamports: u64, out: u64) {
        let (decimals, verified) = {
            let w = self.wallet();
            (w.decimals, w.decimals_verified)
        };
        let Some(px) = quote_price_sol(lamports, out, decimals).filter(|_| verified) else { return };
        let premium = {
            let mut b = self.book();
            let Some(t) = b.current.as_mut().filter(|t| t.entry_price > 0.0) else { return };
            let p = domain::numeric::py_round((px / t.entry_price - 1.0) * 100.0, 2);
            t.entry_quote_price_sol = Some(px);
            t.entry_premium_pct = Some(p);
            p
        };
        self.event(
            "entry_quote_premium",
            json!({"quote_price_sol": px, "premium_pct": premium, "quote_out_amount": out}),
        );
    }

    fn release_sol_reserve(&self) {
        let amt = std::mem::take(&mut self.wallet().sol_reserved);
        self.fleet.release_reserve(amt);
    }

    /// The buy failed: adopt tokens if they landed anyway, else go flat
    /// and block re-entry.
    pub(crate) async fn fail_buy_flat(self: &Arc<Self>, detail: &str, reason: &str) {
        self.release_sol_reserve();
        if self.book().current.is_some() {
            let on_chain = self.token_balance("confirmed").await;
            if on_chain > 0 {
                self.journal
                    .warn(&format!("[BUY] Reported failure but wallet holds {on_chain} tokens — adopting position"));
                {
                    let mut w = self.wallet();
                    w.token = on_chain;
                    w.token_verified = true;
                }
                let ui = self.ui(on_chain);
                self.book().adopt_failed_buy(ui);
                self.fleet.register_claim(on_chain);
                self.event("buy_confirmed", json!({"via": "failed_buy_adopted", "tokens": ui}));
                let sig = self.book().current.as_ref().map(|t| t.tx_hash_buy.clone()).unwrap_or_default();
                self.status("buy_confirmed", &sig, reason, ui, 0.0, None);
                return;
            }
        }
        {
            let mut w = self.wallet();
            w.token = 0;
            w.token_verified = false;
        }
        self.fleet.release_claim();
        self.with_book(|b| b.fail_buy_flat(detail, now()));
        self.status("buy_failed", detail, reason, 0.0, 0.0, None);
        self.journal.warn(&format!("[BUY FAILED] {detail} — flat, re-entry blocked"));
    }

    async fn confirm_open(self: &Arc<Self>, sig: &str, balance: u64, via: &str, start: f64) {
        {
            let mut w = self.wallet();
            w.token = balance;
        }
        self.fleet.register_claim(balance);
        let ui = self.ui(balance);
        self.book().confirm_open(sig, ui);
        self.refresh_after_buy().await;
        self.release_sol_reserve();
        let t = Arc::clone(self);
        let s = sig.to_string();
        self.spawn(async move { t.journal_buy_rent(&s).await });
        self.status("buy_confirmed", sig, "signal", ui, 0.0, None);
        self.event(
            "buy_confirmed",
            json!({"sig": sig, "via": via, "tokens": ui, "elapsed_s": now() - start, "solscan": format!("https://solscan.io/tx/{sig}")}),
        );
    }

    /// Post-buy SOL balance → the buy's actual cost.
    async fn refresh_after_buy(&self) {
        let Some(mut bal) = self.sol_balance(Duration::from_millis(1200)).await.filter(|b| *b > 0.0) else { return };
        let cached = self.wallet().sol;
        if bal >= cached && cached > 0.0 {
            tokio::time::sleep(Duration::from_millis(400)).await;
            if let Some(b2) = self.sol_balance(Duration::from_millis(1200)).await.filter(|b| *b > 0.0) {
                bal = b2;
            }
        }
        let pre = {
            let mut w = self.wallet();
            w.post_buy_sol = bal;
            w.pre_buy_sol
        };
        let mut b = self.book();
        b.stats.wallet_balance = bal;
        let spent = (pre - bal).max(0.0);
        if pre > 0.0
            && spent > 0.0
            && let Some(t) = b.current.as_mut().filter(|t| !t.tx_hash_buy.is_empty())
        {
            t.cost_sol = spent;
        }
    }

    /// Watch a broadcast buy until it lands, expires or times out.
    async fn settle_buy(self: &Arc<Self>, sig: &str, expected: u64, last_valid_height: Option<u64>) {
        let start = now();
        let deadline = start + BUY_CONFIRM_TIMEOUT_S;
        let (mut last_probe, mut last_height, mut last_bcast) = (0.0, 0.0, now());
        let signed = self.wallet().signed_buy.clone();
        let ours = |t: &Trader| t.book().current.as_ref().is_some_and(|c| c.tx_hash_buy == sig);
        while now() < deadline {
            if let Some(s) = signed
                .as_ref()
                .filter(|_| now() - last_bcast >= CONFIRM_REBROADCAST_S && now() - start < CONFIRM_TIMEOUT_S)
            {
                last_bcast = now();
                let (t, s) = (Arc::clone(self), s.clone());
                tokio::spawn(async move {
                    let _ = t.rpcs.broadcast(&s).await;
                });
            }
            if let Some(st) = self.rpcs.signature_status(sig).await {
                if !st["err"].is_null() {
                    self.journal.error(&format!("[BUY BG] sig={sig} failed on-chain: {}", st["err"]));
                    self.event(
                        "buy_onchain_error",
                        json!({"sig": sig, "error": st["err"].to_string(), "elapsed_s": now() - start}),
                    );
                    break;
                }
                if matches!(st["confirmationStatus"].as_str(), Some("confirmed" | "finalized")) {
                    let bal = Some(self.wallet().token).filter(|b| *b > 0).unwrap_or(expected);
                    self.confirm_open(sig, bal, "signature_status", start).await;
                    self.verify_buy_settled(sig, expected).await;
                    return;
                }
            }
            if now() - last_probe >= BUY_BALANCE_PROBE_EVERY_S {
                last_probe = now();
                let on_chain = self.token_balance("processed").await;
                if on_chain > 0 {
                    self.confirm_open(sig, on_chain, "balance_probe", start).await;
                    return;
                }
            }
            if let Some(lvh) = last_valid_height.filter(|_| now() - last_height >= 2.0) {
                last_height = now();
                if self.rpcs.block_height().await.is_some_and(|h| h > lvh) {
                    self.journal.warn(&format!("[BUY BG] sig={sig} blockhash expired — final settle grace"));
                    tokio::time::sleep(BUY_SETTLE_GRACE).await;
                    let fin = self.token_balance("processed").await;
                    if fin > 0 {
                        self.confirm_open(sig, fin, "post_expiry_balance", start).await;
                        return;
                    }
                    self.event("blockhash_expired_wallet_empty", json!({"sig": sig, "elapsed_s": now() - start}));
                    if ours(self) {
                        self.fail_buy_flat("Buy TX expired without landing (blockhash dead)", "signal").await;
                    }
                    return;
                }
            }
            tokio::time::sleep(BUY_SETTLE_POLL).await;
        }
        let fin = self.token_balance("processed").await;
        if fin > 0 {
            self.confirm_open(sig, fin, "deadline_balance", start).await;
            return;
        }
        self.event("confirm_deadline_wallet_empty", json!({"sig": sig, "elapsed_s": now() - start}));
        if ours(self) {
            self.fail_buy_flat("Buy TX failed on-chain (never landed, wallet empty)", "signal").await;
        }
    }

    /// After a signature-status confirm: adopt the real on-chain amount.
    async fn verify_buy_settled(self: &Arc<Self>, sig: &str, expected: u64) {
        let mut settled = 0;
        for attempt in 0..6 {
            tokio::time::sleep(Duration::from_millis(if attempt == 0 { 250 } else { 300 })).await;
            settled = self.token_balance("processed").await;
            if settled > 0 {
                break;
            }
        }
        if settled == 0 {
            for _ in 0..3 {
                settled = match self.tx(sig, 1).await {
                    Some(r) => parse::token_delivered(&r, &self.mint, &self.wallet)
                        .and_then(|v| u64::try_from(v).ok())
                        .unwrap_or(0),
                    None => 0,
                };
                if settled > 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(800)).await;
            }
        }
        if settled == 0 {
            self.journal
                .warn(&format!("[BUY VERIFY] no on-chain read — keeping provisional {expected}; sell will re-read"));
            return;
        }
        if settled != expected {
            self.journal.info(&format!(
                "[BUY VERIFY] On-chain amount {settled} differs from quote {expected} — adopting on-chain"
            ));
        }
        {
            let mut w = self.wallet();
            w.token = settled;
            w.token_verified = true;
        }
        self.fleet.register_claim(settled);
        let ui = self.ui(settled);
        if let Some(t) = self.book().current.as_mut().filter(|t| t.tx_hash_buy == sig) {
            t.size_tokens = ui;
        }
    }

    /// Book the token-account rent and network fee a buy paid.
    async fn journal_buy_rent(&self, sig: &str) {
        let input = self.book().current.as_ref().filter(|t| t.tx_hash_buy == sig).map_or(0.0, |t| t.size_sol);
        let Some(r) = self.tx(sig, 1).await else { return };
        let (gross, net, fee) = parse::rent_net_fee(&r, &self.wallet, input);
        let mut b = self.book();
        b.stats.total_fees_sol += fee;
        if net > 0.0 || gross > 0.0 {
            if let Some(t) = b.current.as_mut().filter(|t| t.tx_hash_buy == sig) {
                t.rent_sol = gross;
                t.rent_sol_net = net;
            }
            b.stats.total_rent_sol += net;
            drop(b);
            self.event("buy_rent", json!({"sig": sig, "rent_sol": gross, "rent_sol_net": net, "fee_sol": fee}));
        } else if fee > 0.0 {
            drop(b);
            self.event("buy_rent", json!({"sig": sig, "rent_sol": 0.0, "fee_sol": fee}));
        }
    }
}
