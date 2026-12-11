//! Modified Kramers escape rates over the KDE potential and the Kelly-optimal
//! long decision (strategyV2.md §5–§7).

use crate::potential::Landscape;

/// One horizon's decision.  A warmup/no-landscape decision has zero rates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Decision {
    pub k_up: f64,
    pub k_down: f64,
    pub p_up: f64,
    pub p_down: f64,
    pub p_zero: f64,
    pub mu_hat_tau: f64,
    pub sigma2_tau: f64,
    pub n_star: f64,
    pub direction: i32,
    pub e_star: f64,
    pub tau: f64,
}

impl Decision {
    pub fn flat(tau: f64) -> Self {
        Decision {
            k_up: 0.0,
            k_down: 0.0,
            p_up: 0.0,
            p_down: 0.0,
            p_zero: 0.0,
            mu_hat_tau: 0.0,
            sigma2_tau: 0.0,
            n_star: 0.0,
            direction: 0,
            e_star: -1e3,
            tau,
        }
    }

    /// Stationary first-passage split s = k↓/(k↑+k↓).
    pub fn down_split(&self) -> f64 {
        let kt = self.k_up + self.k_down;
        if kt > 0.0 { self.k_down / kt } else { 0.0 }
    }
}

/// Kelly cost model inputs.
#[derive(Debug, Clone, Copy)]
pub struct Costs {
    pub fee_fraction: f64,
    pub s_0: f64,
    pub s_1: f64,
    pub latency_seconds: f64,
    pub liquidity_cap_frac: f64,
}

/// Posterior quantities the decision reads.
#[derive(Debug, Clone, Copy)]
pub struct PosteriorView {
    pub x: f64,
    pub mu: f64,
    pub var_phi: f64,
    pub sigma_t: f64,
    pub liquidity: f64,
}

struct Geometry {
    idx_up: usize,
    idx_down: usize,
    u_basin: f64,
    u_up: f64,
    u_down: f64,
    omega0_sq: f64,
    omega_b_up: f64,
    omega_b_down: f64,
}

fn geometry(grid: &[f64], u: &[f64], x_t: f64) -> Geometry {
    let n = grid.len();
    let mut dx = if n > 1 { grid[1] - grid[0] } else { 1.0 };
    if dx <= 0.0 {
        dx = 1.0;
    }
    let raw = (x_t - grid[0]) / dx;
    let idx_t = if raw < 0.0 {
        0
    } else if raw >= (n - 1) as f64 {
        n - 1
    } else {
        (raw + 0.5) as usize
    };

    // Right sweep: highest U before the first descent (else the boundary).
    let mut idx_up = None;
    let mut max_up = -1e18;
    for i in idx_t + 1..n {
        if u[i] > max_up {
            max_up = u[i];
            idx_up = Some(i);
        } else if u[i] < u[i - 1] {
            break;
        }
    }
    let idx_up = idx_up.unwrap_or(n - 1);
    let mut idx_down = None;
    let mut max_down = -1e18;
    for i in (0..idx_t).rev() {
        if u[i] > max_down {
            max_down = u[i];
            idx_down = Some(i);
        } else if u[i] < u[i + 1] {
            break;
        }
    }
    let idx_down = idx_down.unwrap_or(0);

    let inv_dx2 = 1.0 / (dx * dx);
    let curvature = |i: usize| {
        if i == 0 || i >= n - 1 { 0.0 } else { (u[i + 1] - 2.0 * u[i] + u[i - 1]) * inv_dx2 }
    };
    let floor = |v: f64| if v <= 0.0 { 1e-6 } else { v };
    Geometry {
        idx_up,
        idx_down,
        u_basin: u[idx_t],
        u_up: u[idx_up],
        u_down: u[idx_down],
        omega0_sq: floor(curvature(idx_t)),
        omega_b_up: floor(curvature(idx_up).abs()),
        omega_b_down: floor(curvature(idx_down).abs()),
    }
}

/// Escape rates, transition probabilities over `tau`, and the Kelly decision.
pub fn decide(land: &Landscape, post: &PosteriorView, costs: &Costs, tau: f64) -> Decision {
    let g = geometry(&land.grid, &land.u, post.x);
    let t = land.temperature;
    let du_up = g.u_up - g.u_basin;
    let du_down = g.u_down - g.u_basin;
    let gamma = 1.0 / post.liquidity.max(1e-6);
    let arg = |du: f64| (if t > 0.0 { -du / t } else { 0.0 }).clamp(-50.0, 50.0);
    let two_pi_gamma = 2.0 * std::f64::consts::PI * gamma;
    let k_up = ((g.omega0_sq * g.omega_b_up).sqrt() / two_pi_gamma) * arg(du_up).exp();
    let k_down = ((g.omega0_sq * g.omega_b_down).sqrt() / two_pi_gamma) * arg(du_down).exp();

    let mut k_total = k_up + k_down;
    if k_total <= 0.0 || !k_total.is_finite() {
        k_total = 1e-9;
    }
    let exp_term = (-k_total * tau).exp();
    let p_up = (k_up / k_total) * (1.0 - exp_term);
    let p_down = (k_down / k_total) * (1.0 - exp_term);
    let p_zero = exp_term;

    let d_up = (land.grid[g.idx_up] - post.x).abs();
    let d_down = (post.x - land.grid[g.idx_down]).abs();
    let mu_hat_tau = p_up * d_up - p_down * d_down;
    let var_phi = if post.var_phi < 0.0 || !post.var_phi.is_finite() { 0.0 } else { post.var_phi };
    let mut sigma2_tau = (post.sigma_t * post.sigma_t) * tau + var_phi * (tau * tau);
    if sigma2_tau <= 0.0 {
        sigma2_tau = 1e-12;
    }

    let mu_lat_cost = post.mu * costs.latency_seconds;
    let numerator = mu_hat_tau.abs() - costs.fee_fraction - costs.s_0 - mu_lat_cost.abs();
    let denom = sigma2_tau + costs.s_1;
    let mut n_star = if denom <= 0.0 { 0.0 } else { numerator / denom };
    let cap = costs.liquidity_cap_frac * post.liquidity.max(0.0);
    if cap > 0.0 && n_star > cap {
        n_star = cap;
    }
    if n_star < 0.0 {
        n_star = 0.0;
    }
    let mut direction = if p_up > p_down && p_up > p_zero {
        1
    } else if p_down > p_up && p_down > p_zero {
        -1
    } else {
        0
    };
    let mut d = Decision {
        k_up,
        k_down,
        p_up,
        p_down,
        p_zero,
        mu_hat_tau,
        sigma2_tau,
        n_star: 0.0,
        direction: 0,
        e_star: -1e3,
        tau,
    };
    if direction == 0 || n_star <= 0.0 {
        return d;
    }
    let dir = f64::from(direction);
    let e_star = dir * n_star * mu_hat_tau
        - 0.5 * (n_star * n_star) * sigma2_tau
        - costs.fee_fraction * n_star
        - costs.s_0 * n_star
        - 0.5 * costs.s_1 * (n_star * n_star)
        - dir * n_star * mu_lat_cost;
    if e_star <= 0.0 {
        n_star = 0.0;
        direction = 0;
    }
    d.n_star = n_star;
    d.direction = direction;
    d.e_star = e_star;
    d
}

/// `np.arange(start, stop, step)` for the horizon sweep.
pub fn horizons(start: f64, stop: f64, step: f64) -> Vec<f64> {
    let len = ((stop - start) / step).ceil();
    if len.is_nan() || len <= 0.0 || !len.is_finite() {
        return Vec::new();
    }
    let len = len as usize;
    let second = start + step;
    let delta = second - start;
    (0..len)
        .map(|i| match i {
            0 => start,
            1 => second,
            _ => start + i as f64 * delta,
        })
        .collect()
}
