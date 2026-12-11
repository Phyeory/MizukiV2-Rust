//! The V2 mathematical core: one 1-second observation per engine intake →
//! RBPF posterior → KDE potential → Kramers/Kelly decision over the horizon
//! sweep.

use std::collections::VecDeque;

use crate::config::V2Config;
use crate::kramers::{self, Costs, Decision, PosteriorView};
use crate::potential::MarketPotential;
use crate::rbpf::{Observation as FilterObs, ParticleFilter, Posterior};
use crate::regime::derive_regime;
use crate::ukf::Coefficients;

/// One observation bucket (strategyV2.md §1).
#[derive(Debug, Clone, Copy, Default)]
pub struct Observation {
    pub log_return: f64,
    pub volume: f64,
    pub signed_delta: f64,
    pub spread: f64,
}

const DECAY_WINDOW: usize = 60;

#[derive(Debug, Clone)]
pub struct Core {
    pub coeffs: Coefficients,
    pub tau_max: f64,
    pub lambda_0: f64,
    tau_min: f64,
    tau_step: f64,
    eps_div: f64,
    sigma_floor: f64,
    warmup: u64,
    costs: Costs,
    filter: ParticleFilter,
    potential: MarketPotential,
    has_landscape: bool,
    mu_prev: f64,
    mu_dot: f64,
    bar_count: u64,
    mu_dot_post_ema: f64,
    decay_window: VecDeque<bool>,
    /// Ticks in the trailing 60-tick window whose smoothed μ̇ was negative.
    pub decay_neg_count: usize,
    pub state: Posterior,
    pub sigma_t: f64,
    liquidity: f64,
}

impl Core {
    pub fn new(cfg: &V2Config, warmup: u64) -> Self {
        Core {
            coeffs: coefficients(cfg),
            tau_max: cfg.tau_max,
            lambda_0: cfg.lambda_0,
            tau_min: cfg.tau_min,
            tau_step: cfg.tau_step,
            eps_div: cfg.eps_div,
            sigma_floor: cfg.sigma_floor,
            warmup,
            costs: Costs {
                fee_fraction: cfg.fee_fraction,
                s_0: cfg.s_0,
                s_1: cfg.s_1,
                latency_seconds: cfg.latency_seconds,
                liquidity_cap_frac: cfg.liquidity_cap_frac,
            },
            filter: ParticleFilter::new(cfg.n_particles as usize, 0.0, cfg.rng_seed as u64),
            potential: MarketPotential::new(cfg.n_grid as usize, cfg.tw_window_seconds, cfg.lambda_0),
            has_landscape: false,
            mu_prev: 0.0,
            mu_dot: 0.0,
            bar_count: 0,
            mu_dot_post_ema: 0.0,
            decay_window: VecDeque::with_capacity(DECAY_WINDOW),
            decay_neg_count: 0,
            state: Posterior { h: -4.0, ..Posterior::default() },
            sigma_t: (0.5 * -4.0_f64).exp(),
            liquidity: 0.0,
        }
    }

    /// Apply recalibrated coefficients (SDE keys only; caller filtered).
    pub fn set_coefficient(&mut self, key: &str, v: f64) {
        let k = &mut self.coeffs;
        match key {
            "sigma_mu" => k.sigma_mu = v,
            "lambda_mu" => k.lambda_mu = v,
            "kappa_mu" => k.kappa_mu = v,
            "sigma_phi" => k.sigma_phi = v,
            "alpha" => k.alpha = v,
            "beta" => k.beta = v,
            "eta" => k.eta = v,
            "sigma_h" => k.sigma_h = v,
            "theta" => k.theta = v,
            "sigma_ell" => k.sigma_ell = v,
            "zeta" => k.zeta = v,
            "lambda_0" => {
                self.lambda_0 = v;
                self.potential.lambda_decay = v;
            }
            "tau_max" => self.tau_max = v,
            _ => {}
        }
    }

    pub fn coefficient(&self, key: &str) -> Option<f64> {
        let k = &self.coeffs;
        Some(match key {
            "sigma_mu" => k.sigma_mu,
            "lambda_mu" => k.lambda_mu,
            "kappa_mu" => k.kappa_mu,
            "sigma_phi" => k.sigma_phi,
            "alpha" => k.alpha,
            "beta" => k.beta,
            "eta" => k.eta,
            "sigma_h" => k.sigma_h,
            "theta" => k.theta,
            "sigma_ell" => k.sigma_ell,
            "zeta" => k.zeta,
            "lambda_0" => self.lambda_0,
            "tau_max" => self.tau_max,
            _ => return None,
        })
    }

    pub fn update(&mut self, o: &Observation) {
        self.bar_count += 1;
        let dt = 1.0;
        let delta_ratio = o.signed_delta / (o.volume + self.eps_div);
        let floor_sq = self.sigma_floor * self.sigma_floor;
        let r_meas = self.filter.r_ema.max(o.spread * o.spread).max(floor_sq);
        let bar_ell = self.filter.bar_ell;
        let l_ref = if bar_ell < 15.0 { bar_ell.exp() } else { 15.0_f64.exp() };
        let jump = if o.volume > 3.0 * l_ref.max(1e-6) { 1.0 } else { 0.0 };

        let state = self.filter.step(
            &self.coeffs,
            self.tau_max,
            &FilterObs {
                dt,
                log_return: o.log_return,
                delta_ratio: self.coeffs.beta * delta_ratio,
                jump,
                r_meas,
            },
        );
        self.mu_dot = (state.mu - self.mu_prev) / 1.0_f64.max(1e-6);
        self.mu_prev = state.mu;
        let var_t = if state.h < 20.0 { state.h.exp() } else { 20.0_f64.exp() };
        self.sigma_t = var_t.max(floor_sq).sqrt();
        let sigma_phi = self.coeffs.sigma_phi / (2.0 * self.coeffs.alpha.max(1e-6)).sqrt();

        self.mu_dot_post_ema = (1.0 - 0.1) * self.mu_dot_post_ema + 0.1 * state.mu_dot;
        let neg = self.mu_dot_post_ema < 0.0;
        if self.decay_window.len() == DECAY_WINDOW && self.decay_window.pop_front() == Some(true) {
            self.decay_neg_count -= 1;
        }
        self.decay_window.push_back(neg);
        if neg {
            self.decay_neg_count += 1;
        }

        self.liquidity = if state.ell < 15.0 { state.ell.exp() } else { 15.0_f64.exp() };
        if o.volume > 0.0 {
            self.potential.add(state.x, o.volume, self.bar_count as f64);
        }
        let regime = derive_regime(
            state.mu,
            self.mu_dot,
            state.phi,
            self.sigma_t,
            sigma_phi,
            self.coeffs.alpha,
            self.tau_max,
        );
        self.state = Posterior { regime, ..state };
    }

    pub fn compute_potential(&mut self) {
        self.potential.compute(self.state.x, self.state.h);
        self.has_landscape = true;
    }

    /// Best decision over the horizon sweep `tau_min..=min(tau_max, horizon)`.
    pub fn decide(&mut self) -> Decision {
        let horizon = self.tau_max.trunc();
        if self.bar_count < self.warmup {
            return Decision::flat(horizon);
        }
        if !self.has_landscape {
            self.compute_potential();
        }
        let mut taus = kramers::horizons(self.tau_min, self.tau_max.min(horizon) + 1.0, self.tau_step);
        if taus.is_empty() {
            taus.push(horizon);
        }
        let view = PosteriorView {
            x: self.state.x,
            mu: self.state.mu,
            var_phi: self.state.var_phi,
            sigma_t: self.sigma_t,
            liquidity: self.liquidity,
        };
        let mut best: Option<Decision> = None;
        for tau in taus {
            let d = kramers::decide(&self.potential.last, &view, &self.costs, tau);
            if best.is_none_or(|b| d.e_star > b.e_star) {
                best = Some(d);
            }
        }
        best.unwrap_or_else(|| Decision::flat(horizon))
    }
}

fn coefficients(c: &V2Config) -> Coefficients {
    Coefficients {
        lambda_mu: c.lambda_mu,
        kappa_mu: c.kappa_mu,
        sigma_mu: c.sigma_mu,
        eta: c.eta,
        sigma_h: c.sigma_h,
        alpha: c.alpha,
        beta: c.beta,
        sigma_phi: c.sigma_phi,
        theta: c.theta,
        sigma_ell: c.sigma_ell,
        zeta: c.zeta,
    }
}
