//! Candles, trades and the single 4-state intra-candle expansion.

use serde::{Deserialize, Serialize};

/// One completed (or in-progress) 1-second OHLCV candle on the executable basis.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Default)]
pub struct Candle {
    pub time: i64,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
    #[serde(default)]
    pub volume: f64,
    #[serde(default)]
    pub buy_volume: f64,
    #[serde(default)]
    pub sell_volume: f64,
    /// Pool liquidity depth in SOL (curve SOL, or raw PumpSwap quote vault).
    #[serde(default)]
    pub pool_sol: f64,
    #[serde(default)]
    pub market_cap_usd: f64,
}

/// One engine input: an accumulated intra-candle state.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Tick {
    pub time: i64,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
    pub volume: f64,
    pub buy_volume: f64,
    pub sell_volume: f64,
    pub pool_sol: f64,
    pub market_cap_usd: f64,
}

impl Candle {
    /// The 4-state intra-candle expansion (invariant 2).
    ///
    /// Every candle is fed to an engine as `open → extreme1 → extreme2 →
    /// close`; bull bars visit the high first, bear bars the low first.  Only
    /// the closing state carries volume, the buy/sell split, pool depth and
    /// market cap.  Backtest, paper and live all call this one function.
    pub fn states(&self) -> [Tick; 4] {
        let (o, h, l, c) = (self.open, self.high, self.low, self.close);
        let (first, second) = if c >= o { (h, l) } else { (l, h) };
        let bare = |high: f64, low: f64, close: f64| Tick {
            time: self.time,
            open: o,
            high,
            low,
            close,
            ..Tick::default()
        };
        [
            bare(o, o, o),
            bare(o.max(first), o.min(first), first),
            bare(h, l, second),
            Tick {
                time: self.time,
                open: o,
                high: h,
                low: l,
                close: c,
                volume: self.volume,
                buy_volume: self.buy_volume,
                sell_volume: self.sell_volume,
                pool_sol: self.pool_sol,
                market_cap_usd: self.market_cap_usd,
            },
        ]
    }
}

/// A normalised on-chain swap, on the executable SOL basis.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Trade {
    /// Unix seconds (fractional allowed).
    pub timestamp: f64,
    /// SOL per token on the executable basis.
    pub price: f64,
    /// SOL notional of the swap.
    pub sol_amount: f64,
    pub is_buy: Option<bool>,
    #[serde(default)]
    pub pool_sol: f64,
    #[serde(default)]
    pub market_cap_usd: f64,
    #[serde(default)]
    pub signer: String,
    #[serde(default)]
    pub signature: String,
}

/// A dev/insider/whale wallet trade (holder-flow channel).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct HolderFlowEvent {
    pub time: i64,
    #[serde(default)]
    pub wallet: String,
    #[serde(default)]
    pub tag: String,
    pub side: String,
    #[serde(default)]
    pub amount_usd: f64,
    #[serde(default)]
    pub amount_sol: f64,
    #[serde(default)]
    pub tx_hash: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bull_bar_visits_high_first() {
        let c = Candle {
            time: 7,
            open: 1.0,
            high: 3.0,
            low: 0.5,
            close: 2.0,
            volume: 9.0,
            buy_volume: 6.0,
            sell_volume: 3.0,
            pool_sol: 40.0,
            market_cap_usd: 1e5,
        };
        let s = c.states();
        assert_eq!((s[0].high, s[0].low, s[0].close, s[0].volume), (1.0, 1.0, 1.0, 0.0));
        assert_eq!((s[1].high, s[1].low, s[1].close), (3.0, 1.0, 3.0));
        assert_eq!((s[2].high, s[2].low, s[2].close), (3.0, 0.5, 0.5));
        assert_eq!((s[3].close, s[3].volume, s[3].pool_sol), (2.0, 9.0, 40.0));
    }

    #[test]
    fn bear_bar_visits_low_first() {
        let c = Candle { time: 1, open: 2.0, high: 3.0, low: 1.0, close: 1.5, ..Candle::default() };
        let s = c.states();
        assert_eq!((s[1].high, s[1].low, s[1].close), (2.0, 1.0, 1.0));
        assert_eq!(s[2].close, 3.0);
    }
}
