//! The async executor.  Everything here talks to Jupiter or Solana RPCs and
//! is never exercised by tests; the pure pieces live in [`parse`] and the
//! book.

mod buy;
pub mod jupiter;
pub mod parse;
pub mod rpc;
mod sell;
mod watchdog;

use std::sync::Arc;
use std::time::Duration;

use chain::Pubkey;
use serde_json::Value;

use crate::trader::{Trader, now};

pub const CONFIRM_TIMEOUT_S: f64 = 12.0;
pub const CONFIRM_POLL: Duration = Duration::from_millis(250);
pub const CONFIRM_REBROADCAST_S: f64 = 1.5;
pub const BLOCKHASH_REFRESH: Duration = Duration::from_secs(2);
pub const BLOCKHASH_MAX_AGE_S: f64 = 25.0;
pub const BALANCE_CACHE_TTL: Duration = Duration::from_secs(8);
/// A measured sell proceeds below this fraction of the expected value is
/// treated as a stale read.
pub const PROCEEDS_SANITY_FRAC: f64 = 0.10;

/// Result of signing and broadcasting a swap.
#[derive(Debug, Default)]
pub(crate) struct Sent {
    /// Confirmed (or, without waiting, broadcast) signature.
    pub sig: Option<String>,
    /// Broadcast but not confirmed.
    pub broadcast_sig: Option<String>,
    pub last_valid_height: Option<u64>,
    pub signed_b64: String,
    pub error: Option<String>,
}

impl Trader {
    pub(crate) async fn sol_balance(&self, timeout: Duration) -> Option<f64> {
        self.rpcs.sol_balance(&self.wallet, timeout).await
    }

    /// Raw token balance (0 when unreadable), updating the known decimals.
    pub(crate) async fn token_balance(&self, commitment: &str) -> u64 {
        let read = match self.rpcs.token_balance(&self.wallet, &self.mint, commitment).await {
            Some((a, d)) if a > 0 => Some((a, d)),
            other => {
                let atas = self.atas();
                match self.rpcs.ata_balance(&atas, commitment).await {
                    Some(r) => Some(r),
                    None => other,
                }
            }
        };
        match read {
            Some((amount, decimals)) => {
                if amount > 0 {
                    let mut w = self.wallet();
                    w.decimals = decimals;
                    w.decimals_verified = true;
                }
                amount
            }
            None => 0,
        }
    }

    fn atas(&self) -> Vec<String> {
        let (Ok(owner), Ok(mint)) = (self.wallet.parse::<Pubkey>(), self.mint.parse::<Pubkey>()) else {
            return Vec::new();
        };
        [chain::pubkey::TOKEN_PROGRAM, chain::pubkey::TOKEN_2022_PROGRAM]
            .iter()
            .filter_map(|p| chain::pubkey::associated_token_account_for(&owner, &mint, p))
            .map(|k| k.to_string())
            .collect()
    }

    pub(crate) fn ui(&self, raw: u64) -> f64 {
        raw as f64 / 10f64.powi(i32::from(self.wallet().decimals))
    }

    fn fresh_blockhash(&self) -> Option<(String, Option<u64>)> {
        let w = self.wallet();
        let (bh, lvh, ts) = w.blockhash.as_ref()?;
        (now() - ts <= BLOCKHASH_MAX_AGE_S).then(|| (bh.clone(), *lvh))
    }

    pub(crate) async fn refresh_blockhash(&self) -> Option<(String, Option<u64>)> {
        let (bh, lvh) = self.rpcs.latest_blockhash().await?;
        self.wallet().blockhash = Some((bh.clone(), lvh, now()));
        Some((bh, lvh))
    }

    /// Re-stamp `swap_b64` with a fresh blockhash, sign it, optionally
    /// simulate, broadcast to every RPC and (when asked) wait for
    /// confirmation with periodic rebroadcast.
    pub(crate) async fn sign_and_send(self: &Arc<Self>, swap_b64: &str, wait: bool, force_fresh: bool) -> Option<Sent> {
        let mut fresh = self.fresh_blockhash();
        if (force_fresh || fresh.is_none())
            && let Some(f) = self.refresh_blockhash().await
        {
            fresh = Some(f);
        }
        let (bh, lvh) = match &fresh {
            Some((b, l)) => (Some(b.as_str()), *l),
            None => (None, None),
        };
        let signed = match chain::tx::sign(swap_b64, bh, &self.key) {
            Ok(s) => s,
            Err(e) => {
                self.journal.error(&format!("[SIGN_AND_SEND ERROR] {e}"));
                return None;
            }
        };
        self.journal.info(&format!("[SIGN] Transaction signed (fresh_bh={})", bh.is_some()));
        if !self.settings().skip_simulation
            && let Err(e) = self.rpcs.simulate(&signed).await
        {
            self.journal.error(&format!("[SIGN_AND_SEND] Aborting — simulation failed: {e}"));
            self.status("tx_simulation_failed", &format!("Simulation failed: {e}"), "", 0.0, 0.0, None);
            return None;
        }
        let sig = match self.rpcs.broadcast(&signed).await {
            Ok(s) => s,
            Err(e) => {
                self.journal.warn(&format!("[BROADCAST REJECTED] All RPCs rejected or timed out ({e})"));
                return None;
            }
        };
        self.journal.info(&format!("[BROADCAST OK] sig={sig}  https://solscan.io/tx/{sig}"));
        if wait && let Err(e) = self.confirm(&sig, CONFIRM_TIMEOUT_S, Some(&signed)).await {
            self.journal.error(&format!("[TX FAILED ON-CHAIN] sig={sig} error={e}"));
            return Some(Sent {
                broadcast_sig: Some(sig),
                last_valid_height: lvh,
                signed_b64: signed,
                error: Some(e),
                ..Sent::default()
            });
        }
        Some(Sent { sig: Some(sig), last_valid_height: lvh, signed_b64: signed, ..Sent::default() })
    }

    /// Poll a signature until confirmed, failed or `timeout_s`; rebroadcast
    /// the signed transaction every 1.5 s meanwhile.
    pub(crate) async fn confirm(
        self: &Arc<Self>,
        sig: &str,
        timeout_s: f64,
        signed: Option<&str>,
    ) -> Result<(), String> {
        let start = now();
        let mut last_bcast = 0.0;
        while now() - start < timeout_s {
            if let Some(s) =
                signed.filter(|_| now() - last_bcast >= CONFIRM_REBROADCAST_S && now() - start < CONFIRM_TIMEOUT_S)
            {
                last_bcast = now();
                let (t, s) = (Arc::clone(self), s.to_string());
                tokio::spawn(async move {
                    let _ = t.rpcs.broadcast(&s).await;
                });
            }
            if let Some(st) = self.rpcs.signature_status(sig).await {
                if !st["err"].is_null() {
                    return Err(st["err"].to_string());
                }
                if matches!(st["confirmationStatus"].as_str(), Some("confirmed" | "finalized")) {
                    return Ok(());
                }
            }
            tokio::time::sleep(CONFIRM_POLL).await;
        }
        Err("timeout".into())
    }

    pub(crate) async fn signature_landed(&self, sig: &str) -> bool {
        self.rpcs.signature_status(sig).await.is_some_and(|st| {
            st["err"].is_null() && matches!(st["confirmationStatus"].as_str(), Some("confirmed" | "finalized"))
        })
    }

    pub(crate) async fn tx(&self, sig: &str, attempts: u32) -> Option<Value> {
        for i in 0..attempts {
            if let Some(r) = self.rpcs.transaction(sig).await {
                return Some(r);
            }
            if i + 1 < attempts {
                tokio::time::sleep(Duration::from_millis(350)).await;
            }
        }
        None
    }

    /// `(sol_received, fee)` of a sell from its transaction.
    pub(crate) async fn tx_sol_proceeds(&self, sig: &str) -> Option<(f64, f64)> {
        let r = self.tx(sig, 3).await?;
        parse::sol_proceeds(&r, &self.wallet)
    }

    /// Wallet SOL delta since the sell started (fee added back).
    pub(crate) async fn measure_sell_proceeds(&self, min_plausible: f64) -> Option<f64> {
        let pre = self.wallet().pre_sell_sol;
        if pre <= 0.0 {
            return None;
        }
        let post = self.sol_balance(Duration::from_millis(1200)).await.filter(|p| *p > 0.0)?;
        let received = post - pre + self.settings().priority_fee as f64 / 1e9;
        if received <= min_plausible.max(1e-6) {
            self.journal.warn(&format!(
                "[PROCEEDS] wallet-delta measurement implausible ({received:.9} SOL) — rejecting stale read"
            ));
            return None;
        }
        Some(received)
    }

    /// The sell that actually landed when the last broadcast reverted or
    /// was missed: scan the wallet's recent signatures.
    pub(crate) async fn resolve_landed_sell(&self, since: f64, min_proceeds: f64) -> Option<(String, f64, f64)> {
        let sigs = self.rpcs.recent_signatures(&self.wallet, 12).await?;
        let last = self.wallet().last_sell_sig.clone();
        let mut window: Vec<&Value> = sigs
            .iter()
            .filter(|s| s["blockTime"].as_f64().unwrap_or(0.0) >= since - 5.0 && s["err"].is_null())
            .collect();
        window
            .sort_by(|a, b| a["blockTime"].as_f64().unwrap_or(0.0).total_cmp(&b["blockTime"].as_f64().unwrap_or(0.0)));
        for s in window {
            let Some(sig) = s["signature"].as_str().filter(|g| *g != last) else { continue };
            if let Some((proceeds, fee)) = self.tx_sol_proceeds(sig).await
                && ((min_proceeds > 0.0 && proceeds >= min_proceeds) || (min_proceeds <= 0.0 && proceeds > 0.0))
            {
                self.journal.info(&format!("[SELL RESOLVE] landed sell sig={sig} proceeds={proceeds:.6}"));
                return Some((sig.to_string(), proceeds, fee));
            }
        }
        None
    }

    /// Tokens × last price, the fallback proceeds estimate.
    pub(crate) fn estimate_value(&self) -> f64 {
        let b = self.book();
        let Some(t) = b.current.as_ref().filter(|t| t.size_tokens > 0.0) else { return 0.0 };
        let px = if b.last_price != 0.0 { b.last_price } else { t.entry_price };
        if px > 0.0 { t.size_tokens * px } else { 0.0 }
    }
}
