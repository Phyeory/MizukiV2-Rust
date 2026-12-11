//! Live position records and session statistics (wire shape of the old
//! `LiveTrade` / `LiveTraderStats` dataclasses).

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    /// Buy broadcast, on-chain fate unknown.
    #[default]
    Pending,
    Open,
    /// Exit launched; the sell is in progress.
    Closing,
    Closed,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct LiveTrade {
    pub token_mint: String,
    pub entry_time: f64,
    /// Modeled entry fill (signal anchor incl. engine slippage).
    pub entry_price: f64,
    pub size_sol: f64,
    pub size_tokens: f64,
    pub tx_hash_buy: String,
    pub exit_time: Option<f64>,
    /// Modeled exit fill (the frozen exit anchor).
    pub exit_price: Option<f64>,
    pub pnl_sol: f64,
    pub pnl_pct: f64,
    pub modeled_pnl_sol: f64,
    pub modeled_pnl_pct: f64,
    pub exit_reason: String,
    pub entry_reason: String,
    pub tx_hash_sell: String,
    pub status: Status,
    /// SOL actually spent on the buy incl. fees (0 = use `size_sol`).
    pub cost_sol: f64,
    pub exit_price_actual: Option<f64>,
    pub cash_sol_received: f64,
    pub cash_pnl_sol: f64,
    pub fee_sol: f64,
    pub rent_sol: f64,
    pub rent_sol_net: f64,
    pub entry_quote_price_sol: Option<f64>,
    pub entry_premium_pct: Option<f64>,
}

impl LiveTrade {
    pub fn new(mint: &str, entry_time: f64, entry_price: f64, size_sol: f64, reason: &str, status: Status) -> Self {
        LiveTrade {
            token_mint: mint.to_string(),
            entry_time,
            entry_price,
            size_sol,
            entry_reason: reason.to_string(),
            status,
            ..LiveTrade::default()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct LiveStats {
    pub starting_balance: f64,
    pub current_balance: f64,
    pub total_trades: u32,
    pub winning_trades: u32,
    pub losing_trades: u32,
    pub total_pnl_sol: f64,
    pub total_fees_paid: f64,
    pub max_drawdown_pct: f64,
    pub peak_balance: f64,
    pub win_rate: f64,
    pub total_cash_pnl_sol: f64,
    pub total_fees_sol: f64,
    pub total_rent_sol: f64,
    pub wallet_balance: f64,
}

impl LiveStats {
    /// Wire form with the derived wallet deltas.
    pub fn to_json(&self) -> serde_json::Value {
        let mut v = serde_json::to_value(self).unwrap_or_default();
        if let Some(m) = v.as_object_mut() {
            m.insert(
                "wallet_delta_sol".into(),
                (self.total_cash_pnl_sol - self.total_fees_sol - self.total_rent_sol).into(),
            );
            m.insert("wallet_delta_ex_rent_sol".into(), (self.total_cash_pnl_sol - self.total_fees_sol).into());
        }
        v
    }

    pub(crate) fn book_close(&mut self, pnl: f64, cash_pnl: f64) {
        self.total_trades += 1;
        self.total_pnl_sol += pnl;
        self.total_cash_pnl_sol += cash_pnl;
        if pnl > 0.0 {
            self.winning_trades += 1;
        } else {
            self.losing_trades += 1;
        }
        self.win_rate = f64::from(self.winning_trades) / f64::from(self.total_trades) * 100.0;
        self.current_balance += pnl;
        if self.current_balance > self.peak_balance {
            self.peak_balance = self.current_balance;
        }
        let dd = if self.peak_balance > 0.0 {
            (self.peak_balance - self.current_balance) / self.peak_balance * 100.0
        } else {
            0.0
        };
        if dd > self.max_drawdown_pct {
            self.max_drawdown_pct = dd;
        }
    }

    /// Undo a booked close (a "confirmed" sell left tokens behind).
    pub(crate) fn unbook_close(&mut self, pnl: f64) {
        self.total_trades = self.total_trades.saturating_sub(1);
        if pnl > 0.0 {
            self.winning_trades = self.winning_trades.saturating_sub(1);
        } else {
            self.losing_trades = self.losing_trades.saturating_sub(1);
        }
        self.total_pnl_sol -= pnl;
        self.current_balance -= pnl;
        if self.total_trades > 0 {
            self.win_rate = f64::from(self.winning_trades) / f64::from(self.total_trades) * 100.0;
        }
    }
}

/// Effective market-cap floor: `max(absolute, ref × frac)` once a reference
/// market cap exists (frac 0 disables the relative leg).
pub fn effective_mcap_floor(ref_usd: f64, absolute_floor: f64, frac: f64) -> f64 {
    if frac > 0.0 && ref_usd > 0.0 { absolute_floor.max(ref_usd * frac) } else { absolute_floor }
}

/// USD market cap of a feed print: the direct USD figure, else SOL mcap ×
/// spot.
pub fn trade_mcap_usd(market_cap_usd: f64, market_cap_sol: f64, sol_usd: f64) -> f64 {
    if market_cap_usd > 0.0 {
        market_cap_usd
    } else if market_cap_sol > 0.0 && sol_usd > 0.0 {
        market_cap_sol * sol_usd
    } else {
        0.0
    }
}

/// Quoted SOL-per-token price of a Jupiter buy quote.
pub fn quote_price_sol(amount_lamports: u64, out_amount_raw: u64, decimals: u8) -> Option<f64> {
    if amount_lamports == 0 || out_amount_raw == 0 {
        return None;
    }
    Some((amount_lamports as f64 / 1e9) / (out_amount_raw as f64 / 10f64.powi(i32::from(decimals))))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn stats_wire_has_wallet_deltas() {
        let s = LiveStats { total_cash_pnl_sol: 1.0, total_fees_sol: 0.1, total_rent_sol: 0.2, ..LiveStats::default() };
        let v = s.to_json();
        assert!((v["wallet_delta_sol"].as_f64().unwrap_or(0.0) - 0.7).abs() < 1e-12);
        assert!((v["wallet_delta_ex_rent_sol"].as_f64().unwrap_or(0.0) - 0.9).abs() < 1e-12);
        assert_eq!(serde_json::to_value(Status::Closing).ok(), Some("closing".into()));
    }

    #[test]
    fn mcap_floor_uses_relative_leg_only_when_armed() {
        assert_eq!(effective_mcap_floor(0.0, 3000.0, 0.5), 3000.0);
        assert_eq!(effective_mcap_floor(50_000.0, 3000.0, 0.5), 25_000.0);
        assert_eq!(effective_mcap_floor(50_000.0, 3000.0, 0.0), 3000.0);
        assert_eq!(trade_mcap_usd(0.0, 100.0, 150.0), 15_000.0);
        assert_eq!(quote_price_sol(100_000_000, 1_000_000, 6), Some(0.1));
    }
}
