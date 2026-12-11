//! Volume-weighted KDE market potential U(x,t) = −T_t·ln ρ(x,t), T_t = e^h/2
//! (strategyV2.md §3), on a grid of ±5·σ_t·√T_w around the current log-price.

use std::collections::VecDeque;

#[derive(Debug, Clone, Copy)]
struct Sample {
    log_price: f64,
    volume: f64,
    time: f64,
}

/// The last computed landscape.
#[derive(Debug, Clone, Default)]
pub struct Landscape {
    pub grid: Vec<f64>,
    pub u: Vec<f64>,
    pub rho: Vec<f64>,
    pub temperature: f64,
}

#[derive(Debug, Clone)]
pub struct MarketPotential {
    n_grid: usize,
    tw_seconds: f64,
    pub lambda_decay: f64,
    max_buffer: usize,
    samples: VecDeque<Sample>,
    last_time: f64,
    pub last: Landscape,
}

impl MarketPotential {
    pub fn new(n_grid: usize, tw_seconds: f64, lambda_decay: f64) -> Self {
        let max_buffer = ((tw_seconds * 2.0) as usize).max(1);
        MarketPotential {
            n_grid,
            tw_seconds,
            lambda_decay,
            max_buffer,
            samples: VecDeque::with_capacity(max_buffer.min(1 << 16)),
            last_time: 0.0,
            last: Landscape {
                grid: vec![0.0; n_grid],
                u: vec![0.0; n_grid],
                rho: vec![0.0; n_grid],
                temperature: 0.0,
            },
        }
    }

    /// Append one bucket (oldest sample evicted once the 2·T_w window fills).
    pub fn add(&mut self, log_price: f64, volume: f64, time: f64) {
        if self.samples.len() == self.max_buffer {
            self.samples.pop_front();
        }
        self.samples.push_back(Sample { log_price, volume: volume.max(0.0), time });
        self.last_time = time;
    }

    fn bandwidth(&self) -> f64 {
        let n = self.samples.len();
        if n < 2 {
            return 1e-3;
        }
        let mut vol_sum = 0.0;
        for s in &self.samples {
            vol_sum += s.volume;
        }
        let variance = if vol_sum <= 0.0 {
            let mut mean = 0.0;
            for s in &self.samples {
                mean += s.log_price;
            }
            mean /= n as f64;
            let mut var = 0.0;
            for s in &self.samples {
                let d = s.log_price - mean;
                var += d * d;
            }
            var / n as f64
        } else {
            let mut mean = 0.0;
            for s in &self.samples {
                mean += s.volume * s.log_price;
            }
            mean /= vol_sum;
            let mut var = 0.0;
            for s in &self.samples {
                let d = s.log_price - mean;
                var += s.volume * d * d;
            }
            var / vol_sum
        };
        let bw = 0.9 * variance.max(1e-12).sqrt() * (n as f64).powf(-0.2);
        if bw <= 0.0 { 1e-3 } else { bw }
    }

    /// Rebuild the landscape around `x_t` with log-variance `h_t`.
    pub fn compute(&mut self, x_t: f64, h_t: f64) {
        let mut sigma_t = if h_t < 15.0 { (0.5 * h_t).exp() } else { 7.5_f64.exp() };
        if sigma_t < 1e-6 {
            sigma_t = 1e-6;
        }
        let mut span = 5.0 * sigma_t * self.tw_seconds.sqrt();
        if span < 1e-3 {
            span = 1e-3;
        }
        let g = self.n_grid;
        let step = if g > 1 { (2.0 * span) / (g - 1) as f64 } else { 0.0 };
        let grid: Vec<f64> = (0..g).map(|i| x_t - span + i as f64 * step).collect();

        let bandwidth = self.bandwidth();
        let mut rho = if self.samples.is_empty() {
            vec![1e-12; g]
        } else {
            self.kde(&grid, bandwidth)
        };
        let mut rho_max = 0.0;
        for &r in &rho {
            if r > rho_max {
                rho_max = r;
            }
        }
        if rho_max <= 0.0 {
            rho.iter_mut().for_each(|r| *r = 1e-12);
        } else {
            rho.iter_mut().for_each(|r| *r /= rho_max);
        }
        let temperature = if h_t < 15.0 { h_t.exp() * 0.5 } else { 15.0_f64.exp() * 0.5 };
        let u = rho
            .iter()
            .map(|&r| -temperature * (if r > 1e-12 { r } else { 1e-12 }).ln())
            .collect();
        self.last = Landscape { grid, u, rho, temperature };
    }

    /// Weighted Gaussian KDE with ±4.3σ spatial pruning.
    fn kde(&self, grid: &[f64], bandwidth: f64) -> Vec<f64> {
        let g = grid.len();
        let mut out = vec![0.0; g];
        if bandwidth <= 0.0 {
            return out;
        }
        let inv_2h2 = 1.0 / (2.0 * bandwidth * bandwidth);
        let cutoff = 4.3 * bandwidth;
        let mut dx = if g > 1 { grid[1] - grid[0] } else { 1.0 };
        if dx <= 0.0 {
            dx = 1e-12;
        }
        for s in &self.samples {
            let dt = (self.last_time - s.time).max(0.0);
            let w = (-self.lambda_decay * dt).exp() * s.volume;
            if w <= 0.0 {
                continue;
            }
            let lo = (((s.log_price - cutoff - grid[0]) / dx).ceil() as i64).max(0);
            let hi = ((((s.log_price + cutoff - grid[0]) / dx).floor() as i64) + 1).min(g as i64);
            if lo >= hi {
                continue;
            }
            for (j, slot) in out.iter_mut().enumerate().take(hi as usize).skip(lo as usize) {
                let u = grid[j] - s.log_price;
                *slot += w * (-u * u * inv_2h2).exp();
            }
        }
        out
    }
}
