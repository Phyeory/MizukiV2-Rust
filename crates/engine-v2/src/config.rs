//! V2 engine configuration: the single owner of every V2 knob and default.

use std::collections::BTreeSet;

use domain::ParamMap;

/// The 13 SDE coefficients owned by the calibration layers.
pub const SDE_KEYS: [&str; 13] = [
    "sigma_mu",
    "lambda_mu",
    "kappa_mu",
    "sigma_phi",
    "alpha",
    "beta",
    "eta",
    "sigma_h",
    "theta",
    "sigma_ell",
    "zeta",
    "lambda_0",
    "tau_max",
];

domain::knobs! {
    /// Production defaults (old `strategy_engineV2.DEFAULT_CONFIG` plus the
    /// adapter-level knobs).  Frozen policy: do not retune while porting.
    #[allow(non_snake_case)]
    pub struct V2Config {
        // ── SDE coefficients (strategyV2.md §2) ─────────────────────────
        lambda_mu: f64 = 0.15,
        kappa_mu: f64 = 0.05,
        sigma_mu: f64 = 0.10,
        eta: f64 = 0.10,
        sigma_h: f64 = 0.20,
        alpha: f64 = 0.20,
        beta: f64 = 1.00,
        sigma_phi: f64 = 0.15,
        theta: f64 = 0.10,
        sigma_ell: f64 = 0.10,
        zeta: f64 = 0.30,
        lambda_0: f64 = 1.0 / 14400.0,
        lambda_1: f64 = 0.10,
        kappa_J: f64 = 0.05,
        s_0: f64 = 0.011,
        s_1: f64 = 0.0005,
        // ── Filter / potential meta-parameters ──────────────────────────
        n_particles: f64 = 200.0,
        n_grid: f64 = 200.0,
        tw_window_seconds: f64 = 14400.0,
        tau_min: f64 = 5.0,
        tau_max: f64 = 30.0,
        tau_step: f64 = 5.0,
        eps_div: f64 = 1.0,
        fee_fraction: f64 = 0.0011,
        latency_seconds: f64 = 0.5,
        liquidity_cap_frac: f64 = 0.10,
        /// Warmup in engine intakes, or in candles when ≤ 100 (×4).
        warmup_bars: Option<f64> = None,
        /// Alias of `warmup_bars` (candles when ≤ 100).
        warmup: f64 = 100.0,
        /// Resampler seed; `None` is not supported (always deterministic).
        rng_seed: f64 = 42.0,
        sigma_floor: f64 = 1e-6,
        // ── Entry gate ──────────────────────────────────────────────────
        confidence_high: f64 = 0.79,
        confidence_low: f64 = 0.19,
        entry_confidence_high: f64 = 0.79,
        confidence_very_high: f64 = 0.86,
        v2_p_up_min: f64 = 0.62,
        v2_sigma_t_min: f64 = 0.021,
        iter05_decay_entry_block: f64 = 1.0,
        iter05_decay_window: f64 = 60.0,
        iter05_decay_window_thresh: f64 = 0.8,
        mcap_low_usd: f64 = 0.0,
        mcap_high_usd: f64 = 0.0,
        // ── Exit cascade ────────────────────────────────────────────────
        takeprofit_pct: f64 = 0.0,
        takeprofit_pct_low: f64 = 30.0,
        takeprofit_pct_high: f64 = 300.0,
        gain_retrace_arm_pct: f64 = 10.0,
        gain_retrace_give_frac: f64 = 0.5,
        breakeven_arm_dd_pct: f64 = 25.0,
        breakeven_buffer_pct: f64 = 2.5,
        v2_rate_split_enable: f64 = 1.0,
        v2_rate_split_arm_pct: f64 = 10.0,
        v2_rate_split_theta: f64 = 0.55,
        v2_rate_split_persist: f64 = 12.0,
        reversal_exit_bars: f64 = 2.0,
        no_long_exit_bars: f64 = 60.0,
        no_long_offside_pct: f64 = 40.0,
        v2_evr_enable: f64 = 1.0,
        v2_evr_confirm_pct: f64 = 10.0,
        v2_evr_eval_delay: f64 = 120.0,
        v2_evr_grace_seconds: f64 = 0.0,
        v2_evr_flow_window: f64 = 20.0,
        v2_evr_buy_ratio_max: f64 = 0.45,
        v2_evr_volume_min_sol: f64 = 1.0,
        v2_evr_require_offside: f64 = 1.0,
        v2_evr_offside_min_pct: f64 = 20.0,
        v2_evr_skip_sell_conc_min: f64 = 0.25,
        v2_evr_skip_conc_window: f64 = 60.0,
        // ── Holder flow (iter62 policy: OFF) ────────────────────────────
        v2_holder_flow_entry_block: f64 = 0.0,
        v2_holder_flow_exit_enable: f64 = 0.0,
        v2_holder_flow_require_tag: f64 = 0.0,
        v2_holder_flow_min_usd: f64 = 100.0,
        v2_holder_flow_entry_window_seconds: f64 = 30.0,
        v2_holder_flow_exit_window_seconds: f64 = 15.0,
        // ── Execution timing (read by pipelines, never by the engine) ───
        v2_entry_delay_seconds: f64 = 0.0,
        v2_exit_delay_seconds: f64 = 20.0,
        v2_exit_delay_armed_only: f64 = 1.0,
        // ── Per-coin online recalibration (iter85/86) ───────────────────
        v2_percoin_cal_enable: f64 = 1.0,
        v2_percoin_requires_mintcal: f64 = 0.0,
        v2_percoin_cal_min_candles: f64 = 120.0,
        v2_percoin_cal_interval_seconds: f64 = 100.0,
        v2_percoin_cal_blend: f64 = 1.0,
        v2_percoin_cal_window: f64 = 600.0,
        // ── Per-coin harvest-geometry refinement (iter90; rejected
        // production candidate: harvestcal default OFF keeps it inert) ──
        v2_harvestcal_enable: f64 = 0.0,
        v2_harvest_arm_scale: f64 = 1.0,
        v2_harvest_arm_min: f64 = 4.0,
        v2_harvest_arm_max: f64 = 14.0,
        v2_percoin_geo_enable: f64 = 1.0,
        v2_percoin_geo_requires_mintcal: f64 = 0.0,
        // ── Decision horizon (iter90e) ──────────────────────────────────
        v2_tau_vr_enable: f64 = 1.0,
        v2_tau_vr_scale: f64 = 1.0,
        // ── Tick-0 calibration ladder (read by the calibration crate) ───
        v2_popcal_enable: f64 = 1.0,
        use_session_calibration: Option<f64> = None,
        v2_popcal_source: String = "pool_all".to_string(),
        v2_mintcal_enable: f64 = 1.0,
        v2_mintcal_min_candles: f64 = 20.0,
        v2_mintcal_require: f64 = 1.0,
        v2_chain_fetch_enable: f64 = 1.0,
        v2_calibration_history_seconds: f64 = 86400.0,
        v2_calibration_history_lag_seconds: f64 = 0.0,
    }
}

/// A V2 config plus the provenance facts the engine needs.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ResolvedV2 {
    pub cfg: V2Config,
    /// Keys the caller set explicitly (the params map's knob keys).
    pub explicit: BTreeSet<String>,
    /// Set by the calibration layer: the SDE coefficients came from a
    /// calibration fit, so the per-coin online layer may refine them.
    pub calibration_sourced: bool,
    /// Set by the calibration layer: the harvest geometry came from a fit.
    pub geometry_sourced: bool,
}

impl ResolvedV2 {
    pub fn from_params(params: &ParamMap) -> Self {
        let mut cfg = V2Config::default();
        let applied = cfg.merge(params);
        let calibration_sourced =
            params.get("_calibration_sourced").and_then(<bool as domain::Knob>::from_json).unwrap_or(false);
        let geometry_sourced =
            params.get("_geometry_sourced").and_then(<bool as domain::Knob>::from_json).unwrap_or(false);
        ResolvedV2 {
            cfg,
            explicit: applied.into_iter().map(str::to_string).collect(),
            calibration_sourced,
            geometry_sourced,
        }
    }

    /// Engine intakes before signals may fire (old adapter semantics:
    /// values ≤ 100 are candles, ×4 intra-candle states).
    pub fn warmup_intakes(&self) -> u64 {
        let raw = self.cfg.warmup_bars.unwrap_or(self.cfg.warmup);
        if raw <= 100.0 { (raw * 4.0) as u64 } else { raw as u64 }
    }

    /// SDE coefficients the per-coin layer must never move: explicit user
    /// intent, unless the calibration layer produced them.
    pub fn sde_locked(&self, key: &str) -> bool {
        !self.calibration_sourced && self.explicit.contains(key) && SDE_KEYS.contains(&key)
    }

    pub fn percoin_enabled(&self) -> bool {
        let c = &self.cfg;
        let explicit = self.explicit.contains("v2_percoin_cal_enable");
        c.v2_percoin_cal_enable > 0.0
            && !(c.v2_percoin_requires_mintcal > 0.0 && !self.calibration_sourced && !explicit)
    }

    /// Whether the online geometry refinement runs (old adapter gate:
    /// harvestcal AND geo-enable AND (sourced OR explicit) AND
    /// (not requires-mint OR calibrated OR explicit)).
    pub fn geometry_enabled(&self) -> bool {
        let c = &self.cfg;
        let geo_explicit = self.explicit.contains("v2_percoin_geo_enable");
        c.v2_harvestcal_enable > 0.0
            && c.v2_percoin_geo_enable > 0.0
            && (self.geometry_sourced || geo_explicit)
            && (c.v2_percoin_geo_requires_mintcal <= 0.0 || self.calibration_sourced || geo_explicit)
    }

    /// An explicit user `gain_retrace_arm_pct` not from calibration is
    /// never refined mid-session (old `_geom_arm_protected`).
    pub fn geometry_arm_protected(&self) -> bool {
        self.explicit.contains("gain_retrace_arm_pct") && !self.geometry_sourced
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
    fn warmup_semantics_match_adapter() {
        assert_eq!(ResolvedV2::from_params(&map(json!({}))).warmup_intakes(), 400);
        assert_eq!(ResolvedV2::from_params(&map(json!({"warmup": 50}))).warmup_intakes(), 200);
        assert_eq!(ResolvedV2::from_params(&map(json!({"warmup_bars": 800}))).warmup_intakes(), 800);
    }

    #[test]
    fn calibration_sourced_unlocks_sde() {
        let r = ResolvedV2::from_params(&map(json!({"sigma_mu": 0.2})));
        assert!(r.sde_locked("sigma_mu"));
        let r = ResolvedV2::from_params(&map(json!({"sigma_mu": 0.2, "_calibration_sourced": 1})));
        assert!(!r.sde_locked("sigma_mu"));
    }
}
