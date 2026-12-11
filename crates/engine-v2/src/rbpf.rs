//! Rao-Blackwellised particle filter: N particles, each a regime label plus a
//! per-particle UKF; observable-anchored OU targets (h̄ = log EWMA r²,
//! φ̄ = EWMA δ-ratio), Mehra adaptive R, systematic resampling on a seeded
//! NumPy-compatible PCG64 stream.

// Index loops mirror the reference linear algebra term by term.
#![allow(clippy::needless_range_loop)]


use domain::numeric;
use domain::pcg64::Pcg64;

use crate::regime::{Regime, derive_regime};
use crate::ukf::{self, Coefficients, Drive, Mat5, Vec5};

const EMA_ALPHA: f64 = 0.05;

/// Posterior summary returned by one filter step.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Posterior {
    pub x: f64,
    pub mu: f64,
    pub h: f64,
    pub phi: f64,
    pub ell: f64,
    pub var_phi: f64,
    /// One-step finite difference of the posterior drift.
    pub mu_dot: f64,
    pub regime: Regime,
    pub regime_dist: [f64; 7],
}

/// Inputs of one filter step.
#[derive(Debug, Clone, Copy)]
pub struct Observation {
    pub dt: f64,
    pub log_return: f64,
    /// β · δ / (v + ε).
    pub delta_ratio: f64,
    pub jump: f64,
    pub r_meas: f64,
}

#[derive(Debug, Clone)]
pub struct ParticleFilter {
    n: usize,
    rng: Pcg64,
    mu: Vec<Vec5>,
    p: Vec<Mat5>,
    sqrt_p: Vec<Mat5>,
    log_w: Vec<f64>,
    weights: Vec<f64>,
    regimes: Vec<Regime>,
    pub bar_ell: f64,
    bar_obs_r2: f64,
    bar_obs_dr: f64,
    pub r_ema: f64,
    mu_prev_for_dot: Option<f64>,
}

impl ParticleFilter {
    pub fn new(n_particles: usize, x0: f64, seed: u64) -> Self {
        let n = n_particles.max(1);
        let mut p0 = [[0.0; 5]; 5];
        for (i, row) in p0.iter_mut().enumerate() {
            row[i] = 0.01;
        }
        let s0 = ukf::cholesky(&p0);
        let all = Regime::ALL;
        ParticleFilter {
            n,
            rng: Pcg64::from_seed(seed),
            mu: vec![[x0, 0.0, -4.0, 0.0, 0.0]; n],
            p: vec![p0; n],
            sqrt_p: vec![s0; n],
            log_w: vec![(1.0 / n as f64).ln(); n],
            weights: vec![1.0 / n as f64; n],
            regimes: (0..n).map(|i| all[i % all.len()]).collect(),
            bar_ell: 0.0,
            bar_obs_r2: 1e-8,
            bar_obs_dr: 0.0,
            r_ema: 1e-6,
            mu_prev_for_dot: None,
        }
    }

    /// One predict + update + normalise + resample + regime-derivation step.
    pub fn step(&mut self, k: &Coefficients, tau_max: f64, obs: &Observation) -> Posterior {
        let a = EMA_ALPHA;
        let mut r2 = obs.log_return * obs.log_return;
        if !r2.is_finite() {
            r2 = self.bar_obs_r2;
        }
        self.bar_obs_r2 = (1.0 - a) * self.bar_obs_r2 + a * r2;
        if self.bar_obs_r2 < 1e-30 {
            self.bar_obs_r2 = 1e-30;
        }
        let delta_ratio =
            if obs.delta_ratio.is_finite() { obs.delta_ratio } else { self.bar_obs_dr };
        self.bar_obs_dr = (1.0 - a) * self.bar_obs_dr + a * delta_ratio;
        let bar_h = self.bar_obs_r2.ln().clamp(-15.0, 15.0);
        let bar_phi = self.bar_obs_dr.clamp(-50.0, 50.0);

        let (resid_mean_sq, _) = self.step_particles(k, obs, delta_ratio, bar_phi, bar_h);

        if resid_mean_sq.is_finite() && resid_mean_sq > 0.0 {
            let new_r = (1.0 - a) * self.r_ema + a * resid_mean_sq;
            if new_r > 0.0 && new_r.is_finite() {
                self.r_ema = new_r.clamp(1e-20, 1.0);
            }
        }

        self.normalise();
        let ess = 1.0 / numeric::sum(&self.weights.iter().map(|w| w * w).collect::<Vec<_>>());
        if ess < self.n as f64 / 2.0 {
            self.resample();
        }

        let pm = self.posterior_mean();
        let pv = self.posterior_var(&pm);
        let [x_post, mu_post, h_post, phi_post, ell_post] = pm;
        self.bar_ell = (1.0 - EMA_ALPHA) * self.bar_ell + EMA_ALPHA * ell_post;

        let prev = self.mu_prev_for_dot.unwrap_or(mu_post);
        let mu_dot_post = (mu_post - prev) / obs.dt.max(1e-6);
        self.mu_prev_for_dot = Some(mu_post);

        let mut sigma_t = if h_post < 15.0 { (0.5 * h_post).exp() } else { 7.5_f64.exp() };
        if sigma_t < 1e-6 {
            sigma_t = 1e-6;
        }
        let sigma_phi_post = k.sigma_phi / (2.0 * k.alpha.max(1e-6)).sqrt();
        for i in 0..self.n {
            let [_, m, _, phi, _] = self.mu[i];
            self.regimes[i] =
                derive_regime(m, mu_dot_post, phi, sigma_t, sigma_phi_post, k.alpha, tau_max);
        }

        let mut dist = [0.0; 7];
        for i in 0..self.n {
            dist[self.regimes[i].code()] += self.weights[i];
        }
        let mut best = 0;
        for (i, v) in dist.iter().enumerate() {
            if *v > dist[best] {
                best = i;
            }
        }
        Posterior {
            x: x_post,
            mu: mu_post,
            h: h_post,
            phi: phi_post,
            ell: ell_post,
            var_phi: pv[3],
            mu_dot: mu_dot_post,
            regime: Regime::from_code(best),
            regime_dist: dist,
        }
    }

    fn step_particles(
        &mut self,
        k: &Coefficients,
        obs: &Observation,
        delta_ratio: f64,
        bar_phi: f64,
        bar_h: f64,
    ) -> (f64, f64) {
        let mut resid_acc = 0.0;
        let mut pzz_acc = 0.0;
        for i in 0..self.n {
            let h_i = self.mu[i][2];
            let mut sigma_eff = if h_i < 15.0 { (0.5 * h_i).exp() } else { 7.5_f64.exp() };
            if sigma_eff < 1e-6 {
                sigma_eff = 1e-6;
            }
            let prev_x = self.mu[i][0];
            let drive = Drive {
                dt: obs.dt,
                bar_phi,
                bar_h,
                bar_ell: self.bar_ell,
                sigma_eff,
                delta_ratio,
                jump: obs.jump,
            };
            let (mu_pred, p_pred, sig) = ukf::predict(&self.mu[i], &self.sqrt_p[i], k, &drive);
            let post = ukf::update(&mu_pred, &p_pred, &sig, obs.log_return, obs.r_meas, prev_x);

            let resid = obs.log_return - post.z_pred;
            let var_z = if post.pzz > 0.0 { post.pzz } else { 1e-12 };
            let mut log_lik = -0.5 * (resid * resid) / var_z
                - 0.5 * (2.0 * std::f64::consts::PI * var_z).ln();
            if !log_lik.is_finite() {
                log_lik = -50.0;
            }
            self.mu[i] = post.mu;
            self.p[i] = post.p;
            self.sqrt_p[i] = ukf::cholesky(&post.p);
            let mut lw = self.log_w[i] + log_lik;
            if !lw.is_finite() {
                lw = -1e18;
            }
            self.log_w[i] = lw;
            if resid.is_finite() && post.pzz.is_finite() {
                resid_acc += resid * resid;
                pzz_acc += post.pzz;
            }
        }
        let n = self.n as f64;
        (resid_acc / n, pzz_acc / n)
    }

    fn normalise(&mut self) {
        let n = self.n;
        let m = self.log_w.iter().copied().fold(f64::NEG_INFINITY, |acc, v| {
            if v.is_nan() || acc.is_nan() { f64::NAN } else { acc.max(v) }
        });
        if !m.is_finite() {
            for i in 0..n {
                self.log_w[i] = (1.0 / n as f64).ln();
                self.weights[i] = 1.0 / n as f64;
            }
            return;
        }
        let mut w: Vec<f64> = self.log_w.iter().map(|lw| (lw - m).exp()).collect();
        let z = numeric::sum(&w);
        if z <= 0.0 {
            w = vec![1.0 / n as f64; n];
        } else {
            for v in &mut w {
                *v /= z;
            }
        }
        for i in 0..n {
            self.weights[i] = w[i];
            self.log_w[i] = w[i].max(1e-300).ln();
        }
    }

    fn resample(&mut self) {
        let n = self.n;
        let u = self.rng.random();
        let mut cum = Vec::with_capacity(n);
        let mut s = 0.0;
        for w in &self.weights {
            s += w;
            cum.push(s);
        }
        cum[n - 1] = 1.0;
        let mut j = 0;
        let mut idx = Vec::with_capacity(n);
        for i in 0..n {
            let pos = (u + i as f64) / n as f64;
            while j < n - 1 && pos > cum[j] {
                j += 1;
            }
            idx.push(j);
        }
        self.mu = idx.iter().map(|&s| self.mu[s]).collect();
        self.p = idx.iter().map(|&s| self.p[s]).collect();
        self.sqrt_p = idx.iter().map(|&s| self.sqrt_p[s]).collect();
        self.regimes = idx.iter().map(|&s| self.regimes[s]).collect();
        self.log_w = vec![(1.0 / n as f64).ln(); n];
        self.weights = vec![1.0 / n as f64; n];
    }

    fn finite_rows(&self) -> impl Iterator<Item = (f64, &Vec5)> {
        self.weights
            .iter()
            .zip(&self.mu)
            .filter(|(w, m)| w.is_finite() && m.iter().all(|v| v.is_finite()))
            .map(|(w, m)| (*w, m))
    }

    fn posterior_mean(&self) -> Vec5 {
        let mut out = [0.0; 5];
        let mut wsum = 0.0;
        for (w, m) in self.finite_rows() {
            wsum += w;
            for a in 0..5 {
                out[a] += w * m[a];
            }
        }
        if wsum > 0.0 {
            for v in &mut out {
                *v /= wsum;
            }
        }
        let fallback = [0.0, 0.0, -4.0, 0.0, 0.0];
        for a in 0..5 {
            if !out[a].is_finite() {
                out[a] = fallback[a];
            }
        }
        out
    }

    fn posterior_var(&self, mean: &Vec5) -> Vec5 {
        let mut out = [0.0; 5];
        let mut wsum = 0.0;
        for (w, m) in self.finite_rows() {
            wsum += w;
            for a in 0..5 {
                let d = m[a] - mean[a];
                out[a] += w * d * d;
            }
        }
        if wsum > 0.0 {
            for v in &mut out {
                *v /= wsum;
            }
        }
        for v in &mut out {
            if !v.is_finite() || *v < 0.0 {
                *v = 0.0;
            }
        }
        out
    }
}
