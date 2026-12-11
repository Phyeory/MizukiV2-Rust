//! Per-particle Unscented Kalman Filter over the 5-D latent state
//! y = [x, μ, h, φ, ℓ] (strategyV2.md §2), scaled unscented transform
//! α = 0.3, β = 2, κ = 0.
//!
//! Evaluation order follows the original numba kernels exactly; the port is
//! bit-exact against them (see `tests/golden_v2.rs`).

// Index loops mirror the reference linear algebra term by term; the
// covariance guards are explicit comparisons so NaN passes through exactly
// as in the reference (`clamp` would not).
#![allow(clippy::needless_range_loop, clippy::manual_clamp)]


pub const L: usize = 5;
const NSIG: usize = 2 * L + 1;

pub type Vec5 = [f64; L];
pub type Mat5 = [[f64; L]; L];
pub type Sigma = [[f64; L]; NSIG];

/// SDE coefficients consumed by the predict step, in kernel order.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Coefficients {
    pub lambda_mu: f64,
    pub kappa_mu: f64,
    pub sigma_mu: f64,
    pub eta: f64,
    pub sigma_h: f64,
    pub alpha: f64,
    pub beta: f64,
    pub sigma_phi: f64,
    pub theta: f64,
    pub sigma_ell: f64,
    pub zeta: f64,
}

/// Exogenous inputs of one predict step.
#[derive(Debug, Clone, Copy)]
pub struct Drive {
    pub dt: f64,
    pub bar_phi: f64,
    pub bar_h: f64,
    pub bar_ell: f64,
    pub sigma_eff: f64,
    /// β · δ_k / (v_k + ε), pre-scaled by the caller.
    pub delta_ratio: f64,
    pub jump: f64,
}

struct Weights {
    m0: f64,
    c0: f64,
    i: f64,
    scale: f64,
}

fn weights() -> Weights {
    let alpha = 0.3_f64;
    let beta = 2.0_f64;
    let kappa = 0.0_f64;
    let n = L as f64;
    let lam = alpha * alpha * (n + kappa) - n;
    let denom = n + lam;
    Weights {
        m0: lam / denom,
        c0: lam / denom + (1.0 - alpha * alpha + beta),
        i: 1.0 / (2.0 * denom),
        scale: (n + lam).sqrt(),
    }
}

/// Per-state clamp shared by predict and update: x ±1e6, μ ±50, h ±15,
/// φ ±50, ℓ ±15.
const BOUNDS: [f64; L] = [1e6, 50.0, 15.0, 50.0, 15.0];

fn clamp_state(d: usize, v: f64) -> f64 {
    let b = BOUNDS[d];
    if v > b {
        b
    } else if v < -b {
        -b
    } else {
        v
    }
}

/// Lower Cholesky factor of a 5×5 SPD matrix with a 1e-12 pivot floor.
pub fn cholesky(p: &Mat5) -> Mat5 {
    let mut l = [[0.0; L]; L];
    for r in 0..L {
        for c in 0..=r {
            let mut s = p[r][c];
            for k in 0..c {
                s -= l[r][k] * l[c][k];
            }
            if r == c {
                if s <= 0.0 {
                    s = 1e-12;
                }
                l[r][c] = s.sqrt();
            } else {
                l[r][c] = if l[c][c] > 0.0 { s / l[c][c] } else { 0.0 };
            }
        }
    }
    l
}

/// UKF prediction: returns (mean, covariance, propagated sigma points).
pub fn predict(mu: &Vec5, sqrt_p: &Mat5, k: &Coefficients, drive: &Drive) -> (Vec5, Mat5, Sigma) {
    let mut dt = drive.dt;
    if !dt.is_finite() || dt <= 0.0 {
        dt = 1.0;
    }
    let sqrt_dt = dt.sqrt();
    let w = weights();

    let mut sp = [[0.0; L]; NSIG];
    sp[0] = *mu;
    for j in 0..L {
        for r in 0..L {
            let col = w.scale * sqrt_p[r][j];
            sp[1 + j][r] = mu[r] + col;
            sp[1 + L + j][r] = mu[r] - col;
        }
    }

    let sig_mu = k.sigma_mu * sqrt_dt;
    let sig_h = k.sigma_h * sqrt_dt;
    let sig_phi = k.sigma_phi * sqrt_dt;
    let sig_ell = k.sigma_ell * sqrt_dt;

    let mut y = [[0.0; L]; NSIG];
    for i in 0..NSIG {
        let [x, m, hv, phi, ell] = sp[i];
        let mut l_t = if ell < 15.0 { ell.exp() } else { 15.0_f64.exp() };
        if l_t <= 1e-3 {
            l_t = 1e-3;
        }
        let x_new = x + (m + phi / l_t) * dt + drive.sigma_eff * 0.0;
        let mu_new = m * (1.0 - k.lambda_mu * dt) + k.kappa_mu * (phi - drive.bar_phi) * dt;
        let h_new = hv * (1.0 - k.eta * dt) + k.eta * drive.bar_h * dt;
        let phi_new = phi * (1.0 - k.alpha * dt) + k.beta * drive.delta_ratio * dt;
        let ell_new =
            ell * (1.0 - k.theta * dt) + k.theta * drive.bar_ell * dt - k.zeta * drive.jump;
        let next = [x_new, mu_new, h_new, phi_new, ell_new];
        for d in 0..L {
            y[i][d] = clamp_state(d, next[d]);
        }
    }

    let mut mu_pred = [0.0; L];
    for (i, row) in y.iter().enumerate() {
        let wt = if i == 0 { w.m0 } else { w.i };
        for d in 0..L {
            mu_pred[d] += wt * row[d];
        }
    }
    for (d, v) in mu_pred.iter_mut().enumerate() {
        *v = clamp_state(d, *v);
    }

    let q = [
        (drive.sigma_eff * drive.sigma_eff) * dt,
        sig_mu * sig_mu,
        sig_h * sig_h,
        sig_phi * sig_phi,
        sig_ell * sig_ell,
    ];

    let mut p = [[0.0; L]; L];
    for (i, row) in y.iter().enumerate() {
        let wt = if i == 0 { w.c0 } else { w.i };
        for r in 0..L {
            for c in 0..L {
                let dr = row[r] - mu_pred[r];
                let dc = row[c] - mu_pred[c];
                p[r][c] += wt * dr * dc;
            }
        }
    }
    for r in 0..L {
        for c in 0..L {
            if r == c {
                p[r][c] += q[r];
            } else {
                p[r][c] += 0.0;
            }
            if r < c {
                let v = 0.5 * (p[r][c] + p[c][r]);
                p[r][c] = v;
                p[c][r] = v;
            }
            if r == c {
                if p[r][r] < 1e-12 {
                    p[r][r] = 1e-12;
                }
                if p[r][r] > 1e3 {
                    p[r][r] = 1e3;
                }
            } else if p[r][c] > 1e3 {
                p[r][c] = 1e3;
            } else if p[r][c] < -1e3 {
                p[r][c] = -1e3;
            }
        }
    }
    (mu_pred, p, y)
}

/// Result of a measurement update.
pub struct Posterior {
    pub mu: Vec5,
    pub p: Mat5,
    pub pzz: f64,
    pub z_pred: f64,
}

/// UKF measurement update for y = Δx (observed log-return).
pub fn update(mu_pred: &Vec5, p_pred: &Mat5, y: &Sigma, obs: f64, r_meas: f64, prev_x: f64) -> Posterior {
    let w = weights();
    let mut z = [0.0; NSIG];
    for i in 0..NSIG {
        z[i] = y[i][0] - prev_x;
    }
    let mut z_pred = w.m0 * z[0];
    for &zi in &z[1..] {
        z_pred += w.i * zi;
    }
    let d0 = z[0] - z_pred;
    let mut pzz = w.c0 * (d0 * d0) + r_meas;
    for &zi in &z[1..] {
        let d = zi - z_pred;
        pzz += w.i * (d * d);
    }
    if pzz < 1e-12 {
        pzz = 1e-12;
    }
    if !pzz.is_finite() || pzz > 1e6 {
        pzz = 1e6;
    }

    let mut pxz = [0.0; L];
    for i in 0..NSIG {
        let wt = if i == 0 { w.c0 } else { w.i };
        for d in 0..L {
            pxz[d] += wt * (y[i][d] - mu_pred[d]) * (z[i] - z_pred);
        }
    }
    let inv_pzz = 1.0 / pzz;
    let mut gain = [0.0; L];
    for d in 0..L {
        gain[d] = (pxz[d] * inv_pzz).clamp(-100.0, 100.0);
    }
    let residual = obs - z_pred;

    let mut mu = [0.0; L];
    for d in 0..L {
        let v = clamp_state(d, mu_pred[d] + gain[d] * residual);
        mu[d] = if v.is_finite() { v } else { mu_pred[d] };
    }

    // NB: the original kernel symmetrises against a not-yet-written lower
    // entry (still 0.0), which halves the upper triangle; the lower triangle
    // (the half the Cholesky reads) is exact.  Kept for parity.
    let mut p = [[0.0; L]; L];
    for r in 0..L {
        for c in 0..L {
            p[r][c] = p_pred[r][c] - gain[r] * pxz[c];
            if r < c {
                let v = 0.5 * (p[r][c] + p[c][r]);
                p[r][c] = v;
                p[c][r] = v;
            }
            if r == c {
                if p[r][r] < 1e-12 {
                    p[r][r] = 1e-12;
                }
                if p[r][r] > 1e3 {
                    p[r][r] = 1e3;
                }
            } else if p[r][c] > 1e3 {
                p[r][c] = 1e3;
            } else if p[r][c] < -1e3 {
                p[r][c] = -1e3;
            }
        }
    }
    Posterior { mu, p, pzz, z_pred }
}
