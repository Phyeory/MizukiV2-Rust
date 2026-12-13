//! V3 knobs and their frozen defaults (old `strategy_engineV3.DEFAULT_CONFIG`
//! plus the V2-core passthrough subset).  The core keys are applied onto a
//! default `V2Config` before `Core::new`; lifecycle keys live here.

use domain::ParamMap;
use engine_v2::V2Config;

/// Core (SDE/filter/potential) keys Python forwards verbatim to the core.
pub const CORE_KEYS: [&str; 29] = [
    "lambda_mu",
    "kappa_mu",
    "sigma_mu",
    "eta",
    "sigma_h",
    "alpha",
    "beta",
    "sigma_phi",
    "theta",
    "sigma_ell",
    "zeta",
    "lambda_0",
    "lambda_1",
    "kappa_J",
    "s_0",
    "s_1",
    "n_particles",
    "n_grid",
    "grid_sigma_extent",
    "tw_window_seconds",
    "tau_min",
    "tau_max",
    "tau_step",
    "eps_div",
    "fee_fraction",
    "latency_seconds",
    "liquidity_cap_frac",
    "warmup_bars",
    "sigma_floor",
];

domain::knobs! {
    #[allow(non_snake_case)]
    pub struct V3Config {
        // ── V2 core passthrough (V3 defaults differ from V2's) ─────────
        lambda_mu: f64 = 0.30,
        kappa_mu: f64 = 0.05,
        sigma_mu: f64 = 0.10,
        eta: f64 = 0.10,
        sigma_h: f64 = 0.20,
        alpha: f64 = 0.30,
        beta: f64 = 1.00,
        sigma_phi: f64 = 0.15,
        theta: f64 = 0.10,
        sigma_ell: f64 = 0.10,
        zeta: f64 = 0.30,
        lambda_0: f64 = 1.0 / 3600.0,
        lambda_1: f64 = 0.10,
        kappa_J: f64 = 0.05,
        s_0: f64 = 0.011,
        s_1: f64 = 0.0005,
        n_particles: f64 = 200.0,
        n_grid: f64 = 200.0,
        grid_sigma_extent: f64 = 5.0,
        tw_window_seconds: f64 = 3600.0,
        tau_min: f64 = 5.0,
        tau_max: f64 = 30.0,
        tau_step: f64 = 5.0,
        eps_div: f64 = 1.0,
        fee_fraction: f64 = 0.0011,
        latency_seconds: f64 = 0.5,
        liquidity_cap_frac: f64 = 0.10,
        warmup_bars: f64 = 60.0,
        sigma_floor: f64 = 1e-6,
        logprob_floor: Option<f64> = None,
        v2_drift_work_fraction: f64 = 0.0,
        rng_seed: f64 = 42.0,
        // ── Lifecycle ───────────────────────────────────────────────────
        v3_launch_gain_min_pct: f64 = 20.0,
        v3_dump_retrace_pct: f64 = 50.0,
        v3_dump_sell_ratio_min: f64 = 0.60,
        v3_dump_window_seconds: f64 = 60.0,
        v3_p_up_min: f64 = 0.60,
        v3_organic_buy_ratio_min: f64 = 0.60,
        v3_organic_window_seconds: f64 = 30.0,
        v3_organic_volume_min_sol: f64 = 0.05,
        v3_sigma_t_min: f64 = 0.010,
        v3_mcap_entry_min_usd: f64 = 2000.0,
        v3_mcap_entry_max_usd: f64 = 4000.0,
        v3_stoploss_pct: f64 = 30.0,
        v3_takeprofit_pct: f64 = 250.0,
        v3_mcap_exit_usd: f64 = 7500.0,
        v3_kramers_down_persist: f64 = 12.0,
        v3_kramers_offside_pct: f64 = 15.0,
        v3_holder_flow_enable: f64 = 1.0,
        v3_holder_flow_min_usd: f64 = 100.0,
        v3_holder_flow_window_seconds: f64 = 30.0,
        confidence_high: f64 = 0.79,
        confidence_low: f64 = 0.19,
        entry_confidence_high: f64 = 0.79,
        entry_confidence_low: f64 = 0.19,
        confidence_very_high: f64 = 0.86,
    }
}

impl V3Config {
    /// Build the V2 core config: V3 defaults, then user core-key overrides
    /// (Python `_merge_config` layers user over V3 defaults, then forwards
    /// the core subset).
    pub fn core_config(&self, params: &ParamMap) -> V2Config {
        let mut core = V2Config::default();
        // Seed with V3's core defaults (self already merged user values).
        for key in CORE_KEYS {
            if let Some(v) = self.get_f64(key) {
                apply_f64(&mut core, key, v);
            }
        }
        // Explicit user core overrides win.
        core.merge(params);
        // Employment of the lifecycle warmup default is already in warmup_bars.
        core
    }
}

fn apply_f64(core: &mut V2Config, key: &str, v: f64) {
    match key {
        "lambda_mu" => core.lambda_mu = v,
        "kappa_mu" => core.kappa_mu = v,
        "sigma_mu" => core.sigma_mu = v,
        "eta" => core.eta = v,
        "sigma_h" => core.sigma_h = v,
        "alpha" => core.alpha = v,
        "beta" => core.beta = v,
        "sigma_phi" => core.sigma_phi = v,
        "theta" => core.theta = v,
        "sigma_ell" => core.sigma_ell = v,
        "zeta" => core.zeta = v,
        "lambda_0" => core.lambda_0 = v,
        "lambda_1" => core.lambda_1 = v,
        "kappa_J" => core.kappa_J = v,
        "s_0" => core.s_0 = v,
        "s_1" => core.s_1 = v,
        "n_particles" => core.n_particles = v,
        "n_grid" => core.n_grid = v,
        "tw_window_seconds" => core.tw_window_seconds = v,
        "tau_min" => core.tau_min = v,
        "tau_max" => core.tau_max = v,
        "tau_step" => core.tau_step = v,
        "eps_div" => core.eps_div = v,
        "fee_fraction" => core.fee_fraction = v,
        "latency_seconds" => core.latency_seconds = v,
        "liquidity_cap_frac" => core.liquidity_cap_frac = v,
        "warmup_bars" => core.warmup_bars = Some(v),
        "sigma_floor" => core.sigma_floor = v,
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn map(v: serde_json::Value) -> ParamMap {
        v.as_object().cloned().unwrap_or_default()
    }

    #[test]
    fn core_defaults_are_v3_retuned() {
        let c = V3Config::from_params(&map(json!({})));
        let core = c.core_config(&map(json!({})));
        assert_eq!(core.lambda_mu, 0.30);
        assert_eq!(core.alpha, 0.30);
        assert_eq!(core.lambda_0, 1.0 / 3600.0);
        assert_eq!(core.tw_window_seconds, 3600.0);
        assert_eq!(core.warmup_bars, Some(60.0));
        let core2 = c.core_config(&map(json!({"lambda_mu": 0.15})));
        assert_eq!(core2.lambda_mu, 0.15);
    }
}
