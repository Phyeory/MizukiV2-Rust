//! V4 knobs and their frozen defaults (old `strategy_engineV4.DEFAULT_CONFIG`).

domain::knobs! {
    #[allow(non_snake_case)]
    pub struct V4Config {
        v4_warmup_s: f64 = 120.0,
        v4_min_age_s: f64 = 300.0,
        v4_min_peak_mcap: f64 = 20000.0,
        v4_dd_min: f64 = 0.40,
        v4_dd_max: f64 = 1.00,
        v4_bounce_depth: f64 = 0.03,
        v4_flow_window_states: f64 = 10.0,
        v4_flow_ratio: f64 = 0.90,
        v4_flat_window_s: f64 = 240.0,
        v4_flat_range_pct: f64 = 0.15,
        v4_flat_no_new_low_s: f64 = 120.0,
        v4_mode: String = "bounce".to_string(),
        v4_tp_pct: f64 = 45.0,
        v4_jeet_tol: f64 = 2.0,
        v4_jeet_grace_s: f64 = 20.0,
        v4_max_hold_s: f64 = 900.0,
        v4_max_entries: f64 = 3.0,
        v4_two_stage: f64 = 0.0,
        confidence_high: f64 = 0.79,
        confidence_low: f64 = 0.19,
        entry_confidence_high: f64 = 0.79,
        entry_confidence_low: f64 = 0.19,
        confidence_very_high: f64 = 0.86,
        warmup_bars: f64 = 120.0,
    }
}

impl V4Config {
    /// Old constructor raised `ValueError` for an unknown mode; the Rust
    /// factory surfaces it as `FactoryError::InvalidConfig`.
    pub fn validate(&self) -> Result<(), String> {
        match self.v4_mode.as_str() {
            "bounce" | "flat" => Ok(()),
            m => Err(format!("v4_mode must be one of ('bounce', 'flat'), got {m:?}")),
        }
    }

    pub fn mode_is_bounce(&self) -> bool {
        self.v4_mode == "bounce"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use domain::ParamMap;
    use serde_json::json;

    fn map(v: serde_json::Value) -> ParamMap {
        v.as_object().cloned().unwrap_or_default()
    }

    #[test]
    fn defaults_match_python() {
        let c = V4Config::from_params(&map(json!({})));
        assert_eq!(c.v4_dd_min, 0.40);
        assert_eq!(c.v4_mode, "bounce");
        assert!(c.validate().is_ok());
        let bad = V4Config::from_params(&map(json!({"v4_mode": "nope"})));
        assert!(bad.validate().is_err());
    }
}
