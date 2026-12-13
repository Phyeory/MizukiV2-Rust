//! New-pairs knobs and their frozen defaults (old `newpairs.NewPairsConfig`).

use serde_json::{Map, Value};

#[derive(Debug, Clone, PartialEq)]
pub struct NewPairsConfig {
    pub enabled: bool,
    pub min_initial_buy_sol: f64,
    pub max_initial_buy_sol: f64,
    pub min_mcap_usd: f64,
    pub max_mcap_usd: f64,
    pub require_social: bool,
    pub exclude_mints: String,
    pub min_global_fees_sol: f64,
    pub pump_fun_fee_rate: f64,
    pub qualification_poll_seconds: f64,
    pub qualification_timeout_seconds: f64,
    pub max_concurrent_sessions: usize,
    pub session_timeframe: String,
    pub cooldown_seconds: f64,
    pub no_motion_stop_seconds: f64,
}

impl Default for NewPairsConfig {
    fn default() -> Self {
        NewPairsConfig {
            enabled: false,
            min_initial_buy_sol: 0.0,
            max_initial_buy_sol: 0.0,
            min_mcap_usd: 0.0,
            max_mcap_usd: 0.0,
            require_social: false,
            exclude_mints: String::new(),
            min_global_fees_sol: 0.5,
            pump_fun_fee_rate: 0.01,
            qualification_poll_seconds: 15.0,
            qualification_timeout_seconds: 1800.0,
            max_concurrent_sessions: 20,
            session_timeframe: "1s".into(),
            cooldown_seconds: 3600.0,
            no_motion_stop_seconds: 120.0,
        }
    }
}

fn fnum(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

impl NewPairsConfig {
    /// Hot-update from a partial map (unknown keys and nulls ignored, as
    /// the old `set_config`).  Returns the changed keys.
    pub fn merge(&mut self, partial: &Map<String, Value>) -> Vec<String> {
        let mut changed = Vec::new();
        for (k, v) in partial {
            if v.is_null() {
                continue;
            }
            let did = match k.as_str() {
                "enabled" => {
                    let nv = v.as_bool().unwrap_or(false);
                    if self.enabled != nv {
                        self.enabled = nv;
                        true
                    } else {
                        false
                    }
                }
                "min_initial_buy_sol" => set_f(&mut self.min_initial_buy_sol, v),
                "max_initial_buy_sol" => set_f(&mut self.max_initial_buy_sol, v),
                "min_mcap_usd" => set_f(&mut self.min_mcap_usd, v),
                "max_mcap_usd" => set_f(&mut self.max_mcap_usd, v),
                "require_social" => {
                    let nv = v.as_bool().unwrap_or(false);
                    if self.require_social != nv {
                        self.require_social = nv;
                        true
                    } else {
                        false
                    }
                }
                "exclude_mints" => match v.as_str() {
                    Some(s) if self.exclude_mints != s => {
                        self.exclude_mints = s.to_string();
                        true
                    }
                    _ => false,
                },
                "min_global_fees_sol" => set_f(&mut self.min_global_fees_sol, v),
                "pump_fun_fee_rate" => set_f(&mut self.pump_fun_fee_rate, v),
                "qualification_poll_seconds" => set_f(&mut self.qualification_poll_seconds, v),
                "qualification_timeout_seconds" => set_f(&mut self.qualification_timeout_seconds, v),
                "max_concurrent_sessions" => match fnum(v) {
                    Some(n) if (n as usize) != self.max_concurrent_sessions => {
                        self.max_concurrent_sessions = n.max(0.0) as usize;
                        true
                    }
                    _ => false,
                },
                "session_timeframe" => match v.as_str() {
                    Some(s) if self.session_timeframe != s => {
                        self.session_timeframe = s.to_string();
                        true
                    }
                    _ => false,
                },
                "cooldown_seconds" => set_f(&mut self.cooldown_seconds, v),
                "no_motion_stop_seconds" => set_f(&mut self.no_motion_stop_seconds, v),
                _ => false,
            };
            if did {
                changed.push(k.clone());
            }
        }
        changed
    }

    pub fn excluded_set(&self) -> Vec<String> {
        self.exclude_mints.split(',').map(|x| x.trim().to_lowercase()).filter(|x| !x.is_empty()).collect()
    }
}

fn set_f(slot: &mut f64, v: &Value) -> bool {
    match fnum(v) {
        Some(n) if *slot != n => {
            *slot = n;
            true
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn merge_reports_changed_only() {
        let mut c = NewPairsConfig::default();
        let partial = json!({"min_mcap_usd": 5000, "unknown_knob": 1, "enabled": true, "max_mcap_usd": null})
            .as_object()
            .unwrap()
            .clone();
        let mut changed = c.merge(&partial);
        changed.sort();
        assert_eq!(changed, vec!["enabled".to_string(), "min_mcap_usd".to_string()]);
        assert_eq!(c.min_mcap_usd, 5000.0);
        assert!(c.merge(&partial).is_empty());
    }
}
