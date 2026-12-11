//! Trade → candle aggregation (old `CandleAggregator`), shared by the
//! recorder, paper sessions and the live trader.

use std::collections::VecDeque;

use crate::market::Candle;

/// Supported chart timeframes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timeframe(pub i64);

impl Timeframe {
    pub fn parse(s: &str) -> Option<Self> {
        let secs = match s {
            "1s" => 1,
            "5s" => 5,
            "15s" => 15,
            "1m" => 60,
            "5m" => 300,
            "15m" => 900,
            "1h" => 3600,
            _ => return None,
        };
        Some(Timeframe(secs))
    }

    pub fn seconds(self) -> i64 {
        self.0
    }
}

/// Builds candles from prints.  A synthetic (polled) print that lands in a
/// new bucket without moving the price does not open a ghost candle.
#[derive(Debug, Clone)]
pub struct CandleAggregator {
    tf: i64,
    current: Option<Candle>,
    /// True once a real (non-synthetic) print landed in `current`.
    confirmed: bool,
    history: VecDeque<Candle>,
    history_size: usize,
}

/// What a print did.
#[derive(Debug, Clone, PartialEq)]
pub struct Update {
    pub candle: Candle,
    /// The print opened a new bucket.
    pub is_new: bool,
    /// The candle that the new bucket closed, if any.
    pub closed: Option<Candle>,
}

impl CandleAggregator {
    pub fn new(tf: Timeframe, history_size: usize) -> Self {
        CandleAggregator { tf: tf.0.max(1), current: None, confirmed: false, history: VecDeque::new(), history_size }
    }

    fn bucket(&self, ts: f64) -> i64 {
        (ts / self.tf as f64).floor() as i64 * self.tf
    }

    pub fn current(&self) -> Option<&Candle> {
        self.current.as_ref()
    }

    pub fn confirmed(&self) -> bool {
        self.confirmed
    }

    /// Completed candles plus the in-progress one, newest last.
    pub fn last_n(&self, n: usize) -> Vec<Candle> {
        let mut v: Vec<Candle> = self.history.iter().cloned().collect();
        v.extend(self.current);
        let skip = v.len().saturating_sub(n);
        v.split_off(skip)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn process(
        &mut self,
        price: f64,
        volume: f64,
        timestamp: f64,
        synthetic: bool,
        is_buy: Option<bool>,
        pool_sol: f64,
        market_cap_usd: f64,
    ) -> Update {
        let mut bucket = self.bucket(timestamp);
        let fresh = |time, prev: Option<&Candle>| Candle {
            time,
            open: price,
            high: price,
            low: price,
            close: price,
            volume,
            buy_volume: if is_buy == Some(true) { volume } else { 0.0 },
            sell_volume: if is_buy == Some(false) { volume } else { 0.0 },
            pool_sol: if pool_sol > 0.0 { pool_sol } else { prev.map_or(pool_sol, |p| p.pool_sol) },
            market_cap_usd: if market_cap_usd > 0.0 {
                market_cap_usd
            } else {
                prev.map_or(market_cap_usd, |p| p.market_cap_usd)
            },
        };
        let Some(cur) = self.current.as_mut() else {
            let c = fresh(bucket, None);
            self.current = Some(c);
            self.confirmed = !synthetic;
            return Update { candle: c, is_new: true, closed: None };
        };
        if bucket < cur.time {
            bucket = cur.time; // late print: fold into the open bucket
        }
        if bucket != cur.time {
            if synthetic && (price - cur.close).abs() <= 1e-15 {
                cur.close = price;
                return Update { candle: *cur, is_new: false, closed: None };
            }
            let closed = *cur;
            self.history.push_back(closed);
            while self.history.len() > self.history_size {
                self.history.pop_front();
            }
            let c = fresh(bucket, Some(&closed));
            self.current = Some(c);
            self.confirmed = !synthetic;
            return Update { candle: c, is_new: true, closed: Some(closed) };
        }
        cur.high = cur.high.max(price);
        cur.low = cur.low.min(price);
        cur.close = price;
        cur.volume += volume;
        if pool_sol > 0.0 {
            cur.pool_sol = pool_sol;
        }
        if market_cap_usd > 0.0 {
            cur.market_cap_usd = market_cap_usd;
        }
        match is_buy {
            Some(true) => cur.buy_volume += volume,
            Some(false) => cur.sell_volume += volume,
            None => {}
        }
        if !synthetic {
            self.confirmed = true;
        }
        Update { candle: *cur, is_new: false, closed: None }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buckets_and_ghost_suppression() {
        let mut a = CandleAggregator::new(Timeframe(1), 10);
        assert!(a.process(1.0, 1.0, 10.2, false, Some(true), 30.0, 0.0).is_new);
        let u = a.process(2.0, 2.0, 10.7, false, Some(false), 0.0, 0.0);
        assert_eq!(
            (u.candle.high, u.candle.buy_volume, u.candle.sell_volume, u.candle.pool_sol),
            (2.0, 1.0, 2.0, 30.0)
        );
        // flat synthetic print in the next second: no ghost candle
        assert!(!a.process(2.0, 0.0, 11.1, true, None, 0.0, 0.0).is_new);
        let u = a.process(2.5, 0.0, 12.0, true, None, 0.0, 0.0);
        assert!(u.is_new && u.closed.is_some() && !a.confirmed());
        assert_eq!(u.candle.pool_sol, 30.0);
        assert_eq!(a.last_n(5).len(), 2);
    }
}
