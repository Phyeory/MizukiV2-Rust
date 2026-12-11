//! Session volume profile: 30 equal-width price bins over the observed
//! range, rebuilt (volume re-binned by midpoint) whenever the range grows.

use std::cmp::Ordering;

use domain::Direction;
use domain::numeric::py_sum;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Bin {
    pub low: f64,
    pub high: f64,
    pub buy: f64,
    pub sell: f64,
}

impl Bin {
    pub fn total(&self) -> f64 {
        self.buy + self.sell
    }
    pub fn delta(&self) -> f64 {
        self.buy - self.sell
    }
    pub fn contains(&self, p: f64) -> bool {
        self.low <= p && p <= self.high
    }
    pub fn mid(&self) -> f64 {
        (self.low + self.high) / 2.0
    }
}

const NUM_BINS: usize = 30;

#[derive(Debug, Clone)]
pub struct VolumeProfile {
    min: f64,
    max: f64,
    pub bins: Vec<Bin>,
}

fn widened(low: f64, high: f64) -> f64 {
    if high <= low {
        if low > 0.0 { low * 1.01 } else { low + 0.0001 }
    } else {
        high
    }
}

impl VolumeProfile {
    pub fn new(start_price: f64) -> Self {
        let mut vp = VolumeProfile { min: start_price, max: start_price, bins: Vec::new() };
        vp.rebuild();
        vp
    }

    fn rebuild(&mut self) {
        let old = std::mem::take(&mut self.bins);
        let low = self.min;
        let high = widened(low, self.max);
        let size = (high - low) / NUM_BINS as f64;
        self.bins = (0..NUM_BINS)
            .map(|i| Bin {
                low: low + i as f64 * size,
                high: low + (i + 1) as f64 * size,
                buy: 0.0,
                sell: 0.0,
            })
            .collect();
        for ob in old {
            if let Some(i) = self.index(ob.mid()) {
                self.bins[i].buy += ob.buy;
                self.bins[i].sell += ob.sell;
            }
        }
    }

    fn index(&self, price: f64) -> Option<usize> {
        if self.bins.is_empty() || self.max <= self.min {
            return None;
        }
        let (low, high) = (self.min, widened(self.min, self.max));
        let raw = ((price - low) / (high - low) * NUM_BINS as f64).trunc();
        Some(raw.clamp(0.0, (NUM_BINS - 1) as f64) as usize)
    }

    pub fn add_trade(&mut self, price: f64, volume: f64, is_buy: bool) {
        let mut expanded = false;
        if price < self.min {
            self.min = price;
            expanded = true;
        }
        if price > self.max {
            self.max = price;
            expanded = true;
        }
        if expanded {
            self.rebuild();
        }
        if let Some(i) = self.index(price) {
            if is_buy {
                self.bins[i].buy += volume;
            } else {
                self.bins[i].sell += volume;
            }
        }
    }

    /// High-volume nodes: bins at ≥10% of the mean volume, largest first.
    pub fn hvn(&self, top_n: usize) -> Vec<Bin> {
        let total = py_sum(self.bins.iter().map(Bin::total));
        if total == 0.0 {
            return Vec::new();
        }
        let threshold = total / self.bins.len() as f64 * 0.1;
        let mut c: Vec<Bin> = self.bins.iter().copied().filter(|b| b.total() >= threshold).collect();
        c.sort_by(|a, b| b.total().partial_cmp(&a.total()).unwrap_or(Ordering::Equal));
        c.truncate(top_n);
        c
    }

    /// Low-volume nodes: the quietest 30% of bins.
    pub fn lvn(&self) -> Vec<Bin> {
        let mut s = self.bins.clone();
        s.sort_by(|a, b| a.total().partial_cmp(&b.total()).unwrap_or(Ordering::Equal));
        let cutoff = ((s.len() as f64 * 0.3) as usize).max(1);
        s.truncate(cutoff);
        s
    }

    /// Price inside a top-5 HVN.  `side`: `None` = any node; `Up` =
    /// buy-dominated; `Down` = sell-dominated; `Some(Direction::None)`
    /// never matches (as in the original).
    pub fn in_hvn(&self, price: f64, side: Option<Direction>) -> bool {
        self.hvn(5).iter().any(|b| {
            b.contains(price)
                && match side {
                    None => true,
                    Some(Direction::Up) => b.delta() > 0.0,
                    Some(Direction::Down) => b.delta() < 0.0,
                    Some(Direction::None) => false,
                }
        })
    }

    pub fn in_lvn(&self, price: f64) -> bool {
        self.lvn().iter().any(|b| b.contains(price))
    }

    pub fn cumulative_delta(&self) -> f64 {
        py_sum(self.bins.iter().map(Bin::delta))
    }
}
